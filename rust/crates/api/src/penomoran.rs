//! Ledger penomoran satu pintu tahap 1 (tabel `tbl_penomoran_ledger`, migrasi 0027).
//!
//! Satu tabel pencatat semua nomor terbit: surat, register, dan backfill legacy
//! nomor kontrak/addendum lama. Data existing tidak diubah: backfill hanya
//! menyalin ke tabel baru, dan dual-write di modul surat/register hanya berlaku
//! untuk aksi baru sesudah deploy. Nomor lama tidak di-renumber, tidak
//! dibersihkan, dan tidak dihapus, termasuk urutan ganda dan duplikat kontrak
//! yang sudah ada. Baris lama yang bentrok tercatat berstatus `perlu_cek`.
//!
//! Keunikan urutan dan teks nomor hanya berlaku untuk baris `aktif` (kolom
//! generated `sequence_unik`/`nomor_unik`), jadi baris `legacy`, `perlu_cek`,
//! dan `batal` yang duplikat tetap bisa tercatat tanpa memblokir nomor baru.
//!
//! Rute:
//! - `GET /api/penomoran?tahun_anggaran=&modul=&status=&kontrak_id=&pekerjaan_id=&search=&page=&per_page=`:
//!   daftar ledger plus ringkasan counter per tahun. Filter `kontrak_id`/
//!   `pekerjaan_id` (id positif) untuk mengambil nomor existing satu kontrak
//!   atau pekerjaan, mis. nomor BMD terakhir di modal kontrak; query
//!   berfilter id itu diurutkan `id DESC` supaya baris manual terbaru
//!   (sequence NULL) yang pertama, urutan menu Penomoran tidak berubah.
//! - `POST /api/penomoran/{id}/batal`: tandai batal dengan alasan, oleh admin
//!   atau pembuat barisnya sendiri. Baris ledger tidak dihapus dan nomornya
//!   tidak dipakai ulang oleh deret.
//! - `POST /api/penomoran/ambil` (tahap 2): reservasi nomor otomatis dari
//!   deret bersama, format template master tipe. Tahun deret dan token
//!   `{year}`/`{tahun}` ikut tahun anggaran aktif (`app_settings`), bukan
//!   tahun tanggal dokumen (tahap 3): dokumen Desember yang dinomori sesudah
//!   admin mengganti tahun anggaran masuk deret tahun baru mulai urutan 1,
//!   dan tahun lama terkunci karena tidak ada parameter tahun yang bisa
//!   menembusnya. `tanggal_dokumen` tetap tanggal asli.
//! - `POST /api/penomoran/manual` (tahap 2): catat nomor ketik bebas tanpa
//!   mengambil urutan. Tahun anggaran ledger ikut tahun tanggal dokumen,
//!   ditolak bila teksnya sudah aktif di tahun itu.

use std::collections::{BTreeMap, HashMap};

use axum::{
    extract::{Path, Query, State},
    http::HeaderMap,
    response::{IntoResponse, Response},
    Json,
};
use chrono::{Datelike, NaiveDate, Utc};
use serde_json::{json, Value};
use shared::ApiError;
use sqlx::{MySqlConnection, Row};

use crate::{
    berita_acara::{kunci_deret_tahun, lantai_deret_tahun},
    media::internal,
    require_auth,
    skp_jurnal::{gagal, normalize, VALIDATION_MESSAGE},
    AppState,
};

const TEMPLATE_DEFAULT: &str = "{nomor_urut_surat}/{code}-AMIS/{bulan}/{tahun}";
const PER_PAGE_DEFAULT: u32 = 20;
const PER_PAGE_MAX: u32 = 100;
const MAX_ALASAN_BATAL: usize = 500;
pub(crate) const MODUL: [&str; 9] = [
    "surat", "register", "kontrak", "addendum", "bap", "nphd", "bmd", "suket", "manual",
];
pub(crate) const STATUS: [&str; 4] = ["aktif", "batal", "legacy", "perlu_cek"];

/// Satu catatan nomor untuk ledger. Dipakai dual-write surat/register sekarang
/// dan jalur ambil nomor modul lain pada tahap berikutnya.
#[derive(Debug, Clone)]
pub(crate) struct Catatan {
    pub tahun_anggaran: i64,
    pub sequence_number: Option<i64>,
    pub nomor: String,
    pub type_id: Option<i64>,
    pub modul: &'static str,
    pub pekerjaan_id: Option<i64>,
    pub kontrak_id: Option<i64>,
    pub ref_id: Option<i64>,
    /// Tipe rujukan, mis. `addendum` atau `addendum_lampiran:cco`.
    pub ref_type: Option<String>,
    pub perihal: Option<String>,
    pub tanggal_dokumen: Option<NaiveDate>,
    pub created_by: Option<u64>,
}

/// Kegagalan mencatat ke ledger. `Duplikat` berarti nomor/urutan bentrok dengan
/// baris aktif lain pada tahun yang sama dan harus menjadi error validasi,
/// bukan 500, di modul pemanggil.
#[derive(Debug)]
pub(crate) enum CatatError {
    Duplikat(String),
    Db(sqlx::Error),
}

impl From<sqlx::Error> for CatatError {
    fn from(e: sqlx::Error) -> Self {
        if matches!(&e, sqlx::Error::Database(d) if d.code().as_deref() == Some("1062")) {
            CatatError::Duplikat(String::new())
        } else {
            CatatError::Db(e)
        }
    }
}

/// Tahun anggaran yang masuk akal untuk deret penomoran.
pub(crate) fn parse_tahun_anggaran(nilai: Option<&str>) -> Option<i64> {
    let teks = nilai?.trim();
    if teks.len() != 4 || !teks.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    teks.parse::<i64>()
        .ok()
        .filter(|t| (2000..=2100).contains(t))
}

/// Tahun anggaran aktif dari `app_settings.tahun_anggaran`. Bila setting
/// belum ada atau tidak valid, tahun berjalan dipakai supaya deret tidak
/// pernah mengikuti tahun tanggal dokumen lama. Di produksi setting terisi
/// (2026), jadi perilaku tidak berubah selama admin belum menggantinya.
pub(crate) async fn tahun_anggaran_aktif(conn: &mut MySqlConnection) -> Result<i64, sqlx::Error> {
    let nilai: Option<Option<String>> = sqlx::query_scalar(
        "SELECT CAST(`value` AS CHAR) FROM app_settings WHERE `key` = 'tahun_anggaran' ORDER BY id LIMIT 1",
    )
    .fetch_optional(&mut *conn)
    .await?;
    Ok(
        parse_tahun_anggaran(nilai.flatten().as_deref())
            .unwrap_or_else(|| Utc::now().year() as i64),
    )
}

/// Format nomor dari template tipe, token sama untuk semua modul. Token
/// yang dianjurkan bahasa Indonesia: `{nomor_urut_surat}` (tanpa nol di
/// depan), `{bulan}` (romawi dari tanggal dokumen), `{tahun}` (tahun
/// anggaran aktif, bukan tahun tanggal). Alias lama tetap didukung untuk
/// kompatibilitas template existing: `{sequence}` (3 digit), `{month}`
/// (= `{bulan}`), `{year}` (= `{tahun}`), plus `{code}`, `{day}`,
/// `{kontrak_id}`, `{id_pekerjaan}`.
pub(crate) fn format_nomor(
    template: Option<&str>,
    code: &str,
    tanggal: NaiveDate,
    tahun_anggaran: i64,
    sequence: i64,
    kontrak_id: Option<i64>,
    id_pekerjaan: Option<i64>,
) -> String {
    const ROMAWI: [&str; 12] = [
        "I", "II", "III", "IV", "V", "VI", "VII", "VIII", "IX", "X", "XI", "XII",
    ];
    let template = template
        .filter(|t| !t.trim().is_empty())
        .unwrap_or(TEMPLATE_DEFAULT);
    let tahun = tahun_anggaran.to_string();
    template
        .replace("{sequence}", &format!("{sequence:03}"))
        .replace("{nomor_urut_surat}", &sequence.to_string())
        .replace("{code}", code)
        .replace("{year}", &tahun)
        .replace("{tahun}", &tahun)
        .replace("{month}", ROMAWI[(tanggal.month() - 1) as usize])
        .replace("{bulan}", ROMAWI[(tanggal.month() - 1) as usize])
        .replace("{day}", &format!("{:02}", tanggal.day()))
        .replace(
            "{kontrak_id}",
            &kontrak_id.map(|v| v.to_string()).unwrap_or_default(),
        )
        .replace(
            "{id_pekerjaan}",
            &id_pekerjaan.map(|v| v.to_string()).unwrap_or_default(),
        )
}

/// Ambil nomor urut berikutnya dari deret bersama tahun itu di dalam transaksi
/// pemanggil: kunci baris deret, urutan dari lantai + 1 (PR #115), counter
/// hanya naik. Pemanggil yang mengisi nomor manual tetap membakar urutan ini,
/// sama seperti perilaku surat/register sekarang.
pub(crate) async fn ambil_urutan_tx(
    conn: &mut MySqlConnection,
    tahun: i64,
) -> Result<i64, sqlx::Error> {
    let counter = kunci_deret_tahun(conn, tahun).await?;
    let lantai = lantai_deret_tahun(conn, tahun, counter).await?;
    let sequence = lantai + 1;
    naikkan_counter_tx(conn, tahun, sequence).await?;
    Ok(sequence)
}

/// Kunci baris deret tahun itu dan naikkan counter ke `sequence` bila lebih
/// tinggi. Untuk sequence manual register yang mengisi celah lama: counter
/// tidak pernah mundur.
pub(crate) async fn kunci_dan_naikkan_counter_tx(
    conn: &mut MySqlConnection,
    tahun: i64,
    sequence: i64,
) -> Result<(), sqlx::Error> {
    kunci_deret_tahun(conn, tahun).await?;
    naikkan_counter_tx(conn, tahun, sequence).await
}

async fn naikkan_counter_tx(
    conn: &mut MySqlConnection,
    tahun: i64,
    sequence: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO tbl_document_sequences (year, type, last_number) VALUES (?, 'berita-acara', ?) \
         ON DUPLICATE KEY UPDATE last_number = GREATEST(last_number, VALUES(last_number))",
    )
    .bind(tahun)
    .bind(sequence)
    .execute(conn)
    .await?;
    Ok(())
}

/// Catat satu nomor aktif ke ledger di dalam transaksi pemanggil.
pub(crate) async fn catat_tx(
    conn: &mut MySqlConnection,
    catatan: &Catatan,
) -> Result<i64, CatatError> {
    let hasil = sqlx::query(
        "INSERT INTO tbl_penomoran_ledger (tahun_anggaran, sequence_number, nomor, type_id, modul, \
         pekerjaan_id, kontrak_id, ref_id, ref_type, perihal, tanggal_dokumen, status, created_by, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'aktif', ?, NOW(), NOW())",
    )
    .bind(catatan.tahun_anggaran)
    .bind(catatan.sequence_number)
    .bind(&catatan.nomor)
    .bind(catatan.type_id)
    .bind(catatan.modul)
    .bind(catatan.pekerjaan_id)
    .bind(catatan.kontrak_id)
    .bind(catatan.ref_id)
    .bind(&catatan.ref_type)
    .bind(&catatan.perihal)
    .bind(catatan.tanggal_dokumen)
    .bind(catatan.created_by)
    .execute(conn)
    .await
    .map_err(|e| match CatatError::from(e) {
        CatatError::Duplikat(_) => CatatError::Duplikat(catatan.nomor.clone()),
        lain => lain,
    })?;
    Ok(hasil.last_insert_id() as i64)
}

/// Sinkronkan baris ledger milik satu baris modul sesudah modul itu diubah.
/// Baris `batal` tidak dihidupkan lagi. Bila belum ada baris ledger (baris
/// modul dibuat lewat jalur yang belum dual-write), baris aktif baru dibuat.
/// Bentrok dengan baris aktif lain menjadi `CatatError::Duplikat`.
pub(crate) async fn sinkron_tx(
    conn: &mut MySqlConnection,
    catatan: &Catatan,
) -> Result<(), CatatError> {
    let hasil = sqlx::query(
        "UPDATE tbl_penomoran_ledger SET tahun_anggaran = ?, sequence_number = ?, nomor = ?, type_id = ?, \
         pekerjaan_id = ?, kontrak_id = COALESCE(?, kontrak_id), ref_type = COALESCE(?, ref_type), perihal = ?, tanggal_dokumen = ?, updated_at = NOW() \
         WHERE modul = ? AND ref_id = ? AND status <> 'batal'",
    )
    .bind(catatan.tahun_anggaran)
    .bind(catatan.sequence_number)
    .bind(&catatan.nomor)
    .bind(catatan.type_id)
    .bind(catatan.pekerjaan_id)
    .bind(catatan.kontrak_id)
    .bind(&catatan.ref_type)
    .bind(&catatan.perihal)
    .bind(catatan.tanggal_dokumen)
    .bind(catatan.modul)
    .bind(catatan.ref_id)
    .execute(&mut *conn)
    .await
    .map_err(|e| match CatatError::from(e) {
        CatatError::Duplikat(_) => CatatError::Duplikat(catatan.nomor.clone()),
        lain => lain,
    })?;
    if hasil.rows_affected() == 0 {
        // Baris ledger bisa saja ada tetapi sudah batal: jangan buat baris baru
        // dan jangan hidupkan lagi, nomor batal tetap batal.
        let ada: i64 = sqlx::query_scalar(
            "SELECT CAST(COUNT(*) AS SIGNED) FROM tbl_penomoran_ledger WHERE modul = ? AND ref_id = ?",
        )
        .bind(catatan.modul)
        .bind(catatan.ref_id)
        .fetch_one(&mut *conn)
        .await
        .map_err(CatatError::from)?;
        if ada == 0 {
            catat_tx(conn, catatan).await?;
        }
    }
    Ok(())
}

/// Tandai baris ledger milik satu baris modul sebagai batal. Baris ledger
/// tidak dihapus. Dipakai saat baris modulnya dihapus.
pub(crate) async fn batalkan_ref_tx(
    conn: &mut MySqlConnection,
    modul: &str,
    ref_id: i64,
    alasan: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE tbl_penomoran_ledger SET status = 'batal', alasan_batal = ?, updated_at = NOW() \
         WHERE modul = ? AND ref_id = ? AND status <> 'batal'",
    )
    .bind(alasan)
    .bind(modul)
    .bind(ref_id)
    .execute(conn)
    .await?;
    Ok(())
}

/// Tandai batal baris ledger aktif milik satu rujukan dengan teks nomor
/// tertentu (nomor lama yang diganti/dikosongkan). Baris tidak dihapus dan
/// urutannya tidak dipakai ulang. Berlaku ke depan saja: baris yatim lama
/// yang tidak lagi terhubung ke rujukan tidak disentuh.
pub(crate) async fn batalkan_nomor_ref_tx(
    conn: &mut MySqlConnection,
    modul: &str,
    ref_id: i64,
    nomor: &str,
    alasan: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE tbl_penomoran_ledger SET status = 'batal', alasan_batal = ?, updated_at = NOW() \
         WHERE modul = ? AND ref_id = ? AND nomor = ? AND status = 'aktif'",
    )
    .bind(alasan)
    .bind(modul)
    .bind(ref_id)
    .bind(nomor)
    .execute(conn)
    .await?;
    Ok(())
}

/// Template nomor otomatis wajib memuat token urutan. Dipakai validasi master
/// tipe untuk simpan baru/ubah saja; template existing tidak divalidasi ulang.
pub(crate) fn template_punya_urutan(template: Option<&str>) -> bool {
    template.is_some_and(|t| t.contains("{sequence}") || t.contains("{nomor_urut_surat}"))
}

/// Tahun dari akhiran teks nomor (`.../2026`), atau `fallback` bila tidak ada.
pub(crate) fn tahun_dari_nomor(nomor: &str, fallback: i64) -> i64 {
    nomor
        .rsplit('/')
        .next()
        .and_then(|seg| seg.trim().parse::<i64>().ok())
        .filter(|t| (2000..=2100).contains(t))
        .unwrap_or(fallback)
}

/// Tautkan nomor ke baris ledger aktif yang sudah ada (mis. reservasi dari
/// tombol Buat nomor), atau catat manual baru bila belum tercatat. Bentrok
/// dengan baris aktif milik kontrak/ref lain menjadi `CatatError::Duplikat`.
/// Dipakai simpan kontrak/addendum/NPHD untuk nilai baru atau berubah saja;
/// nilai existing yang tidak berubah tidak lewat sini.
pub(crate) async fn taut_atau_catat_manual_tx(
    conn: &mut MySqlConnection,
    catatan: &Catatan,
) -> Result<i64, CatatError> {
    // Reservasi otomatis tercatat di tahun anggaran aktif, sedangkan catatan
    // manual ini memakai tahun tanggal dokumen; keduanya bisa beda tahun
    // (dokumen Desember dinomori sesudah ganti tahun anggaran). Baris aktif
    // berurutan deret dengan teks sama karena itu ikut dicari supaya
    // reservasi tertaut, bukan tercatat ganda sebagai manual. Baris manual
    // tahun lain tidak ikut: cek duplikat manual tetap per tahun dokumen.
    let ada = sqlx::query(
        "SELECT CAST(id AS SIGNED) AS id, CAST(kontrak_id AS SIGNED) AS kontrak_id, \
         CAST(ref_id AS SIGNED) AS ref_id, modul FROM tbl_penomoran_ledger \
         WHERE nomor = ? AND status = 'aktif' \
         AND (tahun_anggaran = ? OR sequence_number IS NOT NULL) \
         ORDER BY (tahun_anggaran = ?) DESC, (sequence_number IS NOT NULL) DESC, id \
         LIMIT 1",
    )
    .bind(&catatan.nomor)
    .bind(catatan.tahun_anggaran)
    .bind(catatan.tahun_anggaran)
    .fetch_optional(&mut *conn)
    .await
    .map_err(CatatError::from)?;
    let Some(row) = ada else {
        return catat_tx(conn, catatan).await;
    };
    let id: i64 = row.try_get("id").map_err(|e| CatatError::Db(e))?;
    let kontrak_lama: Option<i64> = row.try_get("kontrak_id").map_err(CatatError::Db)?;
    let ref_lama: Option<i64> = row.try_get("ref_id").map_err(CatatError::Db)?;
    let modul_lama: String = row.try_get("modul").map_err(CatatError::Db)?;
    let bentrok_kontrak =
        matches!((kontrak_lama, catatan.kontrak_id), (Some(a), Some(b)) if a != b);
    let bentrok_ref = modul_lama == catatan.modul
        && matches!((ref_lama, catatan.ref_id), (Some(a), Some(b)) if a != b);
    if bentrok_kontrak || bentrok_ref {
        return Err(CatatError::Duplikat(catatan.nomor.clone()));
    }
    sqlx::query(
        "UPDATE tbl_penomoran_ledger SET kontrak_id = COALESCE(kontrak_id, ?),          pekerjaan_id = COALESCE(pekerjaan_id, ?), ref_id = COALESCE(ref_id, ?),          ref_type = COALESCE(ref_type, ?),          perihal = COALESCE(perihal, ?), tanggal_dokumen = COALESCE(tanggal_dokumen, ?),          updated_at = NOW() WHERE id = ?",
    )
    .bind(catatan.kontrak_id)
    .bind(catatan.pekerjaan_id)
    .bind(catatan.ref_id)
    .bind(&catatan.ref_type)
    .bind(&catatan.perihal)
    .bind(catatan.tanggal_dokumen)
    .bind(id)
    .execute(&mut *conn)
    .await
    .map_err(CatatError::from)?;
    Ok(id)
}

const SELECT_LEDGER: &str = "SELECT CAST(l.id AS SIGNED) AS id, CAST(l.tahun_anggaran AS SIGNED) AS tahun_anggaran, \
    CAST(l.sequence_number AS SIGNED) AS sequence_number, l.nomor, CAST(l.type_id AS SIGNED) AS type_id, \
    t.code AS type_code, t.name AS type_name, l.modul, CAST(l.pekerjaan_id AS SIGNED) AS pekerjaan_id, \
    CAST(l.kontrak_id AS SIGNED) AS kontrak_id, CAST(l.ref_id AS SIGNED) AS ref_id, l.ref_type, l.perihal, \
    DATE_FORMAT(l.tanggal_dokumen, '%Y-%m-%d') AS tanggal_dokumen, l.status, l.alasan_batal, \
    CAST(l.created_by AS SIGNED) AS created_by, \
    DATE_FORMAT(l.created_at, '%Y-%m-%d %H:%i:%s') AS created_at, \
    DATE_FORMAT(l.updated_at, '%Y-%m-%d %H:%i:%s') AS updated_at \
    FROM tbl_penomoran_ledger l LEFT JOIN tbl_document_types t ON t.id = l.type_id";

fn ledger_json(row: &sqlx::mysql::MySqlRow) -> Result<Value, ApiError> {
    Ok(json!({
        "id": row.try_get::<i64, _>("id").map_err(internal)?,
        "tahun_anggaran": row.try_get::<i64, _>("tahun_anggaran").map_err(internal)?,
        "sequence_number": row.try_get::<Option<i64>, _>("sequence_number").map_err(internal)?,
        "nomor": row.try_get::<String, _>("nomor").map_err(internal)?,
        "type_id": row.try_get::<Option<i64>, _>("type_id").map_err(internal)?,
        "type_code": row.try_get::<Option<String>, _>("type_code").map_err(internal)?,
        "type_name": row.try_get::<Option<String>, _>("type_name").map_err(internal)?,
        "modul": row.try_get::<String, _>("modul").map_err(internal)?,
        "pekerjaan_id": row.try_get::<Option<i64>, _>("pekerjaan_id").map_err(internal)?,
        "kontrak_id": row.try_get::<Option<i64>, _>("kontrak_id").map_err(internal)?,
        "ref_id": row.try_get::<Option<i64>, _>("ref_id").map_err(internal)?,
        "ref_type": row.try_get::<Option<String>, _>("ref_type").map_err(internal)?,
        "perihal": row.try_get::<Option<String>, _>("perihal").map_err(internal)?,
        "tanggal_dokumen": row.try_get::<Option<String>, _>("tanggal_dokumen").map_err(internal)?,
        "status": row.try_get::<String, _>("status").map_err(internal)?,
        "alasan_batal": row.try_get::<Option<String>, _>("alasan_batal").map_err(internal)?,
        "created_by": row.try_get::<Option<i64>, _>("created_by").map_err(internal)?,
        "created_at": row.try_get::<Option<String>, _>("created_at").map_err(internal)?,
        "updated_at": row.try_get::<Option<String>, _>("updated_at").map_err(internal)?,
    }))
}

enum Arg {
    Int(i64),
    Text(String),
}

/// Filter id positif dari query (`kontrak_id`/`pekerjaan_id`). Kosong berarti
/// tanpa filter; nilai yang bukan id positif adalah error validasi, bukan
/// diabaikan diam-diam.
fn filter_id_positif(
    query: &HashMap<String, String>,
    kunci: &str,
    errors: &mut BTreeMap<String, Vec<String>>,
) -> Option<i64> {
    match query.get(kunci).map(|s| s.trim()).filter(|s| !s.is_empty()) {
        Some(s) => match s.parse::<i64>().ok().filter(|id| *id > 0) {
            Some(id) => Some(id),
            None => {
                gagal(errors, kunci, "Id harus bilangan bulat positif.");
                None
            }
        },
        None => None,
    }
}

/// Urutan daftar ledger. Query berfilter kontrak/pekerjaan dipakai mengambil
/// nomor existing terbaru satu kontrak/pekerjaan: baris manual sequence-nya
/// NULL, jadi urutan tahun/sequence bisa mendahulukan baris lama; `id DESC`
/// menjamin baris tercatat paling akhir yang pertama. Tanpa filter id,
/// urutan menu Penomoran tetap seperti semula.
fn urutan_ledger(ada_filter_id: bool) -> &'static str {
    if ada_filter_id {
        "l.id DESC"
    } else {
        "l.tahun_anggaran DESC, l.sequence_number DESC, l.id DESC"
    }
}

/// `GET /api/penomoran`: daftar ledger dengan filter dan ringkasan per tahun.
pub async fn index(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    require_auth(&state, &headers).await?;
    let mut errors = BTreeMap::new();

    let tahun = match query
        .get("tahun_anggaran")
        .or_else(|| query.get("tahun"))
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        Some(s) => match s.parse::<i64>().ok().filter(|t| (2000..=2100).contains(t)) {
            Some(t) => Some(t),
            None => {
                gagal(
                    &mut errors,
                    "tahun_anggaran",
                    "Tahun anggaran harus antara 2000 dan 2100.",
                );
                None
            }
        },
        None => None,
    };
    let modul = match query
        .get("modul")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        Some(m) if MODUL.contains(&m) => Some(m.to_string()),
        Some(_) => {
            gagal(&mut errors, "modul", "Modul tidak dikenal.");
            None
        }
        None => None,
    };
    let status = match query
        .get("status")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        Some(s) if STATUS.contains(&s) => Some(s.to_string()),
        Some(_) => {
            gagal(&mut errors, "status", "Status tidak dikenal.");
            None
        }
        None => None,
    };
    let kontrak_id = filter_id_positif(&query, "kontrak_id", &mut errors);
    let pekerjaan_id = filter_id_positif(&query, "pekerjaan_id", &mut errors);
    if !errors.is_empty() {
        return Err(ApiError::validation(VALIDATION_MESSAGE, errors));
    }

    let page = query
        .get("page")
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(1)
        .max(1);
    let per_page = query
        .get("per_page")
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(PER_PAGE_DEFAULT)
        .clamp(1, PER_PAGE_MAX);

    let mut clauses: Vec<String> = Vec::new();
    let mut args: Vec<Arg> = Vec::new();
    if let Some(t) = tahun {
        clauses.push("l.tahun_anggaran = ?".into());
        args.push(Arg::Int(t));
    }
    if let Some(m) = &modul {
        clauses.push("l.modul = ?".into());
        args.push(Arg::Text(m.clone()));
    }
    if let Some(s) = &status {
        clauses.push("l.status = ?".into());
        args.push(Arg::Text(s.clone()));
    }
    if let Some(id) = kontrak_id {
        clauses.push("l.kontrak_id = ?".into());
        args.push(Arg::Int(id));
    }
    if let Some(id) = pekerjaan_id {
        clauses.push("l.pekerjaan_id = ?".into());
        args.push(Arg::Int(id));
    }
    if let Some(cari) = query
        .get("search")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        clauses.push("(l.nomor LIKE ? OR l.perihal LIKE ?)".into());
        let pola = format!("%{cari}%");
        args.extend([Arg::Text(pola.clone()), Arg::Text(pola)]);
    }
    let where_sql = if clauses.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", clauses.join(" AND "))
    };

    let sql_hitung =
        format!("SELECT CAST(COUNT(*) AS SIGNED) FROM tbl_penomoran_ledger l{where_sql}");
    let mut hitung = sqlx::query_scalar::<_, i64>(&sql_hitung);
    for a in &args {
        hitung = match a {
            Arg::Int(i) => hitung.bind(*i),
            Arg::Text(s) => hitung.bind(s.clone()),
        };
    }
    let total = hitung.fetch_one(&state.pool).await.map_err(internal)?;

    let urutan = urutan_ledger(kontrak_id.is_some() || pekerjaan_id.is_some());
    let sql = format!("{SELECT_LEDGER}{where_sql} ORDER BY {urutan} LIMIT ? OFFSET ?");
    let mut ambil = sqlx::query(&sql);
    for a in &args {
        ambil = match a {
            Arg::Int(i) => ambil.bind(*i),
            Arg::Text(s) => ambil.bind(s.clone()),
        };
    }
    let rows = ambil
        .bind(per_page as i64)
        .bind(((page - 1) * per_page) as i64)
        .fetch_all(&state.pool)
        .await
        .map_err(internal)?;
    let data = rows
        .iter()
        .map(ledger_json)
        .collect::<Result<Vec<_>, _>>()?;
    let last_page = ((total as u64).div_ceil(per_page as u64)).max(1);

    let mut conn = state.pool.acquire().await.map_err(internal)?;
    let tahun_aktif = tahun_anggaran_aktif(&mut conn).await.map_err(internal)?;
    drop(conn);

    // Ringkasan per tahun anggaran: posisi counter deret bersama dan jumlah
    // baris ledger per status. Tahun yang hanya ada di counter ikut tampil,
    // begitu juga tahun anggaran aktif walaupun deretnya belum pernah dipakai.
    let ringkasan_rows = sqlx::query(
        "SELECT CAST(y.tahun AS SIGNED) AS tahun_anggaran, \
         CAST((SELECT last_number FROM tbl_document_sequences s WHERE s.year = y.tahun AND s.type = 'berita-acara') AS SIGNED) AS counter, \
         CAST((SELECT COUNT(*) FROM tbl_penomoran_ledger l WHERE l.tahun_anggaran = y.tahun) AS SIGNED) AS total, \
         CAST((SELECT COUNT(*) FROM tbl_penomoran_ledger l WHERE l.tahun_anggaran = y.tahun AND l.status = 'aktif') AS SIGNED) AS aktif, \
         CAST((SELECT COUNT(*) FROM tbl_penomoran_ledger l WHERE l.tahun_anggaran = y.tahun AND l.status = 'batal') AS SIGNED) AS batal, \
         CAST((SELECT COUNT(*) FROM tbl_penomoran_ledger l WHERE l.tahun_anggaran = y.tahun AND l.status = 'legacy') AS SIGNED) AS legacy, \
         CAST((SELECT COUNT(*) FROM tbl_penomoran_ledger l WHERE l.tahun_anggaran = y.tahun AND l.status = 'perlu_cek') AS SIGNED) AS perlu_cek \
         FROM (SELECT tahun_anggaran AS tahun FROM tbl_penomoran_ledger \
               UNION SELECT year FROM tbl_document_sequences WHERE type = 'berita-acara' \
               UNION SELECT ? AS tahun) y \
         ORDER BY y.tahun DESC",
    )
    .bind(tahun_aktif)
    .fetch_all(&state.pool)
    .await
    .map_err(internal)?;
    let mut ringkasan = Vec::with_capacity(ringkasan_rows.len());
    for r in &ringkasan_rows {
        ringkasan.push(json!({
            "tahun_anggaran": r.try_get::<i64, _>("tahun_anggaran").map_err(internal)?,
            "counter": r.try_get::<Option<i64>, _>("counter").map_err(internal)?,
            "total": r.try_get::<i64, _>("total").map_err(internal)?,
            "aktif": r.try_get::<i64, _>("aktif").map_err(internal)?,
            "batal": r.try_get::<i64, _>("batal").map_err(internal)?,
            "legacy": r.try_get::<i64, _>("legacy").map_err(internal)?,
            "perlu_cek": r.try_get::<i64, _>("perlu_cek").map_err(internal)?,
        }));
    }

    // Riwayat ganti tahun anggaran dari audit `app_settings` yang sudah ada:
    // siapa, kapan, dari tahun berapa ke berapa. Nilai lama/baru hanya
    // diambil bila berbentuk tahun yang masuk akal. Kolom JSON di-CAST ke
    // CHAR seperti audit_logs.rs: decode JSON MySQL langsung ke String
    // gagal dan .ok() di bawah menelan errornya, sehingga baris riwayat
    // tersaring keluar dan tabelnya tampil kosong.
    let riwayat_rows = sqlx::query(
        "SELECT CAST(a.user_id AS SIGNED) AS user_id, u.name AS user_name, \
         DATE_FORMAT(a.created_at, '%Y-%m-%d %H:%i:%s') AS created_at, \
         CAST(a.old_values AS CHAR) AS old_values, \
         CAST(a.new_values AS CHAR) AS new_values \
         FROM tbl_audit_logs a \
         JOIN app_settings s ON s.`key` = 'tahun_anggaran' AND a.auditable_id = s.id \
         LEFT JOIN users u ON u.id = a.user_id \
         WHERE a.auditable_type = ? \
         ORDER BY a.id DESC LIMIT 50",
    )
    .bind("App\\Models\\AppSetting")
    .fetch_all(&state.pool)
    .await
    .map_err(internal)?;
    let mut riwayat = Vec::new();
    for r in &riwayat_rows {
        let nilai = |kolom: &str| -> Option<i64> {
            let teks: Option<String> = r.try_get(kolom).ok().flatten();
            let v: Value = serde_json::from_str(teks.as_deref()?).ok()?;
            parse_tahun_anggaran(v.get("value")?.as_str())
        };
        let (dari, ke) = (nilai("old_values"), nilai("new_values"));
        if dari.is_none() && ke.is_none() {
            continue;
        }
        riwayat.push(json!({
            "user_id": r.try_get::<Option<i64>, _>("user_id").map_err(internal)?,
            "user_name": r.try_get::<Option<String>, _>("user_name").map_err(internal)?,
            "dari": dari,
            "ke": ke,
            "created_at": r.try_get::<Option<String>, _>("created_at").map_err(internal)?,
        }));
    }

    Ok(Json(json!({
        "data": data,
        "meta": { "page": page, "per_page": per_page, "total": total, "last_page": last_page },
        "tahun_anggaran_aktif": tahun_aktif,
        "ringkasan": ringkasan,
        "riwayat_tahun_anggaran": riwayat,
    })))
}

/// `POST /api/penomoran/{id}/batal`, body `{alasan}` opsional untuk pembuat
/// sendiri dan wajib untuk admin membatalkan milik orang lain. Hanya menandai
/// baris ledger; baris modul asal tidak diubah atau dihapus.
pub async fn batal(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    let id: i64 = id.parse().map_err(|_| ApiError::not_found())?;

    let mut errors = BTreeMap::new();
    let alasan = match normalize(body.get("alasan").cloned().unwrap_or(Value::Null)) {
        Value::String(s) if s.chars().count() <= MAX_ALASAN_BATAL => Some(s),
        Value::String(_) => {
            gagal(&mut errors, "alasan", "Alasan batal maksimal 500 karakter.");
            None
        }
        _ => Some("Dibatalkan sebelum dipakai".to_string()),
    };
    if !errors.is_empty() {
        return Err(ApiError::validation(VALIDATION_MESSAGE, errors));
    }
    let alasan = alasan.unwrap_or_default();

    let baris = sqlx::query(
        "SELECT status, CAST(created_by AS SIGNED) AS created_by FROM tbl_penomoran_ledger WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(&state.pool)
    .await
    .map_err(internal)?;
    let Some(baris) = baris else {
        return Err(ApiError::not_found());
    };
    let status: String = baris.try_get("status").map_err(internal)?;
    let created_by: Option<i64> = baris.try_get("created_by").map_err(internal)?;
    let roles = auth::login::roles_of(&state.pool, user.user_id)
        .await
        .map_err(internal)?;
    let admin = roles.iter().any(|(_, n)| n == "admin");
    if !admin && created_by != Some(user.user_id as i64) {
        return Err(ApiError::new(
            axum::http::StatusCode::FORBIDDEN,
            "Nomor ini hanya dapat dibatalkan oleh pembuatnya atau admin.",
        ));
    }
    if status == "batal" {
        let mut errors = BTreeMap::new();
        gagal(&mut errors, "status", "Nomor ini sudah berstatus batal.");
        return Err(ApiError::validation(VALIDATION_MESSAGE, errors));
    }

    sqlx::query(
        "UPDATE tbl_penomoran_ledger SET status = 'batal', alasan_batal = ?, updated_at = NOW() WHERE id = ?",
    )
    .bind(&alasan)
    .bind(id)
    .execute(&state.pool)
    .await
    .map_err(internal)?;

    let row = sqlx::query(&format!("{SELECT_LEDGER} WHERE l.id = ?"))
        .bind(id)
        .fetch_one(&state.pool)
        .await
        .map_err(internal)?;
    Ok(Json(json!({ "data": ledger_json(&row)? })).into_response())
}

fn teks(body: &Value, field: &str) -> Option<String> {
    match normalize(body.get(field).cloned().unwrap_or(Value::Null)) {
        Value::String(s) => Some(s),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn id_positif(body: &Value, field: &str) -> Option<i64> {
    body.get(field)
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
        })
        .filter(|v| *v > 0)
}

fn tanggal_body(body: &Value, errors: &mut BTreeMap<String, Vec<String>>) -> NaiveDate {
    match teks(body, "tanggal").or_else(|| teks(body, "tanggal_dokumen")) {
        None => Utc::now().date_naive(),
        Some(s) => NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d").unwrap_or_else(|_| {
            gagal(errors, "tanggal", "Tanggal harus berformat YYYY-MM-DD.");
            Utc::now().date_naive()
        }),
    }
}

fn modul_body(body: &Value, errors: &mut BTreeMap<String, Vec<String>>) -> &'static str {
    match teks(body, "modul").as_deref() {
        None => "manual",
        Some(m) => match MODUL.iter().find(|x| **x == m) {
            Some(m) => m,
            None => {
                gagal(errors, "modul", "Modul tidak dikenal.");
                "manual"
            }
        },
    }
}

struct TipeDokumen {
    id: i64,
    code: String,
    format_template: Option<String>,
}

async fn cari_tipe(
    conn: &mut MySqlConnection,
    body: &Value,
    wajib: bool,
    errors: &mut BTreeMap<String, Vec<String>>,
) -> Result<Option<TipeDokumen>, ApiError> {
    let type_id = id_positif(body, "type_id");
    let code = teks(body, "code").or_else(|| teks(body, "type_code"));
    if type_id.is_none() && code.is_none() {
        if wajib {
            gagal(
                errors,
                "code",
                "Jenis dokumen (type_id atau code) wajib diisi.",
            );
        }
        return Ok(None);
    }
    let row = match type_id {
        Some(id) => {
            sqlx::query(
                "SELECT CAST(id AS SIGNED) AS id, code, format_template FROM tbl_document_types WHERE id = ?",
            )
            .bind(id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(internal)?
        }
        None => {
            sqlx::query(
                "SELECT CAST(id AS SIGNED) AS id, code, format_template FROM tbl_document_types WHERE code = ?",
            )
            .bind(code.unwrap_or_default())
            .fetch_optional(&mut *conn)
            .await
            .map_err(internal)?
        }
    };
    match row {
        Some(r) => Ok(Some(TipeDokumen {
            id: r.try_get("id").map_err(internal)?,
            code: r.try_get("code").map_err(internal)?,
            format_template: r.try_get("format_template").map_err(internal)?,
        })),
        None => {
            gagal(
                errors,
                "code",
                "Jenis dokumen tidak ditemukan di Master Tipe Dokumen.",
            );
            Ok(None)
        }
    }
}

fn duplikat_ke_api(nomor: &str) -> ApiError {
    let mut errors = BTreeMap::new();
    gagal(
        &mut errors,
        "nomor",
        &format!("Nomor {nomor} sudah tercatat aktif pada tahun yang sama."),
    );
    ApiError::validation(VALIDATION_MESSAGE, errors)
}

/// `POST /api/penomoran/ambil`: reservasi nomor otomatis satu pintu. Urutan
/// diambil dari deret bersama tahun anggaran aktif (lantai + 1, hanya naik;
/// tahun baru tanpa baris deret mulai 1), token tahun template memakai tahun
/// anggaran aktif, dan nomor langsung tercatat aktif di ledger dengan
/// `tanggal_dokumen` asli. Parameter tahun di body tidak dipakai, jadi tahun
/// lama yang sudah terkunci tidak bisa ditembus. Form yang batal
/// membatalkan reservasi lewat endpoint batal.
pub async fn ambil(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    let mut errors = BTreeMap::new();
    let tanggal = tanggal_body(&body, &mut errors);
    let modul = modul_body(&body, &mut errors);
    let mut tx = state.pool.begin().await.map_err(internal)?;
    let tipe = cari_tipe(&mut tx, &body, true, &mut errors).await?;
    if !errors.is_empty() {
        return Err(ApiError::validation(VALIDATION_MESSAGE, errors));
    }
    let Some(tipe) = tipe else {
        return Err(ApiError::validation(VALIDATION_MESSAGE, errors));
    };
    let tahun = tahun_anggaran_aktif(&mut tx).await.map_err(internal)?;
    let sequence = ambil_urutan_tx(&mut tx, tahun).await.map_err(internal)?;
    let pekerjaan_id = id_positif(&body, "pekerjaan_id");
    let kontrak_id = id_positif(&body, "kontrak_id");
    let nomor = format_nomor(
        tipe.format_template.as_deref(),
        &tipe.code,
        tanggal,
        tahun,
        sequence,
        kontrak_id,
        pekerjaan_id,
    );
    let catatan = Catatan {
        tahun_anggaran: tahun,
        sequence_number: Some(sequence),
        nomor: nomor.clone(),
        type_id: Some(tipe.id),
        modul,
        pekerjaan_id,
        kontrak_id,
        ref_id: id_positif(&body, "ref_id"),
        ref_type: None,
        perihal: teks(&body, "perihal"),
        tanggal_dokumen: Some(tanggal),
        created_by: Some(user.user_id),
    };
    let ledger_id = match catat_tx(&mut tx, &catatan).await {
        Ok(id) => id,
        Err(CatatError::Duplikat(n)) => return Err(duplikat_ke_api(&n)),
        Err(CatatError::Db(e)) => return Err(internal(e)),
    };
    tx.commit().await.map_err(internal)?;
    let data = json!({
        "ledger_id": ledger_id,
        "id": ledger_id,
        "nomor": nomor,
        "sequence_number": sequence,
        "tahun_anggaran": tahun,
        "type_id": tipe.id,
        "code": tipe.code,
        "modul": modul,
        "status": "aktif",
    });
    Ok(Json(json!({ "data": data.clone(), "ledger_id": ledger_id, "nomor": data["nomor"], "sequence_number": sequence, "tahun_anggaran": tahun })).into_response())
}

/// `POST /api/penomoran/manual`: catat nomor ketik bebas tanpa mengambil
/// urutan deret. Tahun anggaran ledger ikut tahun tanggal dokumen (bukan
/// tahun anggaran aktif dan bukan akhiran teks nomor), dan ditolak 422 bila
/// teks nomor sudah aktif di tahun dokumen itu.
pub async fn manual(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    let mut errors = BTreeMap::new();
    let tanggal = tanggal_body(&body, &mut errors);
    let modul = modul_body(&body, &mut errors);
    let nomor = match teks(&body, "nomor") {
        Some(n) if n.chars().count() <= 255 => Some(n),
        Some(_) => {
            gagal(&mut errors, "nomor", "Nomor maksimal 255 karakter.");
            None
        }
        None => {
            gagal(&mut errors, "nomor", "Nomor wajib diisi.");
            None
        }
    };
    let mut tx = state.pool.begin().await.map_err(internal)?;
    let tipe = cari_tipe(&mut tx, &body, false, &mut errors).await?;
    if !errors.is_empty() {
        return Err(ApiError::validation(VALIDATION_MESSAGE, errors));
    }
    let nomor = nomor.unwrap_or_default();
    let tahun = tanggal.year() as i64;
    let catatan = Catatan {
        tahun_anggaran: tahun,
        sequence_number: None,
        nomor: nomor.clone(),
        type_id: tipe.as_ref().map(|t| t.id),
        modul,
        pekerjaan_id: id_positif(&body, "pekerjaan_id"),
        kontrak_id: id_positif(&body, "kontrak_id"),
        ref_id: id_positif(&body, "ref_id"),
        ref_type: None,
        perihal: teks(&body, "perihal"),
        tanggal_dokumen: Some(tanggal),
        created_by: Some(user.user_id),
    };
    let ledger_id = match catat_tx(&mut tx, &catatan).await {
        Ok(id) => id,
        Err(CatatError::Duplikat(n)) => return Err(duplikat_ke_api(&n)),
        Err(CatatError::Db(e)) => return Err(internal(e)),
    };
    tx.commit().await.map_err(internal)?;
    let data = json!({
        "ledger_id": ledger_id,
        "id": ledger_id,
        "nomor": nomor,
        "sequence_number": Value::Null,
        "tahun_anggaran": tahun,
        "modul": modul,
        "status": "aktif",
    });
    Ok(Json(json!({ "data": data.clone(), "ledger_id": ledger_id, "nomor": data["nomor"], "tahun_anggaran": tahun })).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tgl(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    #[test]
    fn template_dan_tahun_dari_nomor() {
        assert!(template_punya_urutan(Some("600/{sequence}/{year}")));
        assert!(template_punya_urutan(Some("{nomor_urut_surat}/AMS")));
        assert!(!template_punya_urutan(Some(
            "{sequence}/Bid.AMS/2026"
                .replace("{sequence}", "x")
                .as_str()
        )));
        assert!(!template_punya_urutan(None));
        assert_eq!(tahun_dari_nomor("900/12/KEU-SP/DPKP/2026", 2025), 2026);
        assert_eq!(tahun_dari_nomor("141/045-SKD", 2026), 2026);
    }

    #[test]
    fn parse_tahun_anggaran_hanya_tahun_masuk_akal() {
        assert_eq!(parse_tahun_anggaran(Some("2026")), Some(2026));
        assert_eq!(parse_tahun_anggaran(Some(" 2027 ")), Some(2027));
        assert_eq!(parse_tahun_anggaran(Some("")), None);
        assert_eq!(parse_tahun_anggaran(Some("abcd")), None);
        assert_eq!(parse_tahun_anggaran(Some("99")), None);
        assert_eq!(parse_tahun_anggaran(Some("1999")), None);
        assert_eq!(parse_tahun_anggaran(Some("2101")), None);
        assert_eq!(parse_tahun_anggaran(None), None);
    }

    #[test]
    fn filter_id_positif_hanya_id_benar() {
        let query = |v: Option<&str>| -> HashMap<String, String> {
            v.map(|s| HashMap::from([("kontrak_id".to_string(), s.to_string())]))
                .unwrap_or_default()
        };
        let mut errors = BTreeMap::new();
        assert_eq!(
            filter_id_positif(&query(Some("492")), "kontrak_id", &mut errors),
            Some(492)
        );
        assert_eq!(
            filter_id_positif(&query(Some(" 7 ")), "kontrak_id", &mut errors),
            Some(7)
        );
        assert_eq!(
            filter_id_positif(&query(Some("")), "kontrak_id", &mut errors),
            None
        );
        assert_eq!(
            filter_id_positif(&query(None), "kontrak_id", &mut errors),
            None
        );
        assert!(errors.is_empty());

        for tidak_valid in ["0", "-3", "abc", "1.5"] {
            let mut errors = BTreeMap::new();
            assert_eq!(
                filter_id_positif(&query(Some(tidak_valid)), "kontrak_id", &mut errors),
                None
            );
            assert!(errors.contains_key("kontrak_id"), "{tidak_valid}");
        }
    }

    #[test]
    fn urutan_ledger_filter_id_terbaru_dulu() {
        // Nomor existing satu kontrak: baris manual terbaru (id terbesar) dulu.
        assert_eq!(urutan_ledger(true), "l.id DESC");
        // Menu Penomoran tanpa filter id: urutan lama tidak berubah.
        assert_eq!(
            urutan_ledger(false),
            "l.tahun_anggaran DESC, l.sequence_number DESC, l.id DESC"
        );
    }

    #[test]
    fn dokumen_desember_sesudah_ganti_ta_memakai_token_tahun_baru() {
        // Tanggal dokumen tetap Desember 2026, token tahun ikut TA aktif 2027
        // dan urutan deret tahun baru mulai 1.
        assert_eq!(
            format_nomor(
                Some("{sequence}/{code}-AMIS/{month}/{year}"),
                "SRT",
                tgl("2026-12-20"),
                2027,
                1,
                None,
                None
            ),
            "001/SRT-AMIS/XII/2027"
        );
    }

    #[test]
    fn format_nomor_bmd_keu_sp() {
        assert_eq!(
            format_nomor(
                Some("900/{sequence}/KEU-SP/DPKP/{tahun}"),
                "BMD",
                tgl("2027-01-15"),
                2027,
                1,
                Some(42),
                Some(9)
            ),
            "900/001/KEU-SP/DPKP/2027"
        );
    }

    #[test]
    fn format_nomor_token_semua_modul() {
        assert_eq!(
            format_nomor(
                Some("602.4/SPK-ADD/PPK/DISPERKIM-AMS.{kontrak_id}.{sequence}/{tahun}"),
                "Add",
                tgl("2026-05-03"),
                2026,
                7,
                Some(42),
                Some(9)
            ),
            "602.4/SPK-ADD/PPK/DISPERKIM-AMS.42.007/2026"
        );
        assert_eq!(
            format_nomor(None, "SRT", tgl("2026-01-10"), 2026, 41, None, None),
            "41/SRT-AMIS/I/2026"
        );
        // Alias bahasa Indonesia: {bulan} sama persis dengan {month}, dan
        // template campuran Indonesia bekerja tanpa nol di depan.
        assert_eq!(
            format_nomor(
                Some("600.1.16.3/{nomor_urut_surat}/AMS/{bulan}/{tahun}"),
                "AM",
                tgl("2027-01-15"),
                2027,
                1,
                None,
                None
            ),
            "600.1.16.3/1/AMS/I/2027"
        );
        assert_eq!(
            format_nomor(
                Some("{nomor_urut_surat}/{bulan}/{tahun}"),
                "X",
                tgl("2026-12-09"),
                2026,
                12,
                None,
                None
            ),
            format_nomor(
                Some("{nomor_urut_surat}/{month}/{year}"),
                "X",
                tgl("2026-12-09"),
                2026,
                12,
                None,
                None
            )
        );
        assert_eq!(
            format_nomor(
                Some("{nomor_urut_surat}-{id_pekerjaan}-{day}-{month}"),
                "X",
                tgl("2026-12-09"),
                2026,
                12,
                None,
                Some(5)
            ),
            "12-5-09-XII"
        );
    }
}
