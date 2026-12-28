//! Telemetry tahap 1: metrics HTTP per endpoint untuk Prometheus/Grafana dan
//! traces per request yang diekspor sebagai OTLP/HTTP JSON ke collector
//! (mis. OpenTelemetry Collector menuju Tempo).
//!
//! Inert secara bawaan. Tanpa `METRICS_ADDR`, tidak ada listener metrics.
//! Tanpa `OTEL_EXPORTER_OTLP_ENDPOINT`, tidak ada span yang dikirim keluar.
//! Keduanya kosong berarti middleware hanya meneruskan request apa adanya.
//!
//! Privasi: label metrics dan atribut span hanya berisi method HTTP,
//! template route (mis. `/api/pekerjaan/{id}`), dan status respons. URI
//! mentah, query string, header, cookie, token, body, dan SQL tidak pernah
//! dicatat. Route yang tidak cocok dengan pola mana pun dilabeli
//! `unmatched` agar path hasil pemindaian tidak meledakkan kardinalitas.
//!
//! Exporter OTLP ditulis manual di atas `reqwest` yang sudah menjadi
//! dependensi, tanpa SDK OpenTelemetry: tahap ini hanya butuh satu span
//! server per request, jadi SDK penuh (tonic/protobuf dan pohon
//! dependensinya) belum sebanding dengan manfaatnya. Konsekuensinya belum
//! ada span anak untuk query database dan belum ada propagasi konteks
//! keluar; `traceparent` masuk diteruskan sebagai trace yang sama.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::{
    extract::{MatchedPath, Request, State},
    http::{header, HeaderValue, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use serde_json::{json, Value};
use tokio::sync::mpsc;

/// Batas bucket histogram durasi (detik) beserta label `le`-nya. Rentang
/// lebar karena ada route panjang buku kontrak yang sah berjalan menit-an.
const BUCKETS: &[(f64, &str)] = &[
    (0.005, "0.005"),
    (0.01, "0.01"),
    (0.025, "0.025"),
    (0.05, "0.05"),
    (0.1, "0.1"),
    (0.25, "0.25"),
    (0.5, "0.5"),
    (1.0, "1"),
    (2.5, "2.5"),
    (5.0, "5"),
    (10.0, "10"),
    (30.0, "30"),
    (60.0, "60"),
    (120.0, "120"),
    (300.0, "300"),
    (600.0, "600"),
];

/// Kapasitas antrean span sebelum dibuang. Exporter yang macet tidak boleh
/// menahan request; span berlebih dibuang dan dihitung di metrics.
const ANTREAN_SPAN: usize = 1024;
/// Span dikirim per batch, atau setelah jeda ini sejak span pertama batch.
const BATCH_SPAN: usize = 128;
const JEDA_BATCH: Duration = Duration::from_secs(5);
const TIMEOUT_EKSPOR: Duration = Duration::from_secs(5);

/// Konfigurasi telemetry dari environment variable.
///
/// - `METRICS_ADDR`: alamat listener metrics terpisah, mis.
///   `127.0.0.1:9464`. Kosong/tidak di-set berarti metrics mati. Listener
///   ini sengaja di luar router publik agar tidak ikut route-permissions
///   dan tidak bisa diakses dari internet; ikat ke loopback atau jaringan
///   internal container saja, jangan publikasikan port-nya ke host publik.
/// - `OTEL_EXPORTER_OTLP_ENDPOINT`: endpoint OTLP/HTTP collector, mis.
///   `http://otel-collector:4318`. Kosong/tidak di-set berarti traces mati.
/// - `OTEL_TRACES_SAMPLER_ARG`: rasio sampling 0..=1, bawaan 0,1.
/// - `OTEL_SERVICE_NAME`: nama layanan di resource span, bawaan `apiamis`.
#[derive(Debug, Clone)]
pub struct TelemetryConfig {
    pub metrics_addr: Option<SocketAddr>,
    /// Endpoint traces lengkap, sudah termasuk path `/v1/traces`.
    pub traces_endpoint: Option<String>,
    pub sampler_ratio: f64,
    pub service_name: String,
    /// Masalah konfigurasi yang membuat sebagian telemetry dimatikan.
    /// Dicatat sebagai log peringatan saat startup, tidak menggagalkan
    /// aplikasi.
    pub warnings: Vec<String>,
}

impl Default for TelemetryConfig {
    fn default() -> Self {
        Self {
            metrics_addr: None,
            traces_endpoint: None,
            sampler_ratio: 0.1,
            service_name: "apiamis".to_string(),
            warnings: Vec::new(),
        }
    }
}

impl TelemetryConfig {
    pub fn from_env() -> Self {
        Self::from_pairs(std::env::vars())
    }

    /// Parsing dari pasangan key/value agar bisa diuji tanpa mengubah env
    /// proses. Nilai kosong diperlakukan sama dengan tidak di-set.
    pub fn from_pairs<I>(pairs: I) -> Self
    where
        I: IntoIterator<Item = (String, String)>,
    {
        let mut config = Self::default();
        for (key, value) in pairs {
            let value = value.trim().to_string();
            if value.is_empty() {
                continue;
            }
            match key.as_str() {
                "METRICS_ADDR" => match value.parse::<SocketAddr>() {
                    Ok(addr) => config.metrics_addr = Some(addr),
                    Err(_) => config.warnings.push(format!(
                        "METRICS_ADDR tidak valid sebagai alamat IP:port, metrics dimatikan"
                    )),
                },
                "OTEL_EXPORTER_OTLP_ENDPOINT" => match normalisasi_endpoint(&value) {
                    Some(endpoint) => config.traces_endpoint = Some(endpoint),
                    None => config.warnings.push(
                        "OTEL_EXPORTER_OTLP_ENDPOINT harus URL http/https tanpa kredensial, traces dimatikan"
                            .to_string(),
                    ),
                },
                "OTEL_TRACES_SAMPLER_ARG" => match value.parse::<f64>() {
                    Ok(ratio) if ratio.is_finite() => {
                        config.sampler_ratio = ratio.clamp(0.0, 1.0);
                    }
                    _ => config.warnings.push(
                        "OTEL_TRACES_SAMPLER_ARG harus angka 0..=1, memakai bawaan 0,1"
                            .to_string(),
                    ),
                },
                "OTEL_SERVICE_NAME" => config.service_name = value,
                _ => {}
            }
        }
        config
    }

    pub fn metrics_enabled(&self) -> bool {
        self.metrics_addr.is_some()
    }

    pub fn traces_enabled(&self) -> bool {
        self.traces_endpoint.is_some()
    }

    pub fn enabled(&self) -> bool {
        self.metrics_enabled() || self.traces_enabled()
    }
}

/// Endpoint collector dinormalisasi ke path traces OTLP/HTTP. URL dengan
/// kredensial (`user:pass@host`) ditolak agar tidak ada secret yang ikut
/// tercatat di log atau payload.
fn normalisasi_endpoint(value: &str) -> Option<String> {
    let rest = value
        .strip_prefix("http://")
        .or_else(|| value.strip_prefix("https://"))?;
    let authority = rest.split('/').next().unwrap_or_default();
    if authority.is_empty() || authority.contains('@') || value.contains(char::is_whitespace) {
        return None;
    }
    let base = value.trim_end_matches('/');
    if base.ends_with("/v1/traces") {
        Some(base.to_string())
    } else {
        Some(format!("{base}/v1/traces"))
    }
}

#[derive(Default)]
struct Series {
    count: u64,
    sum_secs: f64,
    buckets: [u64; BUCKETS.len()],
}

/// Satu span server per request. Hanya field di struct ini yang dikirim;
/// tidak ada tempat untuk header/body/query, jadi kebocoran tidak bisa
/// terjadi lewat penambahan atribut sembarangan.
#[derive(Debug, Clone)]
struct SpanRecord {
    trace_id: String,
    span_id: String,
    parent_span_id: Option<String>,
    name: String,
    method: String,
    route: String,
    status: u16,
    start_unix_nano: u128,
    end_unix_nano: u128,
}

/// Keadaan telemetry bersama: konfigurasi, registry metrics, dan kanal ke
/// task exporter. Dibungkus `Arc` dan disalin ke middleware serta listener
/// metrics.
pub struct Telemetry {
    config: TelemetryConfig,
    series: Mutex<BTreeMap<(String, String, u16), Series>>,
    in_flight: AtomicI64,
    spans_dropped: AtomicU64,
    span_sender: Mutex<Option<mpsc::Sender<SpanRecord>>>,
}

impl Telemetry {
    /// Telemetry mati total; perilaku bawaan `AppState::new`.
    pub fn disabled() -> Arc<Self> {
        Arc::new(Self::new(TelemetryConfig::default(), None))
    }

    fn new(config: TelemetryConfig, span_sender: Option<mpsc::Sender<SpanRecord>>) -> Self {
        Self {
            config,
            series: Mutex::new(BTreeMap::new()),
            in_flight: AtomicI64::new(0),
            spans_dropped: AtomicU64::new(0),
            span_sender: Mutex::new(span_sender),
        }
    }

    pub fn config(&self) -> &TelemetryConfig {
        &self.config
    }

    /// Tutup kanal span agar task exporter mengirim sisa batch lalu
    /// berhenti. Dipanggil sekali saat shutdown; aman dipanggil ulang.
    pub fn shutdown_exporter(&self) {
        if let Ok(mut sender) = self.span_sender.lock() {
            sender.take();
        }
    }

    fn record(&self, method: &str, route: &str, status: u16, duration_secs: f64) {
        let key = (method.to_string(), route.to_string(), status);
        let Ok(mut series) = self.series.lock() else {
            return;
        };
        let entry = series.entry(key).or_default();
        entry.count += 1;
        entry.sum_secs += duration_secs;
        for (i, (batas, _)) in BUCKETS.iter().enumerate() {
            if duration_secs <= *batas {
                entry.buckets[i] += 1;
            }
        }
    }

    fn kirim_span(&self, span: SpanRecord) {
        let sender = match self.span_sender.lock() {
            Ok(sender) => sender.clone(),
            Err(_) => None,
        };
        let Some(sender) = sender else {
            return;
        };
        // Antrean penuh berarti collector lambat/mati; buang span ini
        // daripada menahan request yang sedang berjalan.
        if sender.try_send(span).is_err() {
            self.spans_dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Render registry dalam format teks Prometheus.
    pub fn render_prometheus(&self) -> String {
        let mut out = String::new();
        out.push_str(
            "# HELP apiamis_http_requests_total Jumlah request HTTP selesai per method, template route, dan status.\n",
        );
        out.push_str("# TYPE apiamis_http_requests_total counter\n");
        out.push_str(
            "# HELP apiamis_http_request_duration_seconds Durasi request HTTP dalam detik per method, template route, dan status.\n",
        );
        out.push_str("# TYPE apiamis_http_request_duration_seconds histogram\n");

        if let Ok(series) = self.series.lock() {
            for ((method, route, status), s) in series.iter() {
                let labels = format!(
                    "method=\"{}\",route=\"{}\",status=\"{}\"",
                    escape_label(method),
                    escape_label(route),
                    status
                );
                out.push_str(&format!(
                    "apiamis_http_requests_total{{{labels}}} {}\n",
                    s.count
                ));
                for (i, (_, le)) in BUCKETS.iter().enumerate() {
                    out.push_str(&format!(
                        "apiamis_http_request_duration_seconds_bucket{{{labels},le=\"{le}\"}} {}\n",
                        s.buckets[i]
                    ));
                }
                out.push_str(&format!(
                    "apiamis_http_request_duration_seconds_bucket{{{labels},le=\"+Inf\"}} {}\n",
                    s.count
                ));
                out.push_str(&format!(
                    "apiamis_http_request_duration_seconds_sum{{{labels}}} {:.6}\n",
                    s.sum_secs
                ));
                out.push_str(&format!(
                    "apiamis_http_request_duration_seconds_count{{{labels}}} {}\n",
                    s.count
                ));
            }
        }

        out.push_str("# HELP apiamis_http_requests_in_flight Request HTTP yang sedang diproses.\n");
        out.push_str("# TYPE apiamis_http_requests_in_flight gauge\n");
        out.push_str(&format!(
            "apiamis_http_requests_in_flight {}\n",
            self.in_flight.load(Ordering::Relaxed)
        ));
        out.push_str(
            "# HELP apiamis_telemetry_spans_dropped_total Span yang dibuang karena antrean exporter penuh atau exporter berhenti.\n",
        );
        out.push_str("# TYPE apiamis_telemetry_spans_dropped_total counter\n");
        out.push_str(&format!(
            "apiamis_telemetry_spans_dropped_total {}\n",
            self.spans_dropped.load(Ordering::Relaxed)
        ));
        out
    }
}

fn escape_label(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

/// Method di luar daftar baku dilabeli `OTHER`; token method dari klien
/// bisa sembarangan dan tidak boleh jadi label ber-kardinalitas bebas.
fn label_method(method: &str) -> &str {
    match method {
        "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "HEAD" | "OPTIONS" => method,
        _ => "OTHER",
    }
}

/// Penjaga gauge in-flight; turun juga bila handler panik.
struct InFlightGuard(Arc<Telemetry>);

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.in_flight.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Middleware pencatat metrics + span. Dipasang sebagai layer terluar
/// router produksi; template route dibaca dari ekstensi `MatchedPath`
/// yang diisi axum saat route cocok, bukan dari URI request.
pub async fn middleware(
    State(telemetry): State<Arc<Telemetry>>,
    req: Request,
    next: Next,
) -> Response {
    if !telemetry.config.enabled() {
        return next.run(req).await;
    }

    let method = label_method(req.method().as_str()).to_string();
    let route = req
        .extensions()
        .get::<MatchedPath>()
        .map(|matched| matched.as_str().to_string())
        .unwrap_or_else(|| "unmatched".to_string());
    // Hanya header traceparent yang dibaca, dan hanya untuk melanjutkan
    // trace yang sama; isinya divalidasi ketat sebelum dipakai.
    let induk = req
        .headers()
        .get("traceparent")
        .and_then(|value| value.to_str().ok())
        .and_then(parse_traceparent);

    let _in_flight = if telemetry.config.metrics_enabled() {
        telemetry.in_flight.fetch_add(1, Ordering::Relaxed);
        Some(InFlightGuard(telemetry.clone()))
    } else {
        None
    };

    let mulai = Instant::now();
    let mulai_unix_nano = unix_nano();
    let response = next.run(req).await;
    let durasi = mulai.elapsed();
    let status = response.status().as_u16();

    if telemetry.config.metrics_enabled() {
        telemetry.record(&method, &route, status, durasi.as_secs_f64());
    }

    if telemetry.config.traces_enabled() {
        let (trace_id, parent_span_id, tersampling) = match &induk {
            // Ikuti keputusan sampling pemanggil bila trace diteruskan.
            Some((trace_id, parent_span_id, sampled)) => {
                (trace_id.clone(), Some(parent_span_id.clone()), *sampled)
            }
            None => {
                let trace_id = id_hex(16);
                let tersampling = tersampling(&trace_id, telemetry.config.sampler_ratio);
                (trace_id, None, tersampling)
            }
        };
        if tersampling {
            telemetry.kirim_span(SpanRecord {
                trace_id,
                span_id: id_hex(8),
                parent_span_id,
                name: format!("{method} {route}"),
                method,
                route,
                status,
                start_unix_nano: mulai_unix_nano,
                end_unix_nano: mulai_unix_nano + durasi.as_nanos(),
            });
        }
    }

    response
}

/// Router khusus listener metrics. Hanya `GET /metrics`; tidak ada route
/// lain dan tidak terhubung ke router publik.
pub fn metrics_router(telemetry: Arc<Telemetry>) -> Router {
    Router::new()
        .route("/metrics", get(metrics_handler))
        .with_state(telemetry)
}

async fn metrics_handler(State(telemetry): State<Arc<Telemetry>>) -> Response {
    let mut response = telemetry.render_prometheus().into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
    );
    *response.status_mut() = StatusCode::OK;
    response
}

/// Jalankan listener metrics sampai task-nya dihentikan pemanggil.
/// Kegagalan bind dikembalikan sebagai error untuk dicatat pemanggil;
/// aplikasi utama tidak boleh ikut jatuh karena metrics.
pub async fn serve_metrics(telemetry: Arc<Telemetry>, addr: SocketAddr) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, metrics_router(telemetry)).await
}

/// Inisialisasi dari env untuk proses server: catat peringatan konfigurasi,
/// jalankan task exporter bila traces aktif. Handle exporter dikembalikan
/// agar pemanggil bisa menunggu flush terakhir saat shutdown.
pub fn init_from_env() -> (Arc<Telemetry>, Option<tokio::task::JoinHandle<()>>) {
    let config = TelemetryConfig::from_env();
    for warning in &config.warnings {
        tracing::warn!("{warning}");
    }
    if let Some(addr) = config.metrics_addr {
        tracing::info!(%addr, "telemetry metrics aktif di listener terpisah");
        if addr.ip().is_unspecified() {
            tracing::warn!(
                "METRICS_ADDR mengikat semua antarmuka; pastikan port metrics tidak dipublikasikan ke jaringan publik"
            );
        }
    }
    if config.traces_enabled() {
        tracing::info!(
            sampler_ratio = config.sampler_ratio,
            service_name = %config.service_name,
            "telemetry traces aktif (OTLP/HTTP JSON)"
        );
    }
    from_config(config)
}

/// Sama dengan `init_from_env` tetapi dari konfigurasi yang sudah jadi,
/// agar bisa diuji.
pub fn from_config(
    config: TelemetryConfig,
) -> (Arc<Telemetry>, Option<tokio::task::JoinHandle<()>>) {
    let (sender, handle) = match &config.traces_endpoint {
        Some(endpoint) => {
            let (sender, receiver) = mpsc::channel(ANTREAN_SPAN);
            let handle = tokio::spawn(exporter_loop(
                endpoint.clone(),
                config.service_name.clone(),
                receiver,
            ));
            (Some(sender), Some(handle))
        }
        None => (None, None),
    };
    (Arc::new(Telemetry::new(config, sender)), handle)
}

/// Task pengirim span. Batch yang gagal dikirim dibuang (dicatat sebagai
/// peringatan tanpa payload dan tanpa URL) dan loop lanjut; kegagalan
/// collector tidak pernah menjatuhkan aplikasi. Kanal tertutup berarti
/// shutdown: sisa batch dikirim dulu sebelum task berhenti.
async fn exporter_loop(
    endpoint: String,
    service_name: String,
    mut receiver: mpsc::Receiver<SpanRecord>,
) {
    let client = match reqwest::Client::builder().timeout(TIMEOUT_EKSPOR).build() {
        Ok(client) => client,
        Err(_) => {
            tracing::error!("gagal membuat klien exporter telemetry; traces dimatikan");
            return;
        }
    };

    while let Some(span_pertama) = receiver.recv().await {
        let mut batch = vec![span_pertama];
        let tenggat = tokio::time::Instant::now() + JEDA_BATCH;
        while batch.len() < BATCH_SPAN {
            match tokio::time::timeout_at(tenggat, receiver.recv()).await {
                Ok(Some(span)) => batch.push(span),
                // Kanal tertutup (shutdown) atau jeda habis: kirim batch ini.
                Ok(None) | Err(_) => break,
            }
        }

        let payload = payload_otlp(&service_name, &batch);
        match client
            .post(&endpoint)
            .header(header::CONTENT_TYPE, "application/json")
            .json(&payload)
            .send()
            .await
        {
            Ok(response) if response.status().is_success() => {}
            Ok(response) => {
                tracing::warn!(
                    status = response.status().as_u16(),
                    jumlah_span = batch.len(),
                    "collector telemetry menolak batch span; batch dibuang"
                );
            }
            Err(error) => {
                tracing::warn!(
                    timeout = error.is_timeout(),
                    koneksi = error.is_connect(),
                    jumlah_span = batch.len(),
                    "gagal mengirim batch span ke collector telemetry; batch dibuang"
                );
            }
        }
    }
}

/// Payload OTLP/HTTP JSON (`ExportTraceServiceRequest`). Angka 64-bit
/// ditulis sebagai string sesuai pemetaan JSON protobuf.
fn payload_otlp(service_name: &str, spans: &[SpanRecord]) -> Value {
    let spans: Vec<Value> = spans
        .iter()
        .map(|span| {
            let mut nilai = json!({
                "traceId": span.trace_id,
                "spanId": span.span_id,
                "name": span.name,
                "kind": 2,
                "startTimeUnixNano": span.start_unix_nano.to_string(),
                "endTimeUnixNano": span.end_unix_nano.to_string(),
                "attributes": [
                    { "key": "http.request.method", "value": { "stringValue": span.method } },
                    { "key": "http.route", "value": { "stringValue": span.route } },
                    { "key": "http.response.status_code", "value": { "intValue": span.status.to_string() } },
                ],
                "status": { "code": if span.status >= 500 { 2 } else { 1 } },
            });
            if let Some(parent) = &span.parent_span_id {
                nilai["parentSpanId"] = json!(parent);
            }
            nilai
        })
        .collect();

    json!({
        "resourceSpans": [{
            "resource": {
                "attributes": [
                    { "key": "service.name", "value": { "stringValue": service_name } },
                ],
            },
            "scopeSpans": [{
                "scope": { "name": "apiamis.telemetry", "version": env!("CARGO_PKG_VERSION") },
                "spans": spans,
            }],
        }],
    })
}

/// Parse header `traceparent` W3C: `versi-traceid-spanid-flags`, semuanya
/// heksadesimal. Nilai yang tidak persis format ini diabaikan.
fn parse_traceparent(value: &str) -> Option<(String, String, bool)> {
    let mut bagian = value.trim().split('-');
    let versi = bagian.next()?;
    let trace_id = bagian.next()?;
    let span_id = bagian.next()?;
    let flags = bagian.next()?;
    if bagian.next().is_some()
        || versi.len() != 2
        || trace_id.len() != 32
        || span_id.len() != 16
        || flags.len() != 2
        || versi == "ff"
        || !versi.bytes().all(|b| b.is_ascii_hexdigit())
        || !trace_id.bytes().all(|b| b.is_ascii_hexdigit())
        || !span_id.bytes().all(|b| b.is_ascii_hexdigit())
        || trace_id.bytes().all(|b| b == b'0')
        || span_id.bytes().all(|b| b == b'0')
    {
        return None;
    }
    let flags = u8::from_str_radix(flags, 16).ok()?;
    Some((
        trace_id.to_ascii_lowercase(),
        span_id.to_ascii_lowercase(),
        flags & 0x01 == 0x01,
    ))
}

/// Keputusan sampling deterministik dari trace id, meniru
/// TraceIdRatioBased: trace yang sama selalu menghasilkan keputusan sama.
fn tersampling(trace_id_hex: &str, ratio: f64) -> bool {
    if ratio <= 0.0 {
        return false;
    }
    if ratio >= 1.0 {
        return true;
    }
    let awalan = u64::from_str_radix(&trace_id_hex[..16], 16).unwrap_or(0);
    (awalan as f64 / u64::MAX as f64) < ratio
}

fn unix_nano() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|durasi| durasi.as_nanos())
        .unwrap_or(0)
}

/// Id heksadesimal acak sepanjang `bytes` byte, tidak pernah nol semua.
/// Sumber acak cukup dari waktu, pid, dan penghitung proses yang diaduk
/// splitmix64; id trace bukan kredensial.
fn id_hex(bytes: usize) -> String {
    static PENGHITUNG: AtomicU64 = AtomicU64::new(0);
    let mut state = (unix_nano() as u64)
        ^ ((std::process::id() as u64) << 32)
        ^ PENGHITUNG.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed);
    let mut out = String::with_capacity(bytes * 2);
    while out.len() < bytes * 2 {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        out.push_str(&format!("{z:016x}"));
    }
    out.truncate(bytes * 2);
    if out.bytes().all(|b| b == b'0') {
        out.replace_range(0..1, "1");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request as HttpRequest};
    use tower::ServiceExt;

    fn config_dari(pairs: &[(&str, &str)]) -> TelemetryConfig {
        TelemetryConfig::from_pairs(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<Vec<_>>(),
        )
    }

    fn router_uji(telemetry: Arc<Telemetry>) -> Router {
        Router::new()
            .route("/api/pekerjaan/{id}", get(|| async { "ok" }))
            .fallback(|| async { StatusCode::NOT_FOUND })
            .layer(axum::middleware::from_fn_with_state(telemetry, middleware))
    }

    #[test]
    fn config_mati_bila_env_tidak_di_set() {
        let config = config_dari(&[]);
        assert!(!config.enabled());
        assert!(config.warnings.is_empty());
        assert_eq!(config.sampler_ratio, 0.1);

        // Nilai kosong sama dengan tidak di-set, seperti di Coolify.
        let config = config_dari(&[("METRICS_ADDR", ""), ("OTEL_EXPORTER_OTLP_ENDPOINT", "  ")]);
        assert!(!config.enabled());
    }

    #[test]
    fn config_aktif_dan_nilai_tidak_valid_dinonaktifkan() {
        let config = config_dari(&[
            ("METRICS_ADDR", "127.0.0.1:9464"),
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://otel-collector:4318"),
            ("OTEL_TRACES_SAMPLER_ARG", "0.25"),
            ("OTEL_SERVICE_NAME", "apiamis-uji"),
        ]);
        assert!(config.metrics_enabled());
        assert!(config.traces_enabled());
        assert_eq!(
            config.traces_endpoint.as_deref(),
            Some("http://otel-collector:4318/v1/traces")
        );
        assert_eq!(config.sampler_ratio, 0.25);
        assert_eq!(config.service_name, "apiamis-uji");

        // Endpoint yang sudah lengkap tidak digandakan path-nya.
        let config = config_dari(&[(
            "OTEL_EXPORTER_OTLP_ENDPOINT",
            "https://collector.internal:4318/v1/traces/",
        )]);
        assert_eq!(
            config.traces_endpoint.as_deref(),
            Some("https://collector.internal:4318/v1/traces")
        );

        // Alamat/endpoint/sampler rusak: bagian itu mati, ada peringatan,
        // aplikasi tidak ikut gagal.
        let config = config_dari(&[
            ("METRICS_ADDR", "bukan-alamat"),
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "ftp://collector:4318"),
            ("OTEL_TRACES_SAMPLER_ARG", "banyak"),
        ]);
        assert!(!config.enabled());
        assert_eq!(config.warnings.len(), 3);

        // Kredensial di URL endpoint ditolak.
        let config = config_dari(&[(
            "OTEL_EXPORTER_OTLP_ENDPOINT",
            "http://user:rahasia@collector:4318",
        )]);
        assert!(!config.traces_enabled());

        // Rasio di luar rentang dijepit.
        let config = config_dari(&[("OTEL_TRACES_SAMPLER_ARG", "7")]);
        assert_eq!(config.sampler_ratio, 1.0);
    }

    #[tokio::test]
    async fn metrics_memakai_template_route_bukan_uri_mentah() {
        let config = config_dari(&[("METRICS_ADDR", "127.0.0.1:9464")]);
        let telemetry = Arc::new(Telemetry::new(config, None));
        let router = router_uji(telemetry.clone());

        let response = router
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/pekerjaan/12345?token=rahasia&nama=Seseorang")
                    .header("authorization", "Bearer rahasia")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        // Path tak dikenal tidak menjadi label sendiri-sendiri.
        let response = router
            .oneshot(
                HttpRequest::builder()
                    .uri("/hasil-pindaian-acak")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        let render = telemetry.render_prometheus();
        assert!(render.contains(
            "apiamis_http_requests_total{method=\"GET\",route=\"/api/pekerjaan/{id}\",status=\"200\"} 1"
        ));
        assert!(render.contains(
            "apiamis_http_requests_total{method=\"GET\",route=\"unmatched\",status=\"404\"} 1"
        ));
        assert!(render.contains("apiamis_http_request_duration_seconds_bucket{"));
        assert!(render.contains("le=\"+Inf\""));
        assert!(render.contains("apiamis_http_requests_in_flight 0"));
        for bocor in [
            "12345",
            "rahasia",
            "Seseorang",
            "hasil-pindaian-acak",
            "token",
        ] {
            assert!(!render.contains(bocor), "metrics membocorkan {bocor}");
        }
    }

    #[tokio::test]
    async fn method_asing_dilabeli_other() {
        let config = config_dari(&[("METRICS_ADDR", "127.0.0.1:9464")]);
        let telemetry = Arc::new(Telemetry::new(config, None));
        let router = router_uji(telemetry.clone());

        let response = router
            .oneshot(
                HttpRequest::builder()
                    .method("BREW")
                    .uri("/api/pekerjaan/7")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
        let render = telemetry.render_prometheus();
        assert!(render.contains("method=\"OTHER\""));
        assert!(!render.contains("BREW"));
    }

    #[tokio::test]
    async fn span_hanya_berisi_method_route_status() {
        let config = config_dari(&[
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://collector:4318"),
            ("OTEL_TRACES_SAMPLER_ARG", "1"),
        ]);
        let (sender, mut receiver) = mpsc::channel(8);
        let telemetry = Arc::new(Telemetry::new(config, Some(sender)));
        let router = router_uji(telemetry);

        let trace_id = "0123456789abcdef0123456789abcdef";
        let response = router
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/pekerjaan/98765?nik=3201234567890001")
                    .header("authorization", "Bearer rahasia")
                    .header("traceparent", format!("00-{trace_id}-0123456789abcdef-01"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let span = receiver.try_recv().expect("span harus terkirim");
        assert_eq!(span.trace_id, trace_id);
        assert_eq!(span.parent_span_id.as_deref(), Some("0123456789abcdef"));
        assert_eq!(span.name, "GET /api/pekerjaan/{id}");
        assert_eq!(span.status, 200);
        assert!(span.end_unix_nano >= span.start_unix_nano);

        let payload = payload_otlp("apiamis", &[span]).to_string();
        assert!(payload.contains("\"http.route\""));
        assert!(payload.contains("/api/pekerjaan/{id}"));
        for bocor in ["98765", "3201234567890001", "rahasia", "nik"] {
            assert!(!payload.contains(bocor), "payload membocorkan {bocor}");
        }
    }

    #[tokio::test]
    async fn sampling_nol_tidak_mengirim_span() {
        let config = config_dari(&[
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://collector:4318"),
            ("OTEL_TRACES_SAMPLER_ARG", "0"),
        ]);
        let (sender, mut receiver) = mpsc::channel(8);
        let telemetry = Arc::new(Telemetry::new(config, Some(sender)));
        let router = router_uji(telemetry);

        let response = router
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/pekerjaan/1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn traceparent_tidak_valid_diabaikan() {
        assert!(parse_traceparent("00-xyz-abc-01").is_none());
        assert!(
            parse_traceparent("ff-0123456789abcdef0123456789abcdef-0123456789abcdef-01").is_none()
        );
        assert!(
            parse_traceparent("00-00000000000000000000000000000000-0123456789abcdef-01").is_none()
        );
        let (trace_id, span_id, sampled) =
            parse_traceparent("00-0123456789ABCDEF0123456789ABCDEF-0123456789ABCDEF-00").unwrap();
        assert_eq!(trace_id, "0123456789abcdef0123456789abcdef");
        assert_eq!(span_id, "0123456789abcdef");
        assert!(!sampled);
    }

    /// Exporter benar-benar mem-POST payload OTLP JSON ke endpoint dan
    /// berhenti rapi setelah kanal ditutup (flush saat shutdown).
    #[tokio::test]
    async fn exporter_mengirim_ke_collector_dan_flush_saat_shutdown() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            // Baca sampai header lengkap dan body sesuai Content-Length.
            loop {
                let n = socket.read(&mut chunk).await.unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                let teks = String::from_utf8_lossy(&buf);
                if let Some(posisi) = teks.find("\r\n\r\n") {
                    let panjang: usize = teks[..posisi]
                        .lines()
                        .find_map(|baris| {
                            baris
                                .to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|v| v.trim().parse().ok())
                        })
                        .unwrap_or(0);
                    if buf.len() >= posisi + 4 + panjang {
                        break;
                    }
                }
            }
            socket
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
                .await
                .unwrap();
            String::from_utf8_lossy(&buf).to_string()
        });

        let config = config_dari(&[
            ("OTEL_EXPORTER_OTLP_ENDPOINT", &format!("http://{addr}")),
            ("OTEL_TRACES_SAMPLER_ARG", "1"),
        ]);
        let (telemetry, handle) = from_config(config);
        let router = router_uji(telemetry.clone());
        let response = router
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/pekerjaan/42")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        // Tutup kanal: exporter harus mengirim sisa batch lalu berhenti,
        // tanpa menunggu jeda batch penuh.
        telemetry.shutdown_exporter();
        tokio::time::timeout(Duration::from_secs(10), handle.unwrap())
            .await
            .expect("exporter harus berhenti setelah shutdown")
            .unwrap();

        let request = tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("collector uji harus menerima request")
            .unwrap();
        assert!(request.starts_with("POST /v1/traces"), "{request}");
        assert!(request.contains("\"service.name\""));
        assert!(request.contains("\"stringValue\":\"apiamis\""));
        assert!(request.contains("GET /api/pekerjaan/{id}"));
        assert!(!request.contains("/api/pekerjaan/42"));
    }

    /// Listener metrics terpisah benar-benar melayani `GET /metrics`.
    #[tokio::test]
    async fn listener_metrics_melayani_render_prometheus() {
        let config = config_dari(&[("METRICS_ADDR", "127.0.0.1:0")]);
        let telemetry = Arc::new(Telemetry::new(config, None));
        telemetry.record("GET", "/up", 200, 0.01);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, metrics_router(telemetry))
                .await
                .unwrap();
        });

        let response = reqwest::get(format!("http://{addr}/metrics"))
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 200);
        let body = response.text().await.unwrap();
        assert!(body.contains(
            "apiamis_http_requests_total{method=\"GET\",route=\"/up\",status=\"200\"} 1"
        ));
        server.abort();
    }
}
