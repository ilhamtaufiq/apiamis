# Guard berkas `/storage`

Berkas media disajikan di URL `/storage/{media_id}/{file}` dan
`/storage/{media_id}/conversions/{file}`. URL dan berkas existing tidak
berubah dan tidak dipindah; yang berubah adalah siapa yang boleh
membacanya.

## Tahapan

1. **Guard di Rust** (`rust/crates/api/src/storage_guard.rs`): route
   `GET /storage/...` mencari baris `media`, mengklasifikasikan koleksi
   publik/privat, menerapkan otorisasi per koleksi, lalu men-streaming
   berkas (mendukung `Range`). Tahap ini inert di produksi selama Apache
   masih meng-alias `/storage` statis.
2. **Klien** (repo frontend/mobile): pastikan pratinjau PDF, thumbnail,
   avatar, dan foto mobile memakai kredensial di bawah.
3. **Verifikasi live** guard lewat akses langsung ke Rust sebelum cutover.
4. **Cutover Apache** (`docker/000-rust.conf`): berhenti menyajikan
   `/storage` statis, proxy ke Rust. PR terpisah, merge/deploy paling
   akhir, hanya setelah tahap 1-2 live dan terverifikasi.

## Klasifikasi

Publik tanpa login:

- `AppSetting`/`app-settings` hanya key `logo`, `favicon`, `login_cover`.
  Key lain termasuk `kontrak_template_*` dan key tak dikenal: admin.
- `BlogAsset` (`blog/videos`, `blog/video-posters`) yang tertaut artikel
  `is_published=1 AND is_internal=0`, serta media koleksi tak dikenal yang
  dirujuk `cover_image`/`content` artikel terbit non-internal.
  Draft/internal/yatim: pemilik aset atau admin.

Privat (login + scope per koleksi): berkas pekerjaan/kontrak, foto
pekerjaan, addendum, ringkasan preview kontrak, dokumen penyedia, SK
(admin), usulan kegiatan, lampiran tiket, foto survey lokasi, foto
SKP, drive pengguna, tool PDF, hasil scan dokumen (pemilik saja,
tanpa admin), lampiran event, lampiran catatan, story Lounge yang
masih hidup, post lapangan, avatar, dan KML peripaan.
Koleksi tak dikenal selain rujukan blog di atas: 404 (fail-closed).
`conversions/` mengikuti induknya.

Hasil penolakan: anonim ke privat 401, login tetapi tidak berhak 403,
media/koleksi tidak dikenal 404.

## Kredensial

- Cookie `arumanis_token`/`arumanis_session` atau `Authorization: Bearer`
  (sama dengan endpoint API lain).
- Signed URL HMAC `?exp=&sig=` TTL 72 jam khusus foto pekerjaan
  (`Foto`/`foto/pekerjaan`, termasuk thumbnail), diterbitkan API pada
  `foto_url`/`foto_thumb_url` dan URL foto terkait. Untuk klien mobile
  pengawasan yang merender foto tanpa header auth. Secret diturunkan
  dari `APP_KEY`; tanpa `APP_KEY` signed URL tidak diterbitkan/diterima.
- Kunci API `X-API-Key` scope `peripaan:read` khusus
  `PetaPeripaan`/`peripaan/kml`, supaya layanan seperti arsgis tetap
  bisa mengambil `file_url` peripaan (lihat `PUBLIC_API_KEY.md`).

## Header respons

- `X-Content-Type-Options: nosniff` dan CSP ketat
  (`default-src 'none'; sandbox`, PDF tanpa `sandbox` agar pratinjau
  browser tetap jalan).
- Cache: publik `public, max-age=86400`; privat `private, no-store`
  (tidak masuk shared cache).
- Inline hanya tipe aman (gambar selain SVG non-app-settings, video,
  audio, PDF, teks polos); selain itu attachment. Konten aktif yang
  menyamar diturunkan ke `application/octet-stream` attachment.
- Path diselesaikan dengan canonicalize + cek prefix akar storage;
  symlink keluar akar dan traversal ditolak 404.

## Catatan

- `GET /api/app-settings` publik tidak lagi memuat URL berkas setting
  non-publik (mis. template kontrak); admin tetap melihatnya dan jalur
  unduh template admin tidak berubah.
- OnlyOffice tidak lewat `/storage` (sudah signed sendiri) dan tidak
  berubah. Logo email tetap publik.
- Sebelum cutover Apache, inventarisir berkas legacy non-media di
  `storage/app/public` server: berkas tanpa baris `media` akan 404
  setelah cutover.
