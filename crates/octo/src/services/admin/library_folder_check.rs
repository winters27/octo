//! The music folder's writable answer, kept so the status checklist reads it without writing a
//! probe file into the folder on every poll.

use std::path::Path;
use std::sync::Arc;

use chrono::{DateTime, TimeDelta, Utc};
use octo_core::common::Clock;
use parking_lot::Mutex;

use super::directory_browser::{is_writable, is_writable_gated};
use crate::services::gate::{PlacementGate, Unlocked};

/// How a folder is asked whether Octo can write to it.
pub type FolderProbe = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// How long a kept answer stands for its folder, in minutes.
pub const RECHECK_EVERY_MINUTES: i64 = 10;

/// The last answer: the folder asked, what it said, and when.
struct FolderFacts {
    path: String,
    writable: bool,
    probed_at: DateTime<Utc>,
}

/// Whether Octo can write to the music folder, asked at most once every
/// [`RECHECK_EVERY_MINUTES`] per folder, again when the folder changes, whenever a caller forces
/// it, and after [`LibraryFolderCheck::forget`].
pub struct LibraryFolderCheck {
    facts: Mutex<Option<FolderFacts>>,
    clock: Clock,
    probe: Option<FolderProbe>,
}

impl Default for LibraryFolderCheck {
    fn default() -> Self {
        Self::new()
    }
}

impl LibraryFolderCheck {
    /// The check over the system clock. Its probe says no for an empty path or no folder, and
    /// otherwise writes and deletes a probe file in the folder: through the placement gate in
    /// [`check_gated`](Self::check_gated), which is the only way to write inside a gated root such
    /// as the music folder, and directly in [`check`](Self::check), which only folders outside
    /// every gated root can pass.
    pub fn new() -> Self {
        LibraryFolderCheck {
            facts: Mutex::new(None),
            clock: Clock::system(),
            probe: None,
        }
    }

    /// The same check reading the time from `clock`.
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    /// The same check asking folders through `probe`.
    pub fn with_probe(mut self, probe: impl Fn(&str) -> bool + Send + Sync + 'static) -> Self {
        self.probe = Some(Arc::new(probe));
        self
    }

    /// Whether Octo can write to the folder at `path`: the kept answer while it is for this folder
    /// and younger than [`RECHECK_EVERY_MINUTES`], else (or when `force`) a fresh one, which is
    /// kept. One caller asks at a time. The fresh answer writes directly, so a folder inside a
    /// gated root reads as not writable here; callers that hold an [`Unlocked`] ask
    /// [`check_gated`](Self::check_gated).
    pub fn check(&self, path: &str, force: bool) -> bool {
        let now = self.clock.now();
        let mut facts = self.facts.lock();
        if let Some(kept) = Self::kept_answer(facts.as_ref(), path, force, now) {
            return kept;
        }
        let writable = match &self.probe {
            Some(probe) => probe(path),
            None => Self::is_folder(path) && is_writable(path),
        };
        *facts = Some(FolderFacts {
            path: path.to_string(),
            writable,
            probed_at: now,
        });
        writable
    }

    /// [`check`](Self::check) for the music folder: a fresh answer writes its probe file through
    /// the placement gate, so a healthy library folder reads as writable. Two callers may ask at
    /// once; the gate keeps their probes apart.
    pub async fn check_gated(
        &self,
        unlocked: &mut Unlocked,
        gate: &Arc<PlacementGate>,
        path: &str,
        force: bool,
    ) -> bool {
        if let Some(kept) = Self::kept_answer(self.facts.lock().as_ref(), path, force, self.clock.now()) {
            return kept;
        }
        let writable = match &self.probe {
            Some(probe) => probe(path),
            None => Self::is_folder(path) && is_writable_gated(unlocked, gate, path).await,
        };
        *self.facts.lock() = Some(FolderFacts {
            path: path.to_string(),
            writable,
            probed_at: self.clock.now(),
        });
        writable
    }

    fn kept_answer(facts: Option<&FolderFacts>, path: &str, force: bool, now: DateTime<Utc>) -> Option<bool> {
        facts
            .filter(|kept| {
                !force
                    && kept.path == path
                    && now - kept.probed_at < TimeDelta::minutes(RECHECK_EVERY_MINUTES)
            })
            .map(|kept| kept.writable)
    }

    fn is_folder(path: &str) -> bool {
        !path.is_empty() && Path::new(path).is_dir()
    }

    /// Drops the kept answer, so the next check asks the folder again.
    pub fn forget(&self) {
        *self.facts.lock() = None;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use chrono::TimeZone;

    use super::*;

    /// A check over a clock the test moves, and a probe that counts its asks and says yes.
    fn counted() -> (LibraryFolderCheck, Arc<AtomicUsize>, Arc<Mutex<DateTime<Utc>>>) {
        let asked = Arc::new(AtomicUsize::new(0));
        let now = Arc::new(Mutex::new(Utc.with_ymd_and_hms(2026, 12, 1, 12, 0, 0).unwrap()));
        let (counter, clock) = (asked.clone(), now.clone());
        let check = LibraryFolderCheck::new()
            .with_clock(Clock::new(move || *clock.lock()))
            .with_probe(move |_| {
                counter.fetch_add(1, Ordering::SeqCst);
                true
            });
        (check, asked, now)
    }

    /// A kept answer stands ten minutes for its folder; another folder, a forced read and a
    /// forgotten answer each ask again.
    // Fails without the change because there is no kept answer (the module does not exist).
    #[test]
    fn a_kept_answer_stands_ten_minutes_for_its_folder() {
        let (check, asked, now) = counted();
        let asks = || asked.load(Ordering::SeqCst);
        assert!(check.check("/music", false));
        assert_eq!(asks(), 1, "the first read asks");
        assert!(check.check("/music", false));
        assert_eq!(asks(), 1, "a read right after keeps the answer");
        *now.lock() += TimeDelta::minutes(9);
        check.check("/music", false);
        assert_eq!(asks(), 1, "nine minutes on, still kept");
        *now.lock() += TimeDelta::minutes(1);
        check.check("/music", false);
        assert_eq!(asks(), 2, "ten minutes on, asked again");
        check.check("/other", false);
        assert_eq!(asks(), 3, "another folder is asked");
        check.check("/other", true);
        assert_eq!(asks(), 4, "a forced read asks");
        check.forget();
        check.check("/other", false);
        assert_eq!(asks(), 5, "a forgotten answer is asked again");
    }

    /// The real probe says yes for a folder Octo can write to and leaves nothing in it, and no for
    /// a missing folder and an empty path.
    // Fails without the change because the module does not exist.
    #[test]
    fn the_real_probe_writes_to_a_folder_and_finds_no_folder_unwritable() {
        let folder = tempfile::tempdir().expect("a temp dir");
        let path = folder.path().to_string_lossy().into_owned();
        let check = LibraryFolderCheck::new();
        assert!(check.check(&path, true));
        assert_eq!(
            std::fs::read_dir(folder.path()).expect("listed").count(),
            0,
            "the probe leaves nothing behind"
        );
        let missing = folder.path().join("missing").to_string_lossy().into_owned();
        assert!(!check.check(&missing, true));
        assert!(!check.check("", true));
    }
}
