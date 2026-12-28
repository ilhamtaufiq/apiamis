//! Keputusan akses route, fail-closed untuk mutasi.
//!
//! Urutan keputusan:
//! 1. Admin selalu boleh.
//! 2. Path di whitelist boleh; `/app-settings` hanya untuk GET.
//! 3. Route layanan mandiri (`SELF_SERVICE_ROUTES`) boleh untuk semua user login,
//!    sebelum rule DB: handler-nya memeriksa kepemilikan/role/bidang sendiri, dan
//!    rule hasil sinkronisasi otomatis tidak boleh menutup fitur milik user sendiri.
//!    Pengecualian `POST .../check-access`: rule DB yang cocok tetap berlaku lebih dulu.
//! 4. Mutasi admin-only (`ADMIN_ONLY_MUTATION_SEGMENTS` dan pola spesifik) ditolak
//!    untuk non-admin walaupun rule DB memberi role lain.
//! 5. Ada rule aktif untuk path + method (exact, lalu pola `:param`): cek `allowed_roles`.
//!    Rule mutasi dengan `allowed_roles` kosong ditolak untuk non-admin;
//!    rule baca kosong tetap berarti semua pengguna yang login boleh.
//! 6. Tanpa rule: segmen admin-only lama ditolak, mutasi ditolak, GET boleh.
//!
//! Request tanpa token valid tidak sampai ke sini: middleware meneruskannya dan
//! handler yang butuh login mengembalikan 401 sendiri, jadi route publik/pre-auth
//! di daftar layanan mandiri tidak membuka apa pun untuk anonim.
use sqlx::{MySqlPool, Row};

/// Path yang selalu boleh (sudah dinormalisasi tanpa prefix `/api`).
pub const WHITELIST: &[&str] = &[
    "/auth/me",
    "/auth/logout",
    "/auth/profile",
    "/auth/avatar",
    "/auth/impersonate/stop",
    "/broadcasting/auth",
    "/menu-permissions/user/menus",
    "/route-permissions/rules",
    "/route-permissions/user/accessible",
    "/dashboard/stats",
];

/// Path yang hanya boleh dibaca tanpa rule. Menulis `/app-settings` adalah urusan
/// admin: handler-nya memang `require_admin`, gate kini ikut menahan.
pub const WHITELIST_GET_ONLY: &[&str] = &["/app-settings"];

/// Path persis yang boleh di-POST user login untuk mengecek aksesnya sendiri,
/// walaupun segmen induknya admin-only. Handler tidak menerima user/role lain
/// dari body; yang dinilai selalu pemanggil. Rule DB yang cocok tetap berlaku
/// lebih dulu, daftar ini hanya menggantikan penolakan admin-only tanpa rule.
pub const SELF_CHECK_PATHS: &[&str] = &[
    "/route-permissions/check-access",
    "/menu-permissions/check-access",
];

/// Route yang hanya admin tanpa rule di database. Berlaku untuk semua method,
/// tetapi rule DB yang cocok tetap bisa memberi akses baca (perilaku lama);
/// mutasi di segmen ini ditolak sebelum rule lewat daftar di bawah.
pub const ADMIN_ONLY_ROUTES: &[&str] = &[
    "/backup-disks",
    "/users",
    "/roles",
    "/permissions",
    "/route-permissions",
    "/menu-permissions",
];

/// Route layanan mandiri: boleh untuk semua user login, dinilai sebelum rule DB.
/// Isinya route own-resource, publik/pre-auth, dan alat stateless dari inventaris
/// route permission 2026-12-16 (kelas A, kecuali check-access yang rule-nya tetap
/// berlaku lebih dulu). Handler masing-masing memeriksa kepemilikan, role, atau
/// bidang pemanggil; menambah route ke sini berarti membuka route itu untuk semua
/// user login tanpa bisa dibatasi rule DB.
pub const SELF_SERVICE_ROUTES: &[(&str, &str)] = &[
    ("POST", "/rab/analisa"),
    ("POST", "/rab/ekstrak-pdf"),
    ("POST", "/koordinat/validate"),
    ("POST", "/auth/login"),
    ("POST", "/auth/handoff"),
    ("POST", "/auth/handoff/exchange"),
    ("POST", "/onlyoffice/callback"),
    ("POST", "/signature-libraries"),
    ("POST", "/ocr/ekstrak"),
    ("POST", "/scan/halaman"),
    ("POST", "/scan/simpan"),
    ("GET", "/scan/daftar"),
    ("GET", "/scan/:id/unduh"),
    ("DELETE", "/scan/:id"),
    ("POST", "/skp/jurnal"),
    ("PUT", "/skp/jurnal/:id"),
    ("DELETE", "/skp/jurnal/:id"),
    ("POST", "/skp/jurnal/:id/foto"),
    ("DELETE", "/skp/jurnal/:id/foto/:media_id"),
    ("PUT", "/skp/rhk"),
    ("POST", "/wa/webhook"),
    ("POST", "/catatan"),
    ("PUT", "/catatan/:id"),
    ("DELETE", "/catatan/:id"),
    ("PUT", "/skp/atasan"),
    ("POST", "/skp/bukti"),
    ("DELETE", "/skp/bukti/foto/:media_id"),
    ("POST", "/lounge/story"),
    ("PATCH", "/lounge/story/:id"),
    ("PUT", "/lounge/story/:id"),
    ("DELETE", "/lounge/story/:id"),
    ("POST", "/lounge/story/:id/restore"),
    ("PUT", "/lounge/story/:id/resolved"),
    ("PATCH", "/lounge/story/:id/resolved"),
    ("POST", "/lounge/like"),
    ("POST", "/lounge/reaction"),
    ("GET", "/lounge/mention-users"),
    ("POST", "/lounge/presence"),
    ("GET", "/lounge/presence"),
    ("POST", "/lounge/comment"),
    ("PATCH", "/lounge/comment/:id"),
    ("PUT", "/lounge/comment/:id"),
    ("DELETE", "/lounge/comment/:id"),
    ("POST", "/lounge/comment/:id/restore"),
    ("POST", "/auth/logout"),
    ("POST", "/auth/sync-token"),
    ("PUT", "/auth/profile"),
    ("POST", "/auth/avatar"),
    ("DELETE", "/auth/avatar"),
    ("POST", "/auth/impersonate/stop"),
    ("POST", "/penerima/verify-pin"),
    ("POST", "/client-error-reports"),
    ("POST", "/tiket"),
    ("POST", "/tiket/:id/comments"),
    ("PUT", "/blog/comments/:comment"),
    ("PATCH", "/blog/comments/:comment"),
    ("DELETE", "/blog/comments/:comment"),
    ("POST", "/blog/:id/comments"),
    ("POST", "/notifications/:id/read"),
    ("POST", "/notifications/mark-all-read"),
    ("POST", "/plus/pekerjaan/:id/catatan"),
    ("POST", "/public/spam-kelembagaan/form/:token"),
    ("POST", "/public/contact"),
    ("POST", "/tool-pdfs/bulk-download"),
    ("POST", "/tool-pdfs/sign"),
    ("POST", "/tool-pdfs"),
    ("DELETE", "/tool-pdfs/:id"),
    ("POST", "/user-drive/folders"),
    ("POST", "/user-drive/files"),
    ("DELETE", "/user-drive/bulk"),
    ("POST", "/user-drive/:id/share"),
    ("PUT", "/user-drive/:id"),
    ("DELETE", "/user-drive/:id"),
];

/// Segmen pertama yang mutasinya khusus admin, ditolak sebelum rule DB.
/// Segmen ini tidak memuat route layanan mandiri atau route ber-role lain.
pub const ADMIN_ONLY_MUTATION_SEGMENTS: &[&str] = &[
    "users",
    "roles",
    "permissions",
    "route-permissions",
    "menu-permissions",
    "admin",
    "app-settings",
    "error-logs",
    "informasi",
    "kanban",
    "kegiatan-role",
    "sk",
    "survey-tugas",
    "spam-tender-referensi",
];

/// Mutasi khusus admin di segmen yang juga memuat route lain.
/// `/auth/impersonate/stop` tidak ikut tertolak: route itu layanan mandiri dan
/// dinilai lebih dulu.
pub const ADMIN_ONLY_MUTATION_ROUTES: &[(&str, &str)] = &[
    ("POST", "/notifications/broadcast"),
    ("DELETE", "/notifications/broadcast/:id"),
    ("POST", "/user-pekerjaan"),
    ("DELETE", "/user-pekerjaan/:id"),
    ("POST", "/user-pekerjaan/broadcast-reminders"),
    ("POST", "/auth/impersonate/:user"),
    ("PUT", "/pekerjaan/:id/nphd-data"),
    ("DELETE", "/signature-libraries/:id"),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteRule {
    pub id: u64,
    pub route_path: String,
    pub route_method: String,
    pub allowed_roles: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allow,
    /// Rule ada, tetapi role user tidak termasuk `allowed_roles`.
    DenyRule {
        required_roles: Vec<String>,
    },
    DenyAdminOnly,
    DenyMutationWithoutRule,
}

/// `/api/pekerjaan/3` -> `/pekerjaan/3`, dan memastikan ada `/` di depan.
pub fn normalize_path(raw: &str) -> String {
    let trimmed = raw
        .strip_prefix("/api/")
        .or_else(|| raw.strip_prefix("api/"));
    match trimmed {
        Some(rest) => format!("/{rest}"),
        None if raw.starts_with('/') => raw.to_string(),
        None => format!("/{raw}"),
    }
}

/// Pola `/pekerjaan/:id` cocok dengan `/pekerjaan/397`. Tanpa `:`, harus sama persis.
pub fn matches_pattern(pattern: &str, path: &str) -> bool {
    if !pattern.contains(':') {
        return pattern == path;
    }
    let p: Vec<&str> = pattern.split('/').collect();
    let s: Vec<&str> = path.split('/').collect();
    if p.len() != s.len() {
        return false;
    }
    p.iter().zip(&s).all(|(pp, ss)| {
        if pp.starts_with(':') {
            !ss.is_empty()
        } else {
            pp == ss
        }
    })
}

/// Rule pertama yang cocok: exact dulu, lalu pola. `rules` sudah difilter method dan aktif.
pub fn find_rule<'a>(rules: &'a [RouteRule], path: &str) -> Option<&'a RouteRule> {
    rules
        .iter()
        .find(|r| r.route_path == path)
        .or_else(|| rules.iter().find(|r| matches_pattern(&r.route_path, path)))
}

fn is_admin_only(path: &str) -> bool {
    if ADMIN_ONLY_ROUTES.contains(&path) {
        return true;
    }
    let base = path.split('/').find(|s| !s.is_empty());
    base.is_some_and(|b| ADMIN_ONLY_ROUTES.contains(&format!("/{b}").as_str()))
}

fn is_mutation(method: &str) -> bool {
    matches!(
        method.to_ascii_uppercase().as_str(),
        "POST" | "PUT" | "PATCH" | "DELETE"
    )
}

fn is_self_service(method: &str, path: &str) -> bool {
    SELF_SERVICE_ROUTES
        .iter()
        .any(|(m, pattern)| method.eq_ignore_ascii_case(m) && matches_pattern(pattern, path))
}

fn is_admin_only_mutation(method: &str, path: &str) -> bool {
    if !is_mutation(method) {
        return false;
    }
    let base = path.split('/').find(|s| !s.is_empty());
    if base.is_some_and(|b| ADMIN_ONLY_MUTATION_SEGMENTS.contains(&b)) {
        return true;
    }
    ADMIN_ONLY_MUTATION_ROUTES
        .iter()
        .any(|(m, pattern)| method.eq_ignore_ascii_case(m) && matches_pattern(pattern, path))
}

/// Keputusan yang sudah pasti tanpa rule DB: admin, whitelist, layanan
/// mandiri, dan mutasi admin-only dinilai sebelum rule, jadi middleware boleh
/// melewati fetch rule untuk kasus ini. `None` berarti keputusan bergantung
/// pada rule (termasuk `SELF_CHECK_PATHS`, yang rule cocoknya tetap berlaku
/// lebih dulu) dan caller wajib mengambil rule aktif seperti biasa.
pub fn decide_without_rules(is_admin: bool, raw_path: &str, method: &str) -> Option<Decision> {
    if is_admin {
        return Some(Decision::Allow);
    }
    let path = normalize_path(raw_path);
    if WHITELIST.contains(&path.as_str()) {
        return Some(Decision::Allow);
    }
    if method.eq_ignore_ascii_case("GET") && WHITELIST_GET_ONLY.contains(&path.as_str()) {
        return Some(Decision::Allow);
    }
    if is_self_service(method, &path) {
        return Some(Decision::Allow);
    }
    let is_self_check =
        method.eq_ignore_ascii_case("POST") && SELF_CHECK_PATHS.contains(&path.as_str());
    if !is_self_check && is_admin_only_mutation(method, &path) {
        return Some(Decision::DenyAdminOnly);
    }
    None
}

/// Keputusan akses. `rules` berisi rule aktif untuk `method` saja.
pub fn decide(
    is_admin: bool,
    user_roles: &[String],
    raw_path: &str,
    method: &str,
    rules: &[RouteRule],
) -> Decision {
    if let Some(decision) = decide_without_rules(is_admin, raw_path, method) {
        return decision;
    }
    let path = normalize_path(raw_path);
    let is_self_check =
        method.eq_ignore_ascii_case("POST") && SELF_CHECK_PATHS.contains(&path.as_str());
    if let Some(rule) = find_rule(rules, &path) {
        if rule.allowed_roles.is_empty() {
            // Rule mutasi tanpa role bukan izin untuk semua orang: itu konfigurasi
            // yang belum diisi, jadi non-admin ditolak sampai admin mengisi role-nya.
            if is_mutation(method) {
                return Decision::DenyRule {
                    required_roles: Vec::new(),
                };
            }
            return Decision::Allow;
        }
        if rule.allowed_roles.iter().any(|r| user_roles.contains(r)) {
            return Decision::Allow;
        }
        return Decision::DenyRule {
            required_roles: rule.allowed_roles.clone(),
        };
    }
    if is_self_check {
        return Decision::Allow;
    }
    if is_admin_only(&path) {
        return Decision::DenyAdminOnly;
    }
    if is_mutation(method) {
        return Decision::DenyMutationWithoutRule;
    }
    Decision::Allow
}

/// Nama role user (tanpa filter guard, seperti `$user->roles` di Laravel), diurutkan.
pub async fn user_role_names(pool: &MySqlPool, user_id: u64) -> Result<Vec<String>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT r.name FROM model_has_roles m JOIN roles r ON r.id = m.role_id \
         WHERE m.model_type = 'App\\\\Models\\\\User' AND m.model_id = ? ORDER BY r.name",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    rows.iter().map(|r| r.try_get("name")).collect()
}

/// Rule aktif untuk satu method, urutan `id` seperti query Laravel.
pub async fn active_rules(pool: &MySqlPool, method: &str) -> Result<Vec<RouteRule>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT id, route_path, route_method, CAST(allowed_roles AS CHAR) AS allowed_roles \
         FROM route_permissions WHERE route_method = ? AND is_active = 1 ORDER BY id",
    )
    .bind(method.to_ascii_uppercase())
    .fetch_all(pool)
    .await?;

    rows.iter()
        .map(|r| {
            let raw: Option<String> = r.try_get("allowed_roles")?;
            let allowed_roles = raw
                .as_deref()
                .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
                .unwrap_or_default();
            Ok(RouteRule {
                id: r.try_get("id")?,
                route_path: r.try_get("route_path")?,
                route_method: r.try_get("route_method")?,
                allowed_roles,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(path: &str, method: &str, roles: &[&str]) -> RouteRule {
        RouteRule {
            id: 1,
            route_path: path.to_string(),
            route_method: method.to_string(),
            allowed_roles: roles.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn roles(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn normalizes_api_prefix() {
        assert_eq!(normalize_path("/api/pekerjaan/3"), "/pekerjaan/3");
        assert_eq!(normalize_path("api/desa"), "/desa");
        assert_eq!(normalize_path("/auth/me"), "/auth/me");
    }

    #[test]
    fn dynamic_pattern_matches_one_segment_only() {
        assert!(matches_pattern("/pekerjaan/:id", "/pekerjaan/397"));
        assert!(!matches_pattern("/pekerjaan/:id", "/pekerjaan/1/x"));
        assert!(!matches_pattern("/pekerjaan/:id", "/pekerjaan/"));
        assert!(!matches_pattern("/pekerjaan", "/pekerjaan/1"));
    }

    #[test]
    fn admin_bypasses_everything() {
        let rules = [rule("/users", "GET", &["x"])];
        assert_eq!(
            decide(true, &roles(&[]), "/api/users", "GET", &rules),
            Decision::Allow
        );
    }

    #[test]
    fn whitelist_is_always_allowed() {
        assert_eq!(
            decide(false, &roles(&[]), "/api/auth/me", "GET", &[]),
            Decision::Allow
        );
    }

    #[test]
    fn rule_checks_user_roles() {
        let rules = [rule("/pekerjaan/:id", "GET", &["pengawas"])];
        assert_eq!(
            decide(
                false,
                &roles(&["pengawas"]),
                "/api/pekerjaan/9",
                "GET",
                &rules
            ),
            Decision::Allow
        );
        assert_eq!(
            decide(false, &roles(&["tamu"]), "/api/pekerjaan/9", "GET", &rules),
            Decision::DenyRule {
                required_roles: roles(&["pengawas"])
            }
        );
    }

    #[test]
    fn rule_with_empty_roles_allows_everyone() {
        let rules = [rule("/desa", "GET", &[])];
        assert_eq!(
            decide(false, &roles(&[]), "/api/desa", "GET", &rules),
            Decision::Allow
        );
    }

    #[test]
    fn rule_with_empty_roles_denies_mutation_for_non_admin() {
        for method in ["POST", "PUT", "PATCH", "DELETE"] {
            let rules = [rule("/kontrak/:id", method, &[])];
            assert_eq!(
                decide(false, &roles(&["pengawas"]), "/api/kontrak/3", method, &rules),
                Decision::DenyRule {
                    required_roles: Vec::new()
                },
                "{method} dengan allowed_roles kosong harus ditolak"
            );
            // Admin tetap boleh.
            assert_eq!(
                decide(true, &roles(&[]), "/api/kontrak/3", method, &rules),
                Decision::Allow
            );
        }
    }

    #[test]
    fn admin_only_routes_are_denied_without_rule() {
        assert_eq!(
            decide(false, &roles(&["pengawas"]), "/api/users/5", "GET", &[]),
            Decision::DenyAdminOnly
        );
        assert_eq!(
            decide(false, &roles(&["pengawas"]), "/api/roles", "GET", &[]),
            Decision::DenyAdminOnly
        );
    }

    #[test]
    fn check_access_allowed_for_non_admin_but_segment_stays_admin_only() {
        for path in [
            "/api/route-permissions/check-access",
            "/api/menu-permissions/check-access",
        ] {
            assert_eq!(
                decide(false, &roles(&["pengawas"]), path, "POST", &[]),
                Decision::Allow,
                "{path} harus boleh untuk user login non-admin"
            );
        }
        // Route lain di segmen yang sama tetap admin-only, GET maupun mutasi.
        for (path, method) in [
            ("/api/route-permissions", "GET"),
            ("/api/route-permissions", "POST"),
            ("/api/route-permissions/3", "DELETE"),
            ("/api/menu-permissions", "GET"),
            ("/api/menu-permissions/3", "PUT"),
            // check-access hanya POST; method lain tidak ikut terbuka.
            ("/api/route-permissions/check-access", "GET"),
        ] {
            assert_eq!(
                decide(false, &roles(&["pengawas"]), path, method, &[]),
                Decision::DenyAdminOnly,
                "{method} {path} harus tetap admin-only"
            );
        }
        // Rule DB yang cocok tetap berlaku di atas allowlist check-access.
        let rules = [rule("/route-permissions/check-access", "POST", &["manager"])];
        assert_eq!(
            decide(
                false,
                &roles(&["pengawas"]),
                "/api/route-permissions/check-access",
                "POST",
                &rules
            ),
            Decision::DenyRule {
                required_roles: roles(&["manager"])
            }
        );
        // Admin tetap boleh.
        assert_eq!(
            decide(
                true,
                &roles(&[]),
                "/api/route-permissions/check-access",
                "POST",
                &[]
            ),
            Decision::Allow
        );
    }

    #[test]
    fn app_settings_readable_but_writes_denied_for_non_admin() {
        assert_eq!(
            decide(false, &roles(&[]), "/api/app-settings", "GET", &[]),
            Decision::Allow
        );
        for method in ["POST", "PUT", "PATCH", "DELETE"] {
            assert_eq!(
                decide(false, &roles(&["operator"]), "/api/app-settings", method, &[]),
                Decision::DenyAdminOnly,
                "{method} /api/app-settings harus ditolak untuk non-admin"
            );
            assert_eq!(
                decide(true, &roles(&[]), "/api/app-settings", method, &[]),
                Decision::Allow
            );
        }
        // Mutasi subpath app-settings (backup, restore, mail, gdrive) semuanya
        // admin di handler, jadi gate menolaknya tanpa rule juga.
        for (path, method) in [
            ("/api/app-settings/backups", "POST"),
            ("/api/app-settings/backups/restore", "POST"),
            ("/api/app-settings/backups/x.zip", "DELETE"),
            ("/api/app-settings/test-mail-connection", "POST"),
            ("/api/app-settings/backups/google-drive", "DELETE"),
        ] {
            assert_eq!(
                decide(false, &roles(&["operator"]), path, method, &[]),
                Decision::DenyAdminOnly,
                "{method} {path} harus ditolak untuk non-admin"
            );
        }
    }

    #[test]
    fn jurnal_skp_mutation_allowed_without_rule() {
        for (path, method) in [
            ("/api/skp/jurnal", "POST"),
            ("/api/skp/jurnal/12", "PUT"),
            ("/api/skp/jurnal/12", "DELETE"),
            ("/api/skp/jurnal/12/foto", "POST"),
        ] {
            assert_eq!(
                decide(false, &roles(&[]), path, method, &[]),
                Decision::Allow,
                "{method} {path} harus lolos, pemilik dijaga di handler"
            );
        }
    }

    #[test]
    fn mutation_without_rule_is_denied() {
        // Route data bersama tanpa rule tidak lagi lolos lewat prefix resource.
        for (path, method) in [
            ("/api/pekerjaan", "POST"),
            ("/api/desa", "POST"),
            ("/api/surat", "POST"),
            ("/api/gudang", "DELETE"),
        ] {
            assert_eq!(
                decide(false, &roles(&["operator"]), path, method, &[]),
                Decision::DenyMutationWithoutRule,
                "{method} {path} tanpa rule harus ditolak"
            );
        }
        // GET tanpa rule tetap boleh.
        assert_eq!(
            decide(false, &roles(&[]), "/api/gudang", "GET", &[]),
            Decision::Allow
        );
    }

    #[test]
    fn mutation_with_rule_checks_roles() {
        let rules = [rule("/surat", "POST", &["operator"])];
        assert_eq!(
            decide(false, &roles(&["operator"]), "/api/surat", "POST", &rules),
            Decision::Allow
        );
        assert_eq!(
            decide(false, &roles(&["pengawas"]), "/api/surat", "POST", &rules),
            Decision::DenyRule {
                required_roles: roles(&["operator"])
            }
        );
    }

    #[test]
    fn self_service_allowed_without_rule_and_despite_admin_rule() {
        // Catatan dan OCR kini terbuka untuk user login tanpa rule.
        for (path, method) in [
            ("/api/catatan", "POST"),
            ("/api/catatan/7", "PUT"),
            ("/api/catatan/7", "DELETE"),
            ("/api/ocr/ekstrak", "POST"),
            ("/api/scan/halaman", "POST"),
            ("/api/scan/simpan", "POST"),
            ("/api/scan/daftar", "GET"),
            ("/api/scan/7/unduh", "GET"),
            ("/api/scan/7", "DELETE"),
            ("/api/rab/analisa", "POST"),
            ("/api/lounge/story/3", "PATCH"),
            ("/api/lounge/story/3/restore", "POST"),
            ("/api/lounge/story/3/resolved", "PUT"),
            ("/api/lounge/story/3/resolved", "PATCH"),
            ("/api/lounge/reaction", "POST"),
            ("/api/lounge/mention-users", "GET"),
            ("/api/lounge/presence", "POST"),
            ("/api/lounge/presence", "GET"),
            ("/api/lounge/comment/4", "PATCH"),
            ("/api/lounge/comment/4/restore", "POST"),
            ("/api/plus/pekerjaan/9/catatan", "POST"),
        ] {
            assert_eq!(
                decide(false, &roles(&["user"]), path, method, &[]),
                Decision::Allow,
                "{method} {path} harus boleh untuk user login"
            );
        }
        // Rule hasil sinkronisasi otomatis ["admin"] tidak menutup layanan mandiri.
        for (path, method) in [
            ("/api/tool-pdfs", "POST"),
            ("/api/tool-pdfs/3", "DELETE"),
            ("/api/user-drive/files", "POST"),
            ("/api/user-drive/3/share", "POST"),
            ("/api/client-error-reports", "POST"),
            ("/api/blog/4/comments", "POST"),
            ("/api/signature-libraries", "POST"),
        ] {
            let pattern = path
                .replace("/3/share", "/:id/share")
                .replace("/3", "/:id")
                .replace("/4/comments", "/:id/comments");
            let rules = [rule(&pattern, method, &["admin"])];
            assert_eq!(
                decide(false, &roles(&["user"]), path, method, &rules),
                Decision::Allow,
                "{method} {path} layanan mandiri tidak boleh ditutup rule admin"
            );
        }
        // Method lain di path yang sama tidak ikut terbuka.
        assert_eq!(
            decide(false, &roles(&["user"]), "/api/catatan/7", "PATCH", &[]),
            Decision::DenyMutationWithoutRule
        );
    }

    #[test]
    #[test]
    fn disk_backup_routes_admin_only() {
        for path in [
            "/api/backup-disks",
            "/api/backup-disks/backup1/entries",
            "/api/backup-disks/backup2/download",
        ] {
            assert_eq!(
                decide(false, &roles(&["operator"]), path, "GET", &[]),
                Decision::DenyAdminOnly,
                "GET {path} harus khusus admin"
            );
            assert_eq!(
                decide(true, &roles(&[]), path, "GET", &[]),
                Decision::Allow
            );
        }
    }

    #[test]
    fn admin_only_mutation_denied_despite_rule() {
        // Rule prod broadcast memberi role pengawas, gate tetap menolak.
        let rules = [rule(
            "/notifications/broadcast",
            "POST",
            &["pengawas", "konsultan_pengawas"],
        )];
        assert_eq!(
            decide(
                false,
                &roles(&["pengawas"]),
                "/api/notifications/broadcast",
                "POST",
                &rules
            ),
            Decision::DenyAdminOnly
        );
        for (path, method) in [
            ("/api/survey-tugas", "POST"),
            ("/api/survey-tugas/2", "DELETE"),
            ("/api/pekerjaan/2/nphd-data", "PUT"),
            ("/api/signature-libraries/2", "DELETE"),
            ("/api/auth/impersonate/2", "POST"),
            ("/api/users/2/bidangs", "PUT"),
            ("/api/kanban/cards", "POST"),
            ("/api/error-logs/empty", "POST"),
        ] {
            assert_eq!(
                decide(false, &roles(&["operator"]), path, method, &[]),
                Decision::DenyAdminOnly,
                "{method} {path} harus khusus admin"
            );
            assert_eq!(
                decide(true, &roles(&[]), path, method, &[]),
                Decision::Allow
            );
        }
        // Batal penomoran: operator boleh dengan rule seed tahap 2, kepemilikan
        // baris dicek handler; tanpa rule tetap tertutup fail-closed.
        let batal_rules = [rule("/penomoran/:id/batal", "POST", &["operator"])];
        assert_eq!(
            decide(false, &roles(&["operator"]), "/api/penomoran/2/batal", "POST", &batal_rules),
            Decision::Allow
        );
        assert_eq!(
            decide(false, &roles(&["operator"]), "/api/penomoran/2/batal", "POST", &[]),
            Decision::DenyMutationWithoutRule
        );
        // Berhenti impersonate tetap boleh, dan GET segmen baru tidak ditutup di sini.
        assert_eq!(
            decide(
                false,
                &roles(&["user"]),
                "/api/auth/impersonate/stop",
                "POST",
                &[]
            ),
            Decision::Allow
        );
        assert_eq!(
            decide(false, &roles(&["operator"]), "/api/kanban/cards", "GET", &[]),
            Decision::Allow
        );
    }


    #[test]
    fn decide_without_rules_only_short_circuits_rule_independent_cases() {
        // Kasus yang keputusannya tidak bergantung rule: hasil sama walaupun
        // ada rule yang cocok dan menolak.
        let denying = [
            rule("/auth/me", "GET", &["manager"]),
            rule("/catatan", "POST", &["admin"]),
            rule("/users", "POST", &["operator"]),
            rule("/app-settings", "GET", &["manager"]),
        ];
        for (is_admin, path, method, want) in [
            (true, "/api/users", "DELETE", Decision::Allow),
            (false, "/api/auth/me", "GET", Decision::Allow),
            (false, "/api/app-settings", "GET", Decision::Allow),
            (false, "/api/catatan", "POST", Decision::Allow),
            (false, "/api/users", "POST", Decision::DenyAdminOnly),
            (false, "/api/app-settings", "POST", Decision::DenyAdminOnly),
        ] {
            assert_eq!(
                decide_without_rules(is_admin, path, method),
                Some(want.clone()),
                "{method} {path}"
            );
            assert_eq!(
                decide(is_admin, &roles(&["operator"]), path, method, &denying),
                want,
                "{method} {path} dengan rule menolak"
            );
        }
        // Kasus yang bergantung rule tidak boleh diputuskan tanpa rule:
        // check-access (rule cocok berlaku lebih dulu), GET/mutasi biasa,
        // dan GET segmen admin-only (rule bisa memberi akses baca).
        for (path, method) in [
            ("/api/route-permissions/check-access", "POST"),
            ("/api/menu-permissions/check-access", "POST"),
            ("/api/pekerjaan", "GET"),
            ("/api/pekerjaan", "POST"),
            ("/api/users", "GET"),
            ("/api/catatan/7", "PATCH"),
        ] {
            assert_eq!(
                decide_without_rules(false, path, method),
                None,
                "{method} {path} harus mengambil rule dulu"
            );
        }
    }

    /// Matriks role × route. Hasil yang diharapkan mengikuti urutan keputusan Laravel.
    #[test]
    fn decision_matrix() {
        let rules = [
            rule("/pekerjaan/:id", "GET", &["pengawas", "pendamping"]),
            rule("/kontrak/:id", "PUT", &["admin_kontrak"]),
        ];
        let cases: &[(&[&str], &str, &str, Decision)] = &[
            (&["admin"], "/api/kontrak/3", "PUT", Decision::Allow),
            (&["pengawas"], "/api/pekerjaan/3", "GET", Decision::Allow),
            (&["pendamping"], "/api/pekerjaan/3", "GET", Decision::Allow),
            (
                &["tamu"],
                "/api/pekerjaan/3",
                "GET",
                Decision::DenyRule {
                    required_roles: roles(&["pengawas", "pendamping"]),
                },
            ),
            (
                &["pengawas"],
                "/api/kontrak/3",
                "PUT",
                Decision::DenyRule {
                    required_roles: roles(&["admin_kontrak"]),
                },
            ),
            (&["pengawas"], "/api/users", "GET", Decision::DenyAdminOnly),
            (
                &["pengawas"],
                "/api/desa",
                "POST",
                Decision::DenyMutationWithoutRule,
            ),
            (
                &["tamu"],
                "/api/gudang",
                "POST",
                Decision::DenyMutationWithoutRule,
            ),
            (&["tamu"], "/api/gudang", "GET", Decision::Allow),
        ];
        for (user_roles, path, method, want) in cases {
            let owned = roles(user_roles);
            let is_admin = owned.iter().any(|r| r == "admin");
            assert_eq!(
                decide(is_admin, &owned, path, method, &rules),
                *want,
                "{user_roles:?} {method} {path}"
            );
        }
    }
}
