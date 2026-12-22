-- 0033_berkas_kontrak_id: berkas kontrak satu sumber (mirror konsolidasi).
-- Aditif saja, data existing tidak diubah dan tanpa backfill: berkas lama
-- kontrak_id NULL (sumber pekerjaan). Berkas dengan kontrak_id tersimpan
-- sekali pada pekerjaan primernya, lalu tampil di halaman kontrak dan di
-- semua pekerjaan anggota kontrak (utama tbl_kontrak.id_pekerjaan dan pivot
-- kontrak_pekerjaan) sebagai mirror, tanpa duplikat baris.
-- Tipe mengikuti tbl_kontrak.id (bigint unsigned di baseline).
ALTER TABLE tbl_berkas
  ADD COLUMN kontrak_id BIGINT UNSIGNED NULL AFTER pekerjaan_id,
  ADD KEY tbl_berkas_kontrak_id_foreign (kontrak_id),
  ADD CONSTRAINT tbl_berkas_kontrak_id_foreign FOREIGN KEY (kontrak_id)
    REFERENCES tbl_kontrak (id) ON DELETE SET NULL;
