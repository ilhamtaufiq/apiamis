-- 0034_sipd_penunjang_realisasi: tracking realisasi belanja Penunjang SIPD
-- Renja, diinput manual oleh user per baris rincian (id_sub_bl +
-- id_rinci_sub_bl, kunci yang sama dengan tbl_sipd_pekerjaan_links).
-- Aditif saja: tabel baru, data existing tidak diubah, tanpa backfill.
-- Kolom snapshot menyimpan kode/nama akun, uraian, dan pagu baris saat
-- input, supaya riwayat tetap terbaca bila cache SIPD berubah pada sync
-- berikutnya. Nominal rupiah bilangan bulat.
CREATE TABLE IF NOT EXISTS tbl_sipd_penunjang_realisasi (
  id BIGINT UNSIGNED NOT NULL AUTO_INCREMENT,
  id_sub_bl BIGINT UNSIGNED NOT NULL,
  id_rinci_sub_bl BIGINT UNSIGNED NOT NULL,
  tanggal DATE NOT NULL,
  nominal BIGINT NOT NULL,
  keterangan TEXT NOT NULL,
  nomor_bukti VARCHAR(255) NULL,
  snapshot_kode_akun VARCHAR(64) NULL,
  snapshot_nama_akun VARCHAR(255) NULL,
  snapshot_uraian TEXT NULL,
  snapshot_pagu BIGINT NULL,
  created_by BIGINT UNSIGNED NULL,
  created_at TIMESTAMP NULL DEFAULT NULL,
  updated_at TIMESTAMP NULL DEFAULT NULL,
  PRIMARY KEY (id),
  KEY tbl_sipd_penunjang_realisasi_sub_rinci_index (id_sub_bl, id_rinci_sub_bl),
  KEY tbl_sipd_penunjang_realisasi_sub_index (id_sub_bl),
  KEY tbl_sipd_penunjang_realisasi_created_by_foreign (created_by),
  CONSTRAINT tbl_sipd_penunjang_realisasi_created_by_foreign
    FOREIGN KEY (created_by) REFERENCES users (id) ON DELETE SET NULL
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

-- Seed permission rute mutasi (fail-closed): input realisasi penunjang
-- adalah pekerjaan operator bidang, pengawas ikut memantau/mengoreksi;
-- admin selalu lolos di middleware. GET tidak di-seed, mengikuti pola
-- GET tautan SIPD (semua user login boleh membaca). Idempoten.
INSERT INTO route_permissions (route_path, route_method, allowed_roles, is_active, description, created_at, updated_at)
SELECT p, m, r, 1, 'Realisasi penunjang SIPD Renja', NOW(), NOW() FROM (
  SELECT '/sipd-penunjang-realisasi' p, 'POST' m, '["operator","pengawas"]' r
  UNION ALL SELECT '/sipd-penunjang-realisasi/:id', 'PUT', '["operator","pengawas"]'
  UNION ALL SELECT '/sipd-penunjang-realisasi/:id', 'DELETE', '["operator","pengawas"]'
) seed
WHERE NOT EXISTS (
  SELECT 1 FROM route_permissions rp
  WHERE rp.route_path = seed.p AND rp.route_method = seed.m
);
