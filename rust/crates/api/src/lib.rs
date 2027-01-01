use std::time::Duration;

use axum::{
    extract::DefaultBodyLimit,
    http::{header, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{any, delete, get, patch, post, put},
    Json, Router,
};
use serde_json::{json, Value};
use shared::{ApiError, Config};
pub mod access;
pub mod migrate;
pub mod app_settings;
pub mod app_settings_mail;
pub mod app_settings_backup;
pub mod analytics;
pub mod capaian_bidang;
pub mod audit;
pub mod audit_logs;
pub mod auth_oauth;
pub mod auth_profile;
pub mod auth_routes;
pub mod berita_acara;
pub mod backup_disk;
pub mod berkas;
pub mod berkas_upload_url;
pub mod blog;
pub mod blog_comments;
pub mod blog_write;
pub mod changes;
pub mod checklist;
pub mod checklist_items_write;
pub mod crypt;
pub mod dashboard;
pub mod dashboard_program;
pub mod dashboard_progres;
pub mod penilaian_pengawas;
pub mod desa;
pub mod desa_profile;
pub mod raw_model;
pub mod desa_population;
pub mod rab_analisa;
pub mod rab_ekstrak_pdf;
pub mod desa_write;
pub mod bmd_data;
pub mod suket_data;
pub mod docx_template;
pub mod document_registers;
pub mod document_types_write;
pub mod draft;
pub mod draft_export;
pub mod disclaimer;
pub mod error_logs;
pub mod events;
pub mod format;
pub mod google_drive_backup;
pub mod foto;
pub mod kanban;
pub mod kecamatan;
pub mod kecamatan_write;
pub mod kegiatan;
pub mod kegiatan_role_write;
pub mod kegiatan_write;
pub mod kontrak;
pub mod addendum_paket;
pub mod kontrak_addendum;
pub mod kontrak_document;
pub mod laporan_masa_pemeliharaan;
pub mod nphd;
pub mod nphd_data;
pub mod buku_kontrak;
pub mod kompres_pdf;
pub mod deskew_pdf;
pub mod buku_kontrak_preview;
pub mod kontrak_document_data;
pub mod ringkasan_overrides;
pub mod xlsx_named;
pub mod xlsx_template;
pub mod kontrak_register_gap;
pub mod kontrak_xlsx;
pub mod koordinat;
pub mod lookup;
pub mod mailer;
pub mod maintenance;
pub mod media;
pub mod notifications;
pub mod onlyoffice;
pub mod onlyoffice_editor;
pub mod notify;
pub mod output;
pub mod pagination;
pub mod php;
pub mod penilaian_penyedia;
pub mod pekerjaan;
pub mod pekerjaan_by;
pub mod pekerjaan_checklist_pdf;
pub mod pekerjaan_checklist_write;
pub mod pekerjaan_estimasi;
pub mod pekerjaan_download;
pub mod pekerjaan_import;
pub mod menu_permissions;
pub mod peripaan;
pub mod ocr;
pub mod scan;
pub mod scan_simpan;
pub mod plus;
pub mod plus_kontrak;
pub mod plus_catatan;
pub mod bidang;
pub mod peripaan_kml;
pub mod api_keys_admin;
pub mod public_key;
pub mod public_v1;
pub mod permissions;
pub mod pekerjaan_detail;
pub mod pekerjaan_doc_register;
pub mod pekerjaan_rel;
pub mod pekerjaan_write;
pub mod pengawas_write;
pub mod procurement_docs;
pub mod procurement_html_pdf;
pub mod procurement_spse;
pub mod procurement_push;
pub mod penerima;
pub mod penyedia;
pub mod penyedia_write;
pub mod penyedia_whatsapp;
pub mod whatsapp;
pub mod wa_gateway;
pub mod wa_inbound;
pub mod catatan;
pub mod jadwal_wa;
pub mod progress_estimasi;
pub mod progress_metrics;
pub mod progress_write;
pub mod public_routes;
pub mod quality_insight;
pub mod ratelimit;
pub mod request_context;
pub mod roles;
pub mod search;
pub mod search_index;
pub mod analisa_tabel;
pub mod signature_library;
pub mod sipd_pekerjaan_links;
pub mod sipd_penunjang_realisasi;
pub mod sipd_sync_abaikan;
pub mod route_permission;
pub mod route_permissions;
pub mod route_permissions_sync;
pub mod session;
pub mod storage_guard;
pub mod telemetry;
pub mod sk;
pub mod skp_atasan;
pub mod skp_bukti;
pub mod ai;
pub mod ai_model;
pub mod ai_memory;
pub mod surat;
pub mod penomoran;
pub mod informasi;
pub mod skp_jurnal;
pub mod skp_laporan;
pub mod skp_rhk;
pub mod skp_pptx;
pub mod spam_import;
pub mod spam_terbangun_staging;
pub mod spam_tender_referensi;
pub mod lounge;
pub mod spam_integration;
pub mod spam_kelembagaan;
pub mod spam_units;
pub mod spm_sanitasi;
pub mod spm_sanitasi_capaian;
pub mod spm_sanitasi_excel;
pub mod spm_sanitasi_integration;
pub mod spm_sanitasi_pekerjaan;
pub mod spm_sanitasi_write;
pub mod survey_lokasi;
pub mod survey_tugas;
pub mod tags_write;
pub mod tiket;
pub mod tiket_write;
pub mod tool_pdfs;
pub mod user_drive;
pub mod user_pekerjaan;
pub mod user_pekerjaan_gaps;
pub mod user_pekerjaan_broadcast;
pub mod users;
pub mod users_write;
pub mod usulan_kegiatan;
pub mod validation;
pub mod xlsx_guard;

use tower_http::{
    cors::{AllowHeaders, AllowMethods, AllowOrigin, CorsLayer},
    request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer},
    timeout::TimeoutLayer,
    trace::TraceLayer,
};

/// Origin yang diizinkan, disalin dari `config/cors.php` (Laravel).
const ALLOWED_ORIGINS: &[&str] = &[
    "http://localhost:3000",
    "http://127.0.0.1:3000",
    "http://localhost:5173",
    "http://127.0.0.1:5173",
    "https://localhost:5173",
    "https://127.0.0.1:5173",
    "http://arumanis.test",
    "https://arumanis.test",
    "http://bun.test",
    "https://bun.test",
    "https://arumanis.cianjur.space",
    "https://bun.cianjur.space",
    "https://apiamis.cianjur.space",
    "https://ami.cianjur.space",
    "https://pengawasan.arumanis.cianjur.space",
    "https://sipd-lite.cianjur.space",
    "https://esurvey.cianjur.space",
];

/// State bersama untuk handler yang butuh database.
#[derive(Clone)]
pub struct AppState {
    pub pool: sqlx::MySqlPool,
    /// `APP_URL`, dipakai untuk URL pagination.
    pub app_url: String,
    pub limiter: std::sync::Arc<ratelimit::Limiter>,
    /// Cookie sesi (`arumanis_session`) yang dulu dikelola BFF.
    pub session: session::SessionCookie,
    /// Kanal event real-time Lounge (long-poll).
    pub lounge: std::sync::Arc<lounge::LoungeHub>,
    /// Cache baseline middleware: rule route permission + flag maintenance
    /// (TTL pendek, lihat `request_context`). Token/role tidak di-cache.
    pub baseline_cache: std::sync::Arc<request_context::BaselineCache>,
    /// Telemetry metrics/traces. Mati secara bawaan; proses server
    /// mengaktifkannya dari env lewat `with_telemetry` (lihat telemetry).
    pub telemetry: std::sync::Arc<telemetry::Telemetry>,
}

impl AppState {
    pub fn new(pool: sqlx::MySqlPool, app_url: String) -> Self {
        Self {
            pool,
            app_url,
            limiter: std::sync::Arc::new(ratelimit::Limiter::default()),
            session: session::SessionCookie::from_env(),
            lounge: lounge::LoungeHub::new(),
            baseline_cache: std::sync::Arc::new(request_context::BaselineCache::new()),
            telemetry: telemetry::Telemetry::disabled(),
        }
    }

    pub fn with_telemetry(mut self, telemetry: std::sync::Arc<telemetry::Telemetry>) -> Self {
        self.telemetry = telemetry;
        self
    }
}

/// Memastikan header `Authorization: Bearer <token>` valid. Dipakai handler yang butuh login.
///
/// Bila middleware route permission sudah mengautentikasi token yang sama pada
/// request ini, hasilnya dipakai ulang dari konteks request tanpa query.
/// Jalur tanpa middleware (storage guard, CLI) atau token yang berbeda tetap
/// diautentikasi ke database seperti sebelumnya.
pub async fn require_auth(
    state: &AppState,
    headers: &axum::http::HeaderMap,
) -> Result<auth::AuthUser, ApiError> {
    let token = session::token_from_headers(headers, &state.session)
        .ok_or_else(ApiError::unauthenticated)?;
    if let Some(ctx) = request_context::current() {
        if ctx.matches_token(&token) {
            return Ok(ctx.user);
        }
    }
    auth::authenticate(&state.pool, &token)
        .await
        .map_err(|_| ApiError::unauthenticated())
}

/// Security header di semua respons API (pentest 19 Des 2026). CSP masih
/// report-only; API JSON tidak memuat script, jadi kebijakannya ketat.
async fn security_headers(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let mut res = next.run(req).await;
    let headers = res.headers_mut();
    for (name, value) in [
        ("strict-transport-security", "max-age=31536000; includeSubDomains"),
        ("x-content-type-options", "nosniff"),
        ("x-frame-options", "SAMEORIGIN"),
        ("referrer-policy", "strict-origin-when-cross-origin"),
        ("permissions-policy", "camera=(), microphone=(), geolocation=()"),
        (
            "content-security-policy-report-only",
            "default-src 'none'; frame-ancestors 'self'; base-uri 'none'; form-action 'self'",
        ),
    ] {
        headers
            .entry(name)
            .or_insert_with(|| axum::http::HeaderValue::from_static(value));
    }
    res
}

/// Batas waktu route preview buku kontrak (detik). Pipeline-nya memang
/// panjang: antre semaphore maks 30 detik, konversi ONLYOFFICE berurutan
/// per berkas, gabung lopdf, lalu kompres dengan batas internal 120 detik.
/// Timeout global (default 30 detik) memotongnya di tengah dengan 408,
/// jadi route ini memakai batasnya sendiri.
const TIMEOUT_BUKU_KONTRAK_PREVIEW_SECS: u64 = 600;
/// Batas waktu route simpan buku kontrak (detik): upload hasil gabungan
/// tanpa batas ukuran plus kompres batas internal 120 detik.
const TIMEOUT_BUKU_KONTRAK_SIMPAN_SECS: u64 = 300;
/// Batas waktu route konversi buku kontrak (detik): satu berkas lewat
/// ONLYOFFICE, yang polling konversinya bisa berjalan jauh melewati
/// timeout global untuk dokumen besar.
const TIMEOUT_BUKU_KONTRAK_KONVERSI_SECS: u64 = 300;
/// Batas waktu route kompres berkas individual (detik): antre semaphore
/// kompres maks 30 detik plus kompres batas internal 120 detik.
const TIMEOUT_KOMPRES_BERKAS_SECS: u64 = 300;

/// Layer timeout untuk satu route panjang, status sama dengan timeout global.
fn timeout_route_panjang(detik: u64) -> TimeoutLayer {
    TimeoutLayer::with_status_code(StatusCode::REQUEST_TIMEOUT, Duration::from_secs(detik))
}

/// Gabungkan router biasa dan router route panjang, lalu pasang layer luar
/// bersama. Timeout global hanya membungkus router biasa; route panjang
/// membawa timeout-nya sendiri per route. Layer luar (body limit global,
/// CSRF, CORS, trace, request id, security headers) tetap berlaku untuk
/// keduanya, sama seperti sebelum pemisahan ini.
fn susun_router(
    routes_biasa: Router,
    routes_panjang: Router,
    config: &Config,
    csrf_state: AppState,
) -> Router {
    let telemetry = csrf_state.telemetry.clone();
    routes_biasa
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            Duration::from_secs(config.request_timeout_secs),
        ))
        .merge(routes_panjang)
        .fallback(not_found)
        .layer(DefaultBodyLimit::max(config.body_limit_bytes))
        // CSRF untuk cookie `arumanis_token`. Di dalam CORS agar 401 tetap membawa header CORS.
        .layer(axum::middleware::from_fn_with_state(
            csrf_state,
            session::reject_cookie_csrf,
        ))
        .layer(cors_layer())
        .layer(TraceLayer::new_for_http())
        .layer(PropagateRequestIdLayer::x_request_id())
        .layer(SetRequestIdLayer::x_request_id(MakeRequestUuid))
        .layer(axum::middleware::from_fn(security_headers))
        // Telemetry paling luar agar durasi/status yang dicatat adalah
        // hasil akhir. Inert bila env telemetry tidak di-set (lihat
        // modul telemetry); label route memakai template, bukan URI.
        .layer(axum::middleware::from_fn_with_state(
            telemetry,
            telemetry::middleware,
        ))
}

/// Router utama. Dipisah dari `main` supaya bisa diuji tanpa membuka port.
pub fn app(config: &Config, state: AppState) -> Router {
    let permission_state = state.clone();
    let maintenance_state = state.clone();
    let permission_state_panjang = state.clone();
    let maintenance_state_panjang = state.clone();
    let csrf_state = state.clone();
    let routes_biasa = Router::new()
        // Sama seperti `health: '/up'` di bootstrap/app.php (Laravel).
        .route("/", get(root))
        .route("/up", get(up))
        // Guard berkas media: klasifikasi publik/privat + otorisasi per
        // koleksi (lihat storage_guard). Inert di produksi selama Apache
        // masih meng-alias /storage statis; cutover adalah PR terpisah.
        .route(
            "/storage/{media_id}/{file}",
            get(storage_guard::serve),
        )
        .route(
            "/storage/{media_id}/conversions/{file}",
            get(storage_guard::serve_conversion),
        )
        .route("/api/health", get(health))
        .route("/api/kecamatan", get(kecamatan::index))
        .route("/api/kecamatan", post(kecamatan_write::store))
        .route(
            "/api/kecamatan/{id}",
            get(kecamatan::show)
                .put(kecamatan_write::update)
                .patch(kecamatan_write::update)
                .delete(kecamatan_write::destroy),
        )
        .route("/api/desa", get(desa::index))
        .route("/api/rab/analisa", post(rab_analisa::analisa_rab).layer(rab_analisa::body_limit()))
        .route(
            "/api/rab/ekstrak-pdf",
            post(rab_ekstrak_pdf::ekstrak_pdf).layer(rab_ekstrak_pdf::body_limit()),
        )
        .route("/api/desa", post(desa_write::store))
        .route(
            "/api/desa/{id}",
            get(desa::show)
                .put(desa_write::update)
                .patch(desa_write::update)
                .delete(desa_write::destroy),
        )
        .route("/api/desa/{id}/profile", get(desa_profile::profile))
        .route("/api/desa/{id}/peta", get(desa_profile::peta))
        .route("/api/desa/kecamatan/{id}", get(desa_write::by_kecamatan))
        .route("/api/kegiatan", get(kegiatan::index))
        .route("/api/kegiatan", post(kegiatan_write::store))
        .route(
            "/api/kegiatan/{id}",
            get(kegiatan::show)
                .put(kegiatan_write::update)
                .patch(kegiatan_write::update)
                .delete(kegiatan_write::destroy),
        )
        .route("/api/kegiatan/tahun/{tahun}", get(kegiatan_write::by_tahun))
        .route(
            "/api/kegiatan-role",
            get(kegiatan_role_write::index).post(kegiatan_role_write::store),
        )
        .route("/api/kegiatan-role/{id}", delete(kegiatan_role_write::destroy))
        // User-pekerjaan (UserPekerjaanController). Rute statis didaftarkan terpisah dari `{id}`.
        .route(
            "/api/user-pekerjaan",
            get(user_pekerjaan::index).post(user_pekerjaan::store),
        )
        .route("/api/user-pekerjaan/{id}", delete(user_pekerjaan::destroy))
        .route("/api/user-pekerjaan/user/{userId}", get(user_pekerjaan::by_user))
        .route(
            "/api/user-pekerjaan/pekerjaan/{pekerjaanId}",
            get(user_pekerjaan::by_pekerjaan),
        )
        .route(
            "/api/user-pekerjaan/available-users",
            get(user_pekerjaan::available_users),
        )
        .route(
            "/api/user-pekerjaan/completeness-gaps",
            get(user_pekerjaan::completeness_gaps),
        )
        .route(
            "/api/user-pekerjaan/broadcast-reminders",
            post(user_pekerjaan_broadcast::broadcast_reminders),
        )
        .route(
            "/api/pengawas",
            get(pengawas_write::index).post(pengawas_write::store),
        )
        .route("/api/pengawas/statistics", get(pengawas_write::statistics))
        .route(
            "/api/users",
            get(users_write::index).post(users_write::store),
        )
        .route(
            "/api/users/{id}/whatsapp/kirim",
            post(wa_gateway::kirim_ke_user),
        )
        .route(
            "/api/users/{id}",
            get(users_write::show)
                .put(users_write::update)
                .patch(users_write::update)
                .delete(users_write::destroy),
        )
        .route("/api/koordinat/validate", post(koordinat::validate_endpoint))
        .route("/api/progress/pekerjaan/{id}", get(progress_write::report).post(progress_write::store))
        .route(
            "/api/pengawas/{id}",
            get(pengawas_write::show)
                .put(pengawas_write::update)
                .patch(pengawas_write::update)
                .delete(pengawas_write::destroy),
        )
        .route("/api/auth/login", post(auth_routes::login))
        .route("/api/auth/handoff", post(auth_oauth::create_handoff))
        .route("/api/auth/handoff/exchange", post(auth_oauth::exchange_handoff))
        .route("/api/auth/google", get(auth_oauth::redirect_to_google))
        .route(
            "/api/auth/google/native",
            get(auth_oauth::native_config).post(auth_oauth::native_login),
        )
        .route(
            "/api/auth/google/callback",
            get(auth_oauth::handle_google_callback),
        )
        .route("/api/auth/me", get(auth_routes::me))
        .route("/api/user", get(users_write::me_raw))
        .route("/api/berkas/{id}/export-pdf", get(onlyoffice::berkas_export_pdf))
        .route("/api/onlyoffice/media/{id}/download", get(onlyoffice::media_download))
        .route("/api/onlyoffice/media/{id}/config", get(onlyoffice_editor::config))
        .route("/api/onlyoffice/callback", post(onlyoffice_editor::callback))
        .route("/api/onlyoffice/health", get(onlyoffice_editor::health))
        .route("/api/onlyoffice/temp/{file}", get(onlyoffice::temp_download))
        .route(
            "/api/berita-acara/sequence",
            get(berita_acara::get_sequence).post(berita_acara::update_sequence),
        )
        .route("/api/audit-logs", get(audit_logs::index))
        .route("/api/audit-logs/{id}", get(audit_logs::show))
        .route(
            "/api/sipd-pekerjaan-links",
            get(sipd_pekerjaan_links::index)
                .put(sipd_pekerjaan_links::upsert)
                .delete(sipd_pekerjaan_links::destroy),
        )
        .route(
            "/api/sipd-penunjang-realisasi",
            get(sipd_penunjang_realisasi::index).post(sipd_penunjang_realisasi::store),
        )
        .route(
            "/api/sipd-penunjang-realisasi/ringkasan",
            get(sipd_penunjang_realisasi::ringkasan),
        )
        .route(
            "/api/sipd-penunjang-realisasi/{id}",
            put(sipd_penunjang_realisasi::update).delete(sipd_penunjang_realisasi::destroy),
        )
        .route(
            "/api/sipd-sync-abaikan",
            get(sipd_sync_abaikan::index).post(sipd_sync_abaikan::store),
        )
        .route(
            "/api/sipd-sync-abaikan/{id}",
            delete(sipd_sync_abaikan::destroy),
        )
        .route(
            "/api/signature-libraries",
            get(signature_library::index).post(signature_library::store),
        )
        .route(
            "/api/signature-libraries/{id}",
            delete(signature_library::destroy),
        )
        .route(
            "/api/peripaan",
            get(peripaan::index)
                .post(peripaan::store)
                .layer(DefaultBodyLimit::max(foto::BODY_LIMIT)),
        )
        .route(
            "/api/peripaan/{id}",
            get(peripaan::show).delete(peripaan::destroy),
        )
        // Survei lokasi (SurveyLokasiController). `stats` statis, jadi tidak tertangkap `{id}`.
        .route("/api/survey-lokasi/stats", get(survey_lokasi::stats))
        .route(
            "/api/survey-lokasi",
            get(survey_lokasi::index)
                .post(survey_lokasi::store)
                .layer(DefaultBodyLimit::max(foto::BODY_LIMIT)),
        )
        .route(
            "/api/survey-lokasi/{id}",
            get(survey_lokasi::show)
                .put(survey_lokasi::update)
                .patch(survey_lokasi::update)
                .delete(survey_lokasi::destroy)
                .layer(DefaultBodyLimit::max(foto::BODY_LIMIT)),
        )
        .route(
            "/api/survey-lokasi/{id}/verifikasi",
            post(survey_lokasi::verifikasi).layer(DefaultBodyLimit::max(foto::BODY_LIMIT)),
        )
        .route(
            "/api/ocr/ekstrak",
            post(ocr::ekstrak).layer(DefaultBodyLimit::max(ocr::BODY_LIMIT)),
        )
        .route(
            "/api/ocr/tesseract",
            post(ocr::tesseract).layer(DefaultBodyLimit::max(ocr::TESSERACT_BODY_LIMIT)),
        )
        .route(
            "/api/survey-lokasi/{id}/foto",
            post(survey_lokasi::upload_foto).layer(DefaultBodyLimit::max(foto::BODY_LIMIT)),
        )
        .route("/api/survey-lokasi/{id}/foto/{media_id}", delete(survey_lokasi::delete_foto))
        // Tugas survei (SurveyTugasController). Mutasi di-guard `role:admin` di handler.
        .route(
            "/api/survey-tugas",
            get(survey_tugas::index).post(survey_tugas::store),
        )
        .route(
            "/api/survey-tugas/{id}",
            get(survey_tugas::show)
                .put(survey_tugas::update)
                .patch(survey_tugas::update)
                .delete(survey_tugas::destroy),
        )
        // Jurnal kegiatan SKP (modul baru, tidak ada di Laravel). Data selalu milik pengguna yang login.
        .route("/api/skp/jurnal", get(skp_jurnal::index).post(skp_jurnal::store))
        .route(
            "/api/skp/jurnal/{id}",
            put(skp_jurnal::update).delete(skp_jurnal::destroy),
        )
        .route(
            "/api/skp/jurnal/{id}/foto",
            post(skp_jurnal::upload_foto).layer(DefaultBodyLimit::max(skp_jurnal::BODY_LIMIT)),
        )
        .route(
            "/api/skp/jurnal/{id}/foto/{media_id}",
            delete(skp_jurnal::delete_foto),
        )
        .route("/api/skp/rhk", get(skp_rhk::index).put(skp_rhk::update))
        .route("/api/wa/webhook", post(wa_inbound::webhook))
        .route("/api/catatan", get(catatan::index).post(catatan::store))
        .route("/api/catatan/{id}", axum::routing::put(catatan::update).delete(catatan::destroy))
        .route("/api/surat", get(surat::index).post(surat::store))
        .route("/api/penomoran", get(penomoran::index))
        .route("/api/penomoran/ambil", post(penomoran::ambil))
        .route("/api/penomoran/manual", post(penomoran::manual))
        .route("/api/penomoran/{id}/batal", post(penomoran::batal))
        .route("/api/informasi", get(informasi::index).post(informasi::store))
        .route(
            "/api/informasi/{id}",
            get(informasi::show).put(informasi::update).delete(informasi::destroy),
        )
        .route("/api/surat/pratinjau", get(surat::pratinjau_nomor))
        .route("/api/surat/jenis", post(surat::store_jenis))
        .route(
            "/api/surat/{id}",
            get(surat::show).put(surat::update).delete(surat::destroy),
        )
        .route("/api/skp/laporan.pptx", get(skp_laporan::export))
        .route("/api/skp/atasan", get(skp_atasan::index).put(skp_atasan::update))
        .route(
            "/api/skp/bukti",
            get(skp_bukti::index).post(skp_bukti::upload).layer(DefaultBodyLimit::max(skp_bukti::BODY_LIMIT)),
        )
        .route("/api/skp/bukti/foto/{media_id}", delete(skp_bukti::delete_foto))
        // Unit SPAM (SpamUnitController), termasuk impor.
        .route(
            "/api/spam-units/import",
            post(spam_import::import).layer(DefaultBodyLimit::max(spam_import::BODY_LIMIT)),
        )
        // Staging SPAM terbangun (admin): impor dari data raw, pemetaan manual, lalu terapkan ke unit SPAM.
        .route(
            "/api/spam-tender-referensi/import",
            post(spam_tender_referensi::import).layer(DefaultBodyLimit::max(spam_tender_referensi::BODY_LIMIT)),
        )
        .route("/api/spam-units/{id}/tender-referensi", get(spam_tender_referensi::index_unit))
        // Lounge: story bebas, like, dan komentar. Tanpa rate limit khusus.
        .route(
            "/api/lounge/story",
            get(lounge::index).post(lounge::store).layer(DefaultBodyLimit::max(lounge::BODY_LIMIT)),
        )
        .route(
            "/api/lounge/story/{id}",
            patch(lounge::update)
                .put(lounge::update)
                .delete(lounge::destroy),
        )
        .route("/api/lounge/story/{id}/restore", post(lounge::restore))
        .route(
            "/api/lounge/story/{id}/resolved",
            put(lounge::resolved).patch(lounge::resolved),
        )
        .route("/api/lounge/like", post(lounge::toggle_like))
        .route("/api/lounge/reaction", post(lounge::toggle_reaction))
        .route("/api/lounge/mention-users", get(lounge::mention_users))
        .route(
            "/api/lounge/presence",
            get(lounge::presence_index).post(lounge::presence_heartbeat),
        )
        .route("/api/lounge/counts", get(lounge::counts))
        .route("/api/lounge/events", get(lounge::events))
        .route("/api/lounge/comment", get(lounge::comment_index).post(lounge::comment_store))
        .route(
            "/api/lounge/comment/{id}",
            patch(lounge::comment_update)
                .put(lounge::comment_update)
                .delete(lounge::comment_destroy),
        )
        .route(
            "/api/lounge/comment/{id}/restore",
            post(lounge::comment_restore),
        )
        .route("/api/spam-tender-referensi/terapkan-anggaran", post(spam_tender_referensi::terapkan_anggaran))
        .route("/api/penilaian-penyedia", get(penilaian_penyedia::index))
        .route("/api/spam-terbangun/staging", get(spam_terbangun_staging::index))
        .route("/api/spam-terbangun/staging/apply", post(spam_terbangun_staging::apply))
        .route("/api/spam-terbangun/staging/{id}/map", post(spam_terbangun_staging::map_row))
        .route("/api/public/informasi", get(informasi::public_index))
        .route("/api/public/spam-units/stats", get(spam_units::public_stats))
        .route("/api/public/spam-units/map-stats", get(spam_units::public_map_stats))
        .route(
            "/api/public/spam-units/map-stats/series",
            get(spam_units::public_map_stats_series),
        )
        // Layanan lain (mis. arsgis) dengan kunci API `X-API-Key`; bukan untuk pengguna. Lihat `public_v1`.
        .route("/api/admin/api-keys", get(api_keys_admin::index).post(api_keys_admin::store))
        .route("/api/admin/api-keys/{id}/revoke", post(api_keys_admin::revoke))
        .route("/api/admin/api-keys/{id}", patch(api_keys_admin::update_scopes))
        .route("/api/public/v1/spam-units", get(public_v1::spam_units_index))
        .route("/api/public/v1/peripaan", get(public_v1::peripaan_index))
        .route("/api/public/v1/pekerjaan", get(public_v1::pekerjaan_index))
        .route("/api/spam-units/stats", get(spam_units::stats))
        .route("/api/spam-units/stats/series", get(spam_units::stats_series))
        .route(
            "/api/spam-units/integration/output-options",
            get(spam_units::integration_output_options),
        )
        .route("/api/spam-units/integration", get(spam_units::integration))
        .route(
            "/api/spam-units/integration/desa/{desaId}",
            get(spam_units::integration_by_desa),
        )
        .route("/api/spam-units/air-minum-pekerjaan", get(spam_units::air_minum_pekerjaan))
        .route(
            "/api/spam-units/{unitSpam}/pekerjaan",
            post(spam_units::attach_pekerjaan),
        )
        .route(
            "/api/spam-units/{unitSpam}/pekerjaan/{pekerjaanId}",
            delete(spam_units::detach_pekerjaan),
        )
        .route(
            "/api/spam-units/{unitSpam}/sync-pekerjaan",
            post(spam_units::sync_pekerjaan),
        )
        .route(
            "/api/spam-units/{unitSpam}/achievements",
            post(spam_units::add_achievement),
        )
        .route("/api/spam-units/{unitSpam}/budgets", post(spam_units::add_budget))
        .route(
            "/api/spam-units/{unitSpam}/budgets/{budgetId}",
            delete(spam_units::delete_budget),
        )
        .route(
            "/api/spam-units",
            get(spam_units::index).post(spam_units::store),
        )
        .route(
            "/api/spam-units/{id}",
            get(spam_units::show)
                .put(spam_units::update)
                .patch(spam_units::update)
                .delete(spam_units::destroy),
        )
        // Izin menu (MenuPermissionController). `user/menus` dua segmen, tidak bertabrakan dengan `{id}`.
        .route(
            "/api/menu-permissions/user/menus",
            get(menu_permissions::get_user_menus),
        )
        .route(
            "/api/menu-permissions",
            get(menu_permissions::index).post(menu_permissions::store),
        )
        .route(
            "/api/menu-permissions/{id}",
            get(menu_permissions::show)
                .put(menu_permissions::update)
                .patch(menu_permissions::update)
                .delete(menu_permissions::destroy),
        )
        .route("/api/roles", get(roles::index).post(roles::store))
        .route(
            "/api/permissions",
            get(permissions::index).post(permissions::store),
        )
        .route(
            "/api/permissions/{id}",
            get(permissions::show)
                .put(permissions::update)
                .patch(permissions::update)
                .delete(permissions::destroy),
        )
        .route(
            "/api/roles/{id}",
            get(roles::show)
                .put(roles::update)
                .patch(roles::update)
                .delete(roles::destroy),
        )
        .route(
            "/api/route-permissions/check-access",
            post(route_permissions::check),
        )
        .route(
            "/api/route-permissions/rules",
            get(route_permissions::rules),
        )
        .route(
            "/api/route-permissions/user/accessible",
            get(route_permissions::accessible),
        )
        .route(
            "/api/route-permissions/sync",
            post(route_permissions_sync::sync),
        )
        .route(
            "/api/route-permissions",
            get(route_permissions::index).post(route_permissions::store),
        )
        .route(
            "/api/route-permissions/{id}",
            get(route_permissions::show)
                .put(route_permissions::update)
                .patch(route_permissions::update)
                .delete(route_permissions::destroy),
        )
        .route("/api/auth/logout", post(auth_routes::logout))
        .route("/api/auth/sync-token", post(auth_routes::sync_token))
        // Profil, avatar, dan impersonasi (AuthController). Impersonasi hanya admin: role dicek ulang di handler.
        .route("/api/auth/profile", put(auth_profile::update_profile))
        .route(
            "/api/auth/avatar",
            post(auth_profile::upload_avatar)
                .layer(DefaultBodyLimit::max(auth_profile::AVATAR_BODY_LIMIT))
                .delete(auth_profile::delete_avatar),
        )
        // `stop` harus didaftarkan sebelum `{user}` agar tidak diurai sebagai id user.
        .route(
            "/api/auth/impersonate/stop",
            post(auth_profile::stop_impersonation),
        )
        .route(
            "/api/auth/impersonate/{user}",
            post(auth_profile::impersonate),
        )
        .route(
            "/api/app-settings",
            get(lookup::index)
                .post(app_settings::store)
                .layer(DefaultBodyLimit::max(app_settings::BODY_LIMIT)),
        )
        .route(
            "/api/app-settings/maintenance",
            get(lookup::maintenance_status),
        )
        .route(
            "/api/app-settings/storage-stats",
            get(app_settings::storage_stats),
        )
        .route(
            "/api/app-settings/kontrak-templates",
            get(app_settings::kontrak_templates),
        )
        .route(
            "/api/app-settings/kontrak-templates/{key}/download",
            get(app_settings::download_kontrak_template),
        )
        .route(
            "/api/app-settings/backups/google-drive/status",
            get(google_drive_backup::status),
        )
        .route(
            "/api/app-settings/backups/google-drive/connect",
            get(google_drive_backup::connect),
        )
        .route(
            "/api/app-settings/backups/google-drive",
            delete(google_drive_backup::disconnect),
        )
        .route(
            "/api/app-settings/backups/google-drive/callback",
            get(google_drive_backup::callback),
        )
        .route(
            "/api/app-settings/backups/google-drive/jobs/{job_id}",
            get(google_drive_backup::show_upload_job).delete(google_drive_backup::cancel_upload_job),
        )
        .route(
            "/api/app-settings/backups/{filename}/google-drive",
            post(google_drive_backup::upload),
        )
        .route(
            "/api/app-settings/test-mail-connection",
            post(app_settings_mail::test_mail_connection),
        )
        .route(
            "/api/app-settings/mail-templates",
            get(app_settings_mail::mail_templates_index).post(app_settings_mail::mail_templates_store),
        )
        .route(
            "/api/app-settings/mail-templates/{key}/test",
            post(app_settings_mail::mail_template_test),
        )
        .route("/api/backup-disks", get(backup_disk::index))
        .route("/api/backup-disks/{disk}/entries", get(backup_disk::entries))
        .route("/api/backup-disks/{disk}/download", get(backup_disk::download))
        .route("/api/app-settings/backups", get(app_settings::backups_index))
        .route(
            "/api/app-settings/backups",
            post(app_settings_backup::backup_store),
        )
        .route(
            "/api/app-settings/backups/jobs/{job_id}",
            axum::routing::delete(app_settings_backup::backup_cancel_job),
        )
        .route(
            "/api/app-settings/backups/restore",
            post(app_settings_backup::backup_restore)
                .layer(DefaultBodyLimit::max(app_settings_backup::RESTORE_BODY_LIMIT)),
        )
        .route(
            "/api/app-settings/backups/s3/test",
            post(app_settings_backup::backup_test_s3),
        )
        .route(
            "/api/app-settings/backups/jobs/{job_id}",
            get(app_settings::backup_show_job),
        )
        .route(
            "/api/app-settings/backups/{filename}",
            get(app_settings::backup_download).delete(app_settings::backup_destroy),
        )
        .route("/api/tags", get(lookup::tags_index).post(tags_write::store))
        .route(
            "/api/tags/{id}",
            get(lookup::tags_show)
                .put(tags_write::update)
                .patch(tags_write::update)
                .delete(tags_write::destroy),
        )
        .route(
            "/api/document-types",
            get(lookup::document_types_index).post(document_types_write::store_type),
        )
        .route(
            "/api/laporan/masa-pemeliharaan",
            get(laporan_masa_pemeliharaan::index),
        )
        .route(
            "/api/document-registers",
            get(document_registers::index).post(document_registers::store),
        )
        .route(
            "/api/document-registers/{id}",
            put(document_registers::update)
                .patch(document_registers::update)
                .delete(document_registers::destroy),
        )
        .route(
            "/api/document-types/{id}",
            put(document_types_write::update_type)
                .patch(document_types_write::update_type)
                .delete(document_types_write::destroy_type),
        )
        .route("/api/penyedia", get(penyedia::index).post(penyedia_write::store))
        .route("/api/penyedia/{id}/whatsapp", get(penyedia_whatsapp::index).post(penyedia_whatsapp::store))
        .route("/api/penyedia/{id}/whatsapp/{wa_id}", axum::routing::delete(penyedia_whatsapp::destroy))
        .route(
            "/api/pekerjaan",
            get(pekerjaan::index).post(pekerjaan_write::store),
        )
        .route(
            "/api/pekerjaan/{id}",
            get(pekerjaan::show)
                .put(pekerjaan_write::update)
                .patch(pekerjaan_write::update)
                .delete(pekerjaan_write::destroy),
        )
        // Segmen statis (kecamatan, desa, kegiatan, stats, media) mengalahkan `{id}`.
        .route(
            "/api/pekerjaan/document-register",
            get(pekerjaan_doc_register::index),
        )
        .route("/api/pekerjaan/kecamatan/{kecamatanId}", get(pekerjaan_by::by_kecamatan))
        .route(
            "/api/pekerjaan/kecamatan/{kecamatanId}/desa/{desaId}",
            get(pekerjaan_by::by_kecamatan_desa),
        )
        .route("/api/pekerjaan/desa/{desaId}", get(pekerjaan_by::by_desa))
        .route("/api/pekerjaan/kegiatan/{kegiatanId}", get(pekerjaan_by::by_kegiatan))
        .route(
            "/api/pekerjaan/stats/pagu-kecamatan/{kecamatanId}",
            get(pekerjaan_by::pagu_by_kecamatan),
        )
        .route(
            "/api/pekerjaan/stats/pagu-kegiatan/{kegiatanId}",
            get(pekerjaan_by::pagu_by_kegiatan),
        )
        .route("/api/pekerjaan/{id}/media", get(pekerjaan_by::media))
        .route(
            "/api/pekerjaan/{id}/progress-estimasi",
            get(pekerjaan_estimasi::show).put(pekerjaan_estimasi::update),
        )
        // Sebelum `/api/pekerjaan/{id}`: segmen statis `import` dan `template`.
        .route("/api/pekerjaan/import", post(pekerjaan_import::import))
        .route("/api/pekerjaan/import/template", get(pekerjaan_import::download_template))
        .route(
            "/api/pekerjaan/{id}/download-all-berkas",
            get(pekerjaan_download::download_all_berkas),
        )
        .route(
            "/api/foto",
            get(foto::index)
                .post(foto::store)
                .layer(DefaultBodyLimit::max(foto::BODY_LIMIT)),
        )
        // Sebelum `/api/foto/{id}`: segmen statis menang atas parameter.
        .route("/api/foto/bulk", delete(foto::bulk_destroy))
        .route(
            "/api/foto/{id}",
            get(foto::show)
                .put(foto::update)
                .patch(foto::update)
                .post(foto::update_post)
                .delete(foto::destroy)
                .layer(DefaultBodyLimit::max(foto::BODY_LIMIT)),
        )
        // Rute statis (summary, rekap, pekerjaan/...) didaftarkan sebelum `/api/penerima/{id}`.
        // Berkas: `quick-share` masih di Laravel. `export-pdf` memakai ONLYOFFICE.
        .route("/api/berkas/jenis-dokumen", get(berkas::jenis_dokumen))
        .route("/api/berkas/upload-from-url", post(berkas_upload_url::upload_from_url))
        .route("/api/berkas/bulk", delete(berkas::bulk_destroy))
        .route(
            "/api/berkas",
            get(berkas::index)
                .post(berkas::store)
                .layer(DefaultBodyLimit::max(foto::BODY_LIMIT)),
        )
        .route(
            "/api/berkas/{id}",
            get(berkas::show)
                .put(berkas::update)
                .patch(berkas::update)
                .post(berkas::update_post)
                .delete(berkas::destroy)
                .layer(DefaultBodyLimit::max(foto::BODY_LIMIT)),
        )
        .route("/api/draft-pekerjaan", get(draft::index).post(draft::store))
        .route("/api/draft-pekerjaan/export/excel", get(draft_export::export_excel))
        .route(
            "/api/draft-pekerjaan/{id}",
            get(draft::show)
                .put(draft::update)
                .patch(draft::update)
                .delete(draft::destroy),
        )
        .route("/api/output", get(output::index).post(output::store))
        .route("/api/output/summary", get(output::summary))
        .route(
            "/api/output/{id}",
            get(output::show)
                .put(output::update)
                .patch(output::update)
                .delete(output::destroy),
        )
        .route("/api/penerima", get(penerima::index).post(penerima::store))
        .route("/api/penerima/summary", get(penerima::summary))
        .route("/api/penerima/rekap", get(penerima::rekap))
        .route("/api/penerima/verify-pin", post(penerima::verify_pin))
        .route(
            "/api/penerima/pekerjaan/{pekerjaan_id}",
            get(penerima::by_pekerjaan),
        )
        .route(
            "/api/penerima/pekerjaan/{pekerjaan_id}/stats/komunal",
            get(penerima::komunal_count),
        )
        .route(
            "/api/penerima/{id}",
            get(penerima::show)
                .put(penerima::update)
                .patch(penerima::update)
                .delete(penerima::destroy),
        )
        .route(
            "/api/sk",
            get(sk::index)
                .post(sk::store)
                .layer(DefaultBodyLimit::max(sk::BODY_LIMIT)),
        )
        .route(
            "/api/sk/{id}",
            get(sk::show)
                .put(sk::update)
                .patch(sk::update)
                .post(sk::update_post)
                .delete(sk::destroy)
                .layer(DefaultBodyLimit::max(sk::BODY_LIMIT)),
        )
        .route(
            "/api/penyedia/{id}",
            get(penyedia::show)
                .post(penyedia_write::update_post)
                .put(penyedia_write::update)
                .patch(penyedia_write::update)
                .delete(penyedia_write::destroy),
        )
        .route("/api/data-quality/stats", get(quality_insight::stats))
        .route("/api/data-quality/items", get(quality_insight::items))
        .route("/api/data-quality/action-inbox", get(quality_insight::action_inbox))
        .route("/api/client-error-reports", post(quality_insight::store))
        // Rute `/bulk/...` dan `/empty` didaftarkan eksplisit. Segmen statis mengalahkan `{errorLog}` di Axum.
        .route("/api/error-logs", get(error_logs::index))
        .route("/api/error-logs/bulk/resolve", post(error_logs::bulk_resolve))
        .route("/api/error-logs/bulk/reopen", post(error_logs::bulk_reopen))
        .route("/api/error-logs/bulk/delete", post(error_logs::bulk_destroy))
        .route("/api/error-logs/bulk", delete(error_logs::bulk_destroy))
        .route(
            "/api/error-logs/empty",
            post(error_logs::destroy_all).delete(error_logs::destroy_all),
        )
        .route("/api/error-logs/{errorLog}", get(error_logs::show))
        .route("/api/error-logs/{errorLog}/resolve", post(error_logs::resolve))
        .route("/api/error-logs/{errorLog}/reopen", post(error_logs::reopen))
        .route("/api/tiket", get(tiket::index).post(tiket_write::store))
        // Rute statis `bulk-update` didaftarkan sebelum `/{id}`.
        .route("/api/tiket/bulk-update", post(tiket_write::bulk_update))
        .route(
            "/api/tiket/{id}",
            get(tiket::show)
                .put(tiket_write::update)
                .patch(tiket_write::update)
                .delete(tiket_write::destroy),
        )
        .route("/api/tiket/{id}/comments", post(tiket_write::store_comment))
        .route(
            "/api/checklist-items",
            get(checklist::items_index).post(checklist_items_write::store),
        )
        .route(
            "/api/checklist-items/reorder",
            post(checklist_items_write::reorder),
        )
        .route(
            "/api/checklist-items/{id}",
            get(checklist::items_show)
                .put(checklist_items_write::update)
                .patch(checklist_items_write::update)
                .delete(checklist_items_write::destroy),
        )
        .route("/api/pekerjaan-checklist", get(checklist::pekerjaan_index))
        .route(
            "/api/pekerjaan-checklist/gabungan",
            get(checklist::gabungan_index),
        )
        .route(
            "/api/pekerjaan-checklist/export/pdf",
            get(pekerjaan_checklist_pdf::export_pdf),
        )
        .route(
            "/api/pekerjaan-checklist/toggle",
            post(pekerjaan_checklist_write::toggle),
        )
        .route(
            "/api/pekerjaan-checklist/export/excel",
            get(pekerjaan_checklist_write::export_excel),
        )
        .route(
            "/api/pekerjaan-checklist/export/gabungan/excel",
            get(pekerjaan_checklist_write::export_gabungan_excel),
        )
        .route(
            "/api/pekerjaan-checklist/export/gabungan/pdf",
            get(pekerjaan_checklist_pdf::export_gabungan_pdf),
        )
        .route(
            "/api/pekerjaan-checklist/history",
            get(checklist::history_index),
        )
        .route("/api/post-pekerjaan-checklist", get(checklist::post_index))
        .route(
            "/api/post-pekerjaan-checklist/export/pdf",
            get(pekerjaan_checklist_pdf::export_post_pdf),
        )
        .route(
            "/api/post-pekerjaan-checklist/export/excel",
            get(pekerjaan_checklist_write::export_post_excel),
        )
        // Blog. `comments` (statis) didaftarkan sebelum `{id}`; `upload-video` sebelum `{id}` juga.
        .route("/api/blog", get(blog::index).post(blog_write::store))
        .route("/api/blog/comments", get(blog_comments::admin_index))
        .route(
            "/api/blog/upload-video",
            post(blog_write::upload_video).layer(DefaultBodyLimit::max(blog_write::VIDEO_BODY_LIMIT)),
        )
        .route(
            "/api/blog/comments/{comment}",
            put(blog_comments::update)
                .patch(blog_comments::update)
                .delete(blog_comments::destroy),
        )
        .route(
            "/api/blog/{id}",
            get(blog::show)
                .put(blog_write::update)
                .patch(blog_write::update)
                .delete(blog_write::destroy),
        )
        .route(
            "/api/blog/{id}/feature",
            post(blog_write::feature).delete(blog_write::unfeature),
        )
        .route(
            "/api/blog/{id}/comments",
            get(blog_comments::index).post(blog_comments::store),
        )
        .route(
            "/api/blog/{id}/comments/thread/{comment}",
            get(blog_comments::thread),
        )
        .route("/api/blog/{id}/comments/count", get(blog_comments::count))
        // Catch-all untuk /api: route yang belum ada di Rust tetap lewat pengecekan
        // permission (Laravel menolak lebih dulu, bukan 404).
        .route("/api/kontrak", get(kontrak::index).post(kontrak::store))
        .route(
            "/api/kontrak/{id}",
            get(kontrak::show)
                .put(kontrak::update)
                .patch(kontrak::update)
                .delete(kontrak::destroy),
        )
        .route("/api/kontrak-addendums/register-gaps", get(kontrak_register_gap::register_gaps))
        .route(
            "/api/kontrak-addendums/register-gaps/{register_id}/notify-pengawas",
            post(kontrak_register_gap::notify_pengawas),
        )
        .route(
            "/api/kontrak/{id}/addendum-register-gaps",
            get(kontrak_register_gap::register_gaps_for_kontrak),
        )
        .route("/api/kontrak-addendums", get(kontrak_addendum::all))
        .route(
            "/api/kontrak-addendums/export",
            get(kontrak_addendum::export_rekap),
        )
        .route(
            "/api/kontrak-addendums/{id}",
            get(kontrak_addendum::show)
                .put(kontrak_addendum::update)
                .patch(kontrak_addendum::update)
                .delete(kontrak_addendum::destroy),
        )
        .route(
            "/api/kontrak-addendums/{id}/generate-paket/prefill",
            get(addendum_paket::prefill),
        )
        .route(
            "/api/kontrak-addendums/{id}/generate-paket",
            post(addendum_paket::generate),
        )
        .route("/api/kontrak-addendums/{id}/submit", post(kontrak_addendum::submit))
        .route("/api/kontrak-addendums/{id}/process", post(kontrak_addendum::process))
        .route("/api/kontrak-addendums/{id}/approve", post(kontrak_addendum::approve))
        .route(
            "/api/kontrak-addendums/{id}/override-kelengkapan",
            post(kontrak_addendum::override_kelengkapan),
        )
        .route("/api/kontrak-addendums/{id}/reject", post(kontrak_addendum::reject))
        .route("/api/kontrak-addendums/{id}/upload", post(kontrak_addendum::upload))
        .route(
            "/api/kontrak-addendums/{id}/attachment-numbers",
            put(kontrak_addendum::update_attachment_numbers),
        )
        .route(
            "/api/kontrak/{id}/addendums",
            get(kontrak_addendum::index).post(kontrak_addendum::store),
        )
        .route(
            "/api/kontrak/{id}/addendum-numbers",
            post(kontrak_addendum::generate_numbers),
        )
        .route(
            "/api/kontrak/{id}/addendum-numbers/batalkan",
            post(kontrak_addendum::cancel_number_reservations),
        )
        .route("/api/kontrak/export/excel", get(kontrak_xlsx::export_excel))
        .route(
            "/api/kontrak/export-all-covers",
            get(kontrak_document::export_all_covers),
        )
        .route(
            "/api/kontrak/cover/semua",
            post(kontrak_document::store_cover_semua),
        )
        .route("/api/kontrak/{id}/export", get(kontrak_document::export))
        .route("/api/pekerjaan/{id}/nphd", get(nphd::export))
        .route(
            "/api/pekerjaan/{id}/nphd-data",
            get(nphd_data::show).put(nphd_data::update),
        )
        .route("/api/nphd-data", get(nphd_data::index))
        .route(
            "/api/buku-kontrak/kontrak",
            get(buku_kontrak::kontrak),
        )
        .route(
            "/api/buku-kontrak/konsolidasi",
            get(buku_kontrak::konsolidasi),
        )
        .route(
            "/api/buku-kontrak/pekerjaan",
            get(buku_kontrak::pekerjaan),
        )
        .route(
            "/api/buku-kontrak/preview/{token}",
            get(buku_kontrak_preview::ambil_preview),
        )
        .route(
            "/api/buku-kontrak/simpan-preview",
            post(buku_kontrak_preview::simpan_preview),
        )
        .route(
            "/api/kontrak/{id}/cover",
            post(kontrak_document::store_cover),
        )
        .route(
            "/api/kontrak/{id}/export-cover",
            get(kontrak_document::export_cover),
        )
        .route(
            "/api/kontrak/{id}/bap-context",
            get(kontrak_document::bap_context),
        )
        .route(
            "/api/kontrak/{id}/export-bap",
            get(kontrak_document::export_bap),
        )
        .route(
            "/api/kontrak/{id}/export-ringkasan",
            post(kontrak_document::export_ringkasan),
        )
        .route(
            "/api/kontrak/{id}/export-bmd",
            post(kontrak_document::export_bmd),
        )
        .route(
            "/api/kontrak/{id}/export-suket-desa",
            post(kontrak_document::export_suket_desa),
        )
        .route(
            "/api/kontrak/{id}/preview-ringkasan",
            post(kontrak_document::preview_ringkasan),
        )
        .route(
            "/api/kontrak/import/template",
            get(kontrak_xlsx::download_template),
        )
        .route("/api/kontrak/import", post(kontrak_xlsx::import))
        .route("/api/kontrak/pekerjaan/{id}", get(kontrak::by_pekerjaan))
        .route("/api/kontrak/kegiatan/{id}", get(kontrak::by_kegiatan))
        .route("/api/kontrak/penyedia/{id}", get(kontrak::by_penyedia))
        .route("/api/procurement/spse/status", get(procurement_spse::session_status))
        .route(
            "/api/procurement/spse/session",
            post(procurement_spse::save_session).delete(procurement_spse::revoke_session),
        )
        .route("/api/procurement/spse/sync", post(procurement_spse::sync))
        .route("/api/procurement/spse/sync/runs", get(procurement_spse::sync_runs))
        .route("/api/procurement/spse/staging", get(procurement_spse::staging))
        .route(
            "/api/procurement/spse/staging/{id}",
            get(procurement_spse::staging_detail),
        )
        .route(
            "/api/procurement/spse/staging/apply",
            post(procurement_spse::apply_staging),
        )
        .route("/api/procurement/spse/staging/map", post(procurement_spse::map_staging))
        .route(
            "/api/procurement/spse/staging/promote-draft",
            post(procurement_spse::promote_staging),
        )
        .route(
            "/api/procurement/spse/packages/{kode_paket}/documents",
            get(procurement_docs::package_documents),
        )
        .route(
            "/api/procurement/spse/packages/import-documents",
            post(procurement_docs::import_documents),
        )
        .route(
            "/api/procurement/spse/packages/download-zip",
            post(procurement_docs::download_zip),
        )
        .route(
            "/api/procurement/spse/kontrak/push",
            post(procurement_push::push_kontrak),
        )
        .route("/api/notifications", get(notifications::index))
        .route(
            "/api/notifications/{id}/read",
            post(notifications::mark_as_read),
        )
        .route(
            "/api/notifications/mark-all-read",
            post(notifications::mark_all_as_read),
        )
        .route(
            "/api/notifications/broadcast",
            post(notifications::send_broadcast),
        )
        .route(
            "/api/notifications/broadcast-history",
            get(notifications::broadcast_history),
        )
        .route(
            "/api/notifications/broadcast/{id}",
            delete(notifications::delete_broadcast),
        )
        .route("/api/dashboard/stats", get(dashboard::stats))
        .route("/api/plus/ringkasan", get(plus::ringkasan))
        .route("/api/plus/pekerjaan/{id}", get(plus::pekerjaan_detail))
        .route(
            "/api/plus/pekerjaan/{id}/catatan",
            get(plus_catatan::index).post(plus_catatan::store),
        )
        .route("/api/plus/kontrak", get(plus_kontrak::index))
        .route(
            "/api/users/{id}/bidangs",
            put(bidang::update_user_bidangs),
        )
        .route("/api/bidang/pemetaan", get(bidang::pemetaan))
        .route("/api/dashboard/capaian-bidang", get(capaian_bidang::capaian_bidang))
        .route("/api/dashboard/analytics", get(analytics::stats))
        .route("/api/dashboard/progres-mvp", get(dashboard_progres::progres_mvp))
        .route("/api/dashboard/program", get(dashboard_program::program))
        .route("/api/dashboard/penilaian-pengawas", get(penilaian_pengawas::penilaian))
        .route(
            "/api/dashboard/executive-progress",
            get(dashboard::executive_progress),
        )
        .route("/api/search", get(search::index))
        .route("/api/public/spm-sanitasi/stats", get(spm_sanitasi::public_stats))
        .route("/api/public/spm-sanitasi/map-stats", get(spm_sanitasi::public_map_stats))
        // Form publik kelembagaan SPAM (throttle per rute) dan hubungi kami (throttle contact-inquiries).
        .route(
            "/api/public/spam-kelembagaan/form/{token}",
            get(public_routes::spam_kelembagaan_show).post(public_routes::spam_kelembagaan_submit),
        )
        .route("/api/public/contact", post(public_routes::contact))
        .route("/api/spm-sanitasi/stats", get(spm_sanitasi::stats))
        .route("/api/spm-sanitasi/stats/series", get(spm_sanitasi::stats_series))
        .route("/api/spm-sanitasi/capaian", get(spm_sanitasi_capaian::capaian))
        // Integrasi SPM dengan paket pekerjaan (`SpmSanitasiPekerjaanIntegrationService`).
        .route("/api/spm-sanitasi/integration", get(spm_sanitasi_integration::integration))
        .route(
            "/api/spm-sanitasi/integration/desa/{desaId}",
            get(spm_sanitasi_integration::integration_by_desa),
        )
        .route("/api/spm-sanitasi/mck-pekerjaan", get(spm_sanitasi_pekerjaan::mck_pekerjaan))
        .route("/api/spm-sanitasi/export", get(spm_sanitasi_excel::export))
        .route("/api/spm-sanitasi/import/template", get(spm_sanitasi_excel::download_template))
        .route("/api/spm-sanitasi/import", post(spm_sanitasi_excel::import))
        .route("/api/spm-sanitasi/{id}/pekerjaan", post(spm_sanitasi_pekerjaan::attach_pekerjaan))
        .route(
            "/api/spm-sanitasi/{id}/pekerjaan/{pekerjaanId}",
            delete(spm_sanitasi_pekerjaan::detach_pekerjaan),
        )
        .route(
            "/api/spm-sanitasi",
            get(spm_sanitasi::index).post(spm_sanitasi_write::store),
        )
        .route(
            "/api/spm-sanitasi/{id}",
            get(spm_sanitasi_pekerjaan::show)
                .put(spm_sanitasi_write::update)
                .patch(spm_sanitasi_write::update)
                .delete(spm_sanitasi_write::destroy),
        )
        // Kanban. Rute statis `cards/from-tiket` didaftarkan sebelum `cards/{id}`.
        .route("/api/kanban/board", get(kanban::board))
        .route("/api/kanban/cards", post(kanban::store_card))
        .route("/api/kanban/cards/from-tiket", post(kanban::import_from_tiket))
        .route(
            "/api/kanban/cards/{id}",
            put(kanban::update_card).delete(kanban::destroy_card),
        )
        .route("/api/kanban/cards/{id}/move", patch(kanban::move_card))
        // Calendar events. Upload punya batas body sendiri (10 MB plus overhead multipart).
        .route("/api/events", get(events::index).post(events::store))
        .route(
            "/api/events/{id}",
            get(events::show)
                .put(events::update)
                .patch(events::update)
                .delete(events::destroy),
        )
        .route(
            "/api/events/{id}/upload",
            post(events::upload).layer(DefaultBodyLimit::max(events::BODY_LIMIT)),
        )
        // Usulan kegiatan (UsulanKegiatanController). `export-excel` statis, tidak tertangkap `{id}`.
        .route(
            "/api/usulan-kegiatan/export-excel",
            get(usulan_kegiatan::export_excel),
        )
        .route(
            "/api/usulan-kegiatan",
            get(usulan_kegiatan::index)
                .post(usulan_kegiatan::store)
                .layer(DefaultBodyLimit::max(usulan_kegiatan::BODY_LIMIT)),
        )
        .route(
            "/api/usulan-kegiatan/{id}",
            get(usulan_kegiatan::show)
                .put(usulan_kegiatan::update)
                .patch(usulan_kegiatan::update)
                .delete(usulan_kegiatan::destroy)
                .layer(DefaultBodyLimit::max(usulan_kegiatan::BODY_LIMIT)),
        )
        // Tool PDF (ToolPdfController). Rute statis `bulk-download` dan `sign` didaftarkan sebelum `{id}`.
        .route("/api/tool-pdfs/bulk-download", post(tool_pdfs::bulk_download))
        .route(
            "/api/tool-pdfs/sign",
            post(tool_pdfs::sign).layer(DefaultBodyLimit::max(tool_pdfs::BODY_LIMIT)),
        )
        .route("/api/tool-pdfs/{id}/download", get(tool_pdfs::download))
        .route(
            "/api/tool-pdfs",
            get(tool_pdfs::index)
                .post(tool_pdfs::store)
                .layer(DefaultBodyLimit::max(tool_pdfs::BODY_LIMIT)),
        )
        .route("/api/tool-pdfs/{id}", delete(tool_pdfs::destroy))
        // User drive (UserDriveController). Rute statis (`folders`, `files`, `bulk`) didaftarkan
        // sebelum `{id}`. Unggahan memakai batas body khusus, seperti rute foto.
        .route("/api/user-drive", get(user_drive::index))
        .route("/api/user-drive/folders", post(user_drive::store_folder))
        .route(
            "/api/user-drive/files",
            post(user_drive::store_file).layer(DefaultBodyLimit::max(user_drive::BODY_LIMIT)),
        )
        .route("/api/user-drive/bulk", delete(user_drive::bulk_destroy))
        .route("/api/user-drive/{id}/share", post(user_drive::share))
        .route(
            "/api/user-drive/{id}",
            get(user_drive::show)
                .put(user_drive::rename)
                .delete(user_drive::destroy),
        )
        // Spam kelembagaan admin (SpamKelembagaanShareController). Form publik `/api/public/...` belum dipindah.
        .route(
            "/api/spam-kelembagaan/share-links",
            get(spam_kelembagaan::index_links).post(spam_kelembagaan::store_link),
        )
        .route(
            "/api/spam-kelembagaan/share-links/{id}",
            put(spam_kelembagaan::update_link).delete(spam_kelembagaan::destroy_link),
        )
        .route(
            "/api/spam-kelembagaan/submissions",
            get(spam_kelembagaan::index_submissions),
        )
        .route(
            "/api/spam-kelembagaan/submissions/{id}",
            get(spam_kelembagaan::show_submission),
        )
        .route(
            "/api/spam-kelembagaan/submissions/{id}/approve",
            post(spam_kelembagaan::approve_submission),
        )
        .route(
            "/api/spam-kelembagaan/submissions/{id}/reject",
            post(spam_kelembagaan::reject_submission),
        )
        .route("/api/{*rest}", any(not_found))
        .with_state(state.clone())
        .route_layer(axum::middleware::from_fn_with_state(
            permission_state,
            route_permission::check,
        ))
        // Layer terakhir = paling luar: maintenance jalan sebelum permission, seperti Laravel.
        .route_layer(axum::middleware::from_fn_with_state(
            maintenance_state,
            maintenance::check,
        ));
    // Route buku kontrak yang prosesnya panjang: timeout sendiri per route,
    // tidak kena timeout global. Middleware permission dan maintenance yang
    // sama tetap dipasang; layer luar bersama dipasang di `susun_router`.
    // Scan halaman ikut di sini: antre singkat di layanan scan plus proses
    // deteksi bisa melewati timeout global yang diturunkan di production,
    // padahal handler membawa timeout layanannya sendiri.
    let routes_panjang = Router::new()
        .route(
            "/api/scan/halaman",
            post(scan::halaman)
                .layer::<_, std::convert::Infallible>(DefaultBodyLimit::max(scan::BODY_LIMIT))
                .layer(timeout_route_panjang(60)),
        )
        // Penyimpanan hasil scan per pemilik. Simpan dan unduh berkas
        // sampai 50 MiB bisa melewati timeout global di koneksi lambat,
        // jadi ikut route panjang; daftar dan hapus ringan tetapi tetap
        // satu grup dengan endpoint scan lain.
        .route(
            "/api/scan/simpan",
            post(scan_simpan::simpan)
                .layer::<_, std::convert::Infallible>(DefaultBodyLimit::max(
                    scan_simpan::BODY_LIMIT,
                ))
                .layer(timeout_route_panjang(300)),
        )
        .route("/api/scan/daftar", get(scan_simpan::daftar))
        .route(
            "/api/scan/{id}/unduh",
            get(scan_simpan::unduh).layer(timeout_route_panjang(300)),
        )
        .route("/api/scan/{id}", delete(scan_simpan::hapus))
        .route(
            "/api/buku-kontrak/konversi",
            post(buku_kontrak::konversi)
                .layer::<_, std::convert::Infallible>(DefaultBodyLimit::max(foto::BODY_LIMIT))
                .layer(timeout_route_panjang(TIMEOUT_BUKU_KONTRAK_KONVERSI_SECS)),
        )
        .route(
            "/api/buku-kontrak/simpan",
            post(buku_kontrak::simpan)
                .layer::<_, std::convert::Infallible>(DefaultBodyLimit::disable())
                .layer(timeout_route_panjang(TIMEOUT_BUKU_KONTRAK_SIMPAN_SECS)),
        )
        .route(
            "/api/buku-kontrak/preview",
            post(buku_kontrak_preview::preview)
                .layer(timeout_route_panjang(TIMEOUT_BUKU_KONTRAK_PREVIEW_SECS)),
        )
        .route(
            "/api/buku-kontrak/buat-simpan",
            post(buku_kontrak_preview::buat_simpan)
                .layer(timeout_route_panjang(TIMEOUT_BUKU_KONTRAK_PREVIEW_SECS)),
        )
        .route(
            "/api/berkas/{id}/kompres",
            post(berkas::kompres)
                .layer(timeout_route_panjang(TIMEOUT_KOMPRES_BERKAS_SECS)),
        )
        .with_state(state)
        .route_layer(axum::middleware::from_fn_with_state(
            permission_state_panjang,
            route_permission::check,
        ))
        .route_layer(axum::middleware::from_fn_with_state(
            maintenance_state_panjang,
            maintenance::check,
        ));
    susun_router(routes_biasa, routes_panjang, config, csrf_state)
}

/// Setara `config/cors.php`: `supports_credentials` aktif, sehingga header dan
/// method dicerminkan dari request, bukan `*`.
fn cors_layer() -> CorsLayer {
    CorsLayer::new()
        .allow_origin(AllowOrigin::predicate(|origin: &HeaderValue, _| {
            origin
                .to_str()
                .map(|o| ALLOWED_ORIGINS.contains(&o) || is_pages_dev_origin(o))
                .unwrap_or(false)
        }))
        .allow_headers(AllowHeaders::mirror_request())
        .allow_credentials(true)
        .expose_headers([
            header::HeaderName::from_static("x-request-id"),
            header::HeaderName::from_static("x-export-truncated"),
            header::HeaderName::from_static("x-cover-berkas-tersimpan"),
            header::HeaderName::from_static("x-cover-berkas-gagal"),
            header::CONTENT_DISPOSITION,
        ])
        .allow_methods(AllowMethods::list([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
        ]))
}

/// Pola `#^https://[a-z0-9-]+\.pages\.dev$#` dari Laravel (preview Cloudflare Pages).
fn is_pages_dev_origin(origin: &str) -> bool {
    let Some(host) = origin.strip_prefix("https://") else {
        return false;
    };
    let Some(label) = host.strip_suffix(".pages.dev") else {
        return false;
    };
    !label.is_empty()
        && label
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

async fn up() -> Json<Value> {
    Json(json!({ "status": "ok" }))
}

/// `GET /`: identitas layanan dan tautan API, tanpa data sensitif. Nilai
/// `service` tetap `apiamis` (sama dengan `/api/health`) dan sengaja tidak
/// membaca `APP_NAME`: env produksi masih berisi nilai lama, dan `APP_NAME`
/// juga menjadi dasar prefix cache OAuth/handoff sehingga tidak diubah di sini.
async fn root() -> Json<Value> {
    Json(json!({ "service": "apiamis", "status": "ok", "health": "/up", "api": "/api" }))
}

async fn health() -> Json<Value> {
    // Status model scan dilaporkan apa adanya tanpa memicu load di sini:
    // "belum_dimuat" sebelum pemanasan startup selesai, true/false sesudahnya.
    // Kegagalan load model tidak membuat health gagal; hanya endpoint scan
    // yang membalas 503.
    let model_scan = match scan::status_model() {
        Some(termuat) => json!(termuat),
        None => json!("belum_dimuat"),
    };
    Json(json!({
        "status": "ok",
        "service": "apiamis",
        "runtime": "rust",
        "scan": { "model": "docaligner-lcnet100", "termuat": model_scan }
    }))
}

async fn not_found() -> Response {
    ApiError::not_found().into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    fn test_config() -> Config {
        Config {
            app_env: "testing".to_string(),
            app_port: 0,
            request_timeout_secs: 30,
            body_limit_bytes: 1024,
            app_url: "http://localhost".to_string(),
        }
    }

    /// Pool yang tidak pernah terkoneksi kecuali dipakai; cukup untuk route tanpa DB.
    fn test_state() -> AppState {
        AppState::new(
            sqlx::MySqlPool::connect_lazy("mysql://test:test@127.0.0.1:1/none").unwrap(),
            "http://localhost".to_string(),
        )
    }

    async fn send(req: Request<Body>) -> Response {
        app(&test_config(), test_state())
            .oneshot(req)
            .await
            .unwrap()
    }

    async fn body_json(res: Response) -> Value {
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn get_json(path: &str) -> (StatusCode, Value) {
        let res = send(Request::builder().uri(path).body(Body::empty()).unwrap()).await;
        let status = res.status();
        (status, body_json(res).await)
    }

    #[tokio::test]
    async fn root_returns_apiamis_service_info() {
        let (status, body) = get_json("/").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["service"], "apiamis");
        assert_eq!(body["status"], "ok");
        assert_eq!(body["health"], "/up");
        assert_eq!(body["api"], "/api");
    }

    #[tokio::test]
    async fn up_returns_ok() {
        let (status, body) = get_json("/up").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({ "status": "ok" }));
    }

    #[tokio::test]
    async fn unknown_route_returns_laravel_style_404() {
        let (status, body) = get_json("/tidak-ada").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, json!({ "message": "Not Found." }));
    }

    #[tokio::test]
    async fn storage_guard_routes_are_registered() {
        // POST ke route GET-only menjawab 405 bila route terdaftar;
        // fallback menjawab 404. Membuktikan kedua route guard ada di
        // router produksi tanpa butuh database.
        for path in ["/storage/1/berkas.pdf", "/storage/1/conversions/berkas-thumb.jpg"] {
            let res = send(
                Request::builder()
                    .method(Method::POST)
                    .uri(path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            assert_eq!(res.status(), StatusCode::METHOD_NOT_ALLOWED, "{path}");
        }
        // media_id bukan angka ditolak handler sebagai 404 sebelum query DB.
        let (status, body) = get_json("/storage/bukan-angka/berkas.pdf").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, json!({ "message": "Not Found." }));
    }

    #[tokio::test]
    async fn response_carries_request_id() {
        let res = send(Request::builder().uri("/up").body(Body::empty()).unwrap()).await;
        assert!(res.headers().contains_key("x-request-id"));
    }

    #[tokio::test]
    async fn cors_allows_configured_origin_with_credentials() {
        let res = send(
            Request::builder()
                .method(Method::OPTIONS)
                .uri("/api/health")
                .header(header::ORIGIN, "https://apiamis.cianjur.space")
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(
            res.headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .unwrap(),
            "https://apiamis.cianjur.space"
        );
        assert_eq!(
            res.headers()
                .get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS)
                .unwrap(),
            "true"
        );
    }

    #[tokio::test]
    async fn cors_rejects_unknown_origin() {
        let res = send(
            Request::builder()
                .uri("/up")
                .header(header::ORIGIN, "https://evil.example")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert!(!res
            .headers()
            .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN));
    }

    /// Registrasi rute realisasi penunjang: router produksi harus berhasil
    /// dibangun dengan rute baru (axum panik saat registrasi bila pola rute
    /// bentrok). Probe HTTP tanpa DB tidak bisa dipakai di sini karena
    /// middleware maintenance membaca database untuk semua rute /api;
    /// perilaku endpoint diuji di tests/sipd_penunjang_realisasi_db.rs.
    #[tokio::test]
    async fn sipd_penunjang_realisasi_router_builds() {
        let _router = app(&test_config(), test_state());
    }

    /// Registrasi rute unsync/abaikan SIPD: router produksi harus berhasil
    /// dibangun dengan rute baru di samping rute SIPD lain. Perilaku endpoint
    /// diuji di tests/sipd_sync_abaikan_db.rs.
    #[tokio::test]
    async fn sipd_sync_abaikan_router_builds() {
        let _router = app(&test_config(), test_state());
    }

    /// Registrasi rute peta desa: router produksi harus berhasil dibangun
    /// dengan rute baru di samping `/api/desa/{id}/profile` dan
    /// `/api/desa/{id}` (axum panik saat registrasi bila pola bentrok).
    /// Probe HTTP tanpa DB tidak bisa dipakai karena middleware maintenance
    /// membaca database untuk semua rute /api.
    #[tokio::test]
    async fn desa_peta_router_builds() {
        let _router = app(&test_config(), test_state());
    }

    /// Registrasi rute ekspor gabungan checklist: router produksi harus
    /// berhasil dibangun dengan rute baru di samping ekspor checklist dan
    /// post pekerjaan yang sudah ada.
    #[tokio::test]
    async fn checklist_gabungan_router_builds() {
        let _router = app(&test_config(), test_state());
    }

    /// Registrasi rute gabungan checklist satu baris: router produksi harus
    /// berhasil dibangun dengan rute statis `/api/pekerjaan-checklist/gabungan`
    /// di samping daftar, ekspor gabungan, dan history yang sudah ada.
    #[tokio::test]
    async fn pekerjaan_checklist_gabungan_router_builds() {
        let _router = app(&test_config(), test_state());
    }

    /// Registrasi rute konsolidasi buku kontrak: router produksi harus
    /// berhasil dibangun dengan rute GET baru di samping konversi/simpan.
    #[tokio::test]
    async fn buku_kontrak_konsolidasi_router_builds() {
        let _router = app(&test_config(), test_state());
    }

    /// Registrasi rute daftar kontrak buku kontrak berbasis kontrak:
    /// pola statis `/api/buku-kontrak/kontrak` harus berdampingan dengan
    /// konsolidasi/pekerjaan/preview tanpa panik registrasi.
    #[tokio::test]
    async fn buku_kontrak_kontrak_router_builds() {
        let _router = app(&test_config(), test_state());
    }

    /// Registrasi rute cover semua kontrak: pola statis `/api/kontrak/cover/semua`
    /// harus bisa berdampingan dengan `/api/kontrak/{id}/cover` tanpa panik
    /// registrasi dan tanpa tertangkap sebagai id kontrak.
    #[tokio::test]
    async fn cover_semua_router_builds() {
        let _router = app(&test_config(), test_state());
    }

    /// Registrasi rute buku kontrak server-side: pola statis preview dan
    /// simpan-preview harus berdampingan dengan konversi/simpan existing
    /// dan pola token tanpa panik registrasi.
    #[tokio::test]
    async fn buku_kontrak_preview_router_builds() {
        let _router = app(&test_config(), test_state());
    }

    /// Registrasi rute kompres berkas individual: pola
    /// `/api/berkas/{id}/kompres` di router panjang harus berdampingan
    /// dengan rute berkas biasa tanpa panik registrasi.
    #[tokio::test]
    async fn berkas_kompres_router_builds() {
        let _router = app(&test_config(), test_state());
    }

    /// Registrasi rute presence Lounge: pola statis `/api/lounge/presence`
    /// harus berdampingan dengan rute Lounge lain tanpa panik registrasi.
    #[tokio::test]
    async fn lounge_presence_router_builds() {
        let _router = app(&test_config(), test_state());
    }

    /// Registrasi rute ringkasan program: pola statis `/api/dashboard/program`
    /// harus berdampingan dengan rute dashboard lain tanpa panik registrasi.
    #[tokio::test]
    async fn dashboard_program_router_builds() {
        let _router = app(&test_config(), test_state());
    }

    /// Penghapusan fitur posting lapangan: router produksi harus tetap
    /// berhasil dibangun tanpa rute tersebut (sudah digantikan Lounge).
    #[tokio::test]
    async fn router_tanpa_posting_lapangan_builds() {
        let _router = app(&test_config(), test_state());
    }

    /// Penghapusan fitur Master Fase Pekerjaan: router produksi harus
    /// tetap berhasil dibangun tanpa rute `/api/master-fase-pekerjaan`.
    #[tokio::test]
    async fn router_tanpa_master_fase_builds() {
        let _router = app(&test_config(), test_state());
    }

    /// Telemetry tahap 1: router produksi harus berhasil dibangun dengan
    /// layer telemetry, dan metrics yang tercatat memakai template route
    /// dari router produksi (bukan URI mentah/query). Route `/up` dipakai
    /// karena tidak butuh database.
    #[tokio::test]
    async fn telemetry_router_produksi_mencatat_template_route() {
        let config = telemetry::TelemetryConfig::from_pairs(vec![(
            "METRICS_ADDR".to_string(),
            "127.0.0.1:9464".to_string(),
        )]);
        let (telemetry, _exporter) = telemetry::from_config(config);
        let router = app(
            &test_config(),
            test_state().with_telemetry(telemetry.clone()),
        );
        let response = router
            .oneshot(
                Request::builder()
                    .uri("/up?token=rahasia")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let render = telemetry.render_prometheus();
        assert!(render.contains(
            "apiamis_http_requests_total{method=\"GET\",route=\"/up\",status=\"200\"} 1"
        ));
        assert!(!render.contains("rahasia"));
        assert!(!render.contains("token"));
    }

    /// Timeout global hanya memotong router biasa; route panjang dengan
    /// timeout sendiri tidak ikut terpotong. Handler uji tidur 1,2 detik
    /// dengan timeout global 1 detik: route biasa kena 408, route panjang
    /// (timeout route 10 detik, meniru konstanta produksi yang jauh lebih
    /// besar) selesai 200. Komposisi yang diuji adalah `susun_router` yang
    /// sama dengan router produksi, tanpa DB dan tanpa ONLYOFFICE.
    #[tokio::test]
    async fn timeout_global_tidak_memotong_route_panjang() {
        async fn lambat() -> Json<Value> {
            tokio::time::sleep(Duration::from_millis(1200)).await;
            Json(json!({ "status": "ok" }))
        }
        let mut config = test_config();
        config.request_timeout_secs = 1;
        let routes_biasa = Router::new().route("/biasa", get(lambat));
        let routes_panjang = Router::new()
            .route("/panjang", get(lambat).layer(timeout_route_panjang(10)));
        let router = susun_router(routes_biasa, routes_panjang, &config, test_state());

        let (biasa, panjang) = tokio::join!(
            router.clone().oneshot(
                Request::builder().uri("/biasa").body(Body::empty()).unwrap(),
            ),
            router.oneshot(
                Request::builder()
                    .uri("/panjang")
                    .body(Body::empty())
                    .unwrap(),
            ),
        );
        assert_eq!(biasa.unwrap().status(), StatusCode::REQUEST_TIMEOUT);
        let panjang = panjang.unwrap();
        assert_eq!(panjang.status(), StatusCode::OK);
        // Layer luar bersama tetap berlaku untuk route panjang.
        assert!(panjang.headers().contains_key("x-request-id"));
        assert!(panjang.headers().contains_key("x-content-type-options"));
    }

    /// Nilai timeout route panjang buku kontrak: preview paling panjang
    /// karena antre semaphore, konversi berurutan, gabung, dan kompres;
    /// semuanya jauh di atas timeout global default 30 detik.
    #[test]
    fn timeout_route_buku_kontrak_cukup_panjang() {
        assert_eq!(TIMEOUT_BUKU_KONTRAK_PREVIEW_SECS, 600);
        assert_eq!(TIMEOUT_BUKU_KONTRAK_SIMPAN_SECS, 300);
        assert_eq!(TIMEOUT_BUKU_KONTRAK_KONVERSI_SECS, 300);
        assert_eq!(TIMEOUT_KOMPRES_BERKAS_SECS, 300);
    }

    #[test]
    fn pages_dev_pattern_matches_only_preview_hosts() {
        assert!(is_pages_dev_origin("https://ami-asisten.pages.dev"));
        assert!(!is_pages_dev_origin("http://ami-asisten.pages.dev"));
        assert!(!is_pages_dev_origin("https://Ami.pages.dev"));
        assert!(!is_pages_dev_origin("https://.pages.dev"));
        assert!(!is_pages_dev_origin("https://a.b.pages.dev"));
    }
}
