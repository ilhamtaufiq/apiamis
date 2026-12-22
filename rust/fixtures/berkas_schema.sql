-- Skema tbl_berkas (sumber: docs/schema.md, migrasi 2026-07-12 menambah uploaded_by,
-- migrasi 0033 menambah kontrak_id untuk mirror berkas kontrak satu sumber).
-- FK kontrak_id ke tbl_kontrak(id) ON DELETE SET NULL ada di migrasi 0033;
-- fixture ini tanpa FK karena tbl_kontrak belum tentu ada di konteks fixture.
CREATE TABLE IF NOT EXISTS `tbl_berkas` (
  `id` bigint unsigned NOT NULL AUTO_INCREMENT,
  `pekerjaan_id` bigint unsigned NOT NULL,
  `kontrak_id` bigint unsigned DEFAULT NULL,
  `jenis_dokumen` varchar(255) NOT NULL,
  `uploaded_by` bigint unsigned DEFAULT NULL,
  `created_at` timestamp NULL DEFAULT NULL,
  `updated_at` timestamp NULL DEFAULT NULL,
  PRIMARY KEY (`id`),
  KEY `tbl_berkas_pekerjaan_id_foreign` (`pekerjaan_id`),
  KEY `tbl_berkas_kontrak_id_foreign` (`kontrak_id`),
  KEY `tbl_berkas_uploaded_by_foreign` (`uploaded_by`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;
