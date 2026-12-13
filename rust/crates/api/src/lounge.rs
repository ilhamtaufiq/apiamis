//! Lounge (`/api/lounge/*`): story bebas semua pengguna, like, komentar, dan kanal event.
//! Terpisah dari posting lapangan (`/api/lapangan-post`), yang wajib terikat paket pekerjaan
//! dan ter-filter ruang lingkup akses. Story Lounge bebas konteks dan terlihat semua pengguna.
//!
//! - Story: `GET` (feed terbaru), `POST` (multipart, teks dan/atau satu lampiran gambar/dokumen), `DELETE /{id}` (pemilik/admin).
//! - Like: `POST /api/lounge/like` toggle untuk story Lounge dan pengumuman (`informasi`).
//! - Komentar: `GET`/`POST /api/lounge/comment`, `DELETE /api/lounge/comment/{id}` (pemilik/admin).
//! - Hitungan: `GET /api/lounge/counts` untuk like/komentar sekumpulan id (dipakai pengumuman,
//!   yang endpoint aslinya tidak menghitung reaksi Lounge).
//! - Real-time: `GET /api/lounge/events?since=N` long-poll (maks 25 detik) dari `LoungeHub`.
//!   Dipilih long-poll, bukan WebSocket/Reverb, karena backend aktif adalah Axum tanpa
//!   broadcasting/pusher; satu request tertahan lebih murah daripada polling cepat.
//!
//! Tidak ada rate limit khusus Lounge; validasi input, autentikasi, dan aturan
//! pemilik/admin tetap berlaku. Target like/komentar divalidasi agar tidak menunjuk
//! data yang sudah terhapus.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::{
    extract::{Multipart, Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};
use shared::ApiError;
use sqlx::{MySqlPool, Row};
use tokio::sync::{broadcast, RwLock};

use crate::{format::iso8601_utc, media, notifications::require_admin, require_auth, AppState};

pub const STORY_MODEL: &str = "App\\Models\\LoungeStory";
pub const STORY_COLLECTION: &str = "lounge/story";
pub const CAPTION_MAKS: usize = 500;
pub const BODY_MAKS: usize = 1000;
/// Batas body rute story: foto dari kamera ponsel bisa cukup besar.
pub const BODY_LIMIT: usize = 12 * 1024 * 1024;
const PER_HALAMAN_MAKS: i64 = 50;
const PER_HALAMAN_DEFAULT: i64 = 15;
const IDS_MAKS: usize = 100;
/// Lama satu long-poll ditahan sebelum dijawab kosong. Di bawah batas 60 detik BFF.
const TUNGGU_DETIK: u64 = 20;
const TUNGGU_DETIK_MAKS: u64 = 25;
/// Jumlah event terakhir yang disimpan untuk replay `since`.
const BUFFER_MAKS: usize = 200;
/// Tipe target like/komentar yang dikenali.
pub const TIPE_STORY: &str = "lounge_story";
pub const TIPE_INFORMASI: &str = "informasi";

fn internal(e: impl std::fmt::Display) -> ApiError {
    ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

fn unprocessable(message: &str) -> ApiError {
    ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, message)
}

/// Lampiran cerita: satu gambar atau satu dokumen umum. Daftar putih ekstensi
/// (bukan `image/*` bebas): SVG/HTML/skrip/eksekutabel sengaja ditolak karena
/// berkas disajikan dari disk publik. `None` berarti tipe tidak diterima.
fn lampiran_mime(nama: &str) -> Option<&'static str> {
    let ext = std::path::Path::new(nama)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    Some(match ext.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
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
        "zip" => "application/zip",
        _ => return None,
    })
}

/// Teks dipangkas, kosong dibuang, dan dibatasi `maks` karakter.
fn teks_bersih(raw: Option<&str>, maks: usize) -> Option<String> {
    let t = raw?.trim();
    (!t.is_empty()).then(|| t.chars().take(maks).collect())
}

/// Tipe target divalidasi terhadap daftar yang dikenali.
fn tipe_valid(tipe: &str) -> bool {
    tipe == TIPE_STORY || tipe == TIPE_INFORMASI
}

/// Nama tabel target sesuai tipe polimorfik.
fn tabel_target(tipe: &str) -> &'static str {
    match tipe {
        TIPE_INFORMASI => "informasi",
        _ => "tbl_lounge_story",
    }
}

/// Memastikan baris target ada (like/komentar tidak menunjuk data yang sudah dihapus).
async fn pastikan_target_ada(pool: &MySqlPool, tipe: &str, id: i64) -> Result<(), ApiError> {
    if !tipe_valid(tipe) {
        return Err(unprocessable("Tipe target tidak dikenal."));
    }
    let sql = format!("SELECT COUNT(*) FROM {} WHERE id = ?", tabel_target(tipe));
    let n: i64 = sqlx::query_scalar(&sql)
        .bind(id)
        .fetch_one(pool)
        .await
        .map_err(internal)?;
    if n == 0 {
        return Err(ApiError::not_found());
    }
    Ok(())
}

// ─── Hub event (real-time long-poll) ─────────────────────────────────────────

/// Penyangga event Lounge berurutan. Setiap mutasi menerbitkan event kecil, lalu
/// klien long-poll mengambil event dengan `seq` di atas yang sudah dimilikinya.
/// Klien yang tertinggal lebih dari `BUFFER_MAKS` event tetap mendapat jawaban
/// kosong dengan `seq` terbaru dan memuat ulang datanya.
pub struct LoungeHub {
    seq: AtomicU64,
    buffer: RwLock<VecDeque<(u64, Value)>>,
    notify: broadcast::Sender<u64>,
}

impl Default for LoungeHub {
    fn default() -> Self {
        let (notify, _) = broadcast::channel(128);
        Self {
            seq: AtomicU64::new(0),
            buffer: RwLock::new(VecDeque::with_capacity(BUFFER_MAKS)),
            notify,
        }
    }
}

impl LoungeHub {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Menerbitkan event dan membangunkan semua penunggu.
    pub async fn publish(&self, event: Value) {
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        {
            let mut buffer = self.buffer.write().await;
            buffer.push_back((seq, event));
            while buffer.len() > BUFFER_MAKS {
                buffer.pop_front();
            }
        }
        // Tidak ada penunggu bukan error.
        let _ = self.notify.send(seq);
    }

    async fn since(&self, since: u64) -> (u64, Vec<Value>) {
        let buffer = self.buffer.read().await;
        let seq = self.seq.load(Ordering::SeqCst);
        let items = buffer
            .iter()
            .filter(|(s, _)| *s > since)
            .map(|(_, v)| v.clone())
            .collect();
        (seq, items)
    }

    /// Menunggu hingga ada event baru atau batas waktu habis.
    async fn wait(&self, since: u64, wait: Duration) -> (u64, Vec<Value>) {
        // Subscribe lebih dulu supaya event yang tiba saat pengecekan tidak terlewat.
        let mut rx = self.notify.subscribe();
        loop {
            let (seq, items) = self.since(since).await;
            if seq > since || !items.is_empty() {
                return (seq, items);
            }
            match tokio::time::timeout(wait, rx.recv()).await {
                Ok(Ok(_)) => continue,
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                // Kanal tertutup atau waktu habis: jawab apa adanya.
                Ok(Err(broadcast::error::RecvError::Closed)) | Err(_) => return (seq, items),
            }
        }
    }
}

/// Menerbitkan event Lounge bila hub tersedia.
async fn terbitkan(state: &AppState, tipe: &str, target_type: Value, target_id: i64, actor: u64) {
    state
        .lounge
        .publish(json!({
            "type": tipe,
            "target_type": target_type,
            "target_id": target_id,
            "actor_id": actor,
        }))
        .await;
}

#[derive(Debug, serde::Deserialize)]
pub struct FilterEvent {
    pub since: Option<u64>,
    pub wait: Option<u64>,
}

/// `GET /api/lounge/events?since=N&wait=20`: long-poll event Lounge.
pub async fn events(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<FilterEvent>,
) -> Result<Response, ApiError> {
    require_auth(&state, &headers).await?;
    let since = q.since.unwrap_or(0);
    let detik = q.wait.unwrap_or(TUNGGU_DETIK).clamp(1, TUNGGU_DETIK_MAKS);
    let (seq, items) = state.lounge.wait(since, Duration::from_secs(detik)).await;
    Ok(Json(json!({ "seq": seq, "events": items })).into_response())
}

// ─── Story ───────────────────────────────────────────────────────────────────

async fn story_to_json(
    pool: &MySqlPool,
    app_url: &str,
    r: &sqlx::mysql::MySqlRow,
) -> Result<Value, ApiError> {
    let id: i64 = r.try_get("id").map_err(internal)?;
    let base = app_url.trim_end_matches('/');
    let media_pertama = media::first_media(pool, STORY_MODEL, id as u64, STORY_COLLECTION)
        .await
        .map_err(internal)?;
    // `foto_url` dipertahankan untuk klien lama dan hanya terisi untuk gambar;
    // `lampiran` membawa jenis/nama/ukuran agar dokumen tampil sebagai kartu berkas.
    let (foto_url, lampiran) = match &media_pertama {
        Some(m) => {
            let url = format!("{base}/storage/{}/{}", m.id, m.file_name);
            let gambar = m.mime_type.starts_with("image/");
            let ext = std::path::Path::new(&m.file_name)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("");
            let nama = if ext.is_empty() {
                m.name.clone()
            } else {
                format!("{}.{ext}", m.name)
            };
            (
                gambar.then(|| url.clone()),
                Some(json!({
                    "url": url,
                    "nama": nama,
                    "mime": m.mime_type,
                    "ukuran": m.size,
                    "jenis": if gambar { "gambar" } else { "dokumen" },
                })),
            )
        }
        None => (None, None),
    };
    let created: Option<chrono::DateTime<chrono::Utc>> =
        r.try_get("created_at").map_err(internal)?;
    Ok(json!({
        "id": id,
        "user_id": r.try_get::<i64, _>("user_id").map_err(internal)?,
        "user_name": r.try_get::<Option<String>, _>("user_name").map_err(internal)?,
        "user_avatar": r.try_get::<Option<String>, _>("user_avatar").map_err(internal)?,
        "caption": r.try_get::<Option<String>, _>("caption").map_err(internal)?,
        "foto_url": foto_url,
        "lampiran": lampiran,
        "likes_count": r.try_get::<i64, _>("likes_count").map_err(internal)?,
        "comments_count": r.try_get::<i64, _>("comments_count").map_err(internal)?,
        "liked_by_me": r.try_get::<i64, _>("liked_by_me").map_err(internal)? == 1,
        "created_at": iso8601_utc(created),
    }))
}

/// Like/komentar per target dalam satu tipe, dihitung tiga query `IN (...)` agar tidak N+1.
async fn hitung_reaksi(
    pool: &MySqlPool,
    penonton: u64,
    tipe: &str,
    ids: &[i64],
) -> Result<(HashMap<i64, i64>, HashMap<i64, i64>, HashSet<i64>), ApiError> {
    let mut likes = HashMap::new();
    let mut comments = HashMap::new();
    let mut mine = HashSet::new();
    if ids.is_empty() {
        return Ok((likes, comments, mine));
    }
    let placeholders = vec!["?"; ids.len()].join(", ");

    let sql_likes = format!(
        "SELECT CAST(likeable_id AS SIGNED) AS likeable_id, CAST(COUNT(*) AS SIGNED) AS c \
         FROM tbl_lounge_like \
         WHERE likeable_type = ? AND likeable_id IN ({placeholders}) GROUP BY likeable_id"
    );
    let mut q = sqlx::query(&sql_likes).bind(tipe);
    for id in ids {
        q = q.bind(*id);
    }
    for row in q.fetch_all(pool).await.map_err(internal)? {
        likes.insert(
            row.try_get::<i64, _>("likeable_id").map_err(internal)?,
            row.try_get::<i64, _>("c").map_err(internal)?,
        );
    }

    let sql_comments = format!(
        "SELECT CAST(commentable_id AS SIGNED) AS commentable_id, CAST(COUNT(*) AS SIGNED) AS c \
         FROM tbl_lounge_comment \
         WHERE commentable_type = ? AND commentable_id IN ({placeholders}) GROUP BY commentable_id"
    );
    let mut q = sqlx::query(&sql_comments).bind(tipe);
    for id in ids {
        q = q.bind(*id);
    }
    for row in q.fetch_all(pool).await.map_err(internal)? {
        comments.insert(
            row.try_get::<i64, _>("commentable_id").map_err(internal)?,
            row.try_get::<i64, _>("c").map_err(internal)?,
        );
    }

    let sql_mine = format!(
        "SELECT CAST(likeable_id AS SIGNED) AS likeable_id FROM tbl_lounge_like \
         WHERE user_id = ? AND likeable_type = ? AND likeable_id IN ({placeholders})"
    );
    let mut q = sqlx::query(&sql_mine).bind(penonton as i64).bind(tipe);
    for id in ids {
        q = q.bind(*id);
    }
    for row in q.fetch_all(pool).await.map_err(internal)? {
        mine.insert(row.try_get::<i64, _>("likeable_id").map_err(internal)?);
    }

    Ok((likes, comments, mine))
}

#[derive(Debug, serde::Deserialize)]
pub struct FilterCounts {
    pub likeable_type: String,
    /// Daftar id dipisah koma, maksimum 100.
    pub ids: Option<String>,
}

/// `GET /api/lounge/counts?likeable_type=informasi&ids=1,2,3`: reaksi untuk sekumpulan id.
pub async fn counts(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<FilterCounts>,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    if !tipe_valid(&q.likeable_type) {
        return Err(unprocessable("Tipe target tidak dikenal."));
    }
    let ids: Vec<i64> = q
        .ids
        .as_deref()
        .unwrap_or_default()
        .split(',')
        .filter_map(|s| s.trim().parse::<i64>().ok())
        .take(IDS_MAKS)
        .collect();
    if ids.is_empty() {
        return Ok(Json(json!({ "data": [] })).into_response());
    }

    let (likes, comments, mine) =
        hitung_reaksi(&state.pool, user.user_id, &q.likeable_type, &ids).await?;
    let data: Vec<Value> = ids
        .iter()
        .map(|id| {
            json!({
                "id": id,
                "likes_count": likes.get(id).copied().unwrap_or(0),
                "comments_count": comments.get(id).copied().unwrap_or(0),
                "liked_by_me": mine.contains(id),
            })
        })
        .collect();
    Ok(Json(json!({ "data": data })).into_response())
}

#[derive(Debug, serde::Deserialize)]
pub struct FilterStory {
    pub page: Option<i64>,
    pub per_page: Option<i64>,
}

/// `GET /api/lounge/story`: feed story terbaru, terlihat semua pengguna.
pub async fn index(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<FilterStory>,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    let per_halaman = q
        .per_page
        .unwrap_or(PER_HALAMAN_DEFAULT)
        .clamp(1, PER_HALAMAN_MAKS);
    let halaman = q.page.unwrap_or(1).max(1);

    let total: i64 = sqlx::query_scalar("SELECT CAST(COUNT(*) AS SIGNED) FROM tbl_lounge_story")
        .fetch_one(&state.pool)
        .await
        .map_err(internal)?;

    let rows = sqlx::query(
        "SELECT CAST(s.id AS SIGNED) AS id, CAST(s.user_id AS SIGNED) AS user_id, s.caption, s.created_at, \
                u.name AS user_name, u.avatar AS user_avatar, \
                0 AS likes_count, 0 AS comments_count, 0 AS liked_by_me \
         FROM tbl_lounge_story s \
         LEFT JOIN users u ON u.id = s.user_id \
         ORDER BY s.created_at DESC, s.id DESC LIMIT ? OFFSET ?",
    )
    .bind(per_halaman)
    .bind((halaman - 1) * per_halaman)
    .fetch_all(&state.pool)
    .await
    .map_err(internal)?;

    let ids: Vec<i64> = rows.iter().filter_map(|r| r.try_get("id").ok()).collect();
    let (likes, comments, mine) =
        hitung_reaksi(&state.pool, user.user_id, TIPE_STORY, &ids).await?;

    let mut data = Vec::with_capacity(rows.len());
    for row in &rows {
        let id: i64 = row.try_get("id").map_err(internal)?;
        let mut item = story_to_json(&state.pool, &state.app_url, row).await?;
        if let Some(obj) = item.as_object_mut() {
            obj.insert(
                "likes_count".into(),
                json!(likes.get(&id).copied().unwrap_or(0)),
            );
            obj.insert(
                "comments_count".into(),
                json!(comments.get(&id).copied().unwrap_or(0)),
            );
            obj.insert("liked_by_me".into(), json!(mine.contains(&id)));
        }
        data.push(item);
    }

    let last = ((total + per_halaman - 1) / per_halaman).max(1);
    Ok(Json(json!({
        "data": data,
        "meta": { "current_page": halaman, "last_page": last, "per_page": per_halaman, "total": total },
    }))
    .into_response())
}

/// `POST /api/lounge/story` (multipart): `caption` (teks, maks 500) dan/atau
/// `file` (satu lampiran gambar/dokumen dari daftar putih `lampiran_mime`,
/// body maks `BODY_LIMIT`) — minimal salah satu terisi, seperti composer utas.
/// Semua pengguna login boleh posting.
pub async fn store(
    State(state): State<AppState>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;

    let mut caption: Option<String> = None;
    let mut berkas: Option<media::Upload> = None;
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, e.to_string()))?
    {
        match field.name().unwrap_or_default().to_string().as_str() {
            "file" => {
                let nama = field.file_name().unwrap_or_default().to_string();
                let bytes = field
                    .bytes()
                    .await
                    .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, e.to_string()))?;
                if !nama.is_empty() {
                    berkas = Some(media::Upload {
                        original_name: nama,
                        bytes: bytes.to_vec(),
                    });
                }
            }
            "caption" => {
                let t = field
                    .text()
                    .await
                    .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, e.to_string()))?;
                caption = teks_bersih(Some(&t), CAPTION_MAKS);
            }
            _ => {}
        }
    }

    if berkas.is_none() && caption.is_none() {
        return Err(unprocessable(
            "Tulis cerita atau unggah lampiran terlebih dahulu.",
        ));
    }
    let mime = match &berkas {
        Some(upload) => Some(lampiran_mime(&upload.original_name).ok_or_else(|| {
            unprocessable(
                "Tipe berkas tidak didukung. Gunakan gambar (JPG, PNG, GIF, WEBP) atau dokumen (PDF, Word, Excel, PowerPoint, TXT, CSV, ZIP).",
            )
        })?),
        None => None,
    };

    let mut tx = state.pool.begin().await.map_err(internal)?;
    let id = sqlx::query(
        "INSERT INTO tbl_lounge_story (user_id, caption, created_at, updated_at) VALUES (?, ?, NOW(), NOW())",
    )
    .bind(user.user_id as i64)
    .bind(&caption)
    .execute(&mut *tx)
    .await
    .map_err(internal)?
    .last_insert_id() as i64;

    let stored = match (&berkas, mime) {
        (Some(upload), Some(mime)) => Some(
            media::attach(&mut tx, STORY_MODEL, id as u64, STORY_COLLECTION, upload, mime, false)
                .await?,
        ),
        _ => None,
    };
    if let Err(e) = tx.commit().await {
        if let Some(stored) = stored {
            media::remove_dirs(&[stored.dir]).await;
        }
        return Err(internal(e));
    }

    let row = sqlx::query(
        "SELECT CAST(s.id AS SIGNED) AS id, CAST(s.user_id AS SIGNED) AS user_id, s.caption, s.created_at, \
                u.name AS user_name, u.avatar AS user_avatar, \
                0 AS likes_count, 0 AS comments_count, 0 AS liked_by_me \
         FROM tbl_lounge_story s LEFT JOIN users u ON u.id = s.user_id WHERE s.id = ?",
    )
    .bind(id)
    .fetch_one(&state.pool)
    .await
    .map_err(internal)?;
    let data = story_to_json(&state.pool, &state.app_url, &row).await?;

    terbitkan(&state, "story_created", json!(TIPE_STORY), id, user.user_id).await;
    Ok((StatusCode::CREATED, Json(json!({ "data": data }))).into_response())
}

/// `DELETE /api/lounge/story/{id}`: pemilik atau admin.
pub async fn destroy(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    let admin = require_admin(&state.pool, user.user_id).await.is_ok();
    let pemilik: Option<i64> =
        sqlx::query_scalar("SELECT CAST(user_id AS SIGNED) FROM tbl_lounge_story WHERE id = ?")
            .bind(id)
            .fetch_optional(&state.pool)
            .await
            .map_err(internal)?
            .ok_or_else(ApiError::not_found)?;
    if !admin && pemilik != Some(user.user_id as i64) {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "Hanya pemilik story atau admin yang bisa menghapus.",
        ));
    }

    let mut tx = state.pool.begin().await.map_err(internal)?;
    let dirs: Vec<PathBuf> =
        media::delete_collection(&mut tx, STORY_MODEL, id as u64, STORY_COLLECTION, None).await?;
    sqlx::query("DELETE FROM tbl_lounge_story WHERE id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    media::remove_dirs(&dirs).await;

    terbitkan(&state, "story_deleted", json!(TIPE_STORY), id, user.user_id).await;
    Ok(StatusCode::OK.into_response())
}

// ─── Like ────────────────────────────────────────────────────────────────────

#[derive(Debug, serde::Deserialize)]
pub struct MasukanLike {
    pub likeable_type: String,
    pub likeable_id: i64,
}

/// `POST /api/lounge/like`: toggle like untuk story Lounge atau pengumuman.
pub async fn toggle_like(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<MasukanLike>,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    let tipe = body.likeable_type.as_str();
    let target = body.likeable_id;
    pastikan_target_ada(&state.pool, tipe, target).await?;

    let ada: Option<i64> = sqlx::query_scalar(
        "SELECT CAST(id AS SIGNED) FROM tbl_lounge_like \
         WHERE user_id = ? AND likeable_type = ? AND likeable_id = ?",
    )
    .bind(user.user_id as i64)
    .bind(tipe)
    .bind(target)
    .fetch_optional(&state.pool)
    .await
    .map_err(internal)?;

    let liked = match ada {
        Some(id) => {
            sqlx::query("DELETE FROM tbl_lounge_like WHERE id = ?")
                .bind(id)
                .execute(&state.pool)
                .await
                .map_err(internal)?;
            false
        }
        None => {
            // Dua klik cepat bisa berlomba; unique key menahan duplikat dan dianggap sudah suka.
            sqlx::query(
                "INSERT IGNORE INTO tbl_lounge_like (user_id, likeable_type, likeable_id, created_at) \
                 VALUES (?, ?, ?, NOW())",
            )
            .bind(user.user_id as i64)
            .bind(tipe)
            .bind(target)
            .execute(&state.pool)
            .await
            .map_err(internal)?;
            true
        }
    };

    let total: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM tbl_lounge_like \
         WHERE likeable_type = ? AND likeable_id = ?",
    )
    .bind(tipe)
    .bind(target)
    .fetch_one(&state.pool)
    .await
    .map_err(internal)?;

    terbitkan(&state, "like", json!(tipe), target, user.user_id).await;
    Ok(Json(json!({ "liked": liked, "likes_count": total })).into_response())
}

// ─── Komentar ────────────────────────────────────────────────────────────────

#[derive(Debug, serde::Deserialize)]
pub struct FilterKomentar {
    pub commentable_type: String,
    pub commentable_id: i64,
    pub page: Option<i64>,
    pub per_page: Option<i64>,
}

/// `GET /api/lounge/comment?commentable_type=&commentable_id=`: daftar komentar (terlama dulu).
pub async fn comment_index(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<FilterKomentar>,
) -> Result<Response, ApiError> {
    let _user = require_auth(&state, &headers).await?;
    let tipe = q.commentable_type.as_str();
    pastikan_target_ada(&state.pool, tipe, q.commentable_id).await?;
    let per_halaman = q
        .per_page
        .unwrap_or(PER_HALAMAN_DEFAULT)
        .clamp(1, PER_HALAMAN_MAKS);
    let halaman = q.page.unwrap_or(1).max(1);

    let total: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM tbl_lounge_comment \
         WHERE commentable_type = ? AND commentable_id = ?",
    )
    .bind(tipe)
    .bind(q.commentable_id)
    .fetch_one(&state.pool)
    .await
    .map_err(internal)?;

    let rows = sqlx::query(
        "SELECT CAST(c.id AS SIGNED) AS id, CAST(c.user_id AS SIGNED) AS user_id, c.body, c.created_at, \
                u.name AS user_name, u.avatar AS user_avatar \
         FROM tbl_lounge_comment c LEFT JOIN users u ON u.id = c.user_id \
         WHERE c.commentable_type = ? AND c.commentable_id = ? \
         ORDER BY c.created_at ASC, c.id ASC LIMIT ? OFFSET ?",
    )
    .bind(tipe)
    .bind(q.commentable_id)
    .bind(per_halaman)
    .bind((halaman - 1) * per_halaman)
    .fetch_all(&state.pool)
    .await
    .map_err(internal)?;

    let mut data = Vec::with_capacity(rows.len());
    for r in &rows {
        let created: Option<chrono::DateTime<chrono::Utc>> =
            r.try_get("created_at").map_err(internal)?;
        data.push(json!({
            "id": r.try_get::<i64, _>("id").map_err(internal)?,
            "user_id": r.try_get::<i64, _>("user_id").map_err(internal)?,
            "user_name": r.try_get::<Option<String>, _>("user_name").map_err(internal)?,
            "user_avatar": r.try_get::<Option<String>, _>("user_avatar").map_err(internal)?,
            "body": r.try_get::<String, _>("body").map_err(internal)?,
            "created_at": iso8601_utc(created),
        }));
    }

    let last = ((total + per_halaman - 1) / per_halaman).max(1);
    Ok(Json(json!({
        "data": data,
        "meta": { "current_page": halaman, "last_page": last, "per_page": per_halaman, "total": total },
    }))
    .into_response())
}

#[derive(Debug, serde::Deserialize)]
pub struct MasukanKomentar {
    pub commentable_type: String,
    pub commentable_id: i64,
    pub body: String,
}

/// `POST /api/lounge/comment`: komentar baru untuk story atau pengumuman.
pub async fn comment_store(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<MasukanKomentar>,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    let tipe = body.commentable_type.as_str();
    let isi = teks_bersih(Some(&body.body), BODY_MAKS)
        .ok_or_else(|| unprocessable("Komentar wajib diisi."))?;
    pastikan_target_ada(&state.pool, tipe, body.commentable_id).await?;

    let id = sqlx::query(
        "INSERT INTO tbl_lounge_comment (user_id, commentable_type, commentable_id, body, created_at, updated_at) \
         VALUES (?, ?, ?, ?, NOW(), NOW())",
    )
    .bind(user.user_id as i64)
    .bind(tipe)
    .bind(body.commentable_id)
    .bind(&isi)
    .execute(&state.pool)
    .await
    .map_err(internal)?
    .last_insert_id() as i64;

    let row = sqlx::query(
        "SELECT u.name AS user_name, u.avatar AS user_avatar FROM users u WHERE u.id = ?",
    )
    .bind(user.user_id as i64)
    .fetch_optional(&state.pool)
    .await
    .map_err(internal)?;
    let nama: Option<String> = row
        .as_ref()
        .and_then(|r| r.try_get("user_name").ok());
    let avatar: Option<String> = row
        .as_ref()
        .and_then(|r| r.try_get("user_avatar").ok());

    terbitkan(
        &state,
        "comment_created",
        json!(tipe),
        body.commentable_id,
        user.user_id,
    )
    .await;
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "data": {
                "id": id,
                "user_id": user.user_id,
                "user_name": nama,
                "user_avatar": avatar,
                "body": isi,
                "created_at": iso8601_utc(Some(chrono::Utc::now())),
            }
        })),
    )
        .into_response())
}

/// `DELETE /api/lounge/comment/{id}`: pemilik komentar atau admin.
pub async fn comment_destroy(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    let admin = require_admin(&state.pool, user.user_id).await.is_ok();
    let baris = sqlx::query(
        "SELECT CAST(user_id AS SIGNED) AS user_id, commentable_type, CAST(commentable_id AS SIGNED) AS commentable_id \
         FROM tbl_lounge_comment WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(&state.pool)
    .await
    .map_err(internal)?
    .ok_or_else(ApiError::not_found)?;
    let pemilik: i64 = baris.try_get("user_id").map_err(internal)?;
    if !admin && pemilik != user.user_id as i64 {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "Hanya pemilik komentar atau admin yang bisa menghapus.",
        ));
    }
    let tipe: String = baris.try_get("commentable_type").map_err(internal)?;
    let target: i64 = baris.try_get("commentable_id").map_err(internal)?;

    sqlx::query("DELETE FROM tbl_lounge_comment WHERE id = ?")
        .bind(id)
        .execute(&state.pool)
        .await
        .map_err(internal)?;

    terbitkan(
        &state,
        "comment_deleted",
        json!(tipe),
        target,
        user.user_id,
    )
    .await;
    Ok(StatusCode::OK.into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn teks_kosong_menjadi_none_dan_panjang_dipangkas() {
        assert_eq!(teks_bersih(Some("  "), 10), None);
        assert_eq!(teks_bersih(None, 10), None);
        assert_eq!(teks_bersih(Some(" hai "), 10), Some("hai".to_string()));
        assert_eq!(teks_bersih(Some("abcdefghij"), 3), Some("abc".to_string()));
    }

    #[test]
    fn tipe_target_divalidasi() {
        assert!(tipe_valid(TIPE_STORY));
        assert!(tipe_valid(TIPE_INFORMASI));
        assert!(!tipe_valid("sembarang"));
    }

    #[test]
    fn tabel_target_sesuai_tipe() {
        assert_eq!(tabel_target(TIPE_STORY), "tbl_lounge_story");
        assert_eq!(tabel_target(TIPE_INFORMASI), "informasi");
    }

    #[tokio::test]
    async fn hub_memutar_event_setelah_seq_dan_menyimpan_buffer() {
        let hub = LoungeHub::default();
        hub.publish(json!({"type": "a"})).await;
        hub.publish(json!({"type": "b"})).await;
        let (seq, items) = hub.since(0).await;
        assert_eq!(seq, 2);
        assert_eq!(items.len(), 2);
        let (_, sesudah) = hub.since(1).await;
        assert_eq!(sesudah.len(), 1);
        assert_eq!(sesudah[0]["type"], "b");
    }

    #[tokio::test]
    async fn hub_menunggu_dan_langsung_menjawab_saat_ada_event_baru() {
        let hub = LoungeHub::new();
        let penerima = hub.clone();
        let tugas = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            penerima.publish(json!({"type": "baru"})).await;
        });
        let (seq, items) = hub.wait(0, Duration::from_secs(2)).await;
        tugas.await.unwrap();
        assert_eq!(seq, 1);
        assert_eq!(items.len(), 1);
    }

    #[tokio::test]
    async fn hub_menjawab_kosong_setelah_waktu_habis() {
        let hub = LoungeHub::default();
        let (seq, items) = hub.wait(0, Duration::from_millis(30)).await;
        assert_eq!(seq, 0);
        assert!(items.is_empty());
    }
}
