//! Penomoran satu pintu tahap 2 terhadap MySQL: ambil nomor dua kali beda
//! urutan, batal reservasi sendiri tidak dipakai ulang, catat manual duplikat
//! ditolak, addendum generate reservasi lalu tertaut saat disimpan, kontrak
//! menautkan reservasi, NPHD tercatat manual, dan template tanpa token
//! urutan ditolak.
//!
//! ```bash
//! DATABASE_URL=mysql://user:pass@host/db_uji \
//!     cargo test -p api --test penomoran_tahap2_db -- --include-ignored
//! ```
//!
//! Prasyarat: migrasi sampai 0028 sudah dijalankan di DB uji.

use api::{app, AppState};
use axum::{
    body::Body,
    http::{header, Method, Request, StatusCode},
};
use serde_json::{json, Value};
use shared::Config;
use sqlx::MySqlPool;
use tower::ServiceExt;

const OPERATOR: &str = "uji-tahap2-operator@example.test";
const CODE: &str = "UJI-T2";
const YEAR: i64 = 2097;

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
    sqlx::query("INSERT INTO users (name, email, password, created_at, updated_at) VALUES ('Uji Tahap 2', ?, 'x', NOW(), NOW())")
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
    auth::login::create_token(pool, uid, "uji-tahap2")
        .await
        .unwrap()
}

async fn cleanup(pool: &MySqlPool) {
    for sql in [
        "DELETE FROM tbl_penomoran_ledger WHERE tahun_anggaran = ?",
        "DELETE FROM tbl_document_sequences WHERE year = ? AND type = 'berita-acara'",
    ] {
        sqlx::query(sql).bind(YEAR).execute(pool).await.unwrap();
    }
    sqlx::query("DELETE FROM tbl_kontrak_addendums WHERE nomor_addendum LIKE '%/2097' AND kontrak_id IN (SELECT id FROM tbl_kontrak WHERE spk LIKE 'UJI-T2/%')")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM nphd_pekerjaan WHERE nomor_nphd LIKE 'UJI-T2/%'")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM tbl_kontrak WHERE spk LIKE 'UJI-T2/%' OR sppbj LIKE 'UJI-T2/%' OR spmk LIKE 'UJI-T2/%'")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM tbl_document_types WHERE code IN (?, 'UJI-T2-TANPA-URUTAN')")
        .bind(CODE)
        .execute(pool)
        .await
        .unwrap();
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
async fn tahap2_ambil_manual_batal_dan_tautan_modul() {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL belum di-set");
    let pool = sqlx::MySqlPool::connect(&url).await.unwrap();
    cleanup(&pool).await;
    let ta_lama = set_tahun_anggaran(&pool, YEAR).await;
    let token = token_role(&pool, OPERATOR, "operator").await;
    let admin = token_role(&pool, "uji-tahap2-admin@example.test", "admin").await;

    sqlx::query("INSERT INTO tbl_document_types (name, code, format_template, created_at, updated_at) VALUES ('Uji Tahap 2', ?, '000.3.2/SPK/PPK/DISPERKIM-AMS/{sequence}/{year}', NOW(), NOW())")
        .bind(CODE)
        .execute(&pool)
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
    sqlx::query("INSERT INTO tbl_kontrak (spk, tgl_spk, created_at, updated_at) VALUES ('UJI-T2/SPK-AWAL/2097', '2097-01-10', NOW(), NOW())")
        .execute(&pool)
        .await
        .unwrap();
    let kontrak: i64 = sqlx::query_scalar(
        "SELECT CAST(MAX(id) AS SIGNED) FROM tbl_kontrak WHERE spk LIKE 'UJI-T2/%'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();

    // Ambil dua kali: urutan beda dan naik.
    let ambil = |perihal: &'static str| {
        let pool = pool.clone();
        let token = token.clone();
        async move {
            send(
                &pool,
                Method::POST,
                "/api/penomoran/ambil",
                Some(&token),
                Some(json!({
                    "code": CODE,
                    "tanggal": "2097-02-01",
                    "kontrak_id": kontrak,
                    "perihal": perihal,
                    "modul": "kontrak",
                })),
            )
            .await
        }
    };
    let (status, pertama) = ambil("SPK pertama").await;
    assert_eq!(status, StatusCode::OK, "{pertama}");
    let (status, kedua) = ambil("SPK kedua").await;
    assert_eq!(status, StatusCode::OK, "{kedua}");
    let seq1 = pertama["data"]["sequence_number"].as_i64().unwrap();
    let seq2 = kedua["data"]["sequence_number"].as_i64().unwrap();
    assert_eq!(seq2, seq1 + 1, "{pertama} {kedua}");
    let ledger1 = pertama["data"]["ledger_id"].as_i64().unwrap();
    let nomor1 = pertama["data"]["nomor"].as_str().unwrap().to_string();

    // Batal reservasi sendiri oleh operator pembuatnya, lalu ambil lagi:
    // urutan batal tidak dipakai ulang.
    let (status, body) = send(
        &pool,
        Method::POST,
        &format!("/api/penomoran/{ledger1}/batal"),
        Some(&token),
        Some(json!({ "alasan": "Form dibatalkan" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["status"], "batal", "{body}");
    let (status, ketiga) = ambil("SPK ketiga").await;
    assert_eq!(status, StatusCode::OK, "{ketiga}");
    assert_eq!(
        ketiga["data"]["sequence_number"].as_i64().unwrap(),
        seq2 + 1
    );

    // Catat manual: pertama masuk, teks sama ditolak 422.
    let manual = json!({
        "nomor": "900/77/KEU-SP/DPKP/2097",
        "tanggal": "2097-03-01",
        "modul": "bmd",
        "kontrak_id": kontrak,
        "perihal": "Surat pernyataan BMD",
    });
    let (status, body) = send(
        &pool,
        Method::POST,
        "/api/penomoran/manual",
        Some(&token),
        Some(manual.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = send(
        &pool,
        Method::POST,
        "/api/penomoran/manual",
        Some(&token),
        Some(manual),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // Kontrak disimpan dengan nomor reservasi ketiga: ledger tertaut kontrak.
    let nomor3 = ketiga["data"]["nomor"].as_str().unwrap().to_string();
    let ledger3 = ketiga["data"]["ledger_id"].as_i64().unwrap();
    let (status, body) = send(
        &pool,
        Method::PUT,
        &format!("/api/kontrak/{kontrak}"),
        Some(&admin),
        Some(json!({ "spk": nomor3, "tgl_spk": "2097-02-01" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let tertaut: Option<i64> = sqlx::query_scalar(
        "SELECT CAST(kontrak_id AS SIGNED) FROM tbl_penomoran_ledger WHERE id = ?",
    )
    .bind(ledger3)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(tertaut, Some(kontrak));
    let _ = nomor1;

    // Addendum generate = reservasi ledger; simpan addendum menautkannya.
    let (status, body) = send(
        &pool,
        Method::POST,
        &format!("/api/kontrak/{kontrak}/addendum-numbers"),
        Some(&admin),
        Some(json!({ "tanggal": "2097-04-01", "count": 1 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let nomor_add = body["numbers"][0].as_str().unwrap().to_string();
    let ledger_add = body["ledger_id"].as_i64().unwrap();
    let (status, body) = send(
        &pool,
        Method::POST,
        &format!("/api/kontrak/{kontrak}/addendums"),
        Some(&admin),
        Some(json!({
            "addendum_ke": 1,
            "nomor_addendum": nomor_add,
            "tanggal_addendum": "2097-04-01",
            "jenis_addendum": "waktu",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let addendum_id = body["data"]["id"].as_i64().unwrap();
    let ref_add: Option<i64> =
        sqlx::query_scalar("SELECT CAST(ref_id AS SIGNED) FROM tbl_penomoran_ledger WHERE id = ?")
            .bind(ledger_add)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(ref_add, Some(addendum_id));

    // NPHD: nomor baru tercatat manual di ledger.
    sqlx::query("INSERT INTO tbl_pekerjaan () VALUES ()")
        .execute(&pool)
        .await
        .unwrap();
    let pekerjaan: i64 = sqlx::query_scalar("SELECT CAST(MAX(id) AS SIGNED) FROM tbl_pekerjaan")
        .fetch_one(&pool)
        .await
        .unwrap();
    let (status, body) = send(
        &pool,
        Method::PUT,
        &format!("/api/pekerjaan/{pekerjaan}/nphd-data"),
        Some(&admin),
        Some(json!({
            "jenis_pengelola": "Penerima uji",
            "penerima_manfaat": [],
            "nomor_nphd": "UJI-T2/NPHD/001/2097",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let nphd_tercatat: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM tbl_penomoran_ledger WHERE modul = 'nphd' AND nomor = 'UJI-T2/NPHD/001/2097' AND status = 'aktif'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(nphd_tercatat, 1);

    // Template tanpa token urutan ditolak saat simpan tipe baru.
    let (status, body) = send(
        &pool,
        Method::POST,
        "/api/document-types",
        Some(&admin),
        Some(json!({
            "name": "Uji Tanpa Urutan",
            "code": "UJI-T2-TANPA-URUTAN",
            "format_template": "600/AMS/{year}",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    pulihkan_tahun_anggaran(&pool, ta_lama).await;
    cleanup(&pool).await;
}
