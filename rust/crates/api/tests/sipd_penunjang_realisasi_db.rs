//! Realisasi penunjang SIPD lewat router terhadap MySQL.
//!
//! Butuh migrasi 0034 sudah dijalankan pada database uji.
//!
//! ```bash
//! DATABASE_URL=<redacted> \
//!     cargo test -p api --test sipd_penunjang_realisasi_db -- --include-ignored
//! ```

use api::{app, AppState};
use axum::{
    body::Body,
    http::{header, Method, Request, StatusCode},
};
use serde_json::{json, Value};
use shared::Config;
use sqlx::MySqlPool;
use tower::ServiceExt;

const USER: &str = "uji-penunjang-user@example.test";
const SUB_BL: i64 = 987_654_002;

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
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(t) = token {
        req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    let body = match body {
        None => Body::empty(),
        Some(v) => {
            req = req.header(header::CONTENT_TYPE, "application/json");
            Body::from(v.to_string())
        }
    };
    let res = app(
        &config(),
        AppState::new(pool.clone(), "http://localhost".to_string()),
    )
    .oneshot(req.body(body).unwrap())
    .await
    .unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// User uji admin dan tokennya. Dibuat ulang setiap tes.
async fn admin_token(pool: &MySqlPool) -> String {
    sqlx::query(
        "DELETE FROM model_has_roles WHERE model_id IN (SELECT id FROM users WHERE email = ?)",
    )
    .bind(USER)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("DELETE FROM users WHERE email = ?")
        .bind(USER)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO users (name, email, password, created_at, updated_at) \
         VALUES ('Uji Penunjang', ?, 'x', NOW(), NOW())",
    )
    .bind(USER)
    .execute(pool)
    .await
    .unwrap();
    let uid: u64 = sqlx::query_scalar("SELECT id FROM users WHERE email = ?")
        .bind(USER)
        .fetch_one(pool)
        .await
        .unwrap();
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
        "INSERT IGNORE INTO model_has_roles (role_id, model_type, model_id) \
         VALUES (?, 'App\\\\Models\\\\User', ?)",
    )
    .bind(role)
    .bind(uid)
    .execute(pool)
    .await
    .unwrap();
    auth::login::create_token(pool, uid, "uji-penunjang")
        .await
        .unwrap()
}

async fn cleanup(pool: &MySqlPool) {
    sqlx::query("DELETE FROM tbl_sipd_penunjang_realisasi WHERE id_sub_bl = ?")
        .bind(SUB_BL)
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "butuh DATABASE_URL"]
async fn realisasi_penunjang_crud_dan_ringkasan() {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL belum di-set");
    let pool = sqlx::MySqlPool::connect(&url).await.unwrap();
    cleanup(&pool).await;
    let token = admin_token(&pool).await;

    // Tanpa id_sub_bl: 422.
    let (status, _) = send(
        &pool,
        Method::GET,
        "/api/sipd-penunjang-realisasi",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Nominal pecahan ditolak 422.
    let (status, body) = send(
        &pool,
        Method::POST,
        "/api/sipd-penunjang-realisasi",
        Some(&token),
        Some(json!({
            "id_sub_bl": SUB_BL, "id_rinci_sub_bl": 5, "tanggal": "2026-12-23",
            "nominal": 1.5, "keterangan": "Makan rapat"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // Tambah dua entri pada baris yang sama.
    let mut id_pertama = 0;
    for (tanggal, nominal) in [("2026-12-01", 400_000), ("2026-12-10", 250_000)] {
        let (status, body) = send(
            &pool,
            Method::POST,
            "/api/sipd-penunjang-realisasi",
            Some(&token),
            Some(json!({
                "id_sub_bl": SUB_BL, "id_rinci_sub_bl": 5, "tanggal": tanggal,
                "nominal": nominal, "keterangan": "Makan rapat",
                "nomor_bukti": "SP2D/001",
                "snapshot_kode_akun": "5.1.02.01.01.0052",
                "snapshot_nama_akun": "Belanja Makanan dan Minuman Rapat",
                "snapshot_uraian": "Rapat koordinasi",
                "snapshot_pagu": 1_000_000
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["data"]["created_by_nama"], "Uji Penunjang");
        if id_pertama == 0 {
            id_pertama = body["data"]["id"].as_i64().unwrap();
        }
    }

    // Daftar per sub kegiatan urut tanggal.
    let (status, body) = send(
        &pool,
        Method::GET,
        &format!("/api/sipd-penunjang-realisasi?id_sub_bl={SUB_BL}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"].as_array().unwrap().len(), 2);
    assert_eq!(body["data"][0]["tanggal"], "2026-12-01");

    // Ringkasan lintas sub kegiatan memuat agregat baris ini.
    let (status, body) = send(
        &pool,
        Method::GET,
        "/api/sipd-penunjang-realisasi/ringkasan",
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let agregat = body["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id_sub_bl"] == SUB_BL && r["id_rinci_sub_bl"] == 5)
        .expect("agregat baris uji ada");
    assert_eq!(agregat["total_nominal"], 650_000);
    assert_eq!(agregat["jumlah_entri"], 2);
    assert_eq!(agregat["tanggal_terakhir"], "2026-12-10");

    // Ubah entri pertama; snapshot tetap.
    let (status, body) = send(
        &pool,
        Method::PUT,
        &format!("/api/sipd-penunjang-realisasi/{id_pertama}"),
        Some(&token),
        Some(json!({
            "tanggal": "2026-12-02", "nominal": 450_000,
            "keterangan": "Makan rapat (koreksi)", "nomor_bukti": null
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["nominal"], 450_000);
    assert_eq!(body["data"]["snapshot_pagu"], 1_000_000);

    // Hapus entri pertama, hapus lagi 404.
    let (status, _) = send(
        &pool,
        Method::DELETE,
        &format!("/api/sipd-penunjang-realisasi/{id_pertama}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send(
        &pool,
        Method::DELETE,
        &format!("/api/sipd-penunjang-realisasi/{id_pertama}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    cleanup(&pool).await;
}
