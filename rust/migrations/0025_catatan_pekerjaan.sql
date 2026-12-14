-- 0025_catatan_pekerjaan: catatan lapangan per paket pekerjaan untuk arumanis+.
-- Riwayat catatan banyak penulis per paket, terpisah dari catatan pribadi
-- (tabel catatan) dan kolom tunggal tbl_pekerjaan.catatan.
-- Rollback manual: DROP TABLE catatan_pekerjaan;

CREATE TABLE catatan_pekerjaan (
  id BIGINT UNSIGNED NOT NULL AUTO_INCREMENT,
  pekerjaan_id BIGINT UNSIGNED NOT NULL,
  user_id BIGINT UNSIGNED NOT NULL,
  isi TEXT NOT NULL,
  created_at TIMESTAMP NULL DEFAULT NULL,
  updated_at TIMESTAMP NULL DEFAULT NULL,
  PRIMARY KEY (id),
  KEY catatan_pekerjaan_pekerjaan_created_index (pekerjaan_id, created_at),
  KEY catatan_pekerjaan_user_id_index (user_id),
  CONSTRAINT catatan_pekerjaan_pekerjaan_id_foreign FOREIGN KEY (pekerjaan_id)
    REFERENCES tbl_pekerjaan (id) ON DELETE CASCADE,
  CONSTRAINT catatan_pekerjaan_user_id_foreign FOREIGN KEY (user_id)
    REFERENCES users (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;
