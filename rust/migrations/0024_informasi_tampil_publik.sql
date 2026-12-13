-- 0024_informasi_tampil_publik: opsi tampil publik untuk Informasi Arumanis.
-- Informasi terbit yang tampil_publik = 1 dan berada dalam rentang tampil
-- disajikan tanpa login lewat GET /api/public/informasi sebagai modal publik.
-- Default 0: informasi lama tetap internal sampai admin mengaktifkannya.
-- Rollback manual: ALTER TABLE informasi DROP COLUMN tampil_publik;

ALTER TABLE informasi
  ADD COLUMN tampil_publik TINYINT(1) NOT NULL DEFAULT 0 AFTER terbit;
