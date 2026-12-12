//! The write-ahead ledger for library actions, `<config>/library-actions.json`.

use std::collections::{HashMap, HashSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex as StdMutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use octo_action_driver::{
    ActionKey, ActionKind, Answer, AnywaySpec, ApplyOutcome, BusyGuard, BusyKey, DeniedPeer, Edit,
    EntryState, EntryTarget, LedgerEntry, LedgerHandle, OpenKey, OpenResult, OpenRow, OutcomeState, PathMove,
    Query, QueuedDownload, Resolution, Root, SaveLink, Saved, Snapshot, SourceChoice,
};
use octo_core::common::SongIdentity;
use octo_core::common::dotnet;
use octo_core::json::datetime;
use octo_core::settings::{DownloadSource, GateSettings, LibraryAction};
use octo_gate_ticket::quiet::{QuietLevel, mark_thread};
use octo_gate_ticket::{RootSend, RootSignal, ThreadWait, WantSend, root_channel, want_channel};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize, Serializer};
use serde_repr::{Deserialize_repr, Serialize_repr};
use tracing::{info, warn};

use super::PathSource;
use super::library_action_policy::LibraryActionPolicy;
use crate::services::common::download_picks::AnywaySong;
use crate::services::crash_reports::server_panic::set_thread_name;
use crate::services::gate::Target;
use crate::services::state_file::{self, Landed, LicensedSaveError};

/// OS thread name of the dedicated action-journal flusher.
pub const FLUSHER_THREAD_NAME: &str = "octo-journal-flusher";

/// Outcome state of one library action, including [`Self::FolderUnavailable`], which is an
/// outcome only and is never serialized to the action journal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(i32)]
pub enum LibraryActionState {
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

impl LibraryActionState {
    /// The state's name, in PascalCase.
    pub fn name(self) -> &'static str {
        match self {
            LibraryActionState::Pending => "Pending",
            LibraryActionState::Applied => "Applied",
            LibraryActionState::Failed => "Failed",
            LibraryActionState::Unresolved => "Unresolved",
            LibraryActionState::Skipped => "Skipped",
            LibraryActionState::Rehearsed => "Rehearsed",
            LibraryActionState::Restored => "Restored",
            LibraryActionState::FolderUnavailable => "FolderUnavailable",
        }
    }

    pub const fn from_outcome_state(state: OutcomeState) -> Self {
        match state {
            OutcomeState::Pending => Self::Pending,
            OutcomeState::Applied => Self::Applied,
            OutcomeState::Failed => Self::Failed,
            OutcomeState::Unresolved => Self::Unresolved,
            OutcomeState::Skipped => Self::Skipped,
            OutcomeState::Rehearsed => Self::Rehearsed,
            OutcomeState::Restored => Self::Restored,
            OutcomeState::FolderUnavailable => Self::FolderUnavailable,
        }
    }

    pub const fn to_outcome_state(self) -> OutcomeState {
        match self {
            Self::Pending => OutcomeState::Pending,
            Self::Applied => OutcomeState::Applied,
            Self::Failed => OutcomeState::Failed,
            Self::Unresolved => OutcomeState::Unresolved,
            Self::Skipped => OutcomeState::Skipped,
            Self::Rehearsed => OutcomeState::Rehearsed,
            Self::Restored => OutcomeState::Restored,
            Self::FolderUnavailable => OutcomeState::FolderUnavailable,
        }
    }
}

/// Persisted journal state of a library action entry, written as its integer 0..=6.
///
/// `FolderUnavailable` is deliberately absent so no serialized journal entry can ever carry a
/// state number an older server cannot deserialize.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize_repr, Deserialize_repr)]
#[repr(i32)]
pub enum StoredActionState {
    /// Written before the file is touched. A crash leaves this behind, and startup reconciles
    /// or resumes it rather than blindly re-running.
    #[default]
    Pending = 0,
    Applied = 1,
    Failed = 2,

    /// The id could not be resolved to a file. Never a success, never a delete.
    Unresolved = 3,
    Skipped = 4,

    /// A rehearsal: everything ran except touching the file.
    Rehearsed = 5,

    /// A removed song put back from the trash. Neither applied nor skipped, so the same file can
    /// be removed again.
    Restored = 6,
}

impl StoredActionState {
    /// The state's name, in PascalCase.
    pub fn name(self) -> &'static str {
        match self {
            StoredActionState::Pending => "Pending",
            StoredActionState::Applied => "Applied",
            StoredActionState::Failed => "Failed",
            StoredActionState::Unresolved => "Unresolved",
            StoredActionState::Skipped => "Skipped",
            StoredActionState::Rehearsed => "Rehearsed",
            StoredActionState::Restored => "Restored",
        }
    }

    /// Converts a caller outcome state into a stored journal state, returning `None` for
    /// [`LibraryActionState::FolderUnavailable`].
    pub const fn from_outcome(state: LibraryActionState) -> Option<Self> {
        match state {
            LibraryActionState::Pending => Some(Self::Pending),
            LibraryActionState::Applied => Some(Self::Applied),
            LibraryActionState::Failed => Some(Self::Failed),
            LibraryActionState::Unresolved => Some(Self::Unresolved),
            LibraryActionState::Skipped => Some(Self::Skipped),
            LibraryActionState::Rehearsed => Some(Self::Rehearsed),
            LibraryActionState::Restored => Some(Self::Restored),
            LibraryActionState::FolderUnavailable => None,
        }
    }

    /// Widens this stored state to the caller outcome enum.
    pub const fn into_outcome(self) -> LibraryActionState {
        match self {
            Self::Pending => LibraryActionState::Pending,
            Self::Applied => LibraryActionState::Applied,
            Self::Failed => LibraryActionState::Failed,
            Self::Unresolved => LibraryActionState::Unresolved,
            Self::Skipped => LibraryActionState::Skipped,
            Self::Rehearsed => LibraryActionState::Rehearsed,
            Self::Restored => LibraryActionState::Restored,
        }
    }

    pub const fn from_entry_state(state: EntryState) -> Self {
        match state {
            EntryState::Pending => Self::Pending,
            EntryState::Applied => Self::Applied,
            EntryState::Failed => Self::Failed,
            EntryState::Unresolved => Self::Unresolved,
            EntryState::Skipped => Self::Skipped,
            EntryState::Rehearsed => Self::Rehearsed,
            EntryState::Restored => Self::Restored,
        }
    }

    pub const fn to_entry_state(self) -> EntryState {
        match self {
            Self::Pending => EntryState::Pending,
            Self::Applied => EntryState::Applied,
            Self::Failed => EntryState::Failed,
            Self::Unresolved => EntryState::Unresolved,
            Self::Skipped => EntryState::Skipped,
            Self::Rehearsed => EntryState::Rehearsed,
            Self::Restored => EntryState::Restored,
        }
    }
}

/// The name of a library action, in PascalCase.
pub fn action_name(action: LibraryAction) -> &'static str {
    match action {
        LibraryAction::Delete => "Delete",
        LibraryAction::WrongSong => "WrongSong",
        LibraryAction::WrongVersion => "WrongVersion",
        LibraryAction::BetterQuality => "BetterQuality",
        LibraryAction::Keep => "Keep",
        LibraryAction::WrongLyrics => "WrongLyrics",
        LibraryAction::WrongCover => "WrongCover",
        LibraryAction::FixDuplicates => "FixDuplicates",
        LibraryAction::CheckVersion => "CheckVersion",
    }
}

/// Provider and external id of a replacement download recorded on a journal entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct QueuedActionDownload {
    #[serde(default, deserialize_with = "state_file::null_as_default")]
    pub provider: String,
    #[serde(default, deserialize_with = "state_file::null_as_default")]
    pub id: String,
}

/// The path a library action came through. Absent means an app or Octo's own work.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Via {
    /// A person signed in on the dashboard.
    Dashboard,
}

impl Via {
    pub fn is_dashboard(&self) -> bool {
        matches!(self, Via::Dashboard)
    }
}

/// What a journal entry records about its run: whether it only rehearsed, and the path it came
/// through.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct JournalStamp {
    pub rehearsed: bool,
    pub via: Option<Via>,
}

impl JournalStamp {
    /// For an entry that records what the run decided to do.
    pub fn of(policy: &LibraryActionPolicy) -> Self {
        JournalStamp {
            rehearsed: policy.rehearse(),
            via: mark(policy),
        }
    }

    /// For an entry that records something that really happened, whatever the rehearsal setting.
    pub fn happened(policy: &LibraryActionPolicy) -> Self {
        JournalStamp {
            rehearsed: false,
            via: mark(policy),
        }
    }
}

fn mark(policy: &LibraryActionPolicy) -> Option<Via> {
    policy.from_dashboard().then_some(Via::Dashboard)
}

/// One library action, as the journal records it, its fields in the state file's order.
/// Serialized by hand ([`Serialize`] below) because the file also carries the computed
/// `BlocksDownloads`, and newer optional fields are omitted at their defaults.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct LibraryActionEntry {
    #[serde(default, deserialize_with = "state_file::null_as_default")]
    pub key: String,
    #[serde(default, with = "action_number")]
    pub action: LibraryAction,
    #[serde(default, deserialize_with = "state_file::null_as_default")]
    pub navidrome_id: String,
    #[serde(default, deserialize_with = "state_file::null_as_default")]
    pub username: String,
    #[serde(default, deserialize_with = "state_file::null_as_default")]
    pub title: String,
    #[serde(default, deserialize_with = "state_file::null_as_default")]
    pub artist: String,
    #[serde(default, deserialize_with = "state_file::null_as_default")]
    pub album: String,
    #[serde(default)]
    pub source_path: Option<String>,
    #[serde(default)]
    pub quarantine_path: Option<String>,
    #[serde(default, with = "path_source_number")]
    pub resolution: Option<PathSource>,
    #[serde(default)]
    pub state: StoredActionState,
    #[serde(default)]
    pub detail: Option<String>,
    #[serde(default)]
    pub dry_run: bool,
    /// The path the action came through. None for an app or Octo's own work, and for every entry
    /// an older build wrote.
    #[serde(default)]
    pub via: Option<Via>,
    #[serde(default = "datetime::min_value", with = "datetime::utc")]
    pub at_utc: DateTime<Utc>,
    /// Whether Navidrome kept a replaced song as the same song; None until checked.
    #[serde(default)]
    pub history_kept: Option<bool>,
    /// Where a replacement moved in, recorded the moment it did. A restart after that
    /// finds the swap done instead of putting the original back beside it.
    #[serde(default)]
    pub revealed_path: Option<String>,
    /// A Delete of one copy of a song the library keeps another of, so not a song the person
    /// never wants again.
    #[serde(default)]
    pub copy: bool,
    /// The admin chose Allow downloading again: a song removed from disk that may be downloaded
    /// once more, while its file stays in the trash.
    #[serde(default)]
    pub download_allowed: bool,
    /// The Soulseek user and file a Wrong song denied as the wrong song, so Put back lifts
    /// exactly that denial. None when nothing was denied.
    #[serde(default)]
    pub denied_source: Option<DeniedSource>,
    /// Action identifier minted when the action opened (`act-<uuid>`), kept across re-keying.
    #[serde(default)]
    pub action_id: Option<String>,
    /// The request's acting username (kept even when `username` is hidden on the journal row).
    #[serde(default, deserialize_with = "state_file::null_as_default")]
    pub asker: String,
    /// True when the original press carried a person's Subsonic credential.
    #[serde(default)]
    pub by_person: bool,
    /// True once Octo promised to finish this action in the background (`pending` published).
    #[serde(default)]
    pub promised: bool,
    /// True when a promise save was refused before rename so a restart must not run this entry.
    #[serde(default)]
    pub refused: bool,
    /// Storage root this pending action is currently waiting on, if parked.
    #[serde(default)]
    pub waiting_for_folder: Option<Target>,
    /// Replace-anyway specification kept for re-running a parked or interrupted action.
    #[serde(default)]
    pub anyway: Option<AnywaySong>,
    /// Single-source constraint kept for re-running a parked or interrupted action.
    #[serde(default)]
    pub only_source: Option<DownloadSource>,
    /// True when this Wrong version action came from a Find songs pick.
    #[serde(default)]
    pub picked: bool,
    /// Identifier of the picked copy for Find songs deduplication and re-run.
    #[serde(default)]
    pub picked_id: Option<String>,
    /// Provider and external id of the replacement download queued for this action.
    #[serde(default)]
    pub queued: Option<QueuedActionDownload>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix_id: Option<String>,
}

impl Default for LibraryActionEntry {
    fn default() -> Self {
        Self {
            key: String::new(),
            action: LibraryAction::Delete,
            navidrome_id: String::new(),
            username: String::new(),
            title: String::new(),
            artist: String::new(),
            album: String::new(),
            source_path: None,
            quarantine_path: None,
            resolution: None,
            state: StoredActionState::Pending,
            detail: None,
            dry_run: false,
            via: None,
            at_utc: datetime::min_value(),
            history_kept: None,
            revealed_path: None,
            copy: false,
            download_allowed: false,
            denied_source: None,
            action_id: None,
            asker: String::new(),
            by_person: false,
            promised: false,
            refused: false,
            waiting_for_folder: None,
            anyway: None,
            only_source: None,
            picked: false,
            picked_id: None,
            queued: None,
            fix_id: None,
        }
    }
}

/// What the file fingerprint in a Find songs pick's key ends with, so a pick that replaces a song
/// as Wrong version does is an action of its own.
pub const PICK_SUFFIX: &str = ":pick";

/// What the file fingerprint in the keys of a duplicate fix's own entries starts with
/// (`BetterQuality|<id>|keep-marks:<ticks>`, `Delete|<id>|keep-marks:<ticks>`). Library health's
/// start pass settles these entries; [`LibraryActionJournal::reconcile`] leaves them alone.
pub const KEEP_MARKS_MARK: &str = "keep-marks:";

/// One Soulseek user's file, as the rejected peer registry keys it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct DeniedSource {
    pub username: String,
    pub filename: String,
    /// The song scope of the one refusal Put back lifts, when the refusal was one song's. None for
    /// a refusal of the file for every song.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

impl LibraryActionEntry {
    /// Whether this entry keeps the song from being downloaded again.
    pub fn blocks_downloads(&self) -> bool {
        self.action == LibraryAction::Delete
            && self.state == StoredActionState::Applied
            && !self.dry_run
            && !self.copy
            && !self.download_allowed
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl Serialize for LibraryActionEntry {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        #[serde(rename_all = "PascalCase")]
        struct Written<'a> {
            key: &'a str,
            #[serde(with = "action_number")]
            action: LibraryAction,
            navidrome_id: &'a str,
            username: &'a str,
            title: &'a str,
            artist: &'a str,
            album: &'a str,
            source_path: &'a Option<String>,
            quarantine_path: &'a Option<String>,
            #[serde(with = "path_source_number")]
            resolution: Option<PathSource>,
            state: StoredActionState,
            detail: &'a Option<String>,
            dry_run: bool,
            #[serde(skip_serializing_if = "Option::is_none")]
            via: Option<Via>,
            #[serde(with = "datetime::utc")]
            at_utc: DateTime<Utc>,
            history_kept: Option<bool>,
            revealed_path: &'a Option<String>,
            copy: bool,
            download_allowed: bool,
            blocks_downloads: bool,
            #[serde(skip_serializing_if = "Option::is_none")]
            denied_source: &'a Option<DeniedSource>,
            #[serde(skip_serializing_if = "Option::is_none")]
            action_id: &'a Option<String>,
            #[serde(skip_serializing_if = "str::is_empty")]
            asker: &'a str,
            #[serde(skip_serializing_if = "is_false")]
            by_person: bool,
            #[serde(skip_serializing_if = "is_false")]
            promised: bool,
            #[serde(skip_serializing_if = "is_false")]
            refused: bool,
            #[serde(skip_serializing_if = "Option::is_none")]
            waiting_for_folder: &'a Option<Target>,
            #[serde(skip_serializing_if = "Option::is_none")]
            anyway: &'a Option<AnywaySong>,
            #[serde(skip_serializing_if = "Option::is_none")]
            only_source: &'a Option<DownloadSource>,
            #[serde(skip_serializing_if = "is_false")]
            picked: bool,
            #[serde(skip_serializing_if = "Option::is_none")]
            picked_id: &'a Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            queued: &'a Option<QueuedActionDownload>,
            #[serde(skip_serializing_if = "Option::is_none")]
            fix_id: &'a Option<String>,
        }
        Written {
            key: &self.key,
            action: self.action,
            navidrome_id: &self.navidrome_id,
            username: &self.username,
            title: &self.title,
            artist: &self.artist,
            album: &self.album,
            source_path: &self.source_path,
            quarantine_path: &self.quarantine_path,
            resolution: self.resolution,
            state: self.state,
            detail: &self.detail,
            dry_run: self.dry_run,
            via: self.via,
            at_utc: self.at_utc,
            history_kept: self.history_kept,
            revealed_path: &self.revealed_path,
            copy: self.copy,
            download_allowed: self.download_allowed,
            blocks_downloads: self.blocks_downloads(),
            denied_source: &self.denied_source,
            action_id: &self.action_id,
            asker: &self.asker,
            by_person: self.by_person,
            promised: self.promised,
            refused: self.refused,
            waiting_for_folder: &self.waiting_for_folder,
            anyway: &self.anyway,
            only_source: &self.only_source,
            picked: self.picked,
            picked_id: &self.picked_id,
            queued: &self.queued,
            fix_id: &self.fix_id,
        }
        .serialize(serializer)
    }
}

/// `LibraryAction` as its number, which is how the journal stores it.
mod action_number {
    use octo_core::settings::LibraryAction;
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(value: &LibraryAction, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_i32(value.as_index())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<LibraryAction, D::Error> {
        let number = i32::deserialize(d)?;
        LibraryAction::from_index(number)
            .ok_or_else(|| D::Error::custom(format!("no library action is numbered {number}")))
    }
}

/// `PathSource?` as its number, or null.
mod path_source_number {
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    use super::PathSource;

    const ALL: [PathSource; 4] = [
        PathSource::NativeApi,
        PathSource::SubsonicGetSong,
        PathSource::LocalMappings,
        PathSource::None,
    ];

    pub fn serialize<S: Serializer>(value: &Option<PathSource>, s: S) -> Result<S::Ok, S::Error> {
        match value {
            Some(source) => s.serialize_i32(ALL.iter().position(|s| s == source).unwrap_or(0) as i32),
            None => s.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<PathSource>, D::Error> {
        match Option::<i32>::deserialize(d)? {
            None => Ok(None),
            Some(number) => usize::try_from(number)
                .ok()
                .and_then(|i| ALL.get(i).copied())
                .map(Some)
                .ok_or_else(|| D::Error::custom(format!("no path source is numbered {number}"))),
        }
    }
}

// ---- Conversion between Octo types and octo-action-driver closed types ---------------------

const UNIX_EPOCH_TICKS: i64 = 621_355_968_000_000_000;
const TICKS_PER_SECOND: i64 = 10_000_000;

/// Encodes a UTC timestamp as 100-nanosecond ticks since `0001-01-01T00:00:00Z` for storage in
/// `LedgerEntry.at_ms`, preserving sub-millisecond journal timestamps losslessly.
pub fn utc_to_ledger_time(dt: DateTime<Utc>) -> i64 {
    let unix_ticks = dt
        .timestamp()
        .saturating_mul(TICKS_PER_SECOND)
        .saturating_add(i64::from(dt.timestamp_subsec_nanos() / 100));
    unix_ticks.saturating_add(UNIX_EPOCH_TICKS)
}

/// Decodes a ledger timestamp produced by [`utc_to_ledger_time`] back to `DateTime<Utc>`.
pub fn ledger_time_to_utc(ticks: i64) -> DateTime<Utc> {
    let unix_ticks = ticks.saturating_sub(UNIX_EPOCH_TICKS);
    let secs = unix_ticks.div_euclid(TICKS_PER_SECOND);
    let subsec_ticks = unix_ticks.rem_euclid(TICKS_PER_SECOND) as u32;
    DateTime::from_timestamp(secs, subsec_ticks * 100).unwrap_or_else(datetime::min_value)
}

pub const fn action_to_kind(action: LibraryAction) -> ActionKind {
    match action {
        LibraryAction::Delete => ActionKind::Delete,
        LibraryAction::WrongSong => ActionKind::WrongSong,
        LibraryAction::WrongVersion => ActionKind::WrongVersion,
        LibraryAction::BetterQuality => ActionKind::BetterQuality,
        LibraryAction::Keep => ActionKind::Keep,
        LibraryAction::WrongLyrics => ActionKind::WrongLyrics,
        LibraryAction::WrongCover => ActionKind::WrongCover,
        LibraryAction::FixDuplicates => ActionKind::FixDuplicates,
        LibraryAction::CheckVersion => ActionKind::CheckVersion,
    }
}

pub const fn kind_to_action(kind: ActionKind) -> LibraryAction {
    match kind {
        ActionKind::Delete => LibraryAction::Delete,
        ActionKind::WrongSong => LibraryAction::WrongSong,
        ActionKind::WrongVersion => LibraryAction::WrongVersion,
        ActionKind::BetterQuality => LibraryAction::BetterQuality,
        ActionKind::Keep => LibraryAction::Keep,
        ActionKind::WrongLyrics => LibraryAction::WrongLyrics,
        ActionKind::WrongCover => LibraryAction::WrongCover,
        ActionKind::FixDuplicates => LibraryAction::FixDuplicates,
        ActionKind::CheckVersion => LibraryAction::CheckVersion,
    }
}

pub const fn path_source_to_resolution(source: PathSource) -> Resolution {
    match source {
        PathSource::NativeApi => Resolution::NativeApi,
        PathSource::SubsonicGetSong => Resolution::SubsonicGetSong,
        PathSource::LocalMappings => Resolution::LocalMappings,
        PathSource::None => Resolution::None,
    }
}

pub const fn resolution_to_path_source(resolution: Resolution) -> PathSource {
    match resolution {
        Resolution::NativeApi => PathSource::NativeApi,
        Resolution::SubsonicGetSong => PathSource::SubsonicGetSong,
        Resolution::LocalMappings => PathSource::LocalMappings,
        Resolution::None => PathSource::None,
    }
}

pub const fn target_to_root(target: Target) -> Root {
    match target {
        Target::MusicRoot => Root::Music,
        Target::Pool => Root::Pool,
    }
}

pub const fn root_to_target(root: Root) -> Target {
    match root {
        Root::Music => Target::MusicRoot,
        Root::Pool => Target::Pool,
    }
}

pub const fn source_to_choice(source: DownloadSource) -> SourceChoice {
    match source {
        DownloadSource::Soulseek => SourceChoice::Soulseek,
        DownloadSource::YouTube => SourceChoice::YouTube,
        DownloadSource::SoulseekThenYouTube => SourceChoice::SoulseekThenYouTube,
        DownloadSource::Lidarr => SourceChoice::Lidarr,
    }
}

pub const fn choice_to_source(choice: SourceChoice) -> DownloadSource {
    match choice {
        SourceChoice::Soulseek => DownloadSource::Soulseek,
        SourceChoice::YouTube => DownloadSource::YouTube,
        SourceChoice::SoulseekThenYouTube => DownloadSource::SoulseekThenYouTube,
        SourceChoice::Lidarr => DownloadSource::Lidarr,
    }
}

pub fn anyway_to_spec(anyway: &AnywaySong) -> AnywaySpec {
    AnywaySpec {
        title: anyway.title.clone(),
        album: anyway.album.clone(),
        length: anyway.length,
        retitle: anyway.retitle,
    }
}

pub fn spec_to_anyway(spec: AnywaySpec) -> AnywaySong {
    AnywaySong {
        title: spec.title,
        album: spec.album,
        length: spec.length,
        retitle: spec.retitle,
    }
}

pub fn denied_to_peer(denied: &DeniedSource) -> DeniedPeer {
    DeniedPeer {
        username: denied.username.clone(),
        filename: denied.filename.clone(),
        scope: denied.scope.clone(),
    }
}

pub fn peer_to_denied(peer: DeniedPeer) -> DeniedSource {
    DeniedSource {
        username: peer.username,
        filename: peer.filename,
        scope: peer.scope,
    }
}

pub fn entry_to_ledger(entry: &LibraryActionEntry) -> LedgerEntry {
    let match_key = if dotnet::is_blank(&entry.artist) || dotnet::is_blank(&entry.title) {
        String::new()
    } else {
        SongIdentity::match_key(&entry.artist, &entry.title)
    };
    LedgerEntry {
        id: entry
            .action_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .map(|id| ActionKey::new(id.to_string()))
            .unwrap_or_default(),
        key: entry.key.clone(),
        action: action_to_kind(entry.action),
        navidrome_id: entry.navidrome_id.clone(),
        username: entry.username.clone(),
        asker: entry.asker.clone(),
        by_person: entry.by_person,
        title: entry.title.clone(),
        artist: entry.artist.clone(),
        album: entry.album.clone(),
        match_key,
        source_path: entry.source_path.clone(),
        quarantine_path: entry.quarantine_path.clone(),
        resolution: entry.resolution.map(path_source_to_resolution),
        state: entry.state.to_entry_state(),
        detail: entry.detail.clone(),
        dry_run: entry.dry_run,
        at_ms: utc_to_ledger_time(entry.at_utc),
        history_kept: entry.history_kept,
        revealed_path: entry.revealed_path.clone(),
        copy: entry.copy,
        download_allowed: entry.download_allowed,
        denied_source: entry.denied_source.as_ref().map(denied_to_peer),
        promised: entry.promised,
        refused: entry.refused,
        waiting_for_folder: entry.waiting_for_folder.map(target_to_root),
        anyway: entry.anyway.as_ref().map(anyway_to_spec),
        only_source: entry.only_source.map(source_to_choice),
        picked: entry.picked,
        picked_id: entry.picked_id.clone(),
        queued: entry.queued.as_ref().map(|q| QueuedDownload {
            provider: q.provider.clone(),
            id: q.id.clone(),
        }),
    }
}

pub fn ledger_to_entry(entry: LedgerEntry) -> LibraryActionEntry {
    LibraryActionEntry {
        key: entry.key,
        action: kind_to_action(entry.action),
        navidrome_id: entry.navidrome_id,
        username: entry.username,
        title: entry.title,
        artist: entry.artist,
        album: entry.album,
        source_path: entry.source_path,
        quarantine_path: entry.quarantine_path,
        resolution: entry.resolution.map(resolution_to_path_source),
        state: StoredActionState::from_entry_state(entry.state),
        detail: entry.detail,
        dry_run: entry.dry_run,
        via: None,
        at_utc: ledger_time_to_utc(entry.at_ms),
        history_kept: entry.history_kept,
        revealed_path: entry.revealed_path,
        copy: entry.copy,
        download_allowed: entry.download_allowed,
        denied_source: entry.denied_source.map(peer_to_denied),
        action_id: (!entry.id.is_empty()).then_some(entry.id.0),
        asker: entry.asker,
        by_person: entry.by_person,
        promised: entry.promised,
        refused: entry.refused,
        waiting_for_folder: entry.waiting_for_folder.map(root_to_target),
        anyway: entry.anyway.map(spec_to_anyway),
        only_source: entry.only_source.map(choice_to_source),
        picked: entry.picked,
        picked_id: entry.picked_id,
        queued: entry.queued.map(|q| QueuedActionDownload {
            provider: q.provider,
            id: q.id,
        }),
        fix_id: None,
    }
}

#[derive(Default)]
struct FixIdMap {
    by_action_id: HashMap<String, String>,
    by_key: HashMap<String, String>,
    via_by_action_id: HashMap<String, Via>,
    via_by_key: HashMap<String, Via>,
}

impl FixIdMap {
    fn keeps(entry: &LibraryActionEntry) -> bool {
        entry.fix_id.is_some() || entry.via.is_some()
    }

    fn record_entry(&mut self, entry: &LibraryActionEntry) {
        if let Some(via) = entry.via {
            if let Some(id) = entry.action_id.as_deref().filter(|id| !id.is_empty()) {
                self.via_by_action_id.insert(id.to_string(), via);
            }
            if !entry.key.is_empty() {
                self.via_by_key.insert(entry.key.clone(), via);
            }
        }
        let Some(fix_id) = entry.fix_id.as_deref().filter(|id| !id.is_empty()) else {
            return;
        };
        self.insert(Some(entry.key.as_str()), entry.action_id.as_deref(), fix_id);
    }

    fn insert(&mut self, key: Option<&str>, action_id: Option<&str>, fix_id: &str) {
        if fix_id.is_empty() {
            return;
        }
        if let Some(id) = action_id.filter(|id| !id.is_empty()) {
            self.by_action_id.insert(id.to_string(), fix_id.to_string());
        }
        if let Some(k) = key.filter(|k| !k.is_empty()) {
            self.by_key.insert(k.to_string(), fix_id.to_string());
        }
    }

    fn attach(&self, entry: &mut LibraryActionEntry) {
        if entry.via.is_none() {
            entry.via = entry
                .action_id
                .as_deref()
                .filter(|id| !id.is_empty())
                .and_then(|id| self.via_by_action_id.get(id).copied())
                .or_else(|| self.via_by_key.get(&entry.key).copied());
        }
        if entry.fix_id.is_some() {
            return;
        }
        entry.fix_id = entry
            .action_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .and_then(|id| self.by_action_id.get(id).cloned())
            .or_else(|| {
                (!entry.key.is_empty())
                    .then(|| self.by_key.get(&entry.key).cloned())
                    .flatten()
            });
    }
}

/// Builds the open-action deduplication key for a journal entry.
pub fn open_key_of(entry: &LibraryActionEntry) -> OpenKey {
    let picked_id = entry
        .picked_id
        .clone()
        .or_else(|| (entry.picked || entry.key.ends_with(PICK_SUFFIX)).then(|| PICK_SUFFIX.to_string()));
    OpenKey {
        action: action_to_kind(entry.action),
        navidrome_id: entry.navidrome_id.clone(),
        picked_id,
        anyway: entry.anyway.as_ref().map(anyway_to_spec),
        only_source: entry.only_source.map(source_to_choice),
    }
}

// ---- Flusher coordination state ------------------------------------------------------------

struct FlushControlState {
    generation: u64,
    last_ok: bool,
    exited: bool,
    #[cfg(test)]
    watchdog_fired: bool,
}

struct FlushControl {
    state: StdMutex<FlushControlState>,
    cv: Condvar,
}

impl FlushControl {
    fn new() -> Self {
        Self {
            state: StdMutex::new(FlushControlState {
                generation: 0,
                last_ok: true,
                exited: false,
                #[cfg(test)]
                watchdog_fired: false,
            }),
            cv: Condvar::new(),
        }
    }

    fn lock_recover(&self) -> std::sync::MutexGuard<'_, FlushControlState> {
        match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                self.state.clear_poison();
                poisoned.into_inner()
            }
        }
    }

    fn generation(&self) -> u64 {
        self.lock_recover().generation
    }

    fn record_attempt(&self, ok: bool) {
        let mut guard = self.lock_recover();
        guard.generation = guard.generation.saturating_add(1);
        guard.last_ok = ok;
        self.cv.notify_all();
    }

    fn mark_exited(&self) {
        let mut guard = self.lock_recover();
        guard.exited = true;
        self.cv.notify_all();
    }

    #[cfg(test)]
    fn mark_watchdog_fired(&self) {
        let mut guard = self.lock_recover();
        guard.watchdog_fired = true;
        self.cv.notify_all();
    }

    #[cfg(test)]
    fn wait_exited_or_watchdog(&self) -> bool {
        let mut guard = self.lock_recover();
        while !guard.exited && !guard.watchdog_fired {
            guard = match self.cv.wait(guard) {
                Ok(g) => g,
                Err(poisoned) => {
                    self.state.clear_poison();
                    poisoned.into_inner()
                }
            };
        }
        guard.exited
    }

    fn wait_exited(&self, within: Duration) -> bool {
        let deadline = Instant::now() + within;
        let mut guard = self.lock_recover();
        while !guard.exited {
            let now = Instant::now();
            let Some(remaining) = deadline.checked_duration_since(now) else {
                break;
            };
            guard = match self.cv.wait_timeout(guard, remaining) {
                Ok((g, result)) => {
                    if result.timed_out() {
                        return g.exited;
                    }
                    g
                }
                Err(poisoned) => {
                    self.state.clear_poison();
                    let (g, result) = poisoned.into_inner();
                    if result.timed_out() {
                        return g.exited;
                    }
                    g
                }
            };
        }
        guard.exited
    }

    fn wait_attempt_after(
        &self,
        before_gen: u64,
        saved_rx: &RootSignal<Saved>,
        target_seq: u64,
        needs_rewrite: &AtomicBool,
        within: Duration,
    ) -> bool {
        let deadline = Instant::now() + within;
        let mut guard = self.lock_recover();
        loop {
            let clean = saved_rx.current().through >= target_seq && !needs_rewrite.load(Ordering::Acquire);
            if clean {
                return true;
            }
            if guard.generation > before_gen && !guard.last_ok {
                return false;
            }
            if guard.exited {
                return false;
            }
            let now = Instant::now();
            let Some(remaining) = deadline.checked_duration_since(now) else {
                return false;
            };
            guard = match self.cv.wait_timeout(guard, remaining) {
                Ok((g, result)) => {
                    if result.timed_out() {
                        return saved_rx.current().through >= target_seq
                            && !needs_rewrite.load(Ordering::Acquire);
                    }
                    g
                }
                Err(poisoned) => {
                    self.state.clear_poison();
                    let (g, result) = poisoned.into_inner();
                    if result.timed_out() {
                        return saved_rx.current().through >= target_seq
                            && !needs_rewrite.load(Ordering::Acquire);
                    }
                    g
                }
            };
        }
    }
}

struct FlusherContext {
    path: PathBuf,
    answers_path: Option<PathBuf>,
    ledger: LedgerHandle,
    saved_tx: Arc<RootSend<Saved>>,
    want_rx: ThreadWait<u64>,
    tick: Duration,
    needs_rewrite: Arc<AtomicBool>,
    flush_wake: Arc<AtomicU64>,
    shutdown_requested: Arc<AtomicBool>,
    flush_lock: Arc<StdMutex<()>>,
    control: Arc<FlushControl>,
    fix_ids: Arc<Mutex<FixIdMap>>,
    #[cfg(test)]
    seam: Option<Arc<FlusherSaveSeam>>,
}

fn lock_std_recover<T>(mutex: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => {
            mutex.clear_poison();
            poisoned.into_inner()
        }
    }
}

fn flusher_loop(ctx: FlusherContext) {
    set_thread_name(FLUSHER_THREAD_NAME);
    mark_thread(FLUSHER_THREAD_NAME, QuietLevel::Guarded);
    #[cfg(test)]
    if let Some(seam) = &ctx.seam {
        seam.record_started(
            std::thread::current().name().unwrap_or("").to_string(),
            octo_gate_ticket::quiet::quiet_level(),
        );
    }

    let mut seen_wake = 0u64;

    if ctx.needs_rewrite.load(Ordering::Acquire) {
        seen_wake = ctx.flush_wake.load(Ordering::Acquire);
        flusher_turn(&ctx);
    }

    loop {
        if ctx.want_rx.is_closed() {
            if ctx.shutdown_requested.load(Ordering::Acquire)
                && (ctx.ledger.seq() > ctx.saved_tx.current().through
                    || ctx.needs_rewrite.load(Ordering::Acquire))
            {
                flusher_turn(&ctx);
            }
            break;
        }

        let current_before = ctx.ledger.seq();
        let saved_before = ctx.saved_tx.current();
        let answered = saved_before.max_answered();
        let dirty_before_wait =
            current_before > saved_before.through || ctx.needs_rewrite.load(Ordering::Acquire);
        let (wanted, forced) = wait_for_want_or_tick(&ctx, answered, seen_wake, dirty_before_wait);
        let closed_now = ctx.want_rx.is_closed();

        let current_seq = ctx.ledger.seq();
        let saved_now = ctx.saved_tx.current();
        let dirty = current_seq > saved_now.through || ctx.needs_rewrite.load(Ordering::Acquire);

        if closed_now {
            if ctx.shutdown_requested.load(Ordering::Acquire) && dirty {
                flusher_turn(&ctx);
            }
            break;
        }

        if wanted > answered || forced || dirty {
            seen_wake = ctx.flush_wake.load(Ordering::Acquire);
            flusher_turn(&ctx);
        }
    }

    ctx.control.mark_exited();
}

#[cfg(not(test))]
fn wait_for_want_or_tick(
    ctx: &FlusherContext,
    answered: u64,
    seen_wake: u64,
    dirty_before_wait: bool,
) -> (u64, bool) {
    if !dirty_before_wait {
        let wanted = ctx.want_rx.wait_above(answered, ctx.tick);
        let forced = ctx.flush_wake.load(Ordering::Acquire) > seen_wake;
        return (wanted, forced);
    }
    let deadline = Instant::now() + ctx.tick;
    loop {
        if ctx.flush_wake.load(Ordering::Acquire) > seen_wake {
            return (ctx.want_rx.current(), true);
        }
        let now = Instant::now();
        let Some(remaining) = deadline.checked_duration_since(now) else {
            return (ctx.want_rx.current(), false);
        };
        let slice = remaining.min(Duration::from_millis(10));
        let value = ctx.want_rx.wait_above(answered, slice);
        let forced = ctx.flush_wake.load(Ordering::Acquire) > seen_wake;
        if value > answered || ctx.want_rx.is_closed() || forced {
            return (value, forced);
        }
    }
}

#[cfg(test)]
fn wait_for_want_or_tick(
    ctx: &FlusherContext,
    answered: u64,
    seen_wake: u64,
    dirty_before_wait: bool,
) -> (u64, bool) {
    if let Some(seam) = &ctx.seam {
        seam.record_parked();
        if seam.is_manual_tick() {
            loop {
                if seam.take_tick() {
                    return (ctx.want_rx.current(), false);
                }
                if ctx.flush_wake.load(Ordering::Acquire) > seen_wake {
                    return (ctx.want_rx.current(), true);
                }
                let value = ctx.want_rx.wait_above(answered, Duration::from_millis(5));
                let forced = ctx.flush_wake.load(Ordering::Acquire) > seen_wake;
                if value > answered || ctx.want_rx.is_closed() || seam.take_tick() || forced {
                    return (value, forced);
                }
            }
        }
    }
    let _ = dirty_before_wait;
    let deadline = Instant::now() + ctx.tick;
    loop {
        if ctx.flush_wake.load(Ordering::Acquire) > seen_wake {
            return (ctx.want_rx.current(), true);
        }
        let now = Instant::now();
        let Some(remaining) = deadline.checked_duration_since(now) else {
            return (ctx.want_rx.current(), false);
        };
        let slice = remaining.min(Duration::from_millis(5));
        let value = ctx.want_rx.wait_above(answered, slice);
        let forced = ctx.flush_wake.load(Ordering::Acquire) > seen_wake;
        if value > answered || ctx.want_rx.is_closed() || forced {
            return (value, forced);
        }
    }
}

fn flusher_turn(ctx: &FlusherContext) {
    let result = catch_unwind(AssertUnwindSafe(|| flusher_turn_inner(ctx)));
    if let Err(payload) = result {
        let msg = payload
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("unknown panic");
        warn!("library action journal flusher turn panicked: {msg}");
        #[cfg(test)]
        if let Some(seam) = &ctx.seam {
            seam.record_panic();
        }
        let seq = ctx.ledger.seq().max(ctx.want_rx.current());
        ctx.saved_tx.send_modify(|s| {
            if seq > s.failed_through {
                s.failed_through = seq;
            }
        });
        ctx.control.record_attempt(false);
    }
}

fn serialize_snapshot(snap: &Snapshot, fix_ids: &Mutex<FixIdMap>) -> (String, String) {
    let mut entries: Vec<LibraryActionEntry> = snap.entries.iter().cloned().map(ledger_to_entry).collect();
    {
        let map = fix_ids.lock();
        for entry in &mut entries {
            map.attach(entry);
        }
    }
    let (answers, shared): (Vec<_>, Vec<_>) =
        entries.iter().partition(|entry| entry.action.leaves_the_audio());
    (
        octo_core::json::to_string(&shared),
        octo_core::json::to_string(&answers),
    )
}

fn flusher_turn_inner(ctx: &FlusherContext) {
    const MAX_REFUSAL_RETRIES: usize = 4;
    let _flushing = lock_std_recover(&ctx.flush_lock);

    for attempt in 0..=MAX_REFUSAL_RETRIES {
        let snap = ctx.ledger.snapshot();
        #[cfg(test)]
        if let Some(seam) = &ctx.seam {
            seam.maybe_panic_serialize();
        }
        let (shared, answers) = serialize_snapshot(&snap, &ctx.fix_ids);

        let landed = write_snapshot(ctx, &snap, &shared, &answers);
        match landed {
            Ok(Landed::Renamed) => {
                #[cfg(test)]
                if let Some(seam) = &ctx.seam {
                    seam.on_publish(snap.seq);
                }
                ctx.ledger.saved_through(snap.seq);
                ctx.needs_rewrite.store(false, Ordering::Release);
                ctx.saved_tx.send_modify(|s| {
                    if snap.seq > s.through {
                        s.through = snap.seq;
                    }
                });
                ctx.control.record_attempt(true);
                return;
            }
            Ok(Landed::Refused) => {
                if attempt == MAX_REFUSAL_RETRIES {
                    ctx.saved_tx.send_modify(|s| {
                        if snap.seq > s.failed_through {
                            s.failed_through = snap.seq;
                        }
                    });
                    ctx.control.record_attempt(false);
                    return;
                }
                // A promise in this snapshot was refused while writing the temp copy. Take a fresh
                // snapshot carrying the refusal and save it once without spinning.
                continue;
            }
            Err(err) => {
                warn!("library action journal could not be written: {}", err.error);
                if err.rename_reached {
                    ctx.saved_tx.send_modify(|s| {
                        if snap.seq > s.maybe_through {
                            s.maybe_through = snap.seq;
                        }
                    });
                } else {
                    ctx.saved_tx.send_modify(|s| {
                        if snap.seq > s.failed_through {
                            s.failed_through = snap.seq;
                        }
                    });
                }
                ctx.control.record_attempt(false);
                return;
            }
        }
    }
}

#[cfg(not(test))]
fn write_snapshot(
    ctx: &FlusherContext,
    snap: &Snapshot,
    shared: &str,
    answers: &str,
) -> Result<Landed, LicensedSaveError> {
    let license = || ctx.ledger.license(snap);
    match &ctx.answers_path {
        Some(answers_path) => {
            state_file::save_atomic_licensed_pair((answers_path, answers), (&ctx.path, shared), license)
        }
        None => state_file::save_atomic_licensed(&ctx.path, shared, license),
    }
}

#[cfg(test)]
fn write_snapshot(
    ctx: &FlusherContext,
    snap: &Snapshot,
    shared: &str,
    answers: &str,
) -> Result<Landed, LicensedSaveError> {
    let Some(seam) = &ctx.seam else {
        let license = || ctx.ledger.license(snap);
        return match &ctx.answers_path {
            Some(answers_path) => {
                state_file::save_atomic_licensed_pair((answers_path, answers), (&ctx.path, shared), license)
            }
            None => state_file::save_atomic_licensed(&ctx.path, shared, license),
        };
    };

    let _guard = seam.enter_save(std::thread::current().name().unwrap_or("").to_string(), snap.seq);
    let mut before_license = || seam.on_write(snap.seq);
    let mut before_rename = || seam.on_rename(snap.seq);
    let license = || {
        let granted = ctx.ledger.license(snap);
        seam.record_license(snap.seq, granted);
        granted
    };
    state_file::save_atomic_licensed_pair_hooked(
        ctx.answers_path.as_deref().map(|p| (p, answers)),
        (&ctx.path, shared),
        license,
        state_file::LicensedSaveHooks {
            before_license: Some(&mut before_license),
            before_rename: Some(&mut before_rename),
        },
    )
}

/// Write-ahead ledger for library actions.
///
/// In-memory state lives inside `octo-action-driver`'s [`LedgerHandle`]; disk persistence runs
/// exclusively on the dedicated `octo-journal-flusher` OS thread started by [`Self::with_path`].
pub struct LibraryActionJournal {
    path: Option<PathBuf>,
    /// Where Wrong lyrics and Wrong cover answers are kept, beside `path`. They stay out of the
    /// shared file because a reader that knows fewer actions refuses the whole list over one
    /// number it does not know.
    #[allow(dead_code)]
    answers_path: Option<PathBuf>,
    ledger: LedgerHandle,
    saved_tx: Arc<RootSend<Saved>>,
    saved_rx: RootSignal<Saved>,
    save_link: SaveLink,
    want_tx: Option<WantSend>,
    reconciled_tx: RootSend<bool>,
    reconcile_lock: Mutex<()>,
    needs_rewrite: Arc<AtomicBool>,
    flush_wake: Arc<AtomicU64>,
    shutdown_requested: Arc<AtomicBool>,
    control: Arc<FlushControl>,
    flusher_join: StdMutex<Option<JoinHandle<()>>>,
    watchdog: Duration,
    fix_ids: Arc<Mutex<FixIdMap>>,
    #[cfg(test)]
    seam: Option<Arc<FlusherSaveSeam>>,
}

impl Default for LibraryActionJournal {
    fn default() -> Self {
        Self::new()
    }
}

impl LibraryActionJournal {
    const ANSWERS_FILE: &'static str = "library-answer-journal.json";

    /// A journal in memory only (`new LibraryActionJournal()`).
    pub fn new() -> Self {
        Self::with_path(None)
    }

    /// A journal kept in `path`, loaded now, using default `GateSettings` timings.
    /// `None`, or a blank path, keeps it in memory with immediate pathless acknowledgement.
    pub fn with_path(path: Option<PathBuf>) -> Self {
        let defaults = GateSettings::default();
        Self::with_path_and_times(path, defaults.journal_tick(), defaults.config_watchdog())
    }

    /// A journal kept in `path`, reading `JournalTickMs` and `ConfigWatchdogMs` from `settings`.
    pub fn with_path_and_settings(path: Option<PathBuf>, settings: &GateSettings) -> Self {
        Self::with_path_and_times(path, settings.journal_tick(), settings.config_watchdog())
    }

    /// A journal kept in `path` with explicit flusher `tick` and shutdown `watchdog` durations.
    pub fn with_path_and_times(path: Option<PathBuf>, tick: Duration, watchdog: Duration) -> Self {
        Self::build(
            path,
            tick,
            watchdog,
            #[cfg(test)]
            None,
        )
    }

    #[cfg(test)]
    pub fn with_path_and_seam(
        path: Option<PathBuf>,
        tick: Duration,
        watchdog: Duration,
        seam: Arc<FlusherSaveSeam>,
    ) -> Self {
        Self::build(path, tick, watchdog, Some(seam))
    }

    fn build(
        path: Option<PathBuf>,
        tick: Duration,
        watchdog: Duration,
        #[cfg(test)] seam: Option<Arc<FlusherSaveSeam>>,
    ) -> Self {
        let path = path.filter(|p| !dotnet::is_blank(&p.to_string_lossy()));
        let answers_path = path.as_ref().map(|p| p.with_file_name(Self::ANSWERS_FILE));
        let ledger = LedgerHandle::new();
        let (saved_tx, saved_rx) = root_channel(Saved::default());
        let saved_tx = Arc::new(saved_tx);
        let needs_rewrite = Arc::new(AtomicBool::new(false));
        let flush_wake = Arc::new(AtomicU64::new(0));
        let shutdown_requested = Arc::new(AtomicBool::new(false));
        let control = Arc::new(FlushControl::new());
        let fix_ids = Arc::new(Mutex::new(FixIdMap::default()));

        if let Some(shared_path) = path.as_deref() {
            let mut loaded = read_entries_from(shared_path, answers_path.as_deref(), &needs_rewrite);
            let mut merged_answers = false;
            if let Some(ans_path) = answers_path.as_deref().filter(|p| p.is_file()) {
                let extra = read_entries_from(ans_path, answers_path.as_deref(), &needs_rewrite);
                if !extra.is_empty() {
                    loaded.extend(extra);
                    merged_answers = true;
                }
            }
            if merged_answers {
                loaded.sort_by_key(|entry| entry.at_utc);
            }
            {
                let mut map = fix_ids.lock();
                for entry in &loaded {
                    map.record_entry(entry);
                }
            }
            let converted: Vec<LedgerEntry> = loaded.iter().map(entry_to_ledger).collect();
            let count = converted.len();
            ledger.load_entries(converted);
            if count > 0 {
                info!("library action journal restored {count} entries");
            }
        }

        let (save_link, want_tx, flusher_join) = if let Some(shared_path) = path.clone() {
            let (want_tx, want_rx) = want_channel();
            let ctx = FlusherContext {
                path: shared_path,
                answers_path: answers_path.clone(),
                ledger: ledger.clone(),
                saved_tx: Arc::clone(&saved_tx),
                want_rx,
                tick,
                needs_rewrite: Arc::clone(&needs_rewrite),
                flush_wake: Arc::clone(&flush_wake),
                shutdown_requested: Arc::clone(&shutdown_requested),
                flush_lock: Arc::new(StdMutex::new(())),
                control: Arc::clone(&control),
                fix_ids: Arc::clone(&fix_ids),
                #[cfg(test)]
                seam: seam.clone(),
            };
            let handle = match std::thread::Builder::new()
                .name(FLUSHER_THREAD_NAME.to_string())
                .spawn(move || flusher_loop(ctx))
            {
                Ok(handle) => Some(handle),
                Err(e) => {
                    warn!("library action journal flusher thread could not start: {e}");
                    control.mark_exited();
                    None
                }
            };
            (SaveLink::Flusher(want_tx.clone()), Some(want_tx), handle)
        } else {
            (SaveLink::Pathless(Arc::clone(&saved_tx)), None, None)
        };

        LibraryActionJournal {
            path,
            answers_path,
            ledger,
            saved_tx,
            saved_rx,
            save_link,
            want_tx,
            reconciled_tx: RootSend::new(false),
            reconcile_lock: Mutex::new(()),
            needs_rewrite,
            flush_wake,
            shutdown_requested,
            control,
            flusher_join: StdMutex::new(flusher_join),
            watchdog,
            fix_ids,
            #[cfg(test)]
            seam,
        }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Returns a cloned handle to the underlying `octo-action-driver` ledger.
    pub fn ledger(&self) -> LedgerHandle {
        self.ledger.clone()
    }

    /// Returns a signal reporting persistence watermarks (`through`, `maybe_through`,
    /// `failed_through`).
    pub fn saved(&self) -> RootSignal<Saved> {
        self.saved_tx.subscribe()
    }

    /// Returns the `SaveLink` used by drivers to request persistence.
    pub fn save_link(&self) -> SaveLink {
        self.save_link.clone()
    }

    /// Requests persistence through at least `seq` (or acknowledges at once on a pathless
    /// journal). Takes no file lock and performs no I/O.
    pub fn want_saved(&self, seq: u64) {
        self.save_link.want(seq);
    }

    /// Signal that turns `true` once the executor's startup adoption and start task have finished.
    pub fn reconciled(&self) -> RootSignal<bool> {
        self.reconciled_tx.subscribe()
    }

    /// Publishes `reconciled = true` for keep-marks and the playlist worker.
    pub fn mark_reconciled(&self) {
        self.reconciled_tx.send(true);
    }

    /// Atomically opens a new action entry and open-action row, or joins an already open row.
    pub fn open(&self, key: OpenKey, entry: LibraryActionEntry, row: OpenRow) -> OpenResult {
        if FixIdMap::keeps(&entry) {
            self.fix_ids.lock().record_entry(&entry);
        }
        self.ledger.open(key, entry_to_ledger(&entry), row)
    }

    pub fn set_fix_id(&self, key: &str, action_id: Option<&str>, fix_id: &str) {
        if fix_id.is_empty() {
            return;
        }
        self.fix_ids.lock().insert(Some(key), action_id, fix_id);
        self.needs_rewrite.store(true, Ordering::Release);
        self.flush_wake.fetch_add(1, Ordering::AcqRel);
    }

    pub fn hydrate_fix_id(&self, entry: &mut LibraryActionEntry) {
        self.fix_ids.lock().attach(entry);
    }

    pub fn fix_id_for(&self, key: &str, action_id: Option<&str>) -> Option<String> {
        let map = self.fix_ids.lock();
        action_id
            .filter(|id| !id.is_empty())
            .and_then(|id| map.by_action_id.get(id).cloned())
            .or_else(|| (!key.is_empty()).then(|| map.by_key.get(key).cloned()).flatten())
    }

    /// Applies one closed [`Edit`] to the ledger under one short mutex hold.
    pub fn apply(&self, edit: Edit) -> ApplyOutcome {
        self.ledger.apply(edit)
    }

    /// Answers one closed [`Query`] from the ledger under one short mutex hold.
    pub fn query(&self, query: Query) -> Answer {
        self.ledger.query(query)
    }

    /// Copies the ledger's current ordered entries and sequence number.
    pub fn snapshot(&self) -> Snapshot {
        self.ledger.snapshot()
    }

    /// Atomically reserves every key in `keys`, returning a [`BusyGuard`] only when none are held.
    pub fn take(&self, keys: &[BusyKey]) -> Option<BusyGuard> {
        self.ledger.take(keys)
    }

    /// Attaches an open-action row and minted `id` to an already-loaded entry at startup adoption.
    pub fn adopt_entry(&self, target: EntryTarget, id: ActionKey, open_key: OpenKey, row: OpenRow) -> bool {
        self.ledger.adopt_entry(target, id, open_key, row)
    }

    /// Reports whether in-memory edits exist beyond the last successfully saved sequence.
    pub fn is_dirty(&self) -> bool {
        self.path.is_some()
            && (self.ledger.seq() > self.saved_rx.current().through
                || self.needs_rewrite.load(Ordering::Acquire))
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn mark_needs_rewrite(&self) {
        self.needs_rewrite.store(true, Ordering::Release);
    }

    /// Identity of an action.
    ///
    /// Fingerprinted on the file's size and modified time rather than the id alone, because
    /// after a Better quality upgrade the SAME Navidrome id points at a NEW file and the user
    /// is entitled to ask for a better copy of that one too.
    pub fn make_key(action: LibraryAction, navidrome_id: &str, fingerprint: &str) -> String {
        format!("{}|{navidrome_id}|{fingerprint}", action_name(action))
    }

    /// `{size}:{last write time in ticks}`.
    pub fn fingerprint(size_bytes: i64, last_write_ticks: i64) -> String {
        format!("{size_bytes}:{last_write_ticks}")
    }

    /// True when this exact action on this exact file content already reached a terminal state.
    pub fn already_applied(&self, action: LibraryAction, navidrome_id: &str, fingerprint: &str) -> bool {
        let key = Self::make_key(action, navidrome_id, fingerprint);
        matches!(
            self.ledger.query(Query::AlreadyApplied { key }),
            Answer::Bool(true)
        )
    }

    /// Follow a folder the library tidy moved: an action's source and revealed paths name
    /// where the file is now. Answers how many entries followed.
    pub fn move_paths(&self, from: &str, to: &str) -> usize {
        self.move_paths_batch(&[(from.to_string(), to.to_string())])
    }

    /// [`Self::move_paths`] for each `(from, to)` in order, so `a` to `b` then `b` to `c` ends at
    /// `c`. Answers how many entries followed, each move counted on its own.
    pub fn move_paths_batch(&self, moves: &[(String, String)]) -> usize {
        let moves = moves
            .iter()
            .map(|(from, to)| PathMove {
                from: from.clone(),
                to: to.clone(),
            })
            .collect();
        self.ledger.apply(Edit::MovePaths { moves }).changed
    }

    pub fn record(&self, entry: LibraryActionEntry) {
        if FixIdMap::keeps(&entry) {
            self.fix_ids.lock().record_entry(&entry);
        }
        self.ledger.apply(Edit::Record {
            entry: entry_to_ledger(&entry),
        });
    }

    /// Moves an entry to `state`. Each `None` keeps what the entry had; the time is now.
    pub fn complete(
        &self,
        key: &str,
        state: StoredActionState,
        detail: Option<&str>,
        quarantine_path: Option<&str>,
        history_kept: Option<bool>,
        revealed_path: Option<&str>,
    ) {
        self.ledger.apply(Edit::Complete {
            target: EntryTarget::Key(key.to_string()),
            state: state.to_entry_state(),
            detail: detail.map(str::to_string),
            quarantine_path: quarantine_path.map(str::to_string),
            history_kept,
            revealed_path: revealed_path.map(str::to_string),
            at_ms: Some(utc_to_ledger_time(Utc::now())),
            close_row: None,
        });
    }

    /// Notes the Soulseek file the action at `key` denied, leaving everything else as it is.
    pub fn set_denied_source(&self, key: &str, denied: DeniedSource) {
        self.ledger.apply(Edit::SetDenied {
            target: EntryTarget::Key(key.to_string()),
            denied: denied_to_peer(&denied),
        });
    }

    /// Whether the song `navidrome_id` carries the "wrong version asked" mark.
    pub fn wrong_version_asked(&self, navidrome_id: &str, asked: &str) -> bool {
        matches!(
            self.ledger.query(Query::WrongVersionAsked {
                navidrome_id: navidrome_id.to_string(),
                asked: asked.to_string(),
            }),
            Answer::Bool(true)
        )
    }

    /// Has the user said they do not want this track back?
    pub fn is_never_requested(&self, artist: Option<&str>, title: Option<&str>) -> bool {
        let (Some(artist), Some(title)) = (artist, title) else {
            return false;
        };
        if dotnet::is_blank(artist) || dotnet::is_blank(title) {
            return false;
        }
        let match_key = SongIdentity::match_key(artist, title);
        matches!(
            self.ledger.query(Query::NeverRequested { match_key }),
            Answer::Bool(true)
        )
    }

    /// The dashboard's Allow downloading again: lifts every removal of the song this entry
    /// removed. Answers how many were; 0 when the entry blocks nothing.
    pub fn allow_downloads(&self, key: &str) -> usize {
        self.ledger
            .apply(Edit::AllowDownloads { key: key.to_string() })
            .changed
    }

    /// A heart on a song a Delete keeps from downloading: lifts every removal of it.
    pub fn allow_song(&self, artist: &str, title: &str) -> usize {
        if dotnet::is_blank(artist) || dotnet::is_blank(title) {
            return 0;
        }
        let match_key = SongIdentity::match_key(artist, title);
        self.ledger.apply(Edit::AllowSong { match_key }).changed
    }

    pub fn pending(&self) -> Vec<LibraryActionEntry> {
        match self.ledger.query(Query::Pending) {
            Answer::Entries(entries) => {
                let mut out: Vec<LibraryActionEntry> = entries.into_iter().map(ledger_to_entry).collect();
                let map = self.fix_ids.lock();
                for entry in &mut out {
                    map.attach(entry);
                }
                out
            }
            _ => Vec::new(),
        }
    }

    /// Newest first, at most `limit`.
    pub fn recent(&self, limit: usize) -> Vec<LibraryActionEntry> {
        match self.ledger.query(Query::Recent { limit }) {
            Answer::Entries(entries) => {
                let mut out: Vec<LibraryActionEntry> = entries.into_iter().map(ledger_to_entry).collect();
                let map = self.fix_ids.lock();
                for entry in &mut out {
                    map.attach(entry);
                }
                out
            }
            _ => Vec::new(),
        }
    }

    /// Decide what a Pending entry actually means, by looking at the filesystem rather than
    /// guessing. A half-written action must never re-delete and never re-download.
    pub fn reconcile(&self, restore_original: Option<&dyn Fn(&str) -> bool>) -> usize {
        let _reconciling = self.reconcile_lock.lock();
        let mut reconciled = 0;
        for entry in self
            .pending()
            .into_iter()
            .filter(|entry| !entry.key.contains(KEEP_MARKS_MARK))
        {
            self.settle(&entry, restore_original);
            reconciled += 1;
        }

        if reconciled > 0 {
            self.flush();
            info!("Library actions reconciled {reconciled} interrupted entr(ies)");
        }
        reconciled
    }

    /// [`Self::reconcile`]'s rules over just the Pending entries `keys` names, with nothing put
    /// back, skipping any entry currently held in the open-action index.
    pub fn reconcile_named(&self, keys: &[String]) -> usize {
        let _reconciling = self.reconcile_lock.lock();
        let named: HashSet<&str> = keys.iter().map(String::as_str).collect();
        let mut settled = 0;
        for entry in self
            .pending()
            .into_iter()
            .filter(|entry| named.contains(entry.key.as_str()))
        {
            if self.is_open_entry(&entry) {
                continue;
            }
            self.settle(&entry, None);
            settled += 1;
        }

        if settled > 0 {
            self.flush();
            info!("Library actions settled {settled} entr(ies) a stopped duplicate fix left");
        }
        settled
    }

    fn is_open_entry(&self, entry: &LibraryActionEntry) -> bool {
        let key = open_key_of(entry);
        matches!(
            self.ledger.query(Query::Open { key }),
            Answer::Open(Some(row)) if entry.action_id.as_deref().is_none_or(|id| row.id.as_str() == id)
        )
    }

    /// One Pending entry, moved to the state its files say it reached.
    fn settle(&self, entry: &LibraryActionEntry, restore_original: Option<&dyn Fn(&str) -> bool>) {
        let quarantine = entry
            .quarantine_path
            .as_deref()
            .filter(|recorded| !recorded.is_empty() && file_exists(recorded));
        let source_present = entry
            .source_path
            .as_deref()
            .is_some_and(|source| !source.is_empty() && file_exists(source));
        let (state, detail) = Self::resolve(entry, quarantine, source_present, restore_original);
        self.complete(&entry.key, state, Some(&detail), None, None, None);
    }

    fn resolve(
        entry: &LibraryActionEntry,
        quarantine: Option<&str>,
        source_present: bool,
        restore_original: Option<&dyn Fn(&str) -> bool>,
    ) -> (StoredActionState, String) {
        if entry.action != LibraryAction::Delete
            && let Some(revealed) = entry.revealed_path.as_deref().filter(|r| !r.is_empty())
            && file_exists(revealed)
        {
            return (
                StoredActionState::Applied,
                match quarantine {
                    None => format!("Reconciled after a restart: the replacement is in place at {revealed}."),
                    Some(quarantine) => format!(
                        "Reconciled after a restart: the replacement is in place at {revealed} and the original is in quarantine at {quarantine}."
                    ),
                },
            );
        }

        let Some(quarantine) = quarantine else {
            return if source_present {
                (
                    StoredActionState::Failed,
                    "Octo stopped before this action was applied; nothing was changed.".to_string(),
                )
            } else {
                (
                    StoredActionState::Failed,
                    format!(
                        "Octo stopped partway through. The file is no longer at {}; check the quarantine folder.",
                        entry.source_path.as_deref().unwrap_or("")
                    ),
                )
            };
        };

        if entry.action == LibraryAction::Delete {
            return if source_present {
                (
                    StoredActionState::Failed,
                    format!(
                        "Octo stopped partway. The file is back at its path and a copy is in quarantine at {quarantine}."
                    ),
                )
            } else {
                (
                    StoredActionState::Applied,
                    "Reconciled after a restart.".to_string(),
                )
            };
        }

        if source_present {
            return (
                StoredActionState::Failed,
                format!(
                    "Octo stopped while replacing this track. A file is at the original path and the original is also in quarantine at {quarantine}; compare them before removing either."
                ),
            );
        }

        if restore_original.is_some_and(|restore| restore(quarantine)) {
            (
                StoredActionState::Failed,
                "Octo stopped while replacing this track. The original was put back.".to_string(),
            )
        } else {
            (
                StoredActionState::Failed,
                format!(
                    "Octo stopped while replacing this track. The original is in quarantine at {quarantine}."
                ),
            )
        }
    }

    /// Requests a save on the `octo-journal-flusher` thread and waits for that save attempt to
    /// finish (bounded by the configured watchdog). Never writes files on the caller's thread.
    ///
    /// Returns `true` for a pathless journal, when nothing is dirty, or when the save succeeded.
    pub fn flush(&self) -> bool {
        if self.path.is_none() {
            return true;
        }
        let target_seq = self.ledger.seq();
        let needs_rewrite = self.needs_rewrite.load(Ordering::Acquire);
        let saved = self.saved_rx.current();
        if !needs_rewrite && saved.through >= target_seq {
            return true;
        }
        let before_gen = self.control.generation();
        if target_seq > saved.max_answered() {
            self.want_saved(target_seq);
        }
        self.flush_wake.fetch_add(1, Ordering::AcqRel);
        self.control.wait_attempt_after(
            before_gen,
            &self.saved_rx,
            target_seq,
            &self.needs_rewrite,
            self.watchdog,
        )
    }

    /// Asks the `octo-journal-flusher` thread for a final save (if dirty) and joins it, bounded
    /// by `ConfigWatchdogMs`. If a save is still hung at the bound, logs one warning and leaves
    /// the thread behind. Idempotent, and a no-op on a pathless journal.
    pub fn shutdown(&self) {
        let handle = lock_std_recover(&self.flusher_join).take();
        let Some(handle) = handle else {
            return;
        };
        self.shutdown_requested.store(true, Ordering::Release);
        if let Some(want_tx) = &self.want_tx {
            let seq = self.ledger.seq();
            if seq > self.saved_rx.current().through {
                want_tx.raise(seq);
            }
            want_tx.close();
        }
        let exited = self.wait_for_flusher_exit();
        if exited {
            let _ = handle.join();
        } else {
            warn!(
                "library action journal flusher did not finish within {} ms; leaving it behind at shutdown",
                self.watchdog.as_millis()
            );
        }
    }

    #[cfg(not(test))]
    fn wait_for_flusher_exit(&self) -> bool {
        self.control.wait_exited(self.watchdog)
    }

    #[cfg(test)]
    fn wait_for_flusher_exit(&self) -> bool {
        let timer = self.seam.as_ref().and_then(|s| s.shutdown_timer());
        let Some(timer) = timer else {
            return self.control.wait_exited(self.watchdog);
        };
        let control = Arc::clone(&self.control);
        let bound = self.watchdog;
        let timer_for_thread = timer.clone();
        let _ = std::thread::Builder::new()
            .name("octo-journal-watchdog-test".to_string())
            .spawn(move || {
                timer_for_thread.arm_blocking("journal-shutdown", bound);
                control.mark_watchdog_fired();
            });
        let exited = self.control.wait_exited_or_watchdog();
        if exited {
            timer.fire_label("journal-shutdown");
        }
        exited
    }
}

fn read_entries_from(
    path: &Path,
    answers_path: Option<&Path>,
    needs_rewrite: &AtomicBool,
) -> Vec<LibraryActionEntry> {
    let attempt: anyhow::Result<Vec<LibraryActionEntry>> = (|| {
        let Some(text) = state_file::read_text(path)? else {
            return Ok(Vec::new());
        };
        let Some(loaded) = serde_json::from_str::<Option<Vec<LibraryActionEntry>>>(&text)? else {
            return Ok(Vec::new());
        };
        let mut kept = Vec::with_capacity(loaded.len());
        for entry in loaded {
            if entry.key.is_empty() && entry.action_id.as_deref().is_none_or(str::is_empty) {
                continue;
            }
            if entry.action.leaves_the_audio() && Some(path) != answers_path {
                needs_rewrite.store(true, Ordering::Release);
            }
            kept.push(entry);
        }
        Ok(kept)
    })();
    match attempt {
        Ok(entries) => entries,
        Err(e) => {
            warn!("library action journal could not be read: {e}");
            Vec::new()
        }
    }
}

fn file_exists(path: &str) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file())
}

// ---- Test seam for the flusher thread ------------------------------------------------------

#[cfg(test)]
#[derive(Default)]
struct SeamState {
    started_thread: Option<String>,
    started_quiet: Option<QuietLevel>,
    hold_write: bool,
    hold_rename: bool,
    hold_publish: bool,
    fail_before_rename: bool,
    fail_next_before_rename: bool,
    fail_at_rename: bool,
    fail_next_at_rename: bool,
    panic_next_serialize: bool,
    manual_tick: bool,
    tick_pending: bool,
    shutdown_timer: Option<octo_gate_ticket::TimerSeam>,
    write_entered: usize,
    rename_entered: usize,
    publish_entered: usize,
    parked_count: usize,
    save_count: usize,
    in_flight: usize,
    in_flight_max: usize,
    panic_count: usize,
    license_results: Vec<(u64, bool)>,
    thread_names: Vec<String>,
}

/// Deterministic test seam for `octo-journal-flusher` save stages, errors, ticks, and panics.
#[cfg(test)]
#[derive(Default)]
pub struct FlusherSaveSeam {
    state: StdMutex<SeamState>,
    cv: Condvar,
}

#[cfg(test)]
struct SaveInFlightGuard<'a> {
    seam: &'a FlusherSaveSeam,
}

#[cfg(test)]
impl Drop for SaveInFlightGuard<'_> {
    fn drop(&mut self) {
        let mut guard = self.seam.lock();
        guard.in_flight = guard.in_flight.saturating_sub(1);
        self.seam.cv.notify_all();
    }
}

#[cfg(test)]
impl FlusherSaveSeam {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, SeamState> {
        lock_std_recover(&self.state)
    }

    pub fn set_manual_tick(&self, enabled: bool) {
        let mut guard = self.lock();
        guard.manual_tick = enabled;
        self.cv.notify_all();
    }

    pub fn is_manual_tick(&self) -> bool {
        self.lock().manual_tick
    }

    pub fn fire_tick(&self) {
        let mut guard = self.lock();
        guard.tick_pending = true;
        self.cv.notify_all();
    }

    fn take_tick(&self) -> bool {
        let mut guard = self.lock();
        let was = guard.tick_pending;
        guard.tick_pending = false;
        was
    }

    pub fn set_shutdown_timer(&self, timer: octo_gate_ticket::TimerSeam) {
        self.lock().shutdown_timer = Some(timer);
    }

    fn shutdown_timer(&self) -> Option<octo_gate_ticket::TimerSeam> {
        self.lock().shutdown_timer.clone()
    }

    pub fn hold_write(&self, hold: bool) {
        let mut guard = self.lock();
        guard.hold_write = hold;
        self.cv.notify_all();
    }

    pub fn release_write(&self) {
        self.hold_write(false);
    }

    pub fn hold_rename(&self, hold: bool) {
        let mut guard = self.lock();
        guard.hold_rename = hold;
        self.cv.notify_all();
    }

    pub fn release_rename(&self) {
        self.hold_rename(false);
    }

    pub fn hold_publish(&self, hold: bool) {
        let mut guard = self.lock();
        guard.hold_publish = hold;
        self.cv.notify_all();
    }

    pub fn release_publish(&self) {
        self.hold_publish(false);
    }

    pub fn fail_before_rename(&self, fail: bool) {
        self.lock().fail_before_rename = fail;
    }

    pub fn fail_next_before_rename(&self) {
        self.lock().fail_next_before_rename = true;
    }

    pub fn fail_at_rename(&self, fail: bool) {
        self.lock().fail_at_rename = fail;
    }

    pub fn fail_next_at_rename(&self) {
        self.lock().fail_next_at_rename = true;
    }

    pub fn panic_next_serialize(&self) {
        self.lock().panic_next_serialize = true;
    }

    pub fn wait_write_entered(&self, count: usize) {
        self.wait_until(|s| s.write_entered >= count);
    }

    pub fn wait_rename_entered(&self, count: usize) {
        self.wait_until(|s| s.rename_entered >= count);
    }

    pub fn wait_publish_entered(&self, count: usize) {
        self.wait_until(|s| s.publish_entered >= count);
    }

    pub fn wait_parked(&self, count: usize) {
        self.wait_until(|s| s.parked_count >= count);
    }

    pub fn wait_started(&self) {
        self.wait_until(|s| s.started_thread.is_some());
    }

    pub fn save_count(&self) -> usize {
        self.lock().save_count
    }

    pub fn parked_count(&self) -> usize {
        self.lock().parked_count
    }

    pub fn in_flight_max(&self) -> usize {
        self.lock().in_flight_max
    }

    pub fn panic_count(&self) -> usize {
        self.lock().panic_count
    }

    pub fn license_results(&self) -> Vec<(u64, bool)> {
        self.lock().license_results.clone()
    }

    pub fn thread_names(&self) -> Vec<String> {
        self.lock().thread_names.clone()
    }

    pub fn flusher_started_thread(&self) -> Option<String> {
        self.lock().started_thread.clone()
    }

    pub fn flusher_quiet_level(&self) -> Option<QuietLevel> {
        self.lock().started_quiet
    }

    fn wait_until(&self, pred: impl Fn(&SeamState) -> bool) {
        let mut guard = self.lock();
        while !pred(&guard) {
            guard = match self.cv.wait(guard) {
                Ok(g) => g,
                Err(poisoned) => {
                    self.state.clear_poison();
                    poisoned.into_inner()
                }
            };
        }
    }

    fn record_started(&self, name: String, quiet: Option<QuietLevel>) {
        let mut guard = self.lock();
        guard.started_thread = Some(name);
        guard.started_quiet = quiet;
        self.cv.notify_all();
    }

    fn record_parked(&self) {
        let mut guard = self.lock();
        guard.parked_count += 1;
        self.cv.notify_all();
    }

    fn record_panic(&self) {
        let mut guard = self.lock();
        guard.panic_count += 1;
        self.cv.notify_all();
    }

    fn maybe_panic_serialize(&self) {
        let should = {
            let mut guard = self.lock();
            let was = guard.panic_next_serialize;
            guard.panic_next_serialize = false;
            was
        };
        if should {
            panic!("injected flusher serialize panic");
        }
    }

    fn enter_save(&self, thread_name: String, _seq: u64) -> SaveInFlightGuard<'_> {
        let mut guard = self.lock();
        guard.save_count += 1;
        guard.in_flight += 1;
        if guard.in_flight > guard.in_flight_max {
            guard.in_flight_max = guard.in_flight;
        }
        guard.thread_names.push(thread_name);
        self.cv.notify_all();
        SaveInFlightGuard { seam: self }
    }

    fn on_write(&self, _seq: u64) -> std::io::Result<()> {
        let mut guard = self.lock();
        guard.write_entered += 1;
        self.cv.notify_all();
        while guard.hold_write {
            guard = match self.cv.wait(guard) {
                Ok(g) => g,
                Err(poisoned) => {
                    self.state.clear_poison();
                    poisoned.into_inner()
                }
            };
        }
        let fail = guard.fail_before_rename || guard.fail_next_before_rename;
        guard.fail_next_before_rename = false;
        if fail {
            return Err(std::io::Error::other("injected pre-rename write failure"));
        }
        Ok(())
    }

    fn record_license(&self, seq: u64, granted: bool) {
        let mut guard = self.lock();
        guard.license_results.push((seq, granted));
        self.cv.notify_all();
    }

    fn on_rename(&self, _seq: u64) -> std::io::Result<()> {
        let mut guard = self.lock();
        guard.rename_entered += 1;
        self.cv.notify_all();
        while guard.hold_rename {
            guard = match self.cv.wait(guard) {
                Ok(g) => g,
                Err(poisoned) => {
                    self.state.clear_poison();
                    poisoned.into_inner()
                }
            };
        }
        let fail = guard.fail_at_rename || guard.fail_next_at_rename;
        guard.fail_next_at_rename = false;
        if fail {
            return Err(std::io::Error::other("injected rename failure"));
        }
        Ok(())
    }

    fn on_publish(&self, _seq: u64) {
        let mut guard = self.lock();
        guard.publish_entered += 1;
        self.cv.notify_all();
        while guard.hold_publish {
            guard = match self.cv.wait(guard) {
                Ok(g) => g,
                Err(poisoned) => {
                    self.state.clear_poison();
                    poisoned.into_inner()
                }
            };
        }
    }
}

#[cfg(test)]
#[path = "library_action_journal_tests.rs"]
mod tests;
