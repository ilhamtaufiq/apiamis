# Notice model deteksi dokumen

Berkas `docaligner-lcnet100.onnx` (4.767.987 byte) adalah bobot model
DocAligner varian LCNet100 dalam format ONNX, dipakai endpoint
`POST /api/scan/halaman` untuk mendeteksi empat sudut kertas pada foto
dokumen. Inferensi berjalan di dalam apiamis memakai crate `ort`
(ONNX Runtime CPU); tidak ada layanan scan terpisah.

- Sumber: proyek DocAligner dari DocsaidLab. Paket Python resminya
  mendistribusikan bobot lewat Google Drive (ID berkas di dalam paket),
  bukan lewat URL CDN yang stabil, jadi tidak ada URL unduhan langsung
  yang dicantumkan di sini. Karena itu bobot di-commit sekali ke repo ini
  dan build tidak mengunduh bobot model. Library ONNX Runtime resmi
  Microsoft diunduh Dockerfile dari rilis GitHub dengan checksum
  terpin dan dimuat dinamis oleh crate `ort`; itu library-nya, bukan
  bobot model.
- Lisensi: kode DocAligner berlisensi Apache-2.0. Lisensi bobot model
  tidak dinyatakan terpisah secara konsisten oleh sumbernya; notice ini
  mencatat keadaan itu apa adanya dan tidak mengklaim lisensi bobot
  tertentu. Tinjau ulang sebelum memakai bobot ini di luar keperluan
  internal arumanis.
- Checksum SHA-256 ada di berkas `SHA256SUMS` di folder yang sama.
  Verifikasi dengan `sha256sum -c SHA256SUMS` dari folder ini.
- Path model bisa dioverride lewat env `SCAN_MODEL_PATH`. Bawaan dicari
  di `models/docaligner-lcnet100.onnx` relatif direktori kerja, lalu
  relatif folder repo saat pengembangan; image Docker menyalin folder
  ini dan mengisi `SCAN_MODEL_PATH` secara eksplisit.

Model yang lebih besar (FastViT-SA24, sekitar 80 MB) sengaja tidak ikut
repo. UVDoc untuk halaman melengkung belum masuk tahap ini dan menjadi
tahap berikut bila foto asli menunjukkan kebutuhan.
