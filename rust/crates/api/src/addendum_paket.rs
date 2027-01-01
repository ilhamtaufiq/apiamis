//! Generate paket dokumen addendum (.xlsx) dari template named ranges.
//!
//! - `GET /api/kontrak-addendums/{id}/generate-paket/prefill`: isian awal
//!   form dari data sistem (kontrak, pekerjaan, kegiatan, penyedia,
//!   `attachment_nomors`, pengaturan pejabat/tim peneliti) plus
//!   `ringkasan_cco` hasil hitung item addendum.
//! - `POST /api/kontrak-addendums/{id}/generate-paket`: unduh paket `.xlsx`
//!   terisi. Body JSON opsional berisi override form; urutan nilai
//!   form > sistem > kosong. Override tidak mengubah data addendum,
//!   `attachment_nomors`, ledger penomoran, atau `app_settings`, dan tidak
//!   menerbitkan nomor apa pun.
//!
//! Otorisasi sama dengan melihat addendum (`authorize_view_kontrak`):
//! admin, atau pengguna yang berhak atas pekerjaan kontrak (pengawas
//! terassign dan cakupan bidang/sektoral dari `access::user_can_access`).
//!
//! Template: kunci `kontrak_template_addendum_paket` (default
//! `storage/app/templates/addendum_paket_template.xlsx`, custom lewat
//! Pengaturan seperti template kontrak lain). Template custom wajib memuat
//! 69 named ranges paket addendum; yang hilang menjadi error 422 yang
//! menyebut namanya. Penulisan sel ada di [`crate::xlsx_named`]; rumus
//! template (CCO, risalah, BA) dihitung ulang aplikasi spreadsheet saat
//! berkas dibuka (`fullCalcOnLoad`).
//!
//! Paket ini dokumen resmi (surat, berita acara, adendum), jadi tidak
//! memakai footer disclaimer laporan (lihat `disclaimer`).

use std::collections::BTreeMap;

use axum::{
    body::Bytes,
    extract::{Path, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use chrono::{Datelike, NaiveDate};
use serde_json::{json, Value};
use shared::ApiError;
use sqlx::{MySqlPool, Row};

use crate::{
    format::number_like_php,
    kontrak,
    kontrak_addendum::{actor, authorize_view_kontrak, find_addendum, find_kontrak},
    kontrak_document::{self, env_or, ADDENDUM_PAKET_KEY},
    kontrak_document_data::{terbilang, MONTHS},
    mailer,
    xlsx_named::{self, CellValue, CellWrite},
    AppState,
};

const XLSX_MIME: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";

/// 69 named ranges wajib template paket addendum (tahap 1). Template custom
/// yang tidak memuat salah satunya ditolak dengan error yang jelas.
const NAMED_WAJIB: [&str; 69] = [
    "p_model",
    "p_pemda",
    "p_instansi",
    "p_alamat_instansi",
    "p_bidang",
    "p_kota",
    "p_kegiatan",
    "p_sub_kegiatan",
    "p_pekerjaan",
    "p_lokasi",
    "p_tahun_anggaran",
    "p_penyedia",
    "p_alamat_penyedia",
    "p_akta_penyedia",
    "p_direktur",
    "p_pelaksana",
    "p_nomor_kontrak_awal",
    "p_tgl_kontrak_awal",
    "p_waktu_awal",
    "p_tgl_selesai_awal",
    "p_nilai_awal_terbilang",
    "p_no_permohonan",
    "p_tgl_permohonan",
    "p_tgl_permohonan_terbilang",
    "p_alasan_perubahan",
    "p_no_undangan",
    "p_tgl_undangan",
    "p_tgl_rapat",
    "p_tgl_rapat_terbilang",
    "p_jam_rapat",
    "p_tempat_rapat",
    "p_no_ba_penelitian",
    "p_tgl_ba_penelitian",
    "p_tgl_ba_penelitian_terbilang",
    "p_sk_tim_peneliti",
    "p_dasar_sk_tim",
    "p_no_ba_cco",
    "p_tgl_ba_cco",
    "p_tgl_ba_cco_terbilang",
    "p_no_adendum",
    "p_addendum_ke",
    "p_tgl_adendum",
    "p_tgl_adendum_terbilang",
    "p_waktu_baru",
    "p_tgl_selesai_baru",
    "p_nilai_akhir_terbilang",
    "p_no_perintah",
    "p_tgl_perintah",
    "p_nama_ppk",
    "p_nip_ppk",
    "p_jabatan_ppk",
    "p_alamat_ppk",
    "p_dasar_sk_ppk",
    "p_nama_pptk",
    "p_nama_pengawas",
    "p_ketua_tim",
    "p_anggota_tim_1",
    "p_anggota_tim_2",
    "p_anggota_tim_3",
    "p_no_ba_negosiasi",
    "p_tgl_ba_negosiasi",
    "p_tgl_ba_negosiasi_terbilang",
    "p_tempat_negosiasi",
    "p_dasar_negosiasi",
    "cco_items",
    "cco_nilai_awal",
    "cco_nilai_akhir",
    "nego_items",
    "nego_total",
];

fn internal(e: impl std::fmt::Display) -> ApiError {
    ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

fn unprocessable(msg: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, msg)
}

fn bersih(value: Option<String>) -> Option<String> {
    value
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn fmt_tanggal(d: Option<NaiveDate>) -> Value {
    d.map_or(Value::Null, |d| json!(d.format("%Y-%m-%d").to_string()))
}

fn fmt_angka(v: Option<f64>) -> Value {
    v.map_or(Value::Null, number_like_php)
}

/// Tanggal Indonesia tanpa nol di depan: `4 Agustus 2026`.
fn tanggal_indo(d: NaiveDate) -> String {
    format!("{} {} {}", d.day(), MONTHS[d.month0() as usize], d.year())
}

/// Terbilang nilai rupiah tanpa desimal: `Seratus Juta Rupiah`.
fn terbilang_rupiah(nilai: f64) -> String {
    let bulat = nilai.round() as i64;
    if bulat == 0 {
        return "Nol Rupiah".to_string();
    }
    format!("{} Rupiah", terbilang(bulat))
}

/// Terbilang tanggal mengikuti gaya template:
/// `Empat Bulan Agustus Tahun Dua Ribu Dua Puluh Enam`.
fn terbilang_tanggal(d: NaiveDate) -> String {
    format!(
        "{} Bulan {} Tahun {}",
        terbilang(i64::from(d.day())),
        MONTHS[d.month0() as usize],
        terbilang(i64::from(d.year()))
    )
}

// ---------------------------------------------------------------------------
// Data paket (sistem + override form)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
struct DocNomor {
    nomor: Option<String>,
    tanggal: Option<NaiveDate>,
}

#[derive(Debug, Clone, Default)]
struct Dokumen {
    permohonan: DocNomor,
    undangan: DocNomor,
    ba_negosiasi: DocNomor,
    ba_negosiasi_tempat: Option<String>,
    ba_negosiasi_dasar: Option<String>,
    risalah_tanggal: Option<NaiveDate>,
    risalah_jam: Option<String>,
    risalah_tempat: Option<String>,
    ba_penelitian: DocNomor,
    ba_cco: DocNomor,
    adendum: DocNomor,
    perintah: DocNomor,
}

#[derive(Debug, Clone, Default)]
struct Pejabat {
    nama_ppk: Option<String>,
    nip_ppk: Option<String>,
    jabatan_ppk: Option<String>,
    alamat_ppk: Option<String>,
    dasar_sk_ppk: Option<String>,
    nama_pptk: Option<String>,
    nama_pengawas: Option<String>,
    ketua_tim: Option<String>,
    anggota_tim_1: Option<String>,
    anggota_tim_2: Option<String>,
    anggota_tim_3: Option<String>,
    sk_tim_peneliti: Option<String>,
    dasar_sk_tim: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct PenyediaPaket {
    nama: Option<String>,
    alamat: Option<String>,
    direktur: Option<String>,
    pelaksana: Option<String>,
    akta: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct Item {
    nama_item: Option<String>,
    spesifikasi_sebelum: Option<String>,
    spesifikasi_sesudah: Option<String>,
    volume_sebelum: Option<f64>,
    volume_sesudah: Option<f64>,
    harga_sebelum: Option<f64>,
    harga_sesudah: Option<f64>,
}

impl Item {
    fn selisih(&self) -> f64 {
        self.volume_sesudah.unwrap_or(0.0) - self.volume_sebelum.unwrap_or(0.0)
    }

    fn harga(&self) -> Option<f64> {
        self.harga_sesudah.or(self.harga_sebelum)
    }

    fn volume_berubah(&self) -> bool {
        self.selisih().abs() > 1e-9
    }
}

#[derive(Debug, Clone, Default)]
struct PaketData {
    addendum_id: i64,
    kontrak_id: i64,
    model: i64,
    model_terdeteksi: bool,
    catatan_model: String,
    addendum_ke: i64,
    alasan_perubahan: Option<String>,
    // Kontrak/pekerjaan/kegiatan (dari sistem, bukan override form).
    kegiatan: Option<String>,
    sub_kegiatan: Option<String>,
    pekerjaan: Option<String>,
    lokasi: Option<String>,
    tahun_anggaran: Option<i64>,
    bidang: Option<String>,
    nomor_kontrak_awal: Option<String>,
    tanggal_kontrak_awal: Option<NaiveDate>,
    waktu_awal: Option<String>,
    tanggal_selesai_awal: Option<NaiveDate>,
    nilai_awal: Option<f64>,
    nilai_akhir: Option<f64>,
    tanggal_selesai_baru: Option<NaiveDate>,
    waktu_baru: Option<String>,
    dokumen: Dokumen,
    pejabat: Pejabat,
    penyedia: PenyediaPaket,
    items: Vec<Item>,
}

/// Ringkasan CCO dari item addendum, sama dengan rumus sheet CCO:
/// tambah = selisih positif x harga, kurang = selisih negatif x harga.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct RingkasanCco {
    total_tambah: f64,
    total_kurang: f64,
    jumlah_item: usize,
    jumlah_tambah: usize,
    jumlah_kurang: usize,
    jumlah_berubah: usize,
}

fn ringkasan_cco(items: &[Item]) -> RingkasanCco {
    let mut r = RingkasanCco {
        jumlah_item: items.len(),
        ..Default::default()
    };
    for item in items {
        let selisih = item.selisih();
        let nilai = selisih.abs() * item.harga().unwrap_or(0.0);
        if selisih > 1e-9 {
            r.total_tambah += nilai;
            r.jumlah_tambah += 1;
        } else if selisih < -1e-9 {
            r.total_kurang += nilai;
            r.jumlah_kurang += 1;
        }
        if item.volume_berubah()
            && item
                .nama_item
                .as_deref()
                .is_some_and(|n| !n.trim().is_empty())
        {
            r.jumlah_berubah += 1;
        }
    }
    r
}

/// Model adendum diturunkan dari perubahan nilai/waktu/volume:
/// 1 volume saja, 2 volume+nilai, 3 volume+nilai+waktu, 4 hanya waktu,
/// 5 volume+waktu nilai tetap. Nilai berubah tanpa volume dipetakan ke
/// model bernilai berubah terdekat (2, atau 3 bila waktu ikut berubah).
/// Tanpa perubahan terdeteksi: default 1 dan `terdeteksi` false.
fn turunkan_model(nilai_berubah: bool, waktu_berubah: bool, volume_berubah: bool) -> (i64, bool) {
    match (volume_berubah, nilai_berubah, waktu_berubah) {
        (true, true, true) | (false, true, true) => (3, true),
        (true, true, false) | (false, true, false) => (2, true),
        (true, false, true) => (5, true),
        (true, false, false) => (1, true),
        (false, false, true) => (4, true),
        (false, false, false) => (1, false),
    }
}

fn catatan_model(nilai: bool, waktu: bool, volume: bool, terdeteksi: bool) -> String {
    if !terdeteksi {
        return "Tidak ada perubahan nilai, waktu, atau volume item yang terdeteksi dari data addendum; model diisi 1 sebagai bawaan dan dapat diubah di form.".to_string();
    }
    let mut bagian = Vec::new();
    if volume {
        bagian.push("volume item berubah");
    }
    if nilai {
        bagian.push("nilai kontrak berubah");
    }
    if waktu {
        bagian.push("tanggal selesai berubah");
    }
    format!(
        "Model diturunkan dari data addendum: {}.",
        bagian.join(", ")
    )
}

/// Akta penyedia gabungan dari bagian yang ada saja:
/// `Nomor 12 tanggal 4 Agustus 2026 di hadapan Notaris ...`.
fn gabung_akta(
    no_akta: Option<&str>,
    tanggal_akta: Option<NaiveDate>,
    notaris: Option<&str>,
) -> Option<String> {
    let mut bagian = Vec::new();
    if let Some(no) = no_akta.map(str::trim).filter(|v| !v.is_empty()) {
        bagian.push(format!("Nomor {no}"));
    }
    if let Some(t) = tanggal_akta {
        bagian.push(format!("tanggal {}", tanggal_indo(t)));
    }
    if let Some(n) = notaris.map(str::trim).filter(|v| !v.is_empty()) {
        bagian.push(format!("di hadapan Notaris {n}"));
    }
    (!bagian.is_empty()).then(|| bagian.join(" "))
}

/// Dasar SK tim peneliti gabungan nomor + tanggal SK dari pengaturan:
/// `Surat Keputusan Nomor ... tanggal ...`.
fn gabung_dasar_sk_tim(sk: Option<&str>, tanggal: Option<NaiveDate>) -> Option<String> {
    let sk = sk.map(str::trim).filter(|v| !v.is_empty());
    match (sk, tanggal) {
        (Some(sk), Some(t)) => Some(format!(
            "Surat Keputusan Nomor {sk} tanggal {}",
            tanggal_indo(t)
        )),
        (Some(sk), None) => Some(format!("Surat Keputusan Nomor {sk}")),
        (None, Some(t)) => Some(format!("Surat Keputusan tanggal {}", tanggal_indo(t))),
        (None, None) => None,
    }
}

/// Lokasi dari desa/kecamatan pekerjaan, tanpa menggandakan awalan
/// Desa/Kecamatan yang sudah ada pada nama.
fn gabung_lokasi(desa: Option<&str>, kecamatan: Option<&str>) -> Option<String> {
    let berawalan = |nama: &str, awalan: &str| -> String {
        if nama
            .to_lowercase()
            .starts_with(&format!("{} ", awalan.to_lowercase()))
        {
            nama.to_string()
        } else {
            format!("{awalan} {nama}")
        }
    };
    let desa = desa
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(|v| berawalan(v, "Desa"));
    let kecamatan = kecamatan
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(|v| berawalan(v, "Kecamatan"));
    match (desa, kecamatan) {
        (Some(d), Some(k)) => Some(format!("{d}, {k}")),
        (Some(d), None) => Some(d),
        (None, Some(k)) => Some(k),
        (None, None) => None,
    }
}

/// Satuan umum pekerjaan konstruksi/SPAM. Spesifikasi item hanya dipakai
/// sebagai satuan bila persis salah satu ini; selain itu spesifikasi
/// digabung ke uraian supaya tidak salah kolom.
const SATUAN_UMUM: [&str; 36] = [
    "m",
    "m1",
    "m2",
    "m3",
    "m'",
    "cm",
    "mm",
    "km",
    "unit",
    "bh",
    "buah",
    "set",
    "ls",
    "lump sum",
    "titik",
    "paket",
    "kg",
    "ton",
    "liter",
    "ltr",
    "hari",
    "bulan",
    "orang",
    "dus",
    "lembar",
    "batang",
    "roll",
    "zak",
    "rit",
    "trip",
    "ha",
    "are",
    "pasang",
    "sambungan",
    "sr",
    "%",
];

fn pisah_uraian_satuan(item: &Item) -> (Option<String>, Option<String>) {
    let nama = bersih(item.nama_item.clone());
    let spesifikasi = bersih(item.spesifikasi_sesudah.clone())
        .or_else(|| bersih(item.spesifikasi_sebelum.clone()));
    let Some(spek) = spesifikasi else {
        return (nama, None);
    };
    if SATUAN_UMUM.contains(&spek.to_lowercase().as_str()) {
        return (nama, Some(spek));
    }
    let uraian = match &nama {
        Some(n) if !n.to_lowercase().contains(&spek.to_lowercase()) => {
            Some(format!("{n} ({spek})"))
        }
        _ => nama,
    };
    (uraian, None)
}

/// Nomor/tanggal satu tipe lampiran dari `attachment_nomors`.
fn doc_dari_attachment(nomors: &Value, tipe: &str) -> DocNomor {
    let entry = nomors.get(tipe);
    let nomor = entry.and_then(|e| e.get("nomor")).and_then(|n| match n {
        Value::String(s) => bersih(Some(s.clone())),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    });
    let tanggal = entry
        .and_then(|e| e.get("tanggal"))
        .and_then(Value::as_str)
        .and_then(parse_tanggal_sistem);
    DocNomor { nomor, tanggal }
}

/// Tanggal dari data sistem (`attachment_nomors`, pengaturan): format yang
/// umum tersimpan. Payload form divalidasi lebih ketat (YYYY-MM-DD saja).
fn parse_tanggal_sistem(raw: &str) -> Option<NaiveDate> {
    let head = raw.trim().get(..10).unwrap_or(raw.trim());
    ["%Y-%m-%d", "%Y/%m/%d", "%d-%m-%Y", "%d/%m/%Y"]
        .iter()
        .find_map(|f| NaiveDate::parse_from_str(head, f).ok())
}

// ---------------------------------------------------------------------------
// Muat data sistem
// ---------------------------------------------------------------------------

struct PekerjaanPaket {
    nama_paket: Option<String>,
    kegiatan_id: Option<i64>,
    lokasi: Option<String>,
    bidang: Option<String>,
    nama_pengawas: Option<String>,
}

async fn load_pekerjaan_paket(
    pool: &MySqlPool,
    kontrak: &kontrak::KontrakRow,
) -> Result<Option<PekerjaanPaket>, ApiError> {
    // Pekerjaan pertama pivot konsolidasi, selain itu pekerjaan utama kontrak.
    let pekerjaan_id: Option<i64> = sqlx::query_scalar(
        "SELECT CAST(pekerjaan_id AS SIGNED) FROM kontrak_pekerjaan WHERE kontrak_id = ? ORDER BY pekerjaan_id LIMIT 1",
    )
    .bind(kontrak.id)
    .fetch_optional(pool)
    .await
    .map_err(internal)?
    .or(kontrak.id_pekerjaan);
    let Some(pekerjaan_id) = pekerjaan_id else {
        return Ok(None);
    };
    let Some(row) = sqlx::query(
        "SELECT CAST(p.nama_paket AS CHAR) AS nama_paket, CAST(p.kegiatan_id AS SIGNED) AS kegiatan_id, \
         CAST(k.n_kec AS CHAR) AS nama_kecamatan, CAST(d.n_desa AS CHAR) AS nama_desa, \
         CAST(b.nama AS CHAR) AS nama_bidang, CAST(pw.nama AS CHAR) AS nama_pengawas \
         FROM tbl_pekerjaan p \
         LEFT JOIN tbl_kecamatan k ON k.id = p.kecamatan_id \
         LEFT JOIN tbl_desa d ON d.id = p.desa_id \
         LEFT JOIN tbl_kegiatan kg ON kg.id = p.kegiatan_id \
         LEFT JOIN bidang b ON b.id = COALESCE(p.bidang_id, kg.bidang_id) \
         LEFT JOIN pengawas pw ON pw.id = p.pengawas_id \
         WHERE p.id = ?",
    )
    .bind(pekerjaan_id)
    .fetch_optional(pool)
    .await
    .map_err(internal)?
    else {
        return Ok(None);
    };
    let str_col = |name: &str| -> Result<Option<String>, ApiError> {
        row.try_get::<Option<String>, _>(name).map_err(internal)
    };
    Ok(Some(PekerjaanPaket {
        nama_paket: bersih(str_col("nama_paket")?),
        kegiatan_id: row.try_get("kegiatan_id").map_err(internal)?,
        lokasi: gabung_lokasi(
            str_col("nama_desa")?.as_deref(),
            str_col("nama_kecamatan")?.as_deref(),
        ),
        bidang: bersih(str_col("nama_bidang")?)
            .map(|nama| format!("BIDANG {}", nama.to_uppercase())),
        nama_pengawas: bersih(str_col("nama_pengawas")?),
    }))
}

struct KegiatanPaket {
    nama_kegiatan: Option<String>,
    nama_sub_kegiatan: Option<String>,
    tahun_anggaran: Option<i64>,
    nama_pptk: Option<String>,
}

async fn load_kegiatan_paket(
    pool: &MySqlPool,
    kegiatan_id: Option<i64>,
) -> Result<Option<KegiatanPaket>, ApiError> {
    let Some(id) = kegiatan_id else {
        return Ok(None);
    };
    let Some(row) = sqlx::query(
        "SELECT CAST(nama_kegiatan AS CHAR) AS nama_kegiatan, \
         CAST(nama_sub_kegiatan AS CHAR) AS nama_sub_kegiatan, \
         CAST(tahun_anggaran AS SIGNED) AS tahun_anggaran, \
         CAST(nama_pptk AS CHAR) AS nama_pptk \
         FROM tbl_kegiatan WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(internal)?
    else {
        return Ok(None);
    };
    let str_col = |name: &str| -> Result<Option<String>, ApiError> {
        row.try_get::<Option<String>, _>(name).map_err(internal)
    };
    Ok(Some(KegiatanPaket {
        nama_kegiatan: bersih(str_col("nama_kegiatan")?),
        nama_sub_kegiatan: bersih(str_col("nama_sub_kegiatan")?),
        tahun_anggaran: row
            .try_get::<Option<i64>, _>("tahun_anggaran")
            .map_err(internal)?
            .filter(|t| (2000..=2100).contains(t)),
        nama_pptk: bersih(str_col("nama_pptk")?),
    }))
}

async fn load_items(pool: &MySqlPool, addendum_id: i64) -> Result<Vec<Item>, ApiError> {
    let rows = sqlx::query(
        "SELECT CAST(nama_item AS CHAR) AS nama_item, \
         CAST(spesifikasi_sebelum AS CHAR) AS spesifikasi_sebelum, \
         CAST(spesifikasi_sesudah AS CHAR) AS spesifikasi_sesudah, \
         CAST(volume_sebelum AS DOUBLE) AS volume_sebelum, \
         CAST(volume_sesudah AS DOUBLE) AS volume_sesudah, \
         CAST(harga_sebelum AS DOUBLE) AS harga_sebelum, \
         CAST(harga_sesudah AS DOUBLE) AS harga_sesudah \
         FROM tbl_kontrak_addendum_items WHERE addendum_id = ? ORDER BY id",
    )
    .bind(addendum_id)
    .fetch_all(pool)
    .await
    .map_err(internal)?;
    rows.iter()
        .map(|r| {
            let str_col = |name: &str| -> Result<Option<String>, ApiError> {
                r.try_get::<Option<String>, _>(name).map_err(internal)
            };
            let num_col = |name: &str| -> Result<Option<f64>, ApiError> {
                r.try_get::<Option<f64>, _>(name).map_err(internal)
            };
            Ok(Item {
                nama_item: str_col("nama_item")?,
                spesifikasi_sebelum: str_col("spesifikasi_sebelum")?,
                spesifikasi_sesudah: str_col("spesifikasi_sesudah")?,
                volume_sebelum: num_col("volume_sebelum")?,
                volume_sesudah: num_col("volume_sesudah")?,
                harga_sebelum: num_col("harga_sebelum")?,
                harga_sesudah: num_col("harga_sesudah")?,
            })
        })
        .collect()
}

/// Isian paket dari data sistem. Nilai kosong dibiarkan kosong (tidak
/// mengarang nomor/tanggal/nama); kop instansi memakai bawaan template.
async fn load_paket(
    pool: &MySqlPool,
    addendum: &kontrak::AddendumRow,
    kontrak_row: &kontrak::KontrakRow,
) -> Result<PaketData, ApiError> {
    let pekerjaan = load_pekerjaan_paket(pool, kontrak_row).await?;
    let kegiatan_id = pekerjaan
        .as_ref()
        .and_then(|p| p.kegiatan_id)
        .or(kontrak_row.id_kegiatan);
    let kegiatan = load_kegiatan_paket(pool, kegiatan_id).await?;
    let penyedia = match kontrak_row.id_penyedia {
        Some(pid) => kontrak_document::load_penyedia(pool, pid).await?,
        None => None,
    };
    let items = load_items(pool, addendum.id).await?;
    let ringkasan = ringkasan_cco(&items);

    let nilai_awal = addendum.nilai_kontrak_sebelum.or(kontrak_row.nilai_kontrak);
    let nilai_akhir = addendum
        .nilai_kontrak_sesudah
        .or_else(|| nilai_awal.map(|awal| awal + ringkasan.total_tambah - ringkasan.total_kurang));
    let tanggal_selesai_awal = addendum.tgl_selesai_sebelum.or(kontrak_row.tgl_selesai);
    let tanggal_selesai_baru = addendum.tgl_selesai_sesudah.or(tanggal_selesai_awal);
    // Masa pelaksanaan mengikuti konvensi dokumen kontrak: dari SPMK
    // (jatuh ke tanggal SPK) sampai tanggal selesai.
    let mulai = kontrak_row.tgl_spmk.or(kontrak_row.tgl_spk);
    let waktu = |selesai: Option<NaiveDate>| -> Option<String> {
        let hari = (selesai? - mulai?).num_days();
        (hari > 0).then(|| format!("{hari} hari kalender"))
    };
    let waktu_berubah = matches!(
        (tanggal_selesai_awal, addendum.tgl_selesai_sesudah),
        (Some(awal), Some(baru)) if awal != baru
    );
    let waktu_awal = waktu(tanggal_selesai_awal);
    let waktu_baru = if waktu_berubah {
        waktu(tanggal_selesai_baru)
    } else {
        None
    };

    let nilai_berubah = matches!(
        (nilai_awal, nilai_akhir),
        (Some(awal), Some(akhir)) if (akhir - awal).abs() > 0.5
    );
    let volume_berubah = items.iter().any(Item::volume_berubah);
    let (model, model_terdeteksi) = turunkan_model(nilai_berubah, waktu_berubah, volume_berubah);

    let nomors: Value = addendum
        .attachment_nomors
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(Value::Null);
    let risalah = doc_dari_attachment(&nomors, "risalah_rapat_pembahasan");

    // PPK: app_settings kontrak_nama_ppk/kontrak_nip_ppk dengan fallback
    // env SPSE_PPK_* (load_settings); jabatan dan dasar SK dari env SPSE.
    let settings = kontrak_document::load_settings(pool).await?;
    let jabatan_ppk = {
        let dari_env = env_or("SPSE_PPK_JABATAN", "");
        if dari_env.is_empty() {
            "Pejabat Pembuat Komitmen".to_string()
        } else {
            dari_env
        }
    };
    let dasar_sk_ppk = bersih(Some(env_or("SPSE_PPK_NO_SK", "")));
    // PPTK: kegiatan pekerjaan, fallback app_settings kontrak_nama_pptk.
    let pptk_setting = bersih(
        mailer::setting(pool, "kontrak_nama_pptk")
            .await
            .map_err(internal)?,
    );
    let nama_pptk = kegiatan
        .as_ref()
        .and_then(|k| k.nama_pptk.clone())
        .or(pptk_setting);

    // Tim peneliti dari kunci app_settings addendum_* (diisi Pengaturan).
    let setting =
        |key: &'static str| async move { mailer::setting(pool, key).await.map_err(internal) };
    let ketua_tim = bersih(setting("addendum_tim_peneliti_ketua").await?);
    let anggota_tim_1 = bersih(setting("addendum_tim_peneliti_anggota_1").await?);
    let anggota_tim_2 = bersih(setting("addendum_tim_peneliti_anggota_2").await?);
    let anggota_tim_3 = bersih(setting("addendum_tim_peneliti_anggota_3").await?);
    let sk_tim_peneliti = bersih(setting("addendum_sk_tim_peneliti").await?);
    let tanggal_sk_tim = setting("addendum_tanggal_sk_tim_peneliti")
        .await?
        .and_then(|v| parse_tanggal_sistem(&v));
    let dasar_sk_tim = gabung_dasar_sk_tim(sk_tim_peneliti.as_deref(), tanggal_sk_tim);

    Ok(PaketData {
        addendum_id: addendum.id,
        kontrak_id: kontrak_row.id,
        model,
        model_terdeteksi,
        catatan_model: catatan_model(
            nilai_berubah,
            waktu_berubah,
            volume_berubah,
            model_terdeteksi,
        ),
        addendum_ke: addendum.addendum_ke,
        alasan_perubahan: bersih(addendum.alasan.clone())
            .or_else(|| bersih(addendum.deskripsi_perubahan.clone())),
        kegiatan: kegiatan.as_ref().and_then(|k| k.nama_kegiatan.clone()),
        sub_kegiatan: kegiatan.as_ref().and_then(|k| k.nama_sub_kegiatan.clone()),
        pekerjaan: pekerjaan.as_ref().and_then(|p| p.nama_paket.clone()),
        lokasi: pekerjaan.as_ref().and_then(|p| p.lokasi.clone()),
        tahun_anggaran: kegiatan.as_ref().and_then(|k| k.tahun_anggaran),
        bidang: pekerjaan.as_ref().and_then(|p| p.bidang.clone()),
        nomor_kontrak_awal: bersih(kontrak_row.spk.clone()),
        tanggal_kontrak_awal: kontrak_row.tgl_spk.or(kontrak_row.tgl_spmk),
        waktu_awal,
        tanggal_selesai_awal,
        nilai_awal,
        nilai_akhir,
        tanggal_selesai_baru,
        waktu_baru,
        dokumen: Dokumen {
            permohonan: doc_dari_attachment(&nomors, "surat_permohonan_pembahasan"),
            undangan: doc_dari_attachment(&nomors, "surat_undangan_pembahasan"),
            ba_negosiasi: doc_dari_attachment(&nomors, "berita_acara_negosiasi_harga"),
            ba_negosiasi_tempat: None,
            ba_negosiasi_dasar: None,
            risalah_tanggal: risalah.tanggal,
            risalah_jam: None,
            risalah_tempat: None,
            ba_penelitian: doc_dari_attachment(&nomors, "berita_acara_penelitian"),
            ba_cco: doc_dari_attachment(&nomors, "ba_cco_addendum"),
            adendum: DocNomor {
                nomor: bersih(addendum.nomor_addendum.clone()),
                tanggal: addendum.tanggal_addendum,
            },
            perintah: doc_dari_attachment(&nomors, "surat_perintah_pelaksanaan"),
        },
        pejabat: Pejabat {
            nama_ppk: bersih(Some(settings.nama_ppk)),
            nip_ppk: bersih(Some(settings.nip_ppk)),
            jabatan_ppk: Some(jabatan_ppk),
            alamat_ppk: None,
            dasar_sk_ppk,
            nama_pptk,
            nama_pengawas: pekerjaan.and_then(|p| p.nama_pengawas),
            ketua_tim,
            anggota_tim_1,
            anggota_tim_2,
            anggota_tim_3,
            sk_tim_peneliti,
            dasar_sk_tim,
        },
        penyedia: PenyediaPaket {
            nama: penyedia.as_ref().and_then(|p| bersih(p.nama.clone())),
            alamat: penyedia.as_ref().and_then(|p| bersih(p.alamat.clone())),
            direktur: penyedia.as_ref().and_then(|p| bersih(p.direktur.clone())),
            pelaksana: None,
            akta: penyedia.as_ref().and_then(|p| {
                gabung_akta(p.no_akta.as_deref(), p.tanggal_akta, p.notaris.as_deref())
            }),
        },
        items,
    })
}

// ---------------------------------------------------------------------------
// Prefill JSON
// ---------------------------------------------------------------------------

fn doc_json(doc: &DocNomor) -> Value {
    json!({ "nomor": doc.nomor, "tanggal": fmt_tanggal(doc.tanggal) })
}

fn prefill_json(data: &PaketData) -> Value {
    let ringkasan = ringkasan_cco(&data.items);
    json!({
        "addendum_id": data.addendum_id,
        "kontrak_id": data.kontrak_id,
        "model": data.model,
        "model_terdeteksi": data.model_terdeteksi,
        "catatan_model": data.catatan_model,
        "addendum_ke": data.addendum_ke,
        "alasan_perubahan": data.alasan_perubahan,
        "kontrak": {
            "kegiatan": data.kegiatan,
            "sub_kegiatan": data.sub_kegiatan,
            "pekerjaan": data.pekerjaan,
            "lokasi": data.lokasi,
            "tahun_anggaran": data.tahun_anggaran,
            "bidang": data.bidang,
            "nomor_kontrak_awal": data.nomor_kontrak_awal,
            "tanggal_kontrak_awal": fmt_tanggal(data.tanggal_kontrak_awal),
            "waktu_awal": data.waktu_awal,
            "tanggal_selesai_awal": fmt_tanggal(data.tanggal_selesai_awal),
            "nilai_awal": fmt_angka(data.nilai_awal),
            "nilai_awal_terbilang": data.nilai_awal.map(terbilang_rupiah),
            "nilai_akhir": fmt_angka(data.nilai_akhir),
            "nilai_akhir_terbilang": data.nilai_akhir.map(terbilang_rupiah),
            "tanggal_selesai_baru": fmt_tanggal(data.tanggal_selesai_baru),
            "waktu_baru": data.waktu_baru,
        },
        "dokumen": {
            "permohonan": doc_json(&data.dokumen.permohonan),
            "undangan": doc_json(&data.dokumen.undangan),
            "ba_negosiasi": {
                "nomor": data.dokumen.ba_negosiasi.nomor,
                "tanggal": fmt_tanggal(data.dokumen.ba_negosiasi.tanggal),
                "tempat": data.dokumen.ba_negosiasi_tempat,
                "dasar": data.dokumen.ba_negosiasi_dasar,
            },
            "risalah": {
                "tanggal": fmt_tanggal(data.dokumen.risalah_tanggal),
                "jam": data.dokumen.risalah_jam,
                "tempat": data.dokumen.risalah_tempat,
            },
            "ba_penelitian": doc_json(&data.dokumen.ba_penelitian),
            "ba_cco": doc_json(&data.dokumen.ba_cco),
            "adendum": doc_json(&data.dokumen.adendum),
            "perintah": doc_json(&data.dokumen.perintah),
        },
        "pejabat": {
            "nama_ppk": data.pejabat.nama_ppk,
            "nip_ppk": data.pejabat.nip_ppk,
            "jabatan_ppk": data.pejabat.jabatan_ppk,
            "alamat_ppk": data.pejabat.alamat_ppk,
            "dasar_sk_ppk": data.pejabat.dasar_sk_ppk,
            "nama_pptk": data.pejabat.nama_pptk,
            "nama_pengawas": data.pejabat.nama_pengawas,
            "ketua_tim": data.pejabat.ketua_tim,
            "anggota_tim_1": data.pejabat.anggota_tim_1,
            "anggota_tim_2": data.pejabat.anggota_tim_2,
            "anggota_tim_3": data.pejabat.anggota_tim_3,
            "sk_tim_peneliti": data.pejabat.sk_tim_peneliti,
            "dasar_sk_tim": data.pejabat.dasar_sk_tim,
        },
        "penyedia": {
            "nama": data.penyedia.nama,
            "alamat": data.penyedia.alamat,
            "direktur": data.penyedia.direktur,
            "pelaksana": data.penyedia.pelaksana,
            "akta": data.penyedia.akta,
        },
        "ringkasan_cco": {
            "nilai_awal": fmt_angka(data.nilai_awal),
            "total_tambah": number_like_php(ringkasan.total_tambah),
            "total_kurang": number_like_php(ringkasan.total_kurang),
            "nilai_akhir": fmt_angka(
                data.nilai_awal
                    .map(|awal| awal + ringkasan.total_tambah - ringkasan.total_kurang)
            ),
            "jumlah_item": ringkasan.jumlah_item,
        },
    })
}

// ---------------------------------------------------------------------------
// Payload override form
// ---------------------------------------------------------------------------

type Errs = BTreeMap<String, Vec<String>>;

fn add_err(errs: &mut Errs, path: &str, message: String) {
    errs.entry(path.to_string()).or_default().push(message);
}

/// Nilai override teks: `None` = tidak dikirim/null (pakai sistem),
/// `Some(None)` = string kosong (kosongkan), `Some(Some(s))` = nilai form.
fn override_text(
    obj: &serde_json::Map<String, Value>,
    key: &str,
    path: &str,
    max: usize,
    errs: &mut Errs,
) -> Option<Option<String>> {
    match obj.get(key) {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.chars().count() > max {
                add_err(errs, path, format!("{path} maksimal {max} karakter."));
                return None;
            }
            Some((!t.is_empty()).then(|| t.to_string()))
        }
        Some(_) => {
            add_err(errs, path, format!("{path} harus berupa teks."));
            None
        }
    }
}

/// Sama dengan `override_text` untuk tanggal `YYYY-MM-DD` valid.
fn override_date(
    obj: &serde_json::Map<String, Value>,
    key: &str,
    path: &str,
    errs: &mut Errs,
) -> Option<Option<NaiveDate>> {
    match obj.get(key) {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.trim().is_empty() => Some(None),
        Some(Value::String(s)) => {
            let t = s.trim();
            let bentuk_ok = t.len() == 10
                && t.as_bytes().get(4) == Some(&b'-')
                && t.as_bytes().get(7) == Some(&b'-');
            match bentuk_ok
                .then(|| NaiveDate::parse_from_str(t, "%Y-%m-%d").ok())
                .flatten()
                .filter(|d| (2000..=2100).contains(&d.year()))
            {
                Some(d) => Some(Some(d)),
                None => {
                    add_err(
                        errs,
                        path,
                        format!("{path} harus tanggal valid berformat YYYY-MM-DD."),
                    );
                    None
                }
            }
        }
        Some(_) => {
            add_err(
                errs,
                path,
                format!("{path} harus tanggal berformat YYYY-MM-DD."),
            );
            None
        }
    }
}

fn override_int(
    obj: &serde_json::Map<String, Value>,
    key: &str,
    path: &str,
    errs: &mut Errs,
) -> Option<i64> {
    match obj.get(key) {
        None | Some(Value::Null) => None,
        Some(v) => match v
            .as_i64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
        {
            Some(n) => Some(n),
            None => {
                add_err(errs, path, format!("{path} harus bilangan bulat."));
                None
            }
        },
    }
}

fn sub_obj<'a>(
    obj: &'a serde_json::Map<String, Value>,
    key: &str,
    errs: &mut Errs,
) -> Option<&'a serde_json::Map<String, Value>> {
    match obj.get(key) {
        None | Some(Value::Null) => None,
        Some(Value::Object(map)) => Some(map),
        Some(_) => {
            add_err(errs, key, format!("{key} harus berupa objek."));
            None
        }
    }
}

fn apply_doc(
    doc: &mut DocNomor,
    obj: &serde_json::Map<String, Value>,
    path: &str,
    errs: &mut Errs,
) {
    if let Some(nomor) = override_text(obj, "nomor", &format!("{path}.nomor"), 100, errs) {
        doc.nomor = nomor;
    }
    if let Some(tanggal) = override_date(obj, "tanggal", &format!("{path}.tanggal"), errs) {
        doc.tanggal = tanggal;
    }
}

/// Terapkan override form ke data sistem. Field yang tidak dikirim atau
/// null memakai nilai sistem; string kosong mengosongkan. Tidak menulis
/// apa pun ke database.
fn apply_payload(data: &mut PaketData, body: &Value) -> Result<(), ApiError> {
    let Some(obj) = body.as_object() else {
        return Err(unprocessable("Body permintaan harus berupa objek JSON."));
    };
    let mut errs = Errs::new();

    if let Some(model) = override_int(obj, "model", "model", &mut errs) {
        if (1..=5).contains(&model) {
            data.model = model;
        } else {
            add_err(&mut errs, "model", "model harus antara 1 sampai 5.".into());
        }
    }
    if let Some(ke) = override_int(obj, "addendum_ke", "addendum_ke", &mut errs) {
        if ke >= 1 {
            data.addendum_ke = ke;
        } else {
            add_err(
                &mut errs,
                "addendum_ke",
                "addendum_ke harus bilangan bulat minimal 1.".into(),
            );
        }
    }
    if let Some(alasan) =
        override_text(obj, "alasan_perubahan", "alasan_perubahan", 2000, &mut errs)
    {
        data.alasan_perubahan = alasan;
    }

    if let Some(dokumen) = sub_obj(obj, "dokumen", &mut errs) {
        for (key, doc) in [
            ("permohonan", &mut data.dokumen.permohonan),
            ("undangan", &mut data.dokumen.undangan),
            ("ba_penelitian", &mut data.dokumen.ba_penelitian),
            ("ba_cco", &mut data.dokumen.ba_cco),
            ("adendum", &mut data.dokumen.adendum),
            ("perintah", &mut data.dokumen.perintah),
        ] {
            if let Some(sub) = sub_obj(dokumen, key, &mut errs) {
                apply_doc(doc, sub, &format!("dokumen.{key}"), &mut errs);
            }
        }
        if let Some(sub) = sub_obj(dokumen, "ba_negosiasi", &mut errs) {
            apply_doc(
                &mut data.dokumen.ba_negosiasi,
                sub,
                "dokumen.ba_negosiasi",
                &mut errs,
            );
            if let Some(v) =
                override_text(sub, "tempat", "dokumen.ba_negosiasi.tempat", 255, &mut errs)
            {
                data.dokumen.ba_negosiasi_tempat = v;
            }
            if let Some(v) =
                override_text(sub, "dasar", "dokumen.ba_negosiasi.dasar", 500, &mut errs)
            {
                data.dokumen.ba_negosiasi_dasar = v;
            }
        }
        if let Some(sub) = sub_obj(dokumen, "risalah", &mut errs) {
            if let Some(v) = override_date(sub, "tanggal", "dokumen.risalah.tanggal", &mut errs) {
                data.dokumen.risalah_tanggal = v;
            }
            if let Some(v) = override_text(sub, "jam", "dokumen.risalah.jam", 32, &mut errs) {
                data.dokumen.risalah_jam = v;
            }
            if let Some(v) = override_text(sub, "tempat", "dokumen.risalah.tempat", 255, &mut errs)
            {
                data.dokumen.risalah_tempat = v;
            }
        }
    }

    if let Some(pejabat) = sub_obj(obj, "pejabat", &mut errs) {
        let fields: [(&str, &mut Option<String>, usize); 13] = [
            ("nama_ppk", &mut data.pejabat.nama_ppk, 255),
            ("nip_ppk", &mut data.pejabat.nip_ppk, 32),
            ("jabatan_ppk", &mut data.pejabat.jabatan_ppk, 255),
            ("alamat_ppk", &mut data.pejabat.alamat_ppk, 500),
            ("dasar_sk_ppk", &mut data.pejabat.dasar_sk_ppk, 500),
            ("nama_pptk", &mut data.pejabat.nama_pptk, 255),
            ("nama_pengawas", &mut data.pejabat.nama_pengawas, 255),
            ("ketua_tim", &mut data.pejabat.ketua_tim, 255),
            ("anggota_tim_1", &mut data.pejabat.anggota_tim_1, 255),
            ("anggota_tim_2", &mut data.pejabat.anggota_tim_2, 255),
            ("anggota_tim_3", &mut data.pejabat.anggota_tim_3, 255),
            ("sk_tim_peneliti", &mut data.pejabat.sk_tim_peneliti, 255),
            ("dasar_sk_tim", &mut data.pejabat.dasar_sk_tim, 500),
        ];
        for (key, target, max) in fields {
            if let Some(v) = override_text(pejabat, key, &format!("pejabat.{key}"), max, &mut errs)
            {
                *target = v;
            }
        }
    }

    if let Some(penyedia) = sub_obj(obj, "penyedia", &mut errs) {
        let fields: [(&str, &mut Option<String>, usize); 5] = [
            ("nama", &mut data.penyedia.nama, 255),
            ("alamat", &mut data.penyedia.alamat, 500),
            ("direktur", &mut data.penyedia.direktur, 255),
            ("pelaksana", &mut data.penyedia.pelaksana, 255),
            ("akta", &mut data.penyedia.akta, 500),
        ];
        for (key, target, max) in fields {
            if let Some(v) =
                override_text(penyedia, key, &format!("penyedia.{key}"), max, &mut errs)
            {
                *target = v;
            }
        }
    }

    if errs.is_empty() {
        Ok(())
    } else {
        Err(ApiError::validation("Data yang dikirim tidak valid.", errs))
    }
}

// ---------------------------------------------------------------------------
// Generate xlsx
// ---------------------------------------------------------------------------

fn teks(value: &Option<String>) -> CellValue {
    value.clone().map_or(CellValue::Empty, CellValue::Text)
}

fn tanggal_sel(value: Option<NaiveDate>) -> CellValue {
    value.map_or(CellValue::Empty, CellValue::Date)
}

fn angka_sel(value: Option<f64>) -> CellValue {
    value.map_or(CellValue::Empty, CellValue::Number)
}

fn terbilang_nilai_sel(value: Option<f64>) -> CellValue {
    value.map_or(CellValue::Empty, |v| CellValue::Text(terbilang_rupiah(v)))
}

fn terbilang_tanggal_sel(value: Option<NaiveDate>) -> CellValue {
    value.map_or(CellValue::Empty, |d| CellValue::Text(terbilang_tanggal(d)))
}

/// Nilai named ranges PARAMETER + cco_nilai_awal dari data final.
/// Kop pemda/instansi/alamat/kota tidak ditulis (bawaan template);
/// `p_bidang` hanya ditulis bila bidang pekerjaan diketahui.
fn named_values(data: &PaketData) -> Vec<(String, CellValue)> {
    let d = &data.dokumen;
    let p = &data.pejabat;
    let mut out: Vec<(String, CellValue)> = vec![
        ("p_model".into(), CellValue::Number(data.model as f64)),
        ("p_kegiatan".into(), teks(&data.kegiatan)),
        ("p_sub_kegiatan".into(), teks(&data.sub_kegiatan)),
        ("p_pekerjaan".into(), teks(&data.pekerjaan)),
        ("p_lokasi".into(), teks(&data.lokasi)),
        (
            "p_tahun_anggaran".into(),
            angka_sel(data.tahun_anggaran.map(|t| t as f64)),
        ),
        ("p_penyedia".into(), teks(&data.penyedia.nama)),
        ("p_alamat_penyedia".into(), teks(&data.penyedia.alamat)),
        ("p_akta_penyedia".into(), teks(&data.penyedia.akta)),
        ("p_direktur".into(), teks(&data.penyedia.direktur)),
        ("p_pelaksana".into(), teks(&data.penyedia.pelaksana)),
        (
            "p_nomor_kontrak_awal".into(),
            teks(&data.nomor_kontrak_awal),
        ),
        (
            "p_tgl_kontrak_awal".into(),
            tanggal_sel(data.tanggal_kontrak_awal),
        ),
        ("p_waktu_awal".into(), teks(&data.waktu_awal)),
        (
            "p_tgl_selesai_awal".into(),
            tanggal_sel(data.tanggal_selesai_awal),
        ),
        (
            "p_nilai_awal_terbilang".into(),
            terbilang_nilai_sel(data.nilai_awal),
        ),
        ("p_no_permohonan".into(), teks(&d.permohonan.nomor)),
        ("p_tgl_permohonan".into(), tanggal_sel(d.permohonan.tanggal)),
        (
            "p_tgl_permohonan_terbilang".into(),
            terbilang_tanggal_sel(d.permohonan.tanggal),
        ),
        ("p_alasan_perubahan".into(), teks(&data.alasan_perubahan)),
        ("p_no_undangan".into(), teks(&d.undangan.nomor)),
        ("p_tgl_undangan".into(), tanggal_sel(d.undangan.tanggal)),
        ("p_tgl_rapat".into(), tanggal_sel(d.risalah_tanggal)),
        (
            "p_tgl_rapat_terbilang".into(),
            terbilang_tanggal_sel(d.risalah_tanggal),
        ),
        ("p_jam_rapat".into(), teks(&d.risalah_jam)),
        ("p_tempat_rapat".into(), teks(&d.risalah_tempat)),
        ("p_no_ba_penelitian".into(), teks(&d.ba_penelitian.nomor)),
        (
            "p_tgl_ba_penelitian".into(),
            tanggal_sel(d.ba_penelitian.tanggal),
        ),
        (
            "p_tgl_ba_penelitian_terbilang".into(),
            terbilang_tanggal_sel(d.ba_penelitian.tanggal),
        ),
        ("p_sk_tim_peneliti".into(), teks(&p.sk_tim_peneliti)),
        ("p_dasar_sk_tim".into(), teks(&p.dasar_sk_tim)),
        ("p_no_ba_cco".into(), teks(&d.ba_cco.nomor)),
        ("p_tgl_ba_cco".into(), tanggal_sel(d.ba_cco.tanggal)),
        (
            "p_tgl_ba_cco_terbilang".into(),
            terbilang_tanggal_sel(d.ba_cco.tanggal),
        ),
        ("p_no_adendum".into(), teks(&d.adendum.nomor)),
        (
            "p_addendum_ke".into(),
            CellValue::Number(data.addendum_ke as f64),
        ),
        ("p_tgl_adendum".into(), tanggal_sel(d.adendum.tanggal)),
        (
            "p_tgl_adendum_terbilang".into(),
            terbilang_tanggal_sel(d.adendum.tanggal),
        ),
        ("p_waktu_baru".into(), teks(&data.waktu_baru)),
        (
            "p_tgl_selesai_baru".into(),
            tanggal_sel(data.tanggal_selesai_baru),
        ),
        (
            "p_nilai_akhir_terbilang".into(),
            terbilang_nilai_sel(data.nilai_akhir),
        ),
        ("p_no_perintah".into(), teks(&d.perintah.nomor)),
        ("p_tgl_perintah".into(), tanggal_sel(d.perintah.tanggal)),
        ("p_nama_ppk".into(), teks(&p.nama_ppk)),
        ("p_nip_ppk".into(), teks(&p.nip_ppk)),
        ("p_jabatan_ppk".into(), teks(&p.jabatan_ppk)),
        ("p_alamat_ppk".into(), teks(&p.alamat_ppk)),
        ("p_dasar_sk_ppk".into(), teks(&p.dasar_sk_ppk)),
        ("p_nama_pptk".into(), teks(&p.nama_pptk)),
        ("p_nama_pengawas".into(), teks(&p.nama_pengawas)),
        ("p_ketua_tim".into(), teks(&p.ketua_tim)),
        ("p_anggota_tim_1".into(), teks(&p.anggota_tim_1)),
        ("p_anggota_tim_2".into(), teks(&p.anggota_tim_2)),
        ("p_anggota_tim_3".into(), teks(&p.anggota_tim_3)),
        ("p_no_ba_negosiasi".into(), teks(&d.ba_negosiasi.nomor)),
        (
            "p_tgl_ba_negosiasi".into(),
            tanggal_sel(d.ba_negosiasi.tanggal),
        ),
        (
            "p_tgl_ba_negosiasi_terbilang".into(),
            terbilang_tanggal_sel(d.ba_negosiasi.tanggal),
        ),
        ("p_tempat_negosiasi".into(), teks(&d.ba_negosiasi_tempat)),
        ("p_dasar_negosiasi".into(), teks(&d.ba_negosiasi_dasar)),
        ("cco_nilai_awal".into(), angka_sel(data.nilai_awal)),
    ];
    if let Some(bidang) = &data.bidang {
        out.push(("p_bidang".into(), CellValue::Text(bidang.clone())));
    }
    out
}

/// Blok tabel turunan template default yang baris kosongnya disembunyikan:
/// (sheet, baris awal, jumlah baris, penanda rumus baris pertama, kunci hitung).
/// Hanya disembunyikan bila penanda rumus cocok, supaya template custom
/// dengan tata letak berbeda tidak ikut tersembunyi baris yang salah.
const BLOK_TURUNAN: [(&str, u32, u32, &str, &str); 5] = [
    // Daftar item berubah risalah (bagian D).
    ("03_Risalah", 30, 20, "MATCH(1,CCO!$O$", "berubah"),
    // Tabel pekerjaan tambah risalah.
    ("03_Risalah", 53, 20, "MATCH(1,CCO!$M$", "tambah"),
    // Tabel pekerjaan kurang risalah.
    ("03_Risalah", 78, 20, "MATCH(1,CCO!$N$", "kurang"),
    // Daftar item berubah BA penelitian (bagian C sheet 04).
    ("04_BA_Adendum", 65, 20, "MATCH(1,CCO!$O$", "berubah"),
    // Tabel item BA negosiasi; NEGOSIASI dikosongkan backend.
    ("02_BA_Negosiasi", 27, 12, "MATCH(1,NEGOSIASI!$K$", "nego"),
];

fn generate_xlsx(template: &[u8], data: &PaketData) -> Result<Vec<u8>, ApiError> {
    let names = xlsx_named::named_ranges(template).map_err(unprocessable)?;
    let cco_areas = names.get("cco_items").cloned().unwrap_or_default();
    if cco_areas.len() != 2 || cco_areas[0].cols() != 4 || cco_areas[1].cols() != 1 {
        return Err(unprocessable(
            "Template paket addendum tidak valid: cco_items harus dua area (uraian/satuan/volume dan harga satuan).",
        ));
    }
    let kapasitas = cco_areas[0].rows() as usize;
    if data.items.len() > kapasitas {
        let mut errs = Errs::new();
        add_err(
            &mut errs,
            "items",
            format!(
                "Item addendum berjumlah {} melebihi kapasitas tabel CCO template ({kapasitas} baris). Kurangi item atau gunakan template dengan baris CCO lebih banyak; item tidak dipotong diam-diam.",
                data.items.len()
            ),
        );
        return Err(ApiError::validation("Data yang dikirim tidak valid.", errs));
    }
    let nego_areas = names.get("nego_items").cloned().unwrap_or_default();
    if nego_areas.len() != 1 {
        return Err(unprocessable(
            "Template paket addendum tidak valid: nego_items harus satu area.",
        ));
    }

    let mut cells: Vec<CellWrite> = Vec::new();
    let mut hide: Vec<(String, u32)> = Vec::new();

    // Item CCO: area pertama uraian/satuan/vol kontrak/vol adendum,
    // area kedua harga satuan. Kolom selisih (rumus) tidak disentuh.
    let (area, harga_area) = (&cco_areas[0], &cco_areas[1]);
    for i in 0..kapasitas {
        let row = area.row_start + i as u32;
        let item = data.items.get(i);
        let (uraian, satuan) = item.map_or((None, None), pisah_uraian_satuan);
        let nilai = [
            teks(&uraian),
            teks(&satuan),
            angka_sel(item.and_then(|it| it.volume_sebelum)),
            angka_sel(item.and_then(|it| it.volume_sesudah)),
        ];
        for (j, value) in nilai.into_iter().enumerate() {
            cells.push(CellWrite {
                sheet: area.sheet.clone(),
                cell: xlsx_named::cell_ref(area.col_start + j as u32, row),
                value,
            });
        }
        cells.push(CellWrite {
            sheet: harga_area.sheet.clone(),
            cell: xlsx_named::cell_ref(harga_area.col_start, harga_area.row_start + i as u32),
            value: angka_sel(item.and_then(Item::harga)),
        });
        if item.is_none() {
            hide.push((area.sheet.clone(), row));
        }
    }

    // NEGOSIASI dikosongkan: tidak ada data item baru terpisah di sistem.
    // Sel dibersihkan (menghapus contoh pada template custom) dan barisnya
    // disembunyikan supaya cetak rapat; pengguna dapat menampilkan lagi
    // barisnya bila mengisi item baru manual.
    let nego = &nego_areas[0];
    for row in nego.row_start..=nego.row_end {
        for col in nego.col_start..=nego.col_end {
            cells.push(CellWrite {
                sheet: nego.sheet.clone(),
                cell: xlsx_named::cell_ref(col, row),
                value: CellValue::Empty,
            });
        }
        hide.push((nego.sheet.clone(), row));
    }

    // Baris kosong tabel turunan risalah/BA disembunyikan bila tata letak
    // template masih sama dengan template default (penanda rumus cocok).
    let ringkasan = ringkasan_cco(&data.items);
    for (sheet, awal, jumlah, penanda, kunci) in BLOK_TURUNAN {
        if !xlsx_named::row_contains(template, sheet, awal, penanda) {
            continue;
        }
        let terisi = match kunci {
            "tambah" => ringkasan.jumlah_tambah,
            "kurang" => ringkasan.jumlah_kurang,
            "berubah" => ringkasan.jumlah_berubah,
            _ => 0,
        } as u32;
        for row in (awal + terisi)..(awal + jumlah) {
            hide.push((sheet.to_string(), row));
        }
    }

    xlsx_named::fill_named(template, &NAMED_WAJIB, &named_values(data), &cells, &hide)
        .map_err(unprocessable)
}

// ---------------------------------------------------------------------------
// Handler
// ---------------------------------------------------------------------------

async fn load_authorized(
    state: &AppState,
    headers: &HeaderMap,
    id: &str,
) -> Result<PaketData, ApiError> {
    let a = actor(state, headers).await?;
    let id: i64 = id.parse().map_err(|_| ApiError::not_found())?;
    let addendum = find_addendum(&state.pool, id).await?;
    let kontrak_row = find_kontrak(&state.pool, addendum.kontrak_id).await?;
    authorize_view_kontrak(state, &a, &kontrak_row).await?;
    load_paket(&state.pool, &addendum, &kontrak_row).await
}

/// `GET /api/kontrak-addendums/{id}/generate-paket/prefill`: isian awal
/// form generate paket addendum dari data sistem.
pub async fn prefill(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let data = load_authorized(&state, &headers, &id).await?;
    Ok(Json(json!({ "data": prefill_json(&data) })).into_response())
}

/// `POST /api/kontrak-addendums/{id}/generate-paket`: unduh paket addendum
/// `.xlsx` terisi. Body JSON opsional berisi override form (lihat modul).
pub async fn generate(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let mut data = load_authorized(&state, &headers, &id).await?;
    let payload: Value = if body.iter().all(u8::is_ascii_whitespace) {
        json!({})
    } else {
        serde_json::from_slice(&body)
            .map_err(|_| unprocessable("Body permintaan harus berupa JSON."))?
    };
    apply_payload(&mut data, &payload)?;

    let template_path = kontrak_document::resolve_template(&state.pool, ADDENDUM_PAKET_KEY).await?;
    let is_xlsx = template_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("xlsx"));
    if !is_xlsx {
        return Err(internal("Template paket addendum harus berformat .xlsx."));
    }
    let template = tokio::fs::read(&template_path).await.map_err(internal)?;
    let filled = generate_xlsx(&template, &data)?;

    let slug = kontrak_document::slug(data.pekerjaan.as_deref().unwrap_or(""));
    let slug = if slug.is_empty() {
        "pekerjaan".to_string()
    } else {
        slug
    };
    let filename = format!("Paket_Addendum_Ke-{}_{}.xlsx", data.addendum_ke, slug);
    Ok((
        [
            (header::CONTENT_TYPE, XLSX_MIME.to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{filename}\""),
            ),
        ],
        filled,
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(vol_sebelum: f64, vol_sesudah: f64, harga: f64) -> Item {
        Item {
            nama_item: Some("Item".into()),
            volume_sebelum: Some(vol_sebelum),
            volume_sesudah: Some(vol_sesudah),
            harga_sesudah: Some(harga),
            ..Default::default()
        }
    }

    #[test]
    fn model_diturunkan_dari_perubahan() {
        assert_eq!(turunkan_model(false, false, true), (1, true));
        assert_eq!(turunkan_model(true, false, true), (2, true));
        assert_eq!(turunkan_model(true, true, true), (3, true));
        assert_eq!(turunkan_model(false, true, false), (4, true));
        assert_eq!(turunkan_model(false, true, true), (5, true));
        assert_eq!(turunkan_model(true, false, false), (2, true));
        assert_eq!(turunkan_model(true, true, false), (3, true));
        assert_eq!(turunkan_model(false, false, false), (1, false));
    }

    #[test]
    fn terbilang_rupiah_dan_tanggal() {
        assert_eq!(terbilang_rupiah(100_000_000.0), "Seratus Juta Rupiah");
        assert_eq!(
            terbilang_rupiah(108_600_000.0),
            "Seratus Delapan Juta Enam Ratus Ribu Rupiah"
        );
        assert_eq!(terbilang_rupiah(0.0), "Nol Rupiah");
        assert_eq!(
            terbilang_tanggal(NaiveDate::from_ymd_opt(2026, 8, 4).unwrap()),
            "Empat Bulan Agustus Tahun Dua Ribu Dua Puluh Enam"
        );
        assert_eq!(
            terbilang_tanggal(NaiveDate::from_ymd_opt(2027, 1, 7).unwrap()),
            "Tujuh Bulan Januari Tahun Dua Ribu Dua Puluh Tujuh"
        );
    }

    #[test]
    fn gabungan_akta_sk_dan_lokasi() {
        let t = NaiveDate::from_ymd_opt(2026, 8, 4).unwrap();
        assert_eq!(
            gabung_akta(Some("12"), Some(t), Some("Sari, S.H.")).unwrap(),
            "Nomor 12 tanggal 4 Agustus 2026 di hadapan Notaris Sari, S.H."
        );
        assert_eq!(gabung_akta(Some("12"), None, None).unwrap(), "Nomor 12");
        assert_eq!(gabung_akta(None, None, None), None);
        assert_eq!(
            gabung_dasar_sk_tim(Some("800/12/2026"), Some(t)).unwrap(),
            "Surat Keputusan Nomor 800/12/2026 tanggal 4 Agustus 2026"
        );
        assert_eq!(
            gabung_lokasi(Some("Sukamulya"), Some("Leles")).unwrap(),
            "Desa Sukamulya, Kecamatan Leles"
        );
        assert_eq!(
            gabung_lokasi(Some("Desa Sukamulya"), None).unwrap(),
            "Desa Sukamulya"
        );
        assert_eq!(gabung_lokasi(None, None), None);
    }

    #[test]
    fn satuan_hanya_bila_memang_satuan() {
        let mut it = item(1.0, 2.0, 1000.0);
        it.nama_item = Some("Pipa PVC".into());
        it.spesifikasi_sesudah = Some("m".into());
        assert_eq!(
            pisah_uraian_satuan(&it),
            (Some("Pipa PVC".into()), Some("m".into()))
        );
        it.spesifikasi_sesudah = Some("DN 100 mm".into());
        assert_eq!(
            pisah_uraian_satuan(&it),
            (Some("Pipa PVC (DN 100 mm)".into()), None)
        );
        it.spesifikasi_sesudah = None;
        it.spesifikasi_sebelum = Some("unit".into());
        assert_eq!(
            pisah_uraian_satuan(&it),
            (Some("Pipa PVC".into()), Some("unit".into()))
        );
    }

    #[test]
    fn ringkasan_cco_dari_items() {
        let items = vec![
            item(10.0, 12.0, 3_000_000.0), // tambah 6 jt
            item(5.0, 3.0, 3_000_000.0),   // kurang 6 jt
            item(2.0, 2.0, 1_000_000.0),   // tetap
        ];
        let r = ringkasan_cco(&items);
        assert_eq!(r.total_tambah, 6_000_000.0);
        assert_eq!(r.total_kurang, 6_000_000.0);
        assert_eq!(r.jumlah_item, 3);
        assert_eq!(r.jumlah_tambah, 1);
        assert_eq!(r.jumlah_kurang, 1);
        assert_eq!(r.jumlah_berubah, 2);
    }

    #[test]
    fn attachment_nomors_dipetakan() {
        let nomors = json!({
            "surat_permohonan_pembahasan": {"nomor": "001/SP/2026", "tanggal": "2026-08-04"},
            "risalah_rapat_pembahasan": {"nomor": "002/2026", "tanggal": "2026-08-06"},
        });
        let permohonan = doc_dari_attachment(&nomors, "surat_permohonan_pembahasan");
        assert_eq!(permohonan.nomor.as_deref(), Some("001/SP/2026"));
        assert_eq!(permohonan.tanggal, NaiveDate::from_ymd_opt(2026, 8, 4));
        let kosong = doc_dari_attachment(&nomors, "ba_cco_addendum");
        assert_eq!(kosong.nomor, None);
        assert_eq!(kosong.tanggal, None);
    }

    fn data_dummy() -> PaketData {
        PaketData {
            model: 1,
            addendum_ke: 1,
            dokumen: Dokumen {
                permohonan: DocNomor {
                    nomor: Some("dari-sistem".into()),
                    tanggal: NaiveDate::from_ymd_opt(2026, 8, 4),
                },
                ..Default::default()
            },
            pejabat: Pejabat {
                nama_ppk: Some("PPK Sistem".into()),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn payload_override_form_menang_dan_kosong_mengosongkan() {
        let mut data = data_dummy();
        apply_payload(
            &mut data,
            &json!({
                "model": 3,
                "dokumen": {"permohonan": {"nomor": "dari-form"}, "risalah": {"jam": "09.00 WIB"}},
                "pejabat": {"nama_ppk": ""}
            }),
        )
        .unwrap();
        assert_eq!(data.model, 3);
        assert_eq!(data.dokumen.permohonan.nomor.as_deref(), Some("dari-form"));
        // Tanggal tidak dikirim: tetap nilai sistem.
        assert_eq!(
            data.dokumen.permohonan.tanggal,
            NaiveDate::from_ymd_opt(2026, 8, 4)
        );
        assert_eq!(data.dokumen.risalah_jam.as_deref(), Some("09.00 WIB"));
        // String kosong mengosongkan nilai sistem.
        assert_eq!(data.pejabat.nama_ppk, None);
    }

    #[test]
    fn payload_tidak_valid_ditolak_per_field() {
        let mut data = data_dummy();
        let err = apply_payload(
            &mut data,
            &json!({
                "model": 9,
                "addendum_ke": 0,
                "dokumen": {"adendum": {"tanggal": "04-08-2026"}},
                "pejabat": {"nip_ppk": 12345}
            }),
        )
        .unwrap_err();
        let errors = err.errors.unwrap();
        assert!(errors.contains_key("model"), "{errors:?}");
        assert!(errors.contains_key("addendum_ke"), "{errors:?}");
        assert!(errors.contains_key("dokumen.adendum.tanggal"), "{errors:?}");
        assert!(errors.contains_key("pejabat.nip_ppk"), "{errors:?}");
    }

    #[test]
    fn generate_dengan_template_default() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../storage/app/templates/addendum_paket_template.xlsx"
        );
        let template = std::fs::read(path).expect("template default ada di repo");
        let mut data = data_dummy();
        data.pekerjaan = Some("Pembangunan SPAM Desa Sukamulya".into());
        data.nilai_awal = Some(100_000_000.0);
        data.nilai_akhir = Some(100_000_000.0);
        data.items = vec![item(10.0, 12.0, 3_000_000.0), item(5.0, 3.0, 3_000_000.0)];
        let out = generate_xlsx(&template, &data).unwrap();
        assert!(out.starts_with(b"PK\x03\x04"));
        // Item melebihi kapasitas CCO: error jelas, tidak dipotong.
        data.items = (0..21).map(|_| item(1.0, 2.0, 1000.0)).collect();
        let err = generate_xlsx(&template, &data).unwrap_err();
        assert!(err.errors.unwrap().contains_key("items"));
    }
}

