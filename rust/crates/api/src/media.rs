//! Berkas media ala Spatie Media Library (disk `public`), dipakai foto dan berkas.
//!
//! Path: `{storage}/{media_id}/{file_name}`, URL: `{APP_URL}/storage/{media_id}/{file_name}`.
//! Akar storage dibaca dari env `PUBLIC_STORAGE_PATH`, default `storage/app/public` di repo Laravel.
//! Thumbnail `thumb` dibuat sinkron seperti `->nonQueued()` di Laravel: crop 120x120 ke `conversions/`.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

use axum::http::StatusCode;
use shared::ApiError;
use sqlx::{MySql, MySqlPool, Row, Transaction};

use crate::notify::new_uuid;

/// Batas `max:51200` (KB) pada aturan `file`.
pub const MAX_FILE_BYTES: usize = 51_200 * 1024;

/// Berkas unggahan: nama asli dan isinya.
#[derive(Debug, Clone, PartialEq)]
pub struct Upload {
    pub original_name: String,
    pub bytes: Vec<u8>,
}

impl Upload {
    /// `getClientOriginalExtension()`: ekstensi dari nama asli, apa adanya.
    pub fn extension(&self) -> String {
        Path::new(&self.original_name)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_string()
    }

    /// `pathinfo(..., PATHINFO_FILENAME)`: nama tanpa ekstensi, dipakai sebagai `name` media.
    pub fn stem(&self) -> String {
        Path::new(&self.original_name)
            .file_stem()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_string()
    }
}

/// Tipe MIME JPEG atau PNG dari isi berkas (magic number). `None` bila bukan keduanya.
pub fn image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some("image/png")
    } else {
        None
    }
}

/// Akar `storage/app/public`.
pub fn storage_root() -> PathBuf {
    std::env::var_os("PUBLIC_STORAGE_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../../storage/app/public"
            ))
        })
}

/// Direktori satu media: `{storage}/{media_id}`.
pub fn media_dir(media_id: u64) -> PathBuf {
    storage_root().join(media_id.to_string())
}

pub fn internal(e: impl std::fmt::Display) -> ApiError {
    ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

/// Media yang sudah disimpan. `dir` perlu dihapus bila transaksi gagal.
pub struct Stored {
    pub media_id: u64,
    pub file_name: String,
    pub dir: PathBuf,
}

/// Ekstensi yang boleh tersimpan di disk publik. Berkas disajikan langsung
/// dari `/storage`, jadi ekstensi aktif (html, svg, js, php, exe, sh, dan
/// sejenisnya) tidak pernah boleh lolos dari nama klien. SVG/ICO hanya untuk
/// logo/favicon app-settings yang memang divalidasi di handler-nya.
const ALLOWED_EXTENSIONS: &[&str] = &[
    "jpg", "jpeg", "png", "gif", "webp", "bmp", "pdf", "doc", "docx", "xls", "xlsx", "ppt",
    "pptx", "odt", "ods", "odp", "rtf", "txt", "csv", "zip", "rar", "7z", "kml", "kmz", "mp4",
    "webm", "mov", "ogg", "mp3", "wav", "m4a", "dwg", "bin", "json", "md", "heic", "heif",
    "avif", "tif", "tiff", "opus",
];

/// Ekstensi berbasis ZIP: isi tidak bisa dibedakan satu sama lain dari magic
/// bytes saja, jadi ekstensi klaim dipertahankan bila termasuk kelompok ini.
const ZIP_FAMILY: &[&str] = &["zip", "docx", "xlsx", "pptx", "odt", "ods", "odp", "kmz"];

/// Ekstensi OLE (Office lama): sama, klaim dipertahankan dalam kelompoknya.
const OLE_FAMILY: &[&str] = &["doc", "xls", "ppt"];

fn mime_for_extension(ext: &str) -> &'static str {
    match ext {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "ico" => "image/x-icon",
        "pdf" => "application/pdf",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "odt" => "application/vnd.oasis.opendocument.text",
        "ods" => "application/vnd.oasis.opendocument.spreadsheet",
        "odp" => "application/vnd.oasis.opendocument.presentation",
        "rtf" => "application/rtf",
        "txt" => "text/plain",
        "csv" => "text/csv",
        "zip" | "kmz" => "application/zip",
        "rar" => "application/vnd.rar",
        "7z" => "application/x-7z-compressed",
        "kml" => "application/vnd.google-earth.kml+xml",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "ogg" => "audio/ogg",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "m4a" => "audio/mp4",
        "dwg" => "image/vnd.dwg",
        "json" => "application/json",
        "md" => "text/markdown",
        "heic" => "image/heic",
        "heif" => "image/heif",
        "avif" => "image/avif",
        "tif" | "tiff" => "image/tiff",
        "opus" => "audio/opus",
        _ => "application/octet-stream",
    }
}

enum Sniffed {
    /// Tipe pasti dari isi: (ekstensi, mime).
    Exact(&'static str, &'static str),
    Zip,
    Ole,
    /// Konten aktif (HTML/SVG/skrip) yang tidak boleh tersimpan apa adanya.
    Active,
    Unknown,
}

fn sniff(bytes: &[u8]) -> Sniffed {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Sniffed::Exact("jpg", "image/jpeg");
    }
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Sniffed::Exact("png", "image/png");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Sniffed::Exact("gif", "image/gif");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Sniffed::Exact("webp", "image/webp");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        return Sniffed::Exact("wav", "audio/wav");
    }
    if bytes.starts_with(b"BM") && bytes.len() > 26 {
        return Sniffed::Exact("bmp", "image/bmp");
    }
    if bytes.starts_with(&[0, 0, 1, 0]) {
        return Sniffed::Exact("ico", "image/x-icon");
    }
    if bytes.starts_with(b"%PDF-") {
        return Sniffed::Exact("pdf", "application/pdf");
    }
    if bytes.starts_with(b"PK\x03\x04") || bytes.starts_with(b"PK\x05\x06") {
        return Sniffed::Zip;
    }
    if bytes.starts_with(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]) {
        return Sniffed::Ole;
    }
    if bytes.starts_with(b"Rar!\x1A\x07") {
        return Sniffed::Exact("rar", "application/vnd.rar");
    }
    if bytes.starts_with(&[0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C]) {
        return Sniffed::Exact("7z", "application/x-7z-compressed");
    }
    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        return if &bytes[8..12] == b"qt  " {
            Sniffed::Exact("mov", "video/quicktime")
        } else if &bytes[8..11] == b"M4A" {
            Sniffed::Exact("m4a", "audio/mp4")
        } else if matches!(&bytes[8..12], b"heic" | b"heix" | b"mif1" | b"msf1") {
            Sniffed::Exact("heic", "image/heic")
        } else if &bytes[8..12] == b"avif" {
            Sniffed::Exact("avif", "image/avif")
        } else {
            Sniffed::Exact("mp4", "video/mp4")
        };
    }
    if bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return Sniffed::Exact("webm", "video/webm");
    }
    if bytes.starts_with(b"OggS") {
        return Sniffed::Exact("ogg", "audio/ogg");
    }
    if bytes.starts_with(b"ID3")
        || (bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] & 0xE0 == 0xE0)
    {
        return Sniffed::Exact("mp3", "audio/mpeg");
    }
    // Konten teks aktif: HTML/SVG/skrip tidak boleh menyamar sebagai berkas lain.
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(4096)]).to_ascii_lowercase();
    let head = head.trim_start_matches(['\u{feff}', ' ', '\t', '\r', '\n']);
    if head.starts_with("<!doctype html")
        || head.starts_with("<html")
        || head.starts_with("<script")
        || head.starts_with("<svg")
        || (head.starts_with("<?xml") && head.contains("<svg"))
    {
        return Sniffed::Active;
    }
    Sniffed::Unknown
}

/// Tentukan ekstensi dan MIME yang benar-benar tersimpan, dari isi berkas
/// bila dikenali, bukan dari nama klien. `claimed_ext` adalah ekstensi dari
/// nama asli/`file_name` pemanggil (huruf kecil). SVG/ICO hanya diizinkan
/// untuk koleksi app-settings (logo/favicon).
fn resolve_stored_type(
    bytes: &[u8],
    claimed_ext: &str,
    collection: &str,
) -> Result<(&'static str, &'static str), ApiError> {
    let reject = || {
        ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Tipe berkas tidak didukung.",
        )
    };
    let app_settings = collection == "app-settings";
    match sniff(bytes) {
        Sniffed::Exact(ext, mime) => {
            if ext == "ico" && !app_settings {
                return Err(reject());
            }
            Ok((ext, mime))
        }
        Sniffed::Zip => {
            if ZIP_FAMILY.contains(&claimed_ext) {
                Ok((
                    ZIP_FAMILY.iter().find(|e| **e == claimed_ext).unwrap(),
                    mime_for_extension(claimed_ext),
                ))
            } else {
                Ok(("zip", "application/zip"))
            }
        }
        Sniffed::Ole => {
            if OLE_FAMILY.contains(&claimed_ext) {
                Ok((
                    OLE_FAMILY.iter().find(|e| **e == claimed_ext).unwrap(),
                    mime_for_extension(claimed_ext),
                ))
            } else {
                Ok(("doc", "application/msword"))
            }
        }
        Sniffed::Active => {
            // Logo/favicon SVG sah hanya di app-settings dan hanya bila
            // klaimnya memang svg; HTML/skrip selalu ditolak.
            let head =
                String::from_utf8_lossy(&bytes[..bytes.len().min(4096)]).to_ascii_lowercase();
            if app_settings && claimed_ext == "svg" && head.contains("<svg") {
                Ok(("svg", "image/svg+xml"))
            } else {
                Err(reject())
            }
        }
        Sniffed::Unknown => {
            if claimed_ext.is_empty() {
                Ok(("bin", "application/octet-stream"))
            } else if ALLOWED_EXTENSIONS.contains(&claimed_ext) {
                Ok((
                    ALLOWED_EXTENSIONS
                        .iter()
                        .find(|e| **e == claimed_ext)
                        .unwrap(),
                    mime_for_extension(claimed_ext),
                ))
            } else {
                Err(reject())
            }
        }
    }
}

/// Nama berkas di disk: batang nama dari pemanggil (tanpa direktori) dengan
/// ekstensi hasil resolusi, atau `{uuid}.{ext}` bila pemanggil tidak memberi nama.
fn stored_file_name(file_name: Option<String>, uuid: &str, ext: &str) -> String {
    match file_name {
        Some(name) => {
            let base = Path::new(&name)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("");
            let stem = Path::new(base)
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty() && *s != "." && *s != "..")
                .unwrap_or(uuid);
            format!("{stem}.{ext}")
        }
        None => format!("{uuid}.{ext}"),
    }
}

/// Simpan berkas ke disk dan tulis satu baris `media` dalam transaksi.
/// Berkas ditulis sebelum commit: pemanggil menghapus `Stored::dir` bila transaksi gagal.
/// `thumb`: buat konversi `thumb` untuk gambar (hanya foto, `Foto::registerMediaConversions`).
pub async fn attach(
    tx: &mut Transaction<'_, MySql>,
    model_type: &str,
    model_id: u64,
    collection: &str,
    upload: &Upload,
    mime: &str,
    thumb: bool,
) -> Result<Stored, ApiError> {
    attach_named(tx, model_type, model_id, collection, upload, mime, thumb, None).await
}

/// Sama dengan `attach`, tetapi nama berkas di disk bisa ditentukan (`usingFileName` di Laravel).
/// `file_name` `None` memakai `{uuid}.{ext}`.
#[allow(clippy::too_many_arguments)]
pub async fn attach_named(
    tx: &mut Transaction<'_, MySql>,
    model_type: &str,
    model_id: u64,
    collection: &str,
    upload: &Upload,
    _mime: &str,
    thumb: bool,
    file_name: Option<String>,
) -> Result<Stored, ApiError> {
    // Ekstensi/MIME tersimpan ditentukan dari isi berkas dan allowlist,
    // bukan nama klien atau MIME dari pemanggil.
    let claimed_ext = file_name
        .as_deref()
        .and_then(|n| Path::new(n).extension().and_then(|e| e.to_str()))
        .map(|e| e.to_ascii_lowercase())
        .filter(|e| !e.is_empty())
        .unwrap_or_else(|| upload.extension().to_ascii_lowercase());
    let (ext, mime) = resolve_stored_type(&upload.bytes, &claimed_ext, collection)?;
    let next: i64 = sqlx::query_scalar(
        "SELECT CAST(COALESCE(MAX(order_column), 0) + 1 AS SIGNED) FROM media WHERE model_type = ? AND model_id = ?",
    )
    .bind(model_type)
    .bind(model_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(internal)?;

    let uuid = new_uuid();
    let file_name = stored_file_name(file_name, &uuid, ext);
    let res = sqlx::query(
        "INSERT INTO media (model_type, model_id, uuid, collection_name, name, file_name, mime_type, disk, conversions_disk, \
         size, manipulations, custom_properties, generated_conversions, responsive_images, order_column, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, 'public', 'public', ?, '[]', '[]', '[]', '[]', ?, NOW(), NOW())",
    )
    .bind(model_type)
    .bind(model_id)
    .bind(&uuid)
    .bind(collection)
    .bind(upload.stem())
    .bind(&file_name)
    .bind(mime)
    .bind(upload.bytes.len() as u64)
    .bind(next)
    .execute(&mut **tx)
    .await
    .map_err(internal)?;
    let media_id = res.last_insert_id();

    let dir = media_dir(media_id);
    tokio::fs::create_dir_all(&dir).await.map_err(internal)?;
    let written = write_original(&dir, &file_name, upload, media_id, mime, thumb, tx).await;
    if let Err(e) = written {
        let _ = tokio::fs::remove_dir_all(&dir).await;
        return Err(e);
    }

    Ok(Stored {
        media_id,
        file_name,
        dir,
    })
}

/// Tulis berkas asli dan, untuk gambar, thumbnail `thumb` (`generated_conversions`).
async fn write_original(
    dir: &Path,
    file_name: &str,
    upload: &Upload,
    media_id: u64,
    mime: &str,
    thumb: bool,
    tx: &mut Transaction<'_, MySql>,
) -> Result<(), ApiError> {
    tokio::fs::write(dir.join(file_name), &upload.bytes)
        .await
        .map_err(internal)?;
    if !thumb || !mime.starts_with("image/") {
        return Ok(());
    }
    let ext = Path::new(file_name)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("jpg")
        .to_string();
    let source = upload.bytes.clone();
    let thumb = tokio::task::spawn_blocking(move || make_thumb(&source))
        .await
        .map_err(internal)?
        .map_err(internal)?;
    let thumb_dir = dir.join("conversions");
    tokio::fs::create_dir_all(&thumb_dir)
        .await
        .map_err(internal)?;
    let stem = file_name
        .strip_suffix(&format!(".{ext}"))
        .unwrap_or(file_name);
    tokio::fs::write(thumb_dir.join(thumb_file_name(stem, &ext)), thumb)
        .await
        .map_err(internal)?;
    sqlx::query("UPDATE media SET generated_conversions = '{\"thumb\": true}' WHERE id = ?")
        .bind(media_id)
        .execute(&mut **tx)
        .await
        .map_err(internal)?;
    Ok(())
}

/// Nama berkas thumbnail seperti Spatie: `{nama}-thumb.{ext}`.
pub fn thumb_file_name(stem: &str, ext: &str) -> String {
    format!("{stem}-thumb.{ext}")
}

/// Crop 120x120 (`Fit::Crop`), lalu encode dengan format sumber.
pub fn make_thumb(source: &[u8]) -> Result<Vec<u8>, image::ImageError> {
    let img = image::load_from_memory(source)?;
    let thumb = img.resize_to_fill(120, 120, image::imageops::FilterType::Lanczos3);
    let format = image::guess_format(source)?;
    let mut out = std::io::Cursor::new(Vec::new());
    thumb.write_to(&mut out, format)?;
    Ok(out.into_inner())
}

/// Ringkasan `regenerate_missing_thumbs`.
#[derive(Debug, Default, Clone, Copy)]
pub struct ThumbReport {
    /// Baris media gambar yang diperiksa.
    pub checked: u64,
    /// Thumbnail sudah ada.
    pub present: u64,
    /// Thumbnail dibuat (atau akan dibuat, pada dry-run).
    pub created: u64,
    /// Berkas asli tidak ada di disk, jadi tidak bisa dibuatkan thumbnail.
    pub missing_original: u64,
    /// Gagal membaca atau men-decode berkas asli.
    pub failed: u64,
}

/// Membuat ulang thumbnail yang hilang untuk satu koleksi (`model_type` + `collection`).
/// Hanya menulis berkas thumbnail yang belum ada. Berkas asli tidak diubah.
/// Dengan `dry_run`, tidak ada yang ditulis: hanya dihitung.
pub async fn regenerate_missing_thumbs(
    pool: &MySqlPool,
    model_type: &str,
    collection: &str,
    dry_run: bool,
) -> Result<ThumbReport, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT CAST(id AS SIGNED) AS id, file_name, mime_type FROM media \
         WHERE model_type = ? AND collection_name = ? ORDER BY id",
    )
    .bind(model_type)
    .bind(collection)
    .fetch_all(pool)
    .await?;

    let mut report = ThumbReport::default();
    for row in rows {
        let mime: String = row.try_get("mime_type")?;
        if !mime.starts_with("image/") {
            continue;
        }
        report.checked += 1;
        let id = row.try_get::<i64, _>("id")? as u64;
        let file_name: String = row.try_get("file_name")?;

        let dir = media_dir(id);
        let original = dir.join(&file_name);
        if !tokio::fs::try_exists(&original).await.unwrap_or(false) {
            report.missing_original += 1;
            continue;
        }

        let ext = Path::new(&file_name)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("jpg")
            .to_string();
        let stem = file_name
            .strip_suffix(&format!(".{ext}"))
            .unwrap_or(&file_name)
            .to_string();
        let thumb_path = dir.join("conversions").join(thumb_file_name(&stem, &ext));
        if tokio::fs::try_exists(&thumb_path).await.unwrap_or(false) {
            report.present += 1;
            continue;
        }
        if dry_run {
            report.created += 1;
            continue;
        }

        let made = match tokio::fs::read(&original).await {
            Ok(bytes) => tokio::task::spawn_blocking(move || make_thumb(&bytes))
                .await
                .ok()
                .and_then(Result::ok),
            Err(_) => None,
        };
        let Some(thumb) = made else {
            tracing::warn!(media_id = id, file = %file_name, "gagal membuat thumbnail");
            report.failed += 1;
            continue;
        };

        tokio::fs::create_dir_all(thumb_path.parent().unwrap_or(&dir)).await.ok();
        if tokio::fs::write(&thumb_path, thumb).await.is_err() {
            report.failed += 1;
            continue;
        }
        sqlx::query("UPDATE media SET generated_conversions = '{\"thumb\": true}' WHERE id = ?")
            .bind(id as i64)
            .execute(pool)
            .await?;
        report.created += 1;
    }
    Ok(report)
}

/// Media yang berkas aslinya hilang di disk: `(media_id, model_id, file_name)`.
pub async fn missing_originals(
    pool: &MySqlPool,
    model_type: &str,
    collection: &str,
) -> Result<Vec<(u64, u64, String)>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT CAST(id AS SIGNED) AS id, CAST(model_id AS SIGNED) AS model_id, file_name, mime_type \
         FROM media WHERE model_type = ? AND collection_name = ? ORDER BY id",
    )
    .bind(model_type)
    .bind(collection)
    .fetch_all(pool)
    .await?;

    let mut out = Vec::new();
    for row in rows {
        let mime: String = row.try_get("mime_type")?;
        if !mime.starts_with("image/") {
            continue;
        }
        let id = row.try_get::<i64, _>("id")? as u64;
        let model_id = row.try_get::<i64, _>("model_id")? as u64;
        let file_name: String = row.try_get("file_name")?;
        if !tokio::fs::try_exists(media_dir(id).join(&file_name)).await.unwrap_or(false) {
            out.push((id, model_id, file_name));
        }
    }
    Ok(out)
}

/// Hapus semua media satu koleksi: baris `media` dalam transaksi, direktori berkasnya dikembalikan
/// untuk dihapus setelah commit. `keep` tidak ikut dihapus (dipakai saat mengganti berkas).
pub async fn delete_collection(
    tx: &mut Transaction<'_, MySql>,
    model_type: &str,
    model_id: u64,
    collection: &str,
    keep: Option<u64>,
) -> Result<Vec<PathBuf>, ApiError> {
    let ids: Vec<u64> = sqlx::query_scalar(
        "SELECT id FROM media WHERE model_type = ? AND model_id = ? AND collection_name = ? ORDER BY id",
    )
    .bind(model_type)
    .bind(model_id)
    .bind(collection)
    .fetch_all(&mut **tx)
    .await
    .map_err(internal)?;

    let mut dirs = Vec::new();
    for id in ids.into_iter().filter(|id| Some(*id) != keep) {
        sqlx::query("DELETE FROM media WHERE id = ?")
            .bind(id)
            .execute(&mut **tx)
            .await
            .map_err(internal)?;
        dirs.push(media_dir(id));
    }
    Ok(dirs)
}

/// Hapus direktori berkas. Gagal dibaca tidak menggagalkan request (sama dengan Spatie yang
/// hanya memberi peringatan).
pub async fn remove_dirs(dirs: &[PathBuf]) {
    for dir in dirs {
        let _ = tokio::fs::remove_dir_all(dir).await;
    }
}

/// Metadata satu media (untuk `BerkasResource`).
#[derive(Debug, Clone, PartialEq)]
pub struct MediaInfo {
    pub id: u64,
    pub file_name: String,
    pub name: String,
    pub mime_type: String,
    pub size: u64,
}

/// Jumlah `model_id` maksimum per query batch media. Daftar tanpa paginasi
/// bisa memuat 10.000 baris; chunk menjaga jumlah placeholder dan baris
/// media yang kembali tetap terbatas per query.
const BATCH_CHUNK: usize = 1000;

/// Id unik untuk klausa `IN (...)`, urutan tidak penting karena hasilnya map.
fn unique_ids(model_ids: &[u64]) -> Vec<u64> {
    let mut seen = HashSet::with_capacity(model_ids.len());
    model_ids
        .iter()
        .copied()
        .filter(|id| seen.insert(*id))
        .collect()
}

/// Media pertama koleksi (`getFirstMedia`), urut `order_column`.
pub async fn first_media(
    pool: &MySqlPool,
    model_type: &str,
    model_id: u64,
    collection: &str,
) -> Result<Option<MediaInfo>, sqlx::Error> {
    Ok(first_media_map(pool, model_type, &[model_id], collection)
        .await?
        .remove(&model_id))
}

/// Media pertama koleksi untuk banyak model sekaligus: satu query per chunk
/// `model_id IN (...)`, bukan satu query per model. Pilihan per model sama
/// persis dengan `first_media`: urut `order_column, id`, ambil yang pertama.
/// Model tanpa media tidak ada di map.
pub async fn first_media_map(
    pool: &MySqlPool,
    model_type: &str,
    model_ids: &[u64],
    collection: &str,
) -> Result<HashMap<u64, MediaInfo>, sqlx::Error> {
    let ids = unique_ids(model_ids);
    let mut out: HashMap<u64, MediaInfo> = HashMap::with_capacity(ids.len());
    for chunk in ids.chunks(BATCH_CHUNK) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "SELECT CAST(model_id AS UNSIGNED) AS model_id, CAST(id AS UNSIGNED) AS id, file_name, name, \
             COALESCE(mime_type, '') AS mime_type, CAST(size AS UNSIGNED) AS size FROM media \
             WHERE model_type = ? AND collection_name = ? AND model_id IN ({placeholders}) \
             ORDER BY model_id, order_column, id"
        );
        let mut q = sqlx::query(&sql).bind(model_type).bind(collection);
        for id in chunk {
            q = q.bind(*id);
        }
        for r in q.fetch_all(pool).await? {
            let model_id: u64 = r.try_get("model_id")?;
            // Baris pertama per model_id menurut urutan query adalah media
            // pertamanya; baris berikutnya untuk model yang sama dilewati.
            if out.contains_key(&model_id) {
                continue;
            }
            out.insert(
                model_id,
                MediaInfo {
                    id: r.try_get("id")?,
                    file_name: r.try_get("file_name")?,
                    name: r.try_get("name")?,
                    mime_type: r.try_get("mime_type")?,
                    size: r.try_get("size")?,
                },
            );
        }
    }
    Ok(out)
}

/// Tipe MIME dari ekstensi nama berkas (perkiraan `finfo`). Tidak dikenal: `application/octet-stream`.
pub fn mime_for_name(name: &str) -> &'static str {
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    mime_for_extension(&ext)
}

/// URL berkas pertama koleksi (`getFirstMediaUrl`) dan URL thumbnail-nya (`getFirstMediaUrl(..., 'thumb')`).
/// Kosong bila tidak ada (string kosong, seperti Laravel). Hanya disk `public` yang URL-nya diketahui.
pub async fn first_urls(
    pool: &MySqlPool,
    app_url: &str,
    model_type: &str,
    model_id: u64,
    collection: &str,
) -> Result<(String, String), sqlx::Error> {
    Ok(
        first_urls_map(pool, app_url, model_type, &[model_id], collection)
            .await?
            .remove(&model_id)
            .unwrap_or_default(),
    )
}

/// URL berkas pertama koleksi untuk banyak model sekaligus: satu query per
/// chunk `model_id IN (...)`, bukan satu query per model. Pilihan per model
/// sama persis dengan `first_urls`: urut `order_column, id`, ambil yang
/// pertama; bila media pertama itu bukan di disk `public`, hasilnya string
/// kosong (tidak jatuh ke media berikutnya). Model tanpa media tidak ada
/// di map.
pub async fn first_urls_map(
    pool: &MySqlPool,
    app_url: &str,
    model_type: &str,
    model_ids: &[u64],
    collection: &str,
) -> Result<HashMap<u64, (String, String)>, sqlx::Error> {
    let ids = unique_ids(model_ids);
    let mut out: HashMap<u64, (String, String)> = HashMap::with_capacity(ids.len());
    for chunk in ids.chunks(BATCH_CHUNK) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "SELECT CAST(model_id AS UNSIGNED) AS model_id, CAST(id AS UNSIGNED) AS id, disk, file_name, \
             CAST(generated_conversions AS CHAR) AS generated_conversions FROM media \
             WHERE model_type = ? AND collection_name = ? AND model_id IN ({placeholders}) \
             ORDER BY model_id, order_column, id"
        );
        let mut q = sqlx::query(&sql).bind(model_type).bind(collection);
        for id in chunk {
            q = q.bind(*id);
        }
        for r in q.fetch_all(pool).await? {
            let model_id: u64 = r.try_get("model_id")?;
            if out.contains_key(&model_id) {
                continue;
            }
            let disk: String = r.try_get("disk")?;
            let urls = if disk != "public" {
                (String::new(), String::new())
            } else {
                let media_id: u64 = r.try_get("id")?;
                let file_name: String = r.try_get("file_name")?;
                let generated: String = r.try_get("generated_conversions")?;
                public_urls(app_url, media_id, &file_name, &generated)
            };
            out.insert(model_id, urls);
        }
    }
    Ok(out)
}

/// URL asli dan thumbnail satu media di disk `public`. `generated` adalah kolom `generated_conversions`.
/// Thumbnail kosong bila konversi `thumb` belum dibuat.
pub fn public_urls(app_url: &str, media_id: u64, file_name: &str, generated: &str) -> (String, String) {
    let base = app_url.trim_end_matches('/');
    let original = format!("{base}/storage/{media_id}/{file_name}");
    let thumb = if generated.contains("\"thumb\"") {
        let ext = Path::new(file_name)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("jpg");
        let stem = file_name.strip_suffix(&format!(".{ext}")).unwrap_or(file_name);
        format!(
            "{base}/storage/{media_id}/conversions/{}",
            thumb_file_name(stem, ext)
        )
    } else {
        String::new()
    };
    (original, thumb)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unique_ids_dedupes_for_batch_in_clause() {
        assert_eq!(unique_ids(&[3, 1, 3, 2, 1]), vec![3, 1, 2]);
        assert!(unique_ids(&[]).is_empty());
    }

    #[test]
    fn detects_jpeg_and_png_by_content_not_name() {
        assert_eq!(image_mime(&[0xFF, 0xD8, 0xFF, 0xE0, 0]), Some("image/jpeg"));
        assert_eq!(
            image_mime(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0]),
            Some("image/png")
        );
        assert_eq!(image_mime(b"%PDF-1.4"), None);
        assert_eq!(image_mime(&[]), None);
    }

    #[test]
    fn name_and_extension_follow_laravel_pathinfo() {
        let u = Upload {
            original_name: "Foto Lapangan.v2.JPG".into(),
            bytes: vec![],
        };
        assert_eq!(u.stem(), "Foto Lapangan.v2");
        assert_eq!(u.extension(), "JPG");
        let none = Upload {
            original_name: "tanpa-ekstensi".into(),
            bytes: vec![],
        };
        assert_eq!(none.extension(), "");
    }
    #[test]
    fn stored_type_follows_content_not_client_name() {
        // JPEG bernama .html tersimpan sebagai .jpg, bukan ditolak dan bukan .html.
        let (ext, mime) = resolve_stored_type(&[0xFF, 0xD8, 0xFF, 0xE0], "html", "foto").unwrap();
        assert_eq!((ext, mime), ("jpg", "image/jpeg"));
        // HTML menyamar sebagai .jpg ditolak.
        assert!(resolve_stored_type(b"<html><script>alert(1)</script>", "jpg", "foto").is_err());
        assert!(resolve_stored_type(b"<?php system($_GET['c']);", "php", "berkas").is_err());
        assert!(resolve_stored_type(b"MZ\x90\x00", "exe", "berkas").is_err());
        // ZIP keluarga Office mempertahankan ekstensi klaimnya.
        let (ext, _) = resolve_stored_type(b"PK\x03\x04rest", "xlsx", "berkas").unwrap();
        assert_eq!(ext, "xlsx");
        let (ext, _) = resolve_stored_type(b"PK\x03\x04rest", "html", "berkas").unwrap();
        assert_eq!(ext, "zip");
        // Teks sah tetap lolos dengan ekstensi klaim yang diizinkan.
        let (ext, mime) = resolve_stored_type(b"a,b\n1,2\n", "csv", "berkas").unwrap();
        assert_eq!((ext, mime), ("csv", "text/csv"));
        // SVG hanya untuk logo/favicon app-settings.
        assert!(resolve_stored_type(b"<svg xmlns='x'></svg>", "svg", "lounge").is_err());
        let (ext, _) =
            resolve_stored_type(b"<svg xmlns='x'></svg>", "svg", "app-settings").unwrap();
        assert_eq!(ext, "svg");
        // Tanpa ekstensi dan isi tak dikenal: .bin, bukan tanpa ekstensi.
        let (ext, _) = resolve_stored_type(b"\x00\x01\x02", "", "berkas").unwrap();
        assert_eq!(ext, "bin");
    }

    #[test]
    fn stored_file_name_uses_resolved_extension_and_no_directories() {
        assert_eq!(
            stored_file_name(Some("../../evil.html".into()), "uuid-1", "jpg"),
            "evil.jpg"
        );
        assert_eq!(stored_file_name(None, "uuid-1", "pdf"), "uuid-1.pdf");
    }
}
