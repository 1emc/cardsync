//! Short-lived cache of successful `CardDAV` password verifications (issue #16).
//!
//! Argon2id is deliberately expensive, and iOS sends several requests per sync.
//! After one successful verification, further requests with the same
//! credentials skip Argon2 for [`TTL`].
//!
//! - The cache key is `HMAC-SHA256(process_key, user_id, password_hash, password)`.
//!   The key is random per process and never leaves memory; no plaintext
//!   password (and nothing that could be checked offline without the key) is
//!   stored.
//! - Including the stored password hash in the key makes a password rotation
//!   take effect immediately: the new hash yields a different key, so old
//!   credentials miss the cache and fail the Argon2 check.
//! - Deactivation also takes effect immediately, because the user row (with
//!   `is_active`) is still read from the database on every request; the cache
//!   only replaces the Argon2 computation.
//! - Only successes are cached. Unknown users keep the dummy-hash timing
//!   protection in `authenticate`.
//! - Size is bounded by [`CAPACITY`]; when full, expired entries are purged
//!   first and then the oldest entry is evicted.

use hmac::{Hmac, Mac};
use rand::{rngs::OsRng, RngCore};
use sha2::Sha256;
use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};
use uuid::Uuid;

/// How long a successful verification is remembered.
// `Duration::from_mins` needs a newer Rust than the supported 1.85.
#[allow(clippy::duration_suboptimal_units, unknown_lints)]
pub(super) const TTL: Duration = Duration::from_secs(5 * 60);
/// Maximum number of remembered verifications (about 100 bytes each).
pub(super) const CAPACITY: usize = 10_000;

type Fingerprint = [u8; 32];

pub(super) struct AuthCache {
    key: [u8; 32],
    ttl: Duration,
    capacity: usize,
    entries: Mutex<HashMap<Fingerprint, Instant>>,
}

impl AuthCache {
    pub(super) fn new(ttl: Duration, capacity: usize) -> Self {
        let mut key = [0u8; 32];
        OsRng.fill_bytes(&mut key);
        Self {
            key,
            ttl,
            capacity,
            entries: Mutex::new(HashMap::new()),
        }
    }

    pub(super) fn fingerprint(
        &self,
        user_id: Uuid,
        password_hash: &str,
        password: &str,
    ) -> Option<Fingerprint> {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.key).ok()?;
        mac.update(user_id.as_bytes());
        for part in [password_hash, password] {
            mac.update(&(part.len() as u64).to_le_bytes());
            mac.update(part.as_bytes());
        }
        Some(mac.finalize().into_bytes().into())
    }

    /// True if `fp` was verified successfully less than the TTL ago.
    pub(super) fn contains(&self, fp: &Fingerprint, now: Instant) -> bool {
        let Ok(mut entries) = self.entries.lock() else {
            return false;
        };
        match entries.get(fp) {
            Some(at) if now.saturating_duration_since(*at) < self.ttl => true,
            Some(_) => {
                entries.remove(fp);
                false
            }
            None => false,
        }
    }

    pub(super) fn insert(&self, fp: Fingerprint, now: Instant) {
        let Ok(mut entries) = self.entries.lock() else {
            return;
        };
        if entries.len() >= self.capacity && !entries.contains_key(&fp) {
            let ttl = self.ttl;
            entries.retain(|_, at| now.saturating_duration_since(*at) < ttl);
            if entries.len() >= self.capacity {
                if let Some(oldest) = entries.iter().min_by_key(|(_, at)| **at).map(|(k, _)| *k) {
                    entries.remove(&oldest);
                }
            }
        }
        entries.insert(fp, now);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.lock().map(|e| e.len()).unwrap_or_default()
    }
}

/// The process-wide cache used by the `CardDAV` handlers.
pub(super) fn global() -> &'static AuthCache {
    static CACHE: OnceLock<AuthCache> = OnceLock::new();
    CACHE.get_or_init(|| AuthCache::new(TTL, CAPACITY))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn hit_only_for_same_user_hash_and_password() {
        let cache = AuthCache::new(TTL, 10);
        let user = Uuid::new_v4();
        let now = Instant::now();
        let fp = cache.fingerprint(user, "hash-1", "secret").unwrap();
        assert!(!cache.contains(&fp, now));
        cache.insert(fp, now);
        assert!(cache.contains(&fp, now));

        let other_password = cache.fingerprint(user, "hash-1", "secret2").unwrap();
        let rotated = cache.fingerprint(user, "hash-2", "secret").unwrap();
        let other_user = cache
            .fingerprint(Uuid::new_v4(), "hash-1", "secret")
            .unwrap();
        for fp in [other_password, rotated, other_user] {
            assert!(!cache.contains(&fp, now));
        }
    }

    #[test]
    fn fingerprint_is_keyed_and_unambiguous() {
        let a = AuthCache::new(TTL, 10);
        let b = AuthCache::new(TTL, 10);
        let user = Uuid::new_v4();
        assert_ne!(
            a.fingerprint(user, "h", "p").unwrap(),
            b.fingerprint(user, "h", "p").unwrap()
        );
        // Length prefixes keep (hash, password) boundaries apart.
        assert_ne!(
            a.fingerprint(user, "ab", "c").unwrap(),
            a.fingerprint(user, "a", "bc").unwrap()
        );
    }

    #[test]
    fn entries_expire() {
        let cache = AuthCache::new(Duration::from_secs(10), 10);
        let fp = cache.fingerprint(Uuid::new_v4(), "h", "p").unwrap();
        let start = Instant::now();
        cache.insert(fp, start);
        assert!(cache.contains(&fp, start + Duration::from_secs(9)));
        assert!(!cache.contains(&fp, start + Duration::from_secs(10)));
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn size_is_bounded_and_oldest_is_evicted() {
        let cache = AuthCache::new(TTL, 3);
        let start = Instant::now();
        let fps: Vec<_> = (0..5u64)
            .map(|i| {
                cache
                    .fingerprint(Uuid::new_v4(), "h", &i.to_string())
                    .unwrap()
            })
            .collect();
        for (i, fp) in fps.iter().enumerate() {
            cache.insert(*fp, start + Duration::from_secs(i as u64));
        }
        assert_eq!(cache.len(), 3);
        let now = start + Duration::from_secs(5);
        assert!(!cache.contains(&fps[0], now));
        assert!(!cache.contains(&fps[1], now));
        assert!(cache.contains(&fps[4], now));
    }
}
