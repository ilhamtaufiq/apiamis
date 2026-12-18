-- 0029_addendum_alasan_penolakan: alasan penolakan addendum kontrak.
-- Kolom aditif nullable; data existing tidak diubah. Baris lama yang sudah
-- berstatus ditolak tetap NULL karena alasannya memang tidak pernah dicatat.
-- Rollback manual: ALTER TABLE tbl_kontrak_addendums DROP COLUMN alasan_penolakan;
ALTER TABLE tbl_kontrak_addendums ADD COLUMN alasan_penolakan TEXT NULL AFTER status;
