//! Rute penyimpanan hasil scan (`/api/scan/simpan`, `/api/scan/daftar`,
//! `/api/scan/{id}/unduh`, `DELETE /api/scan/{id}`) lewat router terhadap
//! MySQL: simpan PDF, daftar milik sendiri, unduh attachment, hapus, dan
//! penolakan untuk bukan pemilik (termasuk admin).
//!
//! Skema: database yang sudah dimigrasi penuh (`apiamis-api migrate`,
//! termasuk `0035_scan_dokumen`). Berkas disimpan di
//! `PUBLIC_STORAGE_PATH`, yang diarahkan ke direktori sementara tes.
//!
//! ```bash
//! DATABASE_URL=<redacted>
//!     CARGO_INCREMENTAL=0 cargo test -p api --test scan_simpan_db -- --include-ignored
//! ```
//!
//! Setiap tes memakai email `uji-scan-<peran>-<tes>-<pid>@example.test` dan
//! cleanup hanya menghapus baris serta berkas yang dibuat tes ini.

use api::{app, media, AppState};
use axum::{
    body::Body,
    http::{header, HeaderMap, Method, Request, StatusCode},
};
use serde_json::Value;
use shared::Config;
use sqlx::MySqlPool;
use tower::ServiceExt;

const BOUNDARY: &str = "----ujiscanboundary";
const MODEL: &str = "App\\Models\\ScanDokumen";
const USER_MODEL: &str = "App\\Models\\User";

fn config() -> Config {
    Config {
        app_env: "testing".to_string(),
        app_port: 0,
        request_timeout_secs: 30,
        body_limit_bytes: 1024 * 1024,
        app_url: "http://localhost".to_string(),
    }
}

struct Resp {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Resp {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).to_string()
    }

    fn header_str(&self, name: header::HeaderName) -> String {
        self.headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string()
    }
}

async fn dispatch(
    pool: &MySqlPool,
    method: Method,
    uri: &str,
    token: Option<&str>,
    content_type: Option<String>,
    body: Vec<u8>,
) -> Resp {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(t) = token {
        req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    if let Some(ct) = content_type {
        req = req.header(header::CONTENT_TYPE, ct);
    }
    let res = app(
        &config(),
        AppState::new(pool.clone(), "http://localhost".to_string()),
    )
    .oneshot(req.body(Body::from(body)).unwrap())
    .await
    .unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let body = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    Resp {
        status,
        headers,
        body,
    }
}

async fn send(pool: &MySqlPool, method: Method, uri: &str, token: Option<&str>) -> Resp {
    dispatch(pool, method, uri, token, None, Vec::new()).await
}

/// Body multipart simpan: field teks plus berkas `file` opsional.
fn multipart_body(fields: &[(&str, &str)], file: Option<(&str, &[u8])>) -> Vec<u8> {
    let mut body = Vec::new();
    for (name, value) in fields {
        body.extend_from_slice(
            format!(
                "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    }
    if let Some((filename, bytes)) = file {
        body.extend_from_slice(
            format!(
                "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; \
                 filename=\"{filename}\"\r\nContent-Type: application/pdf\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(bytes);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
    body
}

async fn simpan(
    pool: &MySqlPool,
    token: Option<&str>,
    fields: &[(&str, &str)],
    file: Option<(&str, &[u8])>,
) -> Resp {
    dispatch(
        pool,
        Method::POST,
        "/api/scan/simpan",
        token,
        Some(format!("multipart/form-data; boundary={BOUNDARY}")),
        multipart_body(fields, file),
    )
    .await
}

async fn connect() -> MySqlPool {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL belum di-set");
    MySqlPool::connect(&url).await.unwrap()
}

fn surel(tes: &str, peran: &str) -> String {
    format!("uji-scan-{peran}-{tes}-{}@example.test", std::process::id())
}

fn use_storage() {
    let dir = std::env::temp_dir().join(format!("uji-scan-storage-{}", std::process::id()));
    std::env::set_var("PUBLIC_STORAGE_PATH", dir);
}

/// PDF kecil yang valid; `label` membuat isinya berbeda per berkas.
fn tiny_pdf(label: &str) -> Vec<u8> {
    format!("%PDF-1.4\n% {label}\n%%EOF\n").into_bytes()
}

async fn user_token(pool: &MySqlPool, email: &str, admin: bool) -> (u64, String) {
    sqlx::query(
        "DELETE FROM model_has_roles WHERE model_id IN (SELECT id FROM users WHERE email = ?)",
    )
    .bind(email)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("DELETE FROM users WHERE email = ?")
        .bind(email)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO users (name, email, password, created_at, updated_at) \
         VALUES ('Uji Scan', ?, 'x', NOW(), NOW())",
    )
    .bind(email)
    .execute(pool)
    .await
    .unwrap();
    let uid: u64 = sqlx::query_scalar("SELECT id FROM users WHERE email = ?")
        .bind(email)
        .fetch_one(pool)
        .await
        .unwrap();
    if admin {
        sqlx::query(
            "INSERT IGNORE INTO roles (name, guard_name, created_at, updated_at) \
             VALUES ('admin', 'web', NOW(), NOW())",
        )
        .execute(pool)
        .await
        .unwrap();
        let role: u64 = sqlx::query_scalar(
            "SELECT id FROM roles WHERE name = 'admin' AND guard_name = 'web' LIMIT 1",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT IGNORE INTO model_has_roles (role_id, model_type, model_id) VALUES (?, ?, ?)",
        )
        .bind(role)
        .bind(USER_MODEL)
        .bind(uid)
        .execute(pool)
        .await
        .unwrap();
    }
    let token = auth::login::create_token(pool, uid, "uji-scan")
        .await
        .unwrap();
    (uid, token)
}

/// Hapus baris scan, media beserta berkasnya, lalu akun uji.
async fn cleanup(pool: &MySqlPool, scan_ids: &[u64], emails: &[&str]) {
    for id in scan_ids {
        let media_ids: Vec<u64> =
            sqlx::query_scalar("SELECT id FROM media WHERE model_type = ? AND model_id = ?")
                .bind(MODEL)
                .bind(id)
                .fetch_all(pool)
                .await
                .unwrap();
        for mid in media_ids {
            let _ = std::fs::remove_dir_all(media::media_dir(mid));
        }
        sqlx::query("DELETE FROM tbl_scan_dokumen WHERE id = ?")
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM media WHERE model_type = ? AND model_id = ?")
            .bind(MODEL)
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
    }
    for email in emails {
        sqlx::query(
            "DELETE FROM model_has_roles WHERE model_id IN (SELECT id FROM users WHERE email = ?)",
        )
        .bind(email)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "DELETE FROM personal_access_tokens \
             WHERE tokenable_id IN (SELECT id FROM users WHERE email = ?)",
        )
        .bind(email)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query("DELETE FROM users WHERE email = ?")
            .bind(email)
            .execute(pool)
            .await
            .unwrap();
    }
}

#[tokio::test]
#[ignore = "butuh DATABASE_URL"]
async fn simpan_daftar_unduh_hapus_milik_sendiri() {
    use_storage();
    let pool = connect().await;
    let email = surel("alur", "pemilik");
    let (_uid, token) = user_token(&pool, &email, false).await;
    let pdf = tiny_pdf("alur");

    // Tanpa login ditolak.
    let res = simpan(&pool, None, &[], Some(("scan.pdf", &pdf))).await;
    assert_eq!(res.status, StatusCode::UNAUTHORIZED, "{}", res.text());

    // Bukan PDF ditolak dari magic bytes, bukan nama berkas.
    let res = simpan(
        &pool,
        Some(&token),
        &[],
        Some(("scan.pdf", b"bukan pdf sama sekali")),
    )
    .await;
    assert_eq!(
        res.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        res.text()
    );
    assert_eq!(res.json()["kode"], "pdf_tidak_valid");

    // Simpan dengan judul dan jumlah halaman.
    let res = simpan(
        &pool,
        Some(&token),
        &[("judul", "Berita Acara.pdf"), ("jumlah_halaman", "3")],
        Some(("hasil.pdf", &pdf)),
    )
    .await;
    assert_eq!(res.status, StatusCode::CREATED, "{}", res.text());
    let dibuat = res.json();
    let id = dibuat["id"].as_u64().expect("id bilangan");
    assert_eq!(dibuat["judul"], "Berita Acara");
    assert_eq!(dibuat["jumlah_halaman"], 3);
    assert_eq!(dibuat["ukuran_bytes"], pdf.len() as u64);
    assert!(dibuat["created_at"].as_str().is_some_and(|s| !s.is_empty()));

    // Judul kosong memakai pola scan-arumanis-YYYYMMDD-HHmm.
    let res = simpan(&pool, Some(&token), &[], Some(("hasil.pdf", &pdf))).await;
    assert_eq!(res.status, StatusCode::CREATED, "{}", res.text());
    let kedua = res.json();
    let id_kedua = kedua["id"].as_u64().expect("id bilangan");
    let judul_kedua = kedua["judul"].as_str().unwrap_or_default().to_string();
    assert!(
        judul_kedua.starts_with("scan-arumanis-") && judul_kedua.len() == 27,
        "{judul_kedua}"
    );
    assert!(kedua["jumlah_halaman"].is_null());

    // Daftar: milik sendiri, terbaru dulu.
    let res = send(&pool, Method::GET, "/api/scan/daftar", Some(&token)).await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text());
    let data = res.json()["data"].as_array().cloned().unwrap_or_default();
    let ids: Vec<u64> = data.iter().filter_map(|r| r["id"].as_u64()).collect();
    assert_eq!(ids, vec![id_kedua, id], "{}", res.text());

    // Unduh: attachment bernama judul, isi persis.
    let res = send(
        &pool,
        Method::GET,
        &format!("/api/scan/{id}/unduh"),
        Some(&token),
    )
    .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text());
    assert_eq!(res.body, pdf);
    assert_eq!(
        res.header_str(header::CONTENT_DISPOSITION),
        "attachment; filename=\"Berita Acara.pdf\""
    );
    assert_eq!(res.header_str(header::CONTENT_TYPE), "application/pdf");

    // Hapus: baris dan berkas hilang, unduh sesudahnya 404.
    let media_id: Option<u64> =
        sqlx::query_scalar("SELECT media_id FROM tbl_scan_dokumen WHERE id = ?")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    let res = send(
        &pool,
        Method::DELETE,
        &format!("/api/scan/{id}"),
        Some(&token),
    )
    .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text());
    assert_eq!(res.json()["success"], true);
    let sisa: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tbl_scan_dokumen WHERE id = ?")
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(sisa, 0);
    if let Some(mid) = media_id {
        assert!(
            !media::media_dir(mid).exists(),
            "direktori berkas harus hilang"
        );
    }
    let res = send(
        &pool,
        Method::GET,
        &format!("/api/scan/{id}/unduh"),
        Some(&token),
    )
    .await;
    assert_eq!(res.status, StatusCode::NOT_FOUND, "{}", res.text());

    cleanup(&pool, &[id, id_kedua], &[&email]).await;
}

#[tokio::test]
#[ignore = "butuh DATABASE_URL"]
async fn bukan_pemilik_termasuk_admin_dibalas_404() {
    use_storage();
    let pool = connect().await;
    let email_pemilik = surel("milik", "pemilik");
    let email_lain = surel("milik", "lain");
    let email_admin = surel("milik", "admin");
    let (_uid, token) = user_token(&pool, &email_pemilik, false).await;
    let (_uid_lain, token_lain) = user_token(&pool, &email_lain, false).await;
    let (_uid_admin, token_admin) = user_token(&pool, &email_admin, true).await;
    let pdf = tiny_pdf("milik");

    let res = simpan(
        &pool,
        Some(&token),
        &[("judul", "Dokumen Pribadi")],
        Some(("hasil.pdf", &pdf)),
    )
    .await;
    assert_eq!(res.status, StatusCode::CREATED, "{}", res.text());
    let id = res.json()["id"].as_u64().expect("id bilangan");

    for (peran, token_asing) in [("user lain", &token_lain), ("admin", &token_admin)] {
        let res = send(
            &pool,
            Method::GET,
            &format!("/api/scan/{id}/unduh"),
            Some(token_asing),
        )
        .await;
        assert_eq!(res.status, StatusCode::NOT_FOUND, "{peran}: {}", res.text());

        let res = send(
            &pool,
            Method::DELETE,
            &format!("/api/scan/{id}"),
            Some(token_asing),
        )
        .await;
        assert_eq!(res.status, StatusCode::NOT_FOUND, "{peran}: {}", res.text());

        // Daftar orang lain tidak memuat dokumen ini.
        let res = send(&pool, Method::GET, "/api/scan/daftar", Some(token_asing)).await;
        assert_eq!(res.status, StatusCode::OK, "{peran}: {}", res.text());
        let data = res.json()["data"].as_array().cloned().unwrap_or_default();
        assert!(
            data.iter().all(|r| r["id"].as_u64() != Some(id)),
            "{peran}: {}",
            res.text()
        );
    }

    // Dokumen tetap utuh untuk pemilik sesudah percobaan hapus asing.
    let res = send(
        &pool,
        Method::GET,
        &format!("/api/scan/{id}/unduh"),
        Some(&token),
    )
    .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text());
    assert_eq!(res.body, pdf);

    cleanup(&pool, &[id], &[&email_pemilik, &email_lain, &email_admin]).await;
}
