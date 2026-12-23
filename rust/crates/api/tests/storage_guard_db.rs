//! Guard `/storage` lewat router terhadap MySQL dan folder storage sementara.
//!
//! ```bash
//! DATABASE_URL=mysql://... \
//!     cargo test -p api --test storage_guard_db -- --ignored
//! ```
//!
//! Memverifikasi: logo publik tanpa login, template kontrak khusus admin,
//! berkas privat 401 anonim / 403 login tak berhak / 200 admin, foto lewat
//! signed URL tanpa header, koleksi tak dikenal 404, dan Range 206.

use api::{app, storage_guard, AppState};
use axum::{
    body::Body,
    http::{header, Method, Request, StatusCode},
};
use shared::Config;
use sqlx::MySqlPool;
use tower::ServiceExt;

fn config() -> Config {
    Config {
        app_env: "testing".to_string(),
        app_port: 0,
        request_timeout_secs: 30,
        body_limit_bytes: 1024 * 1024,
        app_url: "http://localhost".to_string(),
    }
}

async fn make_user(pool: &MySqlPool, email: &str, admin: bool) -> u64 {
    sqlx::query("DELETE FROM users WHERE email = ?")
        .bind(email)
        .execute(pool)
        .await
        .unwrap();
    let res = sqlx::query(
        "INSERT INTO users (name, email, password, created_at, updated_at) \
         VALUES ('Uji Guard', ?, 'x', NOW(), NOW())",
    )
    .bind(email)
    .execute(pool)
    .await
    .unwrap();
    let uid = res.last_insert_id();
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
            "INSERT IGNORE INTO model_has_roles (role_id, model_type, model_id) \
             VALUES (?, 'App\\\\Models\\\\User', ?)",
        )
        .bind(role)
        .bind(uid)
        .execute(pool)
        .await
        .unwrap();
    }
    uid
}

/// Satu baris media + berkasnya di disk sementara. Mengembalikan media_id.
async fn make_media(
    pool: &MySqlPool,
    storage: &std::path::Path,
    model_type: &str,
    model_id: u64,
    collection: &str,
    file_name: &str,
    mime: &str,
    bytes: &[u8],
) -> u64 {
    let res = sqlx::query(
        "INSERT INTO media (model_type, model_id, uuid, collection_name, name, file_name, \
         mime_type, disk, conversions_disk, size, manipulations, custom_properties, \
         generated_conversions, responsive_images, order_column, created_at, updated_at) \
         VALUES (?, ?, UUID(), ?, 'uji', ?, ?, 'public', 'public', ?, '[]', '[]', '[]', '[]', 1, NOW(), NOW())",
    )
    .bind(model_type)
    .bind(model_id)
    .bind(collection)
    .bind(file_name)
    .bind(mime)
    .bind(bytes.len() as u64)
    .execute(pool)
    .await
    .unwrap();
    let media_id = res.last_insert_id();
    let dir = storage.join(media_id.to_string());
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(file_name), bytes).unwrap();
    media_id
}

async fn get(
    pool: &MySqlPool,
    uri: &str,
    token: Option<&str>,
    range: Option<&str>,
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let mut req = Request::builder().method(Method::GET).uri(uri);
    if let Some(t) = token {
        req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    if let Some(r) = range {
        req = req.header(header::RANGE, r);
    }
    let res = app(
        &config(),
        AppState::new(pool.clone(), "http://localhost".into()),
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

#[tokio::test]
#[ignore = "butuh DATABASE_URL"]
async fn storage_guard_authorizes_per_collection() {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL belum di-set");
    let pool = MySqlPool::connect(&url).await.unwrap();
    let storage = std::env::temp_dir().join(format!("uji-guard-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&storage);
    std::fs::create_dir_all(&storage).unwrap();
    std::env::set_var("PUBLIC_STORAGE_PATH", &storage);
    std::env::set_var("APP_KEY", "uji-guard-app-key-0123456789abcde");

    let admin = make_user(&pool, "uji-guard-admin@example.test", true).await;
    let biasa = make_user(&pool, "uji-guard-biasa@example.test", false).await;
    let token_admin = auth::login::create_token(&pool, admin, "uji-guard")
        .await
        .unwrap();
    let token_biasa = auth::login::create_token(&pool, biasa, "uji-guard")
        .await
        .unwrap();

    // Setting logo (publik) dan template kontrak (admin).
    let mut setting_ids = Vec::new();
    for key in ["logo", "kontrak_template_spk"] {
        sqlx::query("DELETE FROM app_settings WHERE `key` = ?")
            .bind(key)
            .execute(&pool)
            .await
            .unwrap();
        let res = sqlx::query(
            "INSERT INTO app_settings (`key`, `value`, `type`, created_at, updated_at) \
             VALUES (?, NULL, 'file', NOW(), NOW())",
        )
        .bind(key)
        .execute(&pool)
        .await
        .unwrap();
        setting_ids.push(res.last_insert_id());
    }
    let logo_media = make_media(
        &pool,
        &storage,
        r"App\Models\AppSetting",
        setting_ids[0],
        "app-settings",
        "logo.png",
        "image/png",
        &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A],
    )
    .await;
    let template_media = make_media(
        &pool,
        &storage,
        r"App\Models\AppSetting",
        setting_ids[1],
        "app-settings",
        "template.docx",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        b"PK\x03\x04isi-template",
    )
    .await;

    // Berkas privat pada pekerjaan yang tidak diassign ke user biasa.
    let berkas_res = sqlx::query(
        "INSERT INTO tbl_berkas (pekerjaan_id, jenis_dokumen, uploaded_by, created_at, updated_at) \
         VALUES (999999001, 'SPK', ?, NOW(), NOW())",
    )
    .bind(admin)
    .execute(&pool)
    .await
    .unwrap();
    let berkas_media = make_media(
        &pool,
        &storage,
        r"App\Models\Berkas",
        berkas_res.last_insert_id(),
        "berkas/dokumen",
        "spk.pdf",
        "application/pdf",
        b"%PDF-1.4 isi berkas privat",
    )
    .await;

    // Foto pekerjaan untuk signed URL.
    let foto_res = sqlx::query(
        "INSERT INTO tbl_foto (pekerjaan_id, komponen_id, keterangan, koordinat, created_at, updated_at) \
         VALUES (999999001, 9002, '50%', '-6.8, 107.21', NOW(), NOW())",
    )
    .execute(&pool)
    .await
    .unwrap();
    let foto_media = make_media(
        &pool,
        &storage,
        r"App\Models\Foto",
        foto_res.last_insert_id(),
        "foto/pekerjaan",
        "lapangan.jpg",
        "image/jpeg",
        &[0xFF, 0xD8, 0xFF, 0xE0, 1, 2, 3],
    )
    .await;

    // Koleksi tak dikenal: fail-closed 404 walau berkas ada.
    let asing_media = make_media(
        &pool,
        &storage,
        r"App\Models\TidakDikenal",
        1,
        "aneh",
        "x.pdf",
        "application/pdf",
        b"%PDF-1.4",
    )
    .await;

    // Logo publik tanpa login, cache publik.
    let (status, headers, _) = get(
        &pool,
        &format!("/storage/{logo_media}/logo.png"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CACHE_CONTROL).unwrap(),
        "public, max-age=86400"
    );

    // Template: anonim 401, login biasa 403, admin 200.
    let uri = format!("/storage/{template_media}/template.docx");
    assert_eq!(
        get(&pool, &uri, None, None).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        get(&pool, &uri, Some(&token_biasa), None).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        get(&pool, &uri, Some(&token_admin), None).await.0,
        StatusCode::OK
    );

    // Berkas privat: anonim 401, login tak berhak 403, admin 200 + no-store.
    let uri = format!("/storage/{berkas_media}/spk.pdf");
    assert_eq!(
        get(&pool, &uri, None, None).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        get(&pool, &uri, Some(&token_biasa), None).await.0,
        StatusCode::FORBIDDEN
    );
    let (status, headers, body) = get(&pool, &uri, Some(&token_admin), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CACHE_CONTROL).unwrap(),
        "private, no-store"
    );
    assert_eq!(
        headers.get(header::CONTENT_TYPE).unwrap(),
        "application/pdf"
    );
    assert!(body.starts_with(b"%PDF-"));

    // Range: 206 dengan Content-Range.
    let (status, headers, body) = get(&pool, &uri, Some(&token_admin), Some("bytes=0-3")).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body, b"%PDF");
    assert!(headers
        .get(header::CONTENT_RANGE)
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("bytes 0-3/"));

    // Foto: tanpa sig anonim 401; signed URL API sah tanpa header.
    let uri = format!("/storage/{foto_media}/lapangan.jpg");
    assert_eq!(
        get(&pool, &uri, None, None).await.0,
        StatusCode::UNAUTHORIZED
    );
    let signed = storage_guard::sign_storage_url(&format!("http://localhost{uri}"));
    let signed_path = signed.strip_prefix("http://localhost").unwrap();
    assert_eq!(get(&pool, signed_path, None, None).await.0, StatusCode::OK);

    // Koleksi tak dikenal dan media tak ada: 404.
    assert_eq!(
        get(
            &pool,
            &format!("/storage/{asing_media}/x.pdf"),
            Some(&token_admin),
            None
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get(&pool, "/storage/999999999/tidak-ada.pdf", None, None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    // Nama berkas tidak cocok dengan baris media: 404.
    assert_eq!(
        get(
            &pool,
            &format!("/storage/{berkas_media}/lain.pdf"),
            Some(&token_admin),
            None
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );

    // Bersihkan baris uji.
    for id in [
        logo_media,
        template_media,
        berkas_media,
        foto_media,
        asing_media,
    ] {
        sqlx::query("DELETE FROM media WHERE id = ?")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
    }
    sqlx::query("DELETE FROM tbl_berkas WHERE pekerjaan_id = 999999001")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM tbl_foto WHERE komponen_id = 9002")
        .execute(&pool)
        .await
        .unwrap();
    let _ = std::fs::remove_dir_all(&storage);
}
