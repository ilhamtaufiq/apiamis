-- 0036_lounge_presence: status online dan terakhir terlihat pengguna untuk
-- Lounge (POST /api/lounge/presence heartbeat, GET /api/lounge/presence
-- daftar). Aditif saja: tabel baru, data existing tidak diubah, tanpa
-- backfill. Pengguna yang belum pernah mengirim heartbeat tidak punya
-- baris di sini dan tidak ditampilkan di daftar.
--
-- Tabel terpisah, bukan kolom di `users`, agar heartbeat berkala tidak
-- menyentuh baris pengguna (termasuk `updated_at`) dan tidak ikut terbawa
-- query profil/pengguna lain. Satu baris per pengguna; `last_seen_at`
-- diperbarui paling sering sekitar 30 detik sekali oleh handler.
-- Tidak ada pelacakan halaman/aktivitas: yang disimpan hanya waktu
-- heartbeat terakhir saat aplikasi arumanis terbuka dan pengguna login.
-- Route-nya layanan mandiri (SELF_SERVICE_ROUTES di crate auth), handler
-- memeriksa autentikasi sendiri; semua pengguna login dapat melihat
-- nama/avatar/role/status pengguna lain, tanpa email/telepon.
CREATE TABLE IF NOT EXISTS tbl_user_presence (
  user_id BIGINT UNSIGNED NOT NULL,
  last_seen_at TIMESTAMP NOT NULL,
  PRIMARY KEY (user_id),
  KEY tbl_user_presence_last_seen_index (last_seen_at),
  CONSTRAINT tbl_user_presence_user_id_foreign
    FOREIGN KEY (user_id) REFERENCES users (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;
