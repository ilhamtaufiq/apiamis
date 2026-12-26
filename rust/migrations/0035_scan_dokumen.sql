-- 0035_scan_dokumen: penyimpanan hasil scan dokumen per pengguna pemilik
-- (POST /api/scan/simpan, GET /api/scan/daftar, GET /api/scan/{id}/unduh,
-- DELETE /api/scan/{id}). Aditif saja: tabel baru, data existing tidak
-- diubah, tanpa backfill.
--
-- Berkas PDF memakai pola media existing (tabel `media`, model
-- App\Models\ScanDokumen, koleksi scan/dokumen, nama di disk {uuid}.pdf);
-- `media_id` adalah rujukan ke baris media itu. URL /storage tidak
-- diberikan ke klien dan guard /storage hanya mengizinkan pemilik.
-- Kepemilikan ketat: admin pun hanya melihat miliknya sendiri, jadi tidak
-- ada seed route_permissions ber-role. Route-nya layanan mandiri seperti
-- scan halaman dan OCR ekstrak (SELF_SERVICE_ROUTES di crate auth),
-- handler memeriksa kepemilikan sendiri.
CREATE TABLE IF NOT EXISTS tbl_scan_dokumen (
  id BIGINT UNSIGNED NOT NULL AUTO_INCREMENT,
  user_id BIGINT UNSIGNED NOT NULL,
  judul VARCHAR(255) NOT NULL,
  jumlah_halaman INT UNSIGNED NULL,
  ukuran_bytes BIGINT UNSIGNED NOT NULL,
  media_id BIGINT UNSIGNED NULL,
  created_at TIMESTAMP NULL DEFAULT NULL,
  updated_at TIMESTAMP NULL DEFAULT NULL,
  PRIMARY KEY (id),
  KEY tbl_scan_dokumen_user_created_index (user_id, created_at, id),
  KEY tbl_scan_dokumen_media_id_index (media_id),
  CONSTRAINT tbl_scan_dokumen_user_id_foreign
    FOREIGN KEY (user_id) REFERENCES users (id) ON DELETE CASCADE,
  CONSTRAINT tbl_scan_dokumen_media_id_foreign
    FOREIGN KEY (media_id) REFERENCES media (id) ON DELETE SET NULL
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;
