-- 0023_bidang_nama_pkp: betulkan nama resmi PKP.
-- Nama di 0022 ("Perumahan dan Kawasan Permukiman") adalah nama dinas;
-- nama bidangnya "Perumahan dan Permukiman". Kode PKP tidak berubah.
-- Rollback manual: UPDATE bidang SET nama = 'Perumahan dan Kawasan Permukiman' WHERE kode = 'PKP';

UPDATE bidang SET nama = 'Perumahan dan Permukiman', updated_at = NOW() WHERE kode = 'PKP';
