-- 0037_sipd_sync_abaikan: daftar sub kegiatan SIPD yang diabaikan pada
-- sync SIPD -> Program Kegiatan (unsync/abaikan dari halaman Review Sync
-- SIPD klasik dan arumanis+). Baris di sini membuat sub kegiatan itu tidak
-- ditawarkan lagi sebagai baris buat baru pada sync berikutnya, sampai
-- abaikannya dibatalkan ("Tampilkan lagi"). Aditif saja: tabel baru, data
-- existing tidak diubah, tanpa backfill. Kegiatan hasil sync yang di-unsync
-- dihapus oleh endpoint dalam transaksi yang sama; migrasi ini sendiri
-- tidak menghapus kegiatan apa pun.
-- Kolom snapshot kode/nama/sub bidang menyimpan identitas sub kegiatan saat
-- diabaikan, supaya daftar tetap terbaca dan guard bidang saat membatalkan
-- abaikan bisa diturunkan dari baris tersimpan walau cache SIPD berubah.
CREATE TABLE IF NOT EXISTS tbl_sipd_sync_abaikan (
  id BIGINT UNSIGNED NOT NULL AUTO_INCREMENT,
  id_sub_bl BIGINT UNSIGNED NOT NULL,
  tahun_anggaran VARCHAR(50) NOT NULL,
  kode_sub_giat VARCHAR(64) NULL,
  nama_sub_kegiatan VARCHAR(255) NULL,
  sub_bidang VARCHAR(255) NULL,
  created_by BIGINT UNSIGNED NULL,
  created_at TIMESTAMP NULL DEFAULT NULL,
  updated_at TIMESTAMP NULL DEFAULT NULL,
  PRIMARY KEY (id),
  UNIQUE KEY tbl_sipd_sync_abaikan_sub_tahun_unique (id_sub_bl, tahun_anggaran),
  KEY tbl_sipd_sync_abaikan_tahun_index (tahun_anggaran),
  KEY tbl_sipd_sync_abaikan_created_by_foreign (created_by),
  CONSTRAINT tbl_sipd_sync_abaikan_created_by_foreign
    FOREIGN KEY (created_by) REFERENCES users (id) ON DELETE SET NULL
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

-- Seed permission rute mutasi (fail-closed), sama seperti realisasi
-- penunjang (0034): unsync/abaikan adalah pekerjaan operator bidang,
-- pengawas ikut mengoreksi; admin selalu lolos di middleware. Guard bidang
-- per baris tetap ditegakkan handler. GET tidak di-seed, mengikuti pola GET
-- tautan SIPD (semua user login boleh membaca). Idempoten.
INSERT INTO route_permissions (route_path, route_method, allowed_roles, is_active, description, created_at, updated_at)
SELECT p, m, r, 1, 'Unsync dan abaikan sub kegiatan SIPD', NOW(), NOW() FROM (
  SELECT '/sipd-sync-abaikan' p, 'POST' m, '["operator","pengawas"]' r
  UNION ALL SELECT '/sipd-sync-abaikan/:id', 'DELETE', '["operator","pengawas"]'
) seed
WHERE NOT EXISTS (
  SELECT 1 FROM route_permissions rp
  WHERE rp.route_path = seed.p AND rp.route_method = seed.m
);
