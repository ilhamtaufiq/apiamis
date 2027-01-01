-- 0038_addendum_paket_route_permission: seed permission rute generate paket
-- addendum. Bukan perubahan schema dan bukan migrasi app_settings (kunci
-- tim peneliti/template tidak butuh migrasi); hanya seed route_permissions
-- idempoten mengikuti 0031, karena mutasi tanpa rule ditolak fail-closed
-- untuk non-admin. Role mengikuti pola mutasi addendum existing
-- (operator/pengawas/konsultan_pengawas); handler tetap membatasi ke
-- addendum yang boleh dilihat pemanggil (authorize_view_kontrak).
INSERT INTO route_permissions (route_path, route_method, allowed_roles, is_active, description, created_at, updated_at)
SELECT p, m, r, 1, 'Generate paket addendum', NOW(), NOW() FROM (
  SELECT '/kontrak-addendums/:id/generate-paket/prefill' p, 'GET' m, '["operator","pengawas","konsultan_pengawas"]' r
  UNION ALL SELECT '/kontrak-addendums/:id/generate-paket', 'POST', '["operator","pengawas","konsultan_pengawas"]'
) seed
WHERE NOT EXISTS (
  SELECT 1 FROM route_permissions rp
  WHERE rp.route_path = seed.p AND rp.route_method = seed.m
);
