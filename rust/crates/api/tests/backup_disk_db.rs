//! Penjelajah disk backup lewat router terhadap MySQL.
//!
//! ```bash
//! DATABASE_URL='mysql://root@localhost/apiamis?socket=/run/mysqld/mysqld.sock' \
//!     cargo test -p api --test backup_disk_db -- --ignored
//! ```
//!
//! Test memakai `/dev/shm` (tmpfs, ter-mount) sebagai disk backup1 dan path
//! yang tidak ada sebagai disk backup2. Berkas uji memakai awalan `uji-bd-`
//! dan dibersihkan di akhir; baris audit uji juga dihapus.

use api::{app, backup_disk::DISKS, AppState};
use axum::{
    body::Body,
    http::{header, Method, Request, StatusCode},
};
use serde_json::Value;
use shared::Config;
use sqlx::MySqlPool;
use tower::ServiceExt;

const ADMIN: &str = "uji-bd-admin@example.test";
const PLAIN: &str = "uji-bd-plain@example.test";
const ROOT: &str = "/dev/shm";

fn config() -> Config {
    Config {
        app_env: "testing".to_string(),
        app_port: 0,
        request_timeout_secs: 30,
        body_limit_bytes: 1024 * 1024,
        app_url: "http://localhost".to_string(),
    }
}

async fn send(
    pool: &MySqlPool,
    method: Method,
    uri: &str,
    token: Option<&str>,
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(t) = token {
        req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    let res = app(
        &config(),
        AppState::new(pool.clone(), "http://localhost".to_string()),
    )
    .oneshot(req.body(Body::empty()).unwrap())
    .await
    .unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (status, headers, bytes)
}

async fn make_user(pool: &MySqlPool, email: &str, admin: bool) -> u64 {
    sqlx::query("DELETE FROM users WHERE email = ?")
        .bind(email)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO users (name, email, password, created_at, updated_at) VALUES ('Uji BD', ?, 'x', NOW(), NOW())")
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
            "INSERT IGNORE INTO roles (name, guard_name, created_at, updated_at) VALUES ('admin', 'web', NOW(), NOW())",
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
        sqlx::query("INSERT IGNORE INTO model_has_roles (role_id, model_type, model_id) VALUES (?, 'App\\\\Models\\\\User', ?)")
            .bind(role)
            .bind(uid)
            .execute(pool)
            .await
            .unwrap();
    }
    uid
}

async fn cleanup(pool: &MySqlPool, id_file: &str, dir: &str) {
    let _ = std::fs::remove_file(format!("{ROOT}/{id_file}"));
    let _ = std::fs::remove_dir_all(format!("{ROOT}/{dir}"));
    for email in [ADMIN, PLAIN] {
        sqlx::query("DELETE FROM users WHERE email = ?")
            .bind(email)
            .execute(pool)
            .await
            .unwrap();
    }
    sqlx::query("DELETE FROM tbl_audit_logs WHERE auditable_type = 'App\\\\Models\\\\BackupDisk'")
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "butuh DATABASE_URL apiamis dan /dev/shm"]
async fn disk_backup_endpoints_securely_and_audit() {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL belum di-set");
    let pool = MySqlPool::connect(&url).await.unwrap();
    std::env::set_var("BACKUP_DISK1_PATH", ROOT);
    std::env::set_var("BACKUP_DISK2_PATH", "/tmp/uji-bd-tidak-ada");

    let pid = std::process::id();
    let nama_file = format!("uji-bd-{pid}-file.txt");
    let nama_dir = format!("uji-bd-{pid}-dir");
    let nama_env = format!("uji-bd-{pid}.env.rahasia");
    let nama_key = format!("uji-bd-{pid}.key");
    let isi = b"halo dari disk backup";
    std::fs::write(format!("{ROOT}/{nama_file}"), isi).unwrap();
    std::fs::create_dir_all(format!("{ROOT}/{nama_dir}")).unwrap();
    std::fs::write(format!("{ROOT}/{nama_env}"), b"RAHASIA=1").unwrap();
    std::fs::write(format!("{ROOT}/{nama_key}"), b"kunci").unwrap();
    std::os::unix::fs::symlink("/etc/passwd", format!("{ROOT}/uji-bd-{pid}-link")).unwrap();

    let admin = make_user(&pool, ADMIN, true).await;
    let plain = make_user(&pool, PLAIN, false).await;
    let token_admin = auth::login::create_token(&pool, admin, "uji-bd").await.unwrap();
    let token_plain = auth::login::create_token(&pool, plain, "uji-bd").await.unwrap();

    // 1. Tanpa login → 401.
    let (st, _, _) = send(&pool, Method::GET, "/api/backup-disks", None).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // 2. Non-admin → 403.
    let (st, _, _) = send(&pool, Method::GET, "/api/backup-disks", Some(&token_plain)).await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // 3. Admin: daftar disk.
    let (st, _, body) = send(&pool, Method::GET, "/api/backup-disks", Some(&token_admin)).await;
    assert_eq!(st, StatusCode::OK);
    let json: Value = serde_json::from_slice(&body).unwrap();
    let data = json["data"].as_array().unwrap();
    assert_eq!(data.len(), DISKS.len());
    let d1 = data.iter().find(|d| d["id"] == "backup1").unwrap();
    assert_eq!(d1["online"], true);
    assert!(d1["total_bytes"].as_u64().unwrap() > 0);
    let d2 = data.iter().find(|d| d["id"] == "backup2").unwrap();
    assert_eq!(d2["online"], false);
    assert!(d2["total_bytes"].is_null());

    // 4. Isi folder backup1: file & folder uji muncul; .env/key/symlink luar tidak.
    let (st, _, body) = send(
        &pool,
        Method::GET,
        "/api/backup-disks/backup1/entries",
        Some(&token_admin),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let json: Value = serde_json::from_slice(&body).unwrap();
    let names: Vec<String> = json["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap().to_string())
        .collect();
    assert!(names.contains(&nama_file), "{names:?}");
    assert!(names.contains(&nama_dir), "{names:?}");
    assert!(!names.iter().any(|n| n.contains(".env") || n.ends_with(".key")));
    assert!(!names.iter().any(|n| n == &format!("uji-bd-{pid}-link")));

    // 5. Disk offline: tetap 200 dengan online=false, bukan 500.
    let (st, _, body) = send(
        &pool,
        Method::GET,
        "/api/backup-disks/backup2/entries",
        Some(&token_admin),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["online"], false);
    assert_eq!(json["entries"].as_array().unwrap().len(), 0);

    // 6. Disk tidak dikenal → 404.
    let (st, _, _) = send(
        &pool,
        Method::GET,
        "/api/backup-disks/backup9/entries",
        Some(&token_admin),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // 7. Path traversal → 400.
    for bad in ["..%2Fetc", "%2Fetc%2Fpasswd", "a%2F..%2F..%2Fetc"] {
        let (st, _, _) = send(
            &pool,
            Method::GET,
            &format!("/api/backup-disks/backup1/entries?path={bad}"),
            Some(&token_admin),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "path {bad}");
    }

    // 8. Unduh: non-admin 403, tanpa login 401, sensitif 404, symlink luar 403.
    let dl = format!("/api/backup-disks/backup1/download?path={nama_file}");
    let (st, _, _) = send(&pool, Method::GET, &dl, None).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    let (st, _, _) = send(&pool, Method::GET, &dl, Some(&token_plain)).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let (st, _, _) = send(
        &pool,
        Method::GET,
        &format!("/api/backup-disks/backup1/download?path={nama_env}"),
        Some(&token_admin),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, _, _) = send(
        &pool,
        Method::GET,
        &format!("/api/backup-disks/backup1/download?path={nama_key}"),
        Some(&token_admin),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, _, _) = send(
        &pool,
        Method::GET,
        &format!("/api/backup-disks/backup1/download?path=uji-bd-{pid}-link"),
        Some(&token_admin),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // 9. Unduh file normal: streaming benar, header attachment, audit tercatat.
    let (st, headers, body) = send(&pool, Method::GET, &dl, Some(&token_admin)).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body, isi);
    let cd = headers
        .get(header::CONTENT_DISPOSITION)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(cd.contains("attachment"));
    assert!(cd.contains(&nama_file));
    assert_eq!(
        headers.get(header::CONTENT_LENGTH).unwrap().to_str().unwrap(),
        isi.len().to_string()
    );
    let audit: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM tbl_audit_logs WHERE event = 'downloaded' \
         AND auditable_type = 'App\\\\Models\\\\BackupDisk' AND user_id = ? \
         AND JSON_UNQUOTE(JSON_EXTRACT(new_values, '$.path')) = ? \
         AND CAST(JSON_EXTRACT(new_values, '$.size_bytes') AS SIGNED) = ?",
    )
    .bind(admin)
    .bind(&nama_file)
    .bind(isi.len() as i64)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(audit, 1);

    cleanup(&pool, &nama_file, &nama_dir).await;
    let _ = std::fs::remove_file(format!("{ROOT}/uji-bd-{pid}-link"));
    let _ = std::fs::remove_file(format!("{ROOT}/{nama_env}"));
    let _ = std::fs::remove_file(format!("{ROOT}/{nama_key}"));
}
