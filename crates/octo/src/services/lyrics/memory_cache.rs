//! The lyrics services' in-memory cache: a size limit with every entry of size 1, and an
//! absolute expiry per entry.
//!
//! An entry that would take the cache over its limit is not added, and the cache is compacted
//! instead: expired entries first, then the least recently used, down to 95% of the limit.
//! Expired entries nobody reads again are swept out by the first call at least ten minutes after
//! the last sweep. Times are tokio's, so a test with a paused clock can move them.

use std::collections::HashMap;
use std::time::Duration;

use parking_lot::Mutex;
use tokio::time::Instant;

/// How often a call sweeps every expired entry out of the cache.
const SWEEP_EVERY: Duration = Duration::from_secs(10 * 60);

struct Entry<V> {
    value: V,
    expires: Instant,
    last_access: Instant,
}

struct State<V> {
    entries: HashMap<String, Entry<V>>,
    /// When the expired entries were last swept out.
    last_sweep: Instant,
}

pub(crate) struct MemoryCache<V> {
    size_limit: usize,
    state: Mutex<State<V>>,
}

impl<V: Clone> MemoryCache<V> {
    pub(crate) fn new(size_limit: usize) -> Self {
        Self {
            size_limit,
            state: Mutex::new(State {
                entries: HashMap::new(),
                last_sweep: Instant::now(),
            }),
        }
    }

    /// `TryGetValue`: the value while it has not expired.
    pub(crate) fn get(&self, key: &str) -> Option<V> {
        let now = Instant::now();
        let mut state = self.state.lock();
        let swept = Self::sweep_due(&mut state, now);
        let value = Self::fresh(&mut state.entries, key, now);
        drop(state);
        drop(swept);
        value
    }

    /// `Set(key, value, AbsoluteExpirationRelativeToNow = ttl)`.
    pub(crate) fn set(&self, key: &str, value: V, ttl: Duration) {
        let now = Instant::now();
        let mut state = self.state.lock();
        let swept = Self::sweep_due(&mut state, now);
        self.store(&mut state.entries, key, value, ttl, now);
        drop(state);
        drop(swept);
    }

    /// `Clear()`.
    pub(crate) fn clear(&self) {
        self.state.lock().entries.clear();
    }

    /// The value under `key` while it is fresh at `now`; an expired one is removed.
    fn fresh(entries: &mut HashMap<String, Entry<V>>, key: &str, now: Instant) -> Option<V> {
        let entry = entries.get_mut(key)?;
        if entry.expires <= now {
            entries.remove(key);
            return None;
        }
        entry.last_access = now;
        Some(entry.value.clone())
    }

    /// Adds the entry, or, at capacity, drops it and the least recently used.
    fn store(
        &self,
        entries: &mut HashMap<String, Entry<V>>,
        key: &str,
        value: V,
        ttl: Duration,
        now: Instant,
    ) {
        if !entries.contains_key(key) && entries.len() >= self.size_limit {
            entries.retain(|_, entry| entry.expires > now);
            if entries.len() >= self.size_limit {
                // Over capacity: this entry is dropped and the least recently used go.
                let keep = self.size_limit * 95 / 100;
                let mut by_age: Vec<(String, Instant)> = entries
                    .iter()
                    .map(|(key, entry)| (key.clone(), entry.last_access))
                    .collect();
                by_age.sort_by_key(|(_, at)| *at);
                let excess = entries.len().saturating_sub(keep);
                for (old, _) in by_age.into_iter().take(excess) {
                    entries.remove(&old);
                }
                return;
            }
        }
        entries.insert(
            key.to_string(),
            Entry {
                value,
                expires: now + ttl,
                last_access: now,
            },
        );
    }

    /// Takes every expired entry out once [`SWEEP_EVERY`] has passed since the last sweep. The
    /// caller drops what comes back after it lets go of the lock.
    fn sweep_due(state: &mut State<V>, now: Instant) -> Vec<Entry<V>> {
        if now.saturating_duration_since(state.last_sweep) < SWEEP_EVERY {
            return Vec::new();
        }
        state.last_sweep = now;
        state
            .entries
            .extract_if(|_, entry| entry.expires <= now)
            .map(|(_, entry)| entry)
            .collect()
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.state.lock().entries.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn an_entry_expires_and_a_full_cache_drops_the_newcomer_and_compacts() {
        let cache = MemoryCache::new(20);
        cache.set("a", 1, Duration::from_secs(10));
        assert_eq!(cache.get("a"), Some(1));
        tokio::time::advance(Duration::from_secs(11)).await;
        assert_eq!(cache.get("a"), None);

        for n in 0..20 {
            cache.set(&n.to_string(), n, Duration::from_secs(60));
            tokio::time::advance(Duration::from_millis(1)).await;
        }
        cache.set("new", 99, Duration::from_secs(60));
        assert_eq!(cache.get("new"), None);
        // Down to 95%: the oldest one went.
        assert_eq!(cache.get("0"), None);
        assert_eq!(cache.get("1"), Some(1));
        cache.set("new", 99, Duration::from_secs(60));
        assert_eq!(cache.get("new"), Some(99));

        cache.clear();
        assert_eq!(cache.get("1"), None);
    }

    #[tokio::test(start_paused = true)]
    async fn expired_entries_nobody_reads_leave_at_the_next_call_after_the_sweep_interval() {
        let cache = MemoryCache::new(20);
        for key in ["a", "b", "c"] {
            cache.set(key, 1, Duration::from_secs(60));
        }
        tokio::time::advance(Duration::from_secs(11 * 60)).await;
        assert_eq!(cache.get("other"), None);
        assert_eq!(cache.len(), 0);
    }
}
