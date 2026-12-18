-- 0031_addendum_route_permission: seed permission rute baru addendum kontrak.
-- Export rekap dan instruksi pengawas khusus admin; batal reservasi nomor
-- mengikuti pola generate nomor (operator/pengawas), handler tetap membatasi
-- hanya reservasi milik pemanggil atau admin. Idempoten.
INSERT INTO route_permissions (route_path, route_method, allowed_roles, is_active, description, created_at, updated_at)
SELECT p, m, r, 1, 'Addendum kontrak workflow kanonik', NOW(), NOW() FROM (
  SELECT '/kontrak-addendums/export' p, 'GET' m, '["admin"]' r
  UNION ALL SELECT '/kontrak-addendums/register-gaps/:register_id/notify-pengawas', 'POST', '["admin"]'
  UNION ALL SELECT '/kontrak/:id/addendum-numbers/batalkan', 'POST', '["operator","pengawas","konsultan_pengawas"]'
) seed
WHERE NOT EXISTS (
  SELECT 1 FROM route_permissions rp
  WHERE rp.route_path = seed.p AND rp.route_method = seed.m
);
