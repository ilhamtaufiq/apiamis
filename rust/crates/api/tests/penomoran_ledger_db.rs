//! Ledger penomoran satu pintu tahap 1 terhadap MySQL: backfill idempoten
//! (duplikat lama menjadi perlu_cek, nomor kontrak lama menjadi legacy,
//! data lama tidak diubah), dual-write surat/register, dan batal admin.
//!
//! ```bash
//! DATABASE_URL=<redacted>
//!     cargo test -p api --test penomoran_ledger_db -- --include-ignored
//! ```
//!
//! Prasyarat: migrasi sudah dijalankan (tabel ledger ada). Tes menjalankan
//! ulang SQL migrasi 0027 untuk membuktikan backfill idempoten.

use api::{app, AppState};
use axum::{
    body::Body,
    http::{header, Method, Request, StatusCode},
};
use serde_json::{json, Value};
use shared::Config;
use sqlx::MySqlPool;
use tower::ServiceExt;

const ADMIN: &str = "uji-ledger-admin@example.test";
const CODE: &str = "UJI-LEDGER";
const YEAR: i64 = 2098;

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

async fn admin_token(pool: &MySqlPool) -> String {
    sqlx::query(
        "DELETE FROM model_has_roles WHERE model_id IN (SELECT id FROM users WHERE email = ?)",
    )
    .bind(ADMIN)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("DELETE FROM users WHERE email = ?")
        .bind(ADMIN)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO users (name, email, password, created_at, updated_at) VALUES ('Uji Ledger', ?, 'x', NOW(), NOW())")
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
    auth::login::create_token(pool, uid, "uji-ledger")
        .await
        .unwrap()
}

/// Bersihkan data uji tahun 2098 saja, termasuk baris ledger tahun itu.
async fn cleanup(pool: &MySqlPool) {
    for sql in [
        "DELETE FROM tbl_penomoran_ledger WHERE tahun_anggaran = ?",
        "DELETE FROM surat WHERE tahun = ?",
        "DELETE FROM tbl_document_registers WHERE year = ?",
        "DELETE FROM tbl_document_sequences WHERE year = ? AND type = 'berita-acara'",
    ] {
        sqlx::query(sql).bind(YEAR).execute(pool).await.unwrap();
    }
    sqlx::query("DELETE FROM tbl_kontrak_addendums WHERE nomor_addendum LIKE 'UJI-ADD/%'")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM tbl_kontrak WHERE spk LIKE 'UJI-KTR/%' OR sppbj LIKE 'UJI-KTR/%' OR spmk LIKE 'UJI-KTR/%'")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM tbl_document_types WHERE code = ?")
        .bind(CODE)
        .execute(pool)
        .await
        .unwrap();
}

async fn jalankan_migrasi_0027(pool: &MySqlPool) {
    let sql = include_str!("../../../migrations/0027_penomoran_ledger.sql");
    for stmt in api::migrate::split_statements(sql) {
        sqlx::query(&stmt).execute(pool).await.unwrap();
    }
}

async fn hitung(pool: &MySqlPool, sql: &str) -> i64 {
    sqlx::query_scalar(sql)
        .bind(YEAR)
        .fetch_one(pool)
        .await
        .unwrap()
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
async fn ledger_backfill_dual_write_dan_batal() {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL belum di-set");
    let pool = sqlx::MySqlPool::connect(&url).await.unwrap();
    cleanup(&pool).await;
    let ta_lama = set_tahun_anggaran(&pool, YEAR).await;
    let token = admin_token(&pool).await;

    sqlx::query("INSERT INTO tbl_document_types (name, code, format_template, created_at, updated_at) VALUES ('Uji Ledger', ?, '{sequence}/{code}-UJI/{month}/{year}', NOW(), NOW())")
        .bind(CODE)
        .execute(&pool)
        .await
        .unwrap();
    let type_id: i64 =
        sqlx::query_scalar("SELECT CAST(id AS SIGNED) FROM tbl_document_types WHERE code = ?")
            .bind(CODE)
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query("INSERT INTO tbl_kontrak () VALUES ()")
        .execute(&pool)
        .await
        .unwrap();
    let kontrak: i64 = sqlx::query_scalar("SELECT CAST(MAX(id) AS SIGNED) FROM tbl_kontrak")
        .fetch_one(&pool)
        .await
        .unwrap();

    // Data lama: dua register berurutan sama (duplikat existing), satu surat,
    // nomor kontrak lama belum tercatat (satu unik, satu teks ganda di dua
    // kontrak), dan satu nomor addendum belum tercatat.
    for (seq, nomor) in [(7, "UJI-REG-A/2098"), (7, "UJI-REG-B/2098")] {
        sqlx::query("INSERT INTO tbl_document_registers (kontrak_id, type_id, nomor, tanggal, sequence_number, year, created_at, updated_at) VALUES (?, ?, ?, '2098-03-05', ?, ?, NOW(), NOW())")
            .bind(kontrak).bind(type_id).bind(nomor).bind(seq).bind(YEAR)
            .execute(&pool).await.unwrap();
    }
    sqlx::query("INSERT INTO surat (tahun, sequence_number, type_id, nomor, tanggal, perihal, created_at, updated_at) VALUES (?, 9, ?, 'UJI-SURAT/2098', '2098-03-05', 'Uji', NOW(), NOW())")
        .bind(YEAR).bind(type_id)
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO tbl_kontrak (spk, tgl_spk, created_at, updated_at) VALUES ('UJI-KTR/SPK/001/2098', '2098-01-10', NOW(), NOW())")
        .execute(&pool).await.unwrap();
    for _ in 0..2 {
        sqlx::query("INSERT INTO tbl_kontrak (sppbj, tgl_sppbj, created_at, updated_at) VALUES ('UJI-KTR/SPPBJ/GANDA/2098', '2098-01-10', NOW(), NOW())")
            .execute(&pool).await.unwrap();
    }
    sqlx::query("INSERT INTO tbl_kontrak_addendums (kontrak_id, addendum_ke, nomor_addendum, tanggal_addendum, created_at, updated_at) VALUES (?, 1, 'UJI-ADD/001/2098', '2098-04-01', NOW(), NOW())")
        .bind(kontrak)
        .execute(&pool).await.unwrap();

    // Backfill dua kali: hasil sama, tidak menggandakan baris, data lama utuh.
    jalankan_migrasi_0027(&pool).await;
    let total_sekali = hitung(
        &pool,
        "SELECT CAST(COUNT(*) AS SIGNED) FROM tbl_penomoran_ledger WHERE tahun_anggaran = ?",
    )
    .await;
    jalankan_migrasi_0027(&pool).await;
    let total_dua_kali = hitung(
        &pool,
        "SELECT CAST(COUNT(*) AS SIGNED) FROM tbl_penomoran_ledger WHERE tahun_anggaran = ?",
    )
    .await;
    assert_eq!(total_sekali, total_dua_kali);
    // 2 register + 1 surat + 3 kontrak + 1 addendum.
    assert_eq!(total_sekali, 7);
    assert_eq!(
        hitung(&pool, "SELECT CAST(COUNT(*) AS SIGNED) FROM tbl_penomoran_ledger WHERE tahun_anggaran = ? AND status = 'perlu_cek'").await,
        3,
        "satu register duplikat urutan dan dua kontrak duplikat teks"
    );
    assert_eq!(
        hitung(&pool, "SELECT CAST(COUNT(*) AS SIGNED) FROM tbl_penomoran_ledger WHERE tahun_anggaran = ? AND status = 'legacy'").await,
        2,
        "satu kontrak unik dan satu addendum"
    );
    assert_eq!(
        hitung(
            &pool,
            "SELECT CAST(COUNT(*) AS SIGNED) FROM tbl_document_registers WHERE year = ?"
        )
        .await,
        2,
        "data lama tidak diubah backfill"
    );

    // Dual-write: surat baru tercatat aktif di ledger.
    let (status, body) = send(
        &pool,
        Method::POST,
        "/api/surat",
        Some(&token),
        Some(json!({ "type_id": type_id, "tanggal": "2098-05-06", "perihal": "Surat uji ledger" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let surat_id = body["data"]["id"].as_i64().unwrap();
    let nomor_surat = body["data"]["nomor"].as_str().unwrap().to_string();
    assert_eq!(
        hitung(&pool, "SELECT CAST(COUNT(*) AS SIGNED) FROM tbl_penomoran_ledger WHERE tahun_anggaran = ? AND modul = 'surat' AND status = 'aktif'").await,
        2
    );

    // Register dengan nomor yang sama dengan surat aktif ditolak 422.
    let (status, body) = send(
        &pool,
        Method::POST,
        "/api/document-registers",
        Some(&token),
        Some(json!({ "kontrak_id": kontrak, "type_id": type_id, "tanggal": "2098-05-06", "nomor": nomor_surat })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // Daftar ledger dengan filter dan ringkasan.
    let (status, body) = send(
        &pool,
        Method::GET,
        &format!("/api/penomoran?tahun_anggaran={YEAR}&status=perlu_cek"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["meta"]["total"], 3, "{body}");
    assert!(
        body["ringkasan"].as_array().is_some_and(|r| !r.is_empty()),
        "{body}"
    );

    // Batal oleh admin: baris ledger tetap ada, status batal, alasan tercatat.
    let ledger_id: i64 = sqlx::query_scalar(
        "SELECT CAST(id AS SIGNED) FROM tbl_penomoran_ledger WHERE modul = 'surat' AND ref_id = ?",
    )
    .bind(surat_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    let (status, body) = send(
        &pool,
        Method::POST,
        &format!("/api/penomoran/{ledger_id}/batal"),
        Some(&token),
        Some(json!({ "alasan": "Uji batal" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["status"], "batal", "{body}");
    assert_eq!(body["data"]["alasan_batal"], "Uji batal", "{body}");

    pulihkan_tahun_anggaran(&pool, ta_lama).await;
    cleanup(&pool).await;
}
