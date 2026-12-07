//! Test kit for the placement gate: `TestGate`, `ScriptedChecker`, `ManualProbeSleeper`, and
//! `leaked_unlocked`.
//!
//! `TestGate::new` and `TestGate::with_settings` return `Guarded<TestGate>` so every violation
//! recorded during a test fails the test when the guard drops, and any violation recorded after
//! the test returns aborts the process straight to stderr.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test gate harness channels and wake seams"
)]

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use octo_core::settings::{AppSettings, SettingsStore};
use octo_gate_ticket::{Guarded, ViolationGuard, ViolationLog};
use parking_lot::Mutex;
use tokio::sync::{Notify, oneshot};
use tokio_util::sync::CancellationToken;

use super::check::{CheckVerdict, GateOptions, PlacementGate, TargetChecker};
use super::gated_fs::{HandleTracker, RootDir, Target};
use super::locks::{GateKey, GateParts, LockOnly, Locks, Unlocked};
use super::probe::ProbeSleeper;
use super::spawner::RootSpawner;
use crate::services::common::MusicFolder;

/// Scripted behavior for one target in [`ScriptedChecker`].
#[derive(Debug, Clone)]
pub enum ScriptedVerdict {
    Pass,
    NoGuard,
    Wait { line: String, ask_proof: bool },
}

/// Handle to pause and resume a single check call inside [`ScriptedChecker`].
pub struct CheckHold {
    entered_rx: Mutex<Option<oneshot::Receiver<()>>>,
    release_tx: Mutex<Option<oneshot::Sender<()>>>,
}

impl CheckHold {
    /// Waits until `check_target` has entered the held check.
    pub async fn wait_entered(&self) {
        let rx = self.entered_rx.lock().take();
        if let Some(rx) = rx {
            let _ = rx.await;
        }
    }

    /// Releases the held check so it returns its scripted verdict.
    pub fn release(&self) {
        if let Some(tx) = self.release_tx.lock().take() {
            let _ = tx.send(());
        }
    }
}

struct PendingHold {
    entered_tx: oneshot::Sender<()>,
    release_rx: oneshot::Receiver<()>,
}

struct TargetScript {
    root: PathBuf,
    verdict: ScriptedVerdict,
    panic_once: bool,
    holds: VecDeque<PendingHold>,
    checks: usize,
    proof_asks: usize,
}

/// Deterministic [`TargetChecker`] for gate tests.
pub struct ScriptedChecker {
    targets: [Mutex<TargetScript>; 2],
}

impl ScriptedChecker {
    pub fn new(music_root: PathBuf, pool_root: PathBuf) -> Self {
        Self {
            targets: [
                Mutex::new(TargetScript {
                    root: music_root,
                    verdict: ScriptedVerdict::Pass,
                    panic_once: false,
                    holds: VecDeque::new(),
                    checks: 0,
                    proof_asks: 0,
                }),
                Mutex::new(TargetScript {
                    root: pool_root,
                    verdict: ScriptedVerdict::Pass,
                    panic_once: false,
                    holds: VecDeque::new(),
                    checks: 0,
                    proof_asks: 0,
                }),
            ],
        }
    }

    pub fn set_pass(&self, target: Target) {
        self.targets[target.index()].lock().verdict = ScriptedVerdict::Pass;
    }

    pub fn set_no_guard(&self, target: Target) {
        self.targets[target.index()].lock().verdict = ScriptedVerdict::NoGuard;
    }

    pub fn set_wait(&self, target: Target, line: impl Into<String>, ask_proof: bool) {
        self.targets[target.index()].lock().verdict = ScriptedVerdict::Wait {
            line: line.into(),
            ask_proof,
        };
    }

    pub fn set_panic_once(&self, target: Target) {
        self.targets[target.index()].lock().panic_once = true;
    }

    pub fn move_root(&self, target: Target, new_root: PathBuf) {
        self.targets[target.index()].lock().root = new_root;
    }

    /// Arms a one-shot barrier that pauses the next `check_target` call for `target`.
    pub fn hold_next(&self, target: Target) -> CheckHold {
        #[allow(
            clippy::disallowed_methods,
            reason = "test barrier channel inside gate test_kit"
        )]
        let (entered_tx, entered_rx) = oneshot::channel();
        #[allow(
            clippy::disallowed_methods,
            reason = "test barrier channel inside gate test_kit"
        )]
        let (release_tx, release_rx) = oneshot::channel();
        self.targets[target.index()].lock().holds.push_back(PendingHold {
            entered_tx,
            release_rx,
        });
        CheckHold {
            entered_rx: Mutex::new(Some(entered_rx)),
            release_tx: Mutex::new(Some(release_tx)),
        }
    }

    pub fn checks_for(&self, target: Target) -> usize {
        self.targets[target.index()].lock().checks
    }

    pub fn proof_asks_for(&self, target: Target) -> usize {
        self.targets[target.index()].lock().proof_asks
    }
}

#[async_trait]
impl TargetChecker for ScriptedChecker {
    fn root_path(&self, target: Target) -> PathBuf {
        self.targets[target.index()].lock().root.clone()
    }

    async fn check_target(
        &self,
        target: Target,
        root: &Path,
        tracker: Option<Arc<HandleTracker>>,
    ) -> CheckVerdict {
        let (hold, should_panic) = {
            let mut slot = self.targets[target.index()].lock();
            slot.checks += 1;
            let panic_now = std::mem::take(&mut slot.panic_once);
            let hold = slot.holds.pop_front();
            (hold, panic_now)
        };

        if let Some(h) = hold {
            let _ = h.entered_tx.send(());
            let _ = h.release_rx.await;
        }

        if should_panic {
            panic!("scripted check panic for {target}");
        }

        let verdict = self.targets[target.index()].lock().verdict.clone();
        match verdict {
            ScriptedVerdict::Pass => {
                let dir = match tracker {
                    Some(t) => RootDir::open_tracked(root, t),
                    None => RootDir::open(root),
                };
                match dir {
                    Ok(d) => CheckVerdict::Pass {
                        root: root.to_path_buf(),
                        root_dir: Arc::new(d),
                        ensure_top_dirs: Vec::new(),
                    },
                    Err(err) => CheckVerdict::Wait {
                        root: root.to_path_buf(),
                        line: format!("root open failed: {err}"),
                        ask_proof: false,
                    },
                }
            }
            ScriptedVerdict::NoGuard => {
                let dir = match tracker {
                    Some(t) => RootDir::open_tracked(root, t),
                    None => RootDir::open(root),
                };
                match dir {
                    Ok(d) => CheckVerdict::NoGuard {
                        root: root.to_path_buf(),
                        root_dir: Arc::new(d),
                    },
                    Err(err) => CheckVerdict::Wait {
                        root: root.to_path_buf(),
                        line: format!("root open failed: {err}"),
                        ask_proof: false,
                    },
                }
            }
            ScriptedVerdict::Wait { line, ask_proof } => CheckVerdict::Wait {
                root: root.to_path_buf(),
                line,
                ask_proof,
            },
        }
    }

    fn request_proof_pass(&self, target: Target) {
        self.targets[target.index()].lock().proof_asks += 1;
    }
}

/// Deterministic [`ProbeSleeper`] that holds every probe sleep until a test releases it.
pub struct ManualProbeSleeper {
    recorded: Mutex<Vec<(Target, Duration)>>,
    waiters: Mutex<VecDeque<(Target, Duration, oneshot::Sender<()>)>>,
    arrived: Notify,
    released: [AtomicUsize; 2],
}

impl Default for ManualProbeSleeper {
    fn default() -> Self {
        Self::new()
    }
}

impl ManualProbeSleeper {
    pub fn new() -> Self {
        Self {
            recorded: Mutex::new(Vec::new()),
            waiters: Mutex::new(VecDeque::new()),
            arrived: Notify::new(),
            released: [AtomicUsize::new(0), AtomicUsize::new(0)],
        }
    }

    /// Waits until at least one probe loop has entered `sleep` and returns its requested duration.
    pub async fn wait_next_sleep(&self) -> Duration {
        loop {
            {
                let mut waiters = self.waiters.lock();
                waiters.retain(|(_, _, tx)| !tx.is_closed());
                if let Some((_, dur, _)) = waiters.back() {
                    return *dur;
                }
            }
            self.arrived.notified().await;
        }
    }

    /// Waits until `target`'s probe loop has entered `sleep` and returns its requested duration.
    pub async fn wait_next_sleep_for(&self, target: Target) -> Duration {
        loop {
            {
                let mut waiters = self.waiters.lock();
                waiters.retain(|(_, _, tx)| !tx.is_closed());
                if let Some((_, dur, _)) = waiters.iter().rev().find(|(t, _, _)| *t == target) {
                    return *dur;
                }
            }
            self.arrived.notified().await;
        }
    }

    /// Releases the oldest sleeping probe call across any target.
    pub fn release_one(&self) -> bool {
        loop {
            let next = self.waiters.lock().pop_front();
            let Some((target, _, tx)) = next else {
                return false;
            };
            if tx.send(()).is_ok() {
                self.released[target.index()].fetch_add(1, Ordering::AcqRel);
                return true;
            }
        }
    }

    /// Releases the oldest sleeping probe call for `target`.
    pub fn release_one_for(&self, target: Target) -> bool {
        loop {
            let next = {
                let mut waiters = self.waiters.lock();
                waiters
                    .iter()
                    .position(|(t, _, _)| *t == target)
                    .map(|pos| waiters.remove(pos).expect("position in bounds"))
            };
            let Some((_, _, tx)) = next else {
                return false;
            };
            if tx.send(()).is_ok() {
                self.released[target.index()].fetch_add(1, Ordering::AcqRel);
                return true;
            }
        }
    }

    #[allow(dead_code)]
    pub fn released_count(&self) -> usize {
        self.released[0].load(Ordering::Acquire) + self.released[1].load(Ordering::Acquire)
    }

    pub fn released_count_for(&self, target: Target) -> usize {
        self.released[target.index()].load(Ordering::Acquire)
    }

    #[allow(dead_code)]
    pub fn recorded_sleeps(&self) -> Vec<Duration> {
        self.recorded.lock().iter().map(|(_, dur)| *dur).collect()
    }
}

#[async_trait]
impl ProbeSleeper for ManualProbeSleeper {
    async fn sleep(&self, target: Target, dur: Duration) {
        let (tx, rx) = oneshot::channel();
        {
            self.recorded.lock().push((target, dur));
            self.waiters.lock().push_back((target, dur, tx));
        }
        self.arrived.notify_waiters();
        let _ = rx.await;
    }
}

/// Complete test harness around [`PlacementGate`], [`Locks`], [`RootSpawner`], and
/// [`ScriptedChecker`], paired with a [`ViolationLog`] checked by [`Guarded`].
pub struct TestGate {
    pub settings: Arc<SettingsStore>,
    pub music_folder: MusicFolder,
    pub locks: Locks,
    pub spawner: RootSpawner,
    pub app_token: CancellationToken,
    pub checker: Arc<ScriptedChecker>,
    pub sleeper: Option<Arc<ManualProbeSleeper>>,
    pub gate: Arc<PlacementGate>,
    pub tracker: Arc<HandleTracker>,
    pub violations: ViolationLog,
}

impl TestGate {
    /// Builds a test gate over `music_root` and `pool_root` with default settings and real time.
    pub fn new(music_root: impl AsRef<Path>, pool_root: impl AsRef<Path>) -> Guarded<Self> {
        Self::with_settings(music_root, pool_root, AppSettings::default(), None)
    }

    /// Builds a test gate with custom settings and an optional [`ManualProbeSleeper`].
    pub fn with_settings(
        music_root: impl AsRef<Path>,
        pool_root: impl AsRef<Path>,
        settings: AppSettings,
        sleeper: Option<Arc<ManualProbeSleeper>>,
    ) -> Guarded<Self> {
        let store = SettingsStore::for_tests(settings);
        store.set_raw(
            "Library:DownloadPath",
            Some(&music_root.as_ref().to_string_lossy()),
        );
        let settings = Arc::new(store);
        let music_folder = MusicFolder::new(&settings);
        let locks = Locks::new();
        let app_token = CancellationToken::new();
        let (violations, guard) = ViolationGuard::pair();
        let spawner = RootSpawner::with_violations(locks.clone(), app_token.clone(), violations.clone());
        let checker = Arc::new(ScriptedChecker::new(
            music_root.as_ref().to_path_buf(),
            pool_root.as_ref().to_path_buf(),
        ));
        let tracker = Arc::new(HandleTracker::new());

        let gate = PlacementGate::with_options(
            Arc::clone(&settings),
            music_folder.clone(),
            locks.clone(),
            spawner.clone(),
            app_token.clone(),
            GateOptions {
                checker: Some(Arc::clone(&checker) as Arc<dyn TargetChecker>),
                sleeper: sleeper.clone().map(|s| s as Arc<dyn ProbeSleeper>),
                file_ops: None,
                handle_tracker: Some(Arc::clone(&tracker)),
                violations: Some(violations.clone()),
            },
        );

        let harness = Self {
            settings,
            music_folder,
            locks,
            spawner,
            app_token,
            checker,
            sleeper,
            gate,
            tracker,
            violations,
        };
        Guarded::new(harness, guard)
    }

    pub fn parts(&self) -> GateParts {
        GateParts::new(Arc::clone(&self.gate), self.locks.clone(), self.spawner.clone())
    }

    /// Mints an `Unlocked` capability bound to this harness's locks.
    pub fn mint_unlocked(&self) -> Unlocked {
        Self::mint_unlocked_with(self.locks.clone())
    }

    /// Mints an `Unlocked` capability bound to arbitrary `Locks` (for focused lock tests).
    pub fn mint_unlocked_with(locks: Locks) -> Unlocked {
        #[expect(clippy::disallowed_methods, reason = "reviewed test_kit Unlocked constructor")]
        Unlocked::new(locks, GateKey::new())
    }

    /// Mints a `LockOnly` capability bound to this harness's locks.
    pub fn mint_lock_only(&self) -> LockOnly {
        #[expect(clippy::disallowed_methods, reason = "reviewed test_kit LockOnly constructor")]
        LockOnly::new(self.locks.clone(), GateKey::new())
    }

    /// Records a gate invariant violation into this harness's `ViolationLog`.
    pub fn record_violation(&self, message: impl Into<String>) {
        self.violations.record(message);
    }

    /// Waits until `target`'s probe loop exits cleanly (no tickets, clocks, or leftovers).
    pub async fn wait_loop_idle(&self, target: Target) {
        for _ in 0..200 {
            if !self.gate.is_probe_looping(target) {
                return;
            }
            tokio::task::yield_now().await;
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert!(
            !self.gate.is_probe_looping(target),
            "probe loop for {target} did not become idle"
        );
    }
}

/// Mints an `Unlocked` capability bound to `locks` (free-function helper for integration tests).
#[allow(dead_code)]
pub fn mint_unlocked(locks: Locks) -> Unlocked {
    TestGate::mint_unlocked_with(locks)
}

/// Returns a leaked `&'static mut Unlocked` backed by fresh locks for legacy unit tests that call
/// a gate-taking function without threading a harness.
pub fn leaked_unlocked() -> &'static mut Unlocked {
    #[expect(
        clippy::disallowed_methods,
        reason = "reviewed test_kit leaked Unlocked helper"
    )]
    let u = Unlocked::new(Locks::new(), GateKey::new());
    Box::leak(Box::new(u))
}
