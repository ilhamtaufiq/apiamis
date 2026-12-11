-- 0022_bidang: dimensi bidang dinas untuk dashboard arumanis+.
-- Kode: AMS (Air Minum dan Sanitasi), PKP (Perumahan dan Kawasan Permukiman),
-- BANGTAH (Bangunan Gedung dan Pertanahan).
-- Backfill hanya dari sub_bidang yang pasti (air minum/sanitasi) -> AMS; sisanya NULL
-- dan dipetakan manual, tidak ditebak.
-- Rollback manual: DROP TABLE bidang_user; DROP TABLE bidang;
--   ALTER TABLE tbl_pekerjaan DROP COLUMN bidang_id;
--   ALTER TABLE tbl_kegiatan DROP COLUMN bidang_id;

CREATE TABLE IF NOT EXISTS bidang (
    id TINYINT UNSIGNED NOT NULL,
    kode VARCHAR(16) NOT NULL,
    nama VARCHAR(128) NOT NULL,
    warna VARCHAR(16) NOT NULL DEFAULT '#7c4dbd',
    urutan TINYINT NOT NULL DEFAULT 0,
    is_active TINYINT(1) NOT NULL DEFAULT 1,
    created_at TIMESTAMP NULL DEFAULT NULL,
    updated_at TIMESTAMP NULL DEFAULT NULL,
    PRIMARY KEY (id),
    UNIQUE KEY bidang_kode_unique (kode)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

INSERT INTO bidang (id, kode, nama, warna, urutan, is_active, created_at, updated_at) VALUES (1, 'AMS', 'Air Minum dan Sanitasi', '#38bdf8', 1, 1, NOW(), NOW()), (2, 'PKP', 'Perumahan dan Kawasan Permukiman', '#f78fb8', 2, 1, NOW(), NOW()), (3, 'BANGTAH', 'Bangunan Gedung dan Pertanahan', '#fbbf24', 3, 1, NOW(), NOW()) ON DUPLICATE KEY UPDATE nama = VALUES(nama), warna = VALUES(warna), urutan = VALUES(urutan);

CREATE TABLE IF NOT EXISTS bidang_user (
    user_id BIGINT UNSIGNED NOT NULL,
    bidang_id TINYINT UNSIGNED NOT NULL,
    peran VARCHAR(24) NOT NULL DEFAULT 'anggota',
    created_at TIMESTAMP NULL DEFAULT NULL,
    updated_at TIMESTAMP NULL DEFAULT NULL,
    PRIMARY KEY (user_id, bidang_id),
    KEY bidang_user_bidang_index (bidang_id)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

ALTER TABLE tbl_kegiatan ADD COLUMN bidang_id TINYINT UNSIGNED NULL AFTER sub_bidang;

ALTER TABLE tbl_pekerjaan ADD COLUMN bidang_id TINYINT UNSIGNED NULL AFTER kegiatan_id;

UPDATE tbl_kegiatan SET bidang_id = 1 WHERE bidang_id IS NULL AND LOWER(TRIM(COALESCE(sub_bidang, ''))) IN ('air minum', 'sanitasi');

UPDATE tbl_pekerjaan p JOIN tbl_kegiatan k ON k.id = p.kegiatan_id SET p.bidang_id = k.bidang_id WHERE p.bidang_id IS NULL AND k.bidang_id IS NOT NULL;

CREATE INDEX idx_pekerjaan_bidang ON tbl_pekerjaan (bidang_id);

CREATE INDEX idx_kegiatan_bidang ON tbl_kegiatan (bidang_id);
