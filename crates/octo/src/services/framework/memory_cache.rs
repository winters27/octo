//! A size-limited memory cache, as the metadata clients and the cover-art aggregator use it:
//! every entry has a size and an absolute expiry relative to when it was set.
//!
//! An entry that would take the cache over its limit is not stored, and the cache is compacted
//! down to 95% of the limit: expired entries first, then the ones read least recently, in place.
//! Expired entries nobody reads again are swept out by the first call at least [`SWEEP_EVERY`]
//! after the last sweep, and dropped after the lock is let go.

use std::collections::HashMap;
use std::time::Duration;

use parking_lot::Mutex;
use tokio::time::Instant;

/// How often a call sweeps every expired entry out of the cache.
pub const SWEEP_EVERY: Duration = Duration::from_secs(10 * 60);

struct Entry<V> {
    value: V,
    size: u64,
    expires: Instant,
    last_access: Instant,
}

struct State<V> {
    entries: HashMap<String, Entry<V>>,
    size: u64,
    /// When the expired entries were last swept out.
    last_sweep: Instant,
}

/// What a cache holds: how many entries, their sizes summed, and its size limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheStats {
    pub entries: usize,
    pub size: u64,
    pub limit: u64,
}

pub struct MemoryCache<V> {
    size_limit: u64,
    state: Mutex<State<V>>,
}

impl<V: Clone> MemoryCache<V> {
    pub fn new(size_limit: u64) -> Self {
        Self {
            size_limit,
            state: Mutex::new(State {
                entries: HashMap::new(),
                size: 0,
                last_sweep: Instant::now(),
            }),
        }
    }

    /// The value while it has not expired.
    pub fn get(&self, key: &str) -> Option<V> {
        let now = Instant::now();
        let mut state = self.state.lock();
        let swept = Self::sweep_due(&mut state, now);
        let mut expired = false;
        let value = match state.entries.get_mut(key) {
            Some(entry) if entry.expires > now => {
                entry.last_access = now;
                Some(entry.value.clone())
            }
            Some(_) => {
                expired = true;
                None
            }
            None => None,
        };
        if expired {
            Self::remove(&mut state, key);
        }
        drop(state);
        drop(swept);
        value
    }

    /// Stores a value with its size and an expiry relative to now.
    pub fn set(&self, key: impl Into<String>, value: V, size: u64, ttl: Duration) {
        let key = key.into();
        let now = Instant::now();
        let mut state = self.state.lock();
        let swept = Self::sweep_due(&mut state, now);
        // The prior entry goes whether or not the new one fits.
        Self::remove(&mut state, &key);
        if state.size.saturating_add(size) > self.size_limit {
            self.compact(&mut state, now);
        } else {
            state.size += size;
            state.entries.insert(
                key,
                Entry {
                    value,
                    size,
                    expires: now + ttl,
                    last_access: now,
                },
            );
        }
        drop(state);
        drop(swept);
    }

    /// `Remove(key)`: the entry goes, whether or not it had expired.
    pub fn forget(&self, key: &str) {
        let now = Instant::now();
        let mut state = self.state.lock();
        let swept = Self::sweep_due(&mut state, now);
        Self::remove(&mut state, key);
        drop(state);
        drop(swept);
    }

    /// Removes every entry.
    pub fn clear(&self) {
        let mut state = self.state.lock();
        state.entries.clear();
        state.size = 0;
    }

    pub fn len(&self) -> usize {
        self.state.lock().entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// What the cache holds now. It reads counts only: no entry's recency changes.
    pub fn stats(&self) -> CacheStats {
        let state = self.state.lock();
        CacheStats {
            entries: state.entries.len(),
            size: state.size,
            limit: self.size_limit,
        }
    }

    /// Takes every expired entry out once [`SWEEP_EVERY`] has passed since the last sweep. The
    /// caller drops what comes back after it lets go of the lock.
    fn sweep_due(state: &mut State<V>, now: Instant) -> Vec<Entry<V>> {
        if now.saturating_duration_since(state.last_sweep) < SWEEP_EVERY {
            return Vec::new();
        }
        state.last_sweep = now;
        let swept: Vec<Entry<V>> = state
            .entries
            .extract_if(|_, entry| entry.expires <= now)
            .map(|(_, entry)| entry)
            .collect();
        for entry in &swept {
            state.size -= entry.size;
        }
        swept
    }

    fn remove(state: &mut State<V>, key: &str) {
        if let Some(entry) = state.entries.remove(key) {
            state.size -= entry.size;
        }
    }

    fn compact(&self, state: &mut State<V>, now: Instant) {
        let expired: Vec<String> = state
            .entries
            .iter()
            .filter(|(_, entry)| entry.expires <= now)
            .map(|(key, _)| key.clone())
            .collect();
        for key in expired {
            Self::remove(state, &key);
        }

        let low_watermark = (self.size_limit as f64 * 0.95) as u64;
        if state.size <= low_watermark {
            return;
        }
        let mut by_age: Vec<(Instant, String)> = state
            .entries
            .iter()
            .map(|(key, entry)| (entry.last_access, key.clone()))
            .collect();
        by_age.sort();
        for (_, key) in by_age {
            if state.size <= low_watermark {
                break;
            }
            Self::remove(state, &key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn entries_expire_and_an_entry_over_the_limit_is_not_kept() {
        let cache = MemoryCache::new(10);
        cache.set("a", 1, 4, Duration::from_secs(60));
        assert_eq!(cache.get("a"), Some(1));
        tokio::time::advance(Duration::from_secs(61)).await;
        assert_eq!(cache.get("a"), None);

        cache.set("b", 2, 6, Duration::from_secs(60));
        tokio::time::advance(Duration::from_secs(1)).await;
        cache.set("c", 3, 4, Duration::from_secs(60));
        tokio::time::advance(Duration::from_secs(1)).await;
        cache.get("b");
        // 6 + 4 + 1 > 10: "d" is turned away, and the cache is brought under 9.5 by dropping
        // the least recently read ("c").
        cache.set("d", 4, 1, Duration::from_secs(60));
        assert_eq!(cache.get("d"), None);
        assert_eq!(cache.get("c"), None);
        assert_eq!(cache.get("b"), Some(2));
    }

    #[tokio::test(start_paused = true)]
    async fn expired_entries_nobody_reads_leave_at_the_next_call_after_the_sweep_interval() {
        let cache = MemoryCache::new(100);
        for key in ["a", "b", "c"] {
            cache.set(key, 1, 1, Duration::from_secs(60));
        }
        tokio::time::advance(Duration::from_secs(11 * 60)).await;
        assert_eq!(cache.get("other"), None);
        assert_eq!(cache.len(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_sweep_waits_for_its_interval() {
        let cache = MemoryCache::new(100);
        cache.set("a", 1, 1, Duration::from_secs(60));
        tokio::time::advance(Duration::from_secs(2 * 60)).await;
        assert_eq!(cache.get("other"), None);
        assert_eq!(cache.len(), 1, "expired, but no sweep is due yet");
        tokio::time::advance(Duration::from_secs(8 * 60)).await;
        assert_eq!(cache.get("other"), None);
        assert_eq!(cache.len(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn the_size_follows_the_sweep_and_the_freed_room_takes_a_new_entry() {
        let cache = MemoryCache::new(10);
        cache.set("a", 1, 10, Duration::from_secs(60));
        tokio::time::advance(Duration::from_secs(10 * 60)).await;
        assert_eq!(cache.get("other"), None);
        assert_eq!(
            cache.stats(),
            CacheStats {
                entries: 0,
                size: 0,
                limit: 10
            }
        );
        cache.set("b", 2, 10, Duration::from_secs(60));
        assert_eq!(cache.get("b"), Some(2));
    }

    #[tokio::test(start_paused = true)]
    async fn reading_the_stats_leaves_the_least_recently_read_order_alone() {
        let cache = MemoryCache::new(10);
        cache.set("b", 2, 6, Duration::from_secs(60));
        tokio::time::advance(Duration::from_secs(1)).await;
        cache.set("c", 3, 4, Duration::from_secs(60));
        tokio::time::advance(Duration::from_secs(1)).await;
        cache.get("b");
        assert_eq!(cache.stats().entries, 2);
        cache.set("d", 4, 1, Duration::from_secs(60));
        assert_eq!(cache.get("c"), None, "c is still the least recently read");
        assert_eq!(cache.get("b"), Some(2));
    }
}
