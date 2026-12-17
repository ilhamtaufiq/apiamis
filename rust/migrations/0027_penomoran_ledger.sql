-- Ledger penomoran satu pintu tahap 1
-- Tabel baru pencatat semua nomor terbit. Data existing tidak diubah sama sekali
-- backfill di bawah hanya membaca tabel lama dan menyalin ke tabel baru ini
-- Nomor lama tidak di-renumber tidak dibersihkan dan tidak dihapus
-- termasuk urutan ganda dan duplikat kontrak yang sudah ada di produksi
-- Keunikan hanya berlaku untuk baris berstatus aktif lewat kolom generated
-- sehingga baris legacy perlu_cek dan batal yang duplikat tetap bisa tercatat
-- Seluruh backfill idempoten dan aman dijalankan manual dua kali

CREATE TABLE IF NOT EXISTS tbl_penomoran_ledger (
  id BIGINT UNSIGNED NOT NULL AUTO_INCREMENT,
  tahun_anggaran INT NOT NULL,
  sequence_number INT DEFAULT NULL,
  nomor VARCHAR(255) COLLATE utf8mb4_unicode_ci NOT NULL,
  type_id BIGINT UNSIGNED DEFAULT NULL,
  modul VARCHAR(20) COLLATE utf8mb4_unicode_ci NOT NULL,
  pekerjaan_id BIGINT UNSIGNED DEFAULT NULL,
  kontrak_id BIGINT UNSIGNED DEFAULT NULL,
  ref_id BIGINT UNSIGNED DEFAULT NULL,
  perihal VARCHAR(500) COLLATE utf8mb4_unicode_ci DEFAULT NULL,
  tanggal_dokumen DATE DEFAULT NULL,
  status VARCHAR(20) COLLATE utf8mb4_unicode_ci NOT NULL DEFAULT 'aktif',
  alasan_batal VARCHAR(500) COLLATE utf8mb4_unicode_ci DEFAULT NULL,
  created_by BIGINT UNSIGNED DEFAULT NULL,
  created_at TIMESTAMP NULL DEFAULT NULL,
  updated_at TIMESTAMP NULL DEFAULT NULL,
  sequence_unik INT GENERATED ALWAYS AS (IF(status = 'aktif', sequence_number, NULL)) STORED,
  nomor_unik VARCHAR(255) COLLATE utf8mb4_unicode_ci GENERATED ALWAYS AS (IF(status = 'aktif', nomor, NULL)) STORED,
  PRIMARY KEY (id),
  UNIQUE KEY tbl_penomoran_ledger_tahun_sequence_unik (tahun_anggaran, sequence_unik),
  UNIQUE KEY tbl_penomoran_ledger_tahun_nomor_unik (tahun_anggaran, nomor_unik),
  KEY tbl_penomoran_ledger_filter_index (tahun_anggaran, modul, status),
  KEY tbl_penomoran_ledger_modul_ref_index (modul, ref_id),
  KEY tbl_penomoran_ledger_nomor_index (nomor),
  KEY tbl_penomoran_ledger_kontrak_index (kontrak_id),
  KEY tbl_penomoran_ledger_pekerjaan_index (pekerjaan_id),
  CONSTRAINT tbl_penomoran_ledger_type_id_foreign FOREIGN KEY (type_id) REFERENCES tbl_document_types (id) ON DELETE SET NULL,
  CONSTRAINT tbl_penomoran_ledger_pekerjaan_id_foreign FOREIGN KEY (pekerjaan_id) REFERENCES tbl_pekerjaan (id) ON DELETE SET NULL,
  CONSTRAINT tbl_penomoran_ledger_kontrak_id_foreign FOREIGN KEY (kontrak_id) REFERENCES tbl_kontrak (id) ON DELETE SET NULL
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

-- Backfill surat dan register apa adanya
-- Baris pertama per urutan dan per teks nomor menjadi aktif
-- Baris berikutnya yang bentrok menjadi perlu_cek dan tetap tercatat
-- Register berurutan nol masuk tanpa nomor urut
INSERT INTO tbl_penomoran_ledger (tahun_anggaran, sequence_number, nomor, type_id, modul, pekerjaan_id, kontrak_id, ref_id, perihal, tanggal_dokumen, status, created_by, created_at, updated_at)
SELECT tahun_anggaran, sequence_number, nomor, type_id, modul, pekerjaan_id, kontrak_id, ref_id, perihal, tanggal_dokumen,
  CASE WHEN sequence_number IS NOT NULL AND (rn_sequence > 1 OR rn_nomor > 1) THEN 'perlu_cek'
       WHEN sequence_number IS NULL AND rn_nomor > 1 THEN 'perlu_cek'
       ELSE 'aktif' END,
  created_by, created_at, updated_at
FROM (
  SELECT u.*,
    ROW_NUMBER() OVER (PARTITION BY u.tahun_anggaran, u.sequence_number ORDER BY COALESCE(u.created_at, '1970-01-01 00:00:00'), u.urutan_modul, u.ref_id) AS rn_sequence,
    ROW_NUMBER() OVER (PARTITION BY u.tahun_anggaran, u.nomor ORDER BY COALESCE(u.created_at, '1970-01-01 00:00:00'), u.urutan_modul, u.ref_id) AS rn_nomor
  FROM (
    SELECT s.tahun AS tahun_anggaran, CAST(s.sequence_number AS SIGNED) AS sequence_number, s.nomor AS nomor,
      s.type_id AS type_id, 'surat' AS modul, 0 AS urutan_modul, s.pekerjaan_id AS pekerjaan_id,
      NULL AS kontrak_id, s.id AS ref_id, s.perihal AS perihal, s.tanggal AS tanggal_dokumen,
      s.created_by AS created_by, s.created_at AS created_at, s.updated_at AS updated_at
    FROM surat s
    UNION ALL
    SELECT r.year, CASE WHEN r.sequence_number > 0 THEN r.sequence_number ELSE NULL END, r.nomor,
      r.type_id, 'register', 1, NULLIF(k.id_pekerjaan, 0),
      r.kontrak_id, r.id, LEFT(r.description, 500), r.tanggal,
      NULL, r.created_at, r.updated_at
    FROM tbl_document_registers r
    LEFT JOIN tbl_kontrak k ON k.id = r.kontrak_id
  ) u
) ranked
WHERE NOT EXISTS (
  SELECT 1 FROM tbl_penomoran_ledger l WHERE l.modul = ranked.modul AND l.ref_id = ranked.ref_id
);

-- Backfill nomor SPPBJ SPK SPMK kontrak yang belum tercatat di surat maupun register
-- Masuk sebagai legacy tanpa nomor urut deret dan tahun dari akhiran teks nomor
-- Teks yang sama di lebih dari satu kontrak masuk semua sebagai perlu_cek
INSERT INTO tbl_penomoran_ledger (tahun_anggaran, sequence_number, nomor, type_id, modul, pekerjaan_id, kontrak_id, ref_id, perihal, tanggal_dokumen, status, created_at, updated_at)
SELECT tahun_anggaran, NULL, nomor, NULL, 'kontrak', pekerjaan_id, kontrak_id, kontrak_id, jenis, tanggal_dokumen,
  CASE WHEN jml_teks > 1 THEN 'perlu_cek' ELSE 'legacy' END,
  created_at, updated_at
FROM (
  SELECT k.*,
    COUNT(*) OVER (PARTITION BY k.nomor) AS jml_teks
  FROM (
    SELECT id AS kontrak_id, NULLIF(id_pekerjaan, 0) AS pekerjaan_id, 'SPPBJ' AS jenis, TRIM(sppbj) AS nomor,
      tgl_sppbj AS tanggal_dokumen, created_at, updated_at,
      CASE WHEN TRIM(sppbj) REGEXP '/(19|20)[0-9][0-9]$' THEN CAST(RIGHT(TRIM(sppbj), 4) AS UNSIGNED)
           ELSE YEAR(COALESCE(tgl_sppbj, tgl_spk, tgl_spmk, created_at)) END AS tahun_anggaran
    FROM tbl_kontrak WHERE sppbj IS NOT NULL AND TRIM(sppbj) NOT IN ('', '0')
    UNION ALL
    SELECT id, NULLIF(id_pekerjaan, 0), 'SPK', TRIM(spk),
      tgl_spk, created_at, updated_at,
      CASE WHEN TRIM(spk) REGEXP '/(19|20)[0-9][0-9]$' THEN CAST(RIGHT(TRIM(spk), 4) AS UNSIGNED)
           ELSE YEAR(COALESCE(tgl_spk, tgl_sppbj, tgl_spmk, created_at)) END
    FROM tbl_kontrak WHERE spk IS NOT NULL AND TRIM(spk) NOT IN ('', '0')
    UNION ALL
    SELECT id, NULLIF(id_pekerjaan, 0), 'SPMK', TRIM(spmk),
      tgl_spmk, created_at, updated_at,
      CASE WHEN TRIM(spmk) REGEXP '/(19|20)[0-9][0-9]$' THEN CAST(RIGHT(TRIM(spmk), 4) AS UNSIGNED)
           ELSE YEAR(COALESCE(tgl_spmk, tgl_spk, tgl_sppbj, created_at)) END
    FROM tbl_kontrak WHERE spmk IS NOT NULL AND TRIM(spmk) NOT IN ('', '0')
  ) k
  WHERE k.tahun_anggaran IS NOT NULL
    AND k.nomor NOT IN (SELECT TRIM(nomor) FROM surat)
    AND k.nomor NOT IN (SELECT TRIM(nomor) FROM tbl_document_registers)
) legacy_kontrak
WHERE NOT EXISTS (
  SELECT 1 FROM tbl_penomoran_ledger l
  WHERE l.modul = 'kontrak' AND l.ref_id = legacy_kontrak.kontrak_id AND l.perihal = legacy_kontrak.jenis
);

-- Backfill nomor addendum yang belum tercatat di register maupun surat
INSERT INTO tbl_penomoran_ledger (tahun_anggaran, sequence_number, nomor, type_id, modul, pekerjaan_id, kontrak_id, ref_id, perihal, tanggal_dokumen, status, created_by, created_at, updated_at)
SELECT tahun_anggaran, NULL, nomor, NULL, 'addendum', pekerjaan_id, kontrak_id, ref_id, perihal, tanggal_dokumen,
  CASE WHEN jml_teks > 1 THEN 'perlu_cek' ELSE 'legacy' END,
  created_by, created_at, updated_at
FROM (
  SELECT a.id AS ref_id, a.kontrak_id AS kontrak_id, NULLIF(k.id_pekerjaan, 0) AS pekerjaan_id,
    TRIM(a.nomor_addendum) AS nomor, CONCAT('Addendum ke-', a.addendum_ke) AS perihal,
    a.tanggal_addendum AS tanggal_dokumen, a.created_by AS created_by,
    a.created_at AS created_at, a.updated_at AS updated_at,
    CASE WHEN TRIM(a.nomor_addendum) REGEXP '/(19|20)[0-9][0-9]$' THEN CAST(RIGHT(TRIM(a.nomor_addendum), 4) AS UNSIGNED)
         ELSE YEAR(a.tanggal_addendum) END AS tahun_anggaran,
    COUNT(*) OVER (PARTITION BY TRIM(a.nomor_addendum)) AS jml_teks
  FROM tbl_kontrak_addendums a
  LEFT JOIN tbl_kontrak k ON k.id = a.kontrak_id
  WHERE a.nomor_addendum IS NOT NULL AND TRIM(a.nomor_addendum) NOT IN ('', '0')
    AND TRIM(a.nomor_addendum) NOT IN (SELECT TRIM(nomor) FROM tbl_document_registers)
    AND TRIM(a.nomor_addendum) NOT IN (SELECT TRIM(nomor) FROM surat)
) legacy_addendum
WHERE NOT EXISTS (
  SELECT 1 FROM tbl_penomoran_ledger l WHERE l.modul = 'addendum' AND l.ref_id = legacy_addendum.ref_id
);

-- Tautkan nomor kontrak yang cocok unik dengan baris ledger surat
-- Hanya mengisi kolom kontrak_id di tabel ledger baru
UPDATE tbl_penomoran_ledger l
JOIN (
  SELECT nomor, MIN(kontrak_id) AS kontrak_id
  FROM (
    SELECT id AS kontrak_id, TRIM(sppbj) AS nomor FROM tbl_kontrak WHERE sppbj IS NOT NULL AND TRIM(sppbj) NOT IN ('', '0')
    UNION ALL
    SELECT id, TRIM(spk) FROM tbl_kontrak WHERE spk IS NOT NULL AND TRIM(spk) NOT IN ('', '0')
    UNION ALL
    SELECT id, TRIM(spmk) FROM tbl_kontrak WHERE spmk IS NOT NULL AND TRIM(spmk) NOT IN ('', '0')
  ) semua_nomor_kontrak
  GROUP BY nomor
  HAVING COUNT(*) = 1
) cocok ON cocok.nomor = l.nomor
SET l.kontrak_id = cocok.kontrak_id
WHERE l.modul = 'surat' AND l.kontrak_id IS NULL;

-- Route batal khusus admin mengikuti pola seed fail-closed
INSERT INTO route_permissions (route_path, route_method, allowed_roles, is_active, description, created_at, updated_at)
SELECT '/penomoran/:id/batal', 'POST', '["admin"]', 1, 'Penomoran satu pintu tahap 1', NOW(), NOW()
WHERE NOT EXISTS (
  SELECT 1 FROM route_permissions rp WHERE rp.route_path = '/penomoran/:id/batal' AND rp.route_method = 'POST'
);
