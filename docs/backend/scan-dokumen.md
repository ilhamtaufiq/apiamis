# Scan dokumen

`POST /api/scan/halaman` mengubah foto satu halaman menjadi hasil seperti
scan: empat sudut kertas dideteksi model DocAligner LCNet100, kertas
dipotong dan diluruskan dengan warp perspektif, pencahayaan diratakan,
kertas diputihkan, dan teks ditajamkan. Yang dikembalikan hanya
kertasnya, tanpa objek lain di latar.

Inferensi berjalan di dalam proses apiamis memakai crate `ort`
(ONNX Runtime CPU). Tidak ada layanan scan terpisah dan tidak ada
aplikasi Coolify baru; urutan deploy cukup apiamis lalu arumanis.

## Permintaan dan respons

Login wajib; semua user login boleh memakai endpoint ini (route layanan
mandiri, seperti OCR ekstrak). Multipart form:

| Bagian | Wajib | Isi |
| --- | --- | --- |
| `image` | ya | Gambar JPEG/PNG maks 5 MiB (`file` diterima sebagai alias). Klien mengompres dulu: sisi panjang 2480px, JPEG q85. |
| `mode` | tidak | `warna` (bawaan), `abu`, atau `hitam-putih` (threshold adaptif). |
| `corners` | tidak | JSON 4 titik `[x, y]` ternormalisasi 0..1, urutan kiri-atas, kanan-atas, kanan-bawah, kiri-bawah. Untuk koreksi manual; bila ada, deteksi dilewati. |

Respons sukses: JPEG hasil bersih, sisi panjang maks 2480px, kualitas
85. Rasio hasil di-snap ke A4/F4/Letter bila rasio tampak dekat (selisih
relatif sampai 20%, karena perspektif foto memampatkan rasio tampak);
dokumen yang rasionya jauh dari format kertas memakai rasio tampak apa
adanya.

Header respons: `X-Scan-Deteksi-Ms`, `X-Scan-Warp-Ms`, `X-Scan-Rapi-Ms`,
`X-Scan-Total-Ms`, `X-Scan-Model`, `X-Scan-Confidence`, dan
`X-Scan-Sudut` (JSON 4 sudut ternormalisasi, urutan kiri-atas,
kanan-atas, kanan-bawah, kiri-bawah; UI memakai ini sebagai titik awal
koreksi manual).

Galat berbentuk `{"message": "...", "kode": "..."}`:

| Status | Kode | Arti |
| --- | --- | --- |
| 413 | `terlalu_besar` | Gambar melebihi 5 MiB. |
| 422 | `gambar_tidak_valid` | Bukan JPEG/PNG, kosong, atau resolusi terlalu besar. |
| 422 | `mode_tidak_valid` | Mode di luar `warna`, `abu`, `hitam-putih`. |
| 422 | `corners_tidak_valid` | Corners bukan 4 titik ternormalisasi yang membentuk bidang wajar. |
| 422 | `dokumen_tidak_terdeteksi` | Kertas tidak ketemu atau tidak meyakinkan; pesan `message` bisa ditampilkan ke pengguna untuk foto ulang. |
| 429 | `sibuk`, `rate_limit` | Konkurensi penuh, atau kuota per user habis (120 per 5 menit). |
| 503 | `model_tidak_tersedia` | Model gagal dimuat; lihat log startup dan `GET /api/health`. |
| 504 | `timeout` | Proses melewati batas waktu 45 detik. |

Endpoint halaman ini tidak menyimpan berkas dan isi dokumen tidak
dicatat. Log satu baris per permintaan berisi status, mode, ukuran masuk/keluar, dan `total_ms`;
waktu normal per halaman di bawah satu detik.

## Environment variable

| Variabel | Bawaan | Keterangan |
| --- | --- | --- |
| `SCAN_MODEL_PATH` | `models/docaligner-lcnet100.onnx` | Path bobot model. Image Docker mengisinya ke `/var/www/html/models/docaligner-lcnet100.onnx`. |
| `SCAN_KONKURENSI` | `4` | Permintaan scan bersamaan maksimum (1..16), sekaligus jumlah session ONNX di pool. Naikkan hanya bila CPU host sanggup; tiap inferensi memakai sampai dua thread. |

Model dimuat sekali saat startup (pemanasan di thread blocking, tidak
menunda server naik). Bila gagal dimuat, log startup mencatat alasannya,
`GET /api/health` melaporkan `"scan": {"model": "docaligner-lcnet100",
"termuat": false}`, endpoint scan membalas 503, dan fitur lain tetap
hidup.

## Model dan build

Bobot `models/docaligner-lcnet100.onnx` (4.767.987 byte) di-commit
sekali ke repo; checksum SHA-256 dan notice sumber/lisensi ada di
`models/SHA256SUMS` dan `models/NOTICE.md`. Ringkasnya: kode DocAligner
dari DocsaidLab berlisensi Apache-2.0, lisensi bobot tidak dinyatakan
terpisah secara konsisten oleh sumbernya, dan distribusi resmi bobot
lewat Google Drive di paket Python, bukan URL CDN yang stabil. Model
yang lebih besar (FastViT-SA24, sekitar 80 MB) tidak ikut repo.

Crate `ort` di-pin persis (`=2.0.0-rc.15`) dengan fitur `load-dynamic`:
binary tidak menaut library ONNX Runtime saat build, library resmi
Microsoft dimuat saat runtime dari env `ORT_DYLIB_PATH`. Jalur ini
dipilih karena CDN binary bawaan ort (`cdn.pyke.io`) membalas 403 dari
jaringan build yang diuji, sedangkan rilis resmi GitHub bisa
diverifikasi checksum-nya. Konsekuensinya:

- Dockerfile mengunduh tarball rilis resmi ONNX Runtime 1.31.0 (cocok
  API crate ort `api-31`) dari GitHub Microsoft, memverifikasi SHA-256
  yang di-pin di Dockerfile, lalu memasang `libonnxruntime.so*` ke
  `/usr/local/lib` image runtime dan mengisi `ORT_DYLIB_PATH`. Naikkan
  versi library dan crate ort bersamaan secara manual.
- Bobot model tidak diunduh di mana pun; bobot ada di `models/` repo
  dan disalin ke image.
- Untuk jalan lokal di luar Docker, unduh rilis yang sama dan arahkan
  `ORT_DYLIB_PATH` ke `lib/libonnxruntime.so` hasil ekstrak, mis.
  `ORT_DYLIB_PATH=/tmp/ort-1.31/lib/libonnxruntime.so cargo test -p api
  --lib scan::`. Tanpa library itu endpoint scan membalas 503 dan log
  startup menyebut path yang gagal dimuat.

## Penyimpanan hasil scan per pengguna

PDF hasil akhir yang dibuat klien bisa disimpan di server supaya dibuka
lagi dari perangkat lain. Kepemilikan ketat per pengguna: admin pun
hanya melihat miliknya sendiri, dan baris milik orang lain selalu
dibalas 404 sama seperti baris yang tidak ada. Semua endpoint wajib
login dan merupakan route layanan mandiri seperti scan halaman (semua
user login boleh, handler memeriksa kepemilikan; tidak ada seed
`route_permissions` ber-role).

| Endpoint | Isi |
| --- | --- |
| `POST /api/scan/simpan` | Multipart: `file` PDF maks 50 MiB (magic bytes `%PDF-` dicek, bukan nama/MIME klien), `judul` opsional (maks 255 karakter, akhiran `.pdf` dibuang; kosong memakai pola `scan-arumanis-YYYYMMDD-HHmm` jam WIB), `jumlah_halaman` opsional (bilangan bulat 1..10000, kosong berarti tidak diketahui). Balasan 201: `{id, judul, jumlah_halaman, ukuran_bytes, created_at}`. Rate limit 30 simpan per 5 menit per user. |
| `GET /api/scan/daftar` | `{data: [{id, judul, jumlah_halaman, ukuran_bytes, created_at}]}` milik pemanggil saja, terbaru dulu, maks 1000 baris. |
| `GET /api/scan/{id}/unduh` | PDF `attachment` dengan nama berkas dari judul (`{judul}.pdf`, dibersihkan dari pemisah path/kutip/kontrol; judul non-ASCII lewat `filename*` UTF-8). Bukan pemilik: 404. Rate limit 120 unduh per 5 menit per user. |
| `DELETE /api/scan/{id}` | Hapus baris metadata, baris media, dan berkasnya. Balasan `{success: true, message: "..."}`. Bukan pemilik: 404 dan tidak ada yang terhapus. |

Galat berbentuk `{"message": "...", "kode": "..."}`: 401 `tidak_login`,
404 `tidak_ditemukan`, 413 `terlalu_besar`, 422 `pdf_tidak_valid` /
`judul_tidak_valid` / `jumlah_halaman_tidak_valid` /
`multipart_tidak_valid`, 429 `rate_limit`.

Metadata ada di tabel `tbl_scan_dokumen` (migrasi `0035_scan_dokumen`,
jalan otomatis saat deploy karena entrypoint menjalankan
`apiamis-api migrate` sebelum API naik). Berkas memakai pola media
existing: baris `media` model `App\Models\ScanDokumen`, koleksi
`scan/dokumen`, nama di disk `{uuid}.pdf` di akar storage yang sama
dengan berkas lain, dan `tbl_scan_dokumen.media_id` merujuk baris media
itu. URL `/storage` tidak pernah diberikan ke klien; bila ditebak,
guard `/storage` (kelas `ScanDokumen`, lihat `STORAGE_GUARD.md`) hanya
mengizinkan pemilik, anonim 401 dan user lain 403.

## Tahap berikut

- UVDoc untuk meluruskan halaman melengkung belum masuk tahap ini;
  halaman melengkung saat ini hanya di-warp perspektif.
- Sudut hasil model tidak di-snap ke tepi klasik (kontur); error sudut
  model pada benchmark sintetis sudah kecil dan snap berisiko menggeser
  sudut pada latar kontras rendah.
