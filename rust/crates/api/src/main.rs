use api::{app, AppState};
use shared::Config;
use std::net::SocketAddr;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() {
    // `.env` root repo Laravel: dicari dari direktori kerja (`rust/`), lalu dari lokasi crate.
    let _ = dotenvy::from_path("../.env");
    let _ = dotenvy::from_path(concat!(env!("CARGO_MANIFEST_DIR"), "/../../../.env"));
    let _ = dotenvy::dotenv();

    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    // Subcommand CLI pengganti `php artisan`. Argumen lain (tanpa subcommand) menjalankan server.
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("migrate") => {
            run_migrate().await;
            return;
        }
        Some("sync-route-permissions") => {
            run_sync_route_permissions(&args[1..]).await;
            return;
        }
        Some("desa-import-population") => {
            run_desa_import_population(&args[1..]).await;
            return;
        }
        Some("blog-assets-cleanup-orphans") => {
            run_blog_assets_cleanup_orphans(&args[1..]).await;
            return;
        }
        Some("regenerate-thumbs") => {
            run_regenerate_thumbs(&args[1..]).await;
            return;
        }
        Some("create-api-key") => {
            run_create_api_key(&args[1..]).await;
            return;
        }
        Some("list-api-keys") => {
            run_list_api_keys().await;
            return;
        }
        Some("revoke-api-key") => {
            run_revoke_api_key(&args[1..]).await;
            return;
        }
        _ => {}
    }

    let config = Config::from_env();
    let addr = SocketAddr::from(([0, 0, 0, 0], config.app_port));

    // Telemetry tahap 1 (metrics + traces). Inert tanpa env METRICS_ADDR /
    // OTEL_EXPORTER_OTLP_ENDPOINT; kegagalan telemetry tidak boleh
    // menjatuhkan server. Listener metrics terpisah dari router publik.
    let (telemetry, exporter) = api::telemetry::init_from_env();
    let metrics_task = telemetry.config().metrics_addr.map(|metrics_addr| {
        let telemetry = telemetry.clone();
        tokio::spawn(async move {
            if let Err(error) = api::telemetry::serve_metrics(telemetry, metrics_addr).await {
                tracing::error!(%metrics_addr, %error, "listener metrics telemetry berhenti");
            }
        })
    });

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .expect("gagal bind port");
    tracing::info!(%addr, env = %config.app_env, "apiamis rust listening");

    // Panaskan model scan dokumen di thread blocking: kegagalan load
    // terlihat di log startup dan /api/health, tanpa menunda server naik
    // dan tanpa menggagalkan fitur lain (endpoint scan membalas 503).
    tokio::task::spawn_blocking(api::scan::panaskan_model);

    let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL belum di-set");
    let pool = db_pool_lazy(&database_url);

    let hasil = axum::serve(
        listener,
        app(
            &config,
            AppState::new(pool, config.app_url.clone()).with_telemetry(telemetry.clone()),
        ),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await;

    // Flush sisa span sebelum proses berhenti; dibatasi waktu agar
    // collector yang macet tidak menahan shutdown.
    telemetry.shutdown_exporter();
    if let Some(exporter) = exporter {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(6), exporter).await;
    }
    if let Some(metrics_task) = metrics_task {
        metrics_task.abort();
    }

    hasil.expect("server berhenti dengan error");
}

async fn run_migrate() {
    let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL belum di-set");
    let pool = sqlx::MySqlPool::connect(&database_url)
        .await
        .expect("gagal konek ke DATABASE_URL");
    match api::migrate::run(&pool).await {
        Ok(r) => tracing::info!(?r, "migrasi selesai"),
        Err(e) => {
            tracing::error!(error = %e, "migrasi gagal");
            std::process::exit(1);
        }
    }
}

/// `apiamis-api create-api-key --name=arsgis --scopes=spam-units:read,peripaan:read [--expires-days=365]`.
/// Kunci asli hanya dicetak sekali di sini; di basis data hanya tersimpan hash-nya.
async fn run_create_api_key(args: &[String]) {
    let name = flag_value(args, "name").unwrap_or_else(|| fail("--name wajib, mis. --name=arsgis"));
    let scopes: Vec<String> = flag_value(args, "scopes")
        .unwrap_or_default()
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let expires_days = flag_value(args, "expires-days")
        .map(|v| v.trim().parse::<i64>().unwrap_or_else(|_| fail("--expires-days harus angka")));
    let pool = connect_db().await;
    match api::public_key::create(&pool, &name, &scopes, expires_days).await {
        Ok((id, key)) => {
            println!("Kunci API dibuat (id {id}). Simpan sekarang, kunci ini tidak bisa ditampilkan lagi:\n\n{key}\n");
        }
        Err(e) => fail(&e),
    }
}

/// `apiamis-api list-api-keys`: daftar kunci tanpa nilai kuncinya.
async fn run_list_api_keys() {
    fn when(t: Option<chrono::DateTime<chrono::Utc>>) -> String {
        t.map_or_else(|| "-".to_string(), |t| t.format("%Y-%m-%d %H:%M UTC").to_string())
    }
    let pool = connect_db().await;
    match api::public_key::list(&pool).await {
        Ok(rows) if rows.is_empty() => println!("Belum ada kunci API."),
        Ok(rows) => {
            for r in rows {
                println!(
                    "id={} nama={} awalan={}… scope={} kedaluwarsa={} dicabut={} terakhir_dipakai={}",
                    r.id,
                    r.name,
                    r.prefix,
                    r.scopes,
                    when(r.expires_at),
                    when(r.revoked_at),
                    when(r.last_used_at)
                );
            }
        }
        Err(e) => fail(&format!("gagal membaca kunci: {e}")),
    }
}

/// `apiamis-api revoke-api-key --id=3`: kunci langsung berhenti berlaku.
async fn run_revoke_api_key(args: &[String]) {
    let id: i64 = flag_value(args, "id")
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or_else(|| fail("--id wajib berupa angka, lihat list-api-keys"));
    let pool = connect_db().await;
    match api::public_key::revoke(&pool, id).await {
        Ok(true) => println!("Kunci {id} dicabut."),
        Ok(false) => fail("kunci tidak ditemukan atau sudah dicabut"),
        Err(e) => fail(&format!("gagal mencabut kunci: {e}")),
    }
}

/// Pool untuk server HTTP. Ukuran dan waktu idle bisa diatur lewat env agar RAM tidak
/// membengkak: setiap koneksi MySQL menyimpan buffer di proses ini dan di server database.
fn db_pool_lazy(database_url: &str) -> sqlx::MySqlPool {
    let max = parse_env("DB_MAX_CONNECTIONS", 5u32).max(1);
    let idle_secs = parse_env("DB_IDLE_TIMEOUT_SECS", 60u64);
    sqlx::mysql::MySqlPoolOptions::new()
        .max_connections(max)
        .min_connections(0)
        .idle_timeout(std::time::Duration::from_secs(idle_secs))
        .connect_lazy(database_url)
        .expect("DATABASE_URL tidak valid")
}

fn parse_env<T: std::str::FromStr>(key: &str, default: T) -> T {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// Koneksi untuk subcommand CLI. Sama dengan `run_migrate`: `DATABASE_URL` wajib.
async fn connect_db() -> sqlx::MySqlPool {
    let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL belum di-set");
    sqlx::MySqlPool::connect(&database_url)
        .await
        .expect("gagal konek ke DATABASE_URL")
}

/// Keluar dengan kode 1 dan pesan di stderr, seperti `return 1` pada command Laravel.
fn fail(message: &str) -> ! {
    eprintln!("{message}");
    std::process::exit(1);
}

/// Nilai `--nama=isi` dari daftar argumen.
fn flag_value(args: &[String], name: &str) -> Option<String> {
    let prefix = format!("--{name}=");
    args.iter()
        .find_map(|a| a.strip_prefix(prefix.as_str()).map(str::to_string))
}

fn has_flag(args: &[String], name: &str) -> bool {
    let flag = format!("--{name}");
    args.iter().any(|a| *a == flag)
}

/// Argumen posisi, yaitu yang tidak diawali `--`.
fn positional(args: &[String]) -> Vec<&String> {
    args.iter().filter(|a| !a.starts_with("--")).collect()
}

/// Setara `php artisan app:sync-route-permissions`. `--clean` menghapus izin, jadi perlu `--yes`.
async fn run_sync_route_permissions(args: &[String]) {
    let prefix = flag_value(args, "prefix").unwrap_or_else(|| "api".to_string());
    let role = flag_value(args, "role").unwrap_or_else(|| "admin".to_string());
    let clean = has_flag(args, "clean");
    if clean && !has_flag(args, "yes") {
        eprintln!(
            "--clean menghapus izin rute yang sudah tidak ada. Tambahkan --yes untuk menjalankan."
        );
        std::process::exit(2);
    }

    let pool = connect_db().await;
    println!("Scanning routes with prefix: {prefix}...");
    match api::route_permissions_sync::sync_cli(&pool, &prefix, &role, clean).await {
        Ok(sum) => {
            if clean && sum.removed > 0 {
                println!("Removed {} stale route permission(s).", sum.removed);
            }
            println!(
                "Done! Scanned {} routes. Created {} new entries.",
                sum.scanned, sum.created
            );
        }
        Err(e) => fail(&e.message),
    }
}

/// Setara `php artisan desa:import-population file [--dry-run]`. Menimpa `jumlah_penduduk`, jadi
/// tanpa `--dry-run` perlu `--yes`.
async fn run_desa_import_population(args: &[String]) {
    let files = positional(args);
    let Some(file) = files.first() else {
        fail("Pakai: desa-import-population <file.xlsx> [--dry-run] [--yes]");
    };
    let dry_run = has_flag(args, "dry-run");
    if !dry_run && !has_flag(args, "yes") {
        eprintln!(
            "Import ini menimpa jumlah_penduduk. Tambahkan --yes, atau --dry-run untuk cek saja."
        );
        std::process::exit(2);
    }
    let path = std::path::Path::new(file.as_str());
    if !path.is_file() {
        fail(&format!("File tidak ditemukan: {file}"));
    }

    let pool = connect_db().await;
    let rep = match api::desa_population::import(&pool, path, dry_run).await {
        Ok(r) => r,
        Err(e) => fail(&e),
    };
    println!("Import penduduk selesai.");
    println!("Rows: {}", rep.rows);
    println!("Matched unik: {}", rep.matched);
    println!("Updated: {}", rep.updated);
    println!("Unmatched: {}", rep.unmatched.len());
    println!("Ambiguous: {}", rep.ambiguous.len());
    for r in rep.unmatched.iter().take(20) {
        println!(
            "UNMATCHED {} / {} = {}",
            r.kecamatan, r.desa, r.jumlah_penduduk
        );
    }
    for r in rep.ambiguous.iter().take(20) {
        println!(
            "AMBIGUOUS {} / {} = {}",
            r.kecamatan, r.desa, r.jumlah_penduduk
        );
    }
}

/// Setara `php artisan blog-assets:cleanup-orphans --hours=24`. Menghapus data, jadi perlu `--yes`.
async fn run_blog_assets_cleanup_orphans(args: &[String]) {
    let hours: i64 = match flag_value(args, "hours") {
        None => 24,
        Some(v) => match v.parse::<i64>() {
            Ok(h) if h >= 0 => h,
            _ => fail("--hours harus bilangan bulat tidak negatif"),
        },
    };
    if !has_flag(args, "yes") {
        eprintln!("Command ini menghapus aset blog yatim beserta berkas medianya. Tambahkan --yes untuk menjalankan.");
        std::process::exit(2);
    }

    let pool = connect_db().await;
    match api::blog_write::cleanup_orphan_assets(&pool, hours).await {
        Ok(n) => println!("Deleted {n} orphan blog assets."),
        Err(e) => fail(&e.message),
    }
}

/// Membuat ulang thumbnail foto yang hilang di disk (koleksi `foto/pekerjaan`).
/// Aman dijalankan ulang: hanya menulis thumbnail yang belum ada, berkas asli tidak diubah.
/// `--dry-run` hanya menghitung.
async fn run_regenerate_thumbs(args: &[String]) {
    let pool = connect_db().await;
    if has_flag(args, "list-missing") {
        list_missing_thumb_originals(&pool).await;
        return;
    }
    let dry_run = has_flag(args, "dry-run");
    match api::media::regenerate_missing_thumbs(&pool, "App\\Models\\Foto", "foto/pekerjaan", dry_run).await {
        Ok(r) => println!(
            "{}: diperiksa {}, sudah ada {}, {} {}, berkas asli hilang {}, gagal {}",
            if dry_run { "DRY-RUN" } else { "SELESAI" },
            r.checked,
            r.present,
            if dry_run { "akan dibuat" } else { "dibuat" },
            r.created,
            r.missing_original,
            r.failed,
        ),
        Err(e) => fail(&e.to_string()),
    }
}

/// `--list-missing`: foto yang berkas aslinya hilang, dengan pekerjaan dan tahun anggaran.
/// Hanya membaca. Tidak menulis apa pun.
async fn list_missing_thumb_originals(pool: &sqlx::MySqlPool) {
    use sqlx::Row;
    let missing = match api::media::missing_originals(pool, "App\\Models\\Foto", "foto/pekerjaan").await {
        Ok(m) => m,
        Err(e) => fail(&e.to_string()),
    };
    println!("media_id\tfoto_id\tpekerjaan_id\tnama_paket\ttahun_anggaran\tfile");
    for (media_id, foto_id, file_name) in &missing {
        let info = sqlx::query(
            "SELECT CAST(f.pekerjaan_id AS SIGNED) AS pekerjaan_id, p.nama_paket, \
             CAST(k.tahun_anggaran AS SIGNED) AS tahun_anggaran \
             FROM tbl_foto f \
             LEFT JOIN tbl_pekerjaan p ON p.id = f.pekerjaan_id \
             LEFT JOIN tbl_kegiatan k ON k.id = p.kegiatan_id \
             WHERE f.id = ?",
        )
        .bind(*foto_id as i64)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten();
        let (pek, nama, tahun) = match info {
            Some(r) => (
                r.try_get::<Option<i64>, _>("pekerjaan_id").ok().flatten().map(|v| v.to_string()).unwrap_or_default(),
                r.try_get::<Option<String>, _>("nama_paket").ok().flatten().unwrap_or_default(),
                r.try_get::<Option<i64>, _>("tahun_anggaran").ok().flatten().map(|v| v.to_string()).unwrap_or_default(),
            ),
            None => (String::new(), "(foto tidak ditemukan)".to_string(), String::new()),
        };
        println!("{media_id}\t{foto_id}\t{pek}\t{nama}\t{tahun}\t{file_name}");
    }
    println!("TOTAL: {} berkas asli hilang", missing.len());
}

async fn shutdown_signal() {
    // Ctrl-C untuk jalan lokal; SIGTERM adalah sinyal berhenti container
    // (Coolify/Docker). Keduanya harus memicu graceful shutdown yang sama
    // agar request berjalan selesai dan exporter telemetry sempat flush.
    #[cfg(unix)]
    {
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("gagal memasang handler SIGTERM");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = sigterm.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
    tracing::info!("shutdown");
}
