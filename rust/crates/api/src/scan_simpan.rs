//! Penyimpanan hasil scan dokumen per pengguna pemilik.
//!
//! `POST /api/scan/halaman` (modul `scan`) tidak menyimpan apa pun; modul
//! ini menyimpan PDF hasil akhir yang dibuat klien arumanis supaya bisa
//! dibuka lagi dari perangkat lain:
//!
//! - `POST /api/scan/simpan` — multipart `file` (PDF maks 50 MiB),
//!   `judul` dan `jumlah_halaman` opsional. Judul kosong memakai pola
//!   `scan-arumanis-YYYYMMDD-HHmm` menurut jam WIB.
//! - `GET /api/scan/daftar` — daftar milik pemanggil saja, terbaru dulu.
//! - `GET /api/scan/{id}/unduh` — PDF sebagai attachment, pemilik saja.
//! - `DELETE /api/scan/{id}` — hapus baris dan berkas, pemilik saja.
//!
//! Kepemilikan ketat: admin pun hanya melihat miliknya sendiri. Baris yang
//! bukan milik pemanggil selalu dibalas 404, sama seperti baris yang tidak
//! ada, supaya keberadaan dokumen orang lain tidak bocor.
//!
//! Berkas memakai pola media existing (Spatie `media`, sama dengan
//! user-drive dan tool PDF): model `App\Models\ScanDokumen`, koleksi
//! `scan/dokumen`, nama berkas di disk `{uuid}.pdf`. URL `/storage` tidak
//! pernah diberikan ke klien; bila URL itu ditebak, guard `/storage`
//! (`storage_guard`, kelas `ScanDokumen`) hanya mengizinkan pemilik.
//! Metadata ada di tabel `tbl_scan_dokumen` (migrasi 0035).
//!
//! Route ini layanan mandiri seperti scan halaman dan OCR ekstrak: semua
//! user login boleh, handler memeriksa kepemilikan sendiri (lihat
//! `SELF_SERVICE_ROUTES` di crate auth). Galat berbentuk
//! `{"message": "...", "kode": "..."}` seperti endpoint scan halaman.

use std::time::Duration;

use axum::{
    extract::{Multipart, Path, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use chrono::{DateTime, FixedOffset, Utc};
use serde_json::{json, Value};
use shared::ApiError;
use sqlx::{mysql::MySqlRow, Row};

use crate::{format::iso8601_utc, media, require_auth, AppState};

/// Nama kelas model untuk baris `media`.
const MODEL: &str = "App\\Models\\ScanDokumen";
/// Koleksi media hasil scan.
const COLLECTION: &str = "scan/dokumen";
/// Ukuran maksimum PDF hasil scan (50 MiB).
const MAKS_FILE_BYTES: usize = 50 * 1024 * 1024;
/// Batas body rute simpan: berkas maksimum + ruang bagian multipart lain.
pub const BODY_LIMIT: usize = MAKS_FILE_BYTES + 1024 * 1024;
/// Panjang judul maksimum, sama dengan kolom `judul`.
const MAKS_JUDUL: usize = 255;
/// Jumlah halaman maksimum yang masuk akal untuk satu hasil scan.
const MAKS_HALAMAN: u32 = 10_000;
/// Daftar dibatasi segini baris terbaru; hasil scan per user jauh di
/// bawah ini pada pemakaian normal.
const MAKS_DAFTAR: i64 = 1000;
/// Simpan maksimum per user dalam satu jendela rate limit. Tiap simpan
/// bisa 50 MiB, jadi jauh lebih ketat dari kuota scan per halaman.
const RATE_SIMPAN_MAKS: usize = 30;
/// Unduh maksimum per user dalam satu jendela rate limit.
const RATE_UNDUH_MAKS: usize = 120;
/// Jendela rate limit per user.
const RATE_JENDELA: Duration = Duration::from_secs(5 * 60);

/// Galat dengan kode yang bisa dibedakan UI, sama seperti `scan::GalatScan`.
#[derive(Debug)]
pub struct Galat {
    status: StatusCode,
    kode: &'static str,
    pesan: String,
}

impl Galat {
    fn new(status: StatusCode, kode: &'static str, pesan: impl Into<String>) -> Self {
        Self {
            status,
            kode,
            pesan: pesan.into(),
        }
    }

    fn tidak_ditemukan() -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            "tidak_ditemukan",
            "hasil scan tidak ditemukan",
        )
    }
}

impl IntoResponse for Galat {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(json!({ "message": self.pesan, "kode": self.kode })),
        )
            .into_response()
    }
}

impl From<ApiError> for Galat {
    fn from(e: ApiError) -> Self {
        let kode = match e.status {
            StatusCode::UNAUTHORIZED => "tidak_login",
            StatusCode::NOT_FOUND => "tidak_ditemukan",
            _ => "galat_server",
        };
        Self::new(e.status, kode, e.message)
    }
}

fn galat_422(kode: &'static str, pesan: impl Into<String>) -> Galat {
    Galat::new(StatusCode::UNPROCESSABLE_ENTITY, kode, pesan)
}

/// Satu baris `tbl_scan_dokumen`.
#[derive(Debug, Clone)]
struct Baris {
    id: u64,
    user_id: u64,
    judul: String,
    jumlah_halaman: Option<u32>,
    ukuran_bytes: u64,
    media_id: Option<u64>,
    created_at: Option<DateTime<Utc>>,
}

fn map_baris(r: &MySqlRow) -> Result<Baris, sqlx::Error> {
    Ok(Baris {
        id: r.try_get("id")?,
        user_id: r.try_get("user_id")?,
        judul: r.try_get("judul")?,
        jumlah_halaman: r.try_get("jumlah_halaman")?,
        ukuran_bytes: r.try_get("ukuran_bytes")?,
        media_id: r.try_get("media_id")?,
        created_at: r.try_get("created_at")?,
    })
}

const SELECT_BARIS: &str =
    "SELECT CAST(id AS UNSIGNED) AS id, CAST(user_id AS UNSIGNED) AS user_id, \
     judul, jumlah_halaman, CAST(ukuran_bytes AS UNSIGNED) AS ukuran_bytes, \
     CAST(media_id AS UNSIGNED) AS media_id, created_at FROM tbl_scan_dokumen";

/// Bentuk respons satu hasil scan, sama untuk simpan dan daftar.
fn respons_baris(b: &Baris) -> Value {
    json!({
        "id": b.id,
        "judul": b.judul,
        "jumlah_halaman": b.jumlah_halaman,
        "ukuran_bytes": b.ukuran_bytes,
        "created_at": iso8601_utc(b.created_at),
    })
}

/// Kepemilikan ketat: hanya pemilik persis, tanpa pengecualian admin.
fn milik_sendiri(pemilik: u64, peminta: u64) -> bool {
    pemilik == peminta
}

/// PDF dikenali dari magic bytes di awal berkas, bukan nama atau MIME
/// dari klien.
fn pdf_valid(bytes: &[u8]) -> bool {
    bytes.starts_with(b"%PDF-")
}

/// Judul bawaan bila klien tidak memberi judul: jam dinding WIB
/// (`Asia/Jakarta`, offset tetap +07:00), pola yang disepakati klien.
fn judul_bawaan(sekarang: DateTime<Utc>) -> String {
    let wib = FixedOffset::east_opt(7 * 3600).expect("offset WIB valid");
    format!(
        "scan-arumanis-{}",
        sekarang.with_timezone(&wib).format("%Y%m%d-%H%M")
    )
}

/// Normalisasi judul dari klien: trim, buang karakter kontrol, buang
/// akhiran `.pdf` (nama unduhan menambahkannya lagi). Kosong berarti
/// pakai judul bawaan. `Err` bila melewati panjang kolom.
fn normalisasi_judul(raw: Option<&str>, sekarang: DateTime<Utc>) -> Result<String, Galat> {
    let bersih: String = raw
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    let mut judul = bersih.trim().to_string();
    // `get` supaya judul berakhiran karakter multibyte tidak panik
    // karena potongan byte di tengah karakter.
    if judul
        .get(judul.len().saturating_sub(4)..)
        .is_some_and(|akhiran| akhiran.eq_ignore_ascii_case(".pdf"))
    {
        judul.truncate(judul.len() - 4);
        judul = judul.trim_end().to_string();
    }
    if judul.is_empty() {
        return Ok(judul_bawaan(sekarang));
    }
    if judul.chars().count() > MAKS_JUDUL {
        return Err(galat_422(
            "judul_tidak_valid",
            format!("judul melebihi {MAKS_JUDUL} karakter"),
        ));
    }
    Ok(judul)
}

/// `jumlah_halaman` opsional: kosong berarti tidak diketahui (`None`),
/// selain itu harus bilangan bulat 1..=MAKS_HALAMAN.
fn parse_jumlah_halaman(raw: Option<&str>) -> Result<Option<u32>, Galat> {
    let Some(teks) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    match teks.parse::<u32>() {
        Ok(n) if (1..=MAKS_HALAMAN).contains(&n) => Ok(Some(n)),
        _ => Err(galat_422(
            "jumlah_halaman_tidak_valid",
            format!("jumlah_halaman harus bilangan bulat 1 sampai {MAKS_HALAMAN}"),
        )),
    }
}

/// Nama berkas unduhan yang aman dari judul: pemisah path, tanda kutip,
/// dan karakter kontrol dibuang, titik di awal dibuang, selalu berakhiran
/// `.pdf`. Judul yang habis dibersihkan memakai nama bawaan.
fn nama_berkas_unduh(judul: &str) -> String {
    let bersih: String = judul
        .chars()
        .filter(|c| {
            !c.is_control() && !matches!(c, '/' | '\\' | '"' | '<' | '>' | ':' | '|' | '?' | '*')
        })
        .collect();
    let batang = bersih.trim().trim_start_matches('.').trim();
    if batang.is_empty() {
        "scan-arumanis.pdf".to_string()
    } else {
        format!("{batang}.pdf")
    }
}

/// `Content-Disposition` attachment dengan nama berkas judul. Nama
/// non-ASCII dikirim lewat `filename*` (RFC 5987) plus fallback ASCII,
/// supaya judul Bahasa Indonesia beraksen tetap utuh di browser.
fn content_disposition(judul: &str) -> String {
    let nama = nama_berkas_unduh(judul);
    if nama.is_ascii() {
        return format!("attachment; filename=\"{nama}\"");
    }
    let fallback: String = nama
        .chars()
        .map(|c| if c.is_ascii() { c } else { '_' })
        .collect();
    let mut encoded = String::new();
    for b in nama.bytes() {
        // attr-char RFC 5987: alfanumerik dan !#$&+-.^_`|~
        if b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'!' | b'#' | b'$' | b'&' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~'
            )
        {
            encoded.push(b as char);
        } else {
            encoded.push_str(&format!("%{b:02X}"));
        }
    }
    format!("attachment; filename=\"{fallback}\"; filename*=UTF-8''{encoded}")
}

/// Rate limit per user memakai limiter bersama AppState; kelebihan → 429.
fn cek_rate(state: &AppState, kunci: &str, user_id: u64, maks: usize) -> Result<(), Galat> {
    state
        .limiter
        .hit(&format!("{kunci}:{user_id}"), maks, RATE_JENDELA)
        .map_err(|detik| {
            Galat::new(
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limit",
                format!(
                    "terlalu banyak permintaan (maks {maks} per 5 menit), coba lagi dalam {detik} detik"
                ),
            )
        })
}

/// Ambil baris milik pemanggil. Bukan pemilik dan tidak ada sama-sama
/// `None` (dibalas 404 oleh pemanggil).
async fn baris_milik(
    pool: &sqlx::MySqlPool,
    id: u64,
    user_id: u64,
) -> Result<Option<Baris>, Galat> {
    let sql = format!("{SELECT_BARIS} WHERE id = ? AND user_id = ?");
    let row = sqlx::query(&sql)
        .bind(id)
        .bind(user_id)
        .fetch_optional(pool)
        .await
        .map_err(media::internal)?;
    let baris = row
        .as_ref()
        .map(map_baris)
        .transpose()
        .map_err(media::internal)?;
    // Query sudah menyaring pemilik; cek ulang sebagai pagar bila query
    // berubah di masa depan.
    Ok(baris.filter(|b| milik_sendiri(b.user_id, user_id)))
}

/// Id dari path: bukan bilangan bulat positif berarti tidak ditemukan,
/// bukan galat validasi, supaya bentuknya sama dengan id asing.
fn parse_id(raw: &str) -> Result<u64, Galat> {
    raw.parse::<u64>()
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(Galat::tidak_ditemukan)
}

/// `POST /api/scan/simpan`: simpan PDF hasil scan milik pemanggil.
pub async fn simpan(
    State(state): State<AppState>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> Result<Response, Galat> {
    let user = require_auth(&state, &headers).await?;
    // Rate limit sebelum membaca body besar, supaya unggahan 50 MiB yang
    // ditolak tidak sempat menghabiskan bandwidth dan memori.
    cek_rate(&state, "scan-simpan", user.user_id, RATE_SIMPAN_MAKS)?;

    let mut file: Option<Vec<u8>> = None;
    let mut judul_raw: Option<String> = None;
    let mut halaman_raw: Option<String> = None;
    loop {
        let field = match multipart.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(e) => {
                return Err(Galat::new(
                    StatusCode::BAD_REQUEST,
                    "multipart_tidak_valid",
                    format!("body multipart tidak terbaca: {e}"),
                ));
            }
        };
        match field.name() {
            Some("file") => {
                let bytes = field.bytes().await.map_err(|e| {
                    let pesan = e.to_string();
                    if pesan.contains("length limit") || pesan.contains("too large") {
                        Galat::new(
                            StatusCode::PAYLOAD_TOO_LARGE,
                            "terlalu_besar",
                            "berkas melebihi 50 MB",
                        )
                    } else {
                        Galat::new(
                            StatusCode::BAD_REQUEST,
                            "multipart_tidak_valid",
                            format!("berkas tidak terbaca: {pesan}"),
                        )
                    }
                })?;
                file = Some(bytes.to_vec());
            }
            Some("judul") => judul_raw = Some(field.text().await.unwrap_or_default()),
            Some("jumlah_halaman") => halaman_raw = Some(field.text().await.unwrap_or_default()),
            _ => {}
        }
    }

    let bytes = match file {
        Some(bytes) if !bytes.is_empty() => bytes,
        _ => return Err(galat_422("pdf_tidak_valid", "berkas PDF wajib ada")),
    };
    if bytes.len() > MAKS_FILE_BYTES {
        return Err(Galat::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "terlalu_besar",
            "berkas melebihi 50 MB",
        ));
    }
    if !pdf_valid(&bytes) {
        return Err(galat_422("pdf_tidak_valid", "berkas bukan PDF"));
    }
    let sekarang = Utc::now();
    let judul = normalisasi_judul(judul_raw.as_deref(), sekarang)?;
    let jumlah_halaman = parse_jumlah_halaman(halaman_raw.as_deref())?;
    let ukuran_bytes = bytes.len() as u64;

    let mut tx = state.pool.begin().await.map_err(media::internal)?;
    let res = sqlx::query(
        "INSERT INTO tbl_scan_dokumen \
         (user_id, judul, jumlah_halaman, ukuran_bytes, media_id, created_at, updated_at) \
         VALUES (?, ?, ?, ?, NULL, ?, ?)",
    )
    .bind(user.user_id)
    .bind(&judul)
    .bind(jumlah_halaman)
    .bind(ukuran_bytes)
    .bind(sekarang)
    .bind(sekarang)
    .execute(&mut *tx)
    .await
    .map_err(media::internal)?;
    let id = res.last_insert_id();

    // Nama asli hanya menentukan `name` media; nama di disk `{uuid}.pdf`
    // dari `media::attach`, jadi judul tidak pernah jadi path.
    let upload = media::Upload {
        original_name: format!("{judul}.pdf"),
        bytes,
    };
    let stored = match media::attach(
        &mut tx,
        MODEL,
        id,
        COLLECTION,
        &upload,
        "application/pdf",
        false,
    )
    .await
    {
        Ok(stored) => stored,
        Err(e) => {
            let _ = tx.rollback().await;
            return Err(e.into());
        }
    };
    let hasil = sqlx::query("UPDATE tbl_scan_dokumen SET media_id = ? WHERE id = ?")
        .bind(stored.media_id)
        .bind(id)
        .execute(&mut *tx)
        .await;
    if let Err(e) = hasil {
        let _ = tx.rollback().await;
        media::remove_dirs(&[stored.dir]).await;
        return Err(media::internal(e).into());
    }
    if let Err(e) = tx.commit().await {
        media::remove_dirs(&[stored.dir]).await;
        return Err(media::internal(e).into());
    }

    let baris = Baris {
        id,
        user_id: user.user_id,
        judul,
        jumlah_halaman,
        ukuran_bytes,
        media_id: Some(stored.media_id),
        created_at: Some(sekarang),
    };
    Ok((StatusCode::CREATED, Json(respons_baris(&baris))).into_response())
}

/// `GET /api/scan/daftar`: hasil scan milik pemanggil, terbaru dulu.
pub async fn daftar(State(state): State<AppState>, headers: HeaderMap) -> Result<Response, Galat> {
    let user = require_auth(&state, &headers).await?;
    let sql = format!(
        "{SELECT_BARIS} WHERE user_id = ? ORDER BY created_at DESC, id DESC LIMIT {MAKS_DAFTAR}"
    );
    let rows = sqlx::query(&sql)
        .bind(user.user_id)
        .fetch_all(&state.pool)
        .await
        .map_err(media::internal)?;
    let mut data: Vec<Value> = Vec::with_capacity(rows.len());
    for r in &rows {
        let baris = map_baris(r).map_err(media::internal)?;
        data.push(respons_baris(&baris));
    }
    Ok(Json(json!({ "data": data })).into_response())
}

/// `GET /api/scan/{id}/unduh`: PDF attachment untuk pemilik saja.
pub async fn unduh(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, Galat> {
    let user = require_auth(&state, &headers).await?;
    let id = parse_id(&id)?;
    let baris = baris_milik(&state.pool, id, user.user_id)
        .await?
        .ok_or_else(Galat::tidak_ditemukan)?;
    cek_rate(&state, "scan-unduh", user.user_id, RATE_UNDUH_MAKS)?;

    let media_id = baris.media_id.ok_or_else(|| {
        Galat::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "galat_server",
            "berkas hasil scan tidak terhubung ke penyimpanan",
        )
    })?;
    // Nama berkas diambil dari baris media yang cocok persis dengan
    // dokumen ini, bukan dari masukan klien.
    let file_name: Option<String> = sqlx::query_scalar(
        "SELECT file_name FROM media \
         WHERE id = ? AND model_type = ? AND model_id = ? AND collection_name = ?",
    )
    .bind(media_id)
    .bind(MODEL)
    .bind(baris.id)
    .bind(COLLECTION)
    .fetch_optional(&state.pool)
    .await
    .map_err(media::internal)?;
    let file_name = file_name.ok_or_else(|| {
        Galat::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "galat_server",
            "berkas hasil scan tidak ditemukan di penyimpanan",
        )
    })?;
    let bytes = tokio::fs::read(media::media_dir(media_id).join(&file_name))
        .await
        .map_err(|e| {
            tracing::warn!(scan_id = baris.id, media_id, error = %e, "berkas hasil scan hilang di disk");
            Galat::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "galat_server",
                "berkas hasil scan tidak ditemukan di penyimpanan",
            )
        })?;

    Ok((
        [
            (header::CONTENT_TYPE, "application/pdf".to_string()),
            (
                header::CONTENT_DISPOSITION,
                content_disposition(&baris.judul),
            ),
            (header::CACHE_CONTROL, "private, no-store".to_string()),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
        ],
        bytes,
    )
        .into_response())
}

/// `DELETE /api/scan/{id}`: hapus baris, baris media, dan berkasnya.
/// Hanya pemilik; bukan pemilik dibalas 404 dan tidak ada yang terhapus.
pub async fn hapus(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, Galat> {
    let user = require_auth(&state, &headers).await?;
    let id = parse_id(&id)?;

    let mut tx = state.pool.begin().await.map_err(media::internal)?;
    let sql = format!("{SELECT_BARIS} WHERE id = ? AND user_id = ? FOR UPDATE");
    let row = sqlx::query(&sql)
        .bind(id)
        .bind(user.user_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(media::internal)?;
    let Some(baris) = row
        .as_ref()
        .map(map_baris)
        .transpose()
        .map_err(media::internal)?
        .filter(|b| milik_sendiri(b.user_id, user.user_id))
    else {
        let _ = tx.rollback().await;
        return Err(Galat::tidak_ditemukan());
    };

    let dirs = media::delete_collection(&mut tx, MODEL, baris.id, COLLECTION, None).await?;
    sqlx::query("DELETE FROM tbl_scan_dokumen WHERE id = ? AND user_id = ?")
        .bind(baris.id)
        .bind(user.user_id)
        .execute(&mut *tx)
        .await
        .map_err(media::internal)?;
    tx.commit().await.map_err(media::internal)?;
    media::remove_dirs(&dirs).await;

    Ok(Json(json!({
        "success": true,
        "message": "Hasil scan berhasil dihapus",
    }))
    .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn pdf_dikenali_dari_magic_bytes() {
        assert!(pdf_valid(b"%PDF-1.4\nisi"));
        assert!(pdf_valid(b"%PDF-2.0"));
        assert!(!pdf_valid(b"%PDF"));
        assert!(!pdf_valid(b" %PDF-1.4"));
        assert!(!pdf_valid(&[0xFF, 0xD8, 0xFF, 0xE0]));
        assert!(!pdf_valid(b""));
        assert!(!pdf_valid(b"<html>%PDF-1.4</html>"));
    }

    #[test]
    fn judul_kosong_memakai_pola_scan_arumanis_wib() {
        // 2026-12-26 02:26 UTC = 09:26 WIB.
        let sekarang = Utc.with_ymd_and_hms(2026, 12, 26, 2, 26, 36).unwrap();
        assert_eq!(judul_bawaan(sekarang), "scan-arumanis-20261226-0926");
        assert_eq!(
            normalisasi_judul(None, sekarang).unwrap(),
            "scan-arumanis-20261226-0926"
        );
        assert_eq!(
            normalisasi_judul(Some("   "), sekarang).unwrap(),
            "scan-arumanis-20261226-0926"
        );
        assert_eq!(
            normalisasi_judul(Some(".pdf"), sekarang).unwrap(),
            "scan-arumanis-20261226-0926"
        );
        // Lewat tengah malam WIB: tanggal ikut WIB, bukan UTC.
        let malam = Utc.with_ymd_and_hms(2026, 12, 26, 17, 5, 0).unwrap();
        assert_eq!(judul_bawaan(malam), "scan-arumanis-20261227-0005");
    }

    #[test]
    fn judul_dinormalisasi_tanpa_akhiran_pdf() {
        let sekarang = Utc::now();
        assert_eq!(
            normalisasi_judul(Some("  Berita Acara  "), sekarang).unwrap(),
            "Berita Acara"
        );
        assert_eq!(
            normalisasi_judul(Some("Berita Acara.PDF"), sekarang).unwrap(),
            "Berita Acara"
        );
        assert_eq!(normalisasi_judul(Some("a\r\nb"), sekarang).unwrap(), "ab");
        // Akhiran multibyte tidak boleh panik saat cek `.pdf`.
        assert_eq!(
            normalisasi_judul(Some("Keterangan éé"), sekarang).unwrap(),
            "Keterangan éé"
        );
        let panjang = "x".repeat(MAKS_JUDUL + 1);
        let galat = normalisasi_judul(Some(&panjang), sekarang).unwrap_err();
        assert_eq!(galat.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(galat.kode, "judul_tidak_valid");
    }

    #[test]
    fn jumlah_halaman_opsional_tapi_harus_wajar() {
        assert_eq!(parse_jumlah_halaman(None).unwrap(), None);
        assert_eq!(parse_jumlah_halaman(Some("")).unwrap(), None);
        assert_eq!(parse_jumlah_halaman(Some(" 12 ")).unwrap(), Some(12));
        for buruk in ["0", "-1", "1.5", "abc", "10001"] {
            let galat = parse_jumlah_halaman(Some(buruk)).unwrap_err();
            assert_eq!(galat.kode, "jumlah_halaman_tidak_valid", "{buruk}");
        }
    }

    #[test]
    fn kepemilikan_ketat_tanpa_pengecualian() {
        assert!(milik_sendiri(7, 7));
        assert!(!milik_sendiri(7, 8));
        assert!(!milik_sendiri(7, 1));
    }

    #[test]
    fn id_path_buruk_sama_dengan_tidak_ditemukan() {
        assert_eq!(parse_id("42").unwrap(), 42);
        for buruk in ["0", "-1", "abc", "1.5", ""] {
            assert_eq!(
                parse_id(buruk).unwrap_err().status,
                StatusCode::NOT_FOUND,
                "{buruk}"
            );
        }
    }

    #[test]
    fn nama_unduhan_aman_dari_judul() {
        assert_eq!(nama_berkas_unduh("Berita Acara"), "Berita Acara.pdf");
        assert_eq!(nama_berkas_unduh("../../etc/passwd"), "etcpasswd.pdf");
        assert_eq!(nama_berkas_unduh("a\"b\r\nc"), "abc.pdf");
        assert_eq!(nama_berkas_unduh("..."), "scan-arumanis.pdf");
        assert_eq!(nama_berkas_unduh(""), "scan-arumanis.pdf");
        assert_eq!(
            content_disposition("Berita Acara"),
            "attachment; filename=\"Berita Acara.pdf\""
        );
        // Non-ASCII: fallback ASCII + filename* UTF-8.
        let cd = content_disposition("Surat Keterangan é");
        assert!(
            cd.starts_with("attachment; filename=\"Surat Keterangan _.pdf\""),
            "{cd}"
        );
        assert!(
            cd.contains("filename*=UTF-8''Surat%20Keterangan%20%C3%A9.pdf"),
            "{cd}"
        );
    }
}
