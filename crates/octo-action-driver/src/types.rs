//! Closed data types shared between the action driver, the action journal ledger and Octo.
//!
//! Every type here is concrete data or a ticket signal handle carrying concrete data: no trait
//! objects, no caller closures, no type aliases and no generic parameter lists.

use alloc::collections::BTreeSet;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt;
use core::time::Duration;

use octo_gate_ticket::{Once, OnceSend, RootSend, RootSignal, WantSend, once_channel};

/// Suffix on a Find songs pick's fingerprint key, separating it from a plain Wrong version action.
pub const PICK_SUFFIX: &str = ":pick";

/// Error line published when an action's driver or re-run reply is lost before the action ends.
pub const ACTION_STOPPED_LINE: &str =
    "The library action stopped because of an error inside Octo. It runs again at the next start.";

/// Detail line recorded when another action on the same song or file is already running.
pub const BUSY_LINE: &str = "Another action on this song is still running, so this one was skipped.";

/// Detail line recorded when the journal could not be written before the file was touched.
pub const UNRECORDED_LINE: &str = "Could not write the action journal, so the file was not touched.";

/// Detail line published with `Pending` when a promise save fails after the touch or while a
/// rename holding it may already have landed.
pub const UNSAVED_AFTER_TOUCH_LINE: &str =
    "Octo is finishing this but could not save a note of it, so a restart before it ends may stop it.";

/// Identifier for one library action entry (for example `act-<uuid>`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct ActionKey(pub String);

impl ActionKey {
    pub fn new(id: String) -> Self {
        Self(id)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Display for ActionKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Identifier for one busy-guard row inside the ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct GuardId(pub u64);

impl GuardId {
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    pub const fn raw(self) -> u64 {
        self.0
    }
}

/// Sequence number of a worker spawned for one action (starts at 1; re-runs increment it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct WorkerId(pub u32);

impl WorkerId {
    pub const FIRST: Self = Self(1);

    pub const fn new(value: u32) -> Self {
        Self(value)
    }

    pub const fn raw(self) -> u32 {
        self.0
    }

    pub const fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }
}

/// Capability key proving that only this crate can lock the ledger's mutex.
#[derive(Debug)]
pub struct LedgerKey {
    _sealed: (),
}

impl LedgerKey {
    pub(crate) const fn new() -> Self {
        Self { _sealed: () }
    }
}

/// Capability key proving that only this crate can spawn on the drivers thread or mint its
/// unlocked token.
#[derive(Debug)]
pub struct DriverKey {
    _sealed: (),
}

impl DriverKey {
    pub(crate) const fn new() -> Self {
        Self { _sealed: () }
    }
}

/// Which gated storage root an action or park refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Root {
    Music,
    Pool,
}

/// Stored action kind, numbered in the journal's declaration order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[repr(i32)]
pub enum ActionKind {
    #[default]
    Delete = 0,
    WrongSong = 1,
    WrongVersion = 2,
    BetterQuality = 3,
    Keep = 4,
    WrongLyrics = 5,
    WrongCover = 6,
    FixDuplicates = 7,
    CheckVersion = 8,
}

impl ActionKind {
    pub const fn as_index(self) -> i32 {
        self as i32
    }

    pub const fn from_index(index: i32) -> Option<Self> {
        match index {
            0 => Some(Self::Delete),
            1 => Some(Self::WrongSong),
            2 => Some(Self::WrongVersion),
            3 => Some(Self::BetterQuality),
            4 => Some(Self::Keep),
            5 => Some(Self::WrongLyrics),
            6 => Some(Self::WrongCover),
            7 => Some(Self::FixDuplicates),
            8 => Some(Self::CheckVersion),
            _ => None,
        }
    }

    /// True for actions that answer about lyrics or cover art without changing the audio file.
    pub const fn leaves_the_audio(self) -> bool {
        matches!(self, Self::WrongLyrics | Self::WrongCover)
    }
}

/// Persisted journal state of an action entry (0 through 6 only; folder-unavailable is never stored).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[repr(i32)]
pub enum EntryState {
    #[default]
    Pending = 0,
    Applied = 1,
    Failed = 2,
    Unresolved = 3,
    Skipped = 4,
    Rehearsed = 5,
    Restored = 6,
}

impl EntryState {
    pub const fn as_index(self) -> i32 {
        self as i32
    }

    pub const fn from_index(index: i32) -> Option<Self> {
        match index {
            0 => Some(Self::Pending),
            1 => Some(Self::Applied),
            2 => Some(Self::Failed),
            3 => Some(Self::Unresolved),
            4 => Some(Self::Skipped),
            5 => Some(Self::Rehearsed),
            6 => Some(Self::Restored),
            _ => None,
        }
    }

    pub const fn is_terminal(self) -> bool {
        !matches!(self, Self::Pending)
    }
}

/// Wire and caller outcome state of a library action, including `FolderUnavailable` (7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[repr(i32)]
pub enum OutcomeState {
    #[default]
    Pending = 0,
    Applied = 1,
    Failed = 2,
    Unresolved = 3,
    Skipped = 4,
    Rehearsed = 5,
    Restored = 6,
    FolderUnavailable = 7,
}

impl OutcomeState {
    pub const fn as_index(self) -> i32 {
        self as i32
    }

    pub const fn from_index(index: i32) -> Option<Self> {
        match index {
            0 => Some(Self::Pending),
            1 => Some(Self::Applied),
            2 => Some(Self::Failed),
            3 => Some(Self::Unresolved),
            4 => Some(Self::Skipped),
            5 => Some(Self::Rehearsed),
            6 => Some(Self::Restored),
            7 => Some(Self::FolderUnavailable),
            _ => None,
        }
    }

    /// Converts an outcome state to a stored journal state, returning `None` for
    /// `FolderUnavailable`.
    pub const fn to_entry_state(self) -> Option<EntryState> {
        match self {
            Self::Pending => Some(EntryState::Pending),
            Self::Applied => Some(EntryState::Applied),
            Self::Failed => Some(EntryState::Failed),
            Self::Unresolved => Some(EntryState::Unresolved),
            Self::Skipped => Some(EntryState::Skipped),
            Self::Rehearsed => Some(EntryState::Rehearsed),
            Self::Restored => Some(EntryState::Restored),
            Self::FolderUnavailable => None,
        }
    }
}

/// How an action resolved its library file path, stored as its journal number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(i32)]
pub enum Resolution {
    NativeApi = 0,
    SubsonicGetSong = 1,
    LocalMappings = 2,
    None = 3,
}

impl Resolution {
    pub const fn as_index(self) -> i32 {
        self as i32
    }

    pub const fn from_index(index: i32) -> Option<Self> {
        match index {
            0 => Some(Self::NativeApi),
            1 => Some(Self::SubsonicGetSong),
            2 => Some(Self::LocalMappings),
            3 => Some(Self::None),
            _ => None,
        }
    }
}

/// Optional download source constraint on a replacement press.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(i32)]
pub enum SourceChoice {
    Soulseek = 0,
    YouTube = 1,
    SoulseekThenYouTube = 2,
    Lidarr = 3,
}

impl SourceChoice {
    pub const fn as_index(self) -> i32 {
        self as i32
    }

    pub const fn from_index(index: i32) -> Option<Self> {
        match index {
            0 => Some(Self::Soulseek),
            1 => Some(Self::YouTube),
            2 => Some(Self::SoulseekThenYouTube),
            3 => Some(Self::Lidarr),
            _ => None,
        }
    }
}

/// Closed mirror of a "replace anyway" song specification.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct AnywaySpec {
    pub title: String,
    pub album: Option<String>,
    pub length: Option<i32>,
    pub retitle: bool,
}

/// Closed mirror of a denied Soulseek peer file recorded for Put back.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DeniedPeer {
    pub username: String,
    pub filename: String,
    pub scope: Option<String>,
}

/// Provider and external id of a replacement download that has been enqueued.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct QueuedDownload {
    pub provider: String,
    pub id: String,
}

/// Closed mirror of a Mornye check pause carried back on an outcome.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PauseWindow {
    pub until_ms: i64,
    pub labels: Vec<String>,
    pub holding: Vec<String>,
    pub url: String,
}

/// Closed mirror of a library action outcome published through `ActionAnswer::Done`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Outcome {
    pub state: OutcomeState,
    pub detail: Option<String>,
    pub code: Option<String>,
    pub new_path: Option<String>,
    pub quarantine_path: Option<String>,
    pub mornye_wait: Option<PauseWindow>,
}

/// One action record held inside the in-memory ledger.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LedgerEntry {
    pub id: ActionKey,
    pub key: String,
    pub action: ActionKind,
    pub navidrome_id: String,
    pub username: String,
    pub asker: String,
    pub by_person: bool,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub match_key: String,
    pub source_path: Option<String>,
    pub quarantine_path: Option<String>,
    pub resolution: Option<Resolution>,
    pub state: EntryState,
    pub detail: Option<String>,
    pub dry_run: bool,
    pub at_ms: i64,
    pub history_kept: Option<bool>,
    pub revealed_path: Option<String>,
    pub copy: bool,
    pub download_allowed: bool,
    pub denied_source: Option<DeniedPeer>,
    pub promised: bool,
    pub refused: bool,
    pub waiting_for_folder: Option<Root>,
    pub anyway: Option<AnywaySpec>,
    pub only_source: Option<SourceChoice>,
    pub picked: bool,
    pub picked_id: Option<String>,
    pub queued: Option<QueuedDownload>,
}

impl LedgerEntry {
    /// True when this entry prevents future re-downloads of the same song.
    pub fn blocks_downloads(&self) -> bool {
        self.action == ActionKind::Delete
            && self.state == EntryState::Applied
            && !self.dry_run
            && !self.copy
            && !self.download_allowed
    }
}

/// Resource lock key held by an in-flight action.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BusyKey {
    Path(String),
    Song(String),
}

/// Live busy-guard entry stored inside the ledger by `GuardId`.
pub struct GuardRow {
    pub keys: BTreeSet<BusyKey>,
    pub shares: u32,
    pub freed: RootSend<bool>,
}

/// Deduplication key for currently open actions in the ledger's open index.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OpenKey {
    pub action: ActionKind,
    pub navidrome_id: String,
    pub picked_id: Option<String>,
    pub anyway: Option<AnywaySpec>,
    pub only_source: Option<SourceChoice>,
}

/// Live open-action handle stored in the ledger's open index.
#[derive(Clone)]
pub struct OpenRow {
    pub id: ActionKey,
    pub answer: RootSignal<ActionAnswer>,
    pub asks: Arc<RootSend<Asks>>,
}

/// Result of attempting to open a new action row in the ledger.
pub enum OpenResult {
    Opened { seq: u64 },
    Joined(OpenRow),
}

/// How a ledger edit addresses an existing entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryTarget {
    Id(ActionKey),
    Key(String),
}

/// Partial field update applied to an existing ledger entry by `Edit::Update`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EntryPatch {
    pub detail: Option<Option<String>>,
    pub waiting_for_folder: Option<Option<Root>>,
    pub quarantine_path: Option<Option<String>>,
    pub revealed_path: Option<Option<String>>,
    pub history_kept: Option<bool>,
    pub queued: Option<QueuedDownload>,
    pub denied_source: Option<DeniedPeer>,
    pub at_ms: Option<i64>,
}

/// One path relocation applied across journal entries by `Edit::MovePaths`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathMove {
    pub from: String,
    pub to: String,
}

/// Closed set of mutations applied to the in-memory ledger under one lock hold.
pub enum Edit {
    Open {
        key: OpenKey,
        entry: LedgerEntry,
        row: OpenRow,
    },
    Update {
        id: ActionKey,
        patch: EntryPatch,
    },
    Rekey {
        id: ActionKey,
        facts: Facts,
        state: Option<EntryState>,
        detail: Option<String>,
        at_ms: Option<i64>,
        close_row: Option<OpenKey>,
    },
    Complete {
        target: EntryTarget,
        state: EntryState,
        detail: Option<String>,
        quarantine_path: Option<String>,
        history_kept: Option<bool>,
        revealed_path: Option<String>,
        at_ms: Option<i64>,
        close_row: Option<OpenKey>,
    },
    Forget {
        id: ActionKey,
        close_row: Option<OpenKey>,
    },
    Record {
        entry: LedgerEntry,
    },
    SetDenied {
        target: EntryTarget,
        denied: DeniedPeer,
    },
    MovePaths {
        moves: Vec<PathMove>,
    },
    AllowDownloads {
        key: String,
    },
    AllowSong {
        match_key: String,
    },
    Lift {
        match_key: String,
    },
    Promise {
        id: ActionKey,
    },
    Refuse {
        id: ActionKey,
    },
    Unpromise {
        id: ActionKey,
    },
    CloseRow {
        key: OpenKey,
        id: ActionKey,
    },
}

/// Tag identifying which `Edit` variant was applied, used in `Anomaly::MissingEntry`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EditKind {
    Open,
    Update,
    Rekey,
    Complete,
    Forget,
    Record,
    SetDenied,
    MovePaths,
    AllowDownloads,
    AllowSong,
    Lift,
    Promise,
    Refuse,
    Unpromise,
    CloseRow,
}

impl Edit {
    pub const fn kind(&self) -> EditKind {
        match self {
            Self::Open { .. } => EditKind::Open,
            Self::Update { .. } => EditKind::Update,
            Self::Rekey { .. } => EditKind::Rekey,
            Self::Complete { .. } => EditKind::Complete,
            Self::Forget { .. } => EditKind::Forget,
            Self::Record { .. } => EditKind::Record,
            Self::SetDenied { .. } => EditKind::SetDenied,
            Self::MovePaths { .. } => EditKind::MovePaths,
            Self::AllowDownloads { .. } => EditKind::AllowDownloads,
            Self::AllowSong { .. } => EditKind::AllowSong,
            Self::Lift { .. } => EditKind::Lift,
            Self::Promise { .. } => EditKind::Promise,
            Self::Refuse { .. } => EditKind::Refuse,
            Self::Unpromise { .. } => EditKind::Unpromise,
            Self::CloseRow { .. } => EditKind::CloseRow,
        }
    }
}

/// Result of a counted ledger write (`seq` after the write and number of entries modified).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApplyOutcome {
    pub seq: u64,
    pub changed: usize,
}

/// Result of attempting to refuse a promise before a snapshot holding it starts renaming.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefuseOutcome {
    Refused { seq: u64 },
    MayBeSaved,
}

/// Closed set of read queries against the in-memory ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Query {
    AlreadyApplied { key: String },
    WrongVersionAsked { navidrome_id: String, asked: String },
    NeverRequested { match_key: String },
    Pending,
    Recent { limit: usize },
    Open { key: OpenKey },
    Entry(ActionKey),
}

/// Owned answer returned by a ledger `Query`.
pub enum Answer {
    Bool(bool),
    Entries(Vec<LedgerEntry>),
    Open(Option<OpenRow>),
    Entry(Option<LedgerEntry>),
}

/// Point-in-time owned copy of the ledger serialized by the journal flusher thread.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Snapshot {
    pub seq: u64,
    pub entries: Vec<LedgerEntry>,
}

/// Resolved file and song facts reported by a worker at the pre-touch point or terminal re-key.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Facts {
    pub key: String,
    pub source_path: Option<String>,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub match_key: String,
    pub resolution: Option<Resolution>,
}

/// Whether the pre-touch step mutates a library audio file or records a lyrics/cover answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TouchKind {
    File,
    Answer,
}

/// Monotonic step number matching a worker's request for a driver verdict with the reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Step(pub u64);

impl Step {
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    pub const fn raw(self) -> u64 {
        self.0
    }
}

/// Non-state field update sent from a worker or replacement callback to the action driver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordEdit {
    Denied(DeniedPeer),
    Quarantined(String),
    Revealed(String),
    Queued(QueuedDownload),
    HistoryKept { kept: bool, detail: Option<String> },
}

/// How the driver should finalize the ledger entry when a worker reports `ActionEvent::Done`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Finish {
    Rekey {
        state: EntryState,
        facts: Facts,
        detail: Option<String>,
    },
    Forget,
    Complete {
        state: EntryState,
        detail: Option<String>,
        quarantine_path: Option<String>,
    },
    Rerun,
}

/// Acknowledgement result for a durable `Record` event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AckAnswer {
    Saved,
    NotSaved,
}

/// One-shot sender delivered to the driver to acknowledge a durable `Record` event.
#[derive(Debug)]
pub struct AckSend(pub OnceSend<AckAnswer>);

impl AckSend {
    /// Delivers `answer` to the paired [`AckWait`].
    pub fn send(self, answer: AckAnswer) {
        let _ = self.0.send(answer);
    }
}

/// One-shot receiver awaited by the worker or callback for a durable `Record` acknowledgement.
#[derive(Debug)]
pub struct AckWait(pub Once<AckAnswer>);

impl AckWait {
    /// Waits for the driver's save acknowledgement, answering `NotSaved` at once if the
    /// sender dropped without replying.
    pub async fn wait(self) -> AckAnswer {
        #[expect(
            clippy::disallowed_methods,
            reason = "bounded save acknowledgement answered by the action driver thread, never a gate check"
        )]
        match self.0.wait_raw().await {
            Ok(answer) => answer,
            Err(_) => AckAnswer::NotSaved,
        }
    }
}

/// Event sent from a worker or replacement callback to its action driver.
#[derive(Debug)]
pub enum ActionEvent {
    Touched {
        facts: Facts,
        kind: TouchKind,
        step: Step,
    },
    Record {
        record: RecordEdit,
        ack: Option<AckSend>,
    },
    Parked {
        target: Root,
        step: Option<Step>,
    },
    Done {
        outcome: Outcome,
        finish: Finish,
        at_ms: Option<i64>,
    },
    Failed(String),
}

impl ActionEvent {
    /// Builds a durable `Record` event paired with its one-shot save acknowledgement waiter.
    pub fn with_ack(record: RecordEdit) -> (Self, AckWait) {
        let (tx, rx) = once_channel();
        (
            Self::Record {
                record,
                ack: Some(AckSend(tx)),
            },
            AckWait(rx),
        )
    }
}

/// Decision sent back to a worker waiting at a pre-touch or pre-park step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerdictGo {
    Go,
    Stop(String),
    Close,
    Park,
}

/// Verdict for one numbered worker step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    pub step: Step,
    pub go: VerdictGo,
}

/// Driver-to-worker signal state.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WorkerInput {
    pub verdict: Option<Verdict>,
    pub rerun: bool,
}

/// Closed message delivered to a driver's inbox.
#[derive(Debug)]
pub enum DriverMsg {
    Event { worker: WorkerId, event: ActionEvent },
    WorkerEnded { worker: WorkerId, panicked: bool },
}

/// Reply sent by a supervised re-run desk turn to the waiting driver's `Once<RerunReply>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RerunReply {
    Go { worker: WorkerId },
    Refused { line: String },
}

/// Request sent from an adopted action's driver to the executor's re-run desk.
pub struct RerunAsked {
    pub id: ActionKey,
    pub worker: WorkerId,
    pub reply: OnceSend<RerunReply>,
    pub input: RootSignal<WorkerInput>,
    pub share: crate::busy::BusyGuard,
}

/// Unexpected condition reported by a driver to its supervisor for logging on the main runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Anomaly {
    RerunNotAllowed { worker: WorkerId },
    RerunWithoutGuard,
    StaleEvent { worker: WorkerId, current: WorkerId },
    EarlyEvent { worker: WorkerId },
    MissingEntry { edit: EditKind },
}

/// Answer state published by an action driver (or its supervisor on panic) to HTTP and background
/// readers.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ActionAnswer {
    #[default]
    Deciding,
    Pending {
        action_id: ActionKey,
        line: Option<String>,
    },
    Closed {
        target: Root,
    },
    Unsaved {
        line: String,
    },
    Done(Outcome),
    Errored(String),
}

impl ActionAnswer {
    /// True once the action has reached a terminal answer.
    pub const fn is_final(&self) -> bool {
        matches!(self, Self::Closed { .. } | Self::Done(_) | Self::Errored(_))
    }
}

/// Monotonic joiner counters raised by presses that join an already open action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Asks {
    pub joined: u64,
    pub promise: u64,
}

/// Sequence watermarks published by the journal flusher after each save attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Saved {
    pub through: u64,
    pub maybe_through: u64,
    pub failed_through: u64,
}

impl Saved {
    /// Highest sequence covered by any save outcome (saved, uncertain rename or failed before rename).
    pub const fn max_answered(self) -> u64 {
        let first = if self.through >= self.maybe_through {
            self.through
        } else {
            self.maybe_through
        };
        if first >= self.failed_through {
            first
        } else {
            self.failed_through
        }
    }
}

/// How a driver requests persistence from the journal: either via the flusher thread or an
/// immediate in-memory acknowledgement for a pathless journal.
#[derive(Clone)]
pub enum SaveLink {
    Flusher(WantSend),
    Pathless(Arc<RootSend<Saved>>),
}

impl SaveLink {
    /// Requests persistence through at least `seq`, or publishes `through >= seq` immediately
    /// for a pathless journal.
    pub fn want(&self, seq: u64) {
        match self {
            Self::Flusher(want) => want.raise(seq),
            Self::Pathless(saved) => {
                saved.send_modify(|current| {
                    if seq > current.through {
                        current.through = seq;
                    }
                });
            }
        }
    }
}

/// Per-action timeout budgets captured from `GateSettings` when the action starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Times {
    pub patience: Option<Duration>,
    pub promise_save: Duration,
    pub ack: Duration,
}
