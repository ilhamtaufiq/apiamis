//! Tes migrator terhadap MariaDB sungguhan. Membuat DB `apiamis_uji_migrasi*` lalu menghapusnya.
//!
//!     DATABASE_URL=mysql://root@localhost/apiamis?socket=/run/mysqld/mysqld.sock \
//!         cargo test -p api --test migrate_db -- --include-ignored

use sqlx::{mysql::MySqlConnectOptions, Connection, MySqlConnection, MySqlPool, Row};
use std::str::FromStr;

fn base_options() -> MySqlConnectOptions {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL belum di-set");
    MySqlConnectOptions::from_str(&url).expect("DATABASE_URL tidak valid")
}

async fn admin() -> MySqlConnection {
    MySqlConnection::connect_with(&base_options().database("mysql"))
        .await
        .expect("gagal konek sebagai admin")
}

async fn fresh_db(name: &str) -> MySqlPool {
    let mut a = admin().await;
    sqlx::raw_sql(&format!("DROP DATABASE IF EXISTS `{name}`"))
        .execute(&mut a)
        .await
        .unwrap();
    sqlx::raw_sql(&format!(
        "CREATE DATABASE `{name}` CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci"
    ))
    .execute(&mut a)
    .await
    .unwrap();
    MySqlPool::connect_with(base_options().database(name)).await.unwrap()
}

async fn drop_db(name: &str) {
    let mut a = admin().await;
    sqlx::raw_sql(&format!("DROP DATABASE IF EXISTS `{name}`"))
        .execute(&mut a)
        .await
        .unwrap();
}

async fn count(pool: &MySqlPool, sql: &str) -> i64 {
    sqlx::query_scalar::<_, i64>(sql).fetch_one(pool).await.unwrap()
}

#[tokio::test]
#[ignore = "butuh DATABASE_URL"]
async fn fresh_database_gets_baseline_then_is_noop() {
    let name = "apiamis_uji_migrasi";
    let pool = fresh_db(name).await;

    let first = api::migrate::run(&pool).await.unwrap();
    assert!(first.baseline_executed);
    assert!(first.baseline_recorded);
    // Baseline memakai batch 1 untuk 139 riwayat Laravel, jadi migrasi Rust sesudahnya
    // masuk batch MAX(batch) + 1 = 71.
    assert_eq!(first.batch, Some(71));
    // DB kosong: seluruh migrasi Rust (selain baseline) ikut dijalankan.
    let diharapkan: Vec<String> = api::migrate::MIGRATIONS
        .iter()
        .filter(|(n, _)| *n != api::migrate::BASELINE)
        .map(|(n, _)| n.to_string())
        .collect();
    assert_eq!(first.applied, diharapkan);
    // Tabel Lounge ada setelah migrasi; jumlah tabel total tidak diikat supaya tes
    // tidak pecah setiap ada migrasi baru.
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM information_schema.tables WHERE table_schema = DATABASE() \
             AND table_name IN ('tbl_lounge_story', 'tbl_lounge_like', 'tbl_lounge_comment')"
        )
        .await,
        3
    );
    // 139 riwayat Laravel dari baseline + 1 catatan baseline + migrasi Rust sisanya.
    let jumlah_migrasi = 140 + api::migrate::MIGRATIONS.len() as i64 - 1;
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM migrations").await, jumlah_migrasi);

    let second = api::migrate::run(&pool).await.unwrap();
    assert_eq!(second, api::migrate::Report::default());
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM migrations").await, jumlah_migrasi);

    pool.close().await;
    drop_db(name).await;
}

#[tokio::test]
#[ignore = "butuh DATABASE_URL"]
async fn existing_production_schema_only_records_baseline() {
    let name = "apiamis_uji_migrasi_prod";
    let pool = fresh_db(name).await;
    // Simulasi production: schema sudah lengkap dan semua migrasi tercatat,
    // hanya catatan baseline yang belum ada.
    api::migrate::run(&pool).await.unwrap();
    sqlx::query("DELETE FROM migrations WHERE migration = ?")
        .bind(api::migrate::BASELINE)
        .execute(&pool)
        .await
        .unwrap();
    let before = count(&pool, "SELECT COUNT(*) FROM migrations").await;

    let report = api::migrate::run(&pool).await.unwrap();
    assert!(!report.baseline_executed, "baseline tidak boleh dijalankan ulang di production");
    assert!(report.baseline_recorded);
    assert_eq!(report.batch, None, "tidak ada migrasi yang dijalankan");
    assert!(report.applied.is_empty());
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM migrations").await, before + 1);
    let batch: i64 = sqlx::query("SELECT batch FROM migrations WHERE migration = ?")
        .bind(api::migrate::BASELINE)
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
    assert_eq!(batch, 0);

    pool.close().await;
    drop_db(name).await;
}

#[tokio::test]
#[ignore = "butuh DATABASE_URL"]
async fn refuses_database_with_tables_but_no_migrations_table() {
    let name = "apiamis_uji_migrasi_tolak";
    let pool = fresh_db(name).await;
    sqlx::raw_sql("CREATE TABLE tabel_liar (id INT)").execute(&pool).await.unwrap();

    let err = api::migrate::run(&pool).await.unwrap_err();
    assert!(err.to_string().contains("migrations"), "{err}");
    assert_eq!(
        count(&pool, "SELECT COUNT(*) FROM information_schema.tables WHERE table_schema = DATABASE()").await,
        1,
        "tidak boleh ada perubahan"
    );

    pool.close().await;
    drop_db(name).await;
}

#[tokio::test]
#[ignore = "butuh DATABASE_URL"]
async fn baseline_dan_lounge_dijalankan_pada_db_kosong() {
    let name = "apiamis_uji_migrasi_lounge";
    let pool = fresh_db(name).await;

    let report = api::migrate::run(&pool).await.unwrap();
    assert!(report.baseline_executed);
    // Baseline + 0021 Lounge dijalankan sekaligus pada DB kosong.
    assert!(report.applied.iter().any(|m| m == "0021_lounge"), "{:?}", report.applied);

    // Tabel Lounge lengkap dengan kolom unik like dan komentar polimorfik.
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM tbl_lounge_story").await, 0);
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM tbl_lounge_like").await, 0);
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM tbl_lounge_comment").await, 0);

    // Like ganda untuk konten yang sama ditolak unique key.
    sqlx::query("INSERT INTO users (id, name, email) VALUES (1, 'Penguji', 'uji-baseline@example.test')").execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO tbl_lounge_story (id, user_id) VALUES (5, 1)").execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO tbl_lounge_like (user_id, likeable_type, likeable_id, created_at) VALUES (1, 'lounge_story', 5, NOW())")
        .execute(&pool)
        .await
        .unwrap();
    let duplikat = sqlx::query(
        "INSERT INTO tbl_lounge_like (user_id, likeable_type, likeable_id, created_at) VALUES (1, 'lounge_story', 5, NOW())",
    )
    .execute(&pool)
    .await;
    assert!(duplikat.is_err(), "unique key harus menolak like ganda");

    // Hapus story ikut menghapus like (kaskade dari users, bukan dari story; like tanpa FK target).
    sqlx::query("DELETE FROM tbl_lounge_story WHERE id = 5").execute(&pool).await.unwrap();
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM tbl_lounge_like").await, 1);

    pool.close().await;
    drop_db(name).await;
}
