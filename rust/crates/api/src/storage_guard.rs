//! Guard penyajian berkas `GET /storage/{media_id}/{file}` dan
//! `GET /storage/{media_id}/conversions/{file}`.
//!
//! Sebelumnya Apache menyajikan `storage/app/public` statis tanpa login
//! (`Alias /storage` + `ProxyPass /storage !`), sehingga berkas privat
//! (berkas pekerjaan, foto, dokumen penyedia, dan lain-lain) terbaca siapa
//! pun yang tahu URL-nya. Modul ini memindahkan penyajian ke Rust: baris
//! `media` dicari dari `media_id`, koleksinya diklasifikasikan
//! publik/privat, lalu otorisasi per koleksi diterapkan sebelum berkas
//! di-streaming dari disk. URL dan berkas existing tidak berubah; tidak ada
//! berkas yang dipindah.
//!
//! Kredensial yang diterima:
//! - cookie `arumanis_token` / `arumanis_session` dan `Authorization: Bearer`
//!   (lewat `session::token_from_headers`, sama dengan endpoint API lain);
//! - signed URL HMAC (`?exp=&sig=`, TTL 72 jam) khusus media
//!   `Foto` koleksi `foto/pekerjaan` termasuk thumbnail, untuk klien mobile
//!   pengawasan yang merender foto tanpa header auth;
//! - kunci API `X-API-Key` scope `peripaan:read` khusus koleksi
//!   `PetaPeripaan`/`peripaan/kml` (mekanisme `public_v1`/`public_key`).
//!
//! Hasil penolakan: anonim ke privat 401 (bukan redirect), login tetapi
//! tidak berhak 403, media/koleksi tidak dikenal 404 (fail-closed).
//!
//! Catatan tahap: route ini inert di produksi selama Apache masih
//! meng-alias `/storage` statis. Cutover Apache adalah PR terpisah dan
//! tidak boleh di-merge/deploy sebelum guard ini live dan terverifikasi.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    body::Body,
    extract::{Path as UrlPath, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use shared::ApiError;
use sqlx::{MySqlPool, Row};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use crate::{access, berkas, bidang, kontrak, media, public_key, AppState};

type HmacSha256 = Hmac<Sha256>;

/// Umur signed URL foto: 72 jam.
pub const SIGNED_TTL_SECS: i64 = 72 * 60 * 60;

fn internal(e: impl std::fmt::Display) -> ApiError {
    ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

fn forbidden() -> ApiError {
    ApiError::new(
        StatusCode::FORBIDDEN,
        "Anda tidak memiliki akses untuk berkas ini",
    )
}

/// Kelas otorisasi satu pasangan (`model_type`, `collection_name`).
/// Pasangan di luar daftar audit adalah `Unknown` dan ditolak 404
/// (fail-closed), kecuali media dirujuk artikel blog terbit non-internal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    AppSetting,
    BlogAsset,
    Berkas,
    Foto,
    KontrakAddendum,
    KontrakRingkasanPreview,
    Penyedia,
    Sk,
    UsulanKegiatan,
    Tiket,
    SurveyLokasi,
    SkpJurnal,
    SkpBukti,
    UserDriveItem,
    ToolPdf,
    ScanDokumen,
    Event,
    Catatan,
    LoungeStory,
    LapanganPost,
    UserAvatar,
    PetaPeripaan,
    Unknown,
}

/// Nama kelas pendek dari `model_type` (`App\Models\Berkas` -> `Berkas`).
/// Baris legacy bisa menyimpan varian namespace; nama pendek adalah kunci
/// klasifikasi yang stabil.
fn short_model(model_type: &str) -> &str {
    model_type
        .trim()
        .trim_start_matches('\\')
        .rsplit('\\')
        .next()
        .unwrap_or("")
}

/// Klasifikasi audit koleksi media. Koleksi `conversions/` mengikuti induk,
/// jadi klasifikasi hanya dari baris media, bukan dari path permintaan.
pub fn classify(model_type: &str, collection: &str) -> Class {
    match (short_model(model_type), collection) {
        ("AppSetting", "app-settings") => Class::AppSetting,
        ("BlogAsset", "blog/videos") | ("BlogAsset", "blog/video-posters") => Class::BlogAsset,
        ("Berkas", "berkas/dokumen") => Class::Berkas,
        ("Foto", "foto/pekerjaan") => Class::Foto,
        ("KontrakAddendum", "kontrak/addendum") => Class::KontrakAddendum,
        ("Kontrak", "kontrak/ringkasan-preview") => Class::KontrakRingkasanPreview,
        ("Penyedia", "penyedia/dokumen") => Class::Penyedia,
        ("Sk", "sk/dokumen") => Class::Sk,
        ("UsulanKegiatan", "dokumen") => Class::UsulanKegiatan,
        ("Tiket", "attachment") => Class::Tiket,
        ("SurveyLokasi", "foto") => Class::SurveyLokasi,
        ("SkpJurnalKegiatan", "foto") => Class::SkpJurnal,
        ("SkpBukti", "foto") => Class::SkpBukti,
        ("UserDriveItem", "drive-file") => Class::UserDriveItem,
        ("ToolPdf", "pdf") => Class::ToolPdf,
        ("ScanDokumen", "scan/dokumen") => Class::ScanDokumen,
        ("Event", "event/attachments") => Class::Event,
        ("Catatan", "lampiran") => Class::Catatan,
        ("LoungeStory", "lounge/story") => Class::LoungeStory,
        ("LapanganPost", "lapangan/post") => Class::LapanganPost,
        ("User", "avatar") => Class::UserAvatar,
        ("PetaPeripaan", "peripaan/kml") => Class::PetaPeripaan,
        _ => Class::Unknown,
    }
}

/// Key `app-settings` yang berkasnya publik (logo, favicon, cover login).
/// Key lain, termasuk `kontrak_template_*` dan key tak dikenal, khusus admin.
pub fn is_public_setting_key(key: &str) -> bool {
    matches!(key, "logo" | "favicon" | "login_cover")
}

/// Baris `media` yang relevan untuk guard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaRow {
    pub id: u64,
    pub model_type: String,
    pub model_id: u64,
    pub collection: String,
    pub file_name: String,
    pub mime_type: String,
    pub disk: String,
}

/// Visibilitas hasil otorisasi, menentukan header cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Visibility {
    Public,
    Private,
}

/// Pengguna login beserta role-nya.
struct Actor {
    user_id: u64,
    roles: Vec<(u64, String)>,
}

impl Actor {
    fn is_admin(&self) -> bool {
        bidang::is_admin_roles(&self.roles)
    }

    fn role_names(&self) -> Vec<&str> {
        self.roles.iter().map(|(_, n)| n.as_str()).collect()
    }
}

// ---------------------------------------------------------------------------
// Signed URL foto (HMAC, TTL 72 jam)
// ---------------------------------------------------------------------------

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Kunci HMAC diturunkan dari `APP_KEY` (secret server existing, sudah
/// dipakai `crypt` dan fallback token OnlyOffice) dengan pemisahan domain,
/// supaya tanda tangan guard tidak bisa dipakai ulang di fitur lain.
/// `None` bila `APP_KEY` kosong/tidak ada: signed URL tidak diterbitkan dan
/// tidak diterima, jalur cookie/Bearer tetap jalan.
fn signing_key() -> Option<Vec<u8>> {
    let app_key = std::env::var("APP_KEY").ok()?;
    let app_key = app_key.trim();
    if app_key.is_empty() {
        return None;
    }
    let mut h = Sha256::new();
    h.update(b"arumanis-storage-signed-url-v1\0");
    h.update(app_key.as_bytes());
    Some(h.finalize().to_vec())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Tanda tangan terikat media dan berkas persis (`file_path` adalah
/// `{file}` atau `conversions/{file}`), sehingga sig foto asli tidak bisa
/// dipakai untuk thumbnail media lain atau sebaliknya.
fn signature(key: &[u8], media_id: u64, file_path: &str, exp: i64) -> String {
    let mut mac =
        HmacSha256::new_from_slice(key).expect("HMAC menerima kunci dengan panjang apa pun");
    mac.update(format!("storage:{media_id}:{file_path}:{exp}").as_bytes());
    hex(&mac.finalize().into_bytes())
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn verify_signature(
    key: &[u8],
    media_id: u64,
    file_path: &str,
    exp: i64,
    sig: &str,
    now: i64,
) -> bool {
    if exp < now {
        return false;
    }
    constant_time_eq(&signature(key, media_id, file_path, exp), sig)
}

/// Tambahkan `?exp=&sig=` ke URL `/storage/{id}/{file}` (atau
/// `.../conversions/{file}`) foto. URL kosong, bukan `/storage/...`, atau
/// `APP_KEY` tidak ada: dikembalikan apa adanya.
pub fn sign_storage_url(url: &str) -> String {
    if url.is_empty() {
        return url.to_string();
    }
    let Some(key) = signing_key() else {
        return url.to_string();
    };
    let Some((media_id, file_path)) = parse_storage_url(url) else {
        return url.to_string();
    };
    let exp = now_secs() + SIGNED_TTL_SECS;
    let sig = signature(&key, media_id, &file_path, exp);
    let sep = if url.contains('?') { '&' } else { '?' };
    format!("{url}{sep}exp={exp}&sig={sig}")
}

/// Ambil `(media_id, file_path)` dari URL yang memuat `/storage/{id}/...`.
fn parse_storage_url(url: &str) -> Option<(u64, String)> {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let idx = path.find("/storage/")?;
    let rest = &path[idx + "/storage/".len()..];
    let (id, file_path) = rest.split_once('/')?;
    let media_id: u64 = id.parse().ok()?;
    if file_path.is_empty() || file_path.contains("..") {
        return None;
    }
    Some((media_id, file_path.to_string()))
}

/// Apakah query membawa signed URL yang sah untuk media+berkas ini.
fn signed_ok(media_id: u64, file_path: &str, query: &HashMap<String, String>) -> bool {
    let (Some(exp), Some(sig)) = (query.get("exp"), query.get("sig")) else {
        return false;
    };
    let Ok(exp) = exp.parse::<i64>() else {
        return false;
    };
    let Some(key) = signing_key() else {
        return false;
    };
    verify_signature(&key, media_id, file_path, exp, sig, now_secs())
}

// ---------------------------------------------------------------------------
// Otorisasi per koleksi
// ---------------------------------------------------------------------------

async fn scalar_i64(pool: &MySqlPool, sql: &str, binds: &[i64]) -> Result<Option<i64>, ApiError> {
    let mut q = sqlx::query_scalar::<_, Option<i64>>(sql);
    for b in binds {
        q = q.bind(b);
    }
    q.fetch_optional(pool)
        .await
        .map_err(internal)
        .map(Option::flatten)
}

async fn count(pool: &MySqlPool, sql: &str, binds: &[i64]) -> Result<i64, ApiError> {
    let mut q = sqlx::query_scalar::<_, i64>(sql);
    for b in binds {
        q = q.bind(b);
    }
    q.fetch_one(pool).await.map_err(internal)
}

/// Pemilik (`user_id`) baris induk untuk koleksi owner-scoped.
/// `None` berarti baris induk tidak ada atau tidak punya pemilik.
async fn owner_of(pool: &MySqlPool, class: Class, model_id: u64) -> Result<Option<i64>, ApiError> {
    let sql = match class {
        Class::UsulanKegiatan => {
            "SELECT CAST(user_id AS SIGNED) FROM tbl_usulan_kegiatan WHERE id = ?"
        }
        Class::Tiket => "SELECT CAST(user_id AS SIGNED) FROM tbl_tiket WHERE id = ?",
        Class::SkpJurnal => "SELECT CAST(user_id AS SIGNED) FROM skp_jurnal_kegiatan WHERE id = ?",
        Class::SkpBukti => "SELECT CAST(user_id AS SIGNED) FROM skp_bukti WHERE id = ?",
        Class::UserDriveItem => "SELECT CAST(user_id AS SIGNED) FROM user_drive_items WHERE id = ?",
        Class::ToolPdf => {
            "SELECT CAST(user_id AS SIGNED) FROM tool_pdfs WHERE id = ? AND deleted_at IS NULL"
        }
        Class::ScanDokumen => {
            "SELECT CAST(user_id AS SIGNED) FROM tbl_scan_dokumen WHERE id = ?"
        }
        Class::Event => "SELECT CAST(user_id AS SIGNED) FROM tbl_events WHERE id = ?",
        Class::Catatan => "SELECT CAST(user_id AS SIGNED) FROM catatan WHERE id = ?",
        Class::LoungeStory => "SELECT CAST(user_id AS SIGNED) FROM tbl_lounge_story WHERE id = ?",
        _ => return Ok(None),
    };
    scalar_i64(pool, sql, &[model_id as i64]).await
}

/// Apakah user berhak atas bidang pekerjaan ini (jalur arumanis+:
/// `COALESCE(pekerjaan.bidang_id, kegiatan.bidang_id)` dalam penugasan
/// `bidang_user`; admin semua bidang).
async fn bidang_allows_pekerjaan(
    pool: &MySqlPool,
    actor: &Actor,
    pekerjaan_id: i64,
) -> Result<bool, ApiError> {
    if actor.is_admin() {
        return Ok(true);
    }
    let bidang_id = scalar_i64(
        pool,
        "SELECT CAST(COALESCE(p.bidang_id, k.bidang_id) AS SIGNED) \
         FROM tbl_pekerjaan p LEFT JOIN tbl_kegiatan k ON k.id = p.kegiatan_id WHERE p.id = ?",
        &[pekerjaan_id],
    )
    .await?;
    let Some(bidang_id) = bidang_id else {
        return Ok(false);
    };
    let bidangs = bidang::bidangs_of_user(pool, actor.user_id, &actor.roles)
        .await
        .map_err(internal)?;
    Ok(bidangs.iter().any(|b| b.id as i64 == bidang_id))
}

/// Scope pekerjaan: penugasan/kegiatan-role (`access::user_can_access`,
/// termasuk role akses penuh) atau bidang arumanis+.
async fn pekerjaan_allowed(
    pool: &MySqlPool,
    actor: &Actor,
    pekerjaan_id: i64,
) -> Result<bool, ApiError> {
    if access::user_can_access(pool, actor.user_id, &actor.roles, pekerjaan_id as u64)
        .await
        .map_err(internal)?
    {
        return Ok(true);
    }
    bidang_allows_pekerjaan(pool, actor, pekerjaan_id).await
}

/// Kontrak boleh dibaca user (`kontrak::ensure_kontrak_readable`: akses
/// penuh, penugasan pekerjaan anggota, atau bidang). Kontrak tidak ada
/// berarti tidak boleh.
async fn kontrak_allowed(
    state: &AppState,
    actor: &Actor,
    kontrak_id: i64,
) -> Result<bool, ApiError> {
    let Some(row) = kontrak::find_row(&state.pool, kontrak_id)
        .await
        .map_err(internal)?
    else {
        return Ok(false);
    };
    Ok(kontrak::ensure_kontrak_readable(state, actor.user_id, &row)
        .await
        .is_ok())
}

/// Media dirujuk `cover_image`/`content` artikel terbit non-internal.
/// `cover_image` adalah string bebas, jadi rujukan dicari sebagai
/// substring `storage/{media_id}/` (garis miring akhir mencegah id
/// berawalan sama ikut cocok).
async fn referenced_by_public_blog(pool: &MySqlPool, media_id: u64) -> Result<bool, ApiError> {
    let needle = format!("storage/{media_id}/");
    let n = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM tbl_blog WHERE is_published = 1 AND is_internal = 0 \
         AND (INSTR(COALESCE(cover_image, ''), ?) > 0 OR INSTR(COALESCE(content, ''), ?) > 0)",
    )
    .bind(&needle)
    .bind(&needle)
    .fetch_one(pool)
    .await
    .map_err(internal)?;
    Ok(n > 0)
}

/// Aktor login dari header, bila token ada dan sah. Token tidak sah
/// diperlakukan sebagai anonim (hasil akhirnya 401 untuk privat, sama
/// seperti tidak ada token).
async fn actor_from_headers(state: &AppState, headers: &HeaderMap) -> Option<Actor> {
    let token = crate::session::token_from_headers(headers, &state.session)?;
    let user = auth::authenticate(&state.pool, &token).await.ok()?;
    let roles = auth::login::roles_of(&state.pool, user.user_id)
        .await
        .ok()?;
    Some(Actor {
        user_id: user.user_id,
        roles,
    })
}

/// Putusan otorisasi satu media. Mengembalikan visibilitas bila boleh
/// disajikan; selain itu error 401/403/404 sesuai audit. Bila otorisasi
/// privat menolak, media yang dirujuk `cover_image`/`content` artikel
/// terbit non-internal tetap boleh publik (fallback cover string bebas),
/// kecuali `app-settings` yang klasifikasinya eksplisit per key.
async fn authorize(
    state: &AppState,
    media: &MediaRow,
    file_path: &str,
    headers: &HeaderMap,
    query: &HashMap<String, String>,
) -> Result<Visibility, ApiError> {
    match authorize_inner(state, media, file_path, headers, query).await {
        Ok(v) => Ok(v),
        Err(e) => {
            let class = classify(&media.model_type, &media.collection);
            if class != Class::AppSetting
                && referenced_by_public_blog(&state.pool, media.id).await?
            {
                Ok(Visibility::Public)
            } else {
                Err(e)
            }
        }
    }
}

async fn authorize_inner(
    state: &AppState,
    media: &MediaRow,
    file_path: &str,
    headers: &HeaderMap,
    query: &HashMap<String, String>,
) -> Result<Visibility, ApiError> {
    let pool = &state.pool;
    let class = classify(&media.model_type, &media.collection);

    // Publik yang tidak butuh login sama sekali.
    match class {
        Class::AppSetting => {
            let key: Option<String> =
                sqlx::query_scalar("SELECT `key` FROM app_settings WHERE id = ?")
                    .bind(media.model_id)
                    .fetch_optional(pool)
                    .await
                    .map_err(internal)?;
            if key.as_deref().is_some_and(is_public_setting_key) {
                return Ok(Visibility::Public);
            }
            // Key privat/tak dikenal: admin saja, di bawah.
        }
        Class::BlogAsset => {
            let row = sqlx::query(
                "SELECT CAST(a.user_id AS SIGNED) AS owner_id, \
                 CAST(COALESCE(b.is_published, 0) AS SIGNED) AS is_published, \
                 CAST(COALESCE(b.is_internal, 1) AS SIGNED) AS is_internal \
                 FROM tbl_blog_assets a LEFT JOIN tbl_blog b ON b.id = a.blog_id WHERE a.id = ?",
            )
            .bind(media.model_id)
            .fetch_optional(pool)
            .await
            .map_err(internal)?;
            if let Some(r) = &row {
                let published: i64 = r.try_get("is_published").map_err(internal)?;
                let internal_flag: i64 = r.try_get("is_internal").map_err(internal)?;
                if published == 1 && internal_flag == 0 {
                    return Ok(Visibility::Public);
                }
            }
            // Draft/internal/yatim: pemilik aset atau admin, di bawah.
            let owner = row.and_then(|r| r.try_get::<Option<i64>, _>("owner_id").ok().flatten());
            return owner_admin(state, headers, owner, false).await;
        }
        Class::Unknown => {
            // Fail-closed 404, termasuk untuk yang sudah login. Fallback
            // rujukan artikel terbit ditangani pembungkus `authorize`.
            return Err(ApiError::not_found());
        }
        _ => {}
    }

    // Signed URL khusus foto pekerjaan (mobile pengawasan tanpa header).
    if class == Class::Foto && signed_ok(media.id, file_path, query) {
        return Ok(Visibility::Private);
    }

    let actor = actor_from_headers(state, headers).await;

    // Peripaan: login apa saja, atau kunci API scope `peripaan:read`.
    if class == Class::PetaPeripaan {
        if actor.is_some() {
            return Ok(Visibility::Private);
        }
        if public_key::key_from_headers(headers).is_some() {
            public_key::authenticate(pool, headers, "peripaan:read").await?;
            return Ok(Visibility::Private);
        }
        return Err(ApiError::unauthenticated());
    }

    let Some(actor) = actor else {
        return Err(ApiError::unauthenticated());
    };

    let allowed = match class {
        Class::AppSetting | Class::Sk => actor.is_admin(),
        // Koleksi yang endpoint existing-nya hanya mensyaratkan login.
        Class::Penyedia | Class::SurveyLokasi | Class::UserAvatar => true,
        Class::LoungeStory => {
            // Login bila story masih hidup; sudah dihapus/tidak ada:
            // pemilik atau admin.
            let alive = count(
                pool,
                "SELECT COUNT(*) FROM tbl_lounge_story WHERE id = ? AND deleted_at IS NULL",
                &[media.model_id as i64],
            )
            .await?
                > 0;
            if alive {
                true
            } else {
                let owner = owner_of(pool, class, media.model_id).await?;
                actor.is_admin() || owner == Some(actor.user_id as i64)
            }
        }
        Class::Berkas => berkas_allowed(state, &actor, media.model_id).await?,
        Class::Foto => {
            let pekerjaan_id = scalar_i64(
                pool,
                "SELECT CAST(pekerjaan_id AS SIGNED) FROM tbl_foto WHERE id = ?",
                &[media.model_id as i64],
            )
            .await?;
            match pekerjaan_id {
                Some(p) => pekerjaan_allowed(pool, &actor, p).await?,
                None => actor.is_admin(),
            }
        }
        Class::LapanganPost => {
            let pekerjaan_id = scalar_i64(
                pool,
                "SELECT CAST(pekerjaan_id AS SIGNED) FROM tbl_lapangan_post WHERE id = ?",
                &[media.model_id as i64],
            )
            .await?;
            match pekerjaan_id {
                Some(p) => access::user_can_access(pool, actor.user_id, &actor.roles, p as u64)
                    .await
                    .map_err(internal)?,
                None => actor.is_admin(),
            }
        }
        Class::KontrakAddendum => {
            let kontrak_id = scalar_i64(
                pool,
                "SELECT CAST(kontrak_id AS SIGNED) FROM tbl_kontrak_addendums WHERE id = ?",
                &[media.model_id as i64],
            )
            .await?;
            match kontrak_id {
                Some(k) => kontrak_allowed(state, &actor, k).await?,
                None => actor.is_admin(),
            }
        }
        Class::KontrakRingkasanPreview => {
            kontrak_allowed(state, &actor, media.model_id as i64).await?
        }
        Class::UsulanKegiatan | Class::Catatan | Class::ToolPdf => {
            let owner = owner_of(pool, class, media.model_id).await?;
            actor.is_admin() || owner == Some(actor.user_id as i64)
        }
        // Audit dan hasil scan: pemilik saja (tanpa admin).
        Class::SkpJurnal | Class::SkpBukti | Class::Event | Class::ScanDokumen => {
            let owner = owner_of(pool, class, media.model_id).await?;
            owner == Some(actor.user_id as i64)
        }
        Class::Tiket => {
            let owner = owner_of(pool, class, media.model_id).await?;
            if actor.is_admin() || owner == Some(actor.user_id as i64) {
                true
            } else {
                // Tiket yang tampil sebagai kartu kanban terlihat semua
                // pengguna login di papan kanban.
                count(
                    pool,
                    "SELECT COUNT(*) FROM tbl_kanban_cards WHERE tiket_id = ?",
                    &[media.model_id as i64],
                )
                .await?
                    > 0
            }
        }
        Class::UserDriveItem => {
            let owner = owner_of(pool, class, media.model_id).await?;
            if actor.is_admin() || owner == Some(actor.user_id as i64) {
                true
            } else {
                count(
                    pool,
                    "SELECT COUNT(*) FROM user_drive_shares WHERE item_id = ? \
                     AND (shared_to_user_id IS NULL OR shared_to_user_id = ?)",
                    &[media.model_id as i64, actor.user_id as i64],
                )
                .await?
                    > 0
            }
        }
        Class::BlogAsset | Class::PetaPeripaan | Class::Unknown => {
            unreachable!("sudah diputuskan di atas")
        }
    };

    if allowed {
        Ok(Visibility::Private)
    } else {
        Err(forbidden())
    }
}

/// Pemilik atau admin, dengan 401 untuk anonim dan 403 untuk login lain.
async fn owner_admin(
    state: &AppState,
    headers: &HeaderMap,
    owner: Option<i64>,
    _unused: bool,
) -> Result<Visibility, ApiError> {
    let Some(actor) = actor_from_headers(state, headers).await else {
        return Err(ApiError::unauthenticated());
    };
    if actor.is_admin() || owner == Some(actor.user_id as i64) {
        Ok(Visibility::Private)
    } else {
        Err(forbidden())
    }
}

/// Scope berkas mengikuti `GET /api/berkas/{id}`: role lapangan
/// (pengawas/konsultan_pengawas murni) hanya milik sendiri + judul bersama
/// yang diaktifkan; role lain lewat scope pekerjaan primer/anggota kontrak
/// mirror. Bidang arumanis+ ditambah sebagai jalur alternatif karena
/// daftar berkas plus menampilkan berkas bidang yang sama.
async fn berkas_allowed(state: &AppState, actor: &Actor, berkas_id: u64) -> Result<bool, ApiError> {
    let Some(row) = berkas::find_row(&state.pool, berkas_id as i64)
        .await
        .map_err(internal)?
    else {
        return Ok(actor.is_admin());
    };
    let names = actor.role_names();
    let privileged = names
        .iter()
        .any(|n| ["admin", "manager", "super-admin", "operator"].contains(n));
    let field = names
        .iter()
        .any(|n| ["pengawas", "konsultan_pengawas"].contains(n));
    if field && !privileged {
        if berkas::visible_to_field(&state.pool, actor.user_id, &row).await? {
            return Ok(true);
        }
        return bidang_allows_pekerjaan(&state.pool, actor, row.pekerjaan_id).await;
    }
    if berkas::ensure_berkas_scope(state, actor.user_id, &row)
        .await
        .is_ok()
    {
        return Ok(true);
    }
    if bidang_allows_pekerjaan(&state.pool, actor, row.pekerjaan_id).await? {
        return Ok(true);
    }
    if let Some(kontrak_id) = row.kontrak_id {
        return kontrak_allowed(state, actor, kontrak_id).await;
    }
    Ok(false)
}

// ---------------------------------------------------------------------------
// Penyajian berkas: path aman, range, header
// ---------------------------------------------------------------------------

/// Nama berkas permintaan sah: satu segmen, tanpa pemisah path/kontrol.
fn valid_file_segment(file: &str) -> bool {
    !file.is_empty()
        && file != "."
        && file != ".."
        && !file.contains(['/', '\\'])
        && !file.chars().any(|c| c.is_control())
}

/// Berkas yang diminta cocok dengan baris media: asli harus persis
/// `file_name`; konversi harus `{stem}-{nama}.{ext}` dari berkas asli
/// (mencakup `thumb` dan konversi legacy lain), mengikuti induknya.
fn file_matches(media_file_name: &str, conversion: bool, requested: &str) -> bool {
    if !conversion {
        return requested == media_file_name;
    }
    let Some((stem, ext)) = media_file_name.rsplit_once('.') else {
        return false;
    };
    let Some(rest) = requested
        .strip_prefix(stem)
        .and_then(|r| r.strip_prefix('-'))
    else {
        return false;
    };
    match rest.rsplit_once('.') {
        Some((name, req_ext)) => {
            !name.is_empty() && !name.contains(['/', '\\']) && req_ext.eq_ignore_ascii_case(ext)
        }
        None => false,
    }
}

/// Selesaikan path di disk dengan canonicalize + cek prefix akar storage.
/// Symlink yang menunjuk keluar akar ditolak. `None` berarti 404.
pub fn resolve_under_root(
    root: &Path,
    media_id: u64,
    conversion: bool,
    file: &str,
) -> Option<PathBuf> {
    if !valid_file_segment(file) {
        return None;
    }
    let root = root.canonicalize().ok()?;
    let mut candidate = root.join(media_id.to_string());
    if conversion {
        candidate.push("conversions");
    }
    candidate.push(file);
    let resolved = candidate.canonicalize().ok()?;
    if !resolved.starts_with(&root) || !resolved.is_file() {
        return None;
    }
    Some(resolved)
}

/// Hasil parsing header `Range` satu rentang.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeOutcome {
    /// Abaikan header, sajikan utuh (200).
    Full,
    /// Rentang inklusif yang sah (206).
    Partial(u64, u64),
    /// Rentang berbentuk sah tetapi di luar berkas (416).
    Unsatisfiable,
}

/// Parsing `Range: bytes=...` satu rentang. Multi-rentang dan bentuk
/// rusak diabaikan (200 utuh, diizinkan RFC 9110); awal di luar berkas 416.
pub fn parse_range(header: Option<&str>, len: u64) -> RangeOutcome {
    let Some(value) = header else {
        return RangeOutcome::Full;
    };
    let Some(spec) = value.trim().strip_prefix("bytes=") else {
        return RangeOutcome::Full;
    };
    if spec.contains(',') {
        return RangeOutcome::Full;
    }
    let Some((start_s, end_s)) = spec.trim().split_once('-') else {
        return RangeOutcome::Full;
    };
    let (start_s, end_s) = (start_s.trim(), end_s.trim());
    if start_s.is_empty() {
        // Suffix: N byte terakhir.
        let Ok(suffix) = end_s.parse::<u64>() else {
            return RangeOutcome::Full;
        };
        if suffix == 0 || len == 0 {
            return if len == 0 && suffix > 0 {
                RangeOutcome::Unsatisfiable
            } else {
                RangeOutcome::Full
            };
        }
        return RangeOutcome::Partial(len.saturating_sub(suffix), len - 1);
    }
    let Ok(start) = start_s.parse::<u64>() else {
        return RangeOutcome::Full;
    };
    if start >= len {
        return RangeOutcome::Unsatisfiable;
    }
    if end_s.is_empty() {
        return RangeOutcome::Partial(start, len - 1);
    }
    let Ok(end) = end_s.parse::<u64>() else {
        return RangeOutcome::Full;
    };
    if end < start {
        return RangeOutcome::Full;
    }
    RangeOutcome::Partial(start, end.min(len - 1))
}

/// Apakah awal berkas tampak konten aktif (HTML/skrip/SVG).
fn looks_active(head: &[u8]) -> bool {
    let text = String::from_utf8_lossy(&head[..head.len().min(1024)]).to_ascii_lowercase();
    let text = text.trim_start_matches(['\u{feff}', ' ', '\t', '\r', '\n']);
    text.starts_with("<!doctype html")
        || text.starts_with("<html")
        || text.starts_with("<script")
        || text.starts_with("<svg")
        || (text.starts_with("<?xml") && text.contains("<svg"))
}

/// MIME tersimpan yang boleh dipercaya apa adanya. Di luar daftar ini
/// (termasuk `text/html`) jatuh ke tebakan ekstensi, lalu octet-stream.
fn trusted_mime(mime: &str) -> Option<String> {
    let base = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let ok = base.starts_with("image/")
        || base.starts_with("video/")
        || base.starts_with("audio/")
        || matches!(
            base.as_str(),
            "application/pdf"
                | "application/zip"
                | "application/vnd.google-earth.kml+xml"
                | "application/msword"
                | "application/vnd.ms-excel"
                | "application/vnd.ms-powerpoint"
                | "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
                | "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
                | "application/vnd.openxmlformats-officedocument.presentationml.presentation"
                | "application/vnd.oasis.opendocument.text"
                | "application/vnd.oasis.opendocument.spreadsheet"
                | "application/vnd.oasis.opendocument.presentation"
                | "application/rtf"
                | "application/json"
                | "text/plain"
                | "text/csv"
                | "text/markdown"
        );
    ok.then_some(base)
}

/// Content-Type dan inline/attachment yang aman untuk satu berkas.
/// Inline hanya tipe aman (gambar selain SVG non-app-settings, video,
/// audio, PDF, teks polos); sisanya attachment. Konten aktif yang
/// menyamar diturunkan ke octet-stream attachment, kecuali SVG
/// logo/favicon app-settings yang memang sah.
pub fn response_type(
    stored_mime: &str,
    file_name: &str,
    class: Class,
    head: &[u8],
) -> (String, bool) {
    let svg_setting = class == Class::AppSetting;
    if looks_active(head) {
        let is_svg = String::from_utf8_lossy(&head[..head.len().min(1024)])
            .to_ascii_lowercase()
            .contains("<svg");
        if !(svg_setting && is_svg) {
            return ("application/octet-stream".to_string(), false);
        }
        return ("image/svg+xml".to_string(), true);
    }
    let mime =
        trusted_mime(stored_mime).unwrap_or_else(|| media::mime_for_name(file_name).to_string());
    let inline = mime == "application/pdf"
        || mime == "text/plain"
        || mime.starts_with("video/")
        || mime.starts_with("audio/")
        || (mime.starts_with("image/") && (mime != "image/svg+xml" || svg_setting));
    (mime, inline)
}

/// Header cache + CSP. Publik boleh di-cache bersama; privat tidak boleh
/// masuk shared cache. CSP menahan skrip bila berkas dibuka langsung;
/// PDF tanpa `sandbox` agar pratinjau PDF browser tetap jalan.
fn cache_and_csp(visibility: Visibility, mime: &str) -> (&'static str, &'static str) {
    let cache = match visibility {
        Visibility::Public => "public, max-age=86400",
        Visibility::Private => "private, no-store",
    };
    let csp = if mime == "application/pdf" {
        "default-src 'none'"
    } else {
        "default-src 'none'; sandbox"
    };
    (cache, csp)
}

/// `Content-Disposition` dengan nama berkas yang dibersihkan.
fn disposition(inline: bool, file_name: &str) -> String {
    let kind = if inline { "inline" } else { "attachment" };
    let safe: String = file_name
        .chars()
        .map(|c| {
            if c.is_control() || c == '"' || c == '\\' {
                '_'
            } else {
                c
            }
        })
        .collect();
    if safe.is_ascii() {
        format!("{kind}; filename=\"{safe}\"")
    } else {
        let encoded: String = safe
            .bytes()
            .map(|b| {
                if b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_') {
                    (b as char).to_string()
                } else {
                    format!("%{b:02X}")
                }
            })
            .collect();
        format!("{kind}; filename=\"berkas\"; filename*=UTF-8''{encoded}")
    }
}

/// `GET /storage/{media_id}/{file}`.
pub async fn serve(
    State(state): State<AppState>,
    UrlPath((media_id, file)): UrlPath<(String, String)>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    serve_inner(&state, &media_id, false, &file, &headers, &query).await
}

/// `GET /storage/{media_id}/conversions/{file}`.
pub async fn serve_conversion(
    State(state): State<AppState>,
    UrlPath((media_id, file)): UrlPath<(String, String)>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    serve_inner(&state, &media_id, true, &file, &headers, &query).await
}

async fn load_media(pool: &MySqlPool, media_id: u64) -> Result<Option<MediaRow>, ApiError> {
    let row = sqlx::query(
        "SELECT model_type, CAST(model_id AS UNSIGNED) AS model_id, collection_name, \
         file_name, COALESCE(mime_type, '') AS mime_type, disk FROM media WHERE id = ?",
    )
    .bind(media_id)
    .fetch_optional(pool)
    .await
    .map_err(internal)?;
    row.map(|r| {
        Ok(MediaRow {
            id: media_id,
            model_type: r.try_get("model_type").map_err(internal)?,
            model_id: r.try_get("model_id").map_err(internal)?,
            collection: r.try_get("collection_name").map_err(internal)?,
            file_name: r.try_get("file_name").map_err(internal)?,
            mime_type: r.try_get("mime_type").map_err(internal)?,
            disk: r.try_get("disk").map_err(internal)?,
        })
    })
    .transpose()
}

async fn serve_inner(
    state: &AppState,
    media_id_raw: &str,
    conversion: bool,
    file: &str,
    headers: &HeaderMap,
    query: &HashMap<String, String>,
) -> Result<Response, ApiError> {
    let media_id: u64 = media_id_raw.parse().map_err(|_| ApiError::not_found())?;
    if !valid_file_segment(file) {
        return Err(ApiError::not_found());
    }
    let media = load_media(&state.pool, media_id)
        .await?
        .ok_or_else(ApiError::not_found)?;
    if media.disk != "public" || !file_matches(&media.file_name, conversion, file) {
        return Err(ApiError::not_found());
    }
    let file_path = if conversion {
        format!("conversions/{file}")
    } else {
        file.to_string()
    };
    let visibility = authorize(state, &media, &file_path, headers, query).await?;

    let path = resolve_under_root(&media::storage_root(), media_id, conversion, file)
        .ok_or_else(ApiError::not_found)?;
    let mut fh = tokio::fs::File::open(&path)
        .await
        .map_err(|_| ApiError::not_found())?;
    let len = fh.metadata().await.map_err(internal)?.len();

    // Awal berkas untuk deteksi konten aktif menyamar.
    let mut head = vec![0u8; 1024.min(len as usize)];
    let read = fh.read(&mut head).await.map_err(internal)?;
    head.truncate(read);
    let class = classify(&media.model_type, &media.collection);
    let (mime, inline) = response_type(&media.mime_type, file, class, &head);
    let (cache, csp) = cache_and_csp(visibility, &mime);

    let range_header = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    let (status, start, end) = match parse_range(range_header, len) {
        RangeOutcome::Full => (StatusCode::OK, 0, len.saturating_sub(1)),
        RangeOutcome::Partial(s, e) => (StatusCode::PARTIAL_CONTENT, s, e),
        RangeOutcome::Unsatisfiable => {
            let mut res = ApiError::new(
                StatusCode::RANGE_NOT_SATISFIABLE,
                "Range tidak dapat dipenuhi.",
            )
            .into_response();
            res.headers_mut().insert(
                header::CONTENT_RANGE,
                HeaderValue::from_str(&format!("bytes */{len}"))
                    .unwrap_or_else(|_| HeaderValue::from_static("bytes */0")),
            );
            return Ok(res);
        }
    };
    let count = if len == 0 { 0 } else { end - start + 1 };

    fh.seek(std::io::SeekFrom::Start(start))
        .await
        .map_err(internal)?;
    let stream = futures_util::stream::try_unfold((fh, count), |(mut fh, remaining)| async move {
        if remaining == 0 {
            return Ok::<_, std::io::Error>(None);
        }
        let want = remaining.min(64 * 1024) as usize;
        let mut buf = vec![0u8; want];
        let n = fh.read(&mut buf).await?;
        if n == 0 {
            return Ok(None);
        }
        buf.truncate(n);
        Ok(Some((
            axum::body::Bytes::from(buf),
            (fh, remaining - n as u64),
        )))
    });

    let mut res = Response::new(Body::from_stream(stream));
    *res.status_mut() = status;
    let h = res.headers_mut();
    let set = |h: &mut HeaderMap, name: header::HeaderName, value: &str| {
        if let Ok(v) = HeaderValue::from_str(value) {
            h.insert(name, v);
        }
    };
    set(h, header::CONTENT_TYPE, &mime);
    set(h, header::CONTENT_LENGTH, &count.to_string());
    set(h, header::ACCEPT_RANGES, "bytes");
    set(h, header::CACHE_CONTROL, cache);
    set(
        h,
        header::HeaderName::from_static("content-security-policy"),
        csp,
    );
    set(h, header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    set(h, header::CONTENT_DISPOSITION, &disposition(inline, file));
    if status == StatusCode::PARTIAL_CONTENT {
        set(
            h,
            header::CONTENT_RANGE,
            &format!("bytes {start}-{end}/{len}"),
        );
    }
    Ok(res)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classification_matches_audit_table() {
        let cases: &[(&str, &str, Class)] = &[
            (r"App\Models\AppSetting", "app-settings", Class::AppSetting),
            (r"App\Models\BlogAsset", "blog/videos", Class::BlogAsset),
            (
                r"App\Models\BlogAsset",
                "blog/video-posters",
                Class::BlogAsset,
            ),
            (r"App\Models\Berkas", "berkas/dokumen", Class::Berkas),
            (r"App\Models\Foto", "foto/pekerjaan", Class::Foto),
            (
                r"App\Models\KontrakAddendum",
                "kontrak/addendum",
                Class::KontrakAddendum,
            ),
            (
                r"App\Models\Kontrak",
                "kontrak/ringkasan-preview",
                Class::KontrakRingkasanPreview,
            ),
            (r"App\Models\Penyedia", "penyedia/dokumen", Class::Penyedia),
            (r"App\Models\Sk", "sk/dokumen", Class::Sk),
            (
                r"App\Models\UsulanKegiatan",
                "dokumen",
                Class::UsulanKegiatan,
            ),
            (r"App\Models\Tiket", "attachment", Class::Tiket),
            (r"App\Models\SurveyLokasi", "foto", Class::SurveyLokasi),
            (r"App\Models\SkpJurnalKegiatan", "foto", Class::SkpJurnal),
            (r"App\Models\SkpBukti", "foto", Class::SkpBukti),
            (
                r"App\Models\UserDriveItem",
                "drive-file",
                Class::UserDriveItem,
            ),
            (r"App\Models\ToolPdf", "pdf", Class::ToolPdf),
            (
                r"App\Models\ScanDokumen",
                "scan/dokumen",
                Class::ScanDokumen,
            ),
            (r"App\Models\Event", "event/attachments", Class::Event),
            (r"App\Models\Catatan", "lampiran", Class::Catatan),
            (
                r"App\Models\LoungeStory",
                "lounge/story",
                Class::LoungeStory,
            ),
            (
                r"App\Models\LapanganPost",
                "lapangan/post",
                Class::LapanganPost,
            ),
            (r"App\Models\User", "avatar", Class::UserAvatar),
            (
                r"App\Models\PetaPeripaan",
                "peripaan/kml",
                Class::PetaPeripaan,
            ),
        ];
        for (model, collection, want) in cases {
            assert_eq!(classify(model, collection), *want, "{model} {collection}");
        }
        // Koleksi/model tak dikenal fail-closed.
        assert_eq!(classify(r"App\Models\Berkas", "lainnya"), Class::Unknown);
        assert_eq!(classify(r"App\Models\Blog", "cover"), Class::Unknown);
        assert_eq!(classify("", ""), Class::Unknown);
        // Varian namespace legacy tetap terklasifikasi dari nama pendek.
        assert_eq!(classify(r"\App\Models\Foto", "foto/pekerjaan"), Class::Foto);
    }

    #[test]
    fn only_branding_setting_keys_are_public() {
        for key in ["logo", "favicon", "login_cover"] {
            assert!(is_public_setting_key(key), "{key}");
        }
        for key in [
            "kontrak_template_spk",
            "kontrak_template_nphd",
            "mail_password",
            "tidak_dikenal",
            "",
        ] {
            assert!(!is_public_setting_key(key), "{key}");
        }
    }

    #[test]
    fn signed_url_is_bound_to_media_file_and_expiry() {
        let key = b"kunci-uji";
        let exp = 2_000_000_000;
        let sig = signature(key, 42, "conversions/a-thumb.jpg", exp);
        assert!(verify_signature(
            key,
            42,
            "conversions/a-thumb.jpg",
            exp,
            &sig,
            exp - 10
        ));
        // Kedaluwarsa.
        assert!(!verify_signature(
            key,
            42,
            "conversions/a-thumb.jpg",
            exp,
            &sig,
            exp + 1
        ));
        // Media lain, berkas lain, kunci lain.
        assert!(!verify_signature(
            key,
            43,
            "conversions/a-thumb.jpg",
            exp,
            &sig,
            exp - 10
        ));
        assert!(!verify_signature(key, 42, "a.jpg", exp, &sig, exp - 10));
        assert!(!verify_signature(
            b"lain",
            42,
            "conversions/a-thumb.jpg",
            exp,
            &sig,
            exp - 10
        ));
        // Sig rusak.
        assert!(!verify_signature(
            key,
            42,
            "conversions/a-thumb.jpg",
            exp,
            "00",
            exp - 10
        ));
    }

    #[test]
    fn parse_storage_url_extracts_media_and_path() {
        assert_eq!(
            parse_storage_url("https://api.example/storage/12/abc.jpg"),
            Some((12, "abc.jpg".to_string()))
        );
        assert_eq!(
            parse_storage_url("/storage/12/conversions/abc-thumb.jpg?x=1"),
            Some((12, "conversions/abc-thumb.jpg".to_string()))
        );
        assert_eq!(parse_storage_url(""), None);
        assert_eq!(parse_storage_url("https://api.example/api/foto/1"), None);
        assert_eq!(parse_storage_url("/storage/abc/x.jpg"), None);
    }

    #[test]
    fn range_parsing_covers_suffix_open_and_unsatisfiable() {
        assert_eq!(parse_range(None, 100), RangeOutcome::Full);
        assert_eq!(
            parse_range(Some("bytes=0-9"), 100),
            RangeOutcome::Partial(0, 9)
        );
        assert_eq!(
            parse_range(Some("bytes=90-"), 100),
            RangeOutcome::Partial(90, 99)
        );
        assert_eq!(
            parse_range(Some("bytes=-10"), 100),
            RangeOutcome::Partial(90, 99)
        );
        assert_eq!(
            parse_range(Some("bytes=-500"), 100),
            RangeOutcome::Partial(0, 99)
        );
        assert_eq!(
            parse_range(Some("bytes=0-999"), 100),
            RangeOutcome::Partial(0, 99)
        );
        assert_eq!(
            parse_range(Some("bytes=100-"), 100),
            RangeOutcome::Unsatisfiable
        );
        assert_eq!(
            parse_range(Some("bytes=0-"), 0),
            RangeOutcome::Unsatisfiable
        );
        // Multi-rentang dan bentuk rusak diabaikan, bukan error.
        assert_eq!(
            parse_range(Some("bytes=0-9,20-29"), 100),
            RangeOutcome::Full
        );
        assert_eq!(parse_range(Some("items=0-9"), 100), RangeOutcome::Full);
        assert_eq!(parse_range(Some("bytes=abc"), 100), RangeOutcome::Full);
        assert_eq!(parse_range(Some("bytes=50-40"), 100), RangeOutcome::Full);
    }

    #[test]
    fn file_matching_requires_exact_original_and_derived_conversion() {
        assert!(file_matches("abc.pdf", false, "abc.pdf"));
        assert!(!file_matches("abc.pdf", false, "lain.pdf"));
        assert!(file_matches("abc.jpg", true, "abc-thumb.jpg"));
        assert!(!file_matches("abc.jpg", true, "abc.jpg"));
        assert!(!file_matches("abc.jpg", true, "xyz-thumb.jpg"));
        assert!(!file_matches("abc.jpg", true, "abc-thumb.png"));
        assert!(!file_matches("abc.jpg", true, "abc-.jpg"));
    }

    #[test]
    fn resolve_under_root_rejects_traversal_and_escaping_symlink() {
        let base = std::env::temp_dir().join(format!("storage-guard-test-{}", std::process::id()));
        let root = base.join("public");
        let media_dir = root.join("7");
        std::fs::create_dir_all(media_dir.join("conversions")).unwrap();
        std::fs::write(media_dir.join("a.jpg"), b"isi").unwrap();
        std::fs::write(media_dir.join("conversions").join("a-thumb.jpg"), b"thumb").unwrap();
        std::fs::write(base.join("rahasia.txt"), b"rahasia").unwrap();

        assert!(resolve_under_root(&root, 7, false, "a.jpg").is_some());
        assert!(resolve_under_root(&root, 7, true, "a-thumb.jpg").is_some());
        assert!(resolve_under_root(&root, 7, false, "../rahasia.txt").is_none());
        assert!(resolve_under_root(&root, 7, false, "..").is_none());
        assert!(resolve_under_root(&root, 7, false, "tidak-ada.jpg").is_none());

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(base.join("rahasia.txt"), media_dir.join("tautan.jpg"))
                .unwrap();
            assert!(
                resolve_under_root(&root, 7, false, "tautan.jpg").is_none(),
                "symlink keluar akar harus ditolak"
            );
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn response_type_inlines_only_safe_types() {
        let pdf = b"%PDF-1.4";
        assert_eq!(
            response_type("application/pdf", "a.pdf", Class::Berkas, pdf),
            ("application/pdf".to_string(), true)
        );
        assert_eq!(
            response_type("image/jpeg", "a.jpg", Class::Foto, &[0xFF, 0xD8, 0xFF]),
            ("image/jpeg".to_string(), true)
        );
        // Dokumen Office dan arsip: attachment.
        let (_, inline) = response_type(
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            "a.docx",
            Class::Berkas,
            b"PK\x03\x04",
        );
        assert!(!inline);
        // MIME tersimpan berbahaya tidak dipercaya.
        let (mime, inline) = response_type("text/html", "a.pdf", Class::Berkas, pdf);
        assert_eq!(mime, "application/pdf");
        assert!(inline);
        // Konten HTML menyamar sebagai PDF diturunkan ke octet-stream.
        assert_eq!(
            response_type(
                "application/pdf",
                "a.pdf",
                Class::Berkas,
                b"<html><script>x"
            ),
            ("application/octet-stream".to_string(), false)
        );
        // SVG hanya inline untuk app-settings.
        assert_eq!(
            response_type(
                "image/svg+xml",
                "logo.svg",
                Class::AppSetting,
                b"<svg></svg>"
            ),
            ("image/svg+xml".to_string(), true)
        );
        assert_eq!(
            response_type("image/svg+xml", "x.svg", Class::Berkas, b"<svg></svg>"),
            ("application/octet-stream".to_string(), false)
        );
    }

    #[test]
    fn cache_headers_separate_public_and_private() {
        assert_eq!(
            cache_and_csp(Visibility::Public, "image/png").0,
            "public, max-age=86400"
        );
        assert_eq!(
            cache_and_csp(Visibility::Private, "application/pdf").0,
            "private, no-store"
        );
        // PDF tanpa sandbox agar pratinjau jalan; lain-lain sandbox.
        assert_eq!(
            cache_and_csp(Visibility::Private, "application/pdf").1,
            "default-src 'none'"
        );
        assert!(cache_and_csp(Visibility::Private, "image/jpeg")
            .1
            .contains("sandbox"));
    }
}
