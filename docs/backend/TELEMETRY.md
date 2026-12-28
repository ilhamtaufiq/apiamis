# Telemetry apiamis

Telemetry tahap 1 untuk apiamis: metrics HTTP per endpoint untuk
Prometheus/Grafana dan traces per request yang diekspor sebagai OTLP/HTTP
JSON. Log terstruktur (Loki) dan telemetry frontend adalah tahap
berikutnya dan belum termasuk di sini.

Semua mati secara bawaan. Tanpa variabel lingkungan di bawah, perilaku
apiamis sama seperti sebelumnya: tidak ada listener baru dan tidak ada
data yang dikirim keluar.

## Metrics

Aktifkan dengan `METRICS_ADDR`, misalnya `127.0.0.1:9464`. Metrics
dilayani listener terpisah di luar router publik (`GET /metrics` saja),
sehingga tidak ikut route-permissions dan tidak bisa diakses dari
internet. Ikat ke loopback atau jaringan internal container; jangan
publikasikan port ini ke host publik. Prometheus men-scrape alamat
tersebut dari jaringan internal yang sama.

Metrics yang tersedia:

- `apiamis_http_requests_total` — counter request selesai.
- `apiamis_http_request_duration_seconds` — histogram durasi request.
- `apiamis_http_requests_in_flight` — gauge request yang sedang diproses.
- `apiamis_telemetry_spans_dropped_total` — span yang dibuang karena
  antrean exporter penuh.

Label hanya `method`, `route` (template route, mis.
`/api/pekerjaan/{id}`), dan `status`. Route yang tidak cocok dilabeli
`unmatched`.

Contoh scrape Prometheus:

```yaml
scrape_configs:
  - job_name: apiamis
    static_configs:
      - targets: ["apiamis:9464"]
```

## Traces

Aktifkan dengan `OTEL_EXPORTER_OTLP_ENDPOINT`, misalnya
`http://otel-collector:4318`. apiamis mengirim satu span server per
request ter-sampling ke `<endpoint>/v1/traces` dalam format OTLP/HTTP
JSON, dibatch dan dengan timeout; kegagalan collector tidak menjatuhkan
aplikasi dan batch yang gagal dibuang. Saat shutdown (SIGTERM/Ctrl-C),
sisa batch dikirim sebelum proses berhenti.

- `OTEL_TRACES_SAMPLER_ARG`: rasio sampling 0..=1, bawaan `0.1`.
  Header `traceparent` masuk diteruskan: trace yang sama dilanjutkan dan
  keputusan sampling pemanggil diikuti.
- `OTEL_SERVICE_NAME`: nama layanan di resource span, bawaan `apiamis`.

Atribut span hanya `http.request.method`, `http.route` (template), dan
`http.response.status_code`. Belum ada span anak untuk query database
dan belum ada propagasi konteks keluar.

Collector dan penyimpanan trace (mis. Tempo) belum termasuk perubahan
ini dan harus disiapkan terpisah sebelum endpoint diaktifkan. Arahkan
endpoint ke OpenTelemetry Collector internal, bukan ke layanan pihak
ketiga.

## Privasi dan retensi

URI mentah, query string, header, cookie, token, body request, nama/NIK
penerima, dan SQL tidak pernah dicatat di metrics maupun span. Endpoint
collector dengan kredensial di URL ditolak.

Disk host produksi sudah kritis, jadi retensi metrics dan traces
disarankan pendek: 7–14 hari, dengan sampling traces tetap rendah.
Naikkan hanya setelah ruang disk dan kebutuhan nyata terbukti.
