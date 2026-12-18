//! Bounded per-path backoff and parent circuit breaker for inline staging-folder sweeps.
//!
//! Remote FUSE mounts (for example, `rclone mount` over pCloud) can report POSIX `EIO` (`os error 5`)
//! when removing one stubborn stale folder whose remote side is still non-empty while the local
//! directory cache lists it as empty. `gated_fs` treats `EIO` as a lost-disk signal and advances
//! `lease_epoch`; without per-path backoff, every future download aborts inside its inline sweep
//! before touching any source.
//!
//! Recording the failing entry here and converting its rooted lost-disk error to
//! `GatedFsError::Stale(target)` lets `outer_loop` re-verify the mount via `point_one`:
//! - If the root is truly unmounted, `point_one` catches it immediately and closes/parks the gate.
//! - If the root is healthy, `point_one` mints a fresh pass, the retry skips the backed-off stale
//!   entry, remaining clean entries are swept, and the download succeeds on the first attempt.
//! - If a parent staging directory hits repeated storage errors (or would evict a live backoff
//!   entry at `cap`), the parent directory itself is paused for `ttl` so retries always terminate
//!   in bounded iterations and never livelock.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tracing::{debug, warn};

use crate::services::gate::{GatedFsError, OsErrno};

pub(super) const DEFAULT_SWEEP_BACKOFF_TTL: Duration = Duration::from_secs(60 * 60);
pub(super) const DEFAULT_SWEEP_BACKOFF_CAP: usize = 512;
pub(super) const DEFAULT_PARENT_PAUSE_THRESHOLD: usize = 16;
const DEFAULT_PARENT_CAP: usize = 64;

#[derive(Default)]
struct BackoffState {
    entries: HashMap<String, (Instant, String)>,
    paused_parents: HashMap<String, Instant>,
}

pub(super) struct SweepBackoff {
    ttl: Duration,
    cap: usize,
    parent_threshold: usize,
    now: Arc<dyn Fn() -> Instant + Send + Sync>,
    state: Mutex<BackoffState>,
}

impl SweepBackoff {
    pub(super) fn new() -> Self {
        Self {
            ttl: DEFAULT_SWEEP_BACKOFF_TTL,
            cap: DEFAULT_SWEEP_BACKOFF_CAP,
            parent_threshold: DEFAULT_PARENT_PAUSE_THRESHOLD,
            now: Arc::new(Instant::now),
            state: Mutex::new(BackoffState::default()),
        }
    }

    #[cfg(test)]
    pub(super) fn with_config(
        ttl: Duration,
        cap: usize,
        parent_threshold: usize,
        now: Arc<dyn Fn() -> Instant + Send + Sync>,
    ) -> Self {
        Self {
            ttl,
            cap,
            parent_threshold: parent_threshold.max(1),
            now,
            state: Mutex::new(BackoffState::default()),
        }
    }

    pub(super) fn normalize_key(path: &str) -> String {
        let replaced = path.replace('\\', "/");
        #[cfg(windows)]
        let unc_prefix = replaced.starts_with("//");
        #[cfg(not(windows))]
        let unc_prefix = false;

        let mut collapsed = String::with_capacity(replaced.len());
        let mut prev_slash = false;
        for ch in replaced.chars() {
            if ch == '/' {
                if !prev_slash {
                    collapsed.push('/');
                    prev_slash = true;
                }
            } else {
                collapsed.push(ch);
                prev_slash = false;
            }
        }
        if unc_prefix && collapsed.starts_with('/') {
            collapsed.insert(0, '/');
        }
        let trimmed = if collapsed == "/" || (unc_prefix && collapsed == "//") {
            collapsed
        } else {
            collapsed.trim_end_matches('/').to_string()
        };
        #[cfg(windows)]
        {
            trimmed.to_lowercase()
        }
        #[cfg(not(windows))]
        {
            trimmed
        }
    }

    pub(super) fn is_parent_backed_off(&self, parent: &str) -> bool {
        let now = (self.now)();
        let key = Self::normalize_key(parent);
        let mut state = self.state.lock();
        let Some(&paused_at) = state.paused_parents.get(&key) else {
            return false;
        };
        if now.saturating_duration_since(paused_at) >= self.ttl {
            state.paused_parents.remove(&key);
            return false;
        }
        true
    }

    pub(super) fn is_backed_off(&self, path: &str) -> bool {
        let now = (self.now)();
        let key = Self::normalize_key(path);
        let mut state = self.state.lock();
        let Some(&(recorded_at, _)) = state.entries.get(&key) else {
            return false;
        };
        if now.saturating_duration_since(recorded_at) >= self.ttl {
            state.entries.remove(&key);
            return false;
        }
        true
    }

    pub(super) fn record_for_parent(&self, parent: &str, path: &str) -> bool {
        if self.cap == 0 || self.ttl.is_zero() {
            return false;
        }
        let now = (self.now)();
        let key = Self::normalize_key(path);
        let parent_key = Self::normalize_key(parent);
        let mut state = self.state.lock();
        state
            .entries
            .retain(|_, (recorded_at, _)| now.saturating_duration_since(*recorded_at) < self.ttl);
        state
            .paused_parents
            .retain(|_, paused_at| now.saturating_duration_since(*paused_at) < self.ttl);

        state.entries.insert(key.clone(), (now, parent_key.clone()));

        let mut evicted_live = false;
        while state.entries.len() > self.cap {
            let oldest = state
                .entries
                .iter()
                .filter(|(k, _)| *k != &key)
                .min_by(|(k1, (t1, _)), (k2, (t2, _))| t1.cmp(t2).then_with(|| k1.cmp(k2)))
                .map(|(k, _)| k.clone());
            match oldest {
                Some(evict) => {
                    state.entries.remove(&evict);
                    evicted_live = true;
                }
                None => break,
            }
        }

        let parent_hits = state.entries.values().filter(|(_, p)| *p == parent_key).count();
        let should_pause_parent = !parent_key.is_empty()
            && (parent_hits >= self.parent_threshold || evicted_live)
            && !state.paused_parents.contains_key(&parent_key);
        if should_pause_parent {
            state.paused_parents.insert(parent_key.clone(), now);
            while state.paused_parents.len() > DEFAULT_PARENT_CAP {
                let oldest = state
                    .paused_parents
                    .iter()
                    .filter(|(k, _)| *k != &parent_key)
                    .min_by(|(k1, t1), (k2, t2)| t1.cmp(t2).then_with(|| k1.cmp(k2)))
                    .map(|(k, _)| k.clone());
                match oldest {
                    Some(evict) => {
                        state.paused_parents.remove(&evict);
                    }
                    None => break,
                }
            }
            warn!(
                "Pausing stale sweep of {parent} for {}m after repeated storage errors ({parent_hits} entries)",
                self.ttl.as_secs() / 60
            );
        }
        true
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.state.lock().entries.len()
    }

    /// Classifies an error hit while inspecting or removing a single stale staging entry.
    ///
    /// - `NotFound`: ignore (`Ok(())`), entry is already gone and is never backed off.
    /// - `Stale` / `NeedsGate`: propagate immediately without adding to backoff.
    /// - Lost-disk error (`RootFileError::is_lost_disk()` or unrooted lost-disk errno):
    ///   record backoff (and pause `parent` once repeated failures or cap eviction occur),
    ///   log `warn!`, and when `has_pass` is true and backoff was recorded return
    ///   `Err(GatedFsError::Stale(target))` so `outer_loop` re-checks the mount with `point_one`.
    /// - Any other non-gate error (`ENOTEMPTY`, `EACCES`, `EBUSY`, etc.): record backoff,
    ///   log `debug!`, and continue (`Ok(())`) so sibling stale entries are still swept.
    pub(super) fn handle_entry_error(
        &self,
        parent: &str,
        path: &str,
        what: &str,
        has_pass: bool,
        err: GatedFsError,
    ) -> Result<(), GatedFsError> {
        if err.is_not_found() {
            return Ok(());
        }
        if err.is_stale() || err.is_needs_gate() {
            return Err(err);
        }
        let lost_disk_target = err
            .as_root_file()
            .filter(|root_err| root_err.is_lost_disk())
            .map(|root_err| root_err.target);
        let unrooted_lost_disk = matches!(
            &err,
            GatedFsError::UnrootedIo { source, .. } if OsErrno::from_io_error(source).is_lost_disk()
        );
        if lost_disk_target.is_some() || unrooted_lost_disk {
            let recorded = self.record_for_parent(parent, path);
            warn!(
                "Skipping stale {what} {path} for {}m after storage error: {err}",
                self.ttl.as_secs() / 60
            );
            return match (has_pass, recorded, lost_disk_target) {
                (true, true, Some(target)) => Err(GatedFsError::Stale(target)),
                _ => Ok(()),
            };
        }
        let _ = self.record_for_parent(parent, path);
        debug!("Skipping stale {what} {path} after error: {err}");
        Ok(())
    }
}

#[cfg(test)]
#[path = "sweep_backoff_tests.rs"]
mod tests;
