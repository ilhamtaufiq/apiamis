//! Konteks autentikasi per request dan cache baseline middleware.
//!
//! Middleware route permission mengautentikasi token dan mengambil role user
//! satu kali, lalu menyimpan hasilnya di request extensions. Handler lama
//! menerima `HeaderMap` saja (bukan extensions), jadi konteks yang sama juga
//! dicerminkan ke task-local selama `next.run(req)` berjalan: `require_auth`,
//! `require_admin`, dan `access_for` memakainya tanpa query ulang, dan jalur
//! di luar middleware (mis. storage guard, CLI, task hasil `tokio::spawn`)
//! jatuh kembali ke query lama. Konteks tidak pernah disimpan lintas request.
//!
//! Cache di `AppState` hanya untuk data bersama yang berubah jarang: rule
//! route permission per method (TTL 45 detik, diinvalidasi eksplisit saat
//! rule ditulis/disinkronkan) dan flag maintenance (TTL 10 detik,
//! diinvalidasi saat setting ditulis). Token dan role user tidak di-cache.

use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use auth::permission::RouteRule;

/// Umur cache rule aktif per method.
pub const RULES_TTL: Duration = Duration::from_secs(45);
/// Umur cache flag maintenance. Perubahan setting lewat API menginvalidasi
/// cache ini; perubahan langsung di database terlihat maks setelah TTL ini.
pub const MAINTENANCE_TTL: Duration = Duration::from_secs(10);

/// Identitas terverifikasi untuk satu request: user dari token, nama role-nya,
/// dan hash token yang dipakai (untuk memastikan konteks hanya dipakai bila
/// header membawa token yang sama persis; token mentah tidak disimpan).
#[derive(Debug, Clone)]
pub struct RequestAuth {
    pub user: auth::AuthUser,
    pub roles: Vec<String>,
    token_hash: String,
}

impl RequestAuth {
    pub fn new(user: auth::AuthUser, roles: Vec<String>, bearer: &str) -> Self {
        Self {
            user,
            roles,
            token_hash: auth::hash_token(bearer),
        }
    }

    pub fn is_admin(&self) -> bool {
        self.roles.iter().any(|r| r == "admin")
    }

    /// Konteks hanya sah untuk token yang sama dengan yang diautentikasi
    /// middleware; token lain di header harus diautentikasi ulang.
    pub fn matches_token(&self, bearer: &str) -> bool {
        self.token_hash == auth::hash_token(bearer)
    }
}

tokio::task_local! {
    static REQUEST_AUTH: RequestAuth;
}

/// Konteks request yang sedang berjalan, bila middleware sudah mengisinya.
pub fn current() -> Option<RequestAuth> {
    REQUEST_AUTH.try_with(|ctx| ctx.clone()).ok()
}

/// Menjalankan handler di dalam scope konteks request ini.
pub async fn scope<F: Future>(ctx: RequestAuth, fut: F) -> F::Output {
    REQUEST_AUTH.scope(ctx, fut).await
}

/// Cache bersama untuk baseline middleware (rule + flag maintenance).
#[derive(Default)]
pub struct BaselineCache {
    rules: Mutex<HashMap<String, (Instant, Arc<Vec<RouteRule>>)>>,
    maintenance: Mutex<Option<(Instant, bool)>>,
}

impl BaselineCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Rule aktif `method` dari cache bila masih segar.
    pub fn rules(&self, method: &str) -> Option<Arc<Vec<RouteRule>>> {
        self.rules_at(method, Instant::now())
    }

    fn rules_at(&self, method: &str, now: Instant) -> Option<Arc<Vec<RouteRule>>> {
        let cache = self.rules.lock().ok()?;
        let (stored_at, rules) = cache.get(&method.to_ascii_uppercase())?;
        (now.duration_since(*stored_at) < RULES_TTL).then(|| rules.clone())
    }

    pub fn store_rules(&self, method: &str, rules: Vec<RouteRule>) -> Arc<Vec<RouteRule>> {
        self.store_rules_at(method, rules, Instant::now())
    }

    fn store_rules_at(
        &self,
        method: &str,
        rules: Vec<RouteRule>,
        now: Instant,
    ) -> Arc<Vec<RouteRule>> {
        let rules = Arc::new(rules);
        if let Ok(mut cache) = self.rules.lock() {
            cache.insert(method.to_ascii_uppercase(), (now, rules.clone()));
        }
        rules
    }

    /// Dipanggil sesudah rule ditulis/di-sync lewat API agar perubahan
    /// langsung berlaku tanpa menunggu TTL.
    pub fn invalidate_rules(&self) {
        if let Ok(mut cache) = self.rules.lock() {
            cache.clear();
        }
    }

    /// Flag maintenance dari cache bila masih segar.
    pub fn maintenance(&self) -> Option<bool> {
        self.maintenance_at(Instant::now())
    }

    fn maintenance_at(&self, now: Instant) -> Option<bool> {
        let cache = self.maintenance.lock().ok()?;
        let (stored_at, enabled) = (*cache)?;
        (now.duration_since(stored_at) < MAINTENANCE_TTL).then_some(enabled)
    }

    pub fn store_maintenance(&self, enabled: bool) {
        self.store_maintenance_at(enabled, Instant::now());
    }

    fn store_maintenance_at(&self, enabled: bool, now: Instant) {
        if let Ok(mut cache) = self.maintenance.lock() {
            *cache = Some((now, enabled));
        }
    }

    /// Dipanggil sesudah setting ditulis lewat API.
    pub fn invalidate_maintenance(&self) {
        if let Ok(mut cache) = self.maintenance.lock() {
            *cache = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(user_id: u64, roles: &[&str], bearer: &str) -> RequestAuth {
        RequestAuth::new(
            auth::AuthUser {
                user_id,
                token_id: 1,
                abilities: Vec::new(),
            },
            roles.iter().map(|s| s.to_string()).collect(),
            bearer,
        )
    }

    fn rule(path: &str) -> RouteRule {
        RouteRule {
            id: 1,
            route_path: path.to_string(),
            route_method: "GET".to_string(),
            allowed_roles: vec!["operator".to_string()],
        }
    }

    #[test]
    fn context_only_matches_the_authenticated_token() {
        let c = ctx(7, &["operator"], "12|rahasia");
        assert!(c.matches_token("12|rahasia"));
        assert!(!c.matches_token("12|token-lain"));
        assert!(!c.is_admin());
        assert!(ctx(7, &["admin"], "12|x").is_admin());
    }

    #[tokio::test]
    async fn context_is_scoped_to_one_request() {
        assert!(current().is_none());
        let seen = scope(ctx(7, &["operator"], "12|x"), async {
            current().map(|c| c.user.user_id)
        })
        .await;
        assert_eq!(seen, Some(7));
        // Sesudah scope selesai konteks hilang: tidak bocor ke request lain.
        assert!(current().is_none());
    }

    #[test]
    fn rules_cache_expires_and_invalidates() {
        let cache = BaselineCache::new();
        let t0 = Instant::now();
        assert!(cache.rules_at("GET", t0).is_none());
        cache.store_rules_at("GET", vec![rule("/desa")], t0);
        assert_eq!(cache.rules_at("get", t0).unwrap().len(), 1);
        assert!(cache.rules_at("POST", t0).is_none());
        assert!(cache.rules_at("GET", t0 + RULES_TTL).is_none());
        cache.store_rules_at("GET", vec![rule("/desa")], t0);
        cache.invalidate_rules();
        assert!(cache.rules_at("GET", t0).is_none());
    }

    #[test]
    fn maintenance_cache_expires_and_invalidates() {
        let cache = BaselineCache::new();
        let t0 = Instant::now();
        assert_eq!(cache.maintenance_at(t0), None);
        cache.store_maintenance_at(true, t0);
        assert_eq!(cache.maintenance_at(t0), Some(true));
        assert_eq!(cache.maintenance_at(t0 + MAINTENANCE_TTL), None);
        cache.store_maintenance_at(false, t0);
        cache.invalidate_maintenance();
        assert_eq!(cache.maintenance_at(t0), None);
    }
}
