//! The track acquisition queue: `AcquisitionRequest` and the queue.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use async_trait::async_trait;
use indexmap::IndexMap;
use octo_core::common::dotnet::{self, compare_ordinal_ignore_case, eq_ignore_case, to_lower_invariant};
use octo_core::fingerprint::acoust_id_client::AcoustIdAnswer;
use octo_core::fingerprint::heart_gate::{
    Acceptance, AcquisitionOrigin, HeardRecording, HeartGate, WaitingFor,
};
use octo_core::fingerprint::name_check::SongSays;
use octo_core::fingerprint::verification::{SongName, read_answer, song_says};
use octo_core::settings::{DownloadSource, SettingsStore};
use parking_lot::Mutex;
#[allow(
    clippy::disallowed_types,
    reason = "parked-entry wake and internal queue channels reviewed at each use site"
)]
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::services::common::download_picks::{DownloadPicks, LIDARR_SOURCE, PickedCopy, SOULSEEK_SOURCE};
use crate::services::common::gate_parked_store::{
    GateParkedRecord, GateParkedStore, ParkedRequestRecord, ParkedSettleRecord, SettleOrigin,
};
use crate::services::common::heart_take_back::HeartRun;
use crate::services::common::soulseek_hold_store::{HeldFileOrigin, HeldLidarrFile};
use crate::services::gate::{
    CheckAbort, GateCancel, GateParts, Park, ReadAnswers, RootHandle, RootSend, RootSignal, Target,
    TargetSet, Unlocked, WakeTicket, root_channel,
};
use crate::services::library::ReplacementHandoff;

/// How an acquisition ended: the path of the file on disk and fully registered, or why not.
/// The error is shared, so every waiter of one request sees the same error.
pub type AcquisitionOutcome = Result<String, Arc<anyhow::Error>>;

/// Why a play's acquisition resolved without a file it may serve, which a waiting play reads from
/// its completion's error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PlayOutcome {
    /// The gate refused the download, held it, or could not prove it is the version that played.
    #[error("Octo could not prove this copy is the version that played")]
    NotProven,
}

/// A download that holds instead of landing: what it waits for, the line its row shows, the
/// files it keeps in the one hold path, those of them Lidarr brought with where their labels are
/// read from, their candidate origins, how many held copies have already been refused, whether
/// Mornye was refused, and whose gates hold (empty for everyone who asked). A verify step resolves
/// the request's completion with it, and the heart chain files the hold.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{line}")]
pub struct AcquisitionHeld {
    pub waiting_for: WaitingFor,
    pub line: String,
    pub files: Vec<String>,
    pub lidarr: Vec<HeldLidarrFile>,
    pub users: Vec<String>,
    pub origins: Vec<HeldFileOrigin>,
    pub hold_refusals: u32,
    pub mornye_refused: bool,
}

impl AcquisitionHeld {
    /// Whether it holds because its held files cannot be told now (their folder unreachable: a share not mounted
    /// yet, a dead mount): it waits for the folder, never for an answer, and nothing it holds is deleted meanwhile.
    pub fn waits_for_folder(&self) -> bool {
        self.line == crate::services::common::soulseek_hold_store::FOLDER_LINE
    }

    /// Attaches a candidate origin for a file this hold keeps.
    pub fn with_origin(mut self, origin: HeldFileOrigin) -> Self {
        self.origins.retain(|known| known.path != origin.path);
        self.origins.push(origin);
        self
    }

    /// Preserves accumulated hold refusal count and Mornye refusal across re-holds.
    pub fn with_progress(mut self, hold_refusals: u32, mornye_refused: bool) -> Self {
        self.hold_refusals = self.hold_refusals.max(hold_refusals);
        self.mornye_refused |= mornye_refused;
        self
    }
}

/// Terminal error returned when a held acquisition exceeds its maximum number of refused held
/// copies, ending the hold-and-retry cycle cleanly instead of looping forever.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct HoldRefusalLimit {
    pub message: String,
}

struct HeldProgressState {
    refusals: AtomicU32,
    mornye_refused: AtomicBool,
}

/// Shared refusal progress across steps of one resumed hold chain (and across coalesced chains
/// that join the same queued request), so increments inside an earlier source step survive
/// fallback to a later source step for every participating chain.
#[derive(Clone, Default)]
pub struct HeldProgress {
    states: Vec<Arc<HeldProgressState>>,
}

impl HeldProgress {
    pub fn new(hold_refusals: u32, mornye_refused: bool) -> Self {
        Self {
            states: vec![Arc::new(HeldProgressState {
                refusals: AtomicU32::new(hold_refusals),
                mornye_refused: AtomicBool::new(mornye_refused),
            })],
        }
    }

    /// Merges another chain's progress handles into this one (fan-out on request coalescing),
    /// synchronizing both sides to the maximum refusal count and OR'd Mornye flag.
    pub fn merge(&mut self, other: &HeldProgress) {
        for state in &other.states {
            if !self.states.iter().any(|known| Arc::ptr_eq(known, state)) {
                self.states.push(Arc::clone(state));
            }
        }
        let max_refusals = self.hold_refusals();
        let any_mornye = self.mornye_refused();
        if max_refusals > 0 {
            self.record_refusals(max_refusals);
        }
        if any_mornye {
            self.mark_mornye_refused();
        }
    }

    pub fn record_refusals(&self, count: u32) {
        for state in &self.states {
            state.refusals.fetch_max(count, Ordering::SeqCst);
        }
    }

    pub fn mark_mornye_refused(&self) {
        for state in &self.states {
            state.mornye_refused.store(true, Ordering::SeqCst);
        }
    }

    pub fn hold_refusals(&self) -> u32 {
        self.states
            .iter()
            .map(|state| state.refusals.load(Ordering::SeqCst))
            .max()
            .unwrap_or(0)
    }

    pub fn mornye_refused(&self) -> bool {
        self.states
            .iter()
            .any(|state| state.mornye_refused.load(Ordering::SeqCst))
    }
}

impl PartialEq for HeldProgress {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for HeldProgress {}

impl std::fmt::Debug for HeldProgress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HeldProgress")
            .field("hold_refusals", &self.hold_refusals())
            .field("mornye_refused", &self.mornye_refused())
            .finish()
    }
}

/// What one heart's or play's gate said of the file its acquisition kept or held.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateOutcome {
    /// The file is what this person heard.
    Accepted,
    /// The gate holds for this.
    Held(WaitingFor),
    /// The file is not provably what they heard: refused, or undecided, and why.
    NotAccepted(String),
    /// AcoustID could not tell which version the file is, and it is not the master they heard: it
    /// was not kept, and the heard audio is what this person keeps if nothing better is proven.
    Undecided,
}

/// The gates' verdicts on the file one acquisition ended with, by person and origin, and for each
/// verdict that accepted it, which acceptance did. Shared by everyone who waits on the
/// acquisition, so each one reads their own gate's verdict.
#[derive(Clone, Default)]
pub struct GateLedger {
    verdicts: Arc<Mutex<Vec<(String, AcquisitionOrigin, GateOutcome)>>>,
    accepted_by: Arc<Mutex<Vec<(String, AcquisitionOrigin, Acceptance)>>>,
}

impl GateLedger {
    /// Records one gate's verdict, a later one for the same person and origin replacing it. A
    /// verdict that does not accept the file forgets how an earlier one accepted it.
    pub fn record(&self, user: &str, origin: AcquisitionOrigin, outcome: GateOutcome) {
        let user = user.trim();
        if outcome != GateOutcome::Accepted {
            self.accepted_by
                .lock()
                .retain(|(who, from, _)| !(*from == origin && eq_ignore_case(who, user)));
        }
        let mut entries = self.verdicts.lock();
        match entries
            .iter_mut()
            .find(|(who, from, _)| *from == origin && eq_ignore_case(who, user))
        {
            Some(entry) => entry.2 = outcome,
            None => entries.push((user.to_string(), origin, outcome)),
        }
    }

    /// Records that `user`'s gate of `origin` accepted the file, and by which acceptance: the
    /// very audio heard, AcoustID's clear reading, or the master heard.
    pub fn record_accepted(&self, user: &str, origin: AcquisitionOrigin, by: Acceptance) {
        self.record(user, origin, GateOutcome::Accepted);
        let user = user.trim();
        let mut accepted = self.accepted_by.lock();
        match accepted
            .iter_mut()
            .find(|(who, from, _)| *from == origin && eq_ignore_case(who, user))
        {
            Some(entry) => entry.2 = by,
            None => accepted.push((user.to_string(), origin, by)),
        }
    }

    /// What `user`'s gate of `origin` said, when it judged the file.
    pub fn outcome_for(&self, user: &str, origin: AcquisitionOrigin) -> Option<GateOutcome> {
        self.verdicts
            .lock()
            .iter()
            .find(|(who, from, _)| *from == origin && eq_ignore_case(who, user.trim()))
            .map(|(_, _, outcome)| outcome.clone())
    }

    /// Which acceptance passed the file for `user`'s gate of `origin`, when it was recorded.
    pub fn acceptance_for(&self, user: &str, origin: AcquisitionOrigin) -> Option<Acceptance> {
        self.accepted_by
            .lock()
            .iter()
            .find(|(who, from, _)| *from == origin && eq_ignore_case(who, user.trim()))
            .map(|(_, _, by)| *by)
    }

    /// Whether a gate accepted the file for `user`.
    pub fn accepted(&self, user: &str) -> bool {
        self.verdicts
            .lock()
            .iter()
            .any(|(who, _, outcome)| *outcome == GateOutcome::Accepted && eq_ignore_case(who, user.trim()))
    }

    /// Whether any gate judged the file: none did when the acquisition ran the shipped checks.
    pub fn is_empty(&self) -> bool {
        self.verdicts.lock().is_empty()
    }

    /// Forgets every verdict, for a file that is not kept after all.
    pub fn clear(&self) {
        self.verdicts.lock().clear();
        self.accepted_by.lock().clear();
    }
}

/// A ledger is where verdicts are written, never part of what a place asks for, so any two
/// compare equal.
impl PartialEq for GateLedger {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for GateLedger {}

impl std::fmt::Debug for GateLedger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries(self.verdicts.lock().iter())
            .entries(self.accepted_by.lock().iter())
            .finish()
    }
}

/// The gates of a request as they stand now, shared with the download that runs it: a heart or a
/// play that joins after the download started is judged by its own gate all the same. A handle is
/// where gates are read from, never part of what a place asks for, so any two compare equal.
#[derive(Clone, Default)]
pub struct SharedGates(Option<Arc<Mutex<Vec<HeartGate>>>>);

impl SharedGates {
    /// A request's gates, for tests that build a download without the queue.
    #[cfg(test)]
    pub fn of(gates: Vec<HeartGate>) -> SharedGates {
        SharedGates(Some(Arc::new(Mutex::new(gates))))
    }

    /// Every gate of the request now, or None for a place built without a request.
    pub fn current(&self) -> Option<Vec<HeartGate>> {
        self.0.as_ref().map(|gates| gates.lock().clone())
    }

    /// Puts `gate` in the place of the request's gate of the same person and origin, when the
    /// request has one.
    pub fn put(&self, gate: &HeartGate) {
        let Some(gates) = &self.0 else {
            return;
        };
        if let Some(known) = gates
            .lock()
            .iter_mut()
            .find(|known| known.origin == gate.origin && eq_ignore_case(known.user.trim(), gate.user.trim()))
        {
            *known = gate.clone();
        }
    }
}

impl PartialEq for SharedGates {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for SharedGates {}

impl std::fmt::Debug for SharedGates {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("SharedGates").field(&self.current()).finish()
    }
}

/// Whether someone who wants a request's file in the shared library has asked for it, as it stands
/// now, shared with the download that runs the request: one who joins after the download started
/// makes it a download for the shared library all the same. A handle is where this is read from,
/// never part of what a place asks for, so any two compare equal.
#[derive(Clone, Default)]
pub struct SharedWanted(Option<Arc<AtomicBool>>);

impl SharedWanted {
    /// Whether the shared library wants the file now; never for a place built without a request.
    pub fn now(&self) -> bool {
        self.0
            .as_ref()
            .is_some_and(|wanted| wanted.load(Ordering::SeqCst))
    }
}

impl PartialEq for SharedWanted {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for SharedWanted {}

impl std::fmt::Debug for SharedWanted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("SharedWanted").field(&self.now()).finish()
    }
}

/// What a Wrong song or Wrong version replacement refuses by sound, from its original's own
/// AcoustID answer, read once before the download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SoundDeny {
    /// The original reads clearly as one recording: a file whose dominant recording is it, or one
    /// of its same-note duplicates, is the original again.
    Recordings(HeardRecording),
    /// A Wrong song whose original reads ambiguous: a file whose dominant recording is the
    /// original's own (its dominant recording, or one MusicBrainz files under that recording's
    /// codes with its note) is the original again, whatever its names; one whose names say it is
    /// the original's song ([`SongSays::Same`]) is the wrong song again. A file whose names cannot
    /// tell stands.
    Song {
        /// The original's dominant recording first, then its same-note duplicates.
        recordings: Vec<String>,
        /// The song that recording is.
        song: SongName,
    },
}

/// Why a replacement is refused for being its original's recording again, as the rest of a
/// sentence about the file.
pub const SAME_RECORDING_AGAIN: &str = "is the same recording as the copy it was to replace";
/// Why a replacement is refused for being its original's song again.
pub const SAME_SONG_AGAIN: &str = "is the same song as the copy it was to replace";

impl SoundDeny {
    /// Why a file whose AcoustID answer is `answer` is refused, or None: only by its dominant
    /// recording, among the results that reach `min_score`.
    pub fn refuses(&self, answer: &AcoustIdAnswer, min_score: f64) -> Option<&'static str> {
        let reading = read_answer(answer, &HeardRecording::default(), min_score);
        let dominant = reading.dominant()?;
        match self {
            SoundDeny::Recordings(r) => (r.holds(&dominant.id)
                || r.duplicates
                    .iter()
                    .any(|id| id.eq_ignore_ascii_case(&dominant.id)))
            .then_some(SAME_RECORDING_AGAIN),
            SoundDeny::Song { recordings, song } => {
                if recordings.iter().any(|id| id.eq_ignore_ascii_case(&dominant.id)) {
                    Some(SAME_RECORDING_AGAIN)
                } else {
                    (song_says(&dominant.song(), song) == SongSays::Same).then_some(SAME_SONG_AGAIN)
                }
            }
        }
    }
}

/// The key an acquisition of a track runs under: `provider:id`, and `:flac` for a request that
/// wants only a real FLAC copy.
pub fn acquisition_key(provider: &str, external_id: &str, flac_only: bool) -> String {
    if flac_only {
        format!("{provider}:{external_id}:flac")
    } else {
        format!("{provider}:{external_id}")
    }
}

/// Typed error set on a request's completion when every asker leaves before the request runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("The song was unhearted before it could be downloaded.")]
pub struct QueueTakenBack;

/// Typed error set on a request's completion when an admin cancels the acquisition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("This download was cancelled.")]
pub struct QueueCancelled;

/// Typed error set on a play-only request's completion when its target folder is unavailable.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{line}")]
pub struct QueueGateClosed {
    pub target: Target,
    pub line: String,
}

/// Live scheduling state exposed on a request's [`Completion`] so plays can fall back immediately
/// when an acquisition parks on an unavailable folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionLevel {
    Running,
    Parked { target: Target },
}

#[derive(Default)]
struct ReturnedRuns {
    runs: Vec<(String, HeartRun)>,
    exited: Vec<String>,
}

/// A one-shot completion: completed once, by the worker or by a drop, and awaited by everyone
/// who joined the request. Waiters are woken as tasks of their own, so completing this never
/// runs a waiting request's continuation (response headers, body writes, the client's whole
/// download) inline on the worker.
#[derive(Clone)]
pub struct Completion {
    outcome: Arc<RootSend<Option<AcquisitionOutcome>>>,
    level: Arc<RootSend<CompletionLevel>>,
    parked: Arc<RootSend<Option<Target>>>,
    ledger: GateLedger,
    returned_runs: Arc<Mutex<ReturnedRuns>>,
}

impl Default for Completion {
    fn default() -> Self {
        let (outcome, _outcome_rx) = root_channel(None);
        let (level, _level_rx) = root_channel(CompletionLevel::Running);
        let (parked, _parked_rx) = root_channel(None);
        Completion {
            outcome: Arc::new(outcome),
            level: Arc::new(level),
            parked: Arc::new(parked),
            ledger: GateLedger::default(),
            returned_runs: Arc::new(Mutex::new(ReturnedRuns::default())),
        }
    }
}

impl Completion {
    /// What each gate said of the file the acquisition ended with.
    pub fn ledger(&self) -> &GateLedger {
        &self.ledger
    }

    /// Whether two completions point to the same underlying request.
    pub fn same_as(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.outcome, &other.outcome)
    }

    /// Number of handles sharing this completion (the queued request plus every waiting caller).
    #[cfg(test)]
    pub(crate) fn clone_count(&self) -> usize {
        Arc::strong_count(&self.outcome)
    }

    /// Stores `HeartRun`s handed back when a request finishes so a waiting chain can reclaim its
    /// run before trying its next source. Any run belonging to a chain that already exited its
    /// wait (taken back or cancelled) drops immediately outside locks; if no caller still holds
    /// this completion, all runs drop immediately.
    pub(crate) fn hand_back_runs(&self, runs: Vec<(String, HeartRun)>) {
        if runs.is_empty() || Arc::strong_count(&self.outcome) <= 1 {
            drop(runs);
            return;
        }
        let mut to_drop = Vec::new();
        {
            let mut state = self.returned_runs.lock();
            for (who, run) in runs {
                if let Some(pos) = state.exited.iter().position(|name| *name == who) {
                    state.exited.remove(pos);
                    to_drop.push(run);
                } else {
                    state.runs.push((who, run));
                }
            }
        }
        drop(to_drop);
    }

    /// Reclaims one returned [`HeartRun`] for `person` after this completion finishes.
    pub(crate) fn take_returned_run(&self, person: &str) -> Option<HeartRun> {
        let lower = to_lower_invariant(person.trim());
        let mut state = self.returned_runs.lock();
        let pos = state.runs.iter().position(|(who, _)| *who == lower)?;
        Some(state.runs.remove(pos).1)
    }

    /// Releases `person`'s returned [`HeartRun`] immediately when their chain leaves the wait
    /// early (taken back or cancelled), or records the early exit so a later `hand_back_runs`
    /// drops that run outside locks even if the request handle is still alive.
    pub(crate) fn release_waiter_run(&self, person: &str) {
        let lower = to_lower_invariant(person.trim());
        let dropped = {
            let mut state = self.returned_runs.lock();
            if let Some(pos) = state.runs.iter().position(|(who, _)| *who == lower) {
                Some(state.runs.remove(pos).1)
            } else {
                state.exited.push(lower);
                None
            }
        };
        drop(dropped);
    }

    /// Current live scheduling level (`Running` or `Parked { target }`).
    pub fn level(&self) -> CompletionLevel {
        self.level.current()
    }

    /// Subscribes to live level transitions (`Running` / `Parked { target }`).
    pub fn level_signal(&self) -> RootSignal<CompletionLevel> {
        self.level.subscribe()
    }

    /// Updates the live level signal.
    pub fn set_level(&self, level: CompletionLevel) {
        self.level.send_if_modified(|slot| {
            if *slot == level {
                return false;
            }
            *slot = level;
            true
        });
    }

    /// Subscribes to start-park target transitions (`Some(target)` while parked, `None` once released).
    pub fn parked_signal(&self) -> RootSignal<Option<Target>> {
        self.parked.subscribe()
    }

    /// Updates the start-park target signal.
    pub fn set_parked(&self, target: Option<Target>) {
        self.parked.send_if_modified(|slot| {
            if *slot == target {
                return false;
            }
            *slot = target;
            true
        });
    }

    /// Subscribes to the cross-root outcome signal.
    pub fn outcome_signal(&self) -> RootSignal<Option<AcquisitionOutcome>> {
        self.outcome.subscribe()
    }

    /// Completes with the file's path; false when it had already completed.
    pub fn try_set_result(&self, path: impl Into<String>) -> bool {
        self.try_set(Ok(path.into()))
    }

    /// Completes with an error; false when it had already completed.
    pub fn try_set_error(&self, error: impl Into<Arc<anyhow::Error>>) -> bool {
        self.try_set(Err(error.into()))
    }

    fn try_set(&self, outcome: AcquisitionOutcome) -> bool {
        let mut stored = Some(outcome);
        self.outcome.send_if_modified(|slot| {
            if slot.is_some() {
                return false;
            }
            *slot = stored.take();
            true
        })
    }

    /// `Task.IsCompleted`.
    pub fn is_completed(&self) -> bool {
        self.outcome.borrow().is_some()
    }

    /// Waits for the outcome holding no gated lock guard.
    pub async fn wait_unlocked(&self, unlocked: &mut Unlocked) -> AcquisitionOutcome {
        let receiver = self.outcome.subscribe();
        match receiver.wait_for(unlocked, Option::is_some).await {
            Ok(Some(outcome)) => outcome,
            Ok(None) | Err(_) => Err(Arc::new(anyhow::anyhow!("the acquisition was abandoned"))),
        }
    }
}

/// Whose library an acquisition is for.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AcquisitionTarget {
    /// The shared library, as every download has always gone.
    Shared,
    /// A family member's own library: the file lands in the family pool and is linked into
    /// their library.
    Member(String),
}

impl AcquisitionTarget {
    /// The member this is for, if any.
    pub fn member(&self) -> Option<&str> {
        match self {
            AcquisitionTarget::Shared => None,
            AcquisitionTarget::Member(user) => Some(user),
        }
    }
}

/// Which of the lossless sources a Soulseek download asks. A download with none asks Soulseek
/// and Mornye in the order Mornye's placement gives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LosslessMember {
    /// Soulseek alone.
    Soulseek,
    /// Mornye alone.
    Mornye,
    /// Mornye, then Soulseek, for a song whose artist, title or album is written in an Asian
    /// script; Soulseek alone for any other song.
    SoulseekAsianFirst,
    /// Mornye alone for a song in no Asian script; nothing for a song in one, which the Soulseek
    /// step asked Mornye for already.
    MornyeNotAsian,
}

/// Where one acquisition's file goes and what it must be, as the worker hands it to the
/// download service.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AcquisitionPlace {
    /// The members the file is linked for, when it lands in the family pool; None for the
    /// shared library.
    pub pool_members: Option<Vec<String>>,
    /// Only a real FLAC file will do: lossy files and FLAC made from lossy audio are refused.
    pub flac_only: bool,
    /// Why the acquisition runs; None for a place built without one (the shipped checks).
    pub origin: Option<AcquisitionOrigin>,
    /// One gate per heart or play that asked, each judged on its own.
    pub gates: Vec<HeartGate>,
    /// The request's gates as they stand when a file is judged, joiners' included.
    pub live_gates: SharedGates,
    /// Whether someone who wants the file in the shared library has joined the request since.
    pub live_shared: SharedWanted,
    /// The files a resumed hold held in the one hold path, which the download checks first.
    pub held_files: Vec<String>,
    /// Those of `held_files` Lidarr brought, each with where its labels are read from.
    pub held_lidarr: Vec<HeldLidarrFile>,
    /// Candidate provenance for files in `held_files`.
    pub held_origins: Vec<HeldFileOrigin>,
    /// Number of held copies already refused on earlier resumes of this hold.
    pub hold_refusals: u32,
    /// Whether a held Mornye copy was already refused for this acquisition.
    pub mornye_refused: bool,
    /// Chain-shared refusal progress so increments in an earlier source step survive fallback.
    pub held_progress: HeldProgress,
    /// Where each gate's verdict on the file is written, for everyone who waits on it.
    pub ledger: GateLedger,
    /// What a replacement refuses by its original's sound.
    pub deny: Option<SoundDeny>,
    /// The import rule holds a replacement's file to its own gate's R.
    pub import_rule: bool,
    /// The length the download is checked against as its queuer stated it (a replacement's
    /// own), ahead of any gate's or the catalog's.
    pub expected_seconds: Option<u32>,
    /// The person keeps it anyway: the download lands a file its hold kept, as it is, or the very
    /// audio they heard, marked "kept by you, version not proven", and searches for nothing.
    pub keep_anyway: bool,
    /// Whose keep it is: a file a keep lands counts as kept only for them.
    pub keep_for: Vec<String>,
    /// Files of the song that other people's requests landed while this one waited behind them,
    /// which its own gates judge before anything is fetched.
    pub landed: Vec<String>,
    /// Other people of the hold judge the same held files on requests of their own: a held file
    /// this download's gates refuse stays for them.
    pub held_for_others: bool,
    /// Which lossless sources a Soulseek download asks; None asks both in the placement's order.
    pub lossless_member: Option<LosslessMember>,
}

/// What a resumed hold brings to its download: the files it held, which the download checks
/// before any source, the labels of those Lidarr brought, candidate origins, accumulated refusal
/// state, and whether other people of the hold judge the same files on requests of their own.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HeldFiles {
    pub files: Vec<String>,
    pub lidarr: Vec<HeldLidarrFile>,
    pub origins: Vec<HeldFileOrigin>,
    pub hold_refusals: u32,
    pub mornye_refused: bool,
    pub progress: HeldProgress,
    pub shared: bool,
}

impl HeldFiles {
    /// These held files, the labels of those Lidarr brought, judged by one person's request alone.
    pub fn of(files: Vec<String>, lidarr: Vec<HeldLidarrFile>) -> Self {
        HeldFiles {
            files,
            lidarr,
            origins: Vec::new(),
            hold_refusals: 0,
            mornye_refused: false,
            progress: HeldProgress::default(),
            shared: false,
        }
    }

    /// Attaches candidate origins and persisted refusal progress from a `HeldAcquisition` or retry.
    pub fn with_context(
        mut self,
        origins: Vec<HeldFileOrigin>,
        hold_refusals: u32,
        mornye_refused: bool,
        progress: HeldProgress,
    ) -> Self {
        self.origins = origins;
        self.hold_refusals = hold_refusals;
        self.mornye_refused = mornye_refused;
        self.progress = progress;
        self
    }
}

/// One queued request to fetch a permanent copy of a track.
pub struct AcquisitionRequest {
    pub provider: String,
    pub external_id: String,

    /// Carried per request rather than inferred from whoever won a race:
    /// heart routing decides song-versus-album scope, while playback never expands to an album.
    pub trigger_album_download: bool,
    pub force_permanent: bool,
    pub is_star: bool,
    pub source_override: Option<DownloadSource>,
    pub notify_on_failure: bool,

    /// A library action's replacement: staged, given the original's identity and only
    /// then moved in. Not joined: a request already in flight runs without it.
    pub replacement: Option<Arc<ReplacementHandoff>>,

    // Set when a heart joins a request a play started. From then on the heart owns the
    // outcome: a failure is reported the way a star's is, and the play leaves the row alone.
    heart_notifies: AtomicBool,
    heart_joined: AtomicBool,

    /// Search the slow, wide way. Settable after queueing, like RequestedBy, so a Better
    /// quality that joins a request already in flight still widens its search.
    upgrade_search: AtomicBool,

    /// Case-insensitive, first spelling kept (`ConcurrentDictionary` with `OrdinalIgnoreCase`).
    requested_by: Mutex<Vec<String>>,

    /// Someone wants this file in the shared library; shared with the download that runs it.
    shared_wanted: Arc<AtomicBool>,
    /// Members who want this file in their own library, first spelling kept.
    pool_members: Mutex<Vec<String>>,
    /// Only a real FLAC file will do.
    pub flac_only: bool,

    /// Why the acquisition runs: set by [`Self::with_origin`] and read into its place. None keeps
    /// the shipped checks.
    pub origin: Option<AcquisitionOrigin>,
    /// The gates of the hearts and plays that asked, one per person and origin, joiners'
    /// included, shared with the download that runs the request.
    gates: Arc<Mutex<Vec<HeartGate>>>,
    /// The files a resumed hold held, which the download checks before any source.
    held_files: Mutex<Vec<String>>,
    /// Those of the held files Lidarr brought, with where their labels are read from.
    held_lidarr: Mutex<Vec<HeldLidarrFile>>,
    /// Candidate provenance for the held files.
    held_origins: Mutex<Vec<HeldFileOrigin>>,
    /// Accumulated held-file refusal count carried from the hold record.
    hold_refusals: AtomicU32,
    /// Whether a held Mornye copy was already refused for this acquisition.
    mornye_refused: AtomicBool,
    /// Chain-shared refusal progress handle.
    held_progress: Mutex<HeldProgress>,
    /// Hearts and plays that joined with a gate of their own: their library, their name and their
    /// claim on the outcome are recorded only once their own gate passes the landed file.
    joiners: Mutex<Vec<GatedJoiner>>,
    /// What a replacement refuses by its original's sound.
    pub deny: Option<SoundDeny>,
    /// The import rule holds a replacement's file to its own gate's R.
    pub import_rule: bool,
    /// The length its queuer stated for the download (a replacement's own).
    pub expected_seconds: Option<u32>,
    /// A person's keep. Only another keep of the same person shares its download.
    keep_anyway: bool,
    /// Whose keep it is: the people of its gates, a file it lands counted as kept for them alone.
    keep_for: Mutex<Vec<String>>,
    /// Files of the song the requests it waited behind landed, which its own gates judge first.
    landed: Mutex<Vec<String>>,
    /// Other people of its hold judge the same held files on requests of their own.
    pub(crate) held_for_others: AtomicBool,
    /// Which lossless sources a Soulseek download of it asks; None asks both in the placement's
    /// order.
    pub lossless_member: Option<LosslessMember>,

    /// Kept arrival number assigned on first line-up or restored from a persisted record.
    arrival_number: AtomicU64,
    /// True once any named person has been associated with this request.
    had_named_askers: AtomicBool,
    /// Non-play askers (lowercase) whose presence makes this request park on a closed gate.
    non_play_askers: Mutex<Vec<String>>,
    /// People (lowercase) who unhearted this song while this request was actively running.
    left_persons: Mutex<HashSet<String>>,
    /// Live heart runs owned by this request until each asker reaches a final outcome.
    heart_runs: Mutex<Vec<(String, HeartRun)>>,
    /// True while a worker run is actively executing this request.
    running_now: AtomicBool,
    /// True when the request was dropped before dispatch (for example after every asker left).
    dropped: AtomicBool,
    /// Signals `true` when the last active asker leaves while the request is running.
    taken_back: RootSend<bool>,
    /// Per-request cancellation token wired into `AcquisitionWorker::run_one`.
    cancel_token: CancellationToken,
    /// True once explicitly cancelled (by admin cancel).
    cancelled: AtomicBool,
    /// Find songs pick captured at dequeue for the picking person, with no expiry once dequeued.
    picked_copy: Mutex<Option<(String, Arc<PickedCopy>)>>,

    pub completion: Completion,
}

/// A heart or play that joined a request in flight with its own gate, waiting for that gate's
/// verdict on the landed file.
#[derive(Debug, Clone)]
struct GatedJoiner {
    users: Vec<String>,
    requested_by: Option<String>,
    target: AcquisitionTarget,
}

impl AcquisitionRequest {
    #[allow(clippy::too_many_arguments)] // one argument per field of the request
    pub fn new(
        provider: impl Into<String>,
        external_id: impl Into<String>,
        is_star: bool,
        trigger_album_download: bool,
        force_permanent: bool,
        source_override: Option<DownloadSource>,
        notify_on_failure: bool,
        replacement: Option<Arc<ReplacementHandoff>>,
    ) -> Self {
        AcquisitionRequest {
            provider: provider.into(),
            external_id: external_id.into(),
            trigger_album_download,
            force_permanent,
            is_star,
            source_override,
            notify_on_failure,
            replacement,
            heart_notifies: AtomicBool::new(false),
            heart_joined: AtomicBool::new(false),
            upgrade_search: AtomicBool::new(false),
            requested_by: Mutex::new(Vec::new()),
            shared_wanted: Arc::new(AtomicBool::new(false)),
            pool_members: Mutex::new(Vec::new()),
            flac_only: false,
            origin: None,
            gates: Arc::new(Mutex::new(Vec::new())),
            held_files: Mutex::new(Vec::new()),
            held_lidarr: Mutex::new(Vec::new()),
            held_origins: Mutex::new(Vec::new()),
            hold_refusals: AtomicU32::new(0),
            mornye_refused: AtomicBool::new(false),
            held_progress: Mutex::new(HeldProgress::default()),
            joiners: Mutex::new(Vec::new()),
            deny: None,
            import_rule: false,
            expected_seconds: None,
            keep_anyway: false,
            keep_for: Mutex::new(Vec::new()),
            landed: Mutex::new(Vec::new()),
            held_for_others: AtomicBool::new(false),
            lossless_member: None,
            arrival_number: AtomicU64::new(0),
            had_named_askers: AtomicBool::new(false),
            non_play_askers: Mutex::new(Vec::new()),
            left_persons: Mutex::new(HashSet::new()),
            heart_runs: Mutex::new(Vec::new()),
            running_now: AtomicBool::new(false),
            dropped: AtomicBool::new(false),
            taken_back: root_channel(false).0,
            cancel_token: CancellationToken::new(),
            cancelled: AtomicBool::new(false),
            picked_copy: Mutex::new(None),
            completion: Completion::default(),
        }
    }

    /// The people this request's sound checks are for, in lower case: the person of each of its
    /// gates; for a play with none, its asker, whose gate its download builds inside; nobody for
    /// any other request that carries no gate (the shipped checks, which every asker shares).
    fn checked_for(&self) -> Vec<String> {
        let mut people: Vec<String> = self
            .gates
            .lock()
            .iter()
            .map(|gate| dotnet::to_lower_invariant(gate.user.trim()))
            .collect();
        if people.is_empty() && self.origin == Some(AcquisitionOrigin::Play) {
            people.extend(
                self.first_requester()
                    .map(|user| dotnet::to_lower_invariant(user.trim())),
            );
        }
        people.sort();
        people.dedup();
        people
    }

    /// Whether `other` may share this request's download: a download that carries a sound check
    /// belongs to one person, so either neither carries one or both carry them for that same one
    /// person; and a person's keep shares only with another keep.
    fn shares_with(&self, other: &AcquisitionRequest) -> bool {
        if self.keep_anyway != other.keep_anyway {
            return false;
        }
        let mine = self.checked_for();
        mine.len() <= 1 && mine == other.checked_for()
    }

    /// Adds the people of a keep's gates to whose keep it is.
    fn add_keepers(&self, gates: &[HeartGate]) {
        let mut keepers = self.keep_for.lock();
        for gate in gates {
            let user = gate.user.trim();
            if !user.is_empty() {
                self.had_named_askers.store(true, Ordering::SeqCst);
            }
            if !keepers.iter().any(|known| eq_ignore_case(known, user)) {
                keepers.push(user.to_string());
            }
        }
    }

    /// Files of the song the requests this one waited behind landed: its own gates judge them
    /// before anything is fetched.
    pub fn landed(&self) -> Vec<String> {
        self.landed.lock().clone()
    }

    /// A heart or play joining with its own gates: its library and its name wait for its own
    /// gate's verdict on the landed file. A heart joining a play claims the outcome at once: from
    /// now on the play leaves the row alone, whether the download lands or fails, and the heart's
    /// own chain goes on from it.
    fn join_gated(
        &self,
        gates: &[HeartGate],
        requested_by: Option<&str>,
        target: &AcquisitionTarget,
        heart: Option<bool>,
    ) {
        for gate in gates {
            self.add_gate(gate.clone());
        }
        if let Some(notify) = heart {
            self.join_heart(notify);
        }
        self.joiners.lock().push(GatedJoiner {
            users: gates.iter().map(|gate| gate.user.trim().to_string()).collect(),
            requested_by: requested_by.map(str::to_string),
            target: target.clone(),
        });
    }

    /// The file landed: every gated joiner whose own gate passed it is recorded now, with its
    /// library and its name; one with no such verdict (its gate did not pass the file, or never
    /// judged it) gets neither. A joiner that brought no gate is recorded as before.
    pub(crate) fn settle_joiners(&self) {
        let joiners = std::mem::take(&mut *self.joiners.lock());
        let ledger = self.completion.ledger();
        for joiner in joiners {
            if !joiner.users.is_empty() && !joiner.users.iter().any(|user| ledger.accepted(user)) {
                debug!(
                    "{} joined {} and its own gate did not pass the file; no link and no attribution",
                    joiner.users.join(", "),
                    self.key()
                );
                continue;
            }
            self.add_requester(joiner.requested_by.as_deref());
            self.add_target(&joiner.target);
        }
    }

    /// Adds files a resumed hold held, which the download checks before any source, with the
    /// labels of those Lidarr brought.
    pub fn add_held_files(&self, files: &[String], lidarr: &[HeldLidarrFile]) {
        let mut held = self.held_files.lock();
        for file in files {
            if !held.contains(file) {
                held.push(file.clone());
            }
        }
        let mut labeled = self.held_lidarr.lock();
        for file in lidarr {
            if files.contains(&file.path) && !labeled.iter().any(|known| known.path == file.path) {
                labeled.push(file.clone());
            }
        }
    }

    /// Applies the complete `HeldFiles` payload (files, Lidarr labels, candidate origins,
    /// refusal progress, and shared flag) to this request.
    pub fn add_held(&self, held: &HeldFiles) {
        self.add_held_files(&held.files, &held.lidarr);
        let mut origins = self.held_origins.lock();
        for origin in &held.origins {
            if held.files.contains(&origin.path) && !origins.iter().any(|known| known.path == origin.path) {
                origins.push(origin.clone());
            }
        }
        self.hold_refusals.fetch_max(held.hold_refusals, Ordering::SeqCst);
        if held.mornye_refused {
            self.mornye_refused.store(true, Ordering::SeqCst);
        }
        self.held_progress.lock().merge(&held.progress);
        if held.shared {
            self.held_for_others.store(true, Ordering::SeqCst);
        }
    }

    /// The same request, wanting only a real FLAC file.
    pub fn with_flac_only(mut self, flac_only: bool) -> Self {
        self.flac_only = flac_only;
        self
    }

    /// The same request, asking only `lossless_member` of the lossless sources.
    pub fn with_lossless_member(mut self, lossless_member: Option<LosslessMember>) -> Self {
        self.lossless_member = lossless_member;
        self
    }

    /// The same request, run for `origin`.
    pub fn with_origin(mut self, origin: AcquisitionOrigin) -> Self {
        self.origin = Some(origin);
        self
    }

    /// Adds the gate of one heart or play that asked: one per person and origin, a later one
    /// replacing the earlier. Safe to call after the request is queued, so a joiner is gated on
    /// its own.
    pub fn add_gate(&self, gate: HeartGate) {
        let user = gate.user.trim();
        if !user.is_empty() {
            self.had_named_askers.store(true, Ordering::SeqCst);
            if !is_play_origin(gate.origin) {
                self.record_non_play_asker(user);
            }
        }
        let mut gates = self.gates.lock();
        match gates
            .iter_mut()
            .find(|known| known.origin == gate.origin && eq_ignore_case(known.user.trim(), gate.user.trim()))
        {
            Some(known) => *known = gate,
            None => gates.push(gate),
        }
    }

    /// Every gate of the request, the first asker's first.
    pub fn gates(&self) -> Vec<HeartGate> {
        self.gates.lock().clone()
    }

    /// Records whose library this is for. Safe to call after the request is queued: a member
    /// who joins gets a link when the file lands, and anyone who wants it shared makes it so.
    pub fn add_target(&self, target: &AcquisitionTarget) {
        match target {
            AcquisitionTarget::Shared => self.shared_wanted.store(true, Ordering::SeqCst),
            AcquisitionTarget::Member(user) => {
                let user = user.trim();
                if user.is_empty() {
                    return;
                }
                self.had_named_askers.store(true, Ordering::SeqCst);
                let mut members = self.pool_members.lock();
                if !members.iter().any(|name| eq_ignore_case(name, user)) {
                    members.push(user.to_string());
                }
            }
        }
    }

    /// Whether someone wants this file in the shared library.
    pub fn wants_shared(&self) -> bool {
        self.shared_wanted.load(Ordering::SeqCst)
    }

    /// Every member who wants this file in their own library.
    pub fn pool_members(&self) -> Vec<String> {
        self.pool_members.lock().clone()
    }

    /// Where the file goes: the family pool for these members when only members asked for it,
    /// else None (the shared library, as always).
    pub fn pool_destination(&self) -> Option<Vec<String>> {
        let members = self.pool_members();
        (!members.is_empty() && !self.wants_shared()).then_some(members)
    }

    /// Where this request's file goes and what it must be, as the worker reads it now.
    pub fn place(&self) -> AcquisitionPlace {
        AcquisitionPlace {
            pool_members: self.pool_destination(),
            flac_only: self.flac_only,
            origin: self.origin,
            gates: self.gates(),
            live_gates: SharedGates(Some(Arc::clone(&self.gates))),
            live_shared: SharedWanted(Some(Arc::clone(&self.shared_wanted))),
            held_files: self.held_files.lock().clone(),
            held_lidarr: self.held_lidarr.lock().clone(),
            held_origins: self.held_origins.lock().clone(),
            hold_refusals: self.hold_refusals.load(Ordering::SeqCst),
            mornye_refused: self.mornye_refused.load(Ordering::SeqCst),
            held_progress: self.held_progress.lock().clone(),
            ledger: self.completion.ledger().clone(),
            deny: self.deny.clone(),
            import_rule: self.import_rule,
            expected_seconds: self.expected_seconds,
            keep_anyway: self.keep_anyway,
            keep_for: self.keep_for.lock().clone(),
            landed: self.landed(),
            held_for_others: self.held_for_others.load(Ordering::SeqCst),
            lossless_member: self.lossless_member,
        }
    }

    /// The first person who asked, which is whose turn this request takes in the star queue.
    pub fn first_requester(&self) -> Option<String> {
        self.requested_by.lock().first().cloned()
    }

    pub fn heart_joined(&self) -> bool {
        self.heart_joined.load(Ordering::SeqCst)
    }

    pub fn notifies_on_failure(&self) -> bool {
        (self.is_star && self.notify_on_failure) || self.heart_notifies.load(Ordering::SeqCst)
    }

    pub(crate) fn join_heart(&self, notify_on_failure: bool) {
        if notify_on_failure {
            self.heart_notifies.store(true, Ordering::SeqCst);
        }
        self.heart_joined.store(true, Ordering::SeqCst);
    }

    pub fn upgrade_search(&self) -> bool {
        self.upgrade_search.load(Ordering::SeqCst)
    }

    pub(crate) fn ask_for_upgrade_search(&self) {
        self.upgrade_search.store(true, Ordering::SeqCst);
    }

    /// Every user who asked for this track, not only the one who asked first.
    ///
    /// A star for a track already in flight joins this request rather than queueing a second
    /// transfer, so whoever wins that race is an accident of timing. Attributing the file to
    /// them alone would drop everyone else who asked for the same thing.
    pub fn requested_by(&self) -> Vec<String> {
        let mut names = self.requested_by.lock().clone();
        names.sort_by(|a, b| compare_ordinal_ignore_case(a, b));
        names
    }

    /// Everyone this request names: its askers, its gates' people, its joiners and whose keep it is.
    fn names(&self) -> Vec<String> {
        let mut names = self.requested_by.lock().clone();
        names.extend(self.gates.lock().iter().map(|gate| gate.user.clone()));
        for joiner in self.joiners.lock().iter() {
            names.extend(joiner.users.iter().cloned());
            names.extend(joiner.requested_by.clone());
        }
        names.extend(self.keep_for.lock().iter().cloned());
        names
    }

    /// Record one more asker. Safe to call after the request is already queued.
    pub(crate) fn add_requester(&self, username: Option<&str>) {
        let Some(username) = username.filter(|u| !dotnet::is_blank(u)) else {
            return;
        };
        let username = username.trim();
        self.had_named_askers.store(true, Ordering::SeqCst);
        let mut names = self.requested_by.lock();
        if !names.iter().any(|name| eq_ignore_case(name, username)) {
            names.push(username.to_string());
        }
    }

    /// Records a person whose request is not play-only (heart, album heart, import, family
    /// request, replacement, or Find songs pick).
    pub(crate) fn record_non_play_asker(&self, username: &str) {
        let lower = to_lower_invariant(username.trim());
        if lower.is_empty() {
            return;
        }
        let mut list = self.non_play_askers.lock();
        if !list.contains(&lower) {
            list.push(lower);
        }
    }

    /// Kept arrival number for this request, or `0` before assignment.
    pub fn arrival_number(&self) -> u64 {
        self.arrival_number.load(Ordering::Acquire)
    }

    /// Sets the kept arrival number unconditionally (used on re-entry of loaded records).
    pub fn set_arrival_number(&self, arrival: u64) {
        self.arrival_number.store(arrival, Ordering::Release);
    }

    /// Returns the existing arrival number if non-zero, otherwise assigns one from `allocate`.
    fn ensure_arrival_number(&self, allocate: impl FnOnce() -> u64) -> u64 {
        let current = self.arrival_number.load(Ordering::Acquire);
        if current != 0 {
            return current;
        }
        let assigned = allocate();
        match self
            .arrival_number
            .compare_exchange(0, assigned, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => assigned,
            Err(existing) => existing,
        }
    }

    /// Whether this request is currently running on a worker slot.
    pub fn is_running(&self) -> bool {
        self.running_now.load(Ordering::Acquire)
    }

    pub(crate) fn set_running(&self, running: bool) {
        self.running_now.store(running, Ordering::Release);
    }

    /// Whether this request has been dropped before dispatch.
    pub fn is_dropped(&self) -> bool {
        self.dropped.load(Ordering::Acquire)
    }

    pub(crate) fn mark_dropped(&self) {
        self.dropped.store(true, Ordering::Release);
    }

    /// Subscribes to the signal that fires `true` only when the last active asker leaves while
    /// this request is running.
    pub fn taken_back_signal(&self) -> RootSignal<bool> {
        self.taken_back.subscribe()
    }

    /// The per-request cancellation token passed to the download worker.
    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel_token.clone()
    }

    /// Whether this request was explicitly cancelled.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    /// Marks this request cancelled, cancels its worker token, and signals taken-back so any
    /// running transfer or gate wait aborts promptly.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.cancel_token.cancel();
        self.taken_back.send(true);
    }

    /// Attaches a person's live [`HeartRun`] to this request so take-back cleanup waits until
    /// this request reaches a final outcome for that person.
    #[allow(dead_code, reason = "used by coordinator callers when wiring heart runs")]
    pub(crate) fn attach_heart_run(&self, person: &str, run: HeartRun) {
        let lower = to_lower_invariant(person.trim());
        if !lower.is_empty() {
            self.had_named_askers.store(true, Ordering::SeqCst);
        }
        self.heart_runs.lock().push((lower, run));
    }

    /// Removes and returns one person's [`HeartRun`]s so the caller can drop them outside locks.
    pub(crate) fn take_heart_runs_for(&self, person: &str) -> Vec<HeartRun> {
        let lower = to_lower_invariant(person.trim());
        let mut runs = self.heart_runs.lock();
        let mut removed = Vec::new();
        let mut kept = Vec::with_capacity(runs.len());
        for (who, run) in runs.drain(..) {
            if who == lower {
                removed.push(run);
            } else {
                kept.push((who, run));
            }
        }
        *runs = kept;
        removed
    }

    /// Removes and returns a single [`HeartRun`] for `person` if present.
    #[allow(
        dead_code,
        reason = "used by coordinator callers when ending one person's heart run"
    )]
    pub(crate) fn take_heart_run(&self, person: &str) -> Option<HeartRun> {
        let lower = to_lower_invariant(person.trim());
        let mut runs = self.heart_runs.lock();
        let pos = runs.iter().position(|(who, _)| *who == lower)?;
        Some(runs.remove(pos).1)
    }

    /// Removes and returns every [`HeartRun`] currently held by this request.
    pub(crate) fn take_all_heart_runs(&self) -> Vec<HeartRun> {
        self.heart_runs.lock().drain(..).map(|(_, run)| run).collect()
    }

    /// Removes and returns every `(person_lower, HeartRun)` currently held by this request.
    pub(crate) fn take_all_heart_runs_named(&self) -> Vec<(String, HeartRun)> {
        self.heart_runs.lock().drain(..).collect()
    }

    /// Attaches a Find songs pick for `person` once dequeued (no expiry once attached).
    pub fn set_picked_copy(&self, person: impl Into<String>, copy: Arc<PickedCopy>) {
        *self.picked_copy.lock() = Some((person.into(), copy));
    }

    /// Returns the attached Find songs pick and the person who picked it, if any.
    pub fn picked_copy(&self) -> Option<(String, Arc<PickedCopy>)> {
        self.picked_copy.lock().clone()
    }

    /// Returns the attached Find songs pick only when this request's origin is `SongFinderPick`
    /// and the pick belongs to `person`.
    pub fn picked_copy_for(&self, person: &str) -> Option<Arc<PickedCopy>> {
        if self.origin != Some(AcquisitionOrigin::SongFinderPick) {
            return None;
        }
        let guard = self.picked_copy.lock();
        let (owner, copy) = guard.as_ref()?;
        eq_ignore_case(owner.trim(), person.trim()).then(|| Arc::clone(copy))
    }

    /// Active people still waiting on this request (excluding anyone who left while running).
    pub fn active_names(&self) -> Vec<String> {
        let left = self.left_persons.lock();
        let mut names = Vec::new();
        for name in self.names() {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                continue;
            }
            let lower = to_lower_invariant(trimmed);
            if !left.contains(&lower) && !names.iter().any(|n: &String| eq_ignore_case(n, trimmed)) {
                names.push(trimmed.to_string());
            }
        }
        names
    }

    /// Whether at least one active asker still remains on this request.
    pub fn has_active_askers(&self) -> bool {
        if self.is_dropped() {
            return false;
        }
        if !self.had_named_askers.load(Ordering::SeqCst) {
            return true;
        }
        !self.active_names().is_empty()
    }

    /// Whether this request should park when it meets a closed gate, decided by its active askers
    /// right now rather than its initial origin alone.
    pub fn should_park(&self) -> bool {
        if !self.has_active_askers() {
            return false;
        }
        if !self.had_named_askers.load(Ordering::SeqCst) {
            return self.is_star
                || self.heart_joined()
                || self.origin.is_some_and(|origin| !is_play_origin(origin));
        }
        let left = self.left_persons.lock();
        let non_play = self.non_play_askers.lock();
        if non_play.iter().any(|who| !left.contains(who)) {
            return true;
        }
        if self
            .gates
            .lock()
            .iter()
            .any(|gate| !is_play_origin(gate.origin) && !left.contains(&to_lower_invariant(gate.user.trim())))
        {
            return true;
        }
        // Fallback for non-play requests whose askers were added directly via `add_requester`.
        if self.is_star || self.origin.is_some_and(|origin| !is_play_origin(origin)) {
            return self
                .requested_by
                .lock()
                .iter()
                .any(|name| !left.contains(&to_lower_invariant(name.trim())));
        }
        false
    }

    /// Computes the live target set from the active destinations remaining on this request.
    /// Every download stages under `<music>/.octo-incoming`, so `MusicRoot` is always included;
    /// `Pool` is added whenever any remaining destination targets a member's pool library.
    pub fn live_target_set(&self) -> TargetSet {
        let left = self.left_persons.lock();
        let has_member = self
            .pool_members
            .lock()
            .iter()
            .any(|name| !left.contains(&to_lower_invariant(name.trim())))
            || self.joiners.lock().iter().any(|joiner| {
                matches!(
                    &joiner.target,
                    AcquisitionTarget::Member(user) if !left.contains(&to_lower_invariant(user.trim()))
                )
            });
        TargetSet::for_places(self.wants_shared(), has_member)
    }

    /// Removes `person` from every asker list when the request is not actively running, returning
    /// any removed [`HeartRun`]s. Returns `true` if `person` was named on this request.
    fn remove_person_idle(&self, person: &str) -> (bool, Vec<HeartRun>) {
        let lower = to_lower_invariant(person.trim());
        let mut matched = false;
        {
            let mut names = self.requested_by.lock();
            let before = names.len();
            names.retain(|n| to_lower_invariant(n.trim()) != lower);
            if names.len() != before {
                matched = true;
            }
        }
        {
            let mut members = self.pool_members.lock();
            let before = members.len();
            members.retain(|n| to_lower_invariant(n.trim()) != lower);
            if members.len() != before {
                matched = true;
            }
        }
        {
            let mut gates = self.gates.lock();
            let before = gates.len();
            gates.retain(|g| to_lower_invariant(g.user.trim()) != lower);
            if gates.len() != before {
                matched = true;
            }
        }
        {
            let mut joiners = self.joiners.lock();
            let before = joiners.len();
            joiners.retain(|j| {
                let by_req = j
                    .requested_by
                    .as_deref()
                    .is_some_and(|u| to_lower_invariant(u.trim()) == lower);
                let by_user = j.users.iter().any(|u| to_lower_invariant(u.trim()) == lower);
                !(by_req || by_user)
            });
            if joiners.len() != before {
                matched = true;
            }
        }
        {
            let mut keep_for = self.keep_for.lock();
            let before = keep_for.len();
            keep_for.retain(|n| to_lower_invariant(n.trim()) != lower);
            if keep_for.len() != before {
                matched = true;
            }
        }
        {
            let mut non_play = self.non_play_askers.lock();
            let before = non_play.len();
            non_play.retain(|n| *n != lower);
            if non_play.len() != before {
                matched = true;
            }
        }
        let runs = self.take_heart_runs_for(person);
        if !runs.is_empty() {
            matched = true;
        }
        (matched, runs)
    }

    /// Prunes anyone recorded in `left_persons` once a run stops running (before parking).
    fn drain_left_persons(&self) -> Vec<HeartRun> {
        let left: Vec<String> = self.left_persons.lock().drain().collect();
        let mut runs = Vec::new();
        for person in left {
            let (_, removed) = self.remove_person_idle(&person);
            runs.extend(removed);
        }
        runs
    }

    /// Marks `person` as left while the request is running; fires `taken_back` when no active
    /// asker remains.
    fn mark_person_left_while_running(&self, person: &str) -> bool {
        let lower = to_lower_invariant(person.trim());
        let named = self
            .names()
            .iter()
            .any(|name| to_lower_invariant(name.trim()) == lower);
        if !named {
            return false;
        }
        self.left_persons.lock().insert(lower);
        if !self.has_active_askers() {
            self.taken_back.send(true);
        }
        true
    }

    /// `provider:id`, whoever it is for: a second member joins the download in flight. A
    /// request for a real FLAC copy is its own job.
    pub fn key(&self) -> String {
        acquisition_key(&self.provider, &self.external_id, self.flac_only)
    }
}

fn is_play_origin(origin: AcquisitionOrigin) -> bool {
    matches!(origin, AcquisitionOrigin::Play)
}

/// Runs when a play is skipped because another is still waiting: a test seam.
#[cfg(test)]
pub(crate) type OnSkippedPlay = Arc<dyn Fn() + Send + Sync>;

/// Whether stars take turns per person now.
pub type FairTurns = Arc<dyn Fn() -> bool + Send + Sync>;

/// Holds a wake until AcoustID's lane gives a turn again: the AcoustID client's `hold_lookup`.
pub type TurnWaiter = Arc<dyn Fn(Box<dyn FnOnce() + Send>) + Send + Sync>;

/// Which step a parked request will run from once its wake ticket releases.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParkStage {
    Start,
    Settle { path: String },
}

/// Whether a parked entry is still waiting on its wake ticket or ready for dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParkState {
    Parked,
    Released,
}

/// Outcome of [`TrackAcquisitionQueue::park`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParkResult {
    /// Entry inserted into the parked list (`released_at_insert` is true when its wake ticket had
    /// already fired before insert completed).
    Parked { released_at_insert: bool },
    /// Every asker left before insert; claim was released and completion set to `QueueTakenBack`.
    TakenBack,
    /// Only play-type askers remained; claim was released and completion set to `QueueGateClosed`.
    PlayOnlyClosed,
}

/// One member waiting on a parked settle-only link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettleMember {
    pub person: String,
    pub origin: SettleOrigin,
    pub pool_path: String,
}

/// A released settle-only entry ready for its pool settle runner.
#[allow(
    dead_code,
    reason = "used by pool settle callers when draining released settle entries"
)]
pub(crate) struct ReleasedSettle {
    pub provider: String,
    pub external_id: String,
    pub placed_path: String,
    pub size: u64,
    pub mtime_ns: i64,
    pub targets: TargetSet,
    pub members: Vec<SettleMember>,
    pub heart_runs: Vec<(String, HeartRun)>,
}

/// Read-only view of one parked queue entry for status endpoints and diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParkedEntryView {
    pub key: String,
    pub provider: String,
    pub external_id: String,
    pub kept_arrival: u64,
    pub targets: TargetSet,
    pub parked_on: Target,
    pub parked_line: String,
    pub stage: ParkStage,
    pub state: ParkState,
    pub is_follower: bool,
    pub owns_parked_record: bool,
}

/// Status counts of currently parked queue work for the dashboard card and activity views.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParkedSummary {
    pub total: usize,
    /// Counts indexed by target slot: `[MusicRoot, Pool]`. Record followers are counted under
    /// their owner's parked target.
    pub by_target: [usize; 2],
    pub by_origin: Vec<(Option<AcquisitionOrigin>, usize)>,
    pub settle_count: usize,
}

/// Re-entry callback invoked once a loaded `gate-parked.json` record's targets open.
#[async_trait]
pub trait ReentryRunner: Send + Sync {
    async fn reenter_request(&self, record: ParkedRequestRecord, unlocked: Unlocked);
    async fn reenter_settle(&self, record: ParkedSettleRecord, unlocked: Unlocked);
}

fn target_slot(target: Target) -> usize {
    match target {
        Target::MusicRoot => 0,
        Target::Pool => 1,
    }
}

struct ParkedEntry {
    id: u64,
    request: Arc<AcquisitionRequest>,
    kept_arrival: u64,
    targets: TargetSet,
    parked_on: Target,
    parked_line: String,
    stage: ParkStage,
    state: ParkState,
    dropped: bool,
    is_follower: bool,
    owns_parked_record: bool,
    on_drop_record: Option<Box<dyn FnOnce() + Send>>,
}

struct ParkedSettleEntry {
    id: u64,
    provider: String,
    external_id: String,
    placed_path: String,
    size: u64,
    mtime_ns: i64,
    targets: TargetSet,
    parked_on: Target,
    members: Vec<SettleMember>,
    heart_runs: Vec<(String, HeartRun)>,
    state: ParkState,
    dropped: bool,
}

struct ReleasedReentry {
    request: Arc<AcquisitionRequest>,
    kept_arrival: u64,
    dropped: bool,
}

#[derive(Default)]
struct ParkedList {
    next_id: u64,
    entries: Vec<Park<ParkedEntry>>,
    settles: Vec<Park<ParkedSettleEntry>>,
    reentered: Vec<ReleasedReentry>,
}

impl ParkedList {
    fn next_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn is_request_parked(&self, req: &Arc<AcquisitionRequest>) -> bool {
        self.entries.iter().any(|p| {
            Arc::ptr_eq(&p.item().request, req) && p.item().state == ParkState::Parked && !p.item().dropped
        })
    }

    fn has_entry_for(&self, req: &Arc<AcquisitionRequest>) -> bool {
        self.entries
            .iter()
            .any(|p| Arc::ptr_eq(&p.item().request, req) && !p.item().dropped)
            || self
                .reentered
                .iter()
                .any(|r| Arc::ptr_eq(&r.request, req) && !r.dropped)
    }

    fn is_entry_released(&self, req: &Arc<AcquisitionRequest>) -> bool {
        self.entries.iter().any(|p| {
            Arc::ptr_eq(&p.item().request, req) && p.item().state == ParkState::Released && !p.item().dropped
        }) || self
            .reentered
            .iter()
            .any(|r| Arc::ptr_eq(&r.request, req) && !r.dropped)
    }
}

struct StarLineEntry {
    arrival: u64,
    request: Arc<AcquisitionRequest>,
    /// True for fresh stars taken from the bounded `stars` channel; false for released parked
    /// requests and re-entered records (never decremented from `waiting_stars`).
    counted: bool,
}

struct Receivers {
    #[allow(
        clippy::disallowed_types,
        reason = "the queue's inbox, received at the loop's top holding nothing"
    )]
    stars: mpsc::Receiver<Arc<AcquisitionRequest>>,
    #[allow(
        clippy::disallowed_types,
        reason = "the queue's inbox, received at the loop's top holding nothing"
    )]
    plays: mpsc::Receiver<Arc<AcquisitionRequest>>,
    /// Stars taken off the channel or released from the parked list, by whose turn they take
    /// (the first requester, ignoring case; nobody is ""). Each entry carries its arrival number
    /// and whether it counts toward the bounded star channel capacity.
    waiting_stars: IndexMap<String, VecDeque<StarLineEntry>>,
    /// Consecutive plays dispatched while at least one star was waiting.
    play_streak: usize,
}

impl Receivers {
    /// Takes every fresh star waiting in the channel into the per-person lines.
    fn take_waiting_stars(&mut self, allocate_arrival: &dyn Fn() -> u64) {
        while let Ok(star) = self.stars.try_recv() {
            let arrival = star.ensure_arrival_number(allocate_arrival);
            self.line_up(star, arrival, true);
        }
    }

    fn line_up(&mut self, star: Arc<AcquisitionRequest>, arrival: u64, counted: bool) {
        let turn = star
            .first_requester()
            .map(|name| dotnet::to_lower_invariant(name.trim()))
            .unwrap_or_default();
        self.waiting_stars
            .entry(turn)
            .or_default()
            .push_back(StarLineEntry {
                arrival,
                request: star,
                counted,
            });
    }

    /// Inserts released parked or re-entered requests ahead of fresh stars in each person's line
    /// (preserving kept arrival order within each person's batch).
    fn prepend_released(&mut self, mut released: Vec<(u64, Arc<AcquisitionRequest>)>) {
        if released.is_empty() {
            return;
        }
        released.sort_by_key(|(arrival, _)| *arrival);
        // Group by turn while preserving kept order within each person, then push to the front in
        // reverse so the lowest arrival ends up at index 0.
        let mut by_turn: IndexMap<String, Vec<(u64, Arc<AcquisitionRequest>)>> = IndexMap::new();
        for (arrival, req) in released {
            let turn = req
                .first_requester()
                .map(|name| dotnet::to_lower_invariant(name.trim()))
                .unwrap_or_default();
            by_turn.entry(turn).or_default().push((arrival, req));
        }
        for (turn, entries) in by_turn {
            let line = self.waiting_stars.entry(turn).or_default();
            for (arrival, req) in entries.into_iter().rev() {
                line.push_front(StarLineEntry {
                    arrival,
                    request: req,
                    counted: false,
                });
            }
        }
    }

    /// Drops any already-dropped entries sitting in `waiting_stars`, decrementing `waiting_stars`
    /// only for counted fresh entries.
    fn prune_dropped(&mut self, waiting_stars_counter: &AtomicUsize) {
        let mut empty_keys = Vec::new();
        for (turn, line) in &mut self.waiting_stars {
            let mut kept = VecDeque::with_capacity(line.len());
            while let Some(entry) = line.pop_front() {
                if entry.request.is_dropped() {
                    if entry.counted {
                        waiting_stars_counter.fetch_sub(1, Ordering::SeqCst);
                    }
                } else {
                    kept.push_back(entry);
                }
            }
            *line = kept;
            if line.is_empty() {
                empty_keys.push(turn.clone());
            }
        }
        for key in empty_keys {
            self.waiting_stars.shift_remove(&key);
        }
    }

    fn has_star(&self) -> bool {
        self.waiting_stars.values().any(|line| !line.is_empty())
    }

    /// The next star. Taking turns, one person at a time: the person at the front gives up one
    /// request and goes to the back of the line while they still have more. Otherwise the star
    /// with the lowest arrival number, whoever asked.
    fn next_star(&mut self, fair: bool) -> Option<StarLineEntry> {
        if fair {
            let (turn, mut line) = self.waiting_stars.shift_remove_index(0)?;
            let star = line.pop_front();
            if !line.is_empty() {
                self.waiting_stars.insert(turn, line);
            }
            return star;
        }
        let first = self
            .waiting_stars
            .values()
            .enumerate()
            .filter_map(|(at, line)| line.front().map(|entry| (entry.arrival, at)))
            .min()?
            .1;
        let line = self.waiting_stars.get_index_mut(first)?.1;
        let star = line.pop_front();
        if line.is_empty() {
            self.waiting_stars.shift_remove_index(first);
        }
        star
    }
}

/// The requests of one song now: the one queued or running, the requests that may not share its
/// download waiting behind it, each its own, in the order they came, and the files the song's
/// requests landed meanwhile.
struct SongRequests {
    running: Arc<AcquisitionRequest>,
    behind: VecDeque<Arc<AcquisitionRequest>>,
    landed: Vec<String>,
}

impl SongRequests {
    fn new(running: Arc<AcquisitionRequest>) -> Self {
        SongRequests {
            running,
            behind: VecDeque::new(),
            landed: Vec::new(),
        }
    }

    /// The request of the song `request` may share: the one running, else one waiting behind it.
    fn sharing(&self, request: &AcquisitionRequest) -> Option<Arc<AcquisitionRequest>> {
        std::iter::once(&self.running)
            .chain(self.behind.iter())
            .find(|known| known.shares_with(request))
            .cloned()
    }
}

/// Where a new request of a song went.
enum Claimed {
    /// Nothing of the song was queued: it is the song's request now.
    New,
    /// It shares this request of the song.
    Joins(Arc<AcquisitionRequest>),
    /// It waits behind the song's running request as its own.
    Behind,
}

/// Serializes permanent-copy downloads onto a single background worker.
///
/// The point is that a download must never be tied to the HTTP request that asked for it.
/// Playing a track used to run the whole Soulseek transfer inside the stream request, so a
/// client giving up canceled the transfer mid-flight while slskd finished the file anyway,
/// and Octo kept no record of it (issue #9).
///
/// Stars get their own channel and are never dropped: a star is explicit user intent,
/// whereas a play is a hint that can be shed under load.
pub struct TrackAcquisitionQueue {
    plays: mpsc::Sender<Arc<AcquisitionRequest>>,
    stars: mpsc::Sender<Arc<AcquisitionRequest>>,
    /// The single reader's end of both channels.
    receivers: tokio::sync::Mutex<Receivers>,

    // Producer-side, so a duplicate never consumes a queue slot at all. Consumer-side dedup
    // would be too late: Feishin re-requests /rest/stream on seek, so duplicates are routine.
    in_flight: Mutex<HashMap<String, SongRequests>>,

    /// Unbounded list of parked requests, parked settles, and released re-entered records.
    /// Lock order: `in_flight`, then `parked`; `receivers`, then `parked`. Never held across I/O
    /// or awaits.
    parked: Arc<Mutex<ParkedList>>,

    /// Wakes `dequeue` when any parked entry transitions to `Released` or a re-entered record
    /// arrives.
    #[allow(
        clippy::disallowed_types,
        reason = "the queue's parked-entry release wake, awaited at the dispatcher's top holding nothing"
    )]
    parked_wake: Arc<Notify>,

    /// Monotonic arrival counter for fresh stars, seeded above any loaded record's kept number.
    next_arrival: AtomicU64,

    // Requests in the plays channel that the worker has not taken yet.
    waiting_plays: AtomicI32,

    // Fresh stars queued and not yet handed out, in the channel or lined up per person: the bound
    // counts both, so lining stars up never lets more than STAR_CAPACITY wait. Released parked
    // and re-entered entries never count toward this bound.
    waiting_stars: AtomicUsize,

    /// Whether stars take turns per person (while Family is on); otherwise first in, first out.
    fair_turns: FairTurns,

    /// Wakes work whose file waits for AcoustID's bulk turn, once the lane gives turns again.
    turns: Mutex<Option<TurnWaiter>>,

    /// Optional placement gate bundle shared with the coordinator and trickle worker.
    gate_parts: Mutex<Option<GateParts>>,

    /// Optional durable store for `<config>/gate-parked.json`.
    parked_store: Mutex<Option<Arc<GateParkedStore>>>,

    /// Optional live settings (reads `Gate:PlayStreakMax`).
    settings: Mutex<Option<Arc<SettingsStore>>>,

    /// Optional Find songs pick registry taken at dequeue onto `SongFinderPick` requests.
    picks: Mutex<Option<Arc<DownloadPicks>>>,

    #[cfg(test)]
    on_skipped_play: Mutex<Option<OnSkippedPlay>>,
}

impl Default for TrackAcquisitionQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl TrackAcquisitionQueue {
    // A play storm (skipping through a queue) must not be able to enqueue unbounded work,
    // but a star must always land, so the two channels are bounded differently.
    const PLAY_CAPACITY: usize = 32;
    const STAR_CAPACITY: usize = 512;
    const DEFAULT_PLAY_STREAK_MAX: usize = 3;

    pub fn new() -> Self {
        #[allow(
            clippy::disallowed_methods,
            reason = "the queue's inbox, received at the loop's top holding nothing"
        )]
        let (plays, plays_rx) = mpsc::channel(Self::PLAY_CAPACITY);
        #[allow(
            clippy::disallowed_methods,
            reason = "the queue's inbox, received at the loop's top holding nothing"
        )]
        let (stars, stars_rx) = mpsc::channel(Self::STAR_CAPACITY);
        #[allow(
            clippy::disallowed_types,
            clippy::disallowed_methods,
            reason = "the queue's parked-entry release wake, awaited at the dispatcher's top holding nothing"
        )]
        let parked_wake = Arc::new(Notify::new());
        TrackAcquisitionQueue {
            plays,
            stars,
            receivers: tokio::sync::Mutex::new(Receivers {
                stars: stars_rx,
                plays: plays_rx,
                waiting_stars: IndexMap::new(),
                play_streak: 0,
            }),
            in_flight: Mutex::new(HashMap::new()),
            parked: Arc::new(Mutex::new(ParkedList::default())),
            parked_wake,
            next_arrival: AtomicU64::new(1),
            waiting_plays: AtomicI32::new(0),
            waiting_stars: AtomicUsize::new(0),
            fair_turns: Arc::new(|| false),
            turns: Mutex::new(None),
            gate_parts: Mutex::new(None),
            parked_store: Mutex::new(None),
            settings: Mutex::new(None),
            picks: Mutex::new(None),
            #[cfg(test)]
            on_skipped_play: Mutex::new(None),
        }
    }

    /// Wakes work whose file waits for AcoustID's bulk turn through `turns`.
    pub fn use_turns(&self, turns: TurnWaiter) {
        *self.turns.lock() = Some(turns);
    }

    /// Waits until AcoustID's lane gives turns again; false at once when nothing can say so.
    pub async fn wait_for_turn(&self) -> bool {
        let Some(turns) = self.turns.lock().clone() else {
            return false;
        };
        #[allow(
            clippy::disallowed_methods,
            reason = "a rate limiter's turn; its sender never waits on a check"
        )]
        let (woken, wait) = tokio::sync::oneshot::channel::<()>();
        turns(Box::new(move || {
            let _ = woken.send(());
        }));
        wait.await.is_ok()
    }

    /// Stars take turns per person while `fair` says so (Family on); otherwise they keep the
    /// order they arrived in, as they always have.
    pub fn with_fair_turns(mut self, fair: FairTurns) -> Self {
        self.fair_turns = fair;
        self
    }

    /// Attaches the server's placement gate bundle so the queue, coordinator, and trickle share it.
    pub fn with_gate_parts(self, parts: GateParts) -> Self {
        *self.gate_parts.lock() = Some(parts);
        self
    }

    /// Attaches or replaces the placement gate bundle after construction.
    pub fn set_gate_parts(&self, parts: GateParts) {
        *self.gate_parts.lock() = Some(parts);
    }

    /// Returns the server's placement gate bundle when wired.
    pub fn gate_parts(&self) -> Option<GateParts> {
        self.gate_parts.lock().clone()
    }

    /// Attaches the durable `gate-parked.json` store.
    pub fn with_parked_store(self, store: Arc<GateParkedStore>) -> Self {
        *self.parked_store.lock() = Some(store);
        self
    }

    /// Returns the attached `gate-parked.json` store, if any.
    pub fn parked_store(&self) -> Option<Arc<GateParkedStore>> {
        self.parked_store.lock().clone()
    }

    /// Attaches live settings so `PlayStreakMax` is read at dispatch time.
    pub fn with_settings(self, settings: Arc<SettingsStore>) -> Self {
        *self.settings.lock() = Some(settings);
        self
    }

    /// Attaches Find songs picks so `SongFinderPick` requests claim their pick at dequeue.
    pub fn with_picks(self, picks: Arc<DownloadPicks>) -> Self {
        *self.picks.lock() = Some(picks);
        self
    }

    /// Raises the fresh arrival counter to at least `min_next` so fresh requests after a restart
    /// always sort after loaded kept arrival numbers.
    pub fn seed_arrival_counter(&self, min_next: u64) {
        let floor = min_next.max(1);
        self.next_arrival.fetch_max(floor, Ordering::AcqRel);
    }

    fn allocate_arrival(&self) -> u64 {
        self.next_arrival.fetch_add(1, Ordering::AcqRel)
    }

    fn play_streak_max(&self) -> usize {
        self.settings
            .lock()
            .as_ref()
            .map_or(Self::DEFAULT_PLAY_STREAK_MAX, |s| {
                s.current().gate.effective_play_streak_max()
            })
    }

    fn app_token(&self) -> Option<CancellationToken> {
        self.gate_parts
            .lock()
            .as_ref()
            .map(|parts| parts.gate.app_token().clone())
    }

    /// Plays in the plays lane that the worker has not taken yet.
    pub fn waiting_plays(&self) -> i32 {
        self.waiting_plays.load(Ordering::SeqCst)
    }

    /// Fresh stars currently counted against `STAR_CAPACITY`.
    pub fn waiting_stars_count(&self) -> usize {
        self.waiting_stars.load(Ordering::SeqCst)
    }

    /// Nothing actively queued or running (excludes requests currently parked on a closed gate).
    /// The weekly upgrade and trickle check this so they never jump ahead of active downloads.
    pub fn is_idle(&self) -> bool {
        let in_flight = self.in_flight.lock();
        if in_flight.is_empty() {
            return true;
        }
        let parked = self.parked.lock();
        in_flight.values().all(|song| {
            std::iter::once(&song.running)
                .chain(song.behind.iter())
                .all(|req| parked.is_request_parked(req))
        })
    }

    /// Total parked requests and parked settle-only entries currently waiting on a closed gate.
    pub fn parked_count(&self) -> usize {
        let parked = self.parked.lock();
        let reqs = parked
            .entries
            .iter()
            .filter(|p| p.item().state == ParkState::Parked && !p.item().dropped)
            .count();
        let settles = parked
            .settles
            .iter()
            .filter(|p| p.item().state == ParkState::Parked && !p.item().dropped)
            .count();
        reqs + settles
    }

    /// Currently parked entries waiting on `target` (record followers counted under their owner's
    /// target).
    pub fn parked_for_target(&self, target: Target) -> usize {
        let parked = self.parked.lock();
        let reqs = parked
            .entries
            .iter()
            .filter(|p| {
                let item = p.item();
                item.state == ParkState::Parked && !item.dropped && item.parked_on == target
            })
            .count();
        let settles = parked
            .settles
            .iter()
            .filter(|p| {
                let item = p.item();
                item.state == ParkState::Parked && !item.dropped && item.parked_on == target
            })
            .count();
        reqs + settles
    }

    /// Breakdown of currently parked work by target and origin for status endpoints and cards.
    pub fn parked_summary(&self) -> ParkedSummary {
        let parked = self.parked.lock();
        let mut summary = ParkedSummary::default();
        let mut origins: HashMap<Option<AcquisitionOrigin>, usize> = HashMap::new();
        for p in &parked.entries {
            let item = p.item();
            if item.state != ParkState::Parked || item.dropped {
                continue;
            }
            summary.total += 1;
            summary.by_target[target_slot(item.parked_on)] += 1;
            *origins.entry(item.request.origin).or_insert(0) += 1;
        }
        for p in &parked.settles {
            let item = p.item();
            if item.state != ParkState::Parked || item.dropped {
                continue;
            }
            summary.total += 1;
            summary.settle_count += 1;
            summary.by_target[target_slot(item.parked_on)] += 1;
        }
        let mut by_origin: Vec<(Option<AcquisitionOrigin>, usize)> = origins.into_iter().collect();
        by_origin.sort_by_key(|(origin, _)| origin.map_or("", AcquisitionOrigin::name));
        summary.by_origin = by_origin;
        summary
    }

    /// Snapshot of every non-dropped parked request entry for diagnostics and status cards.
    pub fn parked_entries(&self) -> Vec<ParkedEntryView> {
        let parked = self.parked.lock();
        parked
            .entries
            .iter()
            .filter(|p| !p.item().dropped)
            .map(|p| {
                let item = p.item();
                ParkedEntryView {
                    key: item.request.key(),
                    provider: item.request.provider.clone(),
                    external_id: item.request.external_id.clone(),
                    kept_arrival: item.kept_arrival,
                    targets: item.targets,
                    parked_on: item.parked_on,
                    parked_line: item.parked_line.clone(),
                    stage: item.stage.clone(),
                    state: item.state,
                    is_follower: item.is_follower,
                    owns_parked_record: item.owns_parked_record,
                }
            })
            .collect()
    }

    /// Whether `key` currently has a parked entry waiting on a closed gate.
    pub fn is_key_parked(&self, key: &str) -> bool {
        let parked = self.parked.lock();
        parked.entries.iter().any(|p| {
            let item = p.item();
            item.state == ParkState::Parked && !item.dropped && item.request.key() == key
        })
    }

    /// Seeds the arrival counter from any loaded `gate-parked.json` records and starts probe loops
    /// plus leftover cleanup for loaded targets when a Tokio runtime is active.
    pub fn prepare_startup_parked(&self) {
        let Some(store) = self.parked_store() else {
            return;
        };
        let highest = store.highest_kept_arrival();
        if highest > 0 {
            self.seed_arrival_counter(highest.saturating_add(1));
        }
        let Some(parts) = self.gate_parts() else {
            return;
        };
        let targets = store.loaded_targets();
        let leftovers = store.loaded_leftovers();
        if targets.is_empty() && leftovers.is_empty() {
            return;
        }
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        for rec in leftovers {
            let paths: Vec<PathBuf> = rec.folders.into_iter().map(PathBuf::from).collect();
            parts.gate.leftover(rec.target, paths);
        }
        if !targets.is_empty() {
            parts.gate.ensure_probe_loops_started(targets);
        }
    }

    /// Starts per-record root tasks for every pending loaded record in `gate-parked.json`.
    ///
    /// Starts each referenced target's probe loop BEFORE any record parks, seeds the fresh arrival
    /// counter above the highest loaded kept arrival number, and awaits each record's own target
    /// set through `PlacementGate::await_free` before invoking `runner`.
    pub fn start_loaded_reentry(self: &Arc<Self>, runner: Arc<dyn ReentryRunner>) -> Vec<RootHandle<()>> {
        let Some(store) = self.parked_store() else {
            return Vec::new();
        };
        let Some(parts) = self.gate_parts() else {
            return Vec::new();
        };

        let pending = store.pending_records();
        self.seed_arrival_counter(store.highest_kept_arrival().saturating_add(1));
        self.spawn_reentry_for_records(&parts, &store, pending, Arc::clone(&runner))
    }

    /// Spawns re-entry root tasks for an explicit slice of records (used both at startup and when
    /// a memory-only store recovers from an I/O error and merges file records).
    pub fn spawn_reentry_for_records(
        self: &Arc<Self>,
        parts: &GateParts,
        store: &Arc<GateParkedStore>,
        records: Vec<GateParkedRecord>,
        runner: Arc<dyn ReentryRunner>,
    ) -> Vec<RootHandle<()>> {
        if records.is_empty() {
            return Vec::new();
        }
        let mut all_targets = TargetSet::empty();
        let mut request_records = Vec::new();
        let mut settle_records = Vec::new();

        for record in records {
            match record {
                GateParkedRecord::Request(r) => {
                    for target in r.effective_targets().iter() {
                        all_targets.insert(target);
                    }
                    request_records.push(r);
                }
                GateParkedRecord::Settle(s) => {
                    for target in s.effective_targets().iter() {
                        all_targets.insert(target);
                    }
                    settle_records.push(s);
                }
                GateParkedRecord::Leftover(l) => {
                    all_targets.insert(l.target);
                    let paths: Vec<PathBuf> = l.folders.into_iter().map(PathBuf::from).collect();
                    parts.gate.leftover(l.target, paths);
                }
            }
        }

        // Start probe loops for every target named by loaded records before any record parks.
        if !all_targets.is_empty() {
            parts.gate.ensure_probe_loops_started(all_targets);
        }

        let mut handles = Vec::with_capacity(request_records.len() + settle_records.len());

        for record in request_records {
            let gate = Arc::clone(&parts.gate);
            let store = Arc::clone(store);
            let runner = Arc::clone(&runner);
            let targets = record.effective_targets();
            let key = record.key();
            let handle = parts.spawner.spawn_top(move |mut unlocked| async move {
                match gate.await_free(&mut unlocked, targets, &GateCancel::none()).await {
                    Ok(_passes) => {
                        if !store.has_request_record(&key) {
                            return;
                        }
                        runner.reenter_request(record, unlocked).await;
                    }
                    Err(CheckAbort::Cancelled | CheckAbort::TakenBack) => {}
                }
            });
            handles.push(handle);
        }

        for record in settle_records {
            let gate = Arc::clone(&parts.gate);
            let store = Arc::clone(store);
            let runner = Arc::clone(&runner);
            let targets = record.effective_targets();
            let key = record.key();
            let handle = parts.spawner.spawn_top(move |mut unlocked| async move {
                match gate.await_free(&mut unlocked, targets, &GateCancel::none()).await {
                    Ok(_passes) => {
                        if !store.has_settle_record(&key) {
                            return;
                        }
                        runner.reenter_settle(record, unlocked).await;
                    }
                    Err(CheckAbort::Cancelled | CheckAbort::TakenBack) => {}
                }
            });
            handles.push(handle);
        }

        handles
    }

    /// The requests of the song (running and behind, plain or FLAC-only) that name `who`.
    fn naming(&self, provider: &str, external_id: &str, who: &str) -> Vec<Arc<AcquisitionRequest>> {
        let requests: Vec<Arc<AcquisitionRequest>> = {
            let in_flight = self.in_flight.lock();
            [false, true]
                .into_iter()
                .filter_map(|flac_only| in_flight.get(&acquisition_key(provider, external_id, flac_only)))
                .flat_map(|song| std::iter::once(&song.running).chain(song.behind.iter()).cloned())
                .collect()
        };
        requests
            .into_iter()
            .filter(|request| {
                request
                    .names()
                    .iter()
                    .any(|name| eq_ignore_case(name.trim(), who.trim()))
            })
            .collect()
    }

    /// Whether every request of the song that names `who` is their own heart's alone: nobody else
    /// named, a heart's origin and gates only, and no replacement, upgrade search or keep.
    pub(crate) fn only_hearts_of(&self, provider: &str, external_id: &str, who: &str) -> bool {
        self.naming(provider, external_id, who).iter().all(|request| {
            request
                .names()
                .iter()
                .all(|name| eq_ignore_case(name.trim(), who.trim()))
                && request.origin == Some(AcquisitionOrigin::Heart)
                && request
                    .gates
                    .lock()
                    .iter()
                    .all(|gate| gate.origin == AcquisitionOrigin::Heart)
                && request.replacement.is_none()
                && request.deny.is_none()
                && !request.upgrade_search.load(Ordering::SeqCst)
                && !request.keep_anyway
        })
    }

    /// Whether any request of the song names `who`.
    pub(crate) fn lists_person(&self, provider: &str, external_id: &str, who: &str) -> bool {
        !self.naming(provider, external_id, who).is_empty()
    }

    /// Whether this song is queued or downloading right now, for anyone.
    pub fn is_in_flight(&self, provider: &str, external_id: &str) -> bool {
        self.in_flight
            .lock()
            .contains_key(&format!("{provider}:{external_id}"))
    }

    #[cfg(test)]
    pub(crate) fn set_on_skipped_play(&self, hook: OnSkippedPlay) {
        *self.on_skipped_play.lock() = Some(hook);
    }

    /// The request queued or running under `key`.
    #[cfg(test)]
    pub(crate) fn running(&self, key: &str) -> Option<Arc<AcquisitionRequest>> {
        self.in_flight.lock().get(key).map(|song| song.running.clone())
    }

    /// How many requests of the song wait behind its running one.
    #[cfg(test)]
    pub(crate) fn waiting_behind(&self, provider: &str, external_id: &str) -> usize {
        self.in_flight
            .lock()
            .get(&acquisition_key(provider, external_id, false))
            .map_or(0, |song| song.behind.len())
    }

    /// Claims the song for `request`, joins a request of it `request` may share, or puts it behind
    /// the song's running request as its own.
    fn claim(&self, request: &Arc<AcquisitionRequest>) -> Claimed {
        let mut in_flight = self.in_flight.lock();
        let Some(song) = in_flight.get_mut(&request.key()) else {
            in_flight.insert(request.key(), SongRequests::new(request.clone()));
            return Claimed::New;
        };
        match song.sharing(request) {
            Some(known) => Claimed::Joins(known),
            None => {
                song.behind.push_back(request.clone());
                Claimed::Behind
            }
        }
    }

    /// Hands a request that holds its song's claim to the worker's lane. False when the lane is
    /// full: the request is dropped, saying so, its claim let go and its completion failed.
    fn send(&self, request: &Arc<AcquisitionRequest>) -> bool {
        let is_star = request.is_star;
        if is_star {
            self.waiting_stars.fetch_add(1, Ordering::SeqCst);
        } else {
            self.waiting_plays.fetch_add(1, Ordering::SeqCst);
        }
        let channel = if is_star { &self.stars } else { &self.plays };
        let room = !is_star || self.waiting_stars.load(Ordering::SeqCst) <= Self::STAR_CAPACITY;
        if room && channel.try_send(request.clone()).is_ok() {
            return true;
        }
        if is_star {
            self.waiting_stars.fetch_sub(1, Ordering::SeqCst);
        } else {
            self.waiting_plays.fetch_sub(1, Ordering::SeqCst);
        }
        // Full. Say so out loud: silently shedding work is how "why didn't that download?" becomes
        // unanswerable.
        warn!(
            "Acquisition queue full ({}); dropped {}:{}",
            if is_star { "star" } else { "play" },
            request.provider,
            request.external_id
        );
        self.release(request);
        request.completion.try_set_error(queue_full());
        false
    }

    /// Queue an acquisition, or join the one already running for this track. The returned
    /// completion settles when the file is on disk and fully registered; callers that do not
    /// care may drop it.
    #[allow(clippy::too_many_arguments)] // one argument per field of the request
    pub fn enqueue(
        &self,
        provider: &str,
        external_id: &str,
        is_star: bool,
        trigger_album_download: bool,
        force_permanent: bool,
        source_override: Option<DownloadSource>,
        notify_on_failure: bool,
        requested_by: Option<&str>,
        upgrade_search: bool,
        replacement: Option<Arc<ReplacementHandoff>>,
    ) -> Completion {
        self.enqueue_for(
            &AcquisitionTarget::Shared,
            false,
            provider,
            external_id,
            is_star,
            trigger_album_download,
            force_permanent,
            source_override,
            notify_on_failure,
            requested_by,
            upgrade_search,
            replacement,
        )
    }

    /// [`Self::enqueue`] for one library: the shared one, or a member's own (the file lands in
    /// the family pool and is linked for them). A member asking for a song already in flight
    /// joins it. `flac_only` asks for a real FLAC copy and nothing else.
    #[allow(clippy::too_many_arguments)] // enqueue's arguments and where the file goes
    pub fn enqueue_for(
        &self,
        target: &AcquisitionTarget,
        flac_only: bool,
        provider: &str,
        external_id: &str,
        is_star: bool,
        trigger_album_download: bool,
        force_permanent: bool,
        source_override: Option<DownloadSource>,
        notify_on_failure: bool,
        requested_by: Option<&str>,
        upgrade_search: bool,
        replacement: Option<Arc<ReplacementHandoff>>,
    ) -> Completion {
        self.enqueue_as(
            None,
            Vec::new(),
            target,
            flac_only,
            provider,
            external_id,
            is_star,
            trigger_album_download,
            force_permanent,
            source_override,
            notify_on_failure,
            requested_by,
            upgrade_search,
            replacement,
        )
    }

    /// [`Self::enqueue_for`] run for `origin`, with the gates of the hearts or plays that asked.
    /// Joining a request already in flight adds these gates to it, so each joiner is judged on
    /// its own.
    #[allow(clippy::too_many_arguments)] // enqueue_for's arguments, why it runs and its gates
    pub fn enqueue_as(
        &self,
        origin: Option<AcquisitionOrigin>,
        gates: Vec<HeartGate>,
        target: &AcquisitionTarget,
        flac_only: bool,
        provider: &str,
        external_id: &str,
        is_star: bool,
        trigger_album_download: bool,
        force_permanent: bool,
        source_override: Option<DownloadSource>,
        notify_on_failure: bool,
        requested_by: Option<&str>,
        upgrade_search: bool,
        replacement: Option<Arc<ReplacementHandoff>>,
    ) -> Completion {
        self.enqueue_holding(
            origin,
            gates,
            HeldFiles::default(),
            target,
            flac_only,
            provider,
            external_id,
            is_star,
            trigger_album_download,
            force_permanent,
            source_override,
            notify_on_failure,
            requested_by,
            upgrade_search,
            replacement,
        )
    }

    /// [`Self::enqueue_as`] for a resumed hold: `held` is what it held, which the download checks
    /// before any source.
    #[allow(clippy::too_many_arguments)] // enqueue_as's arguments and the held files
    pub fn enqueue_holding(
        &self,
        origin: Option<AcquisitionOrigin>,
        gates: Vec<HeartGate>,
        held: HeldFiles,
        target: &AcquisitionTarget,
        flac_only: bool,
        provider: &str,
        external_id: &str,
        is_star: bool,
        trigger_album_download: bool,
        force_permanent: bool,
        source_override: Option<DownloadSource>,
        notify_on_failure: bool,
        requested_by: Option<&str>,
        upgrade_search: bool,
        replacement: Option<Arc<ReplacementHandoff>>,
    ) -> Completion {
        self.enqueue_denying(
            None,
            false,
            origin,
            gates,
            held,
            target,
            flac_only,
            provider,
            external_id,
            is_star,
            trigger_album_download,
            force_permanent,
            source_override,
            notify_on_failure,
            requested_by,
            upgrade_search,
            replacement,
            None,
        )
    }

    /// [`Self::enqueue_holding`] for a replacement that refuses files by its original's sound, and
    /// whose file the import rule holds to its own gate's R when `import_rule`. A request already
    /// in flight is joined as it is, without `deny`, as a replacement always was. The download is
    /// checked against `expected_seconds` when the action states a length.
    #[allow(clippy::too_many_arguments)] // enqueue_holding's arguments and what is refused
    pub fn enqueue_denying(
        &self,
        deny: Option<SoundDeny>,
        import_rule: bool,
        origin: Option<AcquisitionOrigin>,
        gates: Vec<HeartGate>,
        held: HeldFiles,
        target: &AcquisitionTarget,
        flac_only: bool,
        provider: &str,
        external_id: &str,
        is_star: bool,
        trigger_album_download: bool,
        force_permanent: bool,
        source_override: Option<DownloadSource>,
        notify_on_failure: bool,
        requested_by: Option<&str>,
        upgrade_search: bool,
        replacement: Option<Arc<ReplacementHandoff>>,
        expected_seconds: Option<u32>,
    ) -> Completion {
        self.enqueue_with_member(
            deny,
            import_rule,
            origin,
            gates,
            held,
            target,
            flac_only,
            provider,
            external_id,
            is_star,
            trigger_album_download,
            force_permanent,
            source_override,
            notify_on_failure,
            requested_by,
            upgrade_search,
            replacement,
            expected_seconds,
            None,
        )
    }

    /// [`Self::enqueue_denying`] for one step of a heart's walk, which asks only `lossless_member`
    /// of the lossless sources. A request of the song already in flight is joined as it is, as a
    /// request of another source always was.
    #[allow(clippy::too_many_arguments)] // enqueue_denying's arguments and the lossless member
    pub fn enqueue_with_member(
        &self,
        deny: Option<SoundDeny>,
        import_rule: bool,
        origin: Option<AcquisitionOrigin>,
        gates: Vec<HeartGate>,
        held: HeldFiles,
        target: &AcquisitionTarget,
        flac_only: bool,
        provider: &str,
        external_id: &str,
        is_star: bool,
        trigger_album_download: bool,
        force_permanent: bool,
        source_override: Option<DownloadSource>,
        notify_on_failure: bool,
        requested_by: Option<&str>,
        upgrade_search: bool,
        replacement: Option<Arc<ReplacementHandoff>>,
        expected_seconds: Option<u32>,
        lossless_member: Option<LosslessMember>,
    ) -> Completion {
        let mut request = AcquisitionRequest::new(
            provider,
            external_id,
            is_star,
            trigger_album_download,
            force_permanent,
            source_override,
            notify_on_failure,
            replacement,
        )
        .with_flac_only(flac_only)
        .with_lossless_member(lossless_member);
        if let Some(origin) = origin {
            request = request.with_origin(origin);
        }
        request.deny = deny;
        request.import_rule = import_rule;
        request.expected_seconds = expected_seconds;
        self.queue_request(request, gates, held, target, requested_by, upgrade_search, false)
            .0
    }

    /// A person's keep of what a hold kept for them: the download lands one of `held_files` as it
    /// is, or else the very audio a gate's person heard, and searches for nothing; it counts as
    /// kept only for the people of `gates`. It shares a download only with another keep of the same
    /// person: every other request of the song runs on its own, before or after it. Answers the
    /// completion, and whether it joined such a keep in flight.
    #[allow(clippy::too_many_arguments)] // why it runs, whose it is, what it keeps and where from
    pub fn enqueue_keeping(
        &self,
        origin: AcquisitionOrigin,
        gates: Vec<HeartGate>,
        held_files: Vec<String>,
        target: &AcquisitionTarget,
        provider: &str,
        external_id: &str,
        source_override: Option<DownloadSource>,
        requested_by: Option<&str>,
    ) -> (Completion, bool) {
        let request = AcquisitionRequest::new(
            provider,
            external_id,
            true,
            false,
            true,
            source_override,
            true,
            None,
        )
        .with_origin(origin);
        // A keep lands a held file as it is: nothing reads its labels.
        self.queue_request(
            request,
            gates,
            HeldFiles::of(held_files, Vec::new()),
            target,
            requested_by,
            false,
            true,
        )
    }

    /// Queues `request` with its askers, joins a request of its song it may share, or waits behind
    /// the song's running request as its own. `held`: what a hold held. True with the completion
    /// when it joined.
    #[allow(clippy::too_many_arguments)] // the request and what each asker brings to it
    fn queue_request(
        &self,
        mut request: AcquisitionRequest,
        gates: Vec<HeartGate>,
        held: HeldFiles,
        target: &AcquisitionTarget,
        requested_by: Option<&str>,
        upgrade_search: bool,
        keep: bool,
    ) -> (Completion, bool) {
        #[cfg(test)]
        crate::services::outside_music::counted::admit();
        let (provider, external_id) = (request.provider.clone(), request.external_id.clone());
        let (is_star, notify_on_failure) = (request.is_star, request.notify_on_failure);
        request.keep_anyway = keep;
        let request = Arc::new(request);
        let is_non_play = is_star || request.origin.is_some_and(|origin| !is_play_origin(origin));
        request.add_requester(requested_by);
        if is_non_play && let Some(user) = requested_by.filter(|u| !dotnet::is_blank(u)) {
            request.record_non_play_asker(user);
        }
        request.add_target(target);
        for gate in &gates {
            request.add_gate(gate.clone());
        }
        if keep {
            request.add_keepers(&gates);
        }
        request.add_held(&held);
        if upgrade_search {
            request.ask_for_upgrade_search();
        }

        match self.claim(&request) {
            Claimed::Joins(existing) => {
                // Already queued or running for the same people. Join it rather than fetching the
                // same file twice, and record this caller on the request that is actually going to
                // run, so the file is attributed to everyone who asked and not just to whoever was
                // first. A heart for a track a play already asked for. The source cannot change any
                // more, but the failure is now someone's explicit ask, and the heart chain still
                // owns its fallback.
                let heart = (is_star && !existing.is_star).then_some(notify_on_failure);
                if gates.is_empty() {
                    existing.add_requester(requested_by);
                    if is_non_play && let Some(user) = requested_by.filter(|u| !dotnet::is_blank(u)) {
                        existing.record_non_play_asker(user);
                    }
                    existing.add_target(target);
                    if let Some(notify) = heart {
                        existing.join_heart(notify);
                    }
                } else {
                    // A heart or play with its own gate counts the file as its own only once that
                    // gate passes it.
                    existing.join_gated(&gates, requested_by, target, heart);
                }
                if keep {
                    existing.add_keepers(&gates);
                }
                existing.add_held(&held);
                if upgrade_search {
                    existing.ask_for_upgrade_search();
                }
                (existing.completion.clone(), true)
            }
            Claimed::Behind => {
                info!(
                    "{provider}:{external_id} is being fetched for someone else; this {} waits behind it as its own",
                    if is_star { "star" } else { "play" }
                );
                (request.completion.clone(), false)
            }
            Claimed::New => {
                if self.send(&request) {
                    info!(
                        "Queued {} acquisition for {provider}:{external_id}",
                        if is_star { "star" } else { "play" }
                    );
                }
                (request.completion.clone(), false)
            }
        }
    }

    /// Re-enters a loaded request directly into the queue as released and uncounted with its
    /// `kept_arrival` number, bypassing the bounded `STAR_CAPACITY` channel so a large backlog
    /// after restart is never dropped with `queue_full`.
    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_reentered(
        &self,
        request: AcquisitionRequest,
        gates: Vec<HeartGate>,
        held: HeldFiles,
        target: &AcquisitionTarget,
        requested_by: Option<&str>,
        upgrade_search: bool,
        kept_arrival: u64,
    ) -> Completion {
        let is_non_play = request.is_star || request.origin.is_some_and(|origin| !is_play_origin(origin));
        request.set_arrival_number(kept_arrival);
        let request = Arc::new(request);
        request.add_requester(requested_by);
        if is_non_play && let Some(user) = requested_by.filter(|u| !dotnet::is_blank(u)) {
            request.record_non_play_asker(user);
        }
        request.add_target(target);
        for gate in &gates {
            request.add_gate(gate.clone());
        }
        request.add_held(&held);
        if upgrade_search {
            request.ask_for_upgrade_search();
        }
        self.enqueue_reentered_request(request, kept_arrival)
    }

    /// Re-enters an already-constructed `Arc<AcquisitionRequest>` as released and uncounted with
    /// `kept_arrival`.
    pub fn enqueue_reentered_request(
        &self,
        request: Arc<AcquisitionRequest>,
        kept_arrival: u64,
    ) -> Completion {
        request.set_arrival_number(kept_arrival);
        match self.claim(&request) {
            Claimed::Joins(existing) => {
                for user in request.requested_by() {
                    existing.add_requester(Some(&user));
                    if request.is_star {
                        existing.record_non_play_asker(&user);
                    }
                }
                if request.wants_shared() {
                    existing.add_target(&AcquisitionTarget::Shared);
                }
                for member in request.pool_members() {
                    existing.add_target(&AcquisitionTarget::Member(member));
                }
                for gate in request.gates() {
                    existing.add_gate(gate);
                }
                if request.is_star && !existing.is_star {
                    existing.join_heart(request.notify_on_failure);
                }
                if request.upgrade_search() {
                    existing.ask_for_upgrade_search();
                }
                for (who, run) in request.take_all_heart_runs_named() {
                    existing.attach_heart_run(&who, run);
                }
                existing.completion.clone()
            }
            Claimed::Behind => {
                self.parked.lock().reentered.push(ReleasedReentry {
                    request: Arc::clone(&request),
                    kept_arrival,
                    dropped: false,
                });
                request.completion.clone()
            }
            Claimed::New => {
                self.parked.lock().reentered.push(ReleasedReentry {
                    request: Arc::clone(&request),
                    kept_arrival,
                    dropped: false,
                });
                self.parked_wake.notify_one();
                request.completion.clone()
            }
        }
    }

    /// Parks `request` in the unbounded parked list bound to `ticket`.
    ///
    /// Persists armed `gate-parked.json` records (for `request` and any requests queued behind it)
    /// BEFORE inserting into the parked list, then re-reads askers and checks `ticket.is_released()`
    /// under the parked list lock so neither a concurrent unheart nor a wake racing the write can
    /// strand the entry.
    #[allow(clippy::too_many_arguments)]
    pub async fn park(
        &self,
        request: Arc<AcquisitionRequest>,
        stage: ParkStage,
        parked_on: Target,
        line: String,
        ticket: WakeTicket,
        is_follower: bool,
        owns_parked_record: bool,
        on_drop_record: Option<Box<dyn FnOnce() + Send>>,
    ) -> ParkResult {
        request.set_running(false);
        request.completion.ledger().clear();

        let left_runs = request.drain_left_persons();
        drop(left_runs);

        if request.is_cancelled() || request.is_dropped() {
            drop(ticket);
            if let Some(cleanup) = on_drop_record {
                cleanup();
            }
            let remaining_runs = request.take_all_heart_runs();
            request.mark_dropped();
            self.release(&request);
            request
                .completion
                .try_set_error(anyhow::Error::new(QueueCancelled));
            drop(remaining_runs);
            return ParkResult::TakenBack;
        }
        if !request.has_active_askers() {
            drop(ticket);
            if let Some(cleanup) = on_drop_record {
                cleanup();
            }
            let remaining_runs = request.take_all_heart_runs();
            request.mark_dropped();
            self.release(&request);
            request
                .completion
                .try_set_error(anyhow::Error::new(QueueTakenBack));
            drop(remaining_runs);
            return ParkResult::TakenBack;
        }
        if !request.should_park() {
            drop(ticket);
            if let Some(cleanup) = on_drop_record {
                cleanup();
            }
            let remaining_runs = request.take_all_heart_runs();
            request.mark_dropped();
            self.release(&request);
            request
                .completion
                .try_set_error(anyhow::Error::new(QueueGateClosed {
                    target: parked_on,
                    line,
                }));
            drop(remaining_runs);
            return ParkResult::PlayOnlyClosed;
        }

        // Publish parked level on this request and every request currently queued behind it.
        request
            .completion
            .set_level(CompletionLevel::Parked { target: parked_on });
        if matches!(stage, ParkStage::Start) {
            request.completion.set_parked(Some(parked_on));
        }
        let behind_snapshot: Vec<Arc<AcquisitionRequest>> = {
            let in_flight = self.in_flight.lock();
            in_flight
                .get(&request.key())
                .map(|song| song.behind.iter().cloned().collect())
                .unwrap_or_default()
        };
        for waiting in &behind_snapshot {
            waiting
                .completion
                .set_level(CompletionLevel::Parked { target: parked_on });
        }

        let kept_arrival = request.ensure_arrival_number(|| self.allocate_arrival());
        let targets = request.live_target_set();

        // Write armed gate-parked.json records BEFORE inserting into the parked list (no queue
        // locks held across the file write).
        if let Some(store) = self.parked_store() {
            let mut committed = 0usize;
            committed += store.commit_armed_for_request(
                &request.provider,
                &request.external_id,
                &request.active_names(),
                targets,
                kept_arrival,
            );
            for waiting in &behind_snapshot {
                let behind_arrival = waiting.ensure_arrival_number(|| self.allocate_arrival());
                committed += store.commit_armed_for_request(
                    &waiting.provider,
                    &waiting.external_id,
                    &waiting.active_names(),
                    waiting.live_target_set(),
                    behind_arrival,
                );
            }
            if committed > 0 {
                store.flush_now().await;
            } else {
                store.writes_done().await;
            }
        }

        // Re-read askers and ticket state under the documented lock order (`in_flight` -> `parked`).
        let mut drop_runs: Vec<HeartRun> = Vec::new();
        let mut promoted_to_send: Option<Arc<AcquisitionRequest>> = None;
        let mut late_behind_to_park: Vec<(Arc<AcquisitionRequest>, Target, String, WakeTicket)> = Vec::new();
        let mut should_notify = false;
        let mut released_at_insert = false;
        let mut abort_result: Option<ParkResult> = None;
        let mut abort_cancelled = false;
        let mut abort_cleanup = on_drop_record;

        {
            let mut in_flight = self.in_flight.lock();
            let mut parked = self.parked.lock();

            drop_runs.extend(request.drain_left_persons());
            if request.is_cancelled() || request.is_dropped() {
                drop_runs.extend(request.take_all_heart_runs());
                request.mark_dropped();
                abort_cancelled = true;
                abort_result = Some(ParkResult::TakenBack);
            } else if !request.has_active_askers() {
                drop_runs.extend(request.take_all_heart_runs());
                request.mark_dropped();
                abort_result = Some(ParkResult::TakenBack);
            } else if !request.should_park() {
                drop_runs.extend(request.take_all_heart_runs());
                request.mark_dropped();
                abort_result = Some(ParkResult::PlayOnlyClosed);
            } else {
                let entry_id = parked.next_id();
                let entry = ParkedEntry {
                    id: entry_id,
                    request: Arc::clone(&request),
                    kept_arrival,
                    targets,
                    parked_on,
                    parked_line: line.clone(),
                    stage,
                    state: ParkState::Parked,
                    dropped: false,
                    is_follower,
                    owns_parked_record,
                    on_drop_record: abort_cleanup.take(),
                };
                let mut park = Park::new(entry, ticket);

                if park.is_released() {
                    park.item_mut().state = ParkState::Released;
                    released_at_insert = true;
                    should_notify = true;
                    parked.entries.push(park);
                } else {
                    let parked_arc = Arc::clone(&self.parked);
                    let wake = Arc::clone(&self.parked_wake);
                    let armed = park.on_release(move || {
                        let released_req = {
                            let mut guard = parked_arc.lock();
                            let found = guard.entries.iter_mut().find(|p| p.item().id == entry_id);
                            if let Some(entry) = found {
                                entry.item_mut().state = ParkState::Released;
                                Some(Arc::clone(&entry.item().request))
                            } else {
                                None
                            }
                        };
                        if let Some(req) = released_req {
                            req.completion.set_parked(None);
                            req.completion.set_level(CompletionLevel::Running);
                        }
                        wake.notify_one();
                    });
                    if !armed {
                        park.item_mut().state = ParkState::Released;
                        released_at_insert = true;
                        should_notify = true;
                    }
                    parked.entries.push(park);
                }

                // If another request is waiting behind this parked running request and its own
                // live target set reads Open right now, promote it to running so it can proceed
                // (or re-own the parked download record) while this request stays parked.
                if let Some(parts) = self.gate_parts.lock().clone()
                    && let Some(song) = in_flight.get_mut(&request.key())
                    && Arc::ptr_eq(&song.running, &request)
                    && !song.behind.is_empty()
                {
                    let mut open_idx = None;
                    for (idx, waiting) in song.behind.iter().enumerate() {
                        if waiting.is_dropped() || waiting.is_cancelled() {
                            continue;
                        }
                        match parts.gate.read_answers(waiting.live_target_set()) {
                            ReadAnswers::Open => {
                                open_idx = Some(idx);
                                break;
                            }
                            ReadAnswers::Closed(closed) => {
                                waiting.completion.set_level(CompletionLevel::Parked {
                                    target: closed.target,
                                });
                                if !parked.has_entry_for(waiting) && waiting.should_park() {
                                    let already_flushed =
                                        behind_snapshot.iter().any(|snap| Arc::ptr_eq(snap, waiting));
                                    if already_flushed {
                                        let b_id = parked.next_id();
                                        let b_arrival =
                                            waiting.ensure_arrival_number(|| self.allocate_arrival());
                                        let b_entry = ParkedEntry {
                                            id: b_id,
                                            request: Arc::clone(waiting),
                                            kept_arrival: b_arrival,
                                            targets: waiting.live_target_set(),
                                            parked_on: closed.target,
                                            parked_line: closed.line,
                                            stage: ParkStage::Start,
                                            state: ParkState::Parked,
                                            dropped: false,
                                            is_follower: false,
                                            owns_parked_record: false,
                                            on_drop_record: None,
                                        };
                                        let mut b_park = Park::new(b_entry, closed.ticket);
                                        if b_park.is_released() {
                                            b_park.item_mut().state = ParkState::Released;
                                            should_notify = true;
                                        } else {
                                            let parked_arc = Arc::clone(&self.parked);
                                            let wake = Arc::clone(&self.parked_wake);
                                            let armed = b_park.on_release(move || {
                                                let released_req = {
                                                    let mut guard = parked_arc.lock();
                                                    guard
                                                        .entries
                                                        .iter_mut()
                                                        .find(|p| p.item().id == b_id)
                                                        .map(|entry| {
                                                            entry.item_mut().state = ParkState::Released;
                                                            Arc::clone(&entry.item().request)
                                                        })
                                                };
                                                if let Some(req) = released_req {
                                                    req.completion.set_parked(None);
                                                    req.completion.set_level(CompletionLevel::Running);
                                                }
                                                wake.notify_one();
                                            });
                                            if !armed {
                                                b_park.item_mut().state = ParkState::Released;
                                                should_notify = true;
                                            }
                                        }
                                        parked.entries.push(b_park);
                                    } else {
                                        late_behind_to_park.push((
                                            Arc::clone(waiting),
                                            closed.target,
                                            closed.line,
                                            closed.ticket,
                                        ));
                                    }
                                }
                            }
                        }
                    }

                    if let Some(idx) = open_idx
                        && let Some(promoted) = song.behind.remove(idx)
                    {
                        let previous = std::mem::replace(&mut song.running, Arc::clone(&promoted));
                        song.behind.push_front(previous);
                        if !parked.has_entry_for(&promoted) {
                            promoted_to_send = Some(promoted);
                        } else if parked.is_entry_released(&promoted) {
                            should_notify = true;
                        }
                    }
                }
            }
        }

        drop(drop_runs);

        if let Some(abort) = abort_result {
            if let Some(cleanup) = abort_cleanup {
                cleanup();
            }
            if abort_cancelled
                && let Some(store) = self.parked_store()
                && store
                    .take_back_song(&request.provider, &request.external_id)
                    .is_some()
            {
                store.trigger_background_flush();
            }
            self.release(&request);
            match abort {
                ParkResult::TakenBack => {
                    let err: anyhow::Error = if abort_cancelled {
                        anyhow::Error::new(QueueCancelled)
                    } else {
                        anyhow::Error::new(QueueTakenBack)
                    };
                    request.completion.try_set_error(err);
                }
                ParkResult::PlayOnlyClosed => {
                    request
                        .completion
                        .try_set_error(anyhow::Error::new(QueueGateClosed {
                            target: parked_on,
                            line,
                        }));
                }
                ParkResult::Parked { .. } => {}
            }
            return abort;
        }

        if !late_behind_to_park.is_empty() {
            if let Some(store) = self.parked_store() {
                let mut committed = 0usize;
                for (waiting, _, _, _) in &late_behind_to_park {
                    let b_arrival = waiting.ensure_arrival_number(|| self.allocate_arrival());
                    committed += store.commit_armed_for_request(
                        &waiting.provider,
                        &waiting.external_id,
                        &waiting.active_names(),
                        waiting.live_target_set(),
                        b_arrival,
                    );
                }
                if committed > 0 {
                    store.flush_now().await;
                } else {
                    store.writes_done().await;
                }
            }

            let mut released_late: Vec<Arc<AcquisitionRequest>> = Vec::new();
            {
                let in_flight = self.in_flight.lock();
                let mut parked = self.parked.lock();
                for (waiting, b_target, b_line, b_ticket) in late_behind_to_park {
                    let still_behind = in_flight
                        .get(&waiting.key())
                        .is_some_and(|song| song.behind.iter().any(|b| Arc::ptr_eq(b, &waiting)));
                    if !still_behind
                        || waiting.is_dropped()
                        || waiting.is_cancelled()
                        || !waiting.has_active_askers()
                        || !waiting.should_park()
                        || parked.has_entry_for(&waiting)
                    {
                        drop(b_ticket);
                        continue;
                    }
                    let b_id = parked.next_id();
                    let b_arrival = waiting.ensure_arrival_number(|| self.allocate_arrival());
                    let b_entry = ParkedEntry {
                        id: b_id,
                        request: Arc::clone(&waiting),
                        kept_arrival: b_arrival,
                        targets: waiting.live_target_set(),
                        parked_on: b_target,
                        parked_line: b_line,
                        stage: ParkStage::Start,
                        state: ParkState::Parked,
                        dropped: false,
                        is_follower: false,
                        owns_parked_record: false,
                        on_drop_record: None,
                    };
                    let mut b_park = Park::new(b_entry, b_ticket);
                    if b_park.is_released() {
                        b_park.item_mut().state = ParkState::Released;
                        released_late.push(Arc::clone(&waiting));
                        should_notify = true;
                    } else {
                        let parked_arc = Arc::clone(&self.parked);
                        let wake = Arc::clone(&self.parked_wake);
                        let armed = b_park.on_release(move || {
                            let released_req = {
                                let mut guard = parked_arc.lock();
                                guard
                                    .entries
                                    .iter_mut()
                                    .find(|p| p.item().id == b_id)
                                    .map(|entry| {
                                        entry.item_mut().state = ParkState::Released;
                                        Arc::clone(&entry.item().request)
                                    })
                            };
                            if let Some(req) = released_req {
                                req.completion.set_parked(None);
                                req.completion.set_level(CompletionLevel::Running);
                            }
                            wake.notify_one();
                        });
                        if !armed {
                            b_park.item_mut().state = ParkState::Released;
                            released_late.push(Arc::clone(&waiting));
                            should_notify = true;
                        }
                    }
                    parked.entries.push(b_park);
                }
            }
            for req in released_late {
                req.completion.set_parked(None);
                req.completion.set_level(CompletionLevel::Running);
            }
        }

        if released_at_insert {
            request.completion.set_parked(None);
            request.completion.set_level(CompletionLevel::Running);
        }
        if should_notify {
            self.parked_wake.notify_one();
        }
        if let Some(promoted) = promoted_to_send {
            self.send(&promoted);
        }

        ParkResult::Parked { released_at_insert }
    }

    /// Parks a settle-only member link batch bound to `ticket`, writing one durable `Settle`
    /// record per waiting member before inserting into the parked list. Returns `true` if the
    /// ticket was already released at insert.
    #[allow(
        clippy::too_many_arguments,
        dead_code,
        reason = "used by pool settle callers when parking member links"
    )]
    pub(crate) async fn park_settle(
        &self,
        provider: String,
        external_id: String,
        placed_path: String,
        size: u64,
        mtime_ns: i64,
        targets: TargetSet,
        parked_on: Target,
        members: Vec<SettleMember>,
        heart_runs: Vec<(String, HeartRun)>,
        ticket: WakeTicket,
    ) -> bool {
        if members.is_empty() {
            drop(ticket);
            drop(heart_runs);
            return false;
        }

        if let Some(store) = self.parked_store() {
            let target_vec: Vec<Target> = targets.iter().collect();
            let mut last_gen = 0u64;
            for member in &members {
                last_gen = store.upsert_settle(ParkedSettleRecord {
                    provider: provider.clone(),
                    external_id: external_id.clone(),
                    person: member.person.clone(),
                    pool_path: member.pool_path.clone(),
                    placed_path: placed_path.clone(),
                    size,
                    mtime_ns,
                    origin: member.origin.clone(),
                    targets: Some(target_vec.clone()),
                });
            }
            if last_gen > 0 {
                store.flush_through(last_gen).await;
            }
        }

        let mut released_at_insert = false;
        {
            let mut parked = self.parked.lock();
            let entry_id = parked.next_id();
            let entry = ParkedSettleEntry {
                id: entry_id,
                provider,
                external_id,
                placed_path,
                size,
                mtime_ns,
                targets,
                parked_on,
                members,
                heart_runs,
                state: ParkState::Parked,
                dropped: false,
            };
            let mut park = Park::new(entry, ticket);
            if park.is_released() {
                park.item_mut().state = ParkState::Released;
                released_at_insert = true;
            } else {
                let parked_arc = Arc::clone(&self.parked);
                let wake = Arc::clone(&self.parked_wake);
                let armed = park.on_release(move || {
                    {
                        let mut guard = parked_arc.lock();
                        if let Some(entry) = guard.settles.iter_mut().find(|p| p.item().id == entry_id) {
                            entry.item_mut().state = ParkState::Released;
                        }
                    }
                    wake.notify_one();
                });
                if !armed {
                    park.item_mut().state = ParkState::Released;
                    released_at_insert = true;
                }
            }
            parked.settles.push(park);
        }

        if released_at_insert {
            self.parked_wake.notify_one();
        }
        released_at_insert
    }

    /// Takes every settle-only entry whose wake ticket has released so the caller can run pool
    /// settle for each remaining member.
    #[allow(
        dead_code,
        reason = "used by pool settle callers when draining released settle entries"
    )]
    pub(crate) fn take_released_settles(&self) -> Vec<ReleasedSettle> {
        let mut parked = self.parked.lock();
        let mut taken = Vec::new();
        let mut kept = Vec::with_capacity(parked.settles.len());
        for park in parked.settles.drain(..) {
            if park.item().dropped {
                continue;
            }
            if park.item().state == ParkState::Released {
                let item = park.into_item();
                taken.push(ReleasedSettle {
                    provider: item.provider,
                    external_id: item.external_id,
                    placed_path: item.placed_path,
                    size: item.size,
                    mtime_ns: item.mtime_ns,
                    targets: item.targets,
                    members: item.members,
                    heart_runs: item.heart_runs,
                });
            } else {
                kept.push(park);
            }
        }
        parked.settles = kept;
        taken
    }

    /// Attaches `person`'s live [`HeartRun`] to the in-flight or behind request whose completion
    /// matches `completion`. Returns `Some(run)` when no matching active request exists (for
    /// example if it already finished or was dropped), so the caller can drop or keep it outside
    /// queue locks.
    pub(crate) fn attach_heart_run_to(
        &self,
        provider: &str,
        external_id: &str,
        completion: &Completion,
        person: &str,
        run: HeartRun,
    ) -> Option<HeartRun> {
        let keys = [
            acquisition_key(provider, external_id, false),
            acquisition_key(provider, external_id, true),
        ];
        let in_flight = self.in_flight.lock();
        for key in &keys {
            let Some(song) = in_flight.get(key) else {
                continue;
            };
            if song.running.completion.same_as(completion) && !song.running.is_dropped() {
                song.running.attach_heart_run(person, run);
                return None;
            }
            for waiting in &song.behind {
                if waiting.completion.same_as(completion) && !waiting.is_dropped() {
                    waiting.attach_heart_run(person, run);
                    return None;
                }
            }
        }
        Some(run)
    }

    /// True when `who` is listed on a heart-only request for `(provider, external_id)` that is
    /// currently parked or actively running, or on a parked settle-only entry for the song.
    pub(crate) fn has_parked_running_or_settling_heart(
        &self,
        provider: &str,
        external_id: &str,
        who: &str,
    ) -> bool {
        let lower = to_lower_invariant(who.trim());
        let keys = [
            acquisition_key(provider, external_id, false),
            acquisition_key(provider, external_id, true),
        ];
        let in_flight = self.in_flight.lock();
        let parked = self.parked.lock();
        let is_heart_only = |req: &Arc<AcquisitionRequest>| {
            req.origin == Some(AcquisitionOrigin::Heart)
                && req.replacement.is_none()
                && req.deny.is_none()
                && !req.upgrade_search.load(Ordering::SeqCst)
                && !req.keep_anyway
                && req
                    .gates
                    .lock()
                    .iter()
                    .all(|gate| gate.origin == AcquisitionOrigin::Heart)
                && req
                    .names()
                    .iter()
                    .any(|name| eq_ignore_case(name.trim(), who.trim()))
        };
        for key in &keys {
            let Some(song) = in_flight.get(key) else {
                continue;
            };
            for req in std::iter::once(&song.running).chain(song.behind.iter()) {
                if is_heart_only(req) && (req.is_running() || parked.is_request_parked(req)) {
                    return true;
                }
            }
        }
        parked.settles.iter().any(|park| {
            let item = park.item();
            eq_ignore_case(&item.provider, provider)
                && eq_ignore_case(&item.external_id, external_id)
                && item
                    .members
                    .iter()
                    .any(|m| to_lower_invariant(m.person.trim()) == lower)
        })
    }

    /// Removes `person` from every request of `(provider, external_id)` (plain and `:flac`) across
    /// every state (queued, behind, running, parked, released, or settle-only).
    ///
    /// Returns all removed [`HeartRun`]s so the caller can drop them after releasing any outer
    /// lock (such as the take-back book's lock).
    pub(crate) fn leave(&self, provider: &str, external_id: &str, person: &str) -> Vec<HeartRun> {
        let lower_person = to_lower_invariant(person.trim());
        let keys = [
            acquisition_key(provider, external_id, false),
            acquisition_key(provider, external_id, true),
        ];

        let mut removed_runs: Vec<HeartRun> = Vec::new();
        let mut record_cleanups: Vec<Box<dyn FnOnce() + Send>> = Vec::new();
        let mut completions_to_fail: Vec<(Arc<AcquisitionRequest>, Option<(Target, String)>)> = Vec::new();
        let mut promoted_to_send: Vec<Arc<AcquisitionRequest>> = Vec::new();
        let mut wake_dispatcher = false;

        {
            let mut in_flight = self.in_flight.lock();
            let mut parked = self.parked.lock();

            for key in &keys {
                let mut remove_song = false;
                if let Some(song) = in_flight.get_mut(key) {
                    // Process behind requests first.
                    let mut remaining_behind = VecDeque::with_capacity(song.behind.len());
                    while let Some(req) = song.behind.pop_front() {
                        if req.is_running() {
                            req.mark_person_left_while_running(person);
                            remaining_behind.push_back(req);
                            continue;
                        }
                        let (matched, runs) = req.remove_person_idle(person);
                        removed_runs.extend(runs);
                        let is_parked = parked.is_request_parked(&req);
                        if matched && !req.has_active_askers() {
                            req.mark_dropped();
                            removed_runs.extend(req.take_all_heart_runs());
                            Self::drop_parked_for_request(&mut parked, &req, &mut record_cleanups);
                            completions_to_fail.push((req, None));
                        } else if matched && is_parked && !req.should_park() {
                            req.mark_dropped();
                            removed_runs.extend(req.take_all_heart_runs());
                            let closed =
                                Self::drop_parked_for_request(&mut parked, &req, &mut record_cleanups);
                            completions_to_fail.push((
                                req,
                                Some(closed.unwrap_or_else(|| {
                                    (
                                        Target::MusicRoot,
                                        "The music folder is not available right now.".to_string(),
                                    )
                                })),
                            ));
                        } else {
                            remaining_behind.push_back(req);
                        }
                    }
                    song.behind = remaining_behind;

                    // Process the song's running/front request.
                    let running = Arc::clone(&song.running);
                    if running.is_running() {
                        running.mark_person_left_while_running(person);
                    } else {
                        let (matched, runs) = running.remove_person_idle(person);
                        removed_runs.extend(runs);
                        let is_parked = parked.is_request_parked(&running);
                        let drop_as_taken_back = matched && !running.has_active_askers();
                        let drop_as_play_only = matched && is_parked && !running.should_park();
                        if drop_as_taken_back || drop_as_play_only {
                            running.mark_dropped();
                            removed_runs.extend(running.take_all_heart_runs());
                            let closed =
                                Self::drop_parked_for_request(&mut parked, &running, &mut record_cleanups);
                            if drop_as_play_only {
                                completions_to_fail.push((
                                    running,
                                    Some(closed.unwrap_or_else(|| {
                                        (
                                            Target::MusicRoot,
                                            "The music folder is not available right now.".to_string(),
                                        )
                                    })),
                                ));
                            } else {
                                completions_to_fail.push((running, None));
                            }
                            if let Some(next) = song.behind.pop_front() {
                                next.landed.lock().extend(song.landed.iter().cloned());
                                song.running = Arc::clone(&next);
                                if !parked.has_entry_for(&next) {
                                    promoted_to_send.push(next);
                                } else if parked.is_entry_released(&next) {
                                    wake_dispatcher = true;
                                }
                            } else {
                                remove_song = true;
                            }
                        }
                    }
                }
                if remove_song {
                    in_flight.remove(key);
                }
            }

            // Remove `person` from any settle-only entries for this song.
            let mut kept_settles = Vec::with_capacity(parked.settles.len());
            for mut park in parked.settles.drain(..) {
                let matches_song = eq_ignore_case(&park.item().provider, provider)
                    && eq_ignore_case(&park.item().external_id, external_id);
                if matches_song {
                    let item = park.item_mut();
                    item.members
                        .retain(|m| to_lower_invariant(m.person.trim()) != lower_person);
                    let mut keep_runs = Vec::with_capacity(item.heart_runs.len());
                    for (who, run) in item.heart_runs.drain(..) {
                        if who == lower_person {
                            removed_runs.push(run);
                        } else {
                            keep_runs.push((who, run));
                        }
                    }
                    item.heart_runs = keep_runs;
                    if item.members.is_empty() {
                        item.dropped = true;
                        let dropped = park.into_item();
                        removed_runs.extend(dropped.heart_runs.into_iter().map(|(_, run)| run));
                        continue;
                    }
                }
                kept_settles.push(park);
            }
            parked.settles = kept_settles;
        }

        // Run record cleanups and complete dropped requests with zero locks held.
        for cleanup in record_cleanups {
            cleanup();
        }
        for (req, closed) in completions_to_fail {
            match closed {
                Some((target, line)) => {
                    req.completion
                        .try_set_error(anyhow::Error::new(QueueGateClosed { target, line }));
                }
                None => {
                    req.completion.try_set_error(anyhow::Error::new(QueueTakenBack));
                }
            }
        }
        for next in promoted_to_send {
            self.send(&next);
        }
        if wake_dispatcher {
            self.parked_wake.notify_one();
        }
        if let Some(store) = self.parked_store()
            && store.take_back_person(provider, external_id, person).is_some()
        {
            store.trigger_background_flush();
        }
        removed_runs
    }

    /// Convenience wrapper for callers holding no book lock: calls [`Self::leave`] and drops the
    /// collected runs immediately.
    pub fn leave_and_drop(&self, provider: &str, external_id: &str, person: &str) {
        let runs = self.leave(provider, external_id, person);
        drop(runs);
    }

    /// Whether any queued, running, or parked request (or settle) exists for `provider:external_id`.
    pub fn has_active(&self, provider: &str, external_id: &str) -> bool {
        let keys = [
            acquisition_key(provider, external_id, false),
            acquisition_key(provider, external_id, true),
        ];
        let in_flight = self.in_flight.lock();
        if keys.iter().any(|k| in_flight.contains_key(k)) {
            return true;
        }
        let parked = self.parked.lock();
        parked.settles.iter().any(|park| {
            eq_ignore_case(&park.item().provider, provider)
                && eq_ignore_case(&park.item().external_id, external_id)
        })
    }

    /// Cancels every queued, parked, and actively running request (and settle) for
    /// `provider:external_id` across both normal and FLAC-only queue keys. Running requests have
    /// their [`CancellationToken`] cancelled immediately so their active worker aborts transfers
    /// and releases the slot; idle/parked requests are dropped immediately with [`QueueCancelled`].
    ///
    /// Returns detached [`HeartRun`] handles for the caller to drop outside any coordinator lock.
    pub(crate) fn cancel_song(&self, provider: &str, external_id: &str) -> Vec<HeartRun> {
        let keys = [
            acquisition_key(provider, external_id, false),
            acquisition_key(provider, external_id, true),
        ];

        let mut removed_runs: Vec<HeartRun> = Vec::new();
        let mut record_cleanups: Vec<Box<dyn FnOnce() + Send>> = Vec::new();
        let mut completions_to_cancel: Vec<Arc<AcquisitionRequest>> = Vec::new();

        {
            let mut in_flight = self.in_flight.lock();
            let mut parked = self.parked.lock();

            for key in &keys {
                let mut remove_song = false;
                if let Some(song) = in_flight.get_mut(key) {
                    let mut remaining_behind = VecDeque::new();
                    while let Some(req) = song.behind.pop_front() {
                        req.cancel();
                        if req.is_running() {
                            remaining_behind.push_back(req);
                        } else {
                            req.mark_dropped();
                            removed_runs.extend(req.take_all_heart_runs());
                            Self::drop_parked_for_request(&mut parked, &req, &mut record_cleanups);
                            completions_to_cancel.push(req);
                        }
                    }
                    song.behind = remaining_behind;

                    let running = Arc::clone(&song.running);
                    running.cancel();
                    if !running.is_running() {
                        running.mark_dropped();
                        removed_runs.extend(running.take_all_heart_runs());
                        Self::drop_parked_for_request(&mut parked, &running, &mut record_cleanups);
                        completions_to_cancel.push(running);
                        if song.behind.is_empty() {
                            remove_song = true;
                        }
                    }
                }
                if remove_song {
                    in_flight.remove(key);
                }
            }

            let mut kept_settles = Vec::with_capacity(parked.settles.len());
            for mut park in parked.settles.drain(..) {
                let matches_song = eq_ignore_case(&park.item().provider, provider)
                    && eq_ignore_case(&park.item().external_id, external_id);
                if matches_song {
                    park.item_mut().dropped = true;
                    let dropped = park.into_item();
                    removed_runs.extend(dropped.heart_runs.into_iter().map(|(_, run)| run));
                    continue;
                }
                kept_settles.push(park);
            }
            parked.settles = kept_settles;
        }

        for cleanup in record_cleanups {
            cleanup();
        }
        for req in completions_to_cancel {
            req.completion.try_set_error(anyhow::Error::new(QueueCancelled));
        }
        if let Some(store) = self.parked_store()
            && store.take_back_song(provider, external_id).is_some()
        {
            store.trigger_background_flush();
        }
        removed_runs
    }

    fn drop_parked_for_request(
        parked: &mut ParkedList,
        req: &Arc<AcquisitionRequest>,
        cleanups: &mut Vec<Box<dyn FnOnce() + Send>>,
    ) -> Option<(Target, String)> {
        let mut closed_info = None;
        let mut kept = Vec::with_capacity(parked.entries.len());
        for mut park in parked.entries.drain(..) {
            if Arc::ptr_eq(&park.item().request, req) {
                park.item_mut().dropped = true;
                closed_info = Some((park.item().parked_on, park.item().parked_line.clone()));
                if let Some(cleanup) = park.item_mut().on_drop_record.take() {
                    cleanups.push(cleanup);
                }
                drop(park);
            } else {
                kept.push(park);
            }
        }
        parked.entries = kept;
        parked.reentered.retain(|r| !Arc::ptr_eq(&r.request, req));
        closed_info
    }

    /// Queue a copy of a played track unless another played track is still waiting. Radio
    /// asks for every track it plays, and a backlog of those is work nobody wants by the
    /// time it runs. A dropped play leaves no claim behind, so the next play asks again.
    /// Returns `None` when dropped, otherwise the request carrying this play (new, or one
    /// already queued or running). `on_queued` runs only for a new request, before the worker
    /// can see it.
    #[cfg(test)]
    pub(crate) fn try_enqueue_play(
        &self,
        provider: &str,
        external_id: &str,
        source_override: DownloadSource,
        requested_by: Option<&str>,
        on_queued: Option<&dyn Fn()>,
    ) -> Option<Arc<AcquisitionRequest>> {
        self.try_enqueue_play_for(
            &AcquisitionTarget::Shared,
            provider,
            external_id,
            source_override,
            requested_by,
            on_queued,
            Vec::new(),
            None,
        )
    }

    /// [`Self::try_enqueue_play`] for one library: the shared one, or a member's own, with the
    /// play's gate (added before the worker can see a new request, and to one it joins).
    #[allow(clippy::too_many_arguments)] // the play's facts, whose library it is for and its gate
    pub(crate) fn try_enqueue_play_for(
        &self,
        target: &AcquisitionTarget,
        provider: &str,
        external_id: &str,
        source_override: DownloadSource,
        requested_by: Option<&str>,
        on_queued: Option<&dyn Fn()>,
        gates: Vec<HeartGate>,
        lossless_member: Option<LosslessMember>,
    ) -> Option<Arc<AcquisitionRequest>> {
        #[cfg(test)]
        crate::services::outside_music::counted::admit();
        let request = Arc::new(
            AcquisitionRequest::new(
                provider,
                external_id,
                false,
                false,
                true,
                Some(source_override),
                false,
                None,
            )
            .with_origin(AcquisitionOrigin::Play)
            .with_lossless_member(lossless_member),
        );
        request.add_requester(requested_by);
        request.add_target(target);
        for gate in &gates {
            request.add_gate(gate.clone());
        }
        // Already wanted: ride along, whatever is waiting, on a request this play may share; else
        // wait behind the song's running request as its own.
        let known = {
            let mut in_flight = self.in_flight.lock();
            in_flight
                .get_mut(&request.key())
                .map(|song| match song.sharing(&request) {
                    Some(known) => Claimed::Joins(known),
                    None => {
                        song.behind.push_back(request.clone());
                        Claimed::Behind
                    }
                })
        };
        match known {
            Some(Claimed::Joins(known)) => {
                join_play(&known, &gates, requested_by, target);
                return Some(known);
            }
            Some(_) => {
                if let Some(on_queued) = on_queued {
                    on_queued();
                }
                info!(
                    "{provider}:{external_id} is being fetched for someone else; this play waits behind it"
                );
                return Some(request);
            }
            None => {}
        }
        // The waiting slot is taken BEFORE the key is claimed. Claiming first and letting go on a
        // full slot would leave a heart that joined in between waiting on a request nobody runs:
        // Release does not complete it.
        if self
            .waiting_plays
            .compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            debug!(
                "Skipped play acquisition for {provider}:{external_id}: another played track is still waiting"
            );
            #[cfg(test)]
            {
                let hook = self.on_skipped_play.lock().clone();
                if let Some(hook) = hook {
                    hook();
                }
            }
            return None;
        }
        match self.claim(&request) {
            Claimed::Joins(existing) => {
                self.waiting_plays.fetch_sub(1, Ordering::SeqCst);
                join_play(&existing, &gates, requested_by, target);
                return Some(existing);
            }
            Claimed::Behind => {
                self.waiting_plays.fetch_sub(1, Ordering::SeqCst);
                if let Some(on_queued) = on_queued {
                    on_queued();
                }
                return Some(request);
            }
            Claimed::New => {}
        }
        if let Some(on_queued) = on_queued {
            on_queued();
        }
        if self.plays.try_send(request.clone()).is_err() {
            self.waiting_plays.fetch_sub(1, Ordering::SeqCst);
            warn!("Acquisition queue full (play); dropped {provider}:{external_id}");
            self.release(&request);
            request.completion.try_set_error(queue_full());
            return Some(request);
        }
        info!("Queued play acquisition for {provider}:{external_id}");
        Some(request)
    }

    /// Drains released parked entries and released re-entered entries that are currently their
    /// song's running request, promoting a released `behind` request when its song's running
    /// request is still parked and the behind request's own live targets read Open.
    fn drain_released_running(&self) -> Vec<(u64, Arc<AcquisitionRequest>)> {
        let mut ready = Vec::new();
        let mut cleanups: Vec<Box<dyn FnOnce() + Send>> = Vec::new();

        {
            let mut in_flight = self.in_flight.lock();
            let mut parked = self.parked.lock();
            let parts = self.gate_parts.lock().clone();

            let parked_running: Vec<Arc<AcquisitionRequest>> = parked
                .entries
                .iter()
                .filter(|p| p.item().state == ParkState::Parked && !p.item().dropped)
                .map(|p| Arc::clone(&p.item().request))
                .collect();

            let mut kept_entries = Vec::with_capacity(parked.entries.len());
            for mut park in parked.entries.drain(..) {
                let dropped = park.item().dropped || park.item().request.is_dropped();
                if dropped {
                    if let Some(cleanup) = park.item_mut().on_drop_record.take() {
                        cleanups.push(cleanup);
                    }
                    continue;
                }
                if park.item().state != ParkState::Released {
                    kept_entries.push(park);
                    continue;
                }
                let req = Arc::clone(&park.item().request);
                let is_running = in_flight
                    .get(&req.key())
                    .is_some_and(|song| Arc::ptr_eq(&song.running, &req));
                if is_running {
                    // Disarm the parked drop guard: the request is being dispatched to run again.
                    let _ = park.item_mut().on_drop_record.take();
                    let arrival = park.item().kept_arrival;
                    ready.push((arrival, req));
                    continue;
                }
                // Check if this released behind request can now take over while `song.running` is
                // still parked.
                let mut promoted = false;
                if let Some(parts) = &parts
                    && let Some(song) = in_flight.get_mut(&req.key())
                    && !Arc::ptr_eq(&song.running, &req)
                {
                    let running_parked = parked_running
                        .iter()
                        .any(|running| Arc::ptr_eq(running, &song.running));
                    if running_parked
                        && matches!(parts.gate.read_answers(req.live_target_set()), ReadAnswers::Open)
                        && let Some(pos) = song.behind.iter().position(|w| Arc::ptr_eq(w, &req))
                        && let Some(taken) = song.behind.remove(pos)
                    {
                        let prev = std::mem::replace(&mut song.running, taken);
                        song.behind.push_front(prev);
                        promoted = true;
                    }
                }
                if promoted {
                    let _ = park.item_mut().on_drop_record.take();
                    let arrival = park.item().kept_arrival;
                    ready.push((arrival, req));
                } else {
                    kept_entries.push(park);
                }
            }
            parked.entries = kept_entries;

            let mut kept_reentered = Vec::with_capacity(parked.reentered.len());
            for entry in parked.reentered.drain(..) {
                if entry.dropped || entry.request.is_dropped() {
                    continue;
                }
                let is_running = in_flight
                    .get(&entry.request.key())
                    .is_some_and(|song| Arc::ptr_eq(&song.running, &entry.request));
                if is_running {
                    ready.push((entry.kept_arrival, entry.request));
                } else {
                    kept_reentered.push(entry);
                }
            }
            parked.reentered = kept_reentered;
        }

        for cleanup in cleanups {
            cleanup();
        }
        ready
    }

    /// Captures a Find songs pick onto `request` at dequeue when its origin is `SongFinderPick`,
    /// binding it to the picking person with no expiry thereafter.
    fn capture_pick_at_dequeue(&self, request: &Arc<AcquisitionRequest>) {
        if request.origin != Some(AcquisitionOrigin::SongFinderPick) {
            return;
        }
        if request.picked_copy().is_some() {
            return;
        }
        let Some(person) = request.first_requester() else {
            return;
        };
        let Some(picks) = self.picks.lock().clone() else {
            return;
        };
        let copy = picks
            .take(&request.external_id, SOULSEEK_SOURCE)
            .or_else(|| picks.take(&request.external_id, LIDARR_SOURCE));
        if let Some(copy) = copy {
            request.set_picked_copy(person, copy);
        }
    }

    fn prepare_dispatched(&self, request: Arc<AcquisitionRequest>) -> Arc<AcquisitionRequest> {
        self.capture_pick_at_dequeue(&request);
        request.set_running(true);
        request
    }

    /// Take the next request, preferring plays up to `PlayStreakMax` consecutive plays while stars
    /// wait so a released star backlog never delays playback and plays never starve hearts. Stars
    /// are handed out one person at a time in fair mode, or by arrival order otherwise. `None`
    /// once `cancellation_token` or the app token is canceled.
    pub(crate) async fn dequeue(
        &self,
        cancellation_token: &CancellationToken,
    ) -> Option<Arc<AcquisitionRequest>> {
        let mut receivers = self.receivers.lock().await;
        let app_token = self.app_token();
        while !cancellation_token.is_cancelled()
            && !app_token.as_ref().is_some_and(CancellationToken::is_cancelled)
        {
            let released = self.drain_released_running();
            receivers.prepend_released(released);
            receivers.take_waiting_stars(&|| self.allocate_arrival());
            receivers.prune_dropped(&self.waiting_stars);

            let has_star = receivers.has_star();
            let streak_cap = self.play_streak_max();

            // Plays go first unless `PlayStreakMax` plays already ran consecutively while a star
            // is waiting.
            if !has_star || receivers.play_streak < streak_cap {
                while let Ok(play) = receivers.plays.try_recv() {
                    self.waiting_plays.fetch_sub(1, Ordering::SeqCst);
                    if play.is_dropped() {
                        continue;
                    }
                    if has_star {
                        receivers.play_streak += 1;
                    } else {
                        receivers.play_streak = 0;
                    }
                    return Some(self.prepare_dispatched(play));
                }
            }

            if has_star && let Some(entry) = receivers.next_star((self.fair_turns)()) {
                if entry.counted {
                    self.waiting_stars.fetch_sub(1, Ordering::SeqCst);
                }
                receivers.play_streak = 0;
                if entry.request.is_dropped() {
                    continue;
                }
                return Some(self.prepare_dispatched(entry.request));
            }

            // Re-check plays in case all stars were dropped during dispatch.
            while let Ok(play) = receivers.plays.try_recv() {
                self.waiting_plays.fetch_sub(1, Ordering::SeqCst);
                if play.is_dropped() {
                    continue;
                }
                receivers.play_streak = 0;
                return Some(self.prepare_dispatched(play));
            }

            let Receivers { stars, plays, .. } = &mut *receivers;
            let app_cancelled = async {
                match &app_token {
                    Some(token) => token.cancelled().await,
                    None => std::future::pending().await,
                }
            };
            #[allow(
                clippy::disallowed_methods,
                reason = "the queue's inbox and parked release wake, received at the loop's top holding nothing"
            )]
            let selected_star = tokio::select! {
                biased;
                () = cancellation_token.cancelled() => return None,
                () = app_cancelled => return None,
                () = self.parked_wake.notified() => None,
                play = plays.recv() => {
                    if let Some(play) = play {
                        self.waiting_plays.fetch_sub(1, Ordering::SeqCst);
                        if !play.is_dropped() {
                            receivers.play_streak = 0;
                            return Some(self.prepare_dispatched(play));
                        }
                    }
                    None
                }
                star = stars.recv() => star,
            };
            if let Some(star) = selected_star {
                let arrival = star.ensure_arrival_number(|| self.allocate_arrival());
                receivers.line_up(star, arrival, true);
            }
        }
        None
    }

    /// Give up the dedup claim. MUST run on every terminal outcome, including a drop and a
    /// failure, not just on success: a leaked claim makes every future request for that
    /// track join a job that will never run.
    pub(crate) fn release(&self, request: &Arc<AcquisitionRequest>) {
        self.release_landed(request, None);
    }

    /// [`Self::release`] for a request whose file landed at `landed`: the next request waiting
    /// behind it, someone else's, runs now and judges that file with its own gates first. Never
    /// pushes an already-parked request through the bounded channel.
    pub(crate) fn release_landed(&self, request: &Arc<AcquisitionRequest>, landed: Option<&str>) {
        request.set_running(false);
        let returned_runs = request.take_all_heart_runs_named();
        let mut cleanups: Vec<Box<dyn FnOnce() + Send>> = Vec::new();
        let mut wake_dispatcher = false;
        let next_to_send = {
            let mut in_flight = self.in_flight.lock();
            let mut parked = self.parked.lock();
            Self::drop_parked_for_request(&mut parked, request, &mut cleanups);
            let key = request.key();
            let Some(song) = in_flight.get_mut(&key) else {
                drop(parked);
                drop(in_flight);
                for cleanup in cleanups {
                    cleanup();
                }
                request.completion.hand_back_runs(returned_runs);
                return;
            };
            if !Arc::ptr_eq(&song.running, request) {
                // One that never ran lets go of its place behind.
                song.behind.retain(|waiting| !Arc::ptr_eq(waiting, request));
                drop(parked);
                drop(in_flight);
                for cleanup in cleanups {
                    cleanup();
                }
                request.completion.hand_back_runs(returned_runs);
                return;
            }
            if let Some(path) = landed.filter(|path| !path.trim().is_empty())
                && !song.landed.iter().any(|known| known == path)
            {
                song.landed.push(path.to_string());
            }
            match song.behind.pop_front() {
                Some(next) => {
                    next.landed.lock().extend(song.landed.iter().cloned());
                    song.running = next.clone();
                    if parked.has_entry_for(&next) {
                        if parked.is_entry_released(&next) {
                            wake_dispatcher = true;
                        }
                        None
                    } else {
                        Some(next)
                    }
                }
                None => {
                    in_flight.remove(&key);
                    None
                }
            }
        };
        for cleanup in cleanups {
            cleanup();
        }
        if wake_dispatcher {
            self.parked_wake.notify_one();
        }
        if let Some(next) = next_to_send
            && self.send(&next)
        {
            info!(
                "{}:{} runs again for the next person who asked for it",
                next.provider, next.external_id
            );
        }
        request.completion.hand_back_runs(returned_runs);
    }
}

fn queue_full() -> anyhow::Error {
    anyhow::anyhow!("Acquisition queue is full; try again shortly.")
}

/// A play riding along on a request in flight: with a gate of its own, its library and name wait
/// for that gate's verdict; without one, they are recorded at once.
fn join_play(
    request: &AcquisitionRequest,
    gates: &[HeartGate],
    requested_by: Option<&str>,
    target: &AcquisitionTarget,
) {
    if gates.is_empty() {
        request.add_requester(requested_by);
        request.add_target(target);
    } else {
        request.join_gated(gates, requested_by, target, None);
    }
}

#[cfg(test)]
#[path = "track_acquisition_queue_tests.rs"]
mod tests;
