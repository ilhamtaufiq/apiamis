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

async fn kirim_multipart(
    state: &AppState,
    bearer: &str,
    content_type: String,
    body: Vec<u8>,
) -> Jawaban {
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

    // Story tanpa teks dan tanpa lampiran ditolak (teks saja boleh).
    let (content_type, body) = {
        let boundary = "----tanpafoto";
        let mut b = Vec::new();
        b.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"caption\"\r\n\r\n   \r\n--{boundary}--\r\n")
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

    let uri =
        format!("/api/lounge/comment?commentable_type=lounge_story&commentable_id={story_id}");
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
    // Hapus lunak: baris dan media tetap ada, feed menyembunyikannya.
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT CAST(COUNT(*) AS SIGNED) FROM tbl_lounge_story WHERE deleted_at IS NOT NULL"
        )
        .fetch_one(&pool)
        .await
        .unwrap(),
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT CAST(COUNT(*) AS SIGNED) FROM media WHERE collection_name = 'lounge/story'"
        )
        .fetch_one(&pool)
        .await
        .unwrap(),
        1
    );
    let r = kirim(&state, Method::GET, "/api/lounge/story", Some(&budi), None).await;
    assert_eq!(r.body["meta"]["total"], 0);

    // Event real-time: event yang sudah lewat dikirim saat `since=0`.
    let r = kirim(
        &state,
        Method::GET,
        "/api/lounge/events?since=0&wait=1",
        Some(&budi),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    let events = r.body["events"].as_array().unwrap();
    let tipe: Vec<&str> = events.iter().filter_map(|e| e["type"].as_str()).collect();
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

/// Multipart story teks saja, opsional dengan field `mention_user_ids`.
fn multipart_caption(caption: &str, mention: Option<&str>) -> (String, Vec<u8>) {
    let boundary = "----ujiutasboundary";
    let mut body = Vec::new();
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"caption\"\r\n\r\n{caption}\r\n"
        )
        .as_bytes(),
    );
    if let Some(m) = mention {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"mention_user_ids\"\r\n\r\n{m}\r\n"
            )
            .as_bytes(),
        );
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

async fn beri_role(pool: &MySqlPool, uid: u64, role: &str) {
    sqlx::query(
        "INSERT IGNORE INTO roles (name, guard_name, created_at, updated_at) VALUES (?, 'web', NOW(), NOW())",
    )
    .bind(role)
    .execute(pool)
    .await
    .unwrap();
    let rid: u64 =
        sqlx::query_scalar("SELECT id FROM roles WHERE name = ? AND guard_name = 'web' LIMIT 1")
            .bind(role)
            .fetch_one(pool)
            .await
            .unwrap();
    sqlx::query(
        "INSERT IGNORE INTO model_has_roles (role_id, model_type, model_id) VALUES (?, 'App\\\\Models\\\\User', ?)",
    )
    .bind(rid)
    .bind(uid)
    .execute(pool)
    .await
    .unwrap();
}

async fn jumlah_notif_mention(pool: &MySqlPool, uid: u64) -> i64 {
    sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM notifications \
         WHERE notifiable_id = ? AND CAST(data AS CHAR) LIKE '%\"type\":\"mention\"%'",
    )
    .bind(uid)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "butuh DATABASE_URL"]
async fn utas_reaksi_resolved_edit_hapus_lunak_dan_mention() {
    let name = "apiamis_uji_lounge_utas";
    let pool = fresh_db(name).await;
    let state = AppState::new(pool.clone(), "http://localhost".to_string());
    let (uid_budi, budi) = pengguna(&pool, "uji-utas-budi@example.test", "Budi Utas").await;
    let (uid_sari, sari) = pengguna(&pool, "uji-utas-sari@example.test", "Sari Utas").await;
    let (uid_rina, rina) = pengguna(&pool, "uji-utas-rina@example.test", "Rina Utas").await;
    let (uid_admin, admin) = pengguna(&pool, "uji-utas-admin@example.test", "Admin Utas").await;
    beri_role(&pool, uid_admin, "admin").await;
    beri_role(&pool, uid_sari, "operator").await;

    // Pencarian mention: berdasarkan nama, tanpa email, tanpa diri sendiri.
    let r = kirim(
        &state,
        Method::GET,
        "/api/lounge/mention-users?q=Utas",
        Some(&budi),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    let hasil = r.body["data"].as_array().unwrap();
    assert!(hasil.iter().all(|u| u["id"].as_u64() != Some(uid_budi)));
    assert!(hasil.iter().all(|u| u.get("email").is_none()));
    assert!(hasil
        .iter()
        .any(|u| u["id"].as_u64() == Some(uid_sari) && u["role"] == "operator"));

    // Story Budi menyebut Sari (duplikat + diri sendiri tidak dobel).
    let mention = format!("[{uid_sari},{uid_sari},{uid_budi}]");
    let (ct, body) = multipart_caption("Halo @Sari Utas, butuh bantuan", Some(&mention));
    let created = kirim_multipart(&state, &budi, ct, body).await;
    assert_eq!(created.status, StatusCode::CREATED, "{:?}", created.body);
    let story_id = created.body["data"]["id"].as_i64().unwrap();
    assert_eq!(
        created.body["data"]["mentions"].as_array().unwrap().len(),
        1
    );
    assert_eq!(
        created.body["data"]["mentions"][0]["user_id"].as_u64(),
        Some(uid_sari)
    );
    assert_eq!(created.body["data"]["edited"], false);
    assert_eq!(jumlah_notif_mention(&pool, uid_sari).await, 1);
    assert_eq!(jumlah_notif_mention(&pool, uid_budi).await, 0);

    // Mention id tidak valid ditolak.
    let (ct, body) = multipart_caption("Halo", Some("[999999]"));
    let r = kirim_multipart(&state, &budi, ct, body).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);

    // Komentar tingkat 1 oleh Sari, balasan bersarang oleh Budi, balasan Rina.
    let r = kirim(
        &state,
        Method::POST,
        "/api/lounge/comment",
        Some(&sari),
        Some(json!({
            "commentable_type": "lounge_story",
            "commentable_id": story_id,
            "body": "Sudah saya cek @Budi Utas",
            "mention_user_ids": [uid_budi],
        })),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    let komentar_id = r.body["data"]["id"].as_i64().unwrap();
    assert_eq!(r.body["data"]["parent_id"], Value::Null);
    assert_eq!(jumlah_notif_mention(&pool, uid_budi).await, 1);

    let r = kirim(
        &state,
        Method::POST,
        "/api/lounge/comment",
        Some(&budi),
        Some(json!({
            "commentable_type": "lounge_story",
            "commentable_id": story_id,
            "body": "Terima kasih",
            "parent_id": komentar_id,
        })),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    let balasan_id = r.body["data"]["id"].as_i64().unwrap();
    assert_eq!(r.body["data"]["parent_id"], komentar_id);

    // Parent pada target lain ditolak.
    let (ct, body) = multipart_caption("Cerita lain", None);
    let lain = kirim_multipart(&state, &rina, ct, body).await;
    let story_lain = lain.body["data"]["id"].as_i64().unwrap();
    let r = kirim(
        &state,
        Method::POST,
        "/api/lounge/comment",
        Some(&rina),
        Some(json!({
            "commentable_type": "lounge_story",
            "commentable_id": story_lain,
            "body": "Salah utas",
            "parent_id": komentar_id,
        })),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);

    // Like hati pada balasan + counts lounge_comment.
    let r = kirim(
        &state,
        Method::POST,
        "/api/lounge/like",
        Some(&sari),
        Some(json!({ "likeable_type": "lounge_comment", "likeable_id": balasan_id })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["liked"], true);
    assert_eq!(r.body["likes_count"], 1);
    let uri = format!("/api/lounge/counts?likeable_type=lounge_comment&ids={balasan_id}");
    let r = kirim(&state, Method::GET, &uri, Some(&budi), None).await;
    assert_eq!(r.body["data"][0]["likes_count"], 1);
    assert_eq!(r.body["data"][0]["liked_by_me"], false);

    // Reaksi toggle unik per user+target+reaksi.
    for (token, aktif, thumbs) in [(&sari, true, 1), (&rina, true, 2), (&sari, false, 1)] {
        let r = kirim(
            &state,
            Method::POST,
            "/api/lounge/reaction",
            Some(token),
            Some(json!({
                "target_type": "lounge_comment",
                "target_id": komentar_id,
                "reaction": "thumbs",
            })),
        )
        .await;
        assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
        assert_eq!(r.body["active"], aktif);
        assert_eq!(r.body["counts"]["thumbs"], thumbs);
    }
    let r = kirim(
        &state,
        Method::POST,
        "/api/lounge/reaction",
        Some(&sari),
        Some(json!({ "target_type": "lounge_story", "target_id": story_id, "reaction": "heart" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);

    // Feed menyertakan komentar datar + like/reaksi/mention per node.
    let r = kirim(
        &state,
        Method::GET,
        "/api/lounge/story?sort=oldest",
        Some(&sari),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    let item = &r.body["data"][0];
    assert_eq!(item["id"], story_id);
    assert_eq!(item["comments_count"], 2);
    let comments = item["comments"].as_array().unwrap();
    assert_eq!(comments.len(), 2);
    assert_eq!(comments[0]["reactions"]["thumbs"], 1);
    assert_eq!(
        comments[0]["mentions"][0]["user_id"].as_u64(),
        Some(uid_budi)
    );
    assert_eq!(comments[1]["parent_id"], komentar_id);
    assert_eq!(comments[1]["likes_count"], 1);
    assert_eq!(comments[1]["liked_by_me"], true);

    // Resolved: bukan pemilik/admin ditolak, pemilik boleh, komentar asing ditolak.
    let r = kirim(
        &state,
        Method::PATCH,
        &format!("/api/lounge/story/{story_id}/resolved"),
        Some(&sari),
        Some(json!({ "comment_id": komentar_id })),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = kirim(
        &state,
        Method::PATCH,
        &format!("/api/lounge/story/{story_id}/resolved"),
        Some(&budi),
        Some(json!({ "comment_id": 999999 })),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    let r = kirim(
        &state,
        Method::PUT,
        &format!("/api/lounge/story/{story_id}/resolved"),
        Some(&budi),
        Some(json!({ "comment_id": komentar_id })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["resolved_comment_id"], komentar_id);
    assert_eq!(r.body["data"]["resolved_comment_id"], komentar_id);

    // Filter resolved/mine/unanswered dan sort top/invalid.
    let r = kirim(
        &state,
        Method::GET,
        "/api/lounge/story?filter=resolved",
        Some(&sari),
        None,
    )
    .await;
    assert_eq!(r.body["meta"]["total"], 1);
    let r = kirim(
        &state,
        Method::GET,
        "/api/lounge/story?filter=mine",
        Some(&rina),
        None,
    )
    .await;
    assert_eq!(r.body["meta"]["total"], 1);
    assert_eq!(r.body["data"][0]["id"], story_lain);
    let r = kirim(
        &state,
        Method::GET,
        "/api/lounge/story?filter=unanswered",
        Some(&sari),
        None,
    )
    .await;
    assert_eq!(r.body["meta"]["total"], 1);
    assert_eq!(r.body["data"][0]["id"], story_lain);
    let r = kirim(
        &state,
        Method::GET,
        "/api/lounge/story?sort=top",
        Some(&sari),
        None,
    )
    .await;
    assert_eq!(r.body["data"][0]["id"], story_id);
    let r = kirim(
        &state,
        Method::GET,
        "/api/lounge/story?sort=sembarang",
        Some(&sari),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);

    // Edit story: bukan pemilik ditolak; pemilik menambah mention Rina
    // (Sari tetap, tidak dinotifikasi ulang; Rina dinotifikasi sekali).
    let r = kirim(
        &state,
        Method::PATCH,
        &format!("/api/lounge/story/{story_id}"),
        Some(&sari),
        Some(json!({ "caption": "Diubah orang lain" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = kirim(
        &state,
        Method::PATCH,
        &format!("/api/lounge/story/{story_id}"),
        Some(&budi),
        Some(json!({
            "caption": "Halo @Sari Utas dan @Rina Utas",
            "mention_user_ids": [uid_sari, uid_rina],
        })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["data"]["edited"], true);
    assert_eq!(r.body["data"]["mentions"].as_array().unwrap().len(), 2);
    assert_eq!(jumlah_notif_mention(&pool, uid_sari).await, 1);
    assert_eq!(jumlah_notif_mention(&pool, uid_rina).await, 1);

    // Edit komentar: pemilik saja.
    let r = kirim(
        &state,
        Method::PATCH,
        &format!("/api/lounge/comment/{komentar_id}"),
        Some(&budi),
        Some(json!({ "body": "Diubah orang lain" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = kirim(
        &state,
        Method::PATCH,
        &format!("/api/lounge/comment/{komentar_id}"),
        Some(&sari),
        Some(json!({ "body": "Sudah saya cek ulang" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["data"]["edited"], true);

    // Hapus lunak komentar induk menyembunyikan balasannya dan membersihkan resolved.
    let r = kirim(
        &state,
        Method::DELETE,
        &format!("/api/lounge/comment/{komentar_id}"),
        Some(&sari),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    let r = kirim(
        &state,
        Method::GET,
        "/api/lounge/story?sort=oldest",
        Some(&budi),
        None,
    )
    .await;
    assert_eq!(r.body["data"][0]["comments_count"], 0);
    assert_eq!(r.body["data"][0]["resolved_comment_id"], Value::Null);
    // Like/reaksi ke komentar terhapus ditolak.
    let r = kirim(
        &state,
        Method::POST,
        "/api/lounge/like",
        Some(&rina),
        Some(json!({ "likeable_type": "lounge_comment", "likeable_id": balasan_id })),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    // Balasan tidak bisa dipulihkan sebelum induknya.
    let r = kirim(
        &state,
        Method::POST,
        &format!("/api/lounge/comment/{balasan_id}/restore"),
        Some(&budi),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    // Restore induk memulihkan balasan yang ikut terhapus, tanpa notif ulang.
    let r = kirim(
        &state,
        Method::POST,
        &format!("/api/lounge/comment/{komentar_id}/restore"),
        Some(&admin),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    let r = kirim(
        &state,
        Method::GET,
        "/api/lounge/story?sort=oldest",
        Some(&budi),
        None,
    )
    .await;
    assert_eq!(r.body["data"][0]["comments_count"], 2);
    assert_eq!(jumlah_notif_mention(&pool, uid_budi).await, 1);

    // Hapus lunak story menyembunyikan dari feed/counts; restore oleh pemilik.
    let r = kirim(
        &state,
        Method::DELETE,
        &format!("/api/lounge/story/{story_id}"),
        Some(&budi),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let uri = format!("/api/lounge/counts?likeable_type=lounge_story&ids={story_id}");
    let r = kirim(&state, Method::GET, &uri, Some(&sari), None).await;
    assert_eq!(r.body["data"][0]["likes_count"], 0);
    assert_eq!(r.body["data"][0]["comments_count"], 0);
    let r = kirim(
        &state,
        Method::POST,
        &format!("/api/lounge/story/{story_id}/restore"),
        Some(&sari),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = kirim(
        &state,
        Method::POST,
        &format!("/api/lounge/story/{story_id}/restore"),
        Some(&budi),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["data"]["comments"].as_array().unwrap().len(), 2);
    assert_eq!(jumlah_notif_mention(&pool, uid_sari).await, 1);

    // Event baru diterbitkan.
    let r = kirim(
        &state,
        Method::GET,
        "/api/lounge/events?since=0&wait=1",
        Some(&budi),
        None,
    )
    .await;
    let tipe: Vec<&str> = r.body["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["type"].as_str())
        .collect();
    for wajib in [
        "reaction",
        "resolved",
        "story_edited",
        "comment_edited",
        "comment_deleted",
        "comment_restored",
        "story_deleted",
        "story_restored",
    ] {
        assert!(tipe.contains(&wajib), "{wajib} tidak ada di {tipe:?}");
    }

    pool.close().await;
    drop_db(name).await;
}

/// Presence Lounge: heartbeat, ambang online, urutan, is_me, throttle
/// penulisan, tanpa field sensitif, dan penolakan tanpa login.
#[tokio::test]
#[ignore = "butuh DATABASE_URL"]
async fn presence_online_dan_terakhir_terlihat() {
    let name = "apiamis_uji_lounge_presence";
    let pool = fresh_db(name).await;
    let state = AppState::new(pool.clone(), "http://localhost".to_string());
    let (uid_budi, budi) = pengguna(&pool, "uji-presence-budi@example.test", "Budi Presence").await;
    let (uid_sari, _sari) =
        pengguna(&pool, "uji-presence-sari@example.test", "Sari Presence").await;
    let (uid_rina, _rina) =
        pengguna(&pool, "uji-presence-rina@example.test", "Rina Presence").await;
    let (_uid_dedi, _dedi) =
        pengguna(&pool, "uji-presence-dedi@example.test", "Dedi Presence").await;
    beri_role(&pool, uid_sari, "operator").await;

    // Tanpa login ditolak, baik heartbeat maupun daftar.
    for method in [Method::GET, Method::POST] {
        let r = kirim(&state, method.clone(), "/api/lounge/presence", None, None).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{method} tanpa login");
    }

    // Sari terakhir terlihat 5 menit lalu, Rina 3 jam lalu; Dedi belum
    // pernah terlihat sehingga tidak punya baris presence.
    for (uid, interval) in [(uid_sari, "5 MINUTE"), (uid_rina, "3 HOUR")] {
        sqlx::query(&format!(
            "INSERT INTO tbl_user_presence (user_id, last_seen_at) \
             VALUES (?, NOW() - INTERVAL {interval})"
        ))
        .bind(uid)
        .execute(&pool)
        .await
        .unwrap();
    }

    // Heartbeat Budi: online, dan baris users (updated_at) tidak berubah.
    sqlx::query("UPDATE users SET updated_at = '2020-01-01 00:00:00' WHERE id = ?")
        .bind(uid_budi)
        .execute(&pool)
        .await
        .unwrap();
    let r = kirim(
        &state,
        Method::POST,
        "/api/lounge/presence",
        Some(&budi),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "heartbeat: {}", r.body);
    assert_eq!(r.body["data"]["is_online"], true);
    assert!(r.body["data"]["last_seen_at"].as_str().is_some());
    let updated_at: String =
        sqlx::query_scalar("SELECT CAST(updated_at AS CHAR) FROM users WHERE id = ?")
            .bind(uid_budi)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(updated_at, "2020-01-01 00:00:00");

    // Daftar: online dulu lalu terakhir terlihat terbaru; Dedi tidak tampil.
    let r = kirim(&state, Method::GET, "/api/lounge/presence", Some(&budi), None).await;
    assert_eq!(r.status, StatusCode::OK, "daftar presence: {}", r.body);
    assert_eq!(r.body["online_count"], 1);
    let data = r.body["data"].as_array().unwrap();
    let ids: Vec<i64> = data.iter().map(|d| d["id"].as_i64().unwrap()).collect();
    assert_eq!(
        ids,
        vec![uid_budi as i64, uid_sari as i64, uid_rina as i64],
        "urutan presence: {data:?}"
    );
    assert_eq!(data[0]["is_online"], true);
    assert_eq!(data[0]["is_me"], true);
    assert_eq!(data[1]["is_online"], false);
    assert_eq!(data[1]["is_me"], false);
    assert_eq!(data[1]["role"], "operator");
    assert!(data[1]["last_seen_at"].as_str().is_some());
    for baris in data {
        for sensitif in ["email", "phone", "telepon", "nip", "password"] {
            assert!(baris.get(sensitif).is_none(), "field {sensitif} bocor: {baris}");
        }
    }

    // Throttle: heartbeat dalam 30 detik tidak menulis ulang last_seen_at.
    sqlx::query(
        "UPDATE tbl_user_presence SET last_seen_at = NOW() - INTERVAL 10 SECOND \
         WHERE user_id = ?",
    )
    .bind(uid_budi)
    .execute(&pool)
    .await
    .unwrap();
    let sebelum: String = sqlx::query_scalar(
        "SELECT CAST(last_seen_at AS CHAR) FROM tbl_user_presence WHERE user_id = ?",
    )
    .bind(uid_budi)
    .fetch_one(&pool)
    .await
    .unwrap();
    let r = kirim(
        &state,
        Method::POST,
        "/api/lounge/presence",
        Some(&budi),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let sesudah: String = sqlx::query_scalar(
        "SELECT CAST(last_seen_at AS CHAR) FROM tbl_user_presence WHERE user_id = ?",
    )
    .bind(uid_budi)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(sebelum, sesudah, "heartbeat rapat tidak boleh menulis ulang");

    // Lewat 30 detik, heartbeat memperbarui last_seen_at.
    sqlx::query(
        "UPDATE tbl_user_presence SET last_seen_at = NOW() - INTERVAL 31 SECOND \
         WHERE user_id = ?",
    )
    .bind(uid_budi)
    .execute(&pool)
    .await
    .unwrap();
    let r = kirim(
        &state,
        Method::POST,
        "/api/lounge/presence",
        Some(&budi),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let segar: i64 = sqlx::query_scalar(
        "SELECT CAST(last_seen_at >= NOW() - INTERVAL 5 SECOND AS SIGNED) \
         FROM tbl_user_presence WHERE user_id = ?",
    )
    .bind(uid_budi)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(segar, 1, "heartbeat setelah throttle harus memperbarui");

    pool.close().await;
    drop_db(name).await;
}
