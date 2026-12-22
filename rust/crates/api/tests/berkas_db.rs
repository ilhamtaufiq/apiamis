//! CRUD berkas lewat router terhadap MySQL dan folder storage sementara.
//!
//! ```bash
//! DATABASE_URL=mysql://user:pass@127.0.0.1:3306/apiamis \
//!     cargo test -p api --test berkas_db -- --ignored
//! ```

use api::{app, AppState};
use axum::{
    body::Body,
    http::{header, Method, Request, StatusCode},
};
use serde_json::Value;
use shared::Config;
use sqlx::{MySqlPool, Row};
use tower::ServiceExt;

const ACTOR: &str = "uji-berkas-admin@example.test";
const BOUNDARY: &str = "----ujiberkasboundary";

fn config() -> Config {
    Config {
        app_env: "testing".into(),
        app_port: 0,
        request_timeout_secs: 30,
        body_limit_bytes: 1024 * 1024,
        app_url: "http://localhost".into(),
    }
}

fn multipart(fields: &[(&str, &str)], file: Option<(&str, &[u8])>) -> Vec<u8> {
    let mut body = Vec::new();
    for (name, value) in fields {
        body.extend_from_slice(
            format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").as_bytes(),
        );
    }
    if let Some((filename, bytes)) = file {
        body.extend_from_slice(
            format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n").as_bytes(),
        );
        body.extend_from_slice(bytes);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
    body
}

async fn send(
    pool: &MySqlPool,
    method: Method,
    uri: &str,
    token: &str,
    body: Option<Vec<u8>>,
    json: Option<Value>,
) -> (StatusCode, Value) {
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"));
    let req = if let Some(body) = body {
        b = b.header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={BOUNDARY}"),
        );
        b.body(Body::from(body)).unwrap()
    } else if let Some(v) = json {
        b = b.header(header::CONTENT_TYPE, "application/json");
        b.body(Body::from(v.to_string())).unwrap()
    } else {
        b.body(Body::empty()).unwrap()
    };
    let res = app(
        &config(),
        AppState::new(pool.clone(), "http://localhost".into()),
    )
    .oneshot(req)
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

async fn make_admin(pool: &MySqlPool) -> u64 {
    sqlx::query("DELETE FROM users WHERE email = ?")
        .bind(ACTOR)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO users (name, email, password, created_at, updated_at) VALUES ('Uji Berkas', ?, 'x', NOW(), NOW())")
        .bind(ACTOR)
        .execute(pool)
        .await
        .unwrap();
    let uid: u64 = sqlx::query_scalar("SELECT id FROM users WHERE email = ?")
        .bind(ACTOR)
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
    uid
}

#[tokio::test]
#[ignore = "butuh DATABASE_URL dan data tbl_pekerjaan"]
async fn berkas_store_update_destroy_with_media_and_audit() {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL belum di-set");
    let pool = MySqlPool::connect(&url).await.unwrap();
    let storage = std::env::temp_dir().join(format!("uji-berkas-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&storage);
    std::env::set_var("PUBLIC_STORAGE_PATH", &storage);

    let actor = make_admin(&pool).await;
    let token = auth::login::create_token(&pool, actor, "uji-berkas")
        .await
        .unwrap();
    let pekerjaan: u64 = sqlx::query_scalar("SELECT id FROM tbl_pekerjaan ORDER BY id LIMIT 1")
        .fetch_one(&pool)
        .await
        .unwrap();
    let pid = pekerjaan.to_string();
    let jenis = format!("UJI-JENIS-{}", std::process::id());

    // Store (PDF bukan gambar: tanpa thumbnail).
    let pdf = b"%PDF-1.4 uji berkas".to_vec();
    let (status, created) = send(
        &pool,
        Method::POST,
        "/api/berkas",
        &token,
        Some(multipart(
            &[("pekerjaan_id", &pid), ("jenis_dokumen", &jenis)],
            Some(("RAB Final.pdf", &pdf)),
        )),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let data = &created["data"];
    let id = data["id"].as_i64().unwrap();
    assert_eq!(data["jenis_dokumen"], jenis.as_str());
    assert_eq!(data["original_name"], "RAB Final");
    assert_eq!(data["mime_type"], "application/pdf");
    assert_eq!(data["size"], pdf.len() as u64);
    assert_eq!(data["uploader"]["id"], actor);
    assert_eq!(data["pekerjaan"]["id"], pekerjaan);
    let media_id = data["media_id"].as_u64().unwrap();
    let file_name = data["file_name"].as_str().unwrap().to_string();
    assert!(storage.join(media_id.to_string()).join(&file_name).exists());
    assert!(
        !storage
            .join(media_id.to_string())
            .join("conversions")
            .exists(),
        "berkas tidak punya thumbnail"
    );

    // Show: tanpa `uploader`, seperti resource Laravel saat relasi tidak dimuat.
    let (status, shown) = send(
        &pool,
        Method::GET,
        &format!("/api/berkas/{id}"),
        &token,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(shown["data"].get("uploader").is_none());
    assert_eq!(
        shown["data"]["berkas_url"],
        format!("http://localhost/storage/{media_id}/{file_name}").as_str()
    );

    // Daftar dan jenis dokumen.
    let (status, list) = send(
        &pool,
        Method::GET,
        &format!("/api/berkas?search={jenis}"),
        &token,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert!(list["data"]
        .as_array()
        .unwrap()
        .iter()
        .any(|b| b["id"] == id));
    assert_eq!(list["meta"]["per_page"], 20);
    let (status, jenis_list) = send(
        &pool,
        Method::GET,
        "/api/berkas/jenis-dokumen",
        &token,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(jenis_list["data"]
        .as_array()
        .unwrap()
        .iter()
        .any(|j| j == jenis.as_str()));

    // Update dengan _method=PUT dan berkas baru: berkas lama diganti.
    let png = b"\x89PNG\r\n\x1a\nbaru".to_vec();
    let (status, updated) = send(
        &pool,
        Method::POST,
        &format!("/api/berkas/{id}"),
        &token,
        Some(multipart(&[("_method", "PUT")], Some(("baru.png", &png)))),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["data"]["mime_type"], "image/png");
    assert!(
        !storage.join(media_id.to_string()).exists(),
        "direktori berkas lama dihapus"
    );
    let count: i64 = sqlx::query("SELECT COUNT(*) AS n FROM media WHERE model_type = 'App\\\\Models\\\\Berkas' AND model_id = ?")
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap()
        .try_get("n")
        .unwrap();
    assert_eq!(count, 1);

    // POST tanpa _method=PUT ditolak.
    let (status, _) = send(
        &pool,
        Method::POST,
        &format!("/api/berkas/{id}"),
        &token,
        Some(multipart(&[("jenis_dokumen", "X")], None)),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);

    // Audit created, updated, dan notifikasi admin untuk admin lain tidak dibuat oleh pelaku sendiri.
    // Hanya ganti berkas tanpa ubah atribut: Laravel tidak memicu event `updated` (save() tidak dirty).
    for (event, expected) in [("created", 1), ("updated", 0)] {
        let n: i64 = sqlx::query("SELECT COUNT(*) AS n FROM tbl_audit_logs WHERE auditable_type = 'App\\\\Models\\\\Berkas' AND auditable_id = ? AND event = ?")
            .bind(id)
            .bind(event)
            .fetch_one(&pool)
            .await
            .unwrap()
            .try_get("n")
            .unwrap();
        assert_eq!(n, expected, "audit {event}");
    }

    // Destroy.
    let (status, msg) = send(
        &pool,
        Method::DELETE,
        &format!("/api/berkas/{id}"),
        &token,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(msg["message"], "Berkas deleted successfully");
    let (status, _) = send(
        &pool,
        Method::GET,
        &format!("/api/berkas/{id}"),
        &token,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let _ = std::fs::remove_dir_all(&storage);
}

/// Pengawas melihat berkas miliknya dan berkas berjudul bersama (RAB), tidak berkas orang lain yang tidak bersama.
#[tokio::test]
#[ignore = "butuh DATABASE_URL dan data tbl_pekerjaan"]
async fn pengawas_sees_own_and_shared_titles_only() {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL belum di-set");
    let pool = MySqlPool::connect(&url).await.unwrap();
    let tag = format!("UJI-SHARE-{}", std::process::id());
    let mail = "uji-berkas-pengawas@example.test";

    sqlx::query("DELETE FROM users WHERE email = ?")
        .bind(mail)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO users (name, email, password, created_at, updated_at) VALUES ('Uji Pengawas', ?, 'x', NOW(), NOW())")
        .bind(mail)
        .execute(&pool)
        .await
        .unwrap();
    let pengawas: u64 = sqlx::query_scalar("SELECT id FROM users WHERE email = ?")
        .bind(mail)
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT IGNORE INTO roles (name, guard_name, created_at, updated_at) VALUES ('pengawas', 'web', NOW(), NOW())")
        .execute(&pool)
        .await
        .unwrap();
    let role: u64 = sqlx::query_scalar(
        "SELECT id FROM roles WHERE name = 'pengawas' AND guard_name = 'web' LIMIT 1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT IGNORE INTO model_has_roles (role_id, model_type, model_id) VALUES (?, 'App\\\\Models\\\\User', ?)")
        .bind(role)
        .bind(pengawas)
        .execute(&pool)
        .await
        .unwrap();
    let token = auth::login::create_token(&pool, pengawas, "uji-berkas-pengawas")
        .await
        .unwrap();

    // Setting judul RAB aktif untuk pengawas (dikembalikan di akhir).
    let prev: Option<String> = sqlx::query_scalar("SELECT CAST(`value` AS CHAR) FROM app_settings WHERE `key` = 'pengawas_berkas_show_rab' LIMIT 1")
        .fetch_optional(&pool)
        .await
        .unwrap()
        .flatten();
    sqlx::query("DELETE FROM app_settings WHERE `key` = 'pengawas_berkas_show_rab'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO app_settings (`key`, `value`, `type`, created_at, updated_at) VALUES ('pengawas_berkas_show_rab', '1', 'text', NOW(), NOW())")
        .execute(&pool)
        .await
        .unwrap();

    let pekerjaan: u64 = sqlx::query_scalar("SELECT id FROM tbl_pekerjaan ORDER BY id LIMIT 1")
        .fetch_one(&pool)
        .await
        .unwrap();
    // Pemilik berkas lain cukup user biasa dengan email sendiri (tidak menyentuh user ACTOR di test lain).
    let other_mail = "uji-berkas-lain@example.test";
    sqlx::query("DELETE FROM users WHERE email = ?")
        .bind(other_mail)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO users (name, email, password, created_at, updated_at) VALUES ('Uji Lain', ?, 'x', NOW(), NOW())")
        .bind(other_mail)
        .execute(&pool)
        .await
        .unwrap();
    let admin_id: u64 = sqlx::query_scalar("SELECT id FROM users WHERE email = ?")
        .bind(other_mail)
        .fetch_one(&pool)
        .await
        .unwrap();
    let insert = |jenis: String, by: u64| {
        let pool = pool.clone();
        async move {
            sqlx::query("INSERT INTO tbl_berkas (pekerjaan_id, jenis_dokumen, uploaded_by, created_at, updated_at) VALUES (?, ?, ?, NOW(), NOW())")
                .bind(pekerjaan)
                .bind(jenis)
                .bind(by)
                .execute(&pool)
                .await
                .unwrap()
                .last_insert_id() as i64
        }
    };
    let shared_other = insert(format!("RAB {tag}"), admin_id).await;
    let private_other = insert(format!("Lainnya {tag}"), admin_id).await;
    let own = insert(format!("Lainnya {tag}"), pengawas).await;

    let (status, list) = send(
        &pool,
        Method::GET,
        &format!("/api/berkas?search={tag}"),
        &token,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let ids: Vec<i64> = list["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["id"].as_i64().unwrap())
        .collect();
    assert!(ids.contains(&shared_other), "judul RAB bersama terlihat");
    assert!(ids.contains(&own), "berkas sendiri terlihat");
    assert!(
        !ids.contains(&private_other),
        "berkas orang lain yang tidak bersama tidak terlihat"
    );

    // Bersihkan.
    sqlx::query("DELETE FROM tbl_berkas WHERE jenis_dokumen LIKE ?")
        .bind(format!("%{tag}"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM app_settings WHERE `key` = 'pengawas_berkas_show_rab'")
        .execute(&pool)
        .await
        .unwrap();
    if let Some(v) = prev {
        sqlx::query("INSERT INTO app_settings (`key`, `value`, `type`, created_at, updated_at) VALUES ('pengawas_berkas_show_rab', ?, 'text', NOW(), NOW())")
            .bind(v)
            .execute(&pool)
            .await
            .unwrap();
    }
    sqlx::query("DELETE FROM model_has_roles WHERE model_id = ?")
        .bind(pengawas)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM users WHERE id = ?")
        .bind(pengawas)
        .execute(&pool)
        .await
        .unwrap();
}

// ---------------------------------------------------------------------------
// Mirror berkas kontrak satu sumber (migrasi 0033)
// ---------------------------------------------------------------------------

async fn mirror_cleanup(pool: &MySqlPool, tag: &str) {
    let berkas: Vec<i64> =
        sqlx::query_scalar("SELECT CAST(id AS SIGNED) FROM tbl_berkas WHERE jenis_dokumen LIKE ?")
            .bind(format!("%{tag}%"))
            .fetch_all(pool)
            .await
            .unwrap();
    for b in &berkas {
        sqlx::query(
            "DELETE FROM media WHERE model_type = 'App\\\\Models\\\\Berkas' AND model_id = ?",
        )
        .bind(b)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query("DELETE FROM tbl_audit_logs WHERE auditable_type = 'App\\\\Models\\\\Berkas' AND auditable_id = ?")
            .bind(b)
            .execute(pool)
            .await
            .unwrap();
    }
    sqlx::query("DELETE FROM tbl_berkas WHERE jenis_dokumen LIKE ?")
        .bind(format!("%{tag}%"))
        .execute(pool)
        .await
        .unwrap();
    let kontrak: Vec<i64> = sqlx::query_scalar(
        "SELECT CAST(id AS SIGNED) FROM tbl_kontrak WHERE kode_paket LIKE 'UJI-BERKAS-MIRROR%'",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let pekerjaan: Vec<i64> = sqlx::query_scalar(
        "SELECT CAST(id AS SIGNED) FROM tbl_pekerjaan WHERE nama_paket LIKE 'UJI Berkas Mirror%'",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let users: Vec<u64> =
        sqlx::query_scalar("SELECT id FROM users WHERE email LIKE 'uji-berkas-mirror-%'")
            .fetch_all(pool)
            .await
            .unwrap();
    for k in &kontrak {
        sqlx::query("DELETE FROM kontrak_pekerjaan WHERE kontrak_id = ?")
            .bind(k)
            .execute(pool)
            .await
            .unwrap();
    }
    for p in &pekerjaan {
        sqlx::query("DELETE FROM kontrak_pekerjaan WHERE pekerjaan_id = ?")
            .bind(p)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM user_pekerjaan WHERE pekerjaan_id = ?")
            .bind(p)
            .execute(pool)
            .await
            .unwrap();
    }
    for u in &users {
        sqlx::query("DELETE FROM user_pekerjaan WHERE user_id = ?")
            .bind(u)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM tbl_audit_logs WHERE user_id = ?")
            .bind(u)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM personal_access_tokens WHERE tokenable_id = ?")
            .bind(u)
            .execute(pool)
            .await
            .unwrap();
    }
    for k in &kontrak {
        sqlx::query("DELETE FROM tbl_kontrak WHERE id = ?")
            .bind(k)
            .execute(pool)
            .await
            .unwrap();
    }
    for p in &pekerjaan {
        sqlx::query("DELETE FROM tbl_pekerjaan WHERE id = ?")
            .bind(p)
            .execute(pool)
            .await
            .unwrap();
    }
    for u in &users {
        sqlx::query("DELETE FROM users WHERE id = ?")
            .bind(u)
            .execute(pool)
            .await
            .unwrap();
    }
}

async fn mirror_user(pool: &MySqlPool, email: &str) -> u64 {
    sqlx::query("DELETE FROM users WHERE email = ?")
        .bind(email)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO users (name, email, password, created_at, updated_at) VALUES ('Uji Mirror', ?, 'x', NOW(), NOW())")
        .bind(email)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query_scalar("SELECT id FROM users WHERE email = ?")
        .bind(email)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn mirror_pekerjaan(pool: &MySqlPool, nama: &str) -> i64 {
    sqlx::query("INSERT INTO tbl_pekerjaan (nama_paket, pagu, is_konsultan, created_at, updated_at) VALUES (?, 0, 1, NOW(), NOW())")
        .bind(nama)
        .execute(pool)
        .await
        .unwrap()
        .last_insert_id() as i64
}

async fn mirror_berkas(
    pool: &MySqlPool,
    pekerjaan_id: i64,
    kontrak_id: Option<i64>,
    jenis: &str,
    by: u64,
) -> i64 {
    sqlx::query("INSERT INTO tbl_berkas (pekerjaan_id, kontrak_id, jenis_dokumen, uploaded_by, created_at, updated_at) VALUES (?, ?, ?, ?, NOW(), NOW())")
        .bind(pekerjaan_id)
        .bind(kontrak_id)
        .bind(jenis)
        .bind(by)
        .execute(pool)
        .await
        .unwrap()
        .last_insert_id() as i64
}

fn mirror_ids(list: &Value) -> Vec<i64> {
    let mut ids: Vec<i64> = list["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["id"].as_i64().unwrap())
        .collect();
    ids.sort_unstable();
    ids
}

fn mirror_find<'v>(list: &'v Value, id: i64) -> &'v Value {
    list["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["id"].as_i64() == Some(id))
        .unwrap_or_else(|| panic!("berkas {id} tidak ada di {list}"))
}

/// Mirror satu sumber: daftar kontrak tanpa duplikat, mirror di pekerjaan
/// anggota lain, otorisasi anggota vs bukan anggota, store/update kontrak_id.
#[tokio::test]
#[ignore = "butuh DATABASE_URL dan migrasi 0033"]
async fn berkas_kontrak_mirror_daftar_dan_otorisasi() {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL belum di-set");
    let pool = MySqlPool::connect(&url).await.unwrap();
    let storage = std::env::temp_dir().join(format!("uji-berkas-mirror-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&storage);
    std::env::set_var("PUBLIC_STORAGE_PATH", &storage);
    let tag = format!("UJI-MIRROR-{}", std::process::id());
    mirror_cleanup(&pool, &tag).await;

    let admin = make_admin(&pool).await;
    let token_admin = auth::login::create_token(&pool, admin, "uji-berkas-mirror")
        .await
        .unwrap();
    // Anggota: tanpa role, hanya ditugaskan ke pekerjaan B. Bukan anggota: tanpa penugasan.
    let member = mirror_user(&pool, "uji-berkas-mirror-anggota@example.test").await;
    let outsider = mirror_user(&pool, "uji-berkas-mirror-luar@example.test").await;
    let token_member = auth::login::create_token(&pool, member, "uji-berkas-mirror")
        .await
        .unwrap();
    let token_outsider = auth::login::create_token(&pool, outsider, "uji-berkas-mirror")
        .await
        .unwrap();

    let a = mirror_pekerjaan(&pool, "UJI Berkas Mirror A").await;
    let b = mirror_pekerjaan(&pool, "UJI Berkas Mirror B").await;
    let c = mirror_pekerjaan(&pool, "UJI Berkas Mirror C").await;
    let kontrak: i64 = sqlx::query("INSERT INTO tbl_kontrak (id_pekerjaan, kode_paket, spk, created_at, updated_at) VALUES (?, ?, NULL, NOW(), NOW())")
        .bind(a)
        .bind(format!("UJI-BERKAS-MIRROR-{}", std::process::id()))
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_id() as i64;
    for p in [a, b] {
        sqlx::query("INSERT INTO kontrak_pekerjaan (kontrak_id, pekerjaan_id, created_at, updated_at) VALUES (?, ?, NOW(), NOW())")
            .bind(kontrak)
            .bind(p)
            .execute(&pool)
            .await
            .unwrap();
    }
    sqlx::query("INSERT INTO user_pekerjaan (user_id, pekerjaan_id, created_at, updated_at) VALUES (?, ?, NOW(), NOW())")
        .bind(member)
        .bind(b)
        .execute(&pool)
        .await
        .unwrap();

    let b_kontrak = mirror_berkas(&pool, a, Some(kontrak), &format!("Kontrak {tag}"), admin).await;
    let b_a = mirror_berkas(&pool, a, None, &format!("BiasaA {tag}"), admin).await;
    let b_b = mirror_berkas(&pool, b, None, &format!("BiasaB {tag}"), admin).await;
    let b_luar = mirror_berkas(&pool, c, None, &format!("Luar {tag}"), admin).await;

    // Daftar kontrak: berkas kontrak + berkas pekerjaan anggota, tanpa
    // duplikat, berkas pekerjaan luar tidak ikut, mirror=false semua.
    let (status, list) = send(
        &pool,
        Method::GET,
        &format!("/api/berkas?kontrak_id={kontrak}&search={tag}&per_page=100"),
        &token_admin,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let mut expected = vec![b_kontrak, b_a, b_b];
    expected.sort_unstable();
    assert_eq!(mirror_ids(&list), expected, "daftar kontrak tanpa duplikat");
    let row = mirror_find(&list, b_kontrak);
    assert_eq!(row["mirror"], false);
    assert_eq!(row["dari_kontrak"], true);
    assert_eq!(row["sumber"], "kontrak");
    assert_eq!(row["kontrak_id"], kontrak);
    assert_eq!(row["pekerjaan"]["id"], a);
    let row = mirror_find(&list, b_b);
    assert_eq!(row["mirror"], false);
    assert_eq!(row["dari_kontrak"], false);
    assert_eq!(row["sumber"], "pekerjaan");
    assert!(row["kontrak_id"].is_null());

    // Daftar pekerjaan anggota lain: berkas sendiri + mirror berkas kontrak.
    let (status, list) = send(
        &pool,
        Method::GET,
        &format!("/api/berkas?pekerjaan_id={b}&search={tag}&per_page=100"),
        &token_admin,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let mut expected = vec![b_kontrak, b_b];
    expected.sort_unstable();
    assert_eq!(mirror_ids(&list), expected);
    let row = mirror_find(&list, b_kontrak);
    assert_eq!(row["mirror"], true);
    assert_eq!(row["dari_kontrak"], true);
    assert_eq!(row["pekerjaan_id"], a, "pekerjaan sumber tetap primer");
    assert_eq!(mirror_find(&list, b_b)["mirror"], false);

    // Di pekerjaan primernya sendiri berkas kontrak bukan mirror.
    let (status, list) = send(
        &pool,
        Method::GET,
        &format!("/api/berkas?pekerjaan_id={a}&search={tag}&per_page=100"),
        &token_admin,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(mirror_find(&list, b_kontrak)["mirror"], false);

    // Daftar global tidak berubah: semua berkas sekali, mirror=false.
    let (status, list) = send(
        &pool,
        Method::GET,
        &format!("/api/berkas?search={tag}&per_page=100"),
        &token_admin,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let mut expected = vec![b_kontrak, b_a, b_b, b_luar];
    expected.sort_unstable();
    assert_eq!(mirror_ids(&list), expected);
    assert!(list["data"]
        .as_array()
        .unwrap()
        .iter()
        .all(|r| r["mirror"] == false));

    // Otorisasi anggota (ditugaskan ke B) vs bukan anggota.
    let (status, list) = send(
        &pool,
        Method::GET,
        &format!("/api/berkas?kontrak_id={kontrak}&search={tag}&per_page=100"),
        &token_member,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert!(mirror_ids(&list).contains(&b_kontrak));
    let (status, list) = send(
        &pool,
        Method::GET,
        &format!("/api/berkas?pekerjaan_id={b}&search={tag}&per_page=100"),
        &token_member,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(mirror_find(&list, b_kontrak)["mirror"], true);
    let (status, shown) = send(
        &pool,
        Method::GET,
        &format!("/api/berkas/{b_kontrak}"),
        &token_member,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    assert_eq!(shown["data"]["kontrak_id"], kontrak);
    assert_eq!(shown["data"]["mirror"], false);

    let (status, _) = send(
        &pool,
        Method::GET,
        &format!("/api/berkas?kontrak_id={kontrak}&search={tag}"),
        &token_outsider,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "bukan anggota kontrak");
    let (status, _) = send(
        &pool,
        Method::GET,
        &format!("/api/berkas/{b_kontrak}"),
        &token_outsider,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, list) = send(
        &pool,
        Method::GET,
        &format!("/api/berkas?pekerjaan_id={b}&search={tag}&per_page=100"),
        &token_outsider,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert!(
        list["data"].as_array().unwrap().is_empty(),
        "tanpa akses pekerjaan yang diminta, mirror tidak bocor: {list}"
    );

    // Relasi berkas pada detail dan media pekerjaan B ikut memuat mirror.
    let (status, detail) = send(
        &pool,
        Method::GET,
        &format!("/api/pekerjaan/{b}"),
        &token_admin,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    let relasi = detail["data"]["berkas"].as_array().unwrap();
    let mirror_row = relasi
        .iter()
        .find(|r| r["id"].as_i64() == Some(b_kontrak))
        .expect("mirror ada di detail pekerjaan B");
    assert_eq!(mirror_row["mirror"], true);
    assert_eq!(mirror_row["kontrak_id"], kontrak);
    assert!(
        mirror_row.get("pekerjaan").is_none(),
        "nested tanpa pekerjaan"
    );
    let (status, media) = send(
        &pool,
        Method::GET,
        &format!("/api/pekerjaan/{b}/media"),
        &token_admin,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{media}");
    assert!(media["berkas"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["id"].as_i64() == Some(b_kontrak) && r["mirror"] == true));

    // Store manual dengan kontrak_id: pekerjaan anggota sah, bukan anggota
    // dan kontrak tidak ada ditolak validasi.
    let pdf = b"%PDF-1.4 uji mirror".to_vec();
    let jenis_manual = format!("Manual {tag}");
    let (status, created) = send(
        &pool,
        Method::POST,
        "/api/berkas",
        &token_admin,
        Some(multipart(
            &[
                ("pekerjaan_id", &b.to_string()),
                ("kontrak_id", &kontrak.to_string()),
                ("jenis_dokumen", &jenis_manual),
            ],
            Some(("manual.pdf", &pdf)),
        )),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    assert_eq!(created["data"]["kontrak_id"], kontrak);
    assert_eq!(created["data"]["dari_kontrak"], true);
    assert_eq!(created["data"]["sumber"], "kontrak");
    assert_eq!(created["data"]["mirror"], false);
    let b_manual = created["data"]["id"].as_i64().unwrap();

    let (status, rejected) = send(
        &pool,
        Method::POST,
        "/api/berkas",
        &token_admin,
        Some(multipart(
            &[
                ("pekerjaan_id", &c.to_string()),
                ("kontrak_id", &kontrak.to_string()),
                ("jenis_dokumen", &jenis_manual),
            ],
            Some(("manual.pdf", &pdf)),
        )),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{rejected}");
    let (status, rejected) = send(
        &pool,
        Method::POST,
        "/api/berkas",
        &token_admin,
        Some(multipart(
            &[
                ("pekerjaan_id", &b.to_string()),
                ("kontrak_id", "999999999"),
                ("jenis_dokumen", &jenis_manual),
            ],
            Some(("manual.pdf", &pdf)),
        )),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{rejected}");

    // Update: kosongkan kontrak_id, pasang lagi, lalu pindah ke pekerjaan
    // bukan anggota dengan kontrak terpasang ditolak.
    let (status, updated) = send(
        &pool,
        Method::POST,
        &format!("/api/berkas/{b_manual}"),
        &token_admin,
        Some(multipart(&[("_method", "PUT"), ("kontrak_id", "")], None)),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert!(updated["data"]["kontrak_id"].is_null());
    assert_eq!(updated["data"]["sumber"], "pekerjaan");
    let (status, updated) = send(
        &pool,
        Method::POST,
        &format!("/api/berkas/{b_manual}"),
        &token_admin,
        Some(multipart(
            &[("_method", "PUT"), ("kontrak_id", &kontrak.to_string())],
            None,
        )),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["data"]["kontrak_id"], kontrak);
    let (status, rejected) = send(
        &pool,
        Method::POST,
        &format!("/api/berkas/{b_manual}"),
        &token_admin,
        Some(multipart(
            &[("_method", "PUT"), ("pekerjaan_id", &c.to_string())],
            None,
        )),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{rejected}");

    // Bulk destroy tetap jalan untuk berkas kontrak.
    let (status, msg) = send(
        &pool,
        Method::DELETE,
        "/api/berkas/bulk",
        &token_admin,
        None,
        Some(serde_json::json!({ "ids": [b_manual] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{msg}");
    assert_eq!(msg["deleted"], 1);

    mirror_cleanup(&pool, &tag).await;
    let _ = std::fs::remove_dir_all(&storage);
}
