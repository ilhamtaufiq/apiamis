<img src="docs/assets/logo-arumanis.png" alt="arumanis" width="64" />

# APIAMIS

Backend API ekosistem arumanis untuk data air minum, sanitasi, perumahan, dan pertanahan Kabupaten Cianjur. APIAMIS adalah sumber kebenaran data dan otorisasi: frontend menampilkan data, tetapi keputusan akses dan validasi bisnis ditegakkan di sini.

Produksi: [apiamis.cianjur.space](https://apiamis.cianjur.space)

## Repo terkait

| Repo | Peran | Produksi |
| --- | --- | --- |
| [arumanis](https://github.com/ilhamtaufiq/arumanis) | Portal utama dan dashboard arumanis+ | arumanis.cianjur.space |
| [apiamis](https://github.com/ilhamtaufiq/apiamis) | Backend API dan sumber kebenaran data | apiamis.cianjur.space |
| [arumanis-pengawasan](https://github.com/ilhamtaufiq/arumanis-pengawasan) | Panel pengawas lapangan | pengawasan.arumanis.cianjur.space |
| [arsgis](https://github.com/ilhamtaufiq/arsgis) | WebGIS perpipaan SPAM | arsgis.cianjur.space |

Portal dan panel pengawasan memanggil API ini langsung dari browser. arsgis tidak memakai sesi pengguna; ia menyinkronkan data SPAM/SPM secara baca-saja lewat API publik ber-API-key (`/api/public/v1/*`).

## Tanggung jawab

- **Pekerjaan dan kontrak** — kegiatan, pekerjaan, kontrak beserta addendum dan register dokumen, penyedia, penerima manfaat, dan output.
- **Tiga bidang arumanis+** — pemetaan kegiatan ke bidang AMS (Air Minum dan Sanitasi), PKP (Perumahan dan Permukiman), dan Bangtah (Bangunan Gedung dan Pertanahan), termasuk otorisasi user per bidang untuk endpoint arumanis+.
- **Air minum dan sanitasi** — unit SPAM, capaian SPM sanitasi, survei lokasi, dan data perpipaan.
- **Pengawasan lapangan** — penugasan pengawas, input progres, checklist, foto, dan tiket.
- **Wilayah** — kecamatan, desa, dan GeoJSON batas desa.
- **Dokumen dan berkas** — template kontrak, ekspor Excel/PPTX, NPHD, berita acara, penyimpanan berkas dan foto, serta integrasi ONLYOFFICE.
- **Akses** — pengguna, peran, izin menu dan rute, sesi login (termasuk Google OAuth), dan kunci API untuk layanan lain.
- **Operasional** — audit log, notifikasi, WhatsApp, sinkronisasi SPSE, backup, dan asisten AI.

## Arsitektur

```mermaid
flowchart LR
    Portal["arumanis<br/>portal + arumanis+"]
    Panel["arumanis-pengawasan<br/>panel pengawas"]
    Gis["arsgis<br/>WebGIS SPAM"]
    Api["APIAMIS<br/>Rust / Axum"]
    Db[("MySQL")]
    Files[("Penyimpanan berkas")]

    Portal -->|REST, sesi pengguna| Api
    Panel -->|REST, sesi pengguna| Api
    Gis -->|REST baca-saja, API key| Api
    Api --> Db
    Api --> Files
```

Workspace Rust terdiri dari tiga crate:

| Crate | Isi |
| --- | --- |
| `crates/api` | Binary server (`apiamis-api`): router, handler per domain, migrator, dan subcommand CLI |
| `crates/auth` | Login dan sesi, kompatibel dengan skema token/cookie yang dipakai frontend |
| `crates/shared` | Konfigurasi dari environment dan tipe error API |

Di produksi, binary berjalan di dalam container bersama Apache: Apache melayani berkas publik di `/storage` dan meneruskan `/`, `/up`, dan `/api` ke binary Rust.

## Stack

| Komponen | Pilihan |
| --- | --- |
| Bahasa | Rust (edition 2021, toolchain stable) |
| Web framework | Axum 0.8 di atas Tokio 1 |
| Database | MySQL, diakses lewat SQLx 0.8 |
| Konfigurasi | Environment variable (`.env` untuk lokal) |
| Deployment | Docker (image di `Dockerfile` akar repo), dioperasikan manual |

## Menjalankan secara lokal

Prasyarat: Rust stable, MySQL yang bisa diakses, serta `cmake` dan `clang` (dibutuhkan sebagian dependensi saat build).

```bash
cp .env.rust.example .env   # di akar repo; isi nilai yang bertanda <...>
cd rust
cargo run -p api -- migrate # jalankan migrasi database
cargo run -p api            # server di http://localhost:8000 (APP_PORT)
```

Pemeriksaan cepat setelah server jalan: `GET /up` dan `GET /api/health`.

Binary yang sama juga menyediakan subcommand operasional, antara lain `migrate`, `sync-route-permissions`, dan pengelolaan kunci API publik (`create-api-key`, `list-api-keys`, `revoke-api-key`). Lihat `rust/crates/api/src/main.rs` untuk daftar lengkapnya.

## Variabel lingkungan

Rujukan lengkapnya adalah [`.env.rust.example`](.env.rust.example). Kelompok utamanya:

| Kelompok | Variabel |
| --- | --- |
| Aplikasi | `APP_NAME`, `APP_ENV`, `APP_URL`, `APP_PORT`, `FRONTEND_URL`, `PENGAWAS_APP_BASE_URL` |
| Database | `DATABASE_URL`, `DB_MAX_CONNECTIONS`, `DB_IDLE_TIMEOUT_SECS` |
| Kunci | `APP_KEY` (harus konsisten antar-deploy; menggantinya membuat data terenkripsi lama tidak terbaca) |
| Sesi | `SANCTUM_TOKEN_EXPIRATION`, `SESSION_COOKIE_NAME`, `SESSION_COOKIE_SECURE`, `SESSION_COOKIE_DOMAIN`, `ARUMANIS_AUTH_COOKIE`, `ARUMANIS_IMPERSONATOR_COOKIE`, `MAINTENANCE_BYPASS_EMAILS` |
| Google OAuth | `GOOGLE_CLIENT_ID`, `GOOGLE_CLIENT_SECRET`, `GOOGLE_REDIRECT_URI`, `MOBILE_OAUTH_CALLBACK_URL` |
| Berkas | `PUBLIC_STORAGE_PATH`, `PRIVATE_STORAGE_PATH`, `SPAM_IMPORT_DIR`, `KONTRAK_TEMPLATE_DIR`, `VILLAGE_GEOJSON_PATH`, `ONLYOFFICE_TEMP_DIR` |
| ONLYOFFICE | `ONLYOFFICE_DOCUMENT_SERVER_URL`, `ONLYOFFICE_JWT_SECRET`, `ONLYOFFICE_CALLBACK_URL`, `ONLYOFFICE_DOWNLOAD_TOKEN_TTL` |
| SPSE | `SPSE_BASE_URL`, `SPSE_LPSE_SLUG`, `SPSE_PPK_NAMA`, `SPSE_PPK_NIP`, `SPSE_PPK_JABATAN`, `SPSE_PPK_NO_SK`, `SPSE_SATKER_KOTA`, `SPSE_SATKER_ALAMAT`, `SPSE_CARA_PEMBAYARAN` |
| WhatsApp | `WA_API_URL`, `WA_API_KEY`, `WA_SESSION_ID` |
| Scan dokumen | `SCAN_MODEL_PATH`, `SCAN_KONKURENSI` |
| AI | `AI_BASE_URL`, `AI_API_KEY`, `AI_MODEL`, `AI_COMPACT_MODEL`, `AI_NATIVE_TOOLS` |
| Lainnya | `CACHE_PREFIX`, `RUST_BODY_LIMIT_BYTES`, `RUST_REQUEST_TIMEOUT_SECS` |

Jangan commit `.env` berisi nilai asli. Di produksi, variabel yang sama diisi sebagai environment variable pada platform deploy.

## Struktur direktori

```text
rust/
  Cargo.toml            workspace (api, auth, shared)
  crates/api/           binary server, handler, migrator
  crates/auth/          login dan sesi
  crates/shared/        konfigurasi dan error API
  migrations/           skema SQL, tertanam di binary saat build
docker/                 konfigurasi Apache di dalam image
resources/geojson/      GeoJSON desa, dibaca saat runtime
storage/app/templates/  template dokumen, dibaca saat runtime
models/                 bobot model scan dokumen (DocAligner LCNet100)
docs/backend/           dokumentasi operasional backend
Dockerfile              build multi-stage: binary Rust + Apache
docker-entrypoint.sh    migrasi, lalu menjalankan API
```

## Migrasi database

Migrasi dijalankan oleh binary itu sendiri, bukan alat eksternal:

```bash
cd rust
cargo run -p api -- migrate
# atau, pada binary hasil build: apiamis-api migrate
```

File SQL di `rust/migrations/` (baseline `0000` dan seterusnya) disisipkan ke binary saat build dan didaftarkan berurutan di `rust/crates/api/src/migrate.rs`. Pada database kosong baseline dijalankan penuh; pada database yang sudah berjalan, hanya migrasi yang belum tercatat yang diterapkan. Menambah migrasi berarti menambah file SQL baru **dan** mendaftarkannya di `migrate.rs`.

Perhatian: DDL MySQL tidak bisa di-rollback. Migrasi yang gagal di tengah harus diperbaiki manual, jadi uji dulu di database lokal.

## Pengujian

Verifikasi dilakukan lokal sebelum merge; repo ini tidak memakai CI.

```bash
cd rust
cargo test --workspace        # atau batasi ke modul yang diubah
cargo fmt --all -- --check
```

## Deployment

```bash
docker build -t apiamis .
docker run -d -p 8080:80 --env-file .env apiamis
```

Container menjalankan `docker-entrypoint.sh`: migrasi terlebih dahulu, lalu API sebagai `www-data` di belakang Apache. Jika migrasi gagal, API tidak dijalankan.

Catatan produksi (Coolify):

- Isi semua variabel dari `.env.rust.example` sebagai environment variable; `APP_ENV=production` dan `SESSION_COOKIE_SECURE=true`.
- Pasang volume persisten untuk `storage/app/public` dan `storage/app/private`.
- Scan dokumen berjalan di dalam apiamis, tanpa aplikasi Coolify terpisah: deploy apiamis lalu arumanis. Image memasang library ONNX Runtime resmi Microsoft (checksum terpin di Dockerfile, dimuat dinamis oleh crate `ort`) plus bobot model dari `models/`; bobot tidak diunduh. Rinciannya di [`docs/backend/scan-dokumen.md`](docs/backend/scan-dokumen.md).
- Arahkan domain ke `https://apiamis.cianjur.space`; CORS hanya untuk origin portal dan panel pengawasan.

## Mengubah kontrak API

Bentuk request/response dan aturan akses adalah kontrak dengan tiga klien. Jika harus berubah:

1. Ubah handler, query, dan cakupan akses di repo ini, termasuk migrasi bila perlu.
2. Sesuaikan pemanggil di [arumanis](https://github.com/ilhamtaufiq/arumanis) dan [arumanis-pengawasan](https://github.com/ilhamtaufiq/arumanis-pengawasan).
3. Untuk `/api/public/v1/*`, utamakan perubahan aditif agar sinkronisasi arsgis tidak putus.

Dokumentasi operasional lebih lanjut ada di [`docs/backend/`](docs/backend/), termasuk referensi API, database, izin rute, dan kunci API publik.

## Kontribusi

Baca [CONTRIBUTING.md](CONTRIBUTING.md) untuk alur branch, verifikasi lokal, dan cara membuka pull request. Judul dan isi PR dapat di-generate otomatis dari commit dan file yang berubah dengan `node scripts/git-pr.mjs --dry-run`; keterangan merge di-generate dengan `node scripts/git-merge.mjs <nomor-pr>`.

## Lisensi

[MIT](LICENSE) — Copyright (c) 2025 arumanis. Dependensi pihak ketiga beserta lisensinya dicatat di [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
