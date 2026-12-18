-- 0030_penomoran_ref_type: tipe rujukan ledger penomoran.
-- Kolom aditif nullable untuk membedakan reservasi nomor addendum utama
-- (ref_type 'addendum') dari nomor lampirannya (ref_type 'addendum_lampiran:<tipe>')
-- dan rujukan modul lain ke depan. Data existing tidak diubah; baris lama NULL.
-- Rollback manual: ALTER TABLE tbl_penomoran_ledger DROP COLUMN ref_type;
ALTER TABLE tbl_penomoran_ledger ADD COLUMN ref_type VARCHAR(64) NULL AFTER ref_id;
