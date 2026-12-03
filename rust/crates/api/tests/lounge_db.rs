//! Lounge lewat router terhadap MariaDB sungguhan: story, like, komentar, hitungan, dan event.
//!
//! ```bash
//! DATABASE_URL=mysql://user:pass@127.0.0.1:3306/mysql \
//!     cargo test -p api --test lounge_db -- --include-ignored
//! ```

use api::{app, AppState};
use axum::{
    body::Body,
    http::{header, Method, Request, StatusCode},
};
use serde_json::{json, Value};
use shared::Config;
use sqlx::{mysql::MySqlConnectOptions, Connection, MySqlConnection, MySqlPool};
use std::str::FromStr;
use tower::ServiceExt;

const EMAIL: &str = "uji-lounge@example.test";

fn config() -> Config {
    Config {
        app_env: "testing".to_string(),
        app_port: 0,
        request_timeout_secs: 30,
        body_limit_bytes: 1024 * 1024,
        app_url: "http://localhost".to_string(),
    }
}

fn base_options() -> MySqlConnectOptions {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL belum di-set");
    MySqlConnectOptions::from_str(&url).expect("DATABASE_URL tidak valid")
}

/// Database uji bersih: baseline + seluruh migrasi, termasuk 0021 Lounge.
async fn fresh_db(name: &str) -> MySqlPool {
    let mut admin = MySqlConnection::connect_with(&base_options().database("mysql"))
        .await
        .expect("gagal konek sebagai admin");
    sqlx::raw_sql(&format!("DROP DATABASE IF EXISTS `{name}`"))
        .execute(&mut admin)
        .await
        .unwrap();
    sqlx::raw_sql(&format!(
        "CREATE DATABASE `{name}` CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci"
    ))
    .execute(&mut admin)
    .await
    .unwrap();
    let pool = MySqlPool::connect_with(base_options().database(name))
        .await
        .unwrap();
    api::migrate::run(&pool).await.unwrap();
    pool
}

async fn drop_db(name: &str) {
    let mut admin = MySqlConnection::connect_with(&base_options().database("mysql"))
        .await
        .unwrap();
    sqlx::raw_sql(&format!("DROP DATABASE IF EXISTS `{name}`"))
        .execute(&mut admin)
        .await
        .unwrap();
}

/// Satu pengguna uji, mengembalikan `(user_id, bearer)`.
async fn pengguna(pool: &MySqlPool, email: &str, nama: &str) -> (u64, String) {
    sqlx::query("DELETE FROM users WHERE email = ?")
        .bind(email)
        .execute(pool)
        .await
        .unwrap();
    let id = sqlx::query(
        "INSERT INTO users (name, email, password, created_at, updated_at) \
         VALUES (?, ?, '$2y$12$abcdefghijklmnopqrstuv', NOW(), NOW())",
    )
    .bind(nama)
    .bind(email)
    .execute(pool)
    .await
    .unwrap()
    .last_insert_id();
    let token = auth::login::create_token(pool, id, "uji-lounge")
        .await
        .unwrap();
    (id, token)
}

struct Jawaban {
    status: StatusCode,
    body: Value,
}

async fn kirim(
    state: &AppState,
    method: Method,
    uri: &str,
    bearer: Option<&str>,
    body: Option<Value>,
) -> Jawaban {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(t) = bearer {
        req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    let bytes = match body {
        Some(v) => {
            req = req.header(header::CONTENT_TYPE, "application/json");
            Body::from(v.to_string())
        }
        None => Body::empty(),
    };
    let res = app(&config(), state.clone())
        .oneshot(req.body(bytes).unwrap())
        .await
        .unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    Jawaban {
        status,
        body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    }
}

async fn kirim_multipart(state: &AppState, bearer: &str, content_type: String, body: Vec<u8>) -> Jawaban {
    let res = app(&config(), state.clone())
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/lounge/story")
                .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
                .header(header::CONTENT_TYPE, content_type)
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    Jawaban {
        status,
        body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    }
}

/// Body multipart story dengan satu "berkas" gambar (isi tidak divalidasi isinya,
/// hanya ekstensi lewat `mime_for_name`).
fn multipart_story(caption: &str) -> (String, Vec<u8>) {
    let boundary = "----ujiloungeboundary";
    let mut body = Vec::new();
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"caption\"\r\n\r\n{caption}\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"cerita.jpg\"\r\n\
             Content-Type: image/jpeg\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, 0x49, 0x46]);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

#[tokio::test]
#[ignore = "butuh DATABASE_URL"]
async fn story_like_komentar_dan_event_lounge() {
    let name = "apiamis_uji_lounge";
    let pool = fresh_db(name).await;
    // AppState dipakai bersama agar hub event tunggal menerima semua publikasi.
    let state = AppState::new(pool.clone(), "http://localhost".to_string());
    let (_uid_budi, budi) = pengguna(&pool, EMAIL, "Budi").await;
    let (_uid_sari, sari) = pengguna(&pool, "uji-lounge-2@example.test", "Sari").await;

    // Beranda Lounge kosong tetapi endpoint jalan.
    let r = kirim(&state, Method::GET, "/api/lounge/story", Some(&budi), None).await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["meta"]["total"], 0);

    // Tanpa token: ditolak.
    let r = kirim(&state, Method::GET, "/api/lounge/story", None, None).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);

    // Story baru lewat multipart (semua pengguna login boleh).
    let (content_type, body) = multipart_story("Halo dari Lounge");
    let created = kirim_multipart(&state, &budi, content_type, body).await;
    assert_eq!(created.status, StatusCode::CREATED, "{:?}", created.body);
    let story_id = created.body["data"]["id"].as_i64().expect("id story");
    assert_eq!(created.body["data"]["caption"], "Halo dari Lounge");
    assert_eq!(created.body["data"]["user_name"], "Budi");

    // Story wajib bergambar.
    let (content_type, body) = {
        let boundary = "----tanpafoto";
        let mut b = Vec::new();
        b.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"caption\"\r\n\r\nx\r\n--{boundary}--\r\n")
                .as_bytes(),
        );
        (format!("multipart/form-data; boundary={boundary}"), b)
    };
    let r = kirim_multipart(&state, &budi, content_type, body).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);

    // Sari melihat story Budi di feed.
    let r = kirim(&state, Method::GET, "/api/lounge/story", Some(&sari), None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["data"][0]["id"], story_id);
    assert_eq!(r.body["data"][0]["likes_count"], 0);

    // Like toggle: sekali menambah, sekali lagi membatalkan.
    let r = kirim(
        &state,
        Method::POST,
        "/api/lounge/like",
        Some(&sari),
        Some(json!({ "likeable_type": "lounge_story", "likeable_id": story_id })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["liked"], true);
    assert_eq!(r.body["likes_count"], 1);

    let r = kirim(
        &state,
        Method::POST,
        "/api/lounge/like",
        Some(&sari),
        Some(json!({ "likeable_type": "lounge_story", "likeable_id": story_id })),
    )
    .await;
    assert_eq!(r.body["liked"], false);
    assert_eq!(r.body["likes_count"], 0);

    // Like menunjuk story yang tidak ada: 404, bukan baris yatim.
    let r = kirim(
        &state,
        Method::POST,
        "/api/lounge/like",
        Some(&sari),
        Some(json!({ "likeable_type": "lounge_story", "likeable_id": 999999 })),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);

    // Like bertipe pengumuman butuh baris `informasi` nyata.
    let info_id = sqlx::query(
        "INSERT INTO informasi (judul, isi, kategori, terbit, created_by, created_at, updated_at) \
         VALUES ('Pemeliharaan', 'Malam ini', 'pemeliharaan', 1, NULL, NOW(), NOW())",
    )
    .execute(&pool)
    .await
    .unwrap()
    .last_insert_id() as i64;

    let r = kirim(
        &state,
        Method::POST,
        "/api/lounge/like",
        Some(&sari),
        Some(json!({ "likeable_type": "informasi", "likeable_id": info_id })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["likes_count"], 1);

    // Hitungan gabungan untuk pengumuman (dipakai halaman Lounge).
    let uri = format!("/api/lounge/counts?likeable_type=informasi&ids={info_id},999999");
    let r = kirim(&state, Method::GET, &uri, Some(&budi), None).await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["data"][0]["likes_count"], 1);
    assert_eq!(r.body["data"][0]["liked_by_me"], false);
    assert_eq!(r.body["data"][1]["likes_count"], 0);

    // Komentar: dikirim, terbaca, terhitung.
    let r = kirim(
        &state,
        Method::POST,
        "/api/lounge/comment",
        Some(&sari),
        Some(json!({
            "commentable_type": "lounge_story",
            "commentable_id": story_id,
            "body": "  Mantap!  ",
        })),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    assert_eq!(r.body["data"]["body"], "Mantap!");
    assert_eq!(r.body["data"]["user_name"], "Sari");
    let komentar_id = r.body["data"]["id"].as_i64().unwrap();

    // Komentar kosong ditolak.
    let r = kirim(
        &state,
        Method::POST,
        "/api/lounge/comment",
        Some(&sari),
        Some(json!({
            "commentable_type": "lounge_story",
            "commentable_id": story_id,
            "body": "   ",
        })),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);

    let uri = format!("/api/lounge/comment?commentable_type=lounge_story&commentable_id={story_id}");
    let r = kirim(&state, Method::GET, &uri, Some(&budi), None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["data"].as_array().unwrap().len(), 1);
    assert_eq!(r.body["meta"]["total"], 1);

    // Feed menampilkan hitungan komentar; like Sari tadi untuk pengumuman, bukan story.
    let r = kirim(&state, Method::GET, "/api/lounge/story", Some(&sari), None).await;
    assert_eq!(r.body["data"][0]["comments_count"], 1);
    assert_eq!(r.body["data"][0]["liked_by_me"], false);

    // Hapus komentar orang lain ditolak; pemilik boleh.
    let r = kirim(
        &state,
        Method::DELETE,
        &format!("/api/lounge/comment/{komentar_id}"),
        Some(&budi),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);

    let r = kirim(
        &state,
        Method::DELETE,
        &format!("/api/lounge/comment/{komentar_id}"),
        Some(&sari),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);

    // Hapus story orang lain ditolak; pemilik boleh dan media ikut hilang.
    let r = kirim(
        &state,
        Method::DELETE,
        &format!("/api/lounge/story/{story_id}"),
        Some(&sari),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);

    let r = kirim(
        &state,
        Method::DELETE,
        &format!("/api/lounge/story/{story_id}"),
        Some(&budi),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT CAST(COUNT(*) AS SIGNED) FROM tbl_lounge_story")
            .fetch_one(&pool)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT CAST(COUNT(*) AS SIGNED) FROM media WHERE collection_name = 'lounge/story'"
        )
        .fetch_one(&pool)
        .await
        .unwrap(),
        0
    );

    // Event real-time: event yang sudah lewat dikirim saat `since=0`.
    let r = kirim(&state, Method::GET, "/api/lounge/events?since=0&wait=1", Some(&budi), None).await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    let events = r.body["events"].as_array().unwrap();
    let tipe: Vec<&str> = events
        .iter()
        .filter_map(|e| e["type"].as_str())
        .collect();
    assert!(tipe.contains(&"story_created"), "{tipe:?}");
    assert!(tipe.contains(&"like"), "{tipe:?}");
    assert!(tipe.contains(&"comment_created"), "{tipe:?}");
    assert!(tipe.contains(&"story_deleted"), "{tipe:?}");
    assert!(r.body["seq"].as_i64().unwrap() > 0);

    // Tanpa event baru, long-poll menjawab kosong dengan seq sama.
    let seq = r.body["seq"].as_i64().unwrap();
    let r = kirim(
        &state,
        Method::GET,
        &format!("/api/lounge/events?since={seq}&wait=1"),
        Some(&budi),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["seq"].as_i64().unwrap(), seq);
    assert!(r.body["events"].as_array().unwrap().is_empty());

    // Like pengumuman tetap ada (tidak terkaskade oleh penghapusan story).
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT CAST(COUNT(*) AS SIGNED) FROM tbl_lounge_like")
            .fetch_one(&pool)
            .await
            .unwrap(),
        1
    );

    pool.close().await;
    drop_db(name).await;
}
