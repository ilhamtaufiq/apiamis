//! Unsync dan abaikan sub kegiatan SIPD lewat router terhadap MySQL.
//!
//! Butuh migrasi 0037 sudah dijalankan pada database uji.
//!
//! ```bash
//! DATABASE_URL=<redacted> \
//!     cargo test -p api --test sipd_sync_abaikan_db -- --include-ignored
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

const USER: &str = "uji-unsync-user@example.test";
const SUB_BL: i64 = 987_654_003;
const SUB_BL_LAIN: i64 = 987_654_004;
const TAHUN: &str = "2099";
const NAMA_PROGRAM: &str = "UJI-UNSYNC Program";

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
    token: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"));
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
         VALUES ('Uji Unsync', ?, 'x', NOW(), NOW())",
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
    auth::login::create_token(pool, uid, "uji-unsync")
        .await
        .unwrap()
}

async fn cleanup(pool: &MySqlPool) {
    sqlx::query("DELETE FROM tbl_sipd_sync_abaikan WHERE id_sub_bl IN (?, ?)")
        .bind(SUB_BL)
        .bind(SUB_BL_LAIN)
        .execute(pool)
        .await
        .unwrap();
    let ids: Vec<u64> = sqlx::query_scalar("SELECT id FROM tbl_kegiatan WHERE nama_program = ?")
        .bind(NAMA_PROGRAM)
        .fetch_all(pool)
        .await
        .unwrap();
    for id in &ids {
        sqlx::query("DELETE FROM tbl_pekerjaan WHERE kegiatan_id = ?")
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query(
            "DELETE FROM tbl_audit_logs WHERE auditable_type = 'App\\\\Models\\\\Kegiatan' AND auditable_id = ?",
        )
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    }
    sqlx::query("DELETE FROM tbl_kegiatan WHERE nama_program = ?")
        .bind(NAMA_PROGRAM)
        .execute(pool)
        .await
        .unwrap();
}

async fn buat_kegiatan(pool: &MySqlPool, sipd_id_sub_bl: i64) -> u64 {
    sqlx::query(
        "INSERT INTO tbl_kegiatan \
         (nama_program, nama_kegiatan, nama_sub_kegiatan, tahun_anggaran, sumber_dana, \
          pagu, sipd_id_sub_bl, kode_sub_giat, created_at, updated_at) \
         VALUES (?, 'Kegiatan uji unsync', 'Sub kegiatan uji unsync', ?, 'APBD', \
                 1000000, ?, '1.03.03.2.01.0022', NOW(), NOW())",
    )
    .bind(NAMA_PROGRAM)
    .bind(TAHUN)
    .bind(sipd_id_sub_bl)
    .execute(pool)
    .await
    .unwrap()
    .last_insert_id()
}

async fn jumlah_abaikan(pool: &MySqlPool, id_sub_bl: i64) -> i64 {
    sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM tbl_sipd_sync_abaikan \
         WHERE id_sub_bl = ? AND tahun_anggaran = ?",
    )
    .bind(id_sub_bl)
    .bind(TAHUN)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "butuh DATABASE_URL"]
async fn abaikan_idempoten_unsync_dan_batal() {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL belum di-set");
    let pool = sqlx::MySqlPool::connect(&url).await.unwrap();
    cleanup(&pool).await;
    let token = admin_token(&pool).await;

    // Abaikan murni, lalu panggil ulang: tetap satu baris.
    let body_abaikan = json!({
        "id_sub_bl": SUB_BL_LAIN,
        "tahun_anggaran": TAHUN,
        "kode_sub_giat": "1.03.03.2.01.0022",
        "nama_sub_kegiatan": "Sub kegiatan uji abaikan",
        "sub_bidang": "Air Minum",
    });
    let (status, body) = send(
        &pool,
        Method::POST,
        "/api/sipd-sync-abaikan",
        &token,
        Some(body_abaikan.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let abaikan_id = body["data"]["id"].as_i64().unwrap();
    let (status, body) = send(
        &pool,
        Method::POST,
        "/api/sipd-sync-abaikan",
        &token,
        Some(body_abaikan),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["id"], abaikan_id);
    assert_eq!(jumlah_abaikan(&pool, SUB_BL_LAIN).await, 1);

    // Daftar per tahun memuat baris itu.
    let (status, body) = send(
        &pool,
        Method::GET,
        &format!("/api/sipd-sync-abaikan?tahun={TAHUN}"),
        &token,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["data"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["id_sub_bl"] == SUB_BL_LAIN));

    // Unsync kegiatan yang masih punya pekerjaan: 422, tidak ada yang
    // terhapus dan tidak ada abaikan tercatat.
    let kegiatan_id = buat_kegiatan(&pool, SUB_BL).await;
    sqlx::query(
        "INSERT INTO tbl_pekerjaan (nama_paket, kegiatan_id, created_at, updated_at) \
         VALUES ('Paket uji unsync', ?, NOW(), NOW())",
    )
    .bind(kegiatan_id)
    .execute(&pool)
    .await
    .unwrap();
    let body_unsync = json!({
        "id_sub_bl": SUB_BL,
        "tahun_anggaran": TAHUN,
        "kode_sub_giat": "1.03.03.2.01.0022",
        "nama_sub_kegiatan": "Sub kegiatan uji unsync",
        "sub_bidang": "Air Minum",
        "kegiatan_id": kegiatan_id,
    });
    let (status, body) = send(
        &pool,
        Method::POST,
        "/api/sipd-sync-abaikan",
        &token,
        Some(body_unsync.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body["message"].as_str().unwrap().contains("1 pekerjaan"),
        "{body}"
    );
    assert_eq!(jumlah_abaikan(&pool, SUB_BL).await, 0);
    let kegiatan_masih_ada: i64 =
        sqlx::query_scalar("SELECT CAST(COUNT(*) AS SIGNED) FROM tbl_kegiatan WHERE id = ?")
            .bind(kegiatan_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(kegiatan_masih_ada, 1);

    // Hapus pekerjaan, unsync bersih: kegiatan hilang, abaikan tercatat,
    // audit deleted ada.
    sqlx::query("DELETE FROM tbl_pekerjaan WHERE kegiatan_id = ?")
        .bind(kegiatan_id)
        .execute(&pool)
        .await
        .unwrap();
    let (status, body) = send(
        &pool,
        Method::POST,
        "/api/sipd-sync-abaikan",
        &token,
        Some(body_unsync),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["id_sub_bl"], SUB_BL);
    assert_eq!(jumlah_abaikan(&pool, SUB_BL).await, 1);
    let kegiatan_masih_ada: i64 =
        sqlx::query_scalar("SELECT CAST(COUNT(*) AS SIGNED) FROM tbl_kegiatan WHERE id = ?")
            .bind(kegiatan_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(kegiatan_masih_ada, 0);
    let audit: Vec<String> = sqlx::query_scalar(
        "SELECT event FROM tbl_audit_logs \
         WHERE auditable_type = 'App\\\\Models\\\\Kegiatan' AND auditable_id = ? ORDER BY id",
    )
    .bind(kegiatan_id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(audit, vec!["deleted"]);

    // Unsync kegiatan yang tidak terhubung ke sub kegiatan itu: 422.
    let kegiatan_lain = buat_kegiatan(&pool, SUB_BL_LAIN).await;
    let (status, _) = send(
        &pool,
        Method::POST,
        "/api/sipd-sync-abaikan",
        &token,
        Some(json!({
            "id_sub_bl": 987_654_099,
            "tahun_anggaran": TAHUN,
            "kode_sub_giat": "9.99.99.9.99.9999",
            "nama_sub_kegiatan": "Sub kegiatan lain sama sekali",
            "kegiatan_id": kegiatan_lain,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Batal abaikan (tampilkan lagi), batal lagi 404.
    let (status, _) = send(
        &pool,
        Method::DELETE,
        &format!("/api/sipd-sync-abaikan/{abaikan_id}"),
        &token,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(jumlah_abaikan(&pool, SUB_BL_LAIN).await, 0);
    let (status, _) = send(
        &pool,
        Method::DELETE,
        &format!("/api/sipd-sync-abaikan/{abaikan_id}"),
        &token,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    cleanup(&pool).await;
}
