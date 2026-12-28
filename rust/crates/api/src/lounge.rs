//! Lounge (`/api/lounge/*`): story bebas semua pengguna, utas komentar bersarang,
//! like hati, reaksi, resolved, edit, hapus lunak/pulihkan, mention, dan kanal event.
//! Story Lounge bebas konteks dan terlihat semua pengguna.
//!
//! - Story: `GET` (feed, sort/filter server, komentar tiap cerita ikut disertakan agar
//!   klien tidak N+1), `POST` (multipart, teks dan/atau satu lampiran gambar/dokumen,
//!   `mention_user_ids` JSON array atau daftar koma), `PATCH /{id}` edit caption
//!   (pemilik saja, JSON `{caption, mention_user_ids?}`), `DELETE /{id}` hapus lunak
//!   (pemilik/admin), `POST /{id}/restore`, `PUT|PATCH /{id}/resolved`.
//! - Like: `POST /api/lounge/like` toggle untuk story, komentar/balasan
//!   (`lounge_comment`), dan pengumuman (`informasi`).
//! - Reaksi: `POST /api/lounge/reaction` toggle thumbs/party/insight untuk story/komentar.
//! - Komentar: `GET`/`POST /api/lounge/comment` (`parent_id` opsional untuk balasan
//!   bersarang, `mention_user_ids` opsional), `PATCH /api/lounge/comment/{id}` edit
//!   (pemilik saja), `DELETE` hapus lunak, `POST /{id}/restore` (pemilik/admin).
//! - Mention: `GET /api/lounge/mention-users?q=` pencarian nama maks 8 user
//!   (tanpa email/telepon, diri sendiri dikecualikan). Mention yang baru ditambah
//!   menerima notifikasi `mention`; edit hanya menotifikasi yang baru.
//! - Presence: `POST /api/lounge/presence` heartbeat pengguna login (dikirim
//!   berkala saat aplikasi arumanis terbuka, bukan hanya di Lounge) dan
//!   `GET /api/lounge/presence` daftar online/terakhir terlihat untuk Lounge.
//!   Hanya waktu heartbeat terakhir yang disimpan (`tbl_user_presence`,
//!   migrasi 0036); tidak ada pelacakan halaman/aktivitas.
//! - Hitungan: `GET /api/lounge/counts` untuk like/komentar/reaksi sekumpulan id.
//! - Real-time: `GET /api/lounge/events?since=N` long-poll (maks 25 detik) dari `LoungeHub`.
//!
//! Hapus lunak: baris dan media lampiran tetap ada, tetapi feed, hitungan, komentar,
//! like, dan reaksi menyembunyikan/menolak target terhapus. Menghapus komentar ikut
//! menghapus lunak seluruh balasannya (timestamp yang sama); memulihkan komentar
//! memulihkan balasan yang ikut terhapus bersamanya, bukan yang sudah terhapus lebih
//! dulu secara mandiri. Komentar induk yang masih terhapus harus dipulihkan sebelum
//! balasannya. Story terhapus menyembunyikan seluruh utasnya sampai dipulihkan.
//! Mention story/komentar terhapus ikut tersembunyi dan restore tidak menotifikasi ulang.
//!
//! Tidak ada rate limit khusus Lounge; validasi input, autentikasi, dan aturan
//! pemilik/admin tetap berlaku. Target like/komentar/reaksi divalidasi agar tidak
//! menunjuk data yang sudah terhapus.

use std::collections::{HashMap, HashSet, VecDeque};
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
use sqlx::{MySql, MySqlPool, Row, Transaction};
use tokio::sync::{broadcast, RwLock};

use crate::{
    format::iso8601_utc, media, notifications::require_admin, notify, require_auth, AppState,
};

pub const STORY_MODEL: &str = "App\\Models\\LoungeStory";
pub const STORY_COLLECTION: &str = "lounge/story";
pub const CAPTION_MAKS: usize = 500;
pub const BODY_MAKS: usize = 1000;
/// Batas body rute story: foto dari kamera ponsel bisa cukup besar.
pub const BODY_LIMIT: usize = 12 * 1024 * 1024;
const PER_HALAMAN_MAKS: i64 = 50;
const PER_HALAMAN_DEFAULT: i64 = 15;
const IDS_MAKS: usize = 100;
/// Mention per posting/edit, setelah dedupe dan tanpa diri sendiri.
const MENTION_MAKS: usize = 10;
/// Pengguna dianggap online bila heartbeat terakhir dalam rentang ini.
/// Klien mengirim heartbeat tiap ~45-60 detik, jadi 2 menit memberi ruang
/// satu heartbeat terlewat (tab tertidur/jaringan tersendat) tanpa berkedip.
const PRESENCE_ONLINE_DETIK: i64 = 120;
/// Penulisan `last_seen_at` dibatasi paling sering sekali per rentang ini
/// per pengguna, walaupun klien mengirim heartbeat lebih rapat.
const PRESENCE_TULIS_DETIK: i64 = 30;
/// Batas baris daftar presence: yang paling baru terlihat saja.
const PRESENCE_MAKS: i64 = 100;
/// Lama satu long-poll ditahan sebelum dijawab kosong. Di bawah batas 60 detik BFF.
const TUNGGU_DETIK: u64 = 20;
const TUNGGU_DETIK_MAKS: u64 = 25;
/// Jumlah event terakhir yang disimpan untuk replay `since`.
const BUFFER_MAKS: usize = 200;
/// Tipe target polimorfik yang dikenali.
pub const TIPE_STORY: &str = "lounge_story";
pub const TIPE_COMMENT: &str = "lounge_comment";
pub const TIPE_INFORMASI: &str = "informasi";
/// Reaksi selain like hati.
pub const REAKSI: [&str; 3] = ["thumbs", "party", "insight"];

fn internal(e: impl std::fmt::Display) -> ApiError {
    ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

fn unprocessable(message: &str) -> ApiError {
    ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, message)
}

fn forbidden(message: &str) -> ApiError {
    ApiError::new(StatusCode::FORBIDDEN, message)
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

/// Target komentar: story Lounge atau pengumuman.
fn tipe_komentar_valid(tipe: &str) -> bool {
    tipe == TIPE_STORY || tipe == TIPE_INFORMASI
}

/// Target like: story, komentar/balasan, atau pengumuman.
fn tipe_like_valid(tipe: &str) -> bool {
    tipe_komentar_valid(tipe) || tipe == TIPE_COMMENT
}

/// Target reaksi dan mention: story atau komentar Lounge.
fn tipe_node_valid(tipe: &str) -> bool {
    tipe == TIPE_STORY || tipe == TIPE_COMMENT
}

fn reaksi_valid(reaksi: &str) -> bool {
    REAKSI.contains(&reaksi)
}

/// Nama tabel target sesuai tipe polimorfik.
fn tabel_target(tipe: &str) -> &'static str {
    match tipe {
        TIPE_INFORMASI => "informasi",
        TIPE_COMMENT => "tbl_lounge_comment",
        _ => "tbl_lounge_story",
    }
}

/// Memastikan baris target ada dan belum terhapus lunak (story/komentar).
async fn pastikan_target_ada(pool: &MySqlPool, tipe: &str, id: i64) -> Result<(), ApiError> {
    if !tipe_like_valid(tipe) {
        return Err(unprocessable("Tipe target tidak dikenal."));
    }
    let sql = if tipe == TIPE_INFORMASI {
        format!("SELECT COUNT(*) FROM {} WHERE id = ?", tabel_target(tipe))
    } else {
        format!(
            "SELECT COUNT(*) FROM {} WHERE id = ? AND deleted_at IS NULL",
            tabel_target(tipe)
        )
    };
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

fn placeholders(n: usize) -> String {
    vec!["?"; n].join(", ")
}

// ─── Mention ─────────────────────────────────────────────────────────────────

/// `mention_user_ids` dibersihkan: dedupe, diri sendiri dibuang, maks
/// `MENTION_MAKS`. Id yang tidak ada ditolak 422 (lihat `validasi_mention_users`),
/// bukan diabaikan diam-diam, agar klien tahu daftarnya basi.
fn bersih_mention_ids(raw: &[i64], diri: u64) -> Result<Vec<i64>, ApiError> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for id in raw {
        if *id <= 0 || *id == diri as i64 || !seen.insert(*id) {
            continue;
        }
        out.push(*id);
    }
    if out.len() > MENTION_MAKS {
        return Err(unprocessable("Maksimal 10 pengguna yang dapat disebut."));
    }
    Ok(out)
}

/// Field multipart `mention_user_ids`: JSON array (`[1,2]`) atau daftar koma (`1,2`).
fn parse_mention_field(raw: &str) -> Vec<i64> {
    let t = raw.trim();
    if t.is_empty() {
        return Vec::new();
    }
    if let Ok(Value::Array(items)) = serde_json::from_str::<Value>(t) {
        return items.iter().filter_map(|v| v.as_i64()).collect();
    }
    t.split(',')
        .filter_map(|s| s.trim().parse::<i64>().ok())
        .collect()
}

async fn validasi_mention_users(pool: &MySqlPool, ids: &[i64]) -> Result<(), ApiError> {
    if ids.is_empty() {
        return Ok(());
    }
    let sql = format!(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM users WHERE id IN ({})",
        placeholders(ids.len())
    );
    let mut q = sqlx::query_scalar::<_, i64>(&sql);
    for id in ids {
        q = q.bind(*id);
    }
    let n = q.fetch_one(pool).await.map_err(internal)?;
    if n != ids.len() as i64 {
        return Err(unprocessable("Pengguna yang disebut tidak ditemukan."));
    }
    Ok(())
}

/// Sinkronkan mention target ke `ids`; mengembalikan id yang baru ditambah
/// (hanya mereka yang menerima notifikasi). Yang tetap tidak dinotifikasi ulang,
/// yang dihapus hilang dari tabel.
async fn sinkron_mention(
    tx: &mut Transaction<'_, MySql>,
    target_type: &str,
    target_id: i64,
    actor: u64,
    ids: &[i64],
) -> Result<Vec<i64>, ApiError> {
    let lama: Vec<i64> = sqlx::query_scalar(
        "SELECT CAST(mentioned_user_id AS SIGNED) FROM tbl_lounge_mention \
         WHERE target_type = ? AND target_id = ?",
    )
    .bind(target_type)
    .bind(target_id)
    .fetch_all(&mut **tx)
    .await
    .map_err(internal)?;
    let lama_set: HashSet<i64> = lama.iter().copied().collect();
    let baru_set: HashSet<i64> = ids.iter().copied().collect();

    for id in lama.iter().filter(|id| !baru_set.contains(id)) {
        sqlx::query(
            "DELETE FROM tbl_lounge_mention \
             WHERE target_type = ? AND target_id = ? AND mentioned_user_id = ?",
        )
        .bind(target_type)
        .bind(target_id)
        .bind(*id)
        .execute(&mut **tx)
        .await
        .map_err(internal)?;
    }
    let mut ditambah = Vec::new();
    for id in ids.iter().filter(|id| !lama_set.contains(id)) {
        sqlx::query(
            "INSERT IGNORE INTO tbl_lounge_mention \
             (target_type, target_id, mentioned_user_id, mentioned_by, created_at, updated_at) \
             VALUES (?, ?, ?, ?, NOW(), NOW())",
        )
        .bind(target_type)
        .bind(target_id)
        .bind(*id)
        .bind(actor as i64)
        .execute(&mut **tx)
        .await
        .map_err(internal)?;
        ditambah.push(*id);
    }
    Ok(ditambah)
}

/// Satu notifikasi `mention` per user yang baru disebut.
async fn notifikasi_mention(
    tx: &mut Transaction<'_, MySql>,
    actor: u64,
    ditambah: &[i64],
    cuplikan: Option<&str>,
    url: &str,
) -> Result<(), ApiError> {
    if ditambah.is_empty() {
        return Ok(());
    }
    let nama = notify::actor_name(tx, actor).await.map_err(internal)?;
    let pesan = match cuplikan.map(str::trim).filter(|s| !s.is_empty()) {
        Some(teks) => {
            let singkat: String = teks.chars().take(80).collect();
            format!("{nama} menyebut Anda di Lounge: \"{singkat}\"")
        }
        None => format!("{nama} menyebut Anda di Lounge."),
    };
    let users: Vec<u64> = ditambah.iter().map(|id| *id as u64).collect();
    notify::to_users(
        tx,
        &users,
        "Anda disebut di Lounge",
        &pesan,
        Some(url),
        "mention",
    )
    .await
    .map_err(internal)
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

/// Seperti `terbitkan`, dengan field tambahan (mis. `comment_id`, `parent_id`).
async fn terbitkan_detail(state: &AppState, mut event: Value) {
    if let Some(obj) = event.as_object_mut() {
        obj.entry("actor_id").or_insert_with(|| json!(null));
    }
    state.lounge.publish(event).await;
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

// ─── Pengayaan batch (reaksi, mention, role, like) ──────────────────────────

fn reaksi_kosong() -> Value {
    json!({ "thumbs": 0, "party": 0, "insight": 0 })
}

/// Ringkasan reaksi + reaksi penonton untuk sekumpulan target satu tipe.
async fn reaksi_map(
    pool: &MySqlPool,
    penonton: u64,
    target_type: &str,
    ids: &[i64],
) -> Result<HashMap<i64, (Value, Vec<String>)>, ApiError> {
    let mut out: HashMap<i64, (Value, Vec<String>)> = HashMap::new();
    if ids.is_empty() {
        return Ok(out);
    }
    let sql = format!(
        "SELECT CAST(target_id AS SIGNED) AS target_id, reaction, CAST(COUNT(*) AS SIGNED) AS c \
         FROM tbl_lounge_reaction WHERE target_type = ? AND target_id IN ({}) \
         GROUP BY target_id, reaction",
        placeholders(ids.len())
    );
    let mut q = sqlx::query(&sql).bind(target_type);
    for id in ids {
        q = q.bind(*id);
    }
    for row in q.fetch_all(pool).await.map_err(internal)? {
        let target: i64 = row.try_get("target_id").map_err(internal)?;
        let reaksi: String = row.try_get("reaction").map_err(internal)?;
        let c: i64 = row.try_get("c").map_err(internal)?;
        let entry = out
            .entry(target)
            .or_insert_with(|| (reaksi_kosong(), Vec::new()));
        if let Some(obj) = entry.0.as_object_mut() {
            if obj.contains_key(&reaksi) {
                obj.insert(reaksi, json!(c));
            }
        }
    }
    let sql_mine = format!(
        "SELECT CAST(target_id AS SIGNED) AS target_id, reaction FROM tbl_lounge_reaction \
         WHERE user_id = ? AND target_type = ? AND target_id IN ({}) ORDER BY reaction",
        placeholders(ids.len())
    );
    let mut q = sqlx::query(&sql_mine)
        .bind(penonton as i64)
        .bind(target_type);
    for id in ids {
        q = q.bind(*id);
    }
    for row in q.fetch_all(pool).await.map_err(internal)? {
        let target: i64 = row.try_get("target_id").map_err(internal)?;
        let reaksi: String = row.try_get("reaction").map_err(internal)?;
        let entry = out
            .entry(target)
            .or_insert_with(|| (reaksi_kosong(), Vec::new()));
        if reaksi_valid(&reaksi) && !entry.1.contains(&reaksi) {
            entry.1.push(reaksi);
        }
    }
    Ok(out)
}

/// Mention `[{user_id, name}]` per target satu tipe.
async fn mention_map(
    pool: &MySqlPool,
    target_type: &str,
    ids: &[i64],
) -> Result<HashMap<i64, Vec<Value>>, ApiError> {
    let mut out: HashMap<i64, Vec<Value>> = HashMap::new();
    if ids.is_empty() {
        return Ok(out);
    }
    let sql = format!(
        "SELECT CAST(m.target_id AS SIGNED) AS target_id, \
                CAST(m.mentioned_user_id AS SIGNED) AS user_id, u.name AS name \
         FROM tbl_lounge_mention m LEFT JOIN users u ON u.id = m.mentioned_user_id \
         WHERE m.target_type = ? AND m.target_id IN ({}) ORDER BY m.id",
        placeholders(ids.len())
    );
    let mut q = sqlx::query(&sql).bind(target_type);
    for id in ids {
        q = q.bind(*id);
    }
    for row in q.fetch_all(pool).await.map_err(internal)? {
        let target: i64 = row.try_get("target_id").map_err(internal)?;
        out.entry(target).or_default().push(json!({
            "user_id": row.try_get::<i64, _>("user_id").map_err(internal)?,
            "name": row.try_get::<Option<String>, _>("name").map_err(internal)?,
        }));
    }
    Ok(out)
}

/// Label role pertama per user dari relasi Spatie existing (`admin` didahulukan).
async fn role_map(pool: &MySqlPool, user_ids: &[i64]) -> Result<HashMap<i64, String>, ApiError> {
    let mut unik: Vec<i64> = Vec::new();
    let mut seen = HashSet::new();
    for id in user_ids {
        if seen.insert(*id) {
            unik.push(*id);
        }
    }
    let mut out = HashMap::new();
    if unik.is_empty() {
        return Ok(out);
    }
    let sql = format!(
        "SELECT CAST(m.model_id AS SIGNED) AS user_id, r.name AS role \
         FROM model_has_roles m JOIN roles r ON r.id = m.role_id \
         WHERE m.model_type = 'App\\\\Models\\\\User' AND m.model_id IN ({}) \
         ORDER BY (r.name = 'admin') DESC, r.name",
        placeholders(unik.len())
    );
    let mut q = sqlx::query(&sql);
    for id in &unik {
        q = q.bind(*id);
    }
    for row in q.fetch_all(pool).await.map_err(internal)? {
        let uid: i64 = row.try_get("user_id").map_err(internal)?;
        let role: String = row.try_get("role").map_err(internal)?;
        out.entry(uid).or_insert(role);
    }
    Ok(out)
}

/// Like/komentar per target dalam satu tipe, dihitung query `IN (...)` agar tidak N+1.
/// Komentar terhapus lunak tidak dihitung; untuk target komentar, yang dihitung
/// adalah balasan langsungnya (`parent_id`).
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
    let ph = placeholders(ids.len());

    let sql_likes = format!(
        "SELECT CAST(likeable_id AS SIGNED) AS likeable_id, CAST(COUNT(*) AS SIGNED) AS c \
         FROM tbl_lounge_like \
         WHERE likeable_type = ? AND likeable_id IN ({ph}) GROUP BY likeable_id"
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

    let sql_comments = if tipe == TIPE_COMMENT {
        format!(
            "SELECT CAST(parent_id AS SIGNED) AS commentable_id, CAST(COUNT(*) AS SIGNED) AS c \
             FROM tbl_lounge_comment \
             WHERE parent_id IN ({ph}) AND deleted_at IS NULL GROUP BY parent_id"
        )
    } else {
        format!(
            "SELECT CAST(commentable_id AS SIGNED) AS commentable_id, CAST(COUNT(*) AS SIGNED) AS c \
             FROM tbl_lounge_comment \
             WHERE commentable_type = ? AND commentable_id IN ({ph}) AND deleted_at IS NULL \
             GROUP BY commentable_id"
        )
    };
    let mut q = if tipe == TIPE_COMMENT {
        sqlx::query(&sql_comments)
    } else {
        sqlx::query(&sql_comments).bind(tipe)
    };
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
         WHERE user_id = ? AND likeable_type = ? AND likeable_id IN ({ph})"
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

// ─── Bentuk JSON story & komentar ────────────────────────────────────────────

const SELECT_STORY: &str =
    "SELECT CAST(s.id AS SIGNED) AS id, CAST(s.user_id AS SIGNED) AS user_id, s.caption, s.created_at, \
            CAST(s.resolved_comment_id AS SIGNED) AS resolved_comment_id, s.edited_at, \
            u.name AS user_name, u.avatar AS user_avatar, \
            0 AS likes_count, 0 AS comments_count, 0 AS liked_by_me \
     FROM tbl_lounge_story s LEFT JOIN users u ON u.id = s.user_id";

const SELECT_COMMENT: &str =
    "SELECT CAST(c.id AS SIGNED) AS id, CAST(c.user_id AS SIGNED) AS user_id, c.body, \
            CAST(c.parent_id AS SIGNED) AS parent_id, c.created_at, c.edited_at, \
            c.commentable_type, CAST(c.commentable_id AS SIGNED) AS commentable_id, \
            u.name AS user_name, u.avatar AS user_avatar \
     FROM tbl_lounge_comment c LEFT JOIN users u ON u.id = c.user_id";

/// Baris story menjadi JSON dasar; media pertama diambil pemanggil
/// (batch untuk feed, tunggal untuk story lengkap) supaya feed tidak
/// menjalankan satu query media per story.
fn story_to_json(
    app_url: &str,
    r: &sqlx::mysql::MySqlRow,
    media_pertama: Option<&media::MediaInfo>,
) -> Result<Value, ApiError> {
    let id: i64 = r.try_get("id").map_err(internal)?;
    let base = app_url.trim_end_matches('/');
    // `foto_url` dipertahankan untuk klien lama dan hanya terisi untuk gambar;
    // `lampiran` membawa jenis/nama/ukuran agar dokumen tampil sebagai kartu berkas.
    let (foto_url, lampiran) = match media_pertama {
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
    let edited_at: Option<chrono::DateTime<chrono::Utc>> =
        r.try_get("edited_at").map_err(internal)?;
    Ok(json!({
        "id": id,
        "user_id": r.try_get::<i64, _>("user_id").map_err(internal)?,
        "user_name": r.try_get::<Option<String>, _>("user_name").map_err(internal)?,
        "user_avatar": r.try_get::<Option<String>, _>("user_avatar").map_err(internal)?,
        "user_role": Value::Null,
        "caption": r.try_get::<Option<String>, _>("caption").map_err(internal)?,
        "foto_url": foto_url,
        "lampiran": lampiran,
        "likes_count": r.try_get::<i64, _>("likes_count").map_err(internal)?,
        "comments_count": r.try_get::<i64, _>("comments_count").map_err(internal)?,
        "liked_by_me": r.try_get::<i64, _>("liked_by_me").map_err(internal)? == 1,
        "resolved_comment_id": r.try_get::<Option<i64>, _>("resolved_comment_id").map_err(internal)?,
        "edited": edited_at.is_some(),
        "reactions": reaksi_kosong(),
        "my_reactions": [],
        "mentions": [],
        "comments": [],
        "created_at": iso8601_utc(created),
    }))
}

/// Baris komentar menjadi JSON ter-enrich (like, reaksi, mention, role) secara batch.
async fn comments_to_json(
    pool: &MySqlPool,
    penonton: u64,
    rows: &[sqlx::mysql::MySqlRow],
) -> Result<Vec<Value>, ApiError> {
    let ids: Vec<i64> = rows.iter().filter_map(|r| r.try_get("id").ok()).collect();
    let user_ids: Vec<i64> = rows
        .iter()
        .filter_map(|r| r.try_get("user_id").ok())
        .collect();
    let (likes, _replies, mine) = hitung_reaksi(pool, penonton, TIPE_COMMENT, &ids).await?;
    let reaksi = reaksi_map(pool, penonton, TIPE_COMMENT, &ids).await?;
    let mentions = mention_map(pool, TIPE_COMMENT, &ids).await?;
    let roles = role_map(pool, &user_ids).await?;

    let mut data = Vec::with_capacity(rows.len());
    for r in rows {
        let id: i64 = r.try_get("id").map_err(internal)?;
        let uid: i64 = r.try_get("user_id").map_err(internal)?;
        let created: Option<chrono::DateTime<chrono::Utc>> =
            r.try_get("created_at").map_err(internal)?;
        let edited_at: Option<chrono::DateTime<chrono::Utc>> =
            r.try_get("edited_at").map_err(internal)?;
        let (counts, my) = reaksi
            .get(&id)
            .cloned()
            .unwrap_or_else(|| (reaksi_kosong(), Vec::new()));
        data.push(json!({
            "id": id,
            "user_id": uid,
            "user_name": r.try_get::<Option<String>, _>("user_name").map_err(internal)?,
            "user_avatar": r.try_get::<Option<String>, _>("user_avatar").map_err(internal)?,
            "user_role": roles.get(&uid),
            "body": r.try_get::<String, _>("body").map_err(internal)?,
            "parent_id": r.try_get::<Option<i64>, _>("parent_id").map_err(internal)?,
            "commentable_type": r.try_get::<String, _>("commentable_type").map_err(internal)?,
            "commentable_id": r.try_get::<i64, _>("commentable_id").map_err(internal)?,
            "likes_count": likes.get(&id).copied().unwrap_or(0),
            "liked_by_me": mine.contains(&id),
            "reactions": counts,
            "my_reactions": my,
            "mentions": mentions.get(&id).cloned().unwrap_or_default(),
            "edited": edited_at.is_some(),
            "created_at": iso8601_utc(created),
        }));
    }
    Ok(data)
}

/// Komentar terlihat (belum terhapus) untuk sekumpulan story, urut kronologis,
/// dikelompokkan per story sebagai daftar datar ber-`parent_id`.
async fn comments_per_story(
    pool: &MySqlPool,
    penonton: u64,
    story_ids: &[i64],
) -> Result<HashMap<i64, Vec<Value>>, ApiError> {
    let mut out: HashMap<i64, Vec<Value>> = HashMap::new();
    if story_ids.is_empty() {
        return Ok(out);
    }
    let sql = format!(
        "{SELECT_COMMENT} WHERE c.commentable_type = ? AND c.commentable_id IN ({}) \
         AND c.deleted_at IS NULL ORDER BY c.created_at ASC, c.id ASC",
        placeholders(story_ids.len())
    );
    let mut q = sqlx::query(&sql).bind(TIPE_STORY);
    for id in story_ids {
        q = q.bind(*id);
    }
    let rows = q.fetch_all(pool).await.map_err(internal)?;
    let targets: Vec<i64> = rows
        .iter()
        .filter_map(|r| r.try_get("commentable_id").ok())
        .collect();
    let items = comments_to_json(pool, penonton, &rows).await?;
    for (target, item) in targets.into_iter().zip(items) {
        out.entry(target).or_default().push(item);
    }
    Ok(out)
}

/// Satu story ter-enrich penuh (dipakai store/edit/resolved/restore).
async fn story_lengkap(state: &AppState, penonton: u64, id: i64) -> Result<Value, ApiError> {
    let row = sqlx::query(&format!("{SELECT_STORY} WHERE s.id = ?"))
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .map_err(internal)?
        .ok_or_else(ApiError::not_found)?;
    let uid: i64 = row.try_get("user_id").map_err(internal)?;
    let media_pertama = media::first_media(&state.pool, STORY_MODEL, id as u64, STORY_COLLECTION)
        .await
        .map_err(internal)?;
    let mut item = story_to_json(&state.app_url, &row, media_pertama.as_ref())?;
    let (likes, _c, mine) = hitung_reaksi(&state.pool, penonton, TIPE_STORY, &[id]).await?;
    let reaksi = reaksi_map(&state.pool, penonton, TIPE_STORY, &[id]).await?;
    let mentions = mention_map(&state.pool, TIPE_STORY, &[id]).await?;
    let roles = role_map(&state.pool, &[uid]).await?;
    let mut per_story = comments_per_story(&state.pool, penonton, &[id]).await?;
    let comments = per_story.remove(&id).unwrap_or_default();
    let (counts, my) = reaksi
        .get(&id)
        .cloned()
        .unwrap_or_else(|| (reaksi_kosong(), Vec::new()));
    if let Some(obj) = item.as_object_mut() {
        obj.insert(
            "likes_count".into(),
            json!(likes.get(&id).copied().unwrap_or(0)),
        );
        obj.insert("comments_count".into(), json!(comments.len() as i64));
        obj.insert("liked_by_me".into(), json!(mine.contains(&id)));
        obj.insert("reactions".into(), counts);
        obj.insert("my_reactions".into(), json!(my));
        obj.insert(
            "mentions".into(),
            json!(mentions.get(&id).cloned().unwrap_or_default()),
        );
        obj.insert("user_role".into(), json!(roles.get(&uid)));
        obj.insert("comments".into(), json!(comments));
    }
    Ok(item)
}

/// Satu komentar ter-enrich penuh.
async fn comment_lengkap(pool: &MySqlPool, penonton: u64, id: i64) -> Result<Value, ApiError> {
    let row = sqlx::query(&format!("{SELECT_COMMENT} WHERE c.id = ?"))
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(internal)?
        .ok_or_else(ApiError::not_found)?;
    let mut items = comments_to_json(pool, penonton, &[row]).await?;
    Ok(items.pop().unwrap_or(Value::Null))
}

#[derive(Debug, serde::Deserialize)]
pub struct FilterCounts {
    pub likeable_type: String,
    /// Daftar id dipisah koma, maksimum 100.
    pub ids: Option<String>,
}

/// `GET /api/lounge/counts?likeable_type=informasi&ids=1,2,3`: reaksi untuk sekumpulan id.
/// Mendukung `lounge_story`, `lounge_comment`, dan `informasi`; id story/komentar
/// yang sudah terhapus lunak dikembalikan dengan hitungan nol.
pub async fn counts(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<FilterCounts>,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    if !tipe_like_valid(&q.likeable_type) {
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

    // Target terhapus lunak disembunyikan dari hitungan.
    let aktif: Vec<i64> = if q.likeable_type == TIPE_INFORMASI {
        ids.clone()
    } else {
        let sql = format!(
            "SELECT CAST(id AS SIGNED) AS id FROM {} WHERE id IN ({}) AND deleted_at IS NULL",
            tabel_target(&q.likeable_type),
            placeholders(ids.len())
        );
        let mut query = sqlx::query(&sql);
        for id in &ids {
            query = query.bind(*id);
        }
        query
            .fetch_all(&state.pool)
            .await
            .map_err(internal)?
            .iter()
            .filter_map(|r| r.try_get("id").ok())
            .collect()
    };

    let (likes, comments, mine) =
        hitung_reaksi(&state.pool, user.user_id, &q.likeable_type, &aktif).await?;
    let reaksi = if tipe_node_valid(&q.likeable_type) {
        reaksi_map(&state.pool, user.user_id, &q.likeable_type, &aktif).await?
    } else {
        HashMap::new()
    };
    let data: Vec<Value> = ids
        .iter()
        .map(|id| {
            let (counts, my) = reaksi
                .get(id)
                .cloned()
                .unwrap_or_else(|| (reaksi_kosong(), Vec::new()));
            json!({
                "id": id,
                "likes_count": likes.get(id).copied().unwrap_or(0),
                "comments_count": comments.get(id).copied().unwrap_or(0),
                "liked_by_me": mine.contains(id),
                "reactions": counts,
                "my_reactions": my,
            })
        })
        .collect();
    Ok(Json(json!({ "data": data })).into_response())
}

// ─── Story ───────────────────────────────────────────────────────────────────

#[derive(Debug, serde::Deserialize)]
pub struct FilterStory {
    pub page: Option<i64>,
    pub per_page: Option<i64>,
    /// `newest` (default), `oldest`, atau `top` (skor like+reaksi+komentar).
    pub sort: Option<String>,
    /// `all` (default), `unanswered`, `mine`, atau `resolved`.
    pub filter: Option<String>,
}

/// `GET /api/lounge/story`: feed story terlihat semua pengguna, dengan komentar
/// tiap cerita (datar, `parent_id`, kronologis), reaksi, dan mention disertakan.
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
    let sort = q.sort.as_deref().unwrap_or("newest");
    if !matches!(sort, "newest" | "oldest" | "top") {
        return Err(unprocessable("Parameter sort tidak dikenal."));
    }
    let filter = q.filter.as_deref().unwrap_or("all");
    if !matches!(filter, "all" | "unanswered" | "mine" | "resolved") {
        return Err(unprocessable("Parameter filter tidak dikenal."));
    }

    let mut kondisi = vec!["s.deleted_at IS NULL".to_string()];
    match filter {
        "mine" => kondisi.push("s.user_id = ?".to_string()),
        "resolved" => kondisi.push("s.resolved_comment_id IS NOT NULL".to_string()),
        "unanswered" => kondisi.push(
            "NOT EXISTS (SELECT 1 FROM tbl_lounge_comment c \
             WHERE c.commentable_type = 'lounge_story' AND c.commentable_id = s.id \
             AND c.deleted_at IS NULL)"
                .to_string(),
        ),
        _ => {}
    }
    let where_sql = kondisi.join(" AND ");

    let total_sql =
        format!("SELECT CAST(COUNT(*) AS SIGNED) FROM tbl_lounge_story s WHERE {where_sql}");
    let mut total_q = sqlx::query_scalar::<_, i64>(&total_sql);
    if filter == "mine" {
        total_q = total_q.bind(user.user_id as i64);
    }
    let total: i64 = total_q.fetch_one(&state.pool).await.map_err(internal)?;

    let order = match sort {
        "oldest" => "s.created_at ASC, s.id ASC".to_string(),
        "top" => "((SELECT COUNT(*) FROM tbl_lounge_like l \
                    WHERE l.likeable_type = 'lounge_story' AND l.likeable_id = s.id) \
                  + (SELECT COUNT(*) FROM tbl_lounge_reaction r \
                    WHERE r.target_type = 'lounge_story' AND r.target_id = s.id) \
                  + (SELECT COUNT(*) FROM tbl_lounge_comment c \
                    WHERE c.commentable_type = 'lounge_story' AND c.commentable_id = s.id \
                    AND c.deleted_at IS NULL)) DESC, s.created_at DESC, s.id DESC"
            .to_string(),
        _ => "s.created_at DESC, s.id DESC".to_string(),
    };
    let rows_sql = format!("{SELECT_STORY} WHERE {where_sql} ORDER BY {order} LIMIT ? OFFSET ?");
    let mut rows_q = sqlx::query(&rows_sql);
    if filter == "mine" {
        rows_q = rows_q.bind(user.user_id as i64);
    }
    let rows = rows_q
        .bind(per_halaman)
        .bind((halaman - 1) * per_halaman)
        .fetch_all(&state.pool)
        .await
        .map_err(internal)?;

    let ids: Vec<i64> = rows.iter().filter_map(|r| r.try_get("id").ok()).collect();
    let user_ids: Vec<i64> = rows
        .iter()
        .filter_map(|r| r.try_get("user_id").ok())
        .collect();
    let (likes, _comments, mine) =
        hitung_reaksi(&state.pool, user.user_id, TIPE_STORY, &ids).await?;
    let reaksi = reaksi_map(&state.pool, user.user_id, TIPE_STORY, &ids).await?;
    let mentions = mention_map(&state.pool, TIPE_STORY, &ids).await?;
    let roles = role_map(&state.pool, &user_ids).await?;
    let mut per_story = comments_per_story(&state.pool, user.user_id, &ids).await?;
    // Media pertama semua story halaman ini dalam satu query batch.
    let story_ids: Vec<u64> = ids.iter().map(|id| *id as u64).collect();
    let media_map = media::first_media_map(&state.pool, STORY_MODEL, &story_ids, STORY_COLLECTION)
        .await
        .map_err(internal)?;

    let mut data = Vec::with_capacity(rows.len());
    for row in &rows {
        let id: i64 = row.try_get("id").map_err(internal)?;
        let uid: i64 = row.try_get("user_id").map_err(internal)?;
        let mut item = story_to_json(&state.app_url, row, media_map.get(&(id as u64)))?;
        let comments = per_story.remove(&id).unwrap_or_default();
        let (counts, my) = reaksi
            .get(&id)
            .cloned()
            .unwrap_or_else(|| (reaksi_kosong(), Vec::new()));
        if let Some(obj) = item.as_object_mut() {
            obj.insert(
                "likes_count".into(),
                json!(likes.get(&id).copied().unwrap_or(0)),
            );
            obj.insert("comments_count".into(), json!(comments.len() as i64));
            obj.insert("liked_by_me".into(), json!(mine.contains(&id)));
            obj.insert("reactions".into(), counts);
            obj.insert("my_reactions".into(), json!(my));
            obj.insert(
                "mentions".into(),
                json!(mentions.get(&id).cloned().unwrap_or_default()),
            );
            obj.insert("user_role".into(), json!(roles.get(&uid)));
            obj.insert("comments".into(), json!(comments));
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
/// Field `mention_user_ids` opsional (JSON array atau daftar koma).
/// Semua pengguna login boleh posting.
pub async fn store(
    State(state): State<AppState>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;

    let mut caption: Option<String> = None;
    let mut berkas: Option<media::Upload> = None;
    let mut mention_raw: Vec<i64> = Vec::new();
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
            "mention_user_ids" => {
                let t = field
                    .text()
                    .await
                    .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, e.to_string()))?;
                mention_raw.extend(parse_mention_field(&t));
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
    let mention_ids = bersih_mention_ids(&mention_raw, user.user_id)?;
    validasi_mention_users(&state.pool, &mention_ids).await?;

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
            media::attach(
                &mut tx,
                STORY_MODEL,
                id as u64,
                STORY_COLLECTION,
                upload,
                mime,
                false,
            )
            .await?,
        ),
        _ => None,
    };
    let ditambah = sinkron_mention(&mut tx, TIPE_STORY, id, user.user_id, &mention_ids).await?;
    notifikasi_mention(
        &mut tx,
        user.user_id,
        &ditambah,
        caption.as_deref(),
        &format!("/lounge?story={id}"),
    )
    .await?;
    if let Err(e) = tx.commit().await {
        if let Some(stored) = stored {
            media::remove_dirs(&[stored.dir]).await;
        }
        return Err(internal(e));
    }

    let data = story_lengkap(&state, user.user_id, id).await?;
    terbitkan(&state, "story_created", json!(TIPE_STORY), id, user.user_id).await;
    Ok((StatusCode::CREATED, Json(json!({ "data": data }))).into_response())
}

/// Baris story untuk pemeriksaan pemilik/admin: `(user_id, deleted_at, caption)`.
async fn story_pemilik(
    pool: &MySqlPool,
    id: i64,
) -> Result<(i64, Option<chrono::DateTime<chrono::Utc>>, Option<String>), ApiError> {
    let row = sqlx::query(
        "SELECT CAST(user_id AS SIGNED) AS user_id, deleted_at, caption \
         FROM tbl_lounge_story WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(internal)?
    .ok_or_else(ApiError::not_found)?;
    Ok((
        row.try_get("user_id").map_err(internal)?,
        row.try_get("deleted_at").map_err(internal)?,
        row.try_get("caption").map_err(internal)?,
    ))
}

async fn pastikan_pemilik_atau_admin(
    state: &AppState,
    user_id: u64,
    pemilik: i64,
    pesan: &str,
) -> Result<(), ApiError> {
    let admin = require_admin(&state.pool, user_id).await.is_ok();
    if !admin && pemilik != user_id as i64 {
        return Err(forbidden(pesan));
    }
    Ok(())
}

/// `PATCH /api/lounge/story/{id}`: edit caption, pemilik saja. Body JSON
/// `{caption, mention_user_ids?}`; caption kosong hanya boleh bila story punya
/// lampiran, dan edit caption tidak menghapus lampiran. Tanpa `mention_user_ids`,
/// mention lama tidak berubah.
pub async fn update(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    let (pemilik, deleted_at, caption_lama) = story_pemilik(&state.pool, id).await?;
    if deleted_at.is_some() {
        return Err(ApiError::not_found());
    }
    if pemilik != user.user_id as i64 {
        return Err(forbidden("Hanya pemilik story yang bisa mengedit."));
    }

    let obj = body.as_object().cloned().unwrap_or_default();
    let caption = if obj.contains_key("caption") {
        teks_bersih(obj.get("caption").and_then(|v| v.as_str()), CAPTION_MAKS)
    } else {
        caption_lama
    };
    if caption.is_none() {
        let ada_lampiran =
            media::first_media(&state.pool, STORY_MODEL, id as u64, STORY_COLLECTION)
                .await
                .map_err(internal)?
                .is_some();
        if !ada_lampiran {
            return Err(unprocessable(
                "Tulis cerita atau unggah lampiran terlebih dahulu.",
            ));
        }
    }
    let mention_ids = match obj.get("mention_user_ids") {
        Some(Value::Array(items)) => {
            let raw: Vec<i64> = items.iter().filter_map(|v| v.as_i64()).collect();
            let ids = bersih_mention_ids(&raw, user.user_id)?;
            validasi_mention_users(&state.pool, &ids).await?;
            Some(ids)
        }
        Some(_) => return Err(unprocessable("mention_user_ids harus berupa array.")),
        None => None,
    };

    let mut tx = state.pool.begin().await.map_err(internal)?;
    sqlx::query(
        "UPDATE tbl_lounge_story SET caption = ?, edited_at = NOW(), updated_at = NOW() WHERE id = ?",
    )
    .bind(&caption)
    .bind(id)
    .execute(&mut *tx)
    .await
    .map_err(internal)?;
    if let Some(ids) = &mention_ids {
        let ditambah = sinkron_mention(&mut tx, TIPE_STORY, id, user.user_id, ids).await?;
        notifikasi_mention(
            &mut tx,
            user.user_id,
            &ditambah,
            caption.as_deref(),
            &format!("/lounge?story={id}"),
        )
        .await?;
    }
    tx.commit().await.map_err(internal)?;

    let data = story_lengkap(&state, user.user_id, id).await?;
    terbitkan(&state, "story_edited", json!(TIPE_STORY), id, user.user_id).await;
    Ok(Json(json!({ "data": data })).into_response())
}

/// `PUT|PATCH /api/lounge/story/{id}/resolved`: tandai jawaban terpilih atau
/// batalkan (`{comment_id: null}`). Pemilik cerita atau admin; komentar harus
/// milik cerita itu dan belum terhapus.
pub async fn resolved(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    let (pemilik, deleted_at, _) = story_pemilik(&state.pool, id).await?;
    if deleted_at.is_some() {
        return Err(ApiError::not_found());
    }
    pastikan_pemilik_atau_admin(
        &state,
        user.user_id,
        pemilik,
        "Hanya pemilik story atau admin yang bisa menandai jawaban.",
    )
    .await?;

    let obj = body.as_object().cloned().unwrap_or_default();
    if !obj.contains_key("comment_id") {
        return Err(unprocessable(
            "comment_id wajib diisi (atau null untuk membatalkan).",
        ));
    }
    let comment_id: Option<i64> = match obj.get("comment_id") {
        Some(Value::Null) | None => None,
        Some(v) => Some(
            v.as_i64()
                .ok_or_else(|| unprocessable("comment_id tidak valid."))?,
        ),
    };
    if let Some(cid) = comment_id {
        let n: i64 = sqlx::query_scalar(
            "SELECT CAST(COUNT(*) AS SIGNED) FROM tbl_lounge_comment \
             WHERE id = ? AND commentable_type = ? AND commentable_id = ? AND deleted_at IS NULL",
        )
        .bind(cid)
        .bind(TIPE_STORY)
        .bind(id)
        .fetch_one(&state.pool)
        .await
        .map_err(internal)?;
        if n == 0 {
            return Err(unprocessable(
                "Komentar jawaban harus milik cerita ini dan belum terhapus.",
            ));
        }
    }

    sqlx::query(
        "UPDATE tbl_lounge_story SET resolved_comment_id = ?, updated_at = NOW() WHERE id = ?",
    )
    .bind(comment_id)
    .bind(id)
    .execute(&state.pool)
    .await
    .map_err(internal)?;

    let data = story_lengkap(&state, user.user_id, id).await?;
    terbitkan_detail(
        &state,
        json!({
            "type": "resolved",
            "target_type": TIPE_STORY,
            "target_id": id,
            "comment_id": comment_id,
            "actor_id": user.user_id,
        }),
    )
    .await;
    Ok(Json(json!({ "data": data, "resolved_comment_id": comment_id })).into_response())
}

/// `DELETE /api/lounge/story/{id}`: hapus lunak, pemilik atau admin.
/// Media lampiran dan utas komentar tidak dihapus, hanya disembunyikan.
pub async fn destroy(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    let (pemilik, deleted_at, _) = story_pemilik(&state.pool, id).await?;
    if deleted_at.is_some() {
        return Err(ApiError::not_found());
    }
    pastikan_pemilik_atau_admin(
        &state,
        user.user_id,
        pemilik,
        "Hanya pemilik story atau admin yang bisa menghapus.",
    )
    .await?;

    sqlx::query("UPDATE tbl_lounge_story SET deleted_at = NOW(), updated_at = NOW() WHERE id = ?")
        .bind(id)
        .execute(&state.pool)
        .await
        .map_err(internal)?;

    terbitkan(&state, "story_deleted", json!(TIPE_STORY), id, user.user_id).await;
    Ok(Json(json!({ "message": "Story dihapus." })).into_response())
}

/// `POST /api/lounge/story/{id}/restore`: pulihkan story terhapus lunak,
/// pemilik atau admin. Tidak mengirim notifikasi mention ulang.
pub async fn restore(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    let (pemilik, deleted_at, _) = story_pemilik(&state.pool, id).await?;
    pastikan_pemilik_atau_admin(
        &state,
        user.user_id,
        pemilik,
        "Hanya pemilik story atau admin yang bisa memulihkan.",
    )
    .await?;
    if deleted_at.is_none() {
        let data = story_lengkap(&state, user.user_id, id).await?;
        return Ok(Json(json!({ "message": "Story sudah aktif.", "data": data })).into_response());
    }
    sqlx::query("UPDATE tbl_lounge_story SET deleted_at = NULL, updated_at = NOW() WHERE id = ?")
        .bind(id)
        .execute(&state.pool)
        .await
        .map_err(internal)?;

    let data = story_lengkap(&state, user.user_id, id).await?;
    terbitkan(
        &state,
        "story_restored",
        json!(TIPE_STORY),
        id,
        user.user_id,
    )
    .await;
    Ok(Json(json!({ "message": "Story dipulihkan.", "data": data })).into_response())
}

// ─── Like & reaksi ───────────────────────────────────────────────────────────

#[derive(Debug, serde::Deserialize)]
pub struct MasukanLike {
    pub likeable_type: String,
    pub likeable_id: i64,
}

/// `POST /api/lounge/like`: toggle like hati untuk story, komentar/balasan
/// (`lounge_comment`), atau pengumuman. Target terhapus lunak ditolak 404.
pub async fn toggle_like(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<MasukanLike>,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    let tipe = body.likeable_type.as_str();
    let target = body.likeable_id;
    if !tipe_like_valid(tipe) {
        return Err(unprocessable("Tipe target tidak dikenal."));
    }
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

#[derive(Debug, serde::Deserialize)]
pub struct MasukanReaksi {
    pub target_type: String,
    pub target_id: i64,
    pub reaction: String,
}

/// `POST /api/lounge/reaction`: toggle reaksi thumbs/party/insight pada story
/// atau komentar. Respons `{active, counts}`.
pub async fn toggle_reaction(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<MasukanReaksi>,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    let tipe = body.target_type.as_str();
    if !tipe_node_valid(tipe) {
        return Err(unprocessable("Tipe target tidak dikenal."));
    }
    if !reaksi_valid(&body.reaction) {
        return Err(unprocessable("Reaksi tidak dikenal."));
    }
    pastikan_target_ada(&state.pool, tipe, body.target_id).await?;

    let ada: Option<i64> = sqlx::query_scalar(
        "SELECT CAST(id AS SIGNED) FROM tbl_lounge_reaction \
         WHERE user_id = ? AND target_type = ? AND target_id = ? AND reaction = ?",
    )
    .bind(user.user_id as i64)
    .bind(tipe)
    .bind(body.target_id)
    .bind(&body.reaction)
    .fetch_optional(&state.pool)
    .await
    .map_err(internal)?;

    let active = match ada {
        Some(id) => {
            sqlx::query("DELETE FROM tbl_lounge_reaction WHERE id = ?")
                .bind(id)
                .execute(&state.pool)
                .await
                .map_err(internal)?;
            false
        }
        None => {
            sqlx::query(
                "INSERT IGNORE INTO tbl_lounge_reaction \
                 (user_id, target_type, target_id, reaction, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, NOW(), NOW())",
            )
            .bind(user.user_id as i64)
            .bind(tipe)
            .bind(body.target_id)
            .bind(&body.reaction)
            .execute(&state.pool)
            .await
            .map_err(internal)?;
            true
        }
    };

    let reaksi = reaksi_map(&state.pool, user.user_id, tipe, &[body.target_id]).await?;
    let (counts, my) = reaksi
        .get(&body.target_id)
        .cloned()
        .unwrap_or_else(|| (reaksi_kosong(), Vec::new()));

    terbitkan_detail(
        &state,
        json!({
            "type": "reaction",
            "target_type": tipe,
            "target_id": body.target_id,
            "reaction": body.reaction,
            "active": active,
            "actor_id": user.user_id,
        }),
    )
    .await;
    Ok(Json(json!({
        "active": active,
        "counts": counts,
        "my_reactions": my,
        "target_type": tipe,
        "target_id": body.target_id,
        "reaction": body.reaction,
    }))
    .into_response())
}

// ─── Pencarian user untuk mention ────────────────────────────────────────────

#[derive(Debug, serde::Deserialize)]
pub struct FilterMentionUsers {
    pub q: Option<String>,
}

/// `GET /api/lounge/mention-users?q=`: maks 8 user berdasarkan nama, tanpa
/// email/telepon/data sensitif, diri sendiri dikecualikan.
pub async fn mention_users(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<FilterMentionUsers>,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    let kata = q.q.as_deref().unwrap_or_default().trim();
    if kata.is_empty() {
        return Ok(Json(json!({ "data": [] })).into_response());
    }
    // Escape wildcard LIKE agar pencarian harfiah.
    let escaped = kata
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    let rows = sqlx::query(
        "SELECT CAST(id AS SIGNED) AS id, name, avatar FROM users \
         WHERE id <> ? AND name LIKE ? ESCAPE '\\\\' ORDER BY name ASC, id ASC LIMIT 8",
    )
    .bind(user.user_id as i64)
    .bind(format!("%{escaped}%"))
    .fetch_all(&state.pool)
    .await
    .map_err(internal)?;

    let ids: Vec<i64> = rows.iter().filter_map(|r| r.try_get("id").ok()).collect();
    let roles = role_map(&state.pool, &ids).await?;
    let mut data = Vec::with_capacity(rows.len());
    for r in &rows {
        let id: i64 = r.try_get("id").map_err(internal)?;
        data.push(json!({
            "id": id,
            "name": r.try_get::<String, _>("name").map_err(internal)?,
            "avatar": r.try_get::<Option<String>, _>("avatar").map_err(internal)?,
            "role": roles.get(&id),
        }));
    }
    Ok(Json(json!({ "data": data })).into_response())
}

// ─── Presence: online dan terakhir terlihat ──────────────────────────────────

/// Online bila heartbeat terakhir masih dalam `PRESENCE_ONLINE_DETIK`.
/// Timestamp sedikit di masa depan (selisih jam) tetap dianggap online.
fn presence_online(
    last_seen: chrono::DateTime<chrono::Utc>,
    sekarang: chrono::DateTime<chrono::Utc>,
) -> bool {
    sekarang.signed_duration_since(last_seen).num_seconds() <= PRESENCE_ONLINE_DETIK
}

/// Satu baris daftar presence. Sengaja hanya id/nama/avatar/role/status:
/// tanpa email, telepon, NIP, atau data sensitif lain, seperti mention-users.
fn presence_entry(
    id: i64,
    name: String,
    avatar: Option<String>,
    role: Option<&String>,
    last_seen: chrono::DateTime<chrono::Utc>,
    sekarang: chrono::DateTime<chrono::Utc>,
    diri: u64,
) -> Value {
    json!({
        "id": id,
        "name": name,
        "avatar": avatar,
        "role": role,
        "last_seen_at": iso8601_utc(Some(last_seen)),
        "is_online": presence_online(last_seen, sekarang),
        "is_me": id == diri as i64,
    })
}

/// `POST /api/lounge/presence`: heartbeat pengguna login. Klien mengirimnya
/// berkala selama aplikasi arumanis terbuka (klasik dan mobile), tanpa
/// keterangan halaman/aktivitas apa pun. Penulisan dibatasi
/// `PRESENCE_TULIS_DETIK` per pengguna lewat update bersyarat, jadi
/// heartbeat yang lebih rapat tidak membebani database. Baris `users`
/// (termasuk `updated_at`) tidak disentuh.
pub async fn presence_heartbeat(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    let sql = format!(
        "INSERT INTO tbl_user_presence (user_id, last_seen_at) VALUES (?, NOW()) \
         ON DUPLICATE KEY UPDATE last_seen_at = \
         IF(last_seen_at <= NOW() - INTERVAL {PRESENCE_TULIS_DETIK} SECOND, NOW(), last_seen_at)"
    );
    sqlx::query(&sql)
        .bind(user.user_id)
        .execute(&state.pool)
        .await
        .map_err(internal)?;
    let last_seen: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("SELECT last_seen_at FROM tbl_user_presence WHERE user_id = ?")
            .bind(user.user_id)
            .fetch_optional(&state.pool)
            .await
            .map_err(internal)?;
    Ok(Json(json!({
        "data": {
            "last_seen_at": iso8601_utc(last_seen),
            "is_online": true,
        }
    }))
    .into_response())
}

/// `GET /api/lounge/presence`: pengguna yang pernah terlihat, paling baru
/// dulu sehingga yang online selalu di atas, maks `PRESENCE_MAKS` baris,
/// plus `online_count` untuk seluruh pengguna. Pengguna yang belum pernah
/// mengirim heartbeat tidak ditampilkan. Semua pengguna login dapat melihat
/// daftar ini; isinya hanya nama/avatar/role/status, tanpa data sensitif.
pub async fn presence_index(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    // Waktu dan hitungan online diambil dari jam database yang sama dengan
    // penulisan heartbeat, agar ambang online konsisten.
    let ringkas = sqlx::query(&format!(
        "SELECT NOW() AS sekarang, \
         CAST((SELECT COUNT(*) FROM tbl_user_presence \
               WHERE last_seen_at >= NOW() - INTERVAL {PRESENCE_ONLINE_DETIK} SECOND) \
              AS SIGNED) AS online_count"
    ))
    .fetch_one(&state.pool)
    .await
    .map_err(internal)?;
    let sekarang: chrono::DateTime<chrono::Utc> =
        ringkas.try_get("sekarang").map_err(internal)?;
    let online_count: i64 = ringkas.try_get("online_count").map_err(internal)?;

    let rows = sqlx::query(&format!(
        "SELECT CAST(u.id AS SIGNED) AS id, u.name, u.avatar, p.last_seen_at \
         FROM tbl_user_presence p JOIN users u ON u.id = p.user_id \
         ORDER BY p.last_seen_at DESC, u.name ASC, u.id ASC LIMIT {PRESENCE_MAKS}"
    ))
    .fetch_all(&state.pool)
    .await
    .map_err(internal)?;

    let ids: Vec<i64> = rows.iter().filter_map(|r| r.try_get("id").ok()).collect();
    let roles = role_map(&state.pool, &ids).await?;
    let mut data = Vec::with_capacity(rows.len());
    for r in &rows {
        let id: i64 = r.try_get("id").map_err(internal)?;
        data.push(presence_entry(
            id,
            r.try_get("name").map_err(internal)?,
            r.try_get("avatar").map_err(internal)?,
            roles.get(&id),
            r.try_get("last_seen_at").map_err(internal)?,
            sekarang,
            user.user_id,
        ));
    }
    Ok(Json(json!({ "data": data, "online_count": online_count })).into_response())
}

// ─── Komentar ────────────────────────────────────────────────────────────────

#[derive(Debug, serde::Deserialize)]
pub struct FilterKomentar {
    pub commentable_type: String,
    pub commentable_id: i64,
    pub page: Option<i64>,
    pub per_page: Option<i64>,
}

/// `GET /api/lounge/comment?commentable_type=&commentable_id=`: daftar komentar
/// terlihat (terlama dulu, datar dengan `parent_id`).
pub async fn comment_index(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<FilterKomentar>,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    let tipe = q.commentable_type.as_str();
    if !tipe_komentar_valid(tipe) {
        return Err(unprocessable("Tipe target tidak dikenal."));
    }
    pastikan_target_ada(&state.pool, tipe, q.commentable_id).await?;
    let per_halaman = q
        .per_page
        .unwrap_or(PER_HALAMAN_DEFAULT)
        .clamp(1, PER_HALAMAN_MAKS);
    let halaman = q.page.unwrap_or(1).max(1);

    let total: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM tbl_lounge_comment \
         WHERE commentable_type = ? AND commentable_id = ? AND deleted_at IS NULL",
    )
    .bind(tipe)
    .bind(q.commentable_id)
    .fetch_one(&state.pool)
    .await
    .map_err(internal)?;

    let rows = sqlx::query(&format!(
        "{SELECT_COMMENT} WHERE c.commentable_type = ? AND c.commentable_id = ? \
         AND c.deleted_at IS NULL ORDER BY c.created_at ASC, c.id ASC LIMIT ? OFFSET ?"
    ))
    .bind(tipe)
    .bind(q.commentable_id)
    .bind(per_halaman)
    .bind((halaman - 1) * per_halaman)
    .fetch_all(&state.pool)
    .await
    .map_err(internal)?;

    let data = comments_to_json(&state.pool, user.user_id, &rows).await?;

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
    /// Induk balasan; kosong berarti komentar tingkat 1.
    pub parent_id: Option<i64>,
    pub mention_user_ids: Option<Vec<i64>>,
}

/// URL deep-link notifikasi mention untuk komentar.
fn url_komentar(commentable_type: &str, commentable_id: i64, comment_id: i64) -> String {
    if commentable_type == TIPE_STORY {
        format!("/lounge?story={commentable_id}&comment={comment_id}")
    } else {
        format!("/lounge?comment={comment_id}")
    }
}

/// `POST /api/lounge/comment`: komentar atau balasan bersarang untuk story
/// atau pengumuman. `parent_id` harus menunjuk komentar terlihat pada target
/// yang sama persis.
pub async fn comment_store(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<MasukanKomentar>,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    let tipe = body.commentable_type.as_str();
    if !tipe_komentar_valid(tipe) {
        return Err(unprocessable("Tipe target tidak dikenal."));
    }
    let isi = teks_bersih(Some(&body.body), BODY_MAKS)
        .ok_or_else(|| unprocessable("Komentar wajib diisi."))?;
    pastikan_target_ada(&state.pool, tipe, body.commentable_id).await?;

    if let Some(parent_id) = body.parent_id {
        let induk = sqlx::query(
            "SELECT commentable_type, CAST(commentable_id AS SIGNED) AS commentable_id, deleted_at \
             FROM tbl_lounge_comment WHERE id = ?",
        )
        .bind(parent_id)
        .fetch_optional(&state.pool)
        .await
        .map_err(internal)?
        .ok_or_else(|| unprocessable("Komentar induk tidak ditemukan."))?;
        let induk_tipe: String = induk.try_get("commentable_type").map_err(internal)?;
        let induk_target: i64 = induk.try_get("commentable_id").map_err(internal)?;
        let induk_deleted: Option<chrono::DateTime<chrono::Utc>> =
            induk.try_get("deleted_at").map_err(internal)?;
        if induk_deleted.is_some() || induk_tipe != tipe || induk_target != body.commentable_id {
            return Err(unprocessable(
                "Komentar induk harus berada pada target yang sama dan belum terhapus.",
            ));
        }
    }

    let mention_ids = bersih_mention_ids(
        body.mention_user_ids.as_deref().unwrap_or_default(),
        user.user_id,
    )?;
    validasi_mention_users(&state.pool, &mention_ids).await?;

    let mut tx = state.pool.begin().await.map_err(internal)?;
    let id = sqlx::query(
        "INSERT INTO tbl_lounge_comment \
         (user_id, commentable_type, commentable_id, parent_id, body, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, NOW(), NOW())",
    )
    .bind(user.user_id as i64)
    .bind(tipe)
    .bind(body.commentable_id)
    .bind(body.parent_id)
    .bind(&isi)
    .execute(&mut *tx)
    .await
    .map_err(internal)?
    .last_insert_id() as i64;
    let ditambah = sinkron_mention(&mut tx, TIPE_COMMENT, id, user.user_id, &mention_ids).await?;
    notifikasi_mention(
        &mut tx,
        user.user_id,
        &ditambah,
        Some(&isi),
        &url_komentar(tipe, body.commentable_id, id),
    )
    .await?;
    tx.commit().await.map_err(internal)?;

    let data = comment_lengkap(&state.pool, user.user_id, id).await?;
    terbitkan_detail(
        &state,
        json!({
            "type": "comment_created",
            "target_type": tipe,
            "target_id": body.commentable_id,
            "comment_id": id,
            "parent_id": body.parent_id,
            "actor_id": user.user_id,
        }),
    )
    .await;
    Ok((StatusCode::CREATED, Json(json!({ "data": data }))).into_response())
}

/// Baris komentar untuk pemeriksaan pemilik/admin.
struct KomentarBaris {
    user_id: i64,
    commentable_type: String,
    commentable_id: i64,
    parent_id: Option<i64>,
    deleted_at: Option<chrono::DateTime<chrono::Utc>>,
}

async fn comment_baris(pool: &MySqlPool, id: i64) -> Result<KomentarBaris, ApiError> {
    let row = sqlx::query(
        "SELECT CAST(user_id AS SIGNED) AS user_id, commentable_type, \
                CAST(commentable_id AS SIGNED) AS commentable_id, \
                CAST(parent_id AS SIGNED) AS parent_id, deleted_at \
         FROM tbl_lounge_comment WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(internal)?
    .ok_or_else(ApiError::not_found)?;
    Ok(KomentarBaris {
        user_id: row.try_get("user_id").map_err(internal)?,
        commentable_type: row.try_get("commentable_type").map_err(internal)?,
        commentable_id: row.try_get("commentable_id").map_err(internal)?,
        parent_id: row.try_get("parent_id").map_err(internal)?,
        deleted_at: row.try_get("deleted_at").map_err(internal)?,
    })
}

/// Id komentar beserta seluruh balasannya (BFS lewat `parent_id`).
async fn subtree_komentar(pool: &MySqlPool, root: i64) -> Result<Vec<i64>, ApiError> {
    let mut semua = vec![root];
    let mut frontier = vec![root];
    while !frontier.is_empty() {
        let sql = format!(
            "SELECT CAST(id AS SIGNED) AS id FROM tbl_lounge_comment WHERE parent_id IN ({})",
            placeholders(frontier.len())
        );
        let mut q = sqlx::query(&sql);
        for id in &frontier {
            q = q.bind(*id);
        }
        let anak: Vec<i64> = q
            .fetch_all(pool)
            .await
            .map_err(internal)?
            .iter()
            .filter_map(|r| r.try_get("id").ok())
            .collect();
        frontier = anak
            .iter()
            .copied()
            .filter(|id| !semua.contains(id))
            .collect();
        semua.extend(frontier.iter().copied());
    }
    Ok(semua)
}

/// `PATCH /api/lounge/comment/{id}`: edit isi komentar, pemilik saja. Body JSON
/// `{body, mention_user_ids?}` dengan batas yang sama seperti create; tanpa
/// `mention_user_ids`, mention lama tidak berubah.
pub async fn comment_update(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    let baris = comment_baris(&state.pool, id).await?;
    if baris.deleted_at.is_some() {
        return Err(ApiError::not_found());
    }
    if baris.user_id != user.user_id as i64 {
        return Err(forbidden("Hanya pemilik komentar yang bisa mengedit."));
    }
    let obj = body.as_object().cloned().unwrap_or_default();
    let isi = teks_bersih(obj.get("body").and_then(|v| v.as_str()), BODY_MAKS)
        .ok_or_else(|| unprocessable("Komentar wajib diisi."))?;
    let mention_ids = match obj.get("mention_user_ids") {
        Some(Value::Array(items)) => {
            let raw: Vec<i64> = items.iter().filter_map(|v| v.as_i64()).collect();
            let ids = bersih_mention_ids(&raw, user.user_id)?;
            validasi_mention_users(&state.pool, &ids).await?;
            Some(ids)
        }
        Some(_) => return Err(unprocessable("mention_user_ids harus berupa array.")),
        None => None,
    };

    let mut tx = state.pool.begin().await.map_err(internal)?;
    sqlx::query(
        "UPDATE tbl_lounge_comment SET body = ?, edited_at = NOW(), updated_at = NOW() WHERE id = ?",
    )
    .bind(&isi)
    .bind(id)
    .execute(&mut *tx)
    .await
    .map_err(internal)?;
    if let Some(ids) = &mention_ids {
        let ditambah = sinkron_mention(&mut tx, TIPE_COMMENT, id, user.user_id, ids).await?;
        notifikasi_mention(
            &mut tx,
            user.user_id,
            &ditambah,
            Some(&isi),
            &url_komentar(&baris.commentable_type, baris.commentable_id, id),
        )
        .await?;
    }
    tx.commit().await.map_err(internal)?;

    let data = comment_lengkap(&state.pool, user.user_id, id).await?;
    terbitkan_detail(
        &state,
        json!({
            "type": "comment_edited",
            "target_type": baris.commentable_type,
            "target_id": baris.commentable_id,
            "comment_id": id,
            "parent_id": baris.parent_id,
            "actor_id": user.user_id,
        }),
    )
    .await;
    Ok(Json(json!({ "data": data })).into_response())
}

/// `DELETE /api/lounge/comment/{id}`: hapus lunak komentar beserta seluruh
/// balasannya, pemilik komentar atau admin. Bila komentar terpilih sebagai
/// jawaban resolved, tanda resolved cerita dibersihkan.
pub async fn comment_destroy(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    let baris = comment_baris(&state.pool, id).await?;
    if baris.deleted_at.is_some() {
        return Err(ApiError::not_found());
    }
    pastikan_pemilik_atau_admin(
        &state,
        user.user_id,
        baris.user_id,
        "Hanya pemilik komentar atau admin yang bisa menghapus.",
    )
    .await?;

    let subtree = subtree_komentar(&state.pool, id).await?;
    let ph = placeholders(subtree.len());
    let mut tx = state.pool.begin().await.map_err(internal)?;
    // Satu statement: seluruh subtree mendapat timestamp deleted_at yang sama,
    // sehingga restore tahu balasan mana yang ikut terhapus bersamanya.
    let sql = format!(
        "UPDATE tbl_lounge_comment SET deleted_at = NOW(), updated_at = NOW() \
         WHERE id IN ({ph}) AND deleted_at IS NULL"
    );
    let mut q = sqlx::query(&sql);
    for cid in &subtree {
        q = q.bind(*cid);
    }
    q.execute(&mut *tx).await.map_err(internal)?;
    let sql_resolved = format!(
        "UPDATE tbl_lounge_story SET resolved_comment_id = NULL, updated_at = NOW() \
         WHERE resolved_comment_id IN ({ph})"
    );
    let mut q = sqlx::query(&sql_resolved);
    for cid in &subtree {
        q = q.bind(*cid);
    }
    q.execute(&mut *tx).await.map_err(internal)?;
    tx.commit().await.map_err(internal)?;

    terbitkan_detail(
        &state,
        json!({
            "type": "comment_deleted",
            "target_type": baris.commentable_type,
            "target_id": baris.commentable_id,
            "comment_id": id,
            "parent_id": baris.parent_id,
            "actor_id": user.user_id,
        }),
    )
    .await;
    Ok(Json(json!({ "message": "Komentar dihapus." })).into_response())
}

/// `POST /api/lounge/comment/{id}/restore`: pulihkan komentar beserta balasan
/// yang ikut terhapus bersamanya, pemilik atau admin. Komentar induk yang masih
/// terhapus harus dipulihkan lebih dulu. Tidak menotifikasi mention ulang.
pub async fn comment_restore(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    let baris = comment_baris(&state.pool, id).await?;
    pastikan_pemilik_atau_admin(
        &state,
        user.user_id,
        baris.user_id,
        "Hanya pemilik komentar atau admin yang bisa memulihkan.",
    )
    .await?;
    let Some(deleted_at) = baris.deleted_at else {
        let data = comment_lengkap(&state.pool, user.user_id, id).await?;
        return Ok(
            Json(json!({ "message": "Komentar sudah aktif.", "data": data })).into_response(),
        );
    };

    // Induk yang masih terhapus menyembunyikan balasan; pulihkan induk dulu.
    let mut induk = baris.parent_id;
    while let Some(parent_id) = induk {
        let p = comment_baris(&state.pool, parent_id).await?;
        if p.deleted_at.is_some() {
            return Err(unprocessable("Pulihkan komentar induk terlebih dahulu."));
        }
        induk = p.parent_id;
    }

    let subtree = subtree_komentar(&state.pool, id).await?;
    let sql = format!(
        "UPDATE tbl_lounge_comment SET deleted_at = NULL, updated_at = NOW() \
         WHERE id IN ({}) AND deleted_at = ?",
        placeholders(subtree.len())
    );
    let mut q = sqlx::query(&sql);
    for cid in &subtree {
        q = q.bind(*cid);
    }
    q.bind(deleted_at)
        .execute(&state.pool)
        .await
        .map_err(internal)?;

    let data = comment_lengkap(&state.pool, user.user_id, id).await?;
    terbitkan_detail(
        &state,
        json!({
            "type": "comment_restored",
            "target_type": baris.commentable_type,
            "target_id": baris.commentable_id,
            "comment_id": id,
            "parent_id": baris.parent_id,
            "actor_id": user.user_id,
        }),
    )
    .await;
    Ok(Json(json!({ "message": "Komentar dipulihkan.", "data": data })).into_response())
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
        assert!(tipe_komentar_valid(TIPE_STORY));
        assert!(tipe_komentar_valid(TIPE_INFORMASI));
        assert!(!tipe_komentar_valid(TIPE_COMMENT));
        assert!(tipe_like_valid(TIPE_COMMENT));
        assert!(tipe_node_valid(TIPE_COMMENT));
        assert!(!tipe_node_valid(TIPE_INFORMASI));
        assert!(!tipe_like_valid("sembarang"));
    }

    #[test]
    fn tabel_target_sesuai_tipe() {
        assert_eq!(tabel_target(TIPE_STORY), "tbl_lounge_story");
        assert_eq!(tabel_target(TIPE_COMMENT), "tbl_lounge_comment");
        assert_eq!(tabel_target(TIPE_INFORMASI), "informasi");
    }

    #[test]
    fn reaksi_dikenali() {
        assert!(reaksi_valid("thumbs"));
        assert!(reaksi_valid("party"));
        assert!(reaksi_valid("insight"));
        assert!(!reaksi_valid("heart"));
    }

    #[test]
    fn mention_dedupe_tanpa_diri_sendiri_dan_dibatasi() {
        assert_eq!(
            bersih_mention_ids(&[2, 2, 1, 3, 0, -1], 1).unwrap(),
            vec![2, 3]
        );
        let banyak: Vec<i64> = (2..=12).collect();
        assert!(bersih_mention_ids(&banyak, 1).is_err());
        let pas: Vec<i64> = (2..=11).collect();
        assert_eq!(bersih_mention_ids(&pas, 1).unwrap().len(), 10);
    }

    #[test]
    fn mention_field_json_atau_koma() {
        assert_eq!(parse_mention_field("[1, 2, 3]"), vec![1, 2, 3]);
        assert_eq!(parse_mention_field("1,2, 3"), vec![1, 2, 3]);
        assert!(parse_mention_field("").is_empty());
        assert!(parse_mention_field("bukan-angka").is_empty());
    }

    #[test]
    fn url_komentar_deep_link_story() {
        assert_eq!(url_komentar(TIPE_STORY, 7, 9), "/lounge?story=7&comment=9");
        assert_eq!(url_komentar(TIPE_INFORMASI, 7, 9), "/lounge?comment=9");
    }

    #[test]
    fn presence_online_di_ambang_dua_menit() {
        let sekarang = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let mundur = |detik: i64| sekarang - chrono::Duration::seconds(detik);
        assert!(presence_online(mundur(0), sekarang));
        assert!(presence_online(mundur(119), sekarang));
        assert!(presence_online(mundur(120), sekarang));
        assert!(!presence_online(mundur(121), sekarang));
        assert!(!presence_online(mundur(3600), sekarang));
        // Selisih jam kecil ke masa depan tidak membuat pengguna offline.
        assert!(presence_online(mundur(-30), sekarang));
    }

    #[test]
    fn presence_entry_tanpa_field_sensitif_dan_menandai_diri() {
        let sekarang = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let entry = presence_entry(
            7,
            "Budi".to_string(),
            None,
            Some(&"operator".to_string()),
            sekarang - chrono::Duration::seconds(300),
            sekarang,
            7,
        );
        assert_eq!(entry["id"], 7);
        assert_eq!(entry["name"], "Budi");
        assert_eq!(entry["role"], "operator");
        assert_eq!(entry["is_online"], false);
        assert_eq!(entry["is_me"], true);
        assert!(entry["last_seen_at"].as_str().unwrap().ends_with("+00:00"));
        let kunci: Vec<&str> = entry
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(kunci.len(), 7, "field presence berubah: {kunci:?}");
        for sensitif in ["email", "phone", "telepon", "nip", "password"] {
            assert!(!kunci.contains(&sensitif), "field {sensitif} tidak boleh tampil");
        }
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
