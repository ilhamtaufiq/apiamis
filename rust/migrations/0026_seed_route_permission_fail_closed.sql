-- Seed route permission untuk permission fail-closed, hasil pencocokan ekspor
-- prod 2026-12-16: 22 route data bersama yang belum punya rule. Role mengikuti
-- pola rule prod resource yang sama dan SURVEY_ROLES di survey_lokasi.rs.
-- Idempoten: hanya menyisipkan bila rule method+path belum ada, jadi aman
-- dijalankan manual di prod sebelum deploy dan sekali lagi lewat migrasi ini.

-- survey-lokasi: role persis SURVEY_ROLES handler; verifikasi khusus admin.
INSERT INTO route_permissions (route_path, route_method, allowed_roles, is_active, description, created_at, updated_at)
SELECT p, m, r, 1, 'Seed fail-closed 2026-12-16', NOW(), NOW() FROM (
  SELECT '/survey-lokasi' p, 'POST' m, '["tfl","operator","pengawas","konsultan_pengawas"]' r
  UNION ALL SELECT '/survey-lokasi/:id', 'PUT', '["tfl","operator","pengawas","konsultan_pengawas"]'
  UNION ALL SELECT '/survey-lokasi/:id', 'PATCH', '["tfl","operator","pengawas","konsultan_pengawas"]'
  UNION ALL SELECT '/survey-lokasi/:id', 'DELETE', '["tfl","operator","pengawas","konsultan_pengawas"]'
  UNION ALL SELECT '/survey-lokasi/:id/foto', 'POST', '["tfl","operator","pengawas","konsultan_pengawas"]'
  UNION ALL SELECT '/survey-lokasi/:id/foto/:media_id', 'DELETE', '["tfl","operator","pengawas","konsultan_pengawas"]'
  UNION ALL SELECT '/survey-lokasi/:id/verifikasi', 'POST', '["admin"]'
  -- surat: operator (penomoran bersama).
  UNION ALL SELECT '/surat', 'POST', '["operator"]'
  UNION ALL SELECT '/surat/jenis', 'POST', '["operator"]'
  UNION ALL SELECT '/surat/:id', 'PUT', '["operator"]'
  UNION ALL SELECT '/surat/:id', 'DELETE', '["operator"]'
  -- penyedia: mengikuti pola prod penyedia = operator.
  UNION ALL SELECT '/penyedia/:id', 'POST', '["operator"]'
  UNION ALL SELECT '/penyedia/:id/whatsapp', 'POST', '["operator"]'
  UNION ALL SELECT '/penyedia/:id/whatsapp/:wa_id', 'DELETE', '["operator"]'
  -- foto update via POST: mengikuti POST/PUT/DELETE foto di prod.
  UNION ALL SELECT '/foto/:id', 'POST', '["tfl","user","pengawas","konsultan_pengawas"]'
  -- berkas update via POST: mengikuti PUT/PATCH/DELETE berkas di prod = admin.
  UNION ALL SELECT '/berkas/:id', 'POST', '["admin"]'
  -- kontrak dan addendum: mengikuti pola prod resource yang sama.
  UNION ALL SELECT '/kontrak-addendums/:id', 'PATCH', '["operator","pengawas","konsultan_pengawas"]'
  UNION ALL SELECT '/kontrak-addendums/:id/attachment-numbers', 'PUT', '["operator","pengawas"]'
  UNION ALL SELECT '/kontrak/:id/addendum-numbers', 'POST', '["operator","pengawas"]'
  UNION ALL SELECT '/kontrak/:id/cover', 'POST', '["operator","pengawas"]'
  -- export kontrak BMD/suket desa: operator+pengawas.
  UNION ALL SELECT '/kontrak/:id/export-bmd', 'POST', '["operator","pengawas"]'
  UNION ALL SELECT '/kontrak/:id/export-suket-desa', 'POST', '["operator","pengawas"]'
) seed
WHERE NOT EXISTS (
  SELECT 1 FROM route_permissions rp
  WHERE rp.route_path = seed.p AND rp.route_method = seed.m
);

-- Dua rule DELETE kontrak/addendum dengan allowed_roles kosong dinormalisasi
-- menjadi khusus admin secara eksplisit. Perilakunya tidak berubah.
UPDATE route_permissions SET allowed_roles = '["admin"]', updated_at = NOW()
WHERE route_method = 'DELETE'
  AND route_path IN ('/kontrak/:kontrak', '/kontrak-addendums/:kontrakAddendum')
  AND CAST(allowed_roles AS CHAR) = '[]';
