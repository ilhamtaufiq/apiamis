//! Penomoran satu pintu tahap 3 terhadap MySQL: deret mengikuti tahun
//! anggaran aktif, reset mulai 1 saat admin mengganti tahun anggaran,
//! dokumen Desember tahun lama yang dinomori sesudah ganti tahun masuk
//! deret tahun baru, catat manual memakai tahun tanggal dokumen, ganti
//! tahun anggaran bukan admin ditolak, dan turun tahun anggaran tidak
//! memundurkan counter.
//!
//! ```bash
//! DATABASE_URL=mysql://user:pass@host/db_uji \
//!     cargo test -p api --test penomoran_tahap3_db -- --include-ignored --test-threads=1
//! ```
//!
//! Prasyarat: migrasi sampai 0028 sudah dijalankan di DB uji. Tahun uji
//! 2095/2096 dan TA aktif global, jadi jalankan serial terhadap tes
//! penomoran lain.

use api::{app, AppState};
use axum::{
    body::Body,
    http::{header, Method, Request, StatusCode},
};
use serde_json::{json, Value};
use shared::Config;
use sqlx::MySqlPool;
use tower::ServiceExt;

const CODE: &str = "UJI-T3";
const TA_LAMA: i64 = 2095;
const TA_BARU: i64 = 2096;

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

async fn token_role(pool: &MySqlPool, email: &str, role: &str) -> String {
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
    sqlx::query("INSERT INTO users (name, email, password, created_at, updated_at) VALUES ('Uji Tahap 3', ?, 'x', NOW(), NOW())")
        .bind(email)
        .execute(pool)
        .await
        .unwrap();
    let uid: u64 = sqlx::query_scalar("SELECT id FROM users WHERE email = ?")
        .bind(email)
        .fetch_one(pool)
        .await
        .unwrap();
    sqlx::query("INSERT IGNORE INTO roles (name, guard_name, created_at, updated_at) VALUES (?, 'web', NOW(), NOW())")
        .bind(role)
        .execute(pool)
        .await
        .unwrap();
    let role_id: u64 =
        sqlx::query_scalar("SELECT id FROM roles WHERE name = ? AND guard_name = 'web' LIMIT 1")
            .bind(role)
            .fetch_one(pool)
            .await
            .unwrap();
    sqlx::query("INSERT IGNORE INTO model_has_roles (role_id, model_type, model_id) VALUES (?, 'App\\\\Models\\\\User', ?)")
        .bind(role_id)
        .bind(uid)
        .execute(pool)
        .await
        .unwrap();
    auth::login::create_token(pool, uid, "uji-tahap3")
        .await
        .unwrap()
}

async fn cleanup(pool: &MySqlPool) {
    for tahun in [TA_LAMA, TA_BARU] {
        for sql in [
            "DELETE FROM tbl_penomoran_ledger WHERE tahun_anggaran = ?",
            "DELETE FROM surat WHERE tahun = ?",
            "DELETE FROM tbl_document_registers WHERE year = ?",
            "DELETE FROM tbl_document_sequences WHERE year = ? AND type = 'berita-acara'",
        ] {
            sqlx::query(sql).bind(tahun).execute(pool).await.unwrap();
        }
    }
    sqlx::query("DELETE FROM tbl_penomoran_ledger WHERE nomor LIKE '%UJI-T3%' OR nomor LIKE '900/1/KEU-SP/DPKP/%'")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM tbl_document_types WHERE code = ?")
        .bind(CODE)
        .execute(pool)
        .await
        .unwrap();
}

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

async fn counter(pool: &MySqlPool, tahun: i64) -> Option<i64> {
    sqlx::query_scalar(
        "SELECT CAST(last_number AS SIGNED) FROM tbl_document_sequences \
         WHERE year = ? AND type = 'berita-acara'",
    )
    .bind(tahun)
    .fetch_optional(pool)
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "butuh DATABASE_URL"]
async fn tahap3_reset_deret_saat_tahun_anggaran_baru() {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL belum di-set");
    let pool = sqlx::MySqlPool::connect(&url).await.unwrap();
    cleanup(&pool).await;
    let ta_lama = set_tahun_anggaran(&pool, TA_LAMA).await;
    let operator = token_role(&pool, "uji-tahap3-operator@example.test", "operator").await;
    let admin = token_role(&pool, "uji-tahap3-admin@example.test", "admin").await;

    sqlx::query("INSERT INTO tbl_document_types (name, code, format_template, created_at, updated_at) VALUES ('Uji Tahap 3', ?, '{sequence}/{code}-UJI/{month}/{year}', NOW(), NOW())")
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
    // Tipe Addendum untuk generate; pakai yang sudah ada bila DB uji punya.
    let add_ada: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM tbl_document_types WHERE LOWER(code) IN ('add', 'addendum')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    if add_ada == 0 {
        sqlx::query("INSERT INTO tbl_document_types (name, code, format_template, created_at, updated_at) VALUES ('Addendum Kontrak', 'Add', '602.4/SPK-ADD/PPK/DISPERKIM-AMS.{kontrak_id}.{sequence}/{tahun}', NOW(), NOW())")
            .execute(&pool)
            .await
            .unwrap();
    }
    sqlx::query("INSERT INTO tbl_kontrak () VALUES ()")
        .execute(&pool)
        .await
        .unwrap();
    let kontrak: i64 = sqlx::query_scalar("SELECT CAST(MAX(id) AS SIGNED) FROM tbl_kontrak")
        .fetch_one(&pool)
        .await
        .unwrap();

    // TA lama berlanjut dari counter existing 1101, seperti produksi 2026.
    let (status, body) = send(
        &pool,
        Method::POST,
        "/api/berita-acara/sequence",
        Some(&admin),
        Some(json!({ "year": TA_LAMA, "last_number": 1101 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = send(
        &pool,
        Method::POST,
        "/api/penomoran/ambil",
        Some(&operator),
        Some(json!({ "code": CODE, "tanggal": "2095-06-01", "perihal": "TA lama lanjut" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["sequence_number"], 1102, "{body}");
    assert_eq!(body["data"]["tahun_anggaran"], TA_LAMA, "{body}");
    assert_eq!(body["data"]["nomor"], "1102/UJI-T3-UJI/VI/2095", "{body}");

    // Ganti tahun anggaran bukan admin ditolak.
    let (status, body) = send(
        &pool,
        Method::POST,
        "/api/app-settings",
        Some(&operator),
        Some(json!({ "tahun_anggaran": TA_BARU.to_string() })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // Tahun tidak masuk akal dan kosong ditolak, TA tidak berubah.
    for nilai in ["abcd", "", "99"] {
        let (status, body) = send(
            &pool,
            Method::POST,
            "/api/app-settings",
            Some(&admin),
            Some(json!({ "tahun_anggaran": nilai })),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{nilai}: {body}");
    }
    assert_eq!(counter(&pool, TA_BARU).await, None);

    // Admin mengganti TA: baris deret tahun baru dibuat 0, deret lama utuh.
    let (status, body) = send(
        &pool,
        Method::POST,
        "/api/app-settings",
        Some(&admin),
        Some(json!({ "tahun_anggaran": TA_BARU.to_string() })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(counter(&pool, TA_BARU).await, Some(0));
    assert_eq!(counter(&pool, TA_LAMA).await, Some(1102));

    // Dokumen Desember tahun lama sesudah ganti TA masuk deret tahun baru
    // mulai 1, token tahun baru, tanggal dokumen tetap asli.
    let (status, body) = send(
        &pool,
        Method::POST,
        "/api/penomoran/ambil",
        Some(&operator),
        Some(json!({ "code": CODE, "tanggal": "2095-12-20", "perihal": "Desember lama" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["sequence_number"], 1, "{body}");
    assert_eq!(body["data"]["tahun_anggaran"], TA_BARU, "{body}");
    assert_eq!(body["data"]["nomor"], "001/UJI-T3-UJI/XII/2096", "{body}");
    let ledger_id = body["data"]["ledger_id"].as_i64().unwrap();
    let tanggal_dokumen: Option<String> = sqlx::query_scalar(
        "SELECT DATE_FORMAT(tanggal_dokumen, '%Y-%m-%d') FROM tbl_penomoran_ledger WHERE id = ?",
    )
    .bind(ledger_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(tanggal_dokumen.as_deref(), Some("2095-12-20"));

    // Surat Desember lama: kolom tahun dan token TA baru, urutan lanjut 2.
    let (status, body) = send(
        &pool,
        Method::POST,
        "/api/surat",
        Some(&admin),
        Some(json!({
            "type_id": type_id,
            "tanggal": "2095-12-22",
            "perihal": "Surat Desember lama",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["data"]["tahun"], TA_BARU, "{body}");
    assert_eq!(body["data"]["sequence_number"], 2, "{body}");
    assert_eq!(body["data"]["nomor"], "002/UJI-T3-UJI/XII/2096", "{body}");
    let surat_id = body["data"]["id"].as_i64().unwrap();
    // Koreksi perihal dengan tanggal Desember lama yang sama tetap bisa.
    let (status, body) = send(
        &pool,
        Method::PUT,
        &format!("/api/surat/{surat_id}"),
        Some(&admin),
        Some(json!({ "perihal": "Surat Desember lama (koreksi)" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Register Desember lama: kolom year TA baru, urutan lanjut 3.
    let (status, body) = send(
        &pool,
        Method::POST,
        "/api/document-registers",
        Some(&admin),
        Some(json!({
            "kontrak_id": kontrak,
            "type_id": type_id,
            "tanggal": "2095-12-23",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["year"], TA_BARU, "{body}");
    assert_eq!(body["sequence_number"], 3, "{body}");
    assert_eq!(body["nomor"], "003/UJI-T3-UJI/XII/2096", "{body}");

    // Addendum generate Desember lama: reservasi deret TA baru urutan 4-5,
    // pola lampiran berahiran tahun TA baru.
    let (status, body) = send(
        &pool,
        Method::POST,
        &format!("/api/kontrak/{kontrak}/addendum-numbers"),
        Some(&admin),
        Some(json!({ "tanggal": "2095-12-24", "count": 2 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body["numbers"][1].as_str().unwrap().ends_with("/AMS/2096"),
        "{body}"
    );
    let add_ledger = body["ledger_ids"][1].as_i64().unwrap();
    let (tahun_add, seq_add): (i64, i64) = sqlx::query_as(
        "SELECT CAST(tahun_anggaran AS SIGNED), CAST(sequence_number AS SIGNED) \
         FROM tbl_penomoran_ledger WHERE id = ?",
    )
    .bind(add_ledger)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((tahun_add, seq_add), (TA_BARU, 5));

    // Catat manual Desember lama masuk tahun tanggal dokumen, bukan TA aktif;
    // teks sama ditolak di tahun dokumen yang sama, boleh di tahun lain.
    let manual = json!({
        "nomor": "900/1/KEU-SP/DPKP/2095",
        "tanggal": "2095-12-20",
        "modul": "bmd",
        "perihal": "Surat pernyataan BMD Desember lama",
    });
    let (status, body) = send(
        &pool,
        Method::POST,
        "/api/penomoran/manual",
        Some(&operator),
        Some(manual.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["tahun_anggaran"], TA_LAMA, "{body}");
    let (status, body) = send(
        &pool,
        Method::POST,
        "/api/penomoran/manual",
        Some(&operator),
        Some(manual),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = send(
        &pool,
        Method::POST,
        "/api/penomoran/manual",
        Some(&operator),
        Some(json!({
            "nomor": "900/1/KEU-SP/DPKP/2095",
            "tanggal": "2096-01-05",
            "modul": "bmd",
            "perihal": "Nomor sama tahun dokumen lain",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["tahun_anggaran"], TA_BARU, "{body}");

    // Deret tahun lama terkunci: set-sequence tahun lama ditolak, dan
    // bukan admin tidak bisa menggeser deret TA aktif.
    let (status, body) = send(
        &pool,
        Method::POST,
        "/api/berita-acara/sequence",
        Some(&admin),
        Some(json!({ "year": TA_LAMA, "last_number": 2000 })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(counter(&pool, TA_LAMA).await, Some(1102));
    let (status, body) = send(
        &pool,
        Method::POST,
        "/api/berita-acara/sequence",
        Some(&operator),
        Some(json!({ "year": TA_BARU, "last_number": 2000 })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(counter(&pool, TA_BARU).await, Some(5));

    // Ringkasan: TA aktif, counter per tahun, riwayat ganti TA.
    let (status, body) = send(&pool, Method::GET, "/api/penomoran", Some(&admin), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["tahun_anggaran_aktif"], TA_BARU, "{body}");
    let ringkasan = body["ringkasan"].as_array().unwrap();
    let cari = |tahun: i64| {
        ringkasan
            .iter()
            .find(|r| r["tahun_anggaran"] == tahun)
            .cloned()
    };
    assert_eq!(cari(TA_LAMA).unwrap()["counter"], 1102, "{body}");
    assert_eq!(cari(TA_BARU).unwrap()["counter"], 5, "{body}");
    assert!(
        body["riwayat_tahun_anggaran"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["dari"] == TA_LAMA && r["ke"] == TA_BARU),
        "{body}"
    );

    // Turun kembali ke TA lama tidak memundurkan counter: urutan lanjut
    // dari 1102, dan deret TA baru tetap 5.
    let (status, body) = send(
        &pool,
        Method::POST,
        "/api/app-settings",
        Some(&admin),
        Some(json!({ "tahun_anggaran": TA_LAMA.to_string() })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = send(
        &pool,
        Method::POST,
        "/api/penomoran/ambil",
        Some(&operator),
        Some(json!({ "code": CODE, "tanggal": "2096-01-10", "perihal": "Turun TA" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["sequence_number"], 1103, "{body}");
    assert_eq!(body["data"]["nomor"], "1103/UJI-T3-UJI/I/2095", "{body}");
    assert_eq!(counter(&pool, TA_BARU).await, Some(5));

    pulihkan_tahun_anggaran(&pool, ta_lama).await;
    cleanup(&pool).await;
}
