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
//! - `GET /api/penomoran?tahun_anggaran=&modul=&status=&search=&page=&per_page=`:
//!   daftar ledger plus ringkasan counter per tahun.
//! - `POST /api/penomoran/{id}/batal` khusus admin: tandai batal dengan alasan.
//!   Baris ledger tidak dihapus dan nomornya tidak dipakai ulang oleh deret.

use std::collections::{BTreeMap, HashMap};

use axum::{
    extract::{Path, Query, State},
    http::HeaderMap,
    response::{IntoResponse, Response},
    Json,
};
use chrono::{Datelike, NaiveDate};
use serde_json::{json, Value};
use shared::ApiError;
use sqlx::{MySqlConnection, Row};

use crate::{
    berita_acara::{kunci_deret_tahun, lantai_deret_tahun},
    media::internal,
    notifications::require_admin,
    require_auth,
    skp_jurnal::{gagal, normalize, VALIDATION_MESSAGE},
    AppState,
};

const TEMPLATE_DEFAULT: &str = "{sequence}/{code}-AMIS/{month}/{year}";
const PER_PAGE_DEFAULT: u32 = 20;
const PER_PAGE_MAX: u32 = 100;
const MAX_ALASAN_BATAL: usize = 500;
pub(crate) const MODUL: [&str; 5] = ["surat", "register", "kontrak", "addendum", "manual"];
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

/// Format nomor dari template tipe, token sama untuk semua modul:
/// `{sequence}` (3 digit), `{nomor_urut_surat}`, `{code}`, `{year}`/`{tahun}`,
/// `{month}` (romawi), `{day}`, `{kontrak_id}`, `{id_pekerjaan}`.
pub(crate) fn format_nomor(
    template: Option<&str>,
    code: &str,
    tanggal: NaiveDate,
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
    let tahun = tanggal.year().to_string();
    template
        .replace("{sequence}", &format!("{sequence:03}"))
        .replace("{nomor_urut_surat}", &sequence.to_string())
        .replace("{code}", code)
        .replace("{year}", &tahun)
        .replace("{tahun}", &tahun)
        .replace("{month}", ROMAWI[(tanggal.month() - 1) as usize])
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
         pekerjaan_id, kontrak_id, ref_id, perihal, tanggal_dokumen, status, created_by, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'aktif', ?, NOW(), NOW())",
    )
    .bind(catatan.tahun_anggaran)
    .bind(catatan.sequence_number)
    .bind(&catatan.nomor)
    .bind(catatan.type_id)
    .bind(catatan.modul)
    .bind(catatan.pekerjaan_id)
    .bind(catatan.kontrak_id)
    .bind(catatan.ref_id)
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
         pekerjaan_id = ?, kontrak_id = COALESCE(?, kontrak_id), perihal = ?, tanggal_dokumen = ?, updated_at = NOW() \
         WHERE modul = ? AND ref_id = ? AND status <> 'batal'",
    )
    .bind(catatan.tahun_anggaran)
    .bind(catatan.sequence_number)
    .bind(&catatan.nomor)
    .bind(catatan.type_id)
    .bind(catatan.pekerjaan_id)
    .bind(catatan.kontrak_id)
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

const SELECT_LEDGER: &str = "SELECT CAST(l.id AS SIGNED) AS id, CAST(l.tahun_anggaran AS SIGNED) AS tahun_anggaran, \
    CAST(l.sequence_number AS SIGNED) AS sequence_number, l.nomor, CAST(l.type_id AS SIGNED) AS type_id, \
    t.code AS type_code, t.name AS type_name, l.modul, CAST(l.pekerjaan_id AS SIGNED) AS pekerjaan_id, \
    CAST(l.kontrak_id AS SIGNED) AS kontrak_id, CAST(l.ref_id AS SIGNED) AS ref_id, l.perihal, \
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

    let sql = format!(
        "{SELECT_LEDGER}{where_sql} ORDER BY l.tahun_anggaran DESC, l.sequence_number DESC, l.id DESC LIMIT ? OFFSET ?"
    );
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

    // Ringkasan per tahun anggaran: posisi counter deret bersama dan jumlah
    // baris ledger per status. Tahun yang hanya ada di counter ikut tampil.
    let ringkasan_rows = sqlx::query(
        "SELECT CAST(y.tahun AS SIGNED) AS tahun_anggaran, \
         CAST((SELECT last_number FROM tbl_document_sequences s WHERE s.year = y.tahun AND s.type = 'berita-acara') AS SIGNED) AS counter, \
         CAST((SELECT COUNT(*) FROM tbl_penomoran_ledger l WHERE l.tahun_anggaran = y.tahun) AS SIGNED) AS total, \
         CAST((SELECT COUNT(*) FROM tbl_penomoran_ledger l WHERE l.tahun_anggaran = y.tahun AND l.status = 'aktif') AS SIGNED) AS aktif, \
         CAST((SELECT COUNT(*) FROM tbl_penomoran_ledger l WHERE l.tahun_anggaran = y.tahun AND l.status = 'batal') AS SIGNED) AS batal, \
         CAST((SELECT COUNT(*) FROM tbl_penomoran_ledger l WHERE l.tahun_anggaran = y.tahun AND l.status = 'legacy') AS SIGNED) AS legacy, \
         CAST((SELECT COUNT(*) FROM tbl_penomoran_ledger l WHERE l.tahun_anggaran = y.tahun AND l.status = 'perlu_cek') AS SIGNED) AS perlu_cek \
         FROM (SELECT tahun_anggaran AS tahun FROM tbl_penomoran_ledger \
               UNION SELECT year FROM tbl_document_sequences WHERE type = 'berita-acara') y \
         ORDER BY y.tahun DESC",
    )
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

    Ok(Json(json!({
        "data": data,
        "meta": { "page": page, "per_page": per_page, "total": total, "last_page": last_page },
        "ringkasan": ringkasan,
    })))
}

/// `POST /api/penomoran/{id}/batal` khusus admin, body `{alasan}` wajib.
/// Hanya menandai baris ledger; baris modul asal tidak diubah atau dihapus.
pub async fn batal(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    require_admin(&state.pool, user.user_id).await?;
    let id: i64 = id.parse().map_err(|_| ApiError::not_found())?;

    let mut errors = BTreeMap::new();
    let alasan = match normalize(body.get("alasan").cloned().unwrap_or(Value::Null)) {
        Value::String(s) if s.chars().count() <= MAX_ALASAN_BATAL => Some(s),
        Value::String(_) => {
            gagal(&mut errors, "alasan", "Alasan batal maksimal 500 karakter.");
            None
        }
        _ => {
            gagal(&mut errors, "alasan", "Alasan batal wajib diisi.");
            None
        }
    };
    if !errors.is_empty() {
        return Err(ApiError::validation(VALIDATION_MESSAGE, errors));
    }
    let alasan = alasan.unwrap_or_default();

    let status: Option<String> =
        sqlx::query_scalar("SELECT status FROM tbl_penomoran_ledger WHERE id = ?")
            .bind(id)
            .fetch_optional(&state.pool)
            .await
            .map_err(internal)?;
    let Some(status) = status else {
        return Err(ApiError::not_found());
    };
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

#[cfg(test)]
mod tests {
    use super::*;

    fn tgl(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    #[test]
    fn format_nomor_token_semua_modul() {
        assert_eq!(
            format_nomor(
                Some("602.4/SPK-ADD/PPK/DISPERKIM-AMS.{kontrak_id}.{sequence}/{tahun}"),
                "Add",
                tgl("2026-05-03"),
                7,
                Some(42),
                Some(9)
            ),
            "602.4/SPK-ADD/PPK/DISPERKIM-AMS.42.007/2026"
        );
        assert_eq!(
            format_nomor(None, "SRT", tgl("2026-01-10"), 41, None, None),
            "041/SRT-AMIS/I/2026"
        );
        assert_eq!(
            format_nomor(
                Some("{nomor_urut_surat}-{id_pekerjaan}-{day}-{month}"),
                "X",
                tgl("2026-12-09"),
                12,
                None,
                Some(5)
            ),
            "12-5-09-XII"
        );
    }
}
