//! Rate limiter jendela geser per kunci, setara `throttle:login` (5 per menit per IP dan per email).
//!
//! Jumlah bucket dibatasi: kunci bisa dibuat penyerang (mis. IP dari header),
//! jadi peta tidak boleh tumbuh tanpa batas. Bucket kedaluwarsa disapu secara
//! oportunistik; bila peta tetap penuh, bucket tidak terkunci yang paling lama
//! tidak aktif dieviksi. Bucket yang sedang terkunci (hit mencapai batasnya,
//! mis. kunci PIN/login) tidak pernah dieviksi, supaya banjir kunci baru
//! tidak bisa me-reset kunci yang sedang mengunci. Bila semua bucket terkunci,
//! kunci baru ditolak sampai ada yang kedaluwarsa.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Jumlah bucket maksimum yang disimpan.
pub const MAX_BUCKETS: usize = 10_000;
/// Sapu bucket kedaluwarsa setiap sekian hit, walau peta belum penuh.
const SWEEP_EVERY: u64 = 1_024;

struct Bucket {
    hits: Vec<Instant>,
    /// Jendela dan batas terakhir yang dipakai kunci ini, untuk penyapuan
    /// dan penentuan terkunci/tidak saat eviksi.
    window: Duration,
    max: usize,
}

impl Bucket {
    fn prune(&mut self, now: Instant) {
        self.hits.retain(|t| now.duration_since(*t) < self.window);
    }

    fn locked(&self) -> bool {
        self.hits.len() >= self.max
    }

    fn last_hit(&self) -> Option<Instant> {
        self.hits.last().copied()
    }
}

#[derive(Default)]
pub struct Limiter {
    hits: Mutex<HashMap<String, Bucket>>,
    since_sweep: Mutex<u64>,
}

impl Limiter {
    /// Mencatat satu percobaan. `Err(detik)` berarti sudah melewati batas.
    pub fn hit(&self, key: &str, max: usize, window: Duration) -> Result<(), u64> {
        self.hit_at(key, max, window, Instant::now())
    }

    /// Jumlah percobaan tercatat dalam jendela, tanpa mencatat yang baru.
    pub fn count(&self, key: &str, window: Duration) -> usize {
        let now = Instant::now();
        let mut map = self.hits.lock().unwrap_or_else(|e| e.into_inner());
        match map.get_mut(key) {
            Some(bucket) => {
                bucket.window = bucket.window.max(window);
                bucket.prune(now);
                let n = bucket
                    .hits
                    .iter()
                    .filter(|t| now.duration_since(**t) < window)
                    .count();
                if bucket.hits.is_empty() {
                    map.remove(key);
                }
                n
            }
            None => 0,
        }
    }

    /// Buang bucket yang semua hit-nya sudah keluar jendela.
    fn sweep(map: &mut HashMap<String, Bucket>, now: Instant) {
        map.retain(|_, bucket| {
            bucket.prune(now);
            !bucket.hits.is_empty()
        });
    }

    fn hit_at(&self, key: &str, max: usize, window: Duration, now: Instant) -> Result<(), u64> {
        let mut map = self.hits.lock().unwrap_or_else(|e| e.into_inner());

        let due = {
            let mut since = self.since_sweep.lock().unwrap_or_else(|e| e.into_inner());
            *since += 1;
            if *since >= SWEEP_EVERY {
                *since = 0;
                true
            } else {
                false
            }
        };
        if due || map.len() >= MAX_BUCKETS {
            Self::sweep(&mut map, now);
        }

        if !map.contains_key(key) && map.len() >= MAX_BUCKETS {
            // Eviksi bucket tidak terkunci yang paling lama tidak aktif.
            let victim = map
                .iter()
                .filter(|(_, bucket)| !bucket.locked())
                .min_by_key(|(_, bucket)| bucket.last_hit())
                .map(|(k, _)| k.clone());
            match victim {
                Some(victim) => {
                    map.remove(&victim);
                }
                // Semua bucket terkunci: tolak kunci baru daripada me-reset kunci.
                None => return Err(window.as_secs().max(1)),
            }
        }

        let bucket = map.entry(key.to_string()).or_insert_with(|| Bucket {
            hits: Vec::new(),
            window,
            max,
        });
        bucket.window = window;
        bucket.max = max;
        bucket.prune(now);
        if bucket.hits.len() >= max {
            let oldest = bucket.hits[0];
            let wait = window.saturating_sub(now.duration_since(oldest));
            return Err(wait.as_secs().max(1));
        }
        bucket.hits.push(now);
        Ok(())
    }

    #[cfg(test)]
    fn bucket_count(&self) -> usize {
        self.hits.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_up_to_max_then_blocks_until_window_passes() {
        let l = Limiter::default();
        let w = Duration::from_secs(60);
        let t0 = Instant::now();
        for _ in 0..5 {
            assert!(l.hit_at("ip-a", 5, w, t0).is_ok());
        }
        let retry = l.hit_at("ip-a", 5, w, t0).unwrap_err();
        assert!((1..=60).contains(&retry));
        assert!(l.hit_at("ip-a", 5, w, t0 + Duration::from_secs(61)).is_ok());
    }

    #[test]
    fn keys_are_independent() {
        let l = Limiter::default();
        let w = Duration::from_secs(60);
        let t0 = Instant::now();
        for _ in 0..5 {
            l.hit_at("a", 5, w, t0).unwrap();
        }
        assert!(l.hit_at("b", 5, w, t0).is_ok());
    }

    #[test]
    fn expired_buckets_are_swept_and_count_stays_bounded() {
        let l = Limiter::default();
        let w = Duration::from_secs(60);
        let t0 = Instant::now();
        for i in 0..(MAX_BUCKETS + 500) {
            let _ = l.hit_at(&format!("banjir-{i}"), 5, w, t0);
        }
        assert!(l.bucket_count() <= MAX_BUCKETS);
        // Sesudah jendela lewat, hit berikutnya menyapu bucket lama.
        assert!(l.hit_at("baru", 5, w, t0 + Duration::from_secs(61)).is_ok());
        assert_eq!(l.bucket_count(), 1);
    }

    #[test]
    fn locked_bucket_survives_key_flood() {
        let l = Limiter::default();
        let w = Duration::from_secs(300);
        let t0 = Instant::now();
        // Kunci PIN: 10 kegagalan, terkunci.
        for _ in 0..10 {
            l.hit_at("pin:user-1", 10, w, t0).unwrap();
        }
        assert!(l.hit_at("pin:user-1", 10, w, t0).is_err());
        // Banjir kunci baru tidak boleh me-reset kunci yang terkunci.
        for i in 0..(MAX_BUCKETS + 500) {
            let _ = l.hit_at(&format!("banjir-{i}"), 5, w, t0);
        }
        assert!(l.bucket_count() <= MAX_BUCKETS);
        assert!(
            l.hit_at("pin:user-1", 10, w, t0).is_err(),
            "bucket terkunci tidak boleh ter-reset banjir"
        );
    }
}
