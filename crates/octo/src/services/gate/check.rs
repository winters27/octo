//! The placement gate's core state, single-flight check driver, play budget, and held clocks.
//!
//! `PlacementGate` owns one state slot per [`Target`] (`MusicRoot` and `Pool`), runs every check
//! single-flight on a gate-spawned task so dropping a caller future never cancels a check others
//! await, keeps `check_within` and `PendingCheck` private to `services::gate`, and enforces that
//! every external check entry takes `&mut Unlocked`.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use async_trait::async_trait;
use futures::stream::{FuturesUnordered, StreamExt};
use octo_core::settings::SettingsStore;
use octo_gate_ticket::{Beside, RootSignal, TicketCell, ViolationLog};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
#[allow(
    clippy::disallowed_types,
    reason = "gate internal probe wake notifications and single-flight check answer watch"
)]
use tokio::sync::{Notify, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::gated_fs::{
    FileOps, GatePass, HandleTracker, PassSet, RealFileOps, RootDir, Roots, Target, ViolationSink,
    WriteHooks, normalize_lexical, set_live_roots,
};
use super::kept_files::{FileKeeper, KeeperSlot, KeptOps};
use super::locks::{GateKey, Locks, Park, Unlocked, WakeTicket};
#[cfg(test)]
use super::probe::{AsyncHook, EdgeHook};
use super::probe::{ProbeSleeper, ProbeStep, RealProbeSleeper, compute_probe_sleep, run_probe_loop};
use super::spawner::{HeldTasks, RootSpawner};
use crate::services::common::MusicFolder;
use crate::services::common::base_download_service::OperationCanceled;
use crate::services::family::members_place;

/// Fixed-order set of targets (`MusicRoot`, then `Pool`) that a piece of work may write.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TargetSet {
    music_root: bool,
    pool: bool,
}

impl TargetSet {
    pub const fn empty() -> Self {
        Self {
            music_root: false,
            pool: false,
        }
    }

    pub const fn single(target: Target) -> Self {
        match target {
            Target::MusicRoot => Self::music_root(),
            Target::Pool => Self::pool(),
        }
    }

    pub const fn music_root() -> Self {
        Self {
            music_root: true,
            pool: false,
        }
    }

    pub const fn pool() -> Self {
        Self {
            music_root: false,
            pool: true,
        }
    }

    pub const fn both() -> Self {
        Self {
            music_root: true,
            pool: true,
        }
    }

    /// Computes the download target set for a set of destination places. Every download stages
    /// inside `<music>/.octo-incoming`, so `MusicRoot` is always present; `Pool` is added when
    /// any destination targets a member's pool library.
    pub const fn for_places(has_shared: bool, has_member: bool) -> Self {
        let _ = has_shared;
        Self {
            music_root: true,
            pool: has_member,
        }
    }

    pub fn insert(&mut self, target: Target) -> bool {
        let slot = match target {
            Target::MusicRoot => &mut self.music_root,
            Target::Pool => &mut self.pool,
        };
        let was = *slot;
        *slot = true;
        !was
    }

    pub const fn contains(self, target: Target) -> bool {
        match target {
            Target::MusicRoot => self.music_root,
            Target::Pool => self.pool,
        }
    }

    pub const fn is_empty(self) -> bool {
        !self.music_root && !self.pool
    }

    pub const fn len(self) -> usize {
        (self.music_root as usize) + (self.pool as usize)
    }

    /// Iterates targets in fixed order: `MusicRoot`, then `Pool`.
    pub fn iter(self) -> impl Iterator<Item = Target> {
        let mut items = [None, None];
        let mut idx = 0;
        if self.music_root {
            items[idx] = Some(Target::MusicRoot);
            idx += 1;
        }
        if self.pool {
            items[idx] = Some(Target::Pool);
        }
        items.into_iter().flatten()
    }
}

impl FromIterator<Target> for TargetSet {
    fn from_iter<I: IntoIterator<Item = Target>>(iter: I) -> Self {
        let mut set = Self::empty();
        for target in iter {
            set.insert(target);
        }
        set
    }
}

/// Last known state of a target, starting at `Unknown` until the first check returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LastAnswer {
    Unknown,
    Pass,
    NoGuard,
    Wait { line: String },
}

impl LastAnswer {
    pub fn is_open(&self) -> bool {
        matches!(self, Self::Pass | Self::NoGuard)
    }

    pub fn is_closed(&self) -> bool {
        !self.is_open()
    }

    pub fn wait_line(&self, target: Target) -> String {
        match self {
            Self::Wait { line } if !line.is_empty() => line.clone(),
            _ => default_wait_line(target),
        }
    }
}

fn default_wait_line(target: Target) -> String {
    match target {
        Target::MusicRoot => "The music folder is not available right now.".to_string(),
        Target::Pool => "The family library folder is not available right now.".to_string(),
    }
}

/// Refusal answer from a check or answer read, carrying the wake ticket that will release when
/// the failing target opens again.
#[derive(Debug)]
pub struct WaitAnswer {
    pub target: Target,
    pub line: String,
    pub ticket: WakeTicket,
}

/// Answer of an unbudgeted single-target check.
#[derive(Debug)]
pub enum CheckAnswer {
    Pass(GatePass),
    NoGuard(GatePass),
    Wait(WaitAnswer),
}

/// Answer of a budgeted check (private to `services::gate`).
#[allow(dead_code)]
#[derive(Debug)]
pub(in crate::services::gate) enum BudgetAnswer {
    Pass(GatePass),
    NoGuard(GatePass),
    Wait(WaitAnswer),
    Slow(PendingCheck),
}

/// Why a gate check or wait ended early without a target verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckAbort {
    Cancelled,
    TakenBack,
}

/// Typed cancellation error returned when a gate wait ends due to shutdown or run cancellation.
///
/// Wraps [`OperationCanceled`] as its source so error-chain cancellation checks match it cleanly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("The operation was canceled while waiting for the folder gate.")]
pub struct GateCancelled {
    #[source]
    source: OperationCanceled,
}

impl Default for GateCancelled {
    fn default() -> Self {
        Self::new()
    }
}

impl GateCancelled {
    pub const fn new() -> Self {
        Self {
            source: OperationCanceled,
        }
    }
}

/// Reports whether `error` is or wraps a [`GateCancelled`].
pub fn is_gate_cancelled(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.is::<GateCancelled>())
}

/// Cancellation and take-back signals passed into gate waits and outer loops.
#[derive(Clone, Default)]
pub struct GateCancel {
    pub run: Option<CancellationToken>,
    pub wait_stop: Option<CancellationToken>,
    pub walk_stop: Option<CancellationToken>,
    /// Fires `true` ONLY when no asker remains on the run; produces `TakenBack`, never `Cancelled`.
    pub taken_back: Option<RootSignal<bool>>,
}

impl GateCancel {
    pub fn none() -> Self {
        Self::default()
    }

    pub fn with_run(mut self, token: CancellationToken) -> Self {
        self.run = Some(token);
        self
    }

    pub fn with_wait_stop(mut self, token: CancellationToken) -> Self {
        self.wait_stop = Some(token);
        self
    }

    pub fn with_walk_stop(mut self, token: CancellationToken) -> Self {
        self.walk_stop = Some(token);
        self
    }

    pub fn with_taken_back(mut self, signal: RootSignal<bool>) -> Self {
        self.taken_back = Some(signal);
        self
    }

    pub fn is_cancelled(&self, app_token: &CancellationToken) -> bool {
        app_token.is_cancelled()
            || self.run.as_ref().is_some_and(CancellationToken::is_cancelled)
            || self
                .wait_stop
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
            || self
                .walk_stop
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
    }

    pub fn is_taken_back(&self) -> bool {
        self.taken_back.as_ref().is_some_and(|sig| *sig.borrow())
    }

    /// Waits until either a cancellation token fires or the last asker takes the run back, using a
    /// [`Beside`] borrow split from `&mut Unlocked`.
    pub(in crate::services::gate) async fn wait_abort(
        &self,
        app_token: &CancellationToken,
        beside: &Beside<'_>,
    ) -> CheckAbort {
        if self.is_cancelled(app_token) {
            return CheckAbort::Cancelled;
        }
        if self.is_taken_back() {
            return CheckAbort::TakenBack;
        }

        let run_fut = async {
            match &self.run {
                Some(tok) => tok.cancelled().await,
                None => std::future::pending().await,
            }
        };
        let wait_fut = async {
            match &self.wait_stop {
                Some(tok) => tok.cancelled().await,
                None => std::future::pending().await,
            }
        };
        let walk_fut = async {
            match &self.walk_stop {
                Some(tok) => tok.cancelled().await,
                None => std::future::pending().await,
            }
        };
        let taken_fut = async {
            match &self.taken_back {
                Some(sig) => match sig.wait_for_beside(beside, |taken| *taken).await {
                    Ok(_) => {}
                    Err(_) => std::future::pending().await,
                },
                None => std::future::pending().await,
            }
        };

        tokio::select! {
            biased;
            () = app_token.cancelled() => CheckAbort::Cancelled,
            () = run_fut => CheckAbort::Cancelled,
            () = wait_fut => CheckAbort::Cancelled,
            () = walk_fut => CheckAbort::Cancelled,
            () = taken_fut => CheckAbort::TakenBack,
        }
    }

    /// Waits until any cancellation token fires (used by [`PlayWait::answer`], which runs after
    /// `play_check` returns without holding `&mut Unlocked`).
    pub(in crate::services::gate) async fn wait_tokens(&self, app_token: &CancellationToken) -> CheckAbort {
        if self.is_cancelled(app_token) {
            return CheckAbort::Cancelled;
        }
        if self.is_taken_back() {
            return CheckAbort::TakenBack;
        }

        let run_fut = async {
            match &self.run {
                Some(tok) => tok.cancelled().await,
                None => std::future::pending().await,
            }
        };
        let wait_fut = async {
            match &self.wait_stop {
                Some(tok) => tok.cancelled().await,
                None => std::future::pending().await,
            }
        };
        let walk_fut = async {
            match &self.walk_stop {
                Some(tok) => tok.cancelled().await,
                None => std::future::pending().await,
            }
        };

        tokio::select! {
            biased;
            () = app_token.cancelled() => CheckAbort::Cancelled,
            () = run_fut => CheckAbort::Cancelled,
            () = wait_fut => CheckAbort::Cancelled,
            () = walk_fut => CheckAbort::Cancelled,
        }
    }
}

/// Public answer for the play path's budgeted gate check.
pub enum PlayAnswer {
    Pass,
    Wait { target: Target, line: String },
    NotYet(PlayWait),
}

impl fmt::Debug for PlayAnswer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pass => f.write_str("PlayAnswer::Pass"),
            Self::Wait { target, line } => f
                .debug_struct("PlayAnswer::Wait")
                .field("target", target)
                .field("line", line)
                .finish(),
            Self::NotYet(_) => f.write_str("PlayAnswer::NotYet(..)"),
        }
    }
}

/// Final answer resolved from [`PlayWait::answer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlayResolved {
    Pass,
    Wait { target: Target, line: String },
    Cancelled,
}

/// Handle returned by [`PlacementGate::play_check`] when one or more targets outlive
/// `PlacementCheckMs`. Keeps `PendingCheck` private to `services::gate`.
pub struct PlayWait {
    pending: Vec<PendingCheck>,
}

impl PlayWait {
    /// Awaits every slow target concurrently, returning `Wait` as soon as the first target fails
    /// or `Pass` once every target passes.
    pub async fn answer(self, cancel: &GateCancel) -> PlayResolved {
        let mut futs: FuturesUnordered<_> = self
            .pending
            .into_iter()
            .map(|pending| {
                let cancel = cancel.clone();
                async move { pending.answer_tokens(&cancel).await }
            })
            .collect();

        while let Some(res) = futs.next().await {
            match res {
                Ok(CheckAnswer::Pass(_) | CheckAnswer::NoGuard(_)) => {}
                Ok(CheckAnswer::Wait(wait)) => {
                    return PlayResolved::Wait {
                        target: wait.target,
                        line: wait.line,
                    };
                }
                Err(CheckAbort::Cancelled | CheckAbort::TakenBack) => {
                    return PlayResolved::Cancelled;
                }
            }
        }
        PlayResolved::Pass
    }
}

/// Answer of [`PlacementGate::read_answers`]: zero checks, zero I/O.
#[derive(Debug)]
pub enum ReadAnswers {
    Open,
    Closed(WaitAnswer),
}

/// Non-`Clone` proof that point 1 ran and passed for the download's target set.
#[derive(Debug)]
pub struct PointOnePass {
    passes: PassSet,
}

impl PointOnePass {
    pub(in crate::services::gate) fn new(passes: PassSet) -> Self {
        Self { passes }
    }

    pub fn passes(&self) -> &PassSet {
        &self.passes
    }

    pub fn into_passes(self) -> PassSet {
        self.passes
    }
}

/// Outcome of [`PlacementGate::point_one`].
#[derive(Debug)]
pub enum PointOneOutcome {
    Pass(PointOnePass),
    Closed(WaitAnswer),
    Cancelled,
    TakenBack,
}

/// Outcome of [`PlacementGate::judge_error`].
#[derive(Debug)]
pub enum JudgeOutcome {
    /// Every target passed its fresh check; handle the error normally without re-running.
    Pass(anyhow::Error),
    /// At least one target answered `Wait`; park on the answer's ticket.
    GateClosed(WaitAnswer),
    Cancelled,
    TakenBack,
}

/// Outcome of [`PlacementGate::judge_error_with_passes`], carrying the fresh [`PassSet`] on pass
/// so callers that continue running can reuse it without another `point_one` check.
#[derive(Debug)]
pub enum JudgeWithPasses {
    Pass(anyhow::Error, PassSet),
    GateClosed(WaitAnswer),
    Cancelled,
    TakenBack,
}

/// Outcome returned by a [`TargetChecker`] implementation for one target check.
#[derive(Debug)]
pub enum CheckVerdict {
    Pass {
        root: PathBuf,
        root_dir: Arc<RootDir>,
        ensure_top_dirs: Vec<PathBuf>,
    },
    NoGuard {
        root: PathBuf,
        root_dir: Arc<RootDir>,
    },
    Wait {
        root: PathBuf,
        line: String,
        ask_proof: bool,
    },
}

/// Pluggable backend for reading a target's current root path and proving whether the real disk
/// is mounted there.
#[async_trait]
pub trait TargetChecker: Send + Sync {
    /// Reads the target's active root path right now (never a restart-pending setting).
    fn root_path(&self, target: Target) -> PathBuf;

    /// Runs one fresh check of `target` at `root`, opening a [`RootDir`] handle first so every
    /// proof read runs relative to that handle.
    async fn check_target(
        &self,
        target: Target,
        root: &Path,
        tracker: Option<Arc<HandleTracker>>,
    ) -> CheckVerdict;

    /// Requests one coalesced proof pass on the first failure after a pass (no-op by default).
    fn request_proof_pass(&self, _target: Target) {}
}

/// Diagnostic summary of one music-root check execution.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CheckReport {
    /// True when the check answered `Wait` because the seam watchdog or slot refusal tripped.
    pub from_watchdog: bool,
    /// True when the seam breaker was already open and zero filesystem stats ran.
    pub breaker_open: bool,
    /// Number of witness or sample `stat` calls issued during this check.
    pub stats_made: usize,
}

/// Real proof backend for `Target::MusicRoot`, implemented by `OwnLibraryService`.
#[async_trait]
pub trait MusicRootChecker: Send + Sync {
    fn root_path(&self) -> PathBuf;

    async fn check_music_root(
        &self,
        root: &Path,
        tracker: Option<Arc<HandleTracker>>,
    ) -> (CheckVerdict, CheckReport);

    fn request_proof_pass(&self);
}

/// Real proof backend for `Target::Pool`, implemented by `FamilyPool`.
#[async_trait]
pub trait PoolChecker: Send + Sync {
    fn root_path(&self) -> PathBuf;

    async fn check_pool(&self, root: &Path, tracker: Option<Arc<HandleTracker>>) -> CheckVerdict;
}

/// Default checker delegating to attached `MusicRootChecker` and `PoolChecker` backends when
/// present, falling back to basic directory-open verification before services attach. The backends
/// own the gate this checker belongs to, so they are held weakly: neither keeps the other alive.
pub struct DefaultTargetChecker {
    settings: Arc<SettingsStore>,
    music_folder: MusicFolder,
    music_root: RwLock<Option<Weak<dyn MusicRootChecker>>>,
    pool: RwLock<Option<Weak<dyn PoolChecker>>>,
    last_music_report: Mutex<Option<CheckReport>>,
}

impl DefaultTargetChecker {
    pub fn new(settings: Arc<SettingsStore>, music_folder: MusicFolder) -> Self {
        Self {
            settings,
            music_folder,
            music_root: RwLock::new(None),
            pool: RwLock::new(None),
            last_music_report: Mutex::new(None),
        }
    }

    pub fn set_music_root(&self, checker: &Arc<dyn MusicRootChecker>) {
        *self.music_root.write() = Some(Arc::downgrade(checker));
    }

    pub fn set_pool(&self, checker: &Arc<dyn PoolChecker>) {
        *self.pool.write() = Some(Arc::downgrade(checker));
    }

    fn music_root(&self) -> Option<Arc<dyn MusicRootChecker>> {
        self.music_root.read().as_ref().and_then(Weak::upgrade)
    }

    fn pool(&self) -> Option<Arc<dyn PoolChecker>> {
        self.pool.read().as_ref().and_then(Weak::upgrade)
    }

    pub fn last_music_report(&self) -> Option<CheckReport> {
        *self.last_music_report.lock()
    }
}

#[async_trait]
impl TargetChecker for DefaultTargetChecker {
    fn root_path(&self, target: Target) -> PathBuf {
        match target {
            Target::MusicRoot => self
                .music_root()
                .map_or_else(|| self.music_folder.current(), |c| c.root_path()),
            Target::Pool => self.pool().map_or_else(
                || PathBuf::from(members_place::resolve(&self.settings, &self.music_folder)),
                |c| c.root_path(),
            ),
        }
    }

    async fn check_target(
        &self,
        target: Target,
        root: &Path,
        tracker: Option<Arc<HandleTracker>>,
    ) -> CheckVerdict {
        match target {
            Target::MusicRoot => {
                if let Some(backend) = self.music_root() {
                    let (verdict, report) = backend.check_music_root(root, tracker).await;
                    *self.last_music_report.lock() = Some(report);
                    return verdict;
                }
            }
            Target::Pool => {
                if let Some(backend) = self.pool() {
                    return backend.check_pool(root, tracker).await;
                }
            }
        }

        let root_buf = root.to_path_buf();
        let own_library_on = self.settings.current().own_library.enabled;
        let open_res = tokio::task::spawn_blocking(move || match tracker {
            Some(t) => RootDir::open_tracked(&root_buf, t),
            None => RootDir::open(&root_buf),
        })
        .await;

        let root_dir = match open_res {
            Ok(Ok(dir)) => Arc::new(dir),
            Ok(Err(err)) => {
                return CheckVerdict::Wait {
                    root: root.to_path_buf(),
                    line: format!("{} ({err})", default_wait_line(target)),
                    ask_proof: true,
                };
            }
            Err(_) => {
                return CheckVerdict::Wait {
                    root: root.to_path_buf(),
                    line: default_wait_line(target),
                    ask_proof: false,
                };
            }
        };

        match target {
            Target::MusicRoot if !own_library_on => CheckVerdict::NoGuard {
                root: root.to_path_buf(),
                root_dir,
            },
            Target::MusicRoot => CheckVerdict::Pass {
                root: root.to_path_buf(),
                root_dir,
                ensure_top_dirs: vec![PathBuf::from(".octo-incoming")],
            },
            Target::Pool => CheckVerdict::Pass {
                root: root.to_path_buf(),
                root_dir,
                ensure_top_dirs: Vec::new(),
            },
        }
    }

    fn request_proof_pass(&self, target: Target) {
        if target == Target::MusicRoot
            && let Some(backend) = self.music_root()
        {
            backend.request_proof_pass();
        }
    }
}

#[derive(Clone)]
enum FlightOutcome {
    Pass {
        root: PathBuf,
        root_dir: Arc<RootDir>,
        issued_epoch: u64,
    },
    NoGuard {
        root: PathBuf,
        root_dir: Arc<RootDir>,
        issued_epoch: u64,
    },
    Wait {
        line: String,
    },
}

struct InFlight {
    id: u64,
    io_started: bool,
    #[allow(
        clippy::disallowed_types,
        reason = "gate internal single-flight check answer watch"
    )]
    rx: watch::Receiver<Option<FlightOutcome>>,
}

struct QueuedFlight {
    id: u64,
    tx: watch::Sender<Option<FlightOutcome>>,
    #[allow(
        clippy::disallowed_types,
        reason = "gate internal single-flight check answer watch"
    )]
    rx: watch::Receiver<Option<FlightOutcome>>,
}

struct TargetCore {
    last_answer: LastAnswer,
    last_root: Option<PathBuf>,
    closed_since: Option<Instant>,
    closed_total: Duration,
    backoff_ms: u64,
    next_ticket_id: u64,
    tickets: HashMap<u64, Arc<TicketCell>>,
    pending_release: Vec<Arc<TicketCell>>,
    held_clocks: usize,
    leftovers: Vec<PathBuf>,
    looping: bool,
    edge_pending: bool,
    active_flight: Option<InFlight>,
    queued_flight: Option<QueuedFlight>,
    next_flight_id: u64,
    loop_starts: u64,
    releases_total: u64,
    tickets_registered_total: u64,
    proof_asks_total: u64,
}

impl TargetCore {
    fn new(start_backoff_ms: u64) -> Self {
        Self {
            last_answer: LastAnswer::Unknown,
            last_root: None,
            closed_since: None,
            closed_total: Duration::ZERO,
            backoff_ms: start_backoff_ms.max(1),
            next_ticket_id: 1,
            tickets: HashMap::new(),
            pending_release: Vec::new(),
            held_clocks: 0,
            leftovers: Vec::new(),
            looping: false,
            edge_pending: false,
            active_flight: None,
            queued_flight: None,
            next_flight_id: 1,
            loop_starts: 0,
            releases_total: 0,
            tickets_registered_total: 0,
            proof_asks_total: 0,
        }
    }
}

struct TargetSlot {
    core: Mutex<TargetCore>,
    lease_epoch: Arc<AtomicU64>,
    generation: watch::Sender<u64>,
    #[allow(clippy::disallowed_types, reason = "gate probe loop internal wake signal")]
    wake_loop: Arc<Notify>,
    #[allow(
        clippy::disallowed_types,
        reason = "gate probe loop internal watch-event signal"
    )]
    watch_notify: Arc<Notify>,
}

impl TargetSlot {
    fn new(start_backoff_ms: u64) -> Self {
        #[allow(
            clippy::disallowed_methods,
            reason = "gate internal generation watch and probe notifications"
        )]
        let (generation, _rx) = watch::channel(0u64);
        #[allow(
            clippy::disallowed_types,
            clippy::disallowed_methods,
            reason = "gate internal probe wake notification"
        )]
        let wake_loop = Arc::new(Notify::new());
        #[allow(
            clippy::disallowed_types,
            clippy::disallowed_methods,
            reason = "gate internal probe watch-event notification"
        )]
        let watch_notify = Arc::new(Notify::new());
        Self {
            core: Mutex::new(TargetCore::new(start_backoff_ms)),
            lease_epoch: Arc::new(AtomicU64::new(1)),
            generation,
            wake_loop,
            watch_notify,
        }
    }
}

/// Handle to an in-flight single-flight check that outlived a caller's budget (private to
/// `services::gate`).
pub(in crate::services::gate) struct PendingCheck {
    gate: Arc<PlacementGate>,
    target: Target,
    #[allow(
        clippy::disallowed_types,
        reason = "gate internal single-flight check answer watch"
    )]
    rx: watch::Receiver<Option<FlightOutcome>>,
}

impl fmt::Debug for PendingCheck {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingCheck")
            .field("target", &self.target)
            .finish()
    }
}

impl PendingCheck {
    /// Awaits the in-flight check's real answer, respecting `cancel`.
    pub(in crate::services::gate) async fn answer(
        self,
        unlocked: &mut Unlocked,
        cancel: &GateCancel,
    ) -> Result<CheckAnswer, CheckAbort> {
        let (_, beside) = unlocked.beside();
        self.answer_beside(&beside, cancel).await
    }

    async fn answer_beside(
        mut self,
        beside: &Beside<'_>,
        cancel: &GateCancel,
    ) -> Result<CheckAnswer, CheckAbort> {
        let app_token = self.gate.app_token.clone();
        loop {
            if cancel.is_cancelled(&app_token) {
                return Err(CheckAbort::Cancelled);
            }
            if cancel.is_taken_back() {
                return Err(CheckAbort::TakenBack);
            }
            if let Some(outcome) = self.rx.borrow_and_update().clone() {
                return Ok(self.gate.materialize_outcome(self.target, outcome));
            }
            #[allow(
                clippy::disallowed_methods,
                reason = "gate internal single-flight check answer watch"
            )]
            let changed = self.rx.changed();
            tokio::select! {
                biased;
                abort = cancel.wait_abort(&app_token, beside) => return Err(abort),
                res = changed => {
                    if res.is_err() {
                        // Flight sender dropped without an answer (unexpected); treat as Wait.
                        return Ok(CheckAnswer::Wait(self.gate.wait_answer_with_ticket(
                            self.target,
                            default_wait_line(self.target),
                        )));
                    }
                }
            }
        }
    }

    async fn answer_tokens(mut self, cancel: &GateCancel) -> Result<CheckAnswer, CheckAbort> {
        let app_token = self.gate.app_token.clone();
        loop {
            if cancel.is_cancelled(&app_token) {
                return Err(CheckAbort::Cancelled);
            }
            if cancel.is_taken_back() {
                return Err(CheckAbort::TakenBack);
            }
            if let Some(outcome) = self.rx.borrow_and_update().clone() {
                return Ok(self.gate.materialize_outcome(self.target, outcome));
            }
            #[allow(
                clippy::disallowed_methods,
                reason = "gate internal single-flight check answer watch"
            )]
            let changed = self.rx.changed();
            tokio::select! {
                biased;
                abort = cancel.wait_tokens(&app_token) => return Err(abort),
                res = changed => {
                    if res.is_err() {
                        // Flight sender dropped without an answer (unexpected); treat as Wait.
                        return Ok(CheckAnswer::Wait(self.gate.wait_answer_with_ticket(
                            self.target,
                            default_wait_line(self.target),
                        )));
                    }
                }
            }
        }
    }
}

/// Ending of [`GateDeadline::wait`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeadlineEnd {
    Expired,
    Cancelled,
    TakenBack,
}

/// Held deadline guard that extends a wait window by the exact monotonic time a target spent
/// closed, while keeping that target's probe loop running at `GateProbeCapMs` until dropped.
pub struct GateDeadline {
    gate: Arc<PlacementGate>,
    target: Target,
    started_at: Instant,
    base_duration: Duration,
    closed_at_start: Duration,
}

impl fmt::Debug for GateDeadline {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GateDeadline")
            .field("target", &self.target)
            .field("base_duration", &self.base_duration)
            .finish()
    }
}

impl Drop for GateDeadline {
    fn drop(&mut self) {
        self.gate.deregister_held_clock(self.target);
    }
}

impl GateDeadline {
    /// Current effective deadline instant (`started_at + base_duration + gained_closed_time`).
    pub fn effective_deadline(&self) -> Instant {
        let gained = self
            .gate
            .closed_total_now(self.target)
            .saturating_sub(self.closed_at_start);
        self.started_at + self.base_duration + gained
    }

    /// Time remaining until [`Self::effective_deadline`] right now.
    pub fn remaining(&self) -> Duration {
        self.effective_deadline()
            .saturating_duration_since(Instant::now())
    }

    /// True only when the target is not known to be waiting and the extended deadline has elapsed.
    pub fn is_expired(&self) -> bool {
        !matches!(self.gate.last_answer(self.target), LastAnswer::Wait { .. })
            && Instant::now() >= self.effective_deadline()
    }

    /// Waits until the deadline expires (extending across any outages and awaiting the target
    /// free if it is closed at expiry), or until `cancel` fires.
    pub async fn wait(&self, unlocked: &mut Unlocked, cancel: &GateCancel) -> DeadlineEnd {
        let app_token = self.gate.app_token.clone();
        loop {
            if cancel.is_cancelled(&app_token) {
                return DeadlineEnd::Cancelled;
            }
            if cancel.is_taken_back() {
                return DeadlineEnd::TakenBack;
            }
            let until = self.effective_deadline();
            if Instant::now() >= until {
                if matches!(self.gate.last_answer(self.target), LastAnswer::Wait { .. }) {
                    match self
                        .gate
                        .await_free(unlocked, TargetSet::single(self.target), cancel)
                        .await
                    {
                        Ok(_) => continue,
                        Err(CheckAbort::Cancelled) => return DeadlineEnd::Cancelled,
                        Err(CheckAbort::TakenBack) => return DeadlineEnd::TakenBack,
                    }
                }
                return DeadlineEnd::Expired;
            }
            let (_, beside) = unlocked.beside();
            tokio::select! {
                biased;
                abort = cancel.wait_abort(&app_token, &beside) => {
                    return match abort {
                        CheckAbort::Cancelled => DeadlineEnd::Cancelled,
                        CheckAbort::TakenBack => DeadlineEnd::TakenBack,
                    };
                }
                () = tokio::time::sleep_until(until) => {}
            }
        }
    }
}

/// The server's placement gate guarding every write under `MusicRoot` and `Pool`.
pub struct PlacementGate {
    settings: Arc<SettingsStore>,
    music_folder: MusicFolder,
    locks: Locks,
    spawner: RootSpawner,
    held_tasks: HeldTasks,
    app_token: CancellationToken,
    targets: [TargetSlot; 2],
    default_checker: Arc<DefaultTargetChecker>,
    checker: RwLock<Arc<dyn TargetChecker>>,
    sleeper: Arc<dyn ProbeSleeper>,
    file_ops: Arc<dyn FileOps>,
    keeper: KeeperSlot,
    handle_tracker: Option<Arc<HandleTracker>>,
    violations: Option<ViolationLog>,
    write_hooks: RwLock<Option<Arc<WriteHooks>>>,
    #[cfg(test)]
    before_loop_end_hook: Mutex<Option<AsyncHook>>,
    #[cfg(test)]
    before_release_hook: Mutex<Option<EdgeHook>>,
}

impl fmt::Debug for PlacementGate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PlacementGate")
            .field("music_root", &self.last_answer(Target::MusicRoot))
            .field("pool", &self.last_answer(Target::Pool))
            .finish()
    }
}

/// Optional test seams for constructing a [`PlacementGate`].
#[derive(Default)]
pub struct GateOptions {
    pub checker: Option<Arc<dyn TargetChecker>>,
    pub sleeper: Option<Arc<dyn ProbeSleeper>>,
    pub file_ops: Option<Arc<dyn FileOps>>,
    pub handle_tracker: Option<Arc<HandleTracker>>,
    pub violations: Option<ViolationLog>,
}

impl PlacementGate {
    /// Builds the production placement gate over `settings`, `music_folder`, `locks`, `spawner`,
    /// and `app_token`.
    pub fn new(
        settings: Arc<SettingsStore>,
        music_folder: MusicFolder,
        locks: Locks,
        spawner: RootSpawner,
        app_token: CancellationToken,
    ) -> Arc<Self> {
        Self::with_options(
            settings,
            music_folder,
            locks,
            spawner,
            app_token,
            GateOptions::default(),
        )
    }

    /// Builds a placement gate with custom checker, sleeper, file-ops, handle tracker, or test
    /// violation log.
    pub fn with_options(
        settings: Arc<SettingsStore>,
        music_folder: MusicFolder,
        locks: Locks,
        spawner: RootSpawner,
        app_token: CancellationToken,
        options: GateOptions,
    ) -> Arc<Self> {
        let start_ms = settings.current().gate.gate_probe_start().as_millis() as u64;
        let default_checker = Arc::new(DefaultTargetChecker::new(
            Arc::clone(&settings),
            music_folder.clone(),
        ));
        let checker: Arc<dyn TargetChecker> = options
            .checker
            .unwrap_or_else(|| Arc::clone(&default_checker) as Arc<dyn TargetChecker>);
        let sleeper: Arc<dyn ProbeSleeper> = options.sleeper.unwrap_or_else(|| Arc::new(RealProbeSleeper));
        let keeper = KeeperSlot::default();
        let file_ops: Arc<dyn FileOps> = Arc::new(KeptOps::new(
            options.file_ops.unwrap_or_else(|| Arc::new(RealFileOps)),
            keeper.clone(),
        ));
        let held_tasks = HeldTasks::new(spawner.clone());

        let music = checker.root_path(Target::MusicRoot);
        let pool = checker.root_path(Target::Pool);
        let initial_roots = Roots::new(&music, Some(pool.as_path()));
        set_live_roots(initial_roots);

        Arc::new(Self {
            settings,
            music_folder,
            locks,
            spawner,
            held_tasks,
            app_token,
            targets: [TargetSlot::new(start_ms), TargetSlot::new(start_ms)],
            default_checker,
            checker: RwLock::new(checker),
            sleeper,
            file_ops,
            keeper,
            handle_tracker: options.handle_tracker,
            violations: options.violations,
            write_hooks: RwLock::new(None),
            #[cfg(test)]
            before_loop_end_hook: Mutex::new(None),
            #[cfg(test)]
            before_release_hook: Mutex::new(None),
        })
    }

    /// Who says which songs Octo leaves alone, whichever worker asks. Once only.
    pub fn set_file_keeper(&self, keeper: Arc<dyn FileKeeper>) {
        self.keeper.set(keeper);
    }

    /// What answers [`Self::keeps_file`], for a service that holds no gate.
    pub fn keeper(&self) -> KeeperSlot {
        self.keeper.clone()
    }

    /// Why Octo leaves the song at `path` as it is, or None when it may change it.
    pub fn keeps_file(&self, path: &std::path::Path) -> Option<&'static str> {
        self.keeper.keeps(path)
    }

    /// Sets where music writes through this gate's passes report, and the tag funnel's setup.
    pub fn set_write_hooks(&self, hooks: WriteHooks) {
        *self.write_hooks.write() = Some(Arc::new(hooks));
    }

    pub(in crate::services::gate) fn write_hooks(&self) -> Option<Arc<WriteHooks>> {
        self.write_hooks.read().clone()
    }

    /// Replaces the target checker (used by tests installing a scripted checker).
    pub fn set_checker(&self, checker: Arc<dyn TargetChecker>) {
        let music = checker.root_path(Target::MusicRoot);
        let pool = checker.root_path(Target::Pool);
        let roots = Roots::new(&music, Some(pool.as_path()));
        *self.checker.write() = checker;
        set_live_roots(roots);
    }

    /// Attaches the real `MusicRoot` checker backend onto the default checker without replacing
    /// any custom checker installed via `GateOptions` or `set_checker`.
    pub fn attach_music_root_checker(&self, checker: Arc<dyn MusicRootChecker>) {
        self.default_checker.set_music_root(&checker);
        set_live_roots(self.live_roots());
    }

    /// Attaches the real `Pool` checker backend onto the default checker without replacing any
    /// custom checker installed via `GateOptions` or `set_checker`.
    pub fn attach_pool_checker(&self, checker: Arc<dyn PoolChecker>) {
        self.default_checker.set_pool(&checker);
        set_live_roots(self.live_roots());
    }

    /// Returns the diagnostic report from the most recent default music-root check.
    pub fn last_music_check_report(&self) -> Option<CheckReport> {
        self.default_checker.last_music_report()
    }

    pub fn locks(&self) -> &Locks {
        &self.locks
    }

    pub fn spawner(&self) -> &RootSpawner {
        &self.spawner
    }

    pub fn held_tasks(&self) -> &HeldTasks {
        &self.held_tasks
    }

    pub fn app_token(&self) -> &CancellationToken {
        &self.app_token
    }

    pub fn music_folder(&self) -> &MusicFolder {
        &self.music_folder
    }

    pub(in crate::services::gate) fn sleeper(&self) -> &Arc<dyn ProbeSleeper> {
        &self.sleeper
    }

    pub(in crate::services::gate) fn violation_log(&self) -> Option<&ViolationLog> {
        self.violations.as_ref()
    }

    pub(in crate::services::gate) fn violation_sink(&self) -> Option<ViolationSink> {
        self.violations.as_ref().map(|log| {
            let log = log.clone();
            Arc::new(move |msg: String| log.record(msg)) as ViolationSink
        })
    }

    pub(in crate::services::gate) fn record_violation(&self, msg: impl Into<String>) {
        let text = msg.into();
        if let Some(log) = &self.violations {
            log.record(text);
        } else {
            tracing::error!("gate invariant violation: {text}");
        }
    }

    fn slot(&self, target: Target) -> &TargetSlot {
        &self.targets[target.index()]
    }

    /// Reads the current active root path for `target` from the checker.
    pub fn root_path(&self, target: Target) -> PathBuf {
        let raw = self.checker.read().root_path(target);
        normalize_lexical(&raw).path
    }

    /// Resolves which target, if any, contains `path` using the checker's live root paths.
    pub fn root_of(&self, path: impl AsRef<Path>) -> Option<Target> {
        let roots = self.live_roots();
        roots.target_of(path.as_ref())
    }

    pub(in crate::services::gate) fn live_roots(&self) -> Roots {
        let checker = self.checker.read();
        let music = checker.root_path(Target::MusicRoot);
        let pool = checker.root_path(Target::Pool);
        Roots::new(&music, Some(pool.as_path()))
    }

    /// Returns the last recorded answer for `target` without performing any check or I/O.
    pub fn last_answer(&self, target: Target) -> LastAnswer {
        self.slot(target).core.lock().last_answer.clone()
    }

    /// Returns the current `lease_epoch` of `target`.
    pub fn lease_epoch(&self, target: Target) -> u64 {
        self.slot(target).lease_epoch.load(Ordering::Acquire)
    }

    /// Returns the current generation counter of `target`.
    pub fn generation(&self, target: Target) -> u64 {
        *self.slot(target).generation.borrow()
    }

    /// Returns the total monotonic duration `target` has spent closed so far, including any
    /// currently active outage.
    pub fn closed_total_now(&self, target: Target) -> Duration {
        let core = self.slot(target).core.lock();
        let live = core.closed_since.map_or(Duration::ZERO, |since| {
            Instant::now().saturating_duration_since(since)
        });
        core.closed_total + live
    }

    /// Returns how long `target` has been continuously closed in the current outage, or
    /// `Duration::ZERO` when `target` is currently open.
    pub fn current_outage(&self, target: Target) -> Duration {
        self.slot(target)
            .core
            .lock()
            .closed_since
            .map_or(Duration::ZERO, |since| {
                Instant::now().saturating_duration_since(since)
            })
    }

    /// Number of live probe tickets currently registered for `target`.
    pub fn parked(&self, target: Target) -> usize {
        self.slot(target).core.lock().tickets.len()
    }

    /// Notifies `target`'s probe loop of a filesystem watch event so it probes immediately without
    /// waiting for backoff.
    pub fn watch_event(&self, target: Target) {
        self.slot(target).watch_notify.notify_one();
    }

    /// Notifies every target's probe loop that the library write gate became free so queued
    /// leftover folders can be retried.
    pub fn notify_write_gate_free(&self) {
        for target in Target::ALL {
            self.slot(target).wake_loop.notify_one();
        }
    }

    /// Queues empty folders left behind by a cut-off move so `target`'s probe loop removes them
    /// once the root opens and locks are free. Performs no check and no file I/O.
    pub fn leftover(self: &Arc<Self>, target: Target, folders: Vec<PathBuf>) {
        if folders.is_empty() {
            return;
        }
        let slot = self.slot(target);
        let start_loop = {
            let mut core = slot.core.lock();
            core.leftovers.extend(folders);
            if !core.looping {
                core.looping = true;
                core.loop_starts += 1;
                true
            } else {
                false
            }
        };
        if start_loop {
            self.spawn_probe_loop(target);
        } else {
            slot.wake_loop.notify_one();
        }
    }

    /// Starts the probe loop for every target in `targets` if not already running (called at
    /// startup before loaded parked records register).
    pub fn ensure_probe_loops_started(self: &Arc<Self>, targets: TargetSet) {
        for target in targets.iter() {
            let slot = self.slot(target);
            let start_loop = {
                let mut core = slot.core.lock();
                if !core.looping {
                    core.looping = true;
                    core.loop_starts += 1;
                    true
                } else {
                    false
                }
            };
            if start_loop {
                self.spawn_probe_loop(target);
            }
        }
    }

    /// Triggered by the library service when a trust-lowering event occurs (breaker opened, store closed,
    /// library switched on, unproven pass): starts an immediate unbudgeted check so only a real
    /// failure moves `lease_epoch`.
    pub fn trust_lowered(self: &Arc<Self>, target: Target) {
        let _rx = self.start_or_join_flight(target);
    }

    /// Registers a held deadline for `target`, keeping its probe loop active at `GateProbeCapMs`
    /// while the guard lives and extending the window by the exact closed duration.
    pub fn deadline(self: &Arc<Self>, target: Target, duration: Duration) -> GateDeadline {
        let slot = self.slot(target);
        let (closed_at_start, start_loop) = {
            let mut core = slot.core.lock();
            core.held_clocks += 1;
            let live = core.closed_since.map_or(Duration::ZERO, |since| {
                Instant::now().saturating_duration_since(since)
            });
            let closed = core.closed_total + live;
            let start = if !core.looping {
                core.looping = true;
                core.loop_starts += 1;
                true
            } else {
                false
            };
            (closed, start)
        };
        if start_loop {
            self.spawn_probe_loop(target);
        } else {
            slot.wake_loop.notify_one();
        }
        GateDeadline {
            gate: Arc::clone(self),
            target,
            started_at: Instant::now(),
            base_duration: duration,
            closed_at_start,
        }
    }

    fn deregister_held_clock(&self, target: Target) {
        let slot = self.slot(target);
        let mut core = slot.core.lock();
        core.held_clocks = core.held_clocks.saturating_sub(1);
        drop(core);
        slot.wake_loop.notify_one();
    }

    /// Reads the last known answers for `targets` with zero checks and zero I/O. Returns a
    /// [`WaitAnswer`] with a registered ticket for the first target reading `Wait` or `Unknown`.
    pub fn read_answers(self: &Arc<Self>, targets: TargetSet) -> ReadAnswers {
        for target in targets.iter() {
            let last = self.last_answer(target);
            if last.is_closed() {
                let line = last.wait_line(target);
                return ReadAnswers::Closed(self.wait_answer_with_ticket(target, line));
            }
        }
        ReadAnswers::Open
    }

    /// Unbudgeted single-flight fresh check of one target, requiring `&mut Unlocked`.
    pub async fn check_now(
        self: &Arc<Self>,
        unlocked: &mut Unlocked,
        target: Target,
        cancel: &GateCancel,
    ) -> Result<CheckAnswer, CheckAbort> {
        let pending = PendingCheck {
            gate: Arc::clone(self),
            target,
            rx: self.start_or_join_flight(target),
        };
        pending.answer(unlocked, cancel).await
    }

    /// Budgeted single-flight check of one target, private to `services::gate`.
    ///
    /// A budget timeout returns `BudgetAnswer::Slow(PendingCheck)` without mutating shared target
    /// state, `lease_epoch`, `closed_total`, or proof-pass requests.
    #[allow(dead_code)]
    pub(in crate::services::gate) async fn check_within(
        self: &Arc<Self>,
        unlocked: &mut Unlocked,
        target: Target,
        budget: Duration,
        cancel: &GateCancel,
    ) -> Result<BudgetAnswer, CheckAbort> {
        let mut rx = self.start_or_join_flight(target);
        let app_token = self.app_token.clone();

        if cancel.is_cancelled(&app_token) {
            return Err(CheckAbort::Cancelled);
        }
        if cancel.is_taken_back() {
            return Err(CheckAbort::TakenBack);
        }
        if let Some(outcome) = rx.borrow_and_update().clone() {
            return Ok(self.materialize_budget_outcome(target, outcome));
        }

        let sleep = tokio::time::sleep(budget);
        tokio::pin!(sleep);
        let (_, beside) = unlocked.beside();

        loop {
            #[allow(
                clippy::disallowed_methods,
                reason = "gate internal single-flight check answer watch"
            )]
            let changed = rx.changed();
            tokio::select! {
                biased;
                abort = cancel.wait_abort(&app_token, &beside) => return Err(abort),
                res = changed => {
                    match res {
                        Ok(()) => {
                            if let Some(outcome) = rx.borrow_and_update().clone() {
                                return Ok(self.materialize_budget_outcome(target, outcome));
                            }
                        }
                        Err(_) => {
                            return Ok(BudgetAnswer::Wait(self.wait_answer_with_ticket(
                                target,
                                default_wait_line(target),
                            )));
                        }
                    }
                }
                () = &mut sleep => {
                    return Ok(BudgetAnswer::Slow(PendingCheck {
                        gate: Arc::clone(self),
                        target,
                        rx,
                    }));
                }
            }
        }
    }

    /// Play path's single budgeted check entry. Starts all checks in `targets` concurrently under
    /// one `PlacementCheckMs` budget from one start, short-circuiting on the first `Wait`.
    pub async fn play_check(
        self: &Arc<Self>,
        unlocked: &mut Unlocked,
        targets: TargetSet,
        cancel: &GateCancel,
    ) -> PlayAnswer {
        if targets.is_empty() {
            return PlayAnswer::Pass;
        }
        let budget = self.settings.current().gate.placement_check();
        let app_token = self.app_token.clone();

        if cancel.is_cancelled(&app_token) || cancel.is_taken_back() {
            let first = targets.iter().next().expect("non-empty targets");
            return PlayAnswer::Wait {
                target: first,
                line: default_wait_line(first),
            };
        }

        #[allow(
            clippy::disallowed_types,
            reason = "gate internal single-flight check answer watch"
        )]
        let mut remaining_rxs: Vec<Option<(Target, watch::Receiver<Option<FlightOutcome>>)>> = targets
            .iter()
            .map(|t| Some((t, self.start_or_join_flight(t))))
            .collect();

        // Check whether any flight already has an outcome before sleeping.
        let mut pending_indices = Vec::new();
        for (idx, slot) in remaining_rxs.iter_mut().enumerate() {
            let (target, outcome) = {
                let (target, rx) = slot.as_mut().expect("populated");
                (*target, rx.borrow_and_update().clone())
            };
            if let Some(outcome) = outcome {
                match outcome {
                    FlightOutcome::Pass { .. } | FlightOutcome::NoGuard { .. } => {
                        *slot = None;
                    }
                    FlightOutcome::Wait { line } => {
                        return PlayAnswer::Wait { target, line };
                    }
                }
            } else {
                pending_indices.push(idx);
            }
        }

        if pending_indices.is_empty() {
            return PlayAnswer::Pass;
        }

        let sleep = tokio::time::sleep(budget);
        tokio::pin!(sleep);

        let mut waiters: FuturesUnordered<_> = pending_indices
            .into_iter()
            .map(|idx| {
                let (target, mut rx) = remaining_rxs[idx]
                    .as_ref()
                    .map(|(t, r)| (*t, r.clone()))
                    .expect("pending");
                async move {
                    loop {
                        if let Some(outcome) = rx.borrow_and_update().clone() {
                            return (idx, target, outcome);
                        }
                        #[allow(
                            clippy::disallowed_methods,
                            reason = "gate internal single-flight check answer watch"
                        )]
                        if rx.changed().await.is_err() {
                            return (
                                idx,
                                target,
                                FlightOutcome::Wait {
                                    line: default_wait_line(target),
                                },
                            );
                        }
                    }
                }
            })
            .collect();

        let (_, beside) = unlocked.beside();

        loop {
            tokio::select! {
                biased;
                _ = cancel.wait_abort(&app_token, &beside) => {
                    let first = targets.iter().next().expect("non-empty targets");
                    return PlayAnswer::Wait {
                        target: first,
                        line: default_wait_line(first),
                    };
                }
                next = waiters.next() => {
                    match next {
                        Some((idx, target, outcome)) => {
                            remaining_rxs[idx] = None;
                            match outcome {
                                FlightOutcome::Pass { .. } | FlightOutcome::NoGuard { .. } => {}
                                FlightOutcome::Wait { line } => {
                                    return PlayAnswer::Wait { target, line };
                                }
                            }
                        }
                        None => return PlayAnswer::Pass,
                    }
                }
                () = &mut sleep => {
                    let pending: Vec<PendingCheck> = remaining_rxs
                        .into_iter()
                        .flatten()
                        .map(|(target, rx)| PendingCheck {
                            gate: Arc::clone(self),
                            target,
                            rx,
                        })
                        .collect();
                    if pending.is_empty() {
                        return PlayAnswer::Pass;
                    }
                    return PlayAnswer::NotYet(PlayWait { pending });
                }
            }
        }
    }

    /// Checks every target in `targets` unbudgeted and returns either a `PassSet` or the first
    /// failing target's `WaitAnswer`.
    pub(in crate::services::gate) async fn check_targets(
        self: &Arc<Self>,
        unlocked: &mut Unlocked,
        targets: TargetSet,
        cancel: &GateCancel,
    ) -> Result<Result<PassSet, WaitAnswer>, CheckAbort> {
        let mut passes = Vec::with_capacity(targets.len());
        let mut first_wait: Option<WaitAnswer> = None;

        for target in targets.iter() {
            match self.check_now(unlocked, target, cancel).await? {
                CheckAnswer::Pass(pass) | CheckAnswer::NoGuard(pass) => passes.push(pass),
                CheckAnswer::Wait(wait) => {
                    if first_wait.is_none() {
                        first_wait = Some(wait);
                    }
                }
            }
        }

        if let Some(wait) = first_wait {
            return Ok(Err(wait));
        }

        let pass_set = PassSet::new(passes, self.live_roots())
            .with_file_ops(Arc::clone(&self.file_ops))
            .with_violations(self.violation_sink())
            .with_write_hooks(self.write_hooks())
            .with_declared(targets.iter());
        Ok(Ok(pass_set))
    }

    /// Point 1 pre-download gate check: checks `targets` holding nothing and returns a non-`Clone`
    /// [`PointOnePass`] or a [`WaitAnswer`] to park on.
    pub async fn point_one(
        self: &Arc<Self>,
        unlocked: &mut Unlocked,
        targets: TargetSet,
        cancel: &GateCancel,
    ) -> PointOneOutcome {
        match self.check_targets(unlocked, targets, cancel).await {
            Ok(Ok(pass_set)) => PointOneOutcome::Pass(PointOnePass::new(pass_set)),
            Ok(Err(wait)) => PointOneOutcome::Closed(wait),
            Err(CheckAbort::Cancelled) => PointOneOutcome::Cancelled,
            Err(CheckAbort::TakenBack) => PointOneOutcome::TakenBack,
        }
    }

    /// Error rule: checks `targets` fresh holding nothing to decide whether `error` came from a
    /// closed root (`GateClosed`) or a healthy disk (`Pass(error)`).
    pub async fn judge_error(
        self: &Arc<Self>,
        unlocked: &mut Unlocked,
        targets: TargetSet,
        error: anyhow::Error,
        cancel: &GateCancel,
    ) -> JudgeOutcome {
        match self
            .judge_error_with_passes(unlocked, targets, error, cancel)
            .await
        {
            JudgeWithPasses::Pass(error, _) => JudgeOutcome::Pass(error),
            JudgeWithPasses::GateClosed(wait) => JudgeOutcome::GateClosed(wait),
            JudgeWithPasses::Cancelled => JudgeOutcome::Cancelled,
            JudgeWithPasses::TakenBack => JudgeOutcome::TakenBack,
        }
    }

    /// Error rule returning the fresh [`PassSet`] alongside `error` when every target passed, so a
    /// caller continuing to the next candidate can reuse the pass without a redundant check.
    pub async fn judge_error_with_passes(
        self: &Arc<Self>,
        unlocked: &mut Unlocked,
        targets: TargetSet,
        error: anyhow::Error,
        cancel: &GateCancel,
    ) -> JudgeWithPasses {
        match self.check_targets(unlocked, targets, cancel).await {
            Ok(Ok(pass_set)) => JudgeWithPasses::Pass(error, pass_set),
            Ok(Err(wait)) => JudgeWithPasses::GateClosed(wait),
            Err(CheckAbort::Cancelled) => JudgeWithPasses::Cancelled,
            Err(CheckAbort::TakenBack) => JudgeWithPasses::TakenBack,
        }
    }

    /// Waits holding nothing until every target in `targets` passes its own fresh check, parking
    /// on each failing target's ticket between attempts.
    pub async fn await_free(
        self: &Arc<Self>,
        unlocked: &mut Unlocked,
        targets: TargetSet,
        cancel: &GateCancel,
    ) -> Result<PassSet, CheckAbort> {
        let app_token = self.app_token.clone();
        loop {
            if cancel.is_cancelled(&app_token) {
                return Err(CheckAbort::Cancelled);
            }
            if cancel.is_taken_back() {
                return Err(CheckAbort::TakenBack);
            }

            let mut passes = Vec::with_capacity(targets.len());
            let mut parks: Vec<Park<Target>> = Vec::new();

            for target in targets.iter() {
                match self.check_now(unlocked, target, cancel).await? {
                    CheckAnswer::Pass(pass) | CheckAnswer::NoGuard(pass) => passes.push(pass),
                    CheckAnswer::Wait(wait) => {
                        parks.push(Park::new(wait.target, wait.ticket));
                    }
                }
            }

            if parks.is_empty() {
                if cancel.is_cancelled(&app_token) {
                    drop(passes);
                    return Err(CheckAbort::Cancelled);
                }
                if cancel.is_taken_back() {
                    drop(passes);
                    return Err(CheckAbort::TakenBack);
                }
                return Ok(PassSet::new(passes, self.live_roots())
                    .with_file_ops(Arc::clone(&self.file_ops))
                    .with_violations(self.violation_sink())
                    .with_write_hooks(self.write_hooks())
                    .with_declared(targets.iter()));
            }

            drop(passes);

            if parks.iter().any(Park::is_released) {
                continue;
            }

            let any_released = async {
                let mut futs: FuturesUnordered<_> = parks.iter().map(Park::wait).collect();
                let _ = futs.next().await;
            };

            let (_, beside) = unlocked.beside();
            tokio::select! {
                biased;
                abort = cancel.wait_abort(&app_token, &beside) => {
                    drop(parks);
                    return Err(abort);
                }
                () = any_released => {}
            }
        }
    }

    /// Waits holding nothing until `park`'s ticket releases or `cancel` fires.
    pub async fn wait_park(
        self: &Arc<Self>,
        unlocked: &mut Unlocked,
        park: &Park<Target>,
        cancel: &GateCancel,
    ) -> Result<(), CheckAbort> {
        let app_token = self.app_token.clone();
        if cancel.is_cancelled(&app_token) {
            return Err(CheckAbort::Cancelled);
        }
        if cancel.is_taken_back() {
            return Err(CheckAbort::TakenBack);
        }
        if park.is_released() {
            return Ok(());
        }
        let (_, beside) = unlocked.beside();
        tokio::select! {
            biased;
            abort = cancel.wait_abort(&app_token, &beside) => Err(abort),
            () = park.wait() => Ok(()),
        }
    }

    #[allow(
        clippy::disallowed_types,
        reason = "gate internal single-flight check answer watch"
    )]
    fn start_or_join_flight(self: &Arc<Self>, target: Target) -> watch::Receiver<Option<FlightOutcome>> {
        let slot = self.slot(target);
        let mut core = slot.core.lock();

        if let Some(active) = &core.active_flight {
            if !active.io_started {
                return active.rx.clone();
            }
            if let Some(queued) = &core.queued_flight {
                return queued.rx.clone();
            }
            let id = core.next_flight_id;
            core.next_flight_id += 1;
            #[allow(
                clippy::disallowed_methods,
                reason = "gate internal single-flight check answer watch"
            )]
            let (tx, rx) = watch::channel(None);
            let cloned = rx.clone();
            core.queued_flight = Some(QueuedFlight { id, tx, rx });
            return cloned;
        }

        let id = core.next_flight_id;
        core.next_flight_id += 1;
        #[allow(
            clippy::disallowed_methods,
            reason = "gate internal single-flight check answer watch"
        )]
        let (tx, rx) = watch::channel(None);
        let cloned = rx.clone();
        core.active_flight = Some(InFlight {
            id,
            io_started: false,
            rx,
        });
        drop(core);

        let gate = Arc::clone(self);
        tokio::spawn(async move {
            run_flight_runner(gate, target, id, tx).await;
        });

        cloned
    }

    fn materialize_outcome(self: &Arc<Self>, target: Target, outcome: FlightOutcome) -> CheckAnswer {
        match outcome {
            FlightOutcome::Pass {
                root,
                root_dir,
                issued_epoch,
            } => CheckAnswer::Pass(self.build_pass(target, root, root_dir, issued_epoch)),
            FlightOutcome::NoGuard {
                root,
                root_dir,
                issued_epoch,
            } => CheckAnswer::NoGuard(self.build_pass(target, root, root_dir, issued_epoch)),
            FlightOutcome::Wait { line } => CheckAnswer::Wait(self.wait_answer_with_ticket(target, line)),
        }
    }

    fn materialize_budget_outcome(self: &Arc<Self>, target: Target, outcome: FlightOutcome) -> BudgetAnswer {
        match self.materialize_outcome(target, outcome) {
            CheckAnswer::Pass(p) => BudgetAnswer::Pass(p),
            CheckAnswer::NoGuard(p) => BudgetAnswer::NoGuard(p),
            CheckAnswer::Wait(w) => BudgetAnswer::Wait(w),
        }
    }

    fn build_pass(
        &self,
        target: Target,
        root: PathBuf,
        root_dir: Arc<RootDir>,
        issued_epoch: u64,
    ) -> GatePass {
        let lease_epoch = Arc::clone(&self.slot(target).lease_epoch);
        GatePass::new(target, root, root_dir, lease_epoch, issued_epoch)
            .with_roots(self.live_roots())
            .with_file_ops(Arc::clone(&self.file_ops))
            .with_violations(self.violation_sink())
    }

    fn wait_answer_with_ticket(self: &Arc<Self>, target: Target, line: String) -> WaitAnswer {
        let ticket = self.register_ticket(target);
        WaitAnswer { target, line, ticket }
    }

    /// Registers a probe ticket for `target` atomically under the target's core lock.
    ///
    /// If the target has already moved to `Pass` or `NoGuard`, the returned ticket is born
    /// released (zero probe loop wake or sleep). Otherwise the ticket joins the target's registry
    /// and starts the probe loop if idle.
    pub(in crate::services::gate) fn register_ticket(self: &Arc<Self>, target: Target) -> WakeTicket {
        let slot = self.slot(target);
        let (cell, on_drop, start_loop) = {
            let mut core = slot.core.lock();
            if core.last_answer.is_open() {
                (TicketCell::new_released(), None, false)
            } else {
                let id = core.next_ticket_id;
                core.next_ticket_id += 1;
                let cell = TicketCell::new();
                core.tickets.insert(id, Arc::clone(&cell));
                core.tickets_registered_total += 1;
                let start = if !core.looping {
                    core.looping = true;
                    core.loop_starts += 1;
                    true
                } else {
                    false
                };
                let gate_weak = Arc::downgrade(self);
                let on_drop: Box<dyn FnOnce() + Send> = Box::new(move || {
                    if let Some(gate) = gate_weak.upgrade() {
                        gate.deregister_ticket(target, id);
                    }
                });
                (cell, Some(on_drop), start)
            }
        };

        if start_loop {
            self.spawn_probe_loop(target);
        }

        #[expect(
            clippy::disallowed_methods,
            reason = "reviewed PlacementGate ticket mint site"
        )]
        WakeTicket::new(cell, on_drop, GateKey::new())
    }

    /// Mints a follower wake ticket bound to `cell` so a parked download waiter wakes when the
    /// owner's record releases or ends.
    pub(crate) fn follower_ticket(
        cell: Arc<TicketCell>,
        on_drop: Option<Box<dyn FnOnce() + Send>>,
    ) -> WakeTicket {
        #[expect(
            clippy::disallowed_methods,
            reason = "reviewed PlacementGate follower ticket mint site"
        )]
        WakeTicket::new(cell, on_drop, GateKey::new())
    }

    /// Runs `f` inline on the caller's task with a fresh [`Unlocked`] capability for trait entry
    /// points whose signatures cannot take `&mut Unlocked`. Callers must hold no gated lock guard.
    pub(crate) async fn run_root<F, Fut, T>(&self, f: F) -> T
    where
        F: FnOnce(Unlocked) -> Fut,
        Fut: Future<Output = T>,
    {
        #[expect(
            clippy::disallowed_methods,
            reason = "reviewed PlacementGate trait-boundary root entry; callers hold no gated lock"
        )]
        let unlocked = Unlocked::new(self.locks.clone(), GateKey::new());
        f(unlocked).await
    }

    /// Builds a standalone [`GateParts`] bundle for hosts and unit tests that construct a download
    /// service without a pre-built gate.
    pub(crate) fn standalone_parts(
        settings: Arc<SettingsStore>,
        music_folder: MusicFolder,
        locks: Locks,
        app_token: CancellationToken,
    ) -> super::GateParts {
        let spawner = RootSpawner::new(locks.clone(), app_token.clone());
        let gate = Self::new(settings, music_folder, locks.clone(), spawner.clone(), app_token);
        super::GateParts::new(gate, locks, spawner)
    }

    fn deregister_ticket(&self, target: Target, id: u64) {
        let slot = self.slot(target);
        let should_wake = {
            let mut core = slot.core.lock();
            core.tickets.remove(&id);
            core.looping && core.tickets.is_empty() && core.held_clocks == 0 && core.leftovers.is_empty()
        };
        if should_wake {
            slot.wake_loop.notify_one();
        }
    }

    fn spawn_probe_loop(self: &Arc<Self>, target: Target) {
        let gate = Arc::clone(self);
        tokio::spawn(async move {
            run_probe_loop(gate, target).await;
        });
    }

    #[allow(clippy::disallowed_types, reason = "internal gate probe loop wake handle")]
    pub(in crate::services::gate) fn target_wake_loop(&self, target: Target) -> Arc<Notify> {
        Arc::clone(&self.slot(target).wake_loop)
    }

    #[allow(clippy::disallowed_types, reason = "internal gate probe loop wake handle")]
    pub(in crate::services::gate) fn target_watch_notify(&self, target: Target) -> Arc<Notify> {
        Arc::clone(&self.slot(target).watch_notify)
    }

    pub(in crate::services::gate) fn take_probe_edge_work(
        &self,
        target: Target,
    ) -> (bool, Vec<Arc<TicketCell>>, bool, bool) {
        let mut core = self.slot(target).core.lock();
        let edge = std::mem::take(&mut core.edge_pending);
        let edge_cells = std::mem::take(&mut core.pending_release);
        let has_leftovers = !core.leftovers.is_empty();
        let is_open = core.last_answer.is_open();
        (edge, edge_cells, has_leftovers, is_open)
    }

    pub(in crate::services::gate) fn finish_probe_loop_shutdown(
        &self,
        target: Target,
    ) -> Vec<Arc<TicketCell>> {
        let mut core = self.slot(target).core.lock();
        core.looping = false;
        core.edge_pending = false;
        let mut cells = std::mem::take(&mut core.pending_release);
        let active: Vec<Arc<TicketCell>> = core.tickets.drain().map(|(_, cell)| cell).collect();
        core.releases_total += active.len() as u64;
        cells.extend(active);
        cells
    }

    pub(in crate::services::gate) fn next_probe_step_or_exit(&self, target: Target) -> ProbeStep {
        let start = self.settings.current().gate.gate_probe_start();
        let cap = self.settings.current().gate.gate_probe_cap();
        let mut core = self.slot(target).core.lock();
        if core.edge_pending || !core.pending_release.is_empty() {
            return ProbeStep::ContinueNow;
        }
        if core.tickets.is_empty() && core.held_clocks == 0 && core.leftovers.is_empty() {
            core.looping = false;
            return ProbeStep::Exit;
        }
        let core = &mut *core;
        let dur = compute_probe_sleep(
            &core.last_answer,
            &mut core.backoff_ms,
            core.held_clocks,
            start,
            cap,
        );
        ProbeStep::Sleep(dur)
    }

    pub(in crate::services::gate) fn take_leftovers(&self, target: Target) -> Vec<PathBuf> {
        let mut core = self.slot(target).core.lock();
        std::mem::take(&mut core.leftovers)
    }

    pub(in crate::services::gate) fn requeue_leftovers(&self, target: Target, folders: Vec<PathBuf>) {
        let mut core = self.slot(target).core.lock();
        core.leftovers.extend(folders);
    }

    fn apply_open_verdict(self: &Arc<Self>, target: Target, root: PathBuf, is_no_guard: bool) -> u64 {
        let slot = self.slot(target);
        let start_ms = self.settings.current().gate.gate_probe_start().as_millis() as u64;
        let (issued_epoch, should_wake, start_loop, direct_release) = {
            let mut core = slot.core.lock();
            let was_closed = core.last_answer.is_closed();
            if was_closed {
                slot.lease_epoch.fetch_add(1, Ordering::AcqRel);
                if let Some(since) = core.closed_since.take() {
                    core.closed_total += Instant::now().saturating_duration_since(since);
                }
                core.backoff_ms = start_ms.max(1);
            }
            core.last_answer = if is_no_guard {
                LastAnswer::NoGuard
            } else {
                LastAnswer::Pass
            };
            core.last_root = Some(root);
            let epoch = slot.lease_epoch.load(Ordering::Acquire);

            if was_closed {
                slot.generation.send_modify(|g| *g += 1);
                let pre_edge: Vec<Arc<TicketCell>> = core.tickets.drain().map(|(_, c)| c).collect();
                core.releases_total += pre_edge.len() as u64;
                if core.looping {
                    core.edge_pending = true;
                    core.pending_release.extend(pre_edge);
                    (epoch, true, false, Vec::new())
                } else if !core.leftovers.is_empty() {
                    core.looping = true;
                    core.loop_starts += 1;
                    core.edge_pending = true;
                    core.pending_release.extend(pre_edge);
                    (epoch, false, true, Vec::new())
                } else {
                    (epoch, false, false, pre_edge)
                }
            } else {
                (epoch, false, false, Vec::new())
            }
        };

        if start_loop {
            self.spawn_probe_loop(target);
        } else if should_wake {
            slot.wake_loop.notify_one();
        }
        if !direct_release.is_empty() {
            super::probe::release_cells(self, target, direct_release);
        }
        issued_epoch
    }

    fn apply_wait_verdict(&self, target: Target, root: PathBuf, line: String, ask_proof: bool) -> bool {
        let slot = self.slot(target);
        let mut core = slot.core.lock();
        core.edge_pending = false;
        let was_open = core.last_answer.is_open();
        let was_unknown = matches!(core.last_answer, LastAnswer::Unknown);
        if was_open || was_unknown {
            slot.lease_epoch.fetch_add(1, Ordering::AcqRel);
            if core.closed_since.is_none() {
                core.closed_since = Some(Instant::now());
            }
        }
        core.last_answer = LastAnswer::Wait { line };
        core.last_root = Some(root);
        let ask = ask_proof && (was_open || was_unknown);
        if ask {
            core.proof_asks_total += 1;
        }
        ask
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub fn bump_epoch_for_tests(&self, target: Target) {
        self.slot(target).lease_epoch.fetch_add(1, Ordering::AcqRel);
    }

    #[cfg(test)]
    pub(crate) fn is_probe_looping(&self, target: Target) -> bool {
        self.slot(target).core.lock().looping
    }

    #[cfg(test)]
    pub(in crate::services::gate) fn releases_total(&self, target: Target) -> u64 {
        self.slot(target).core.lock().releases_total
    }

    #[cfg(test)]
    pub(in crate::services::gate) fn proof_asks_total(&self, target: Target) -> u64 {
        self.slot(target).core.lock().proof_asks_total
    }

    #[cfg(test)]
    pub(in crate::services::gate) fn held_clocks(&self, target: Target) -> usize {
        self.slot(target).core.lock().held_clocks
    }

    #[cfg(test)]
    pub(in crate::services::gate) fn set_before_loop_end_hook(&self, hook: Option<AsyncHook>) {
        *self.before_loop_end_hook.lock() = hook;
    }

    #[cfg(test)]
    pub(in crate::services::gate) fn set_before_release_hook(&self, hook: Option<EdgeHook>) {
        *self.before_release_hook.lock() = hook;
    }

    #[cfg(test)]
    pub(in crate::services::gate) fn fire_before_release_hook(&self, target: Target) {
        if let Some(hook) = self.before_release_hook.lock().clone() {
            hook(target);
        }
    }

    #[cfg(test)]
    pub(in crate::services::gate) async fn run_before_loop_end_hook(&self) {
        let hook = self.before_loop_end_hook.lock().clone();
        if let Some(hook) = hook {
            hook().await;
        }
    }
}

struct FlightPanicGuard {
    gate: Arc<PlacementGate>,
    target: Target,
    id: u64,
    tx: Option<watch::Sender<Option<FlightOutcome>>>,
}

impl Drop for FlightPanicGuard {
    fn drop(&mut self) {
        let Some(tx) = self.tx.take() else {
            return;
        };
        // The check task panicked or was aborted before publishing an answer: publish Wait and
        // advance any queued next flight so no waiter hangs.
        let line = "The folder check failed unexpectedly.".to_string();
        let root = self.gate.root_path(self.target);
        let _ = self
            .gate
            .apply_wait_verdict(self.target, root, line.clone(), false);
        let _ = tx.send(Some(FlightOutcome::Wait { line }));

        let next = {
            let mut core = self.gate.slot(self.target).core.lock();
            if let Some(queued) = core.queued_flight.take() {
                core.active_flight = Some(InFlight {
                    id: queued.id,
                    io_started: false,
                    rx: queued.rx,
                });
                Some((queued.id, queued.tx))
            } else {
                if core.active_flight.as_ref().is_some_and(|f| f.id == self.id) {
                    core.active_flight = None;
                }
                None
            }
        };

        if let Some((next_id, next_tx)) = next {
            let gate = Arc::clone(&self.gate);
            let target = self.target;
            tokio::spawn(async move {
                run_flight_runner(gate, target, next_id, next_tx).await;
            });
        }
    }
}

async fn run_flight_runner(
    gate: Arc<PlacementGate>,
    target: Target,
    mut id: u64,
    tx: watch::Sender<Option<FlightOutcome>>,
) {
    let mut guard = FlightPanicGuard {
        gate: Arc::clone(&gate),
        target,
        id,
        tx: Some(tx),
    };

    loop {
        // Mark I/O started so waiters arriving after this point coalesce onto the next check
        // rather than reusing a check that began before they asked.
        {
            let mut core = gate.slot(target).core.lock();
            if let Some(active) = core.active_flight.as_mut()
                && active.id == id
            {
                active.io_started = true;
            }
        }

        let checker = Arc::clone(&gate.checker.read());
        let new_root = normalize_lexical(&checker.root_path(target)).path;

        // If the target's root path moved at runtime, reset to Unknown and move lease_epoch so
        // passes minted for the old root become stale immediately.
        let root_changed = {
            let slot = gate.slot(target);
            let mut core = slot.core.lock();
            if core
                .last_root
                .as_deref()
                .is_some_and(|prev| prev != new_root.as_path())
            {
                core.last_answer = LastAnswer::Unknown;
                core.last_root = Some(new_root.clone());
                slot.lease_epoch.fetch_add(1, Ordering::AcqRel);
                true
            } else {
                false
            }
        };
        if root_changed {
            set_live_roots(gate.live_roots());
        }

        let verdict = checker
            .check_target(target, &new_root, gate.handle_tracker.clone())
            .await;

        let outcome = match verdict {
            CheckVerdict::Pass {
                root,
                root_dir,
                ensure_top_dirs,
            } => {
                for rel in ensure_top_dirs {
                    let dir_clone = Arc::clone(&root_dir);
                    let _ = tokio::task::spawn_blocking(move || dir_clone.ensure_top_dir(&rel)).await;
                }
                let normalized = normalize_lexical(&root).path;
                let issued_epoch = gate.apply_open_verdict(target, normalized.clone(), false);
                FlightOutcome::Pass {
                    root: normalized,
                    root_dir,
                    issued_epoch,
                }
            }
            CheckVerdict::NoGuard { root, root_dir } => {
                let normalized = normalize_lexical(&root).path;
                let issued_epoch = gate.apply_open_verdict(target, normalized.clone(), true);
                FlightOutcome::NoGuard {
                    root: normalized,
                    root_dir,
                    issued_epoch,
                }
            }
            CheckVerdict::Wait {
                root,
                line,
                ask_proof,
            } => {
                let normalized = normalize_lexical(&root).path;
                let should_ask = gate.apply_wait_verdict(target, normalized, line.clone(), ask_proof);
                if should_ask {
                    checker.request_proof_pass(target);
                }
                FlightOutcome::Wait { line }
            }
        };

        if let Some(tx) = guard.tx.take() {
            let _ = tx.send(Some(outcome));
        }

        let next = {
            let mut core = gate.slot(target).core.lock();
            if let Some(queued) = core.queued_flight.take() {
                core.active_flight = Some(InFlight {
                    id: queued.id,
                    io_started: false,
                    rx: queued.rx,
                });
                Some((queued.id, queued.tx))
            } else {
                core.active_flight = None;
                None
            }
        };

        match next {
            Some((next_id, next_tx)) => {
                id = next_id;
                guard.id = next_id;
                guard.tx = Some(next_tx);
            }
            None => return,
        }
    }
}
