//! `/api/backup-disks`: penjelajah read-only disk backup (backup1/backup2).
//!
//! Semua endpoint hanya admin (handler memanggil `require_auth` lalu
//! `require_admin`; middleware route permission juga menolak non-admin lewat
//! `ADMIN_ONLY_ROUTES`). Tidak ada endpoint tulis.
//!
//! Path disk dibaca dari env `BACKUP_DISK1_PATH` dan `BACKUP_DISK2_PATH`
//! (default `/mnt/backup1` dan `/mnt/backup2`). Path tidak ada/tidak
//! ter-mount berarti disk offline, bukan error 500.
//!
//! Keamanan: path relatif divalidasi ketat, canonicalize harus tetap di dalam
//! root disk, symlink yang keluar root diabaikan, dan file sensitif (dotfile,
//! `.env*`, `*.key`, `*.pem`, `id_rsa*`, `credentials*`) tidak pernah
//! ditampilkan maupun bisa diunduh.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use axum::{
    body::Body,
    extract::{Path as UrlPath, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use chrono::{DateTime, Utc};
use futures_util::stream::try_unfold;
use serde_json::{json, Map, Value};
use shared::ApiError;
use tokio::io::AsyncReadExt;

use crate::{audit, format::iso8601_utc, media::internal, notifications::require_admin, require_auth, AppState};

const DISK_MODEL: &str = "App\\Models\\BackupDisk";
const CHUNK: usize = 64 * 1024;
const DEFAULT_PER_PAGE: usize = 100;
const MAX_PER_PAGE: usize = 200;

/// Daftar id disk yang dikenal.
pub const DISKS: &[&str] = &["backup1", "backup2"];

fn bad_path(message: &str) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, message)
}

fn not_found(message: &str) -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, message)
}

fn forbidden(message: &str) -> ApiError {
    ApiError::new(StatusCode::FORBIDDEN, message)
}

/// Path root disk dari env; id tidak dikenal → 404.
pub fn disk_root(disk: &str) -> Result<PathBuf, ApiError> {
    let (var, default) = match disk {
        "backup1" => ("BACKUP_DISK1_PATH", "/mnt/backup1"),
        "backup2" => ("BACKUP_DISK2_PATH", "/mnt/backup2"),
        _ => return Err(not_found("Disk tidak dikenal.")),
    };
    let value = std::env::var(var).ok().filter(|v| !v.trim().is_empty());
    Ok(PathBuf::from(value.unwrap_or_else(|| default.to_string())))
}

/// Validasi path relatif: tidak boleh kosong-komponen, absolut, `..`, `.`,
/// backslash, atau NUL. Mengembalikan bentuk ternormalisasi (tanpa slash awal/akhir).
pub fn validate_relative(input: &str) -> Result<String, ApiError> {
    let raw = input.trim();
    if raw.is_empty() {
        return Ok(String::new());
    }
    if raw.starts_with('/') || raw.contains('\0') || raw.contains('\\') {
        return Err(bad_path("Path tidak valid."));
    }
    let mut parts = Vec::new();
    for part in raw.split('/') {
        if part.is_empty() || part == "." || part == ".." || part.contains('\0') {
            return Err(bad_path("Path tidak valid."));
        }
        parts.push(part);
    }
    Ok(parts.join("/"))
}

/// Nama file/folder sensitif yang tidak boleh terlihat atau diunduh.
pub fn is_sensitive_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    // Semua dotfile (termasuk .env dan variannya .env.*).
    if lower.starts_with('.') {
        return true;
    }
    if lower.ends_with(".key") || lower.ends_with(".pem") {
        return true;
    }
    if lower.starts_with("id_rsa")
        || lower.starts_with("id_dsa")
        || lower.starts_with("id_ecdsa")
        || lower.starts_with("id_ed25519")
    {
        return true;
    }
    if lower.contains("credentials") || lower.contains(".env") || lower == "env" {
        return true;
    }
    false
}

/// True bila salah satu segmen path sensitif.
pub fn is_sensitive_path(rel: &str) -> bool {
    rel.split('/').filter(|s| !s.is_empty()).any(is_sensitive_name)
}

fn unescape_mount_field(field: &str) -> String {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            let oct = &field[i + 1..i + 4];
            if let Ok(v) = u8::from_str_radix(oct, 8) {
                out.push(v);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

/// True bila path adalah mount point (ada di `/proc/self/mountinfo`).
pub fn is_mount_point(path: &Path) -> bool {
    let Ok(canon) = std::fs::canonicalize(path) else {
        return false;
    };
    let target = canon.to_string_lossy().to_string();
    let Ok(content) = std::fs::read_to_string("/proc/self/mountinfo") else {
        return false;
    };
    content.lines().any(|line| {
        let mut it = line.split_whitespace();
        // id parent major:minor root mountpoint ...
        it.nth(4)
            .map(|mp| unescape_mount_field(mp) == target)
            .unwrap_or(false)
    })
}

/// Kapasitas disk: (total, terpakai, bebas) dalam byte.
pub fn statvfs_bytes(path: &Path) -> Option<(u64, u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c.as_ptr(), &mut st) };
    if rc != 0 {
        return None;
    }
    let frsize = if st.f_frsize > 0 {
        st.f_frsize as u64
    } else {
        st.f_bsize as u64
    };
    let total = st.f_blocks as u64 * frsize;
    let free = st.f_bfree as u64 * frsize;
    let avail = st.f_bavail as u64 * frsize;
    let used = total.saturating_sub(free);
    Some((total, used, avail))
}

/// Status disk untuk endpoint daftar disk.
pub async fn disk_status(id: &str) -> Result<Value, ApiError> {
    let root = disk_root(id)?;
    let tidur = tokio::task::spawn_blocking(move || {
        let ok_dir = std::fs::metadata(&root).map(|m| m.is_dir()).unwrap_or(false);
        if !ok_dir || !is_mount_point(&root) {
            return None;
        }
        statvfs_bytes(&root)
    })
    .await
    .map_err(internal)?;
    Ok(match tidur {
        Some((total, used, free)) => json!({
            "id": id,
            "label": id,
            "online": true,
            "total_bytes": total,
            "used_bytes": used,
            "free_bytes": free,
        }),
        None => json!({
            "id": id,
            "label": id,
            "online": false,
            "total_bytes": Value::Null,
            "used_bytes": Value::Null,
            "free_bytes": Value::Null,
        }),
    })
}

async fn disk_online(root: &Path) -> bool {
    let root = root.to_path_buf();
    tokio::task::spawn_blocking(move || {
        std::fs::metadata(&root).map(|m| m.is_dir()).unwrap_or(false) && is_mount_point(&root)
    })
    .await
    .unwrap_or(false)
}

/// Pastikan target canonical berada di dalam root canonical.
fn inside_root(root: &Path, target: &Path) -> bool {
    target.starts_with(root)
}

/// Resolve root + path relatif ke canonical path yang aman.
pub async fn resolve_canonical(root: &Path, rel: &str) -> Result<(PathBuf, PathBuf), ApiError> {
    let root_canon = tokio::fs::canonicalize(root)
        .await
        .map_err(|_| not_found("Disk tidak tersedia."))?;
    let joined = if rel.is_empty() {
        root_canon.clone()
    } else {
        root_canon.join(rel)
    };
    let target = tokio::fs::canonicalize(&joined).await.map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => not_found("Berkas atau folder tidak ditemukan."),
        std::io::ErrorKind::PermissionDenied => forbidden("Akses ditolak."),
        _ => not_found("Berkas atau folder tidak ditemukan."),
    })?;
    if !inside_root(&root_canon, &target) {
        return Err(forbidden("Akses ditolak."));
    }
    Ok((root_canon, target))
}

fn kind_order(kind: &str) -> u8 {
    if kind == "folder" {
        0
    } else {
        1
    }
}

struct ListParams {
    search: Option<String>,
    sort: String,
    desc: bool,
    page: usize,
    per_page: usize,
}

impl ListParams {
    fn from_query(q: &HashMap<String, String>) -> Self {
        let search = q
            .get("q")
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty());
        let sort = match q.get("sort").map(|s| s.as_str()) {
            Some("size") => "size".to_string(),
            Some("modified") => "modified".to_string(),
            _ => "name".to_string(),
        };
        let desc = q.get("order").map(|s| s.eq_ignore_ascii_case("desc")).unwrap_or(false);
        let page = q
            .get("page")
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|v| *v >= 1)
            .unwrap_or(1);
        let per_page = q
            .get("per_page")
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|v| *v >= 1)
            .unwrap_or(DEFAULT_PER_PAGE)
            .min(MAX_PER_PAGE);
        Self {
            search,
            sort,
            desc,
            page,
            per_page,
        }
    }
}

struct EntryItem {
    name: String,
    kind: &'static str,
    size: Option<u64>,
    modified: Option<DateTime<Utc>>,
}

/// Daftar entri folder (pure helper agar mudah diuji tanpa router).
pub async fn list_dir(
    root: &Path,
    rel: &str,
    params: &HashMap<String, String>,
) -> Result<(Vec<Value>, usize, usize, usize, usize), ApiError> {
    if is_sensitive_path(rel) {
        return Err(not_found("Folder tidak ditemukan."));
    }
    let (root_canon, target) = resolve_canonical(root, rel).await?;
    let meta = tokio::fs::metadata(&target)
        .await
        .map_err(|_| not_found("Folder tidak ditemukan."))?;
    if !meta.is_dir() {
        return Err(not_found("Folder tidak ditemukan."));
    }
    let p = ListParams::from_query(params);

    let mut rd = tokio::fs::read_dir(&target)
        .await
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::PermissionDenied => forbidden("Akses ditolak."),
            _ => not_found("Folder tidak ditemukan."),
        })?;
    let mut items: Vec<EntryItem> = Vec::new();
    while let Some(entry) = rd.next_entry().await.map_err(internal)? {
        let name = entry.file_name().to_string_lossy().to_string();
        if is_sensitive_name(&name) {
            continue;
        }
        let path = entry.path();
        let ft = match entry.file_type().await {
            Ok(t) => t,
            Err(_) => continue,
        };
        let meta = if ft.is_symlink() {
            // Symlink hanya boleh menunjuk di dalam root; selain itu diabaikan.
            let Ok(canon) = tokio::fs::canonicalize(&path).await else {
                continue;
            };
            if !inside_root(&root_canon, &canon) {
                continue;
            }
            match tokio::fs::metadata(&canon).await {
                Ok(m) => m,
                Err(_) => continue,
            }
        } else {
            match entry.metadata().await {
                Ok(m) => m,
                Err(_) => continue,
            }
        };
        let (kind, size) = if meta.is_dir() {
            ("folder", None)
        } else if meta.is_file() {
            ("file", Some(meta.len()))
        } else {
            continue;
        };
        if let Some(ref q) = p.search {
            if !name.to_lowercase().contains(q) {
                continue;
            }
        }
        let modified = meta.modified().ok().map(|t| -> DateTime<Utc> { t.into() });
        items.push(EntryItem {
            name,
            kind,
            size,
            modified,
        });
    }

    items.sort_by(|a, b| {
        let ord_kind = kind_order(a.kind).cmp(&kind_order(b.kind));
        if ord_kind != std::cmp::Ordering::Equal {
            return ord_kind;
        }
        let ord = match p.sort.as_str() {
            "size" => a
                .size
                .unwrap_or(0)
                .cmp(&b.size.unwrap_or(0))
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())),
            "modified" => a
                .modified
                .cmp(&b.modified)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())),
            _ => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
        };
        if p.desc {
            ord.reverse()
        } else {
            ord
        }
    });

    let total = items.len();
    let per_page = p.per_page;
    let page = p.page.min(((total + per_page - 1) / per_page).max(1));
    let start = (page - 1).saturating_mul(per_page).min(total);
    let end = (start + per_page).min(total);
    let page_items = &items[start..end];

    let json_items: Vec<Value> = page_items
        .iter()
        .map(|it| {
            json!({
                "name": it.name,
                "kind": it.kind,
                "size": it.size,
                "modified_at": iso8601_utc(it.modified),
            })
        })
        .collect();
    let total_pages = ((total + per_page - 1) / per_page).max(1);
    Ok((json_items, total, page, per_page, total_pages))
}

fn attachment_header(name: &str) -> String {
    let safe: String = name
        .chars()
        .filter(|c| !c.is_control() && *c != '"' && *c != '\\')
        .collect();
    let mut encoded = String::new();
    for b in name.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            encoded.push(*b as char);
        } else {
            encoded.push_str(&format!("%{:02X}", b));
        }
    }
    let value = format!(
        "attachment; filename=\"{}\"; filename*=UTF-8''{}",
        if safe.is_empty() { "download" } else { &safe },
        encoded
    );
    if value.bytes().all(|b| b >= 0x20 && b < 0x7f) {
        value
    } else {
        "attachment".to_string()
    }
}

/// Audit unduhan backup disk (dipanggil sebelum streaming).
async fn catat_audit_unduh(
    state: &AppState,
    headers: &HeaderMap,
    actor: u64,
    disk: &str,
    rel: &str,
    size: u64,
) -> Result<(), ApiError> {
    let mut tx = state.pool.begin().await.map_err(internal)?;
    let mut map = Map::new();
    map.insert("disk".to_string(), json!(disk));
    map.insert("path".to_string(), json!(rel));
    map.insert("size_bytes".to_string(), json!(size));
    map.insert("downloaded_at".to_string(), json!(Utc::now().to_rfc3339()));
    let url = format!("{}/api/backup-disks/{disk}/download", state.app_url.trim_end_matches('/'));
    audit::write(
        &mut tx,
        audit::Entry {
            actor,
            event: "downloaded",
            auditable_type: DISK_MODEL,
            auditable_id: 0,
            old: None,
            new: Some(map),
            url: &url,
        },
        headers,
    )
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    Ok(())
}

/// GET /api/backup-disks — daftar dua disk dengan status dan kapasitas.
pub async fn index(State(state): State<AppState>, headers: HeaderMap) -> Result<Json<Value>, ApiError> {
    let user = require_auth(&state, &headers).await?;
    require_admin(&state.pool, user.user_id).await?;
    let mut data = Vec::new();
    for id in DISKS {
        data.push(disk_status(id).await?);
    }
    Ok(Json(json!({ "data": data })))
}

/// GET /api/backup-disks/{disk}/entries?path=...&page=&per_page=&q=&sort=&order=
pub async fn entries(
    State(state): State<AppState>,
    headers: HeaderMap,
    UrlPath(disk): UrlPath<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let user = require_auth(&state, &headers).await?;
    require_admin(&state.pool, user.user_id).await?;
    let root = disk_root(&disk)?;
    let raw_path = query.get("path").cloned().unwrap_or_default();
    let rel = validate_relative(&raw_path)?;

    if !disk_online(&root).await {
        return Ok(Json(json!({
            "disk": disk,
            "path": rel,
            "online": false,
            "entries": [],
            "pagination": { "page": 1, "per_page": DEFAULT_PER_PAGE, "total": 0, "total_pages": 1 },
        })));
    }

    let (items, total, page, per_page, total_pages) = list_dir(&root, &rel, &query).await?;
    Ok(Json(json!({
        "disk": disk,
        "path": rel,
        "online": true,
        "entries": items,
        "pagination": {
            "page": page,
            "per_page": per_page,
            "total": total,
            "total_pages": total_pages,
        },
    })))
}

/// GET /api/backup-disks/{disk}/download?path=...
pub async fn download(
    State(state): State<AppState>,
    headers: HeaderMap,
    UrlPath(disk): UrlPath<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    require_admin(&state.pool, user.user_id).await?;
    let root = disk_root(&disk)?;
    let raw_path = query.get("path").cloned().unwrap_or_default();
    let rel = validate_relative(&raw_path)?;
    if rel.is_empty() {
        return Err(bad_path("Path wajib diisi."));
    }
    if is_sensitive_path(&rel) {
        return Err(not_found("Berkas tidak ditemukan."));
    }
    if !disk_online(&root).await {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("Disk {disk} sedang offline."),
        ));
    }
    let (_, target) = resolve_canonical(&root, &rel).await?;
    let meta = tokio::fs::metadata(&target).await.map_err(|_| not_found("Berkas tidak ditemukan."))?;
    if !meta.is_file() {
        return Err(not_found("Berkas tidak ditemukan."));
    }
    let name = target
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "download".to_string());

    catat_audit_unduh(&state, &headers, user.user_id, &disk, &rel, meta.len()).await?;

    let file = tokio::fs::File::open(&target).await.map_err(internal)?;
    let stream = try_unfold(file, |mut f| async move {
        let mut buf = vec![0u8; CHUNK];
        let n = f.read(&mut buf).await?;
        if n == 0 {
            return Ok::<_, std::io::Error>(None);
        }
        buf.truncate(n);
        Ok(Some((axum::body::Bytes::from(buf), f)))
    });
    Ok((
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_string()),
            (header::CONTENT_DISPOSITION, attachment_header(&name)),
            (header::CONTENT_LENGTH, meta.len().to_string()),
            (
                header::HeaderName::from_static("x-accel-buffering"),
                "no".to_string(),
            ),
            (header::CACHE_CONTROL, "no-store, private".to_string()),
        ],
        Body::from_stream(stream),
    )
        .into_response())
}

// ---------------------------------------------------------------------------
// Tes
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("uji-backup-disk-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn validate_relative_rejects_traversal_and_absolute() {
        for bad in ["..", "../etc/passwd", "/etc/passwd", "a/../../b", "a/./b", "a//b", "a\\b", "a\0b"] {
            assert!(validate_relative(bad).is_err(), "harus ditolak: {bad:?}");
        }
        assert_eq!(validate_relative("").unwrap(), "");
        assert_eq!(validate_relative("folder/sub").unwrap(), "folder/sub");
        assert_eq!(validate_relative("file.txt").unwrap(), "file.txt");
    }

    #[test]
    fn sensitive_names_are_blocked() {
        for name in [
            ".env",
            ".env.local",
            ".env.production",
            ".gitignore",
            "secret.key",
            "cert.pem",
            "id_rsa",
            "id_rsa.pub",
            "credentials.json",
            "aws_credentials.txt",
            "env",
        ] {
            assert!(is_sensitive_name(name), "harus sensitif: {name}");
        }
        for name in ["laporan.tar.gz", "backup-2026-01-01.zip", "foto.jpg", "README.md"] {
            assert!(!is_sensitive_name(name), "bukan sensitif: {name}");
        }
        assert!(is_sensitive_path("sub/.env"));
        assert!(is_sensitive_path(".ssh/id_rsa"));
        assert!(!is_sensitive_path("sub/laporan.pdf"));
    }

    #[test]
    fn attachment_header_is_safe_and_encodes_name() {
        let s = attachment_header("laporan \"2026\".pdf");
        assert!(s.starts_with("attachment; filename=\""));
        assert!(s.contains("filename*=UTF-8''"));
        assert!(!s.contains('\n'));
    }

    #[test]
    fn statvfs_reports_capacity() {
        let dir = tmp("statvfs");
        let (total, used, free) = statvfs_bytes(&dir).expect("statvfs");
        assert!(total > 0);
        assert!(used <= total);
        assert!(free <= total);
    }

    #[tokio::test]
    async fn listing_hides_sensitive_entries_and_outside_symlink() {
        let root = tmp("listing");
        let outside = tmp("outside");
        std::fs::create_dir_all(root.join("Sub")).unwrap();
        std::fs::write(root.join("b.txt"), b"halo").unwrap();
        std::fs::write(root.join("a.txt"), b"halo!").unwrap();
        std::fs::write(root.join(".env"), b"RAHASIA=1").unwrap();
        std::fs::write(root.join("secret.key"), b"x").unwrap();
        std::fs::write(outside.join("rahasia.txt"), b"jangan dibaca").unwrap();
        symlink(outside.join("rahasia.txt"), root.join("tautan-luar.txt")).unwrap();

        // root temp bukan mount point, jadi pakai helper list_dir langsung.
        let (items, total, page, per_page, total_pages) =
            list_dir(&root, "", &HashMap::new()).await.unwrap();
        assert_eq!(total, 3, "2 file + 1 folder; dotfile/key/symlink luar tidak muncul");
        assert_eq!(page, 1);
        assert_eq!(per_page, DEFAULT_PER_PAGE);
        assert_eq!(total_pages, 1);
        let names: Vec<&str> = items.iter().map(|v| v["name"].as_str().unwrap()).collect();
        assert_eq!(names, vec!["Sub", "a.txt", "b.txt"]);
        assert_eq!(items[0]["kind"], "folder");

        // Cari & urut.
        let mut q = HashMap::new();
        q.insert("q".to_string(), "b.txt".to_string());
        let (items, total, ..) = list_dir(&root, "", &q).await.unwrap();
        assert_eq!(total, 1);
        assert_eq!(items[0]["name"], "b.txt");

        // Subfolder masuk.
        std::fs::write(root.join("Sub/c.txt"), b"1").unwrap();
        let (items, total, ..) = list_dir(&root, "Sub", &HashMap::new()).await.unwrap();
        assert_eq!(total, 1);
        assert_eq!(items[0]["name"], "c.txt");

        // Traversal ke folder di luar ditolak.
        assert!(list_dir(&root, "..", &HashMap::new()).await.is_err());
    }

    #[tokio::test]
    async fn symlink_outside_root_cannot_be_resolved_for_download() {
        let root = tmp("symlink-root");
        let outside = tmp("symlink-outside");
        std::fs::write(outside.join("rahasia.txt"), b"jangan dibaca").unwrap();
        symlink(outside.join("rahasia.txt"), root.join("link.txt")).unwrap();
        let err = resolve_canonical(&root, "link.txt").await.unwrap_err();
        assert_eq!(err.status, StatusCode::FORBIDDEN);

        // Symlink di dalam root tetap boleh.
        std::fs::write(root.join("asli.txt"), b"ok").unwrap();
        symlink(root.join("asli.txt"), root.join("link-dalam.txt")).unwrap();
        let (_, target) = resolve_canonical(&root, "link-dalam.txt").await.unwrap();
        assert!(target.ends_with("asli.txt"));
    }

    #[tokio::test]
    async fn sensitive_file_cannot_be_opened_even_directly() {
        let root = tmp("sensitive-root");
        std::fs::write(root.join(".env"), b"SECRET=1").unwrap();
        std::fs::write(root.join("id_rsa"), b"-----BEGIN").unwrap();
        for rel in [".env", "id_rsa"] {
            assert!(is_sensitive_path(rel));
            let err = list_dir(&root, rel, &HashMap::new()).await.unwrap_err();
            assert_eq!(err.status, StatusCode::NOT_FOUND);
        }
        let (_, total, ..) = list_dir(&root, "", &HashMap::new()).await.unwrap();
        assert_eq!(total, 0);
    }
}
