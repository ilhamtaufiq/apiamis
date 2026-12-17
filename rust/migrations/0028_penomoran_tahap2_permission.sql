-- Penomoran satu pintu tahap 2: seed permission endpoint ambil nomor, catat
-- manual, dan batal reservasi sendiri. Operator boleh ambil nomor dan catat
-- manual; batal dibatasi lagi di handler (pembuat baris atau admin).
-- Data existing tidak diubah: migrasi ini hanya menambah/menyesuaikan rule
-- route penomoran di tabel route_permissions.

INSERT INTO route_permissions (route_path, route_method, allowed_roles, is_active, description, created_at, updated_at)
SELECT '/penomoran/ambil', 'POST', '["operator"]', 1, 'Penomoran satu pintu tahap 2', NOW(), NOW()
WHERE NOT EXISTS (
  SELECT 1 FROM route_permissions rp WHERE rp.route_path = '/penomoran/ambil' AND rp.route_method = 'POST'
);

INSERT INTO route_permissions (route_path, route_method, allowed_roles, is_active, description, created_at, updated_at)
SELECT '/penomoran/manual', 'POST', '["operator"]', 1, 'Penomoran satu pintu tahap 2', NOW(), NOW()
WHERE NOT EXISTS (
  SELECT 1 FROM route_permissions rp WHERE rp.route_path = '/penomoran/manual' AND rp.route_method = 'POST'
);

-- Rule batal tahap 1 khusus admin dilonggarkan ke operator; handler tetap
-- menolak operator yang bukan pembuat baris ledger itu.
UPDATE route_permissions
SET allowed_roles = '["operator"]', description = 'Penomoran satu pintu tahap 2', updated_at = NOW()
WHERE route_path = '/penomoran/:id/batal' AND route_method = 'POST';

INSERT INTO route_permissions (route_path, route_method, allowed_roles, is_active, description, created_at, updated_at)
SELECT '/penomoran/:id/batal', 'POST', '["operator"]', 1, 'Penomoran satu pintu tahap 2', NOW(), NOW()
WHERE NOT EXISTS (
  SELECT 1 FROM route_permissions rp WHERE rp.route_path = '/penomoran/:id/batal' AND rp.route_method = 'POST'
);
