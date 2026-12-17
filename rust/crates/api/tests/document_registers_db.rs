//! Register dokumen lewat router terhadap MySQL: nomor urut, validasi, dan hapus.
//!
//! ```bash
//! DATABASE_URL='mysql://root@localhost/apiamis?socket=/run/mysqld/mysqld.sock' \
//!     cargo test -p api --test document_registers_db -- --include-ignored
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

const ADMIN: &str = "uji-dreg-admin@example.test";
const CODE: &str = "UJI-DREG";
const YEAR: i64 = 2099;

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
    let res = app(&config(), AppState::new(pool.clone(), "http://localhost".to_string()))
        .oneshot(req.body(body).unwrap())
        .await
        .unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

async fn admin_token(pool: &MySqlPool) -> String {
    sqlx::query("DELETE FROM model_has_roles WHERE model_id IN (SELECT id FROM users WHERE email = ?)")
        .bind(ADMIN)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM users WHERE email = ?").bind(ADMIN).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO users (name, email, password, created_at, updated_at) VALUES ('Uji DReg', ?, 'x', NOW(), NOW())")
        .bind(ADMIN)
        .execute(pool)
        .await
        .unwrap();
    let uid: u64 = sqlx::query_scalar("SELECT id FROM users WHERE email = ?")
        .bind(ADMIN)
        .fetch_one(pool)
        .await
        .unwrap();
    sqlx::query("INSERT IGNORE INTO roles (name, guard_name, created_at, updated_at) VALUES ('admin', 'web', NOW(), NOW())")
        .execute(pool)
        .await
        .unwrap();
    let role: u64 = sqlx::query_scalar("SELECT id FROM roles WHERE name = 'admin' AND guard_name = 'web' LIMIT 1")
        .fetch_one(pool)
        .await
        .unwrap();
    sqlx::query("INSERT IGNORE INTO model_has_roles (role_id, model_type, model_id) VALUES (?, 'App\\\\Models\\\\User', ?)")
        .bind(role)
        .bind(uid)
        .execute(pool)
        .await
        .unwrap();
    auth::login::create_token(pool, uid, "uji-dreg").await.unwrap()
}

/// Bersihkan register, sequence, dan tipe uji. Tahun uji dipakai agar tidak menyentuh data lain.
async fn cleanup(pool: &MySqlPool) {
    sqlx::query("DELETE FROM surat WHERE tahun = ?").bind(YEAR).execute(pool).await.unwrap();
    sqlx::query("DELETE FROM tbl_document_registers WHERE year = ?").bind(YEAR).execute(pool).await.unwrap();
    sqlx::query("DELETE FROM tbl_document_sequences WHERE year = ? AND type = 'berita-acara'")
        .bind(YEAR)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM tbl_document_types WHERE code = ?").bind(CODE).execute(pool).await.unwrap();
}


/// Tahun deret mengikuti tahun anggaran aktif sejak tahap 3: setel TA ke
/// tahun uji dan kembalikan nilai lama sesudah tes. Jalankan tes penomoran
/// serial (`--test-threads=1`) karena TA aktif bersifat global di DB uji.
async fn set_tahun_anggaran(pool: &MySqlPool, tahun: i64) -> Option<String> {
    let lama: Option<Option<String>> = sqlx::query_scalar(
        "SELECT CAST(`value` AS CHAR) FROM app_settings WHERE `key` = 'tahun_anggaran' ORDER BY id LIMIT 1",
    )
    .fetch_optional(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO app_settings (`key`, `value`, `type`, created_at, updated_at) \
         VALUES ('tahun_anggaran', ?, 'text', NOW(), NOW()) \
         ON DUPLICATE KEY UPDATE `value` = VALUES(`value`), updated_at = NOW()",
    )
    .bind(tahun.to_string())
    .execute(pool)
    .await
    .unwrap();
    // app_settings tidak unik per key di skema lama: pastikan baris pertama
    // yang dibaca aplikasi ikut berubah.
    sqlx::query(
        "UPDATE app_settings SET `value` = ?, updated_at = NOW() \
         WHERE `key` = 'tahun_anggaran' ORDER BY id LIMIT 1",
    )
    .bind(tahun.to_string())
    .execute(pool)
    .await
    .unwrap();
    lama.flatten()
}

async fn pulihkan_tahun_anggaran(pool: &MySqlPool, lama: Option<String>) {
    match lama {
        Some(v) => {
            sqlx::query(
                "UPDATE app_settings SET `value` = ?, updated_at = NOW() \
                 WHERE `key` = 'tahun_anggaran' ORDER BY id LIMIT 1",
            )
            .bind(v)
            .execute(pool)
            .await
            .unwrap();
        }
        None => {
            sqlx::query("DELETE FROM app_settings WHERE `key` = 'tahun_anggaran'")
                .execute(pool)
                .await
                .unwrap();
        }
    }
}

#[tokio::test]
#[ignore = "butuh DATABASE_URL"]
async fn document_registers_numbering_and_crud() {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL belum di-set");
    let pool = sqlx::MySqlPool::connect(&url).await.unwrap();
    cleanup(&pool).await;
    let ta_lama = set_tahun_anggaran(&pool, YEAR).await;
    let token = admin_token(&pool).await;

    sqlx::query("INSERT INTO tbl_document_types (name, code, format_template, created_at, updated_at) VALUES ('Uji', ?, '{sequence}/{code}-UJI/{month}/{year}', NOW(), NOW())")
        .bind(CODE)
        .execute(&pool)
        .await
        .unwrap();
    let type_id: i64 = sqlx::query_scalar("SELECT CAST(id AS SIGNED) FROM tbl_document_types WHERE code = ?")
        .bind(CODE)
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO tbl_kontrak () VALUES ()").execute(&pool).await.unwrap();
    let kontrak: i64 = sqlx::query_scalar("SELECT CAST(MAX(id) AS SIGNED) FROM tbl_kontrak")
        .fetch_one(&pool)
        .await
        .unwrap();

    // Validasi: kontrak wajib.
    let (status, body) = send(&pool, Method::POST, "/api/document-registers", Some(&token), Some(json!({}))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["message"], "The kontrak id field is required.", "{body}");

    // Nomor otomatis dari urutan tahun; bulan romawi dan template tipe.
    let reg = |extra: Value| {
        let mut base = json!({ "kontrak_id": kontrak, "type_id": type_id, "tanggal": "2099-03-05", "nilai": 1500.5 });
        base.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        base
    };
    let (status, body) = send(&pool, Method::POST, "/api/document-registers", Some(&token), Some(reg(json!({})))).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["nomor"], format!("001/{CODE}-UJI/III/{YEAR}"), "{body}");
    assert_eq!(body["sequence_number"], 1);
    assert_eq!(body["year"], YEAR);
    assert_eq!(body["nilai"], 1500.5);
    assert_eq!(body["type"]["code"], CODE);
    let first = body["id"].as_i64().unwrap();

    let (status, body) = send(&pool, Method::POST, "/api/document-registers", Some(&token), Some(reg(json!({})))).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["sequence_number"], 2);
    let second = body["id"].as_i64().unwrap();

    // Sequence yang sudah dipakai: 422 dengan pesan Laravel.
    let (status, body) = send(
        &pool,
        Method::POST,
        "/api/document-registers",
        Some(&token),
        Some(reg(json!({ "sequence_number": 1 }))),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["message"], format!("Sequence nomor 1 untuk tahun {YEAR} sudah digunakan."), "{body}");

    // Nomor manual yang sudah ada: 422. Transaksi dibatalkan, urutan tidak naik.
    let (status, body) = send(
        &pool,
        Method::POST,
        "/api/document-registers",
        Some(&token),
        Some(reg(json!({ "nomor": format!("001/{CODE}-UJI/III/{YEAR}") }))),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["message"], format!("Nomor dokumen 001/{CODE}-UJI/III/{YEAR} sudah terdaftar."), "{body}");
    let last: i64 = sqlx::query_scalar("SELECT CAST(last_number AS SIGNED) FROM tbl_document_sequences WHERE year = ? AND type = 'berita-acara'")
        .bind(YEAR)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(last, 2);

    // Daftar: filter tahun dan tipe, bentuk paginator, relasi kontrak dan tipe.
    let (status, body) = send(
        &pool,
        Method::GET,
        &format!("/api/document-registers?tahun={YEAR}&type_id={type_id}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 2, "{body}");
    assert_eq!(body["per_page"], 20);
    assert_eq!(body["data"][0]["kontrak"]["id"], kontrak);
    assert_eq!(body["data"][0]["type"]["id"], type_id);

    // Ubah: nomor yang dipakai register lain ditolak; nomor baru diterima.
    let (status, body) = send(
        &pool,
        Method::PUT,
        &format!("/api/document-registers/{first}"),
        Some(&token),
        Some(json!({ "tanggal": "2099-03-05", "nomor": format!("002/{CODE}-UJI/III/{YEAR}") })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["message"], "Nomor dokumen sudah digunakan oleh registrasi lain.", "{body}");
    let (status, body) = send(
        &pool,
        Method::PUT,
        &format!("/api/document-registers/{first}"),
        Some(&token),
        Some(json!({ "tanggal": "2099-03-05", "nomor": "UJI-BARU" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["nomor"], "UJI-BARU");

    // Hapus register kedua: deret bersama hanya boleh naik, jadi counter tetap 2 dan nomor
    // urut 2 tidak dipakai ulang (sama seperti hapus surat).
    let (status, body) = send(
        &pool,
        Method::DELETE,
        &format!("/api/document-registers/{second}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({ "message": "Register deleted" }));
    let last: i64 = sqlx::query_scalar("SELECT CAST(last_number AS SIGNED) FROM tbl_document_sequences WHERE year = ? AND type = 'berita-acara'")
        .bind(YEAR)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(last, 2);

    // Sequence manual besar menaikkan counter; menghapusnya tidak memundurkan counter, dan
    // sequence manual kecil yang mengisi celah sesudahnya juga tidak memundurkannya.
    let (status, body) = send(
        &pool,
        Method::POST,
        "/api/document-registers",
        Some(&token),
        Some(reg(json!({ "sequence_number": 5 }))),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["sequence_number"], 5);
    let fifth = body["id"].as_i64().unwrap();
    let (status, _) = send(
        &pool,
        Method::DELETE,
        &format!("/api/document-registers/{fifth}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = send(
        &pool,
        Method::POST,
        "/api/document-registers",
        Some(&token),
        Some(reg(json!({ "sequence_number": 3 }))),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["sequence_number"], 3);
    let last: i64 = sqlx::query_scalar("SELECT CAST(last_number AS SIGNED) FROM tbl_document_sequences WHERE year = ? AND type = 'berita-acara'")
        .bind(YEAR)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(last, 5);

    // Counter terlanjur di belakang nomor terbit (mis. data lama sebelum deret monoton):
    // surat urutan 8 sudah terbit, counter disetel paksa ke 2 lewat SQL. Pratinjau dan generate
    // berikutnya harus melompat melewati urutan terbit tertinggi, bukan menerbitkan ulang 3..8.
    sqlx::query("INSERT INTO surat (tahun, sequence_number, type_id, nomor, tanggal, perihal, created_at, updated_at) VALUES (?, 8, ?, ?, '2099-03-05', 'Uji lantai generate', NOW(), NOW())")
        .bind(YEAR)
        .bind(type_id)
        .bind(format!("008/{CODE}-UJI/III/{YEAR}"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE tbl_document_sequences SET last_number = 2 WHERE year = ? AND type = 'berita-acara'")
        .bind(YEAR)
        .execute(&pool)
        .await
        .unwrap();
    let (status, body) = send(
        &pool,
        Method::GET,
        &format!("/api/surat/pratinjau?type_id={type_id}&tanggal=2099-03-05"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["sequence_number"], 9, "{body}");
    assert_eq!(
        body["data"]["nomor"],
        format!("009/{CODE}-UJI/III/{YEAR}"),
        "{body}"
    );

    let (status, body) = send(
        &pool,
        Method::POST,
        "/api/document-registers",
        Some(&token),
        Some(reg(json!({}))),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["sequence_number"], 9, "{body}");
    let last: i64 = sqlx::query_scalar("SELECT CAST(last_number AS SIGNED) FROM tbl_document_sequences WHERE year = ? AND type = 'berita-acara'")
        .bind(YEAR)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(last, 9);

    // Sama untuk surat: counter dimundurkan paksa lagi, generate surat melompat ke 10.
    sqlx::query("UPDATE tbl_document_sequences SET last_number = 2 WHERE year = ? AND type = 'berita-acara'")
        .bind(YEAR)
        .execute(&pool)
        .await
        .unwrap();
    let (status, body) = send(
        &pool,
        Method::POST,
        "/api/surat",
        Some(&token),
        Some(json!({ "type_id": type_id, "tanggal": "2099-03-05", "perihal": "Uji lantai generate" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["data"]["sequence_number"], 10, "{body}");
    assert_eq!(
        body["data"]["nomor"],
        format!("010/{CODE}-UJI/III/{YEAR}"),
        "{body}"
    );
    let last: i64 = sqlx::query_scalar("SELECT CAST(last_number AS SIGNED) FROM tbl_document_sequences WHERE year = ? AND type = 'berita-acara'")
        .bind(YEAR)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(last, 10);

    let (status, _) = send(&pool, Method::DELETE, &format!("/api/document-registers/{second}"), Some(&token), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    pulihkan_tahun_anggaran(&pool, ta_lama).await;
    cleanup(&pool).await;
    sqlx::query("DELETE FROM tbl_kontrak WHERE id = ?").bind(kontrak).execute(&pool).await.unwrap();
}
