//! `LibraryActionRequest`, `LibraryActionOutcome`, `LibraryActionCodes` and the executor.
//!
//! [`LibraryActionExecutor::apply`] takes no cancellation token: once started, an action runs to
//! its end, and the workers stop between actions instead. When the mappings file cannot be saved
//! after a delete, `apply` answers `Err`.

use std::collections::{HashMap, VecDeque};
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use chrono::{TimeDelta, Utc};
use futures::FutureExt;
use futures::future::BoxFuture;
use indexmap::IndexMap;
use octo_action_driver::{
    ACTION_STOPPED_LINE, AckAnswer, ActionAnswer, ActionEvent, ActionKey, Anomaly, Answer, Asks, BUSY_LINE,
    BusyGuard, BusyKey, Driver, DriverKey, DriverMsg, DriverParts, Edit, EntryState, EntryTarget, Facts,
    Finish, OpenKey, OpenResult, OpenRow, Outcome, PauseWindow, Query, QueuedDownload, RecordEdit,
    RerunAsked, RerunReply, Step, Times, TouchKind, UNRECORDED_LINE, VerdictGo, WorkerId, WorkerInput,
};
use octo_core::library::generated_playlist_service::dotnet_ticks;
use octo_core::lidarr::lidarr_client::LidarrError;
use octo_core::lyrics::{LyricsQuery, LyricsResult, LyricsTiming};
use octo_core::settings::{DownloadSource, LibraryAction, MetadataSettings, SettingsStore};
use octo_core::soulseek::{RoutingKind, SoulseekRouting};
use octo_gate_ticket::{
    DriverThread, MailboxSend, Park, RootEnded, RootHandle, RootMailbox, RootSend, RootSignal, root_channel,
    root_mailbox,
};
use octo_media::audio::spectrum_analyzer::{SpectrumAnalyzer, SpectrumReport};
use octo_media::tags::{KeptIdentity, tag_writer_extras};
use octo_subsonic::SubsonicCredential;
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use super::bad_copy_registry::{BadCopyRegistry, BadCopyScope};
use super::duplicate_fixer::DuplicateFixer;
use super::library_action_journal::{
    DeniedSource, JournalStamp, KEEP_MARKS_MARK, LibraryActionEntry, LibraryActionJournal,
    LibraryActionState, PICK_SUFFIX, QueuedActionDownload, StoredActionState, action_name, denied_to_peer,
    ledger_time_to_utc, ledger_to_entry, open_key_of, path_source_to_resolution, root_to_target,
    target_to_root, utc_to_ledger_time,
};
use super::library_action_playlist_worker::adopted_run_policy;
use super::library_action_policy::LibraryActionPolicy;
use super::library_action_quarantine::{
    LibraryActionQuarantine, QuarantineManifest, QuarantineResult, combine, get_relative_path,
};
use super::library_api::LibraryApi;
use super::library_edit_service::{
    EditScope, LibraryRescan, OWNER_ONLY_SHARED, check_canonical_personal_scope,
};
use super::navidrome_song_path_resolver::{get_full_path, is_inside};
use super::notice_queue::NoticeQueue;
use super::rejections::RejectionStore;
use super::replacement_handoff::{
    ActiveCandidateContext, BeforeReveal, BeforeRevealWithLocks, BeforeRevealWithPass, CandidateCheckDeps,
    CandidateCheckOutcome, FixSpec, FixSpecStore, MarkRevealing, OnRevealed, ReplacementHandoff,
    ReplacementRejectedException, active_fix_specs, evaluate_better_quality_vocal_guard,
    evaluate_fix_candidate,
};
use super::stamp_written::{StampTarget, Stamper, same_second, time_of_with_pass};
use super::upgrade_queue::{KEPT_BUSY, KeptFor, KeptRechecks, MornyeHold, OriginalSound};
use super::upgrade_sources::{SourcesOut, UpgradeSources};
use super::{EditWritten, ResolvedSongFile};
use crate::services::common::MusicFolder;
use crate::services::common::download_picks::AnywaySong;
use crate::services::common::{SoundDeny, StarOnArrival, TrackAcquisitionQueue};
use crate::services::cover_art::{CoverUpgradeWorker, RejectedCovers};
use crate::services::family::FamilyPool;
use crate::services::fingerprint::acoust_id_rate_limiter::LookupClass;
use crate::services::fingerprint::heard_master_check::{HeardAudio, HeardMasterCheck};
use crate::services::gate::library_read::{
    open_tags, read_file_facts, read_kept_identity_handle, while_child_reads,
};
use crate::services::gate::{
    EntryKind, Exit, GateCancel, GateParts, GatedFsError, LockOnly, Locks, LocksRef, LoopOutcome, PassSet,
    PlacementGate, RootFileError, Target, TargetSet, Unlocked, gated_fs,
};
use crate::services::library::library_tag_edits::{self, song_tag_fields};
use crate::services::library::replacement_handoff::ArrivedTags;
use crate::services::local::{ILocalLibraryService, LocalSongMapping};
use crate::services::lyrics::{LyricsChoiceService, LyricsService, LyricsSidecarWriter};
use crate::services::outside_music::{action_saves_outside, outside_saves};
use crate::services::own_library::report::fs_stat;
use crate::services::own_library::service::{KnownReplace, KnownReplacements, OwnLibraryService};
use crate::services::soulseek::soulseek_link::{OFFLINE_TEXT, SoulseekLinkState};
use crate::services::soulseek::{
    ExternalIdRegistry, ISoulseekLink, RejectedPeerRegistry, SoulseekMetadataService,
};
use octo_core::common::SongIdentity;
use octo_core::fingerprint::clip_check::ITEM_SECONDS;
use octo_core::fingerprint::heart_gate::HeardMaster;
use octo_core::fingerprint::heart_gate::{
    AcquisitionOrigin, ExpectedSeconds, FileNames, HeardReading, HeardRecording, HeartGate, advisory_opposes,
    length_fits_song, names_another_version,
};
use octo_core::fingerprint::recording_compare::{RecordingCompare, compare_recordings, sounds_like};
use octo_core::models::domain::explicit_status;

use crate::services::fingerprint::DownloadVerificationService;
use crate::services::fingerprint::catalog_clip::ClipPrints;
use crate::services::fingerprint::download_verification_service::GateBuild;
use crate::services::soulseek::rejected_peer_registry::SongScope;

/// What the catalog says a replacement's song is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogR {
    /// R, as a gate builds it from the catalog and MusicBrainz.
    Known(HeardRecording),
    /// MusicBrainz or the catalog did not answer.
    Busy,
    /// Nothing builds R here: the song is not known, or no gate is built.
    Unknown,
}

/// Where a replacement's R comes from: the catalog's identity of its song.
#[async_trait::async_trait]
pub trait ReplacementIdentity: Send + Sync {
    /// R of the song `external_id` of `provider`, for `user`, asked on the replacement's lane.
    /// `seconds`: the length the action states, the heart song's expectation when it is positive.
    async fn catalog_r(
        &self,
        provider: &str,
        external_id: &str,
        user: &str,
        seconds: Option<u32>,
    ) -> CatalogR;
}

#[async_trait::async_trait]
impl ReplacementIdentity for DownloadVerificationService {
    async fn catalog_r(
        &self,
        provider: &str,
        external_id: &str,
        user: &str,
        seconds: Option<u32>,
    ) -> CatalogR {
        let mut prints = ClipPrints::default();
        match self
            .build_heart_gate_with(
                provider,
                external_id,
                user,
                AcquisitionOrigin::Replacement,
                None,
                &mut prints,
                None,
                seconds.and_then(|seconds| i32::try_from(seconds).ok()),
            )
            .await
        {
            GateBuild::Ready(gate) => gate.r.map_or(CatalogR::Unknown, CatalogR::Known),
            GateBuild::Hold { .. } => CatalogR::Busy,
        }
    }
}

/// R of a replacement's own gate, and whether the import rule holds its file to it. None when a
/// heart's kept gate judges the copy (`kept`), or nothing builds R. Better quality takes the
/// original's own recording when its sound reads clear (`original_clear`, with its MusicBrainz
/// duplicates), held by the import rule; every other replacement the catalog's R, held by the
/// import rule only for a Wrong version. With MusicBrainz or the catalog not answering, R is the
/// routing's names (`named`), marked as names only.
pub(crate) fn replacement_r(
    action: LibraryAction,
    kept: bool,
    original_clear: Option<&HeardRecording>,
    catalog: CatalogR,
    named: HeardRecording,
) -> Option<(HeardRecording, bool)> {
    if kept {
        return None;
    }
    if action == LibraryAction::BetterQuality
        && let Some(original) = original_clear
    {
        return Some((original.clone(), true));
    }
    let import_rule = action == LibraryAction::WrongVersion;
    match catalog {
        CatalogR::Known(r) => Some((r, import_rule)),
        CatalogR::Busy => Some((
            HeardRecording {
                names_only: true,
                ..named
            },
            import_rule,
        )),
        CatalogR::Unknown => None,
    }
}

/// Refuses `peer`'s `file` for the song `scope` names, and says which refusal this action made
/// for Put back to lift. None when the file was refused for that song already, so this action
/// refused nothing.
pub(crate) fn denied_source(
    rejected: &RejectedPeerRegistry,
    scope: &SongScope,
    peer: String,
    file: String,
    reason: &str,
    track: &str,
) -> Option<DeniedSource> {
    let already = rejected.is_denied_for_song(Some(scope), Some(&peer), Some(&file));
    rejected.deny_for_song(scope, Some(&peer), Some(&file), reason, track);
    (!already).then(|| DeniedSource {
        username: peer,
        filename: file,
        scope: Some(scope.heart()),
    })
}

/// Told the provider and external id of the replacement download the moment it is queued, so the
/// upgrade queue can follow that download's progress.
pub type OnReplacementQueued = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// Dedicated OS thread running all in-flight action drivers.
pub type ActionDrivers = DriverThread<DriverKey>;

/// Why the library action settings or allowlist refused a press or re-run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateRefusal {
    Off,
    NotEnabled,
    NotAllowed,
}

impl GateRefusal {
    /// Human-readable line shown in the outcome and action journal.
    pub fn line(&self, action: LibraryAction, journal_name: &JournalName, asker: &str) -> String {
        match self {
            Self::Off => "Library actions are off.".to_string(),
            Self::NotEnabled => format!("{} is not enabled.", action_name(action)),
            Self::NotAllowed => match journal_name {
                JournalName::Shown(None) => LibraryActionExecutor::ASKER_NOT_ALLOWED.to_string(),
                _ => format!("{asker} is not on the allowlist."),
            },
        }
    }
}

/// Checks the master switch, allowlist, and per-action toggle for a press or re-run.
///
/// Succeeds when at least one of the `policies` (one per press on the action) may run and take
/// `action`.
pub fn press_gates(policies: &[LibraryActionPolicy], action: LibraryAction) -> Result<(), GateRefusal> {
    if !policies.iter().any(LibraryActionPolicy::on) {
        return Err(GateRefusal::Off);
    }
    if !policies.iter().any(|policy| policy.on() && policy.listed()) {
        return Err(GateRefusal::NotAllowed);
    }
    if !policies.iter().any(|policy| policy.may(action).is_ok()) {
        return Err(GateRefusal::NotEnabled);
    }
    Ok(())
}

/// Main-runtime state attached to one open action so credentials and listeners never cross onto
/// the drivers thread.
pub struct JoinerSeat {
    pub names: Vec<String>,
    /// The run policy of each press on the action; empty for an action adopted after a restart.
    pub policies: Vec<LibraryActionPolicy>,
    pub credential: Option<SubsonicCredential>,
    pub listeners: Vec<OnReplacementQueued>,
    pub queued: Option<QueuedActionDownload>,
    pub sealed: bool,
}

/// Outcome of merging a joining press's seat into an already-open action's seat.
pub(crate) enum JoinMerge {
    /// Merged into the open action's seat; listeners remain stored there until enqueue.
    Joined,
    /// Merged into the open action's seat, which already recorded a queued download.
    JoinedAlreadyQueued {
        queued: QueuedActionDownload,
        listeners: Vec<OnReplacementQueued>,
    },
    /// The open action's seat has been sealed after a refusal; wait for its final answer and retry.
    Sealed(JoinerSeat),
    /// The open action already ended and removed its seat; do not create an orphan seat.
    Ended(JoinerSeat),
}

/// Maximum number of recently ended sealed action keys remembered so a paused joiner that wakes
/// after the sealed driver exits still sees [`JoinMerge::Sealed`] instead of [`JoinMerge::Ended`].
const MAX_SEALED_ENDED: usize = 256;

#[derive(Default)]
struct JoinerSeats {
    active: HashMap<ActionKey, JoinerSeat>,
    sealed_ended: VecDeque<ActionKey>,
}

/// Main-runtime table of seats keyed by [`ActionKey`]. Uses `parking_lot::Mutex` so a panic in
/// one turn never poisons the table for later presses.
#[derive(Default)]
pub struct Joiners {
    seats: Mutex<JoinerSeats>,
    inboxes: Mutex<HashMap<ActionKey, MailboxSend<DriverMsg>>>,
}

impl Joiners {
    /// Inserts a fresh seat under `id` before calling `journal.open`.
    pub fn insert_fresh(&self, id: ActionKey, seat: JoinerSeat) {
        let mut state = self.seats.lock();
        state.sealed_ended.retain(|k| k != &id);
        state.active.insert(id, seat);
    }

    /// Registers the driver inbox sender for `id` so the re-run desk can wire a follow-up worker.
    pub(crate) fn set_inbox(&self, id: ActionKey, inbox: MailboxSend<DriverMsg>) {
        self.inboxes.lock().insert(id, inbox);
    }

    /// Returns a cloned driver inbox sender for `id`, if the action is still active.
    pub(crate) fn inbox(&self, id: &ActionKey) -> Option<MailboxSend<DriverMsg>> {
        self.inboxes.lock().get(id).cloned()
    }

    /// Removes and returns the seat for `id`, dropping any registered inbox sender outside locks.
    pub fn remove(&self, id: &ActionKey) -> Option<JoinerSeat> {
        let seat = {
            let mut state = self.seats.lock();
            let seat = state.active.remove(id);
            if seat.as_ref().is_some_and(|s| s.sealed) {
                if state.sealed_ended.len() >= MAX_SEALED_ENDED {
                    state.sealed_ended.pop_front();
                }
                state.sealed_ended.push_back(id.clone());
            }
            seat
        };
        let inbox = self.inboxes.lock().remove(id);
        drop(inbox);
        seat
    }

    /// Checks `press_gates` against the policy of every press in `id`'s seat inside one lock
    /// hold, sealing the seat in that same hold on refusal so later joiners wait for completion
    /// and open their own fresh press. A seat adopted after a restart holds no press policy, so
    /// `adopted` gives one for `asker` and every name in the seat. Answers the policy the re-run
    /// goes ahead under.
    pub(crate) fn check_gates_and_maybe_seal(
        &self,
        id: &ActionKey,
        adopted: &dyn Fn(&str) -> LibraryActionPolicy,
        action: LibraryAction,
        asker: &str,
        #[cfg(test)] panic_in_gates: bool,
    ) -> Result<LibraryActionPolicy, GateRefusal> {
        let mut state = self.seats.lock();
        let (mut names, mut policies) = state
            .active
            .get(id)
            .map(|seat| (seat.names.clone(), seat.policies.clone()))
            .unwrap_or_default();
        if !asker.is_empty() && !names.iter().any(|existing| existing == asker) {
            names.push(asker.to_string());
        }
        if policies.is_empty() {
            policies = names.iter().map(|name| adopted(name)).collect();
        }
        #[cfg(test)]
        if panic_in_gates {
            panic!("injected panic inside press_gates under Joiners hold");
        }
        let result = if policies.is_empty() {
            Err(GateRefusal::NotAllowed)
        } else {
            press_gates(&policies, action)
        }
        .and_then(|()| {
            policies
                .into_iter()
                .find(|policy| policy.may(action).is_ok())
                .ok_or(GateRefusal::NotEnabled)
        });
        if result.is_err()
            && let Some(seat) = state.active.get_mut(id)
        {
            seat.sealed = true;
        }
        result
    }

    /// In one lock hold, removes `own_id`'s pre-open seat and merges it into `target_id`'s seat.
    pub(crate) fn merge_joiner(&self, own_id: &ActionKey, target_id: &ActionKey) -> JoinMerge {
        let mut state = self.seats.lock();
        let own = state.active.remove(own_id).unwrap_or(JoinerSeat {
            names: Vec::new(),
            policies: Vec::new(),
            credential: None,
            listeners: Vec::new(),
            queued: None,
            sealed: false,
        });
        let Some(target) = state.active.get_mut(target_id) else {
            if state.sealed_ended.iter().any(|k| k == target_id) {
                return JoinMerge::Sealed(own);
            }
            return JoinMerge::Ended(own);
        };
        if target.sealed {
            return JoinMerge::Sealed(own);
        }
        for name in own.names {
            if !target.names.iter().any(|existing| existing == &name) {
                target.names.push(name);
            }
        }
        target.policies.extend(own.policies);
        if target.credential.is_none() {
            target.credential = own.credential;
        }
        if let Some(queued) = target.queued.clone() {
            return JoinMerge::JoinedAlreadyQueued {
                queued,
                listeners: own.listeners,
            };
        }
        target.listeners.extend(own.listeners);
        JoinMerge::Joined
    }

    /// Reads the winning credential stored in `id`'s seat, if any.
    pub fn credential(&self, id: &ActionKey) -> Option<SubsonicCredential> {
        self.seats
            .lock()
            .active
            .get(id)
            .and_then(|seat| seat.credential.clone())
    }

    /// Records the queued replacement download on `id`'s seat and drains all waiting listeners
    /// so the caller can invoke them outside the lock.
    pub fn record_queued(&self, id: &ActionKey, queued: QueuedActionDownload) -> Vec<OnReplacementQueued> {
        let mut state = self.seats.lock();
        let Some(seat) = state.active.get_mut(id) else {
            return Vec::new();
        };
        seat.queued = Some(queued);
        std::mem::take(&mut seat.listeners)
    }

    /// Returns a snapshot of every asker name recorded in `id`'s seat.
    pub fn names(&self, id: &ActionKey) -> Vec<String> {
        self.seats
            .lock()
            .active
            .get(id)
            .map(|seat| seat.names.clone())
            .unwrap_or_default()
    }

    /// Seals `id`'s seat so any later joiner waits for `id` to finish and opens a fresh action.
    pub fn seal(&self, id: &ActionKey) {
        if let Some(seat) = self.seats.lock().active.get_mut(id) {
            seat.sealed = true;
        }
    }

    /// Reports whether a live seat exists for `id`.
    pub fn contains(&self, id: &ActionKey) -> bool {
        self.seats.lock().active.contains_key(id)
    }

    /// Number of live seats currently registered.
    pub fn len(&self) -> usize {
        self.seats.lock().active.len()
    }

    /// Reports whether no live seats are registered.
    pub fn is_empty(&self) -> bool {
        self.seats.lock().active.is_empty()
    }
}

/// Live action handle returned by [`LibraryActionExecutor::start_press`].
pub struct LiveAction {
    pub id: ActionKey,
    pub answer: RootSignal<ActionAnswer>,
    pub asks: Arc<RootSend<Asks>>,
    pub joined: bool,
}

/// Result of pressing a library action through [`LibraryActionExecutor::start_press`].
pub enum PressStarted {
    /// Completed immediately without opening a driver row (gate refusal, Fix duplicates,
    /// Check version, or Keep).
    Immediate(LibraryActionOutcome),
    /// Opened or joined a driver-managed action whose answer updates arrive on `answer`.
    Live(LiveAction),
}

/// One request for a library action.
#[derive(Clone)]
pub struct LibraryActionRequest {
    pub action: LibraryAction,
    pub navidrome_id: String,
    pub username: String,
    pub credential: Option<SubsonicCredential>,
    pub on_replacement_queued: Option<OnReplacementQueued>,
    /// A Delete of one copy of a song the library keeps another of (Library health's
    /// duplicates). The song is still wanted, so it is not refused when asked for again.
    pub only_a_copy: bool,
    /// The one source to fetch the replacement from, for a copy someone picked in Find songs or a
    /// Wrong song replacement the sweep holds to a source its preview checks; no other source is
    /// tried after it.
    pub only_source: Option<DownloadSource>,
    /// Better quality for a copy someone picked and said to take whatever its quality: the song
    /// the replacement is held to, and no quality check on it.
    pub anyway: Option<AnywaySong>,
    /// A Wrong version for a copy someone picked in Find songs after Octo could not tell their
    /// song's version apart by sound: the copy is fetched as it is, and refused only when it is
    /// the very master of the song's file.
    pub picked: bool,
    /// Distinguishes two picked copies of the same song in the open-action index.
    pub picked_id: Option<String>,
    /// Explicit action id (minted automatically when `None`).
    pub action_id: Option<String>,
    /// Optional patience window before publishing `Pending` on an interactive HTTP press.
    pub patience: Option<Duration>,
    /// True when pressed directly by a person (uses the person AcoustID lane rather than bulk).
    pub by_person: bool,
    /// The name the action's record is written under (Library actions history, the dashboard's
    /// trash and the apps' getLibraryTrash read it). The allowlist and every other gate still
    /// read `username`.
    pub journal_name: JournalName,
    pub fix_spec: Option<Arc<FixSpec>>,
    pub edit_scope: Option<EditScope>,
    /// What the run this request belongs to may do: whether it may act at all, which actions
    /// are on for it and whether it only rehearses. Every gate below reads this and nothing else.
    pub policy: LibraryActionPolicy,
    /// Scope boundary for this request (`Any` for admins/workers, `PersonalOnly` for listed
    /// managed Family members removing duplicate copies inside their own personal library).
    pub scope: EditScope,
}

impl LibraryActionRequest {
    pub fn new(
        action: LibraryAction,
        navidrome_id: impl Into<String>,
        username: impl Into<String>,
        policy: LibraryActionPolicy,
    ) -> Self {
        LibraryActionRequest {
            action,
            navidrome_id: navidrome_id.into(),
            username: username.into(),
            credential: None,
            on_replacement_queued: None,
            only_a_copy: false,
            only_source: None,
            anyway: None,
            picked: false,
            picked_id: None,
            action_id: None,
            patience: None,
            by_person: false,
            journal_name: JournalName::Asker,
            fix_spec: None,
            edit_scope: None,
            policy,
            scope: EditScope::Any,
        }
    }

    /// `OnlyACopy: true`, the `copy=true` of an app's remove.
    pub fn only_a_copy(mut self, only_a_copy: bool) -> Self {
        self.only_a_copy = only_a_copy;
        self
    }

    /// Restricts this request to a specific edit scope (e.g. a Family member's personal library).
    pub fn with_scope(mut self, scope: EditScope) -> Self {
        self.edit_scope = matches!(scope, EditScope::PersonalOnly { .. }).then(|| scope.clone());
        self.scope = scope;
        self
    }

    /// Makes `scope` and `edit_scope` say the same thing, whichever one the caller set.
    fn settle_scope(&mut self) {
        match &self.edit_scope {
            Some(scope) => self.scope = scope.clone(),
            None if matches!(self.scope, EditScope::PersonalOnly { .. }) => {
                self.edit_scope = Some(self.scope.clone());
            }
            None => {}
        }
    }

    pub fn with_credential(mut self, credential: Option<SubsonicCredential>) -> Self {
        self.credential = credential;
        self
    }

    pub fn with_action_id(mut self, action_id: impl Into<String>) -> Self {
        self.action_id = Some(action_id.into());
        self
    }

    pub fn with_patience(mut self, patience: Option<Duration>) -> Self {
        self.patience = patience;
        self
    }

    pub fn with_picked_id(mut self, picked_id: Option<String>) -> Self {
        self.picked_id = picked_id;
        self
    }

    pub fn with_by_person(mut self, by_person: bool) -> Self {
        self.by_person = by_person;
        self
    }

    pub fn with_fix_spec(mut self, fix_spec: Option<Arc<FixSpec>>) -> Self {
        self.fix_spec = fix_spec;
        self
    }

    pub fn with_edit_scope(mut self, edit_scope: Option<EditScope>) -> Self {
        self.scope = edit_scope.clone().unwrap_or_default();
        self.edit_scope = edit_scope;
        self
    }
}

/// The name a library action's record is written under.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum JournalName {
    /// The person the request acts as, as every record was written before.
    #[default]
    Asker,
    /// The name given, or nobody: a replacement Octo started after someone's download, whose
    /// asker is shown only while Show who asked is on, so a record written while it is off stays
    /// unnamed.
    Shown(Option<String>),
}

impl JournalName {
    /// The record's username for a request acting as `asker`: nobody is "", as a record that
    /// names nobody always read.
    fn username(&self, asker: &str) -> String {
        match self {
            JournalName::Asker => asker.to_string(),
            JournalName::Shown(Some(name)) => name.clone(),
            JournalName::Shown(None) => String::new(),
        }
    }
}

/// What happened to one library action request.
///
/// Code says WHY, for callers that act on the reason: the upgrade queue waits for Soulseek on
/// one and reports "no FLAC found" on the other. Detail stays the words for people.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LibraryActionOutcome {
    pub state: LibraryActionState,
    pub detail: Option<String>,
    pub code: Option<String>,

    /// For a replacement that went in: the new file, so a caller can say what it is.
    pub new_path: Option<String>,

    /// For a replacement that went in: where the original waits in quarantine.
    pub quarantine_path: Option<String>,

    /// For a request Mornye's check keeps: the pause, so a caller waits for that pause's own end
    /// or its checks passing.
    pub mornye_wait: Option<Box<octo_core::spotiflac::check::CheckPause>>,
}

impl LibraryActionOutcome {
    pub fn new(state: LibraryActionState, detail: Option<String>) -> Self {
        Self {
            state,
            detail,
            ..Default::default()
        }
    }

    fn said(state: LibraryActionState, detail: impl Into<String>) -> Self {
        Self::new(state, Some(detail.into()))
    }

    fn coded(state: LibraryActionState, detail: impl Into<String>, code: Option<&str>) -> Self {
        Self {
            code: code.map(str::to_string),
            ..Self::said(state, detail)
        }
    }

    /// Whether the request has been consumed. Anything else leaves the track in the playlist
    /// and the rating set, so a request is never silently swallowed and retries if the
    /// operator fixes whatever blocked it.
    pub fn consumed(&self) -> bool {
        matches!(
            self.state,
            LibraryActionState::Applied | LibraryActionState::Skipped
        )
    }
}

/// `LibraryActionCodes`.
pub struct LibraryActionCodes;

impl LibraryActionCodes {
    /// slskd is not logged in to Soulseek, so a replacement could only fail.
    pub const SOULSEEK_OFFLINE: &'static str = "soulseekOffline";

    /// Mornye is the only source that could look (slskd is not set up) and it is not answering
    /// or cannot download, so the request waits like an outage, until it answers again.
    pub const MORNYE_OUT: &'static str = "mornyeOut";

    /// The search found no copy good enough to replace the song with.
    pub const NO_REPLACEMENT: &'static str = "noReplacement";

    /// Mornye's check keeps it from every extension (and slskd cannot be used either), so the
    /// request waits like an outage, until a source can be asked again.
    pub const MORNYE_CHECK: &'static str = "mornyeCheck";

    /// The sources that were asked had no copy and Mornye's check kept the song from Mornye, so
    /// the request waits until Mornye may try its check again.
    pub const MORNYE_KEPT: &'static str = "mornyeKept";

    /// The music folder could not be reached when the action checked it.
    pub const MUSIC_FOLDER_UNAVAILABLE: &'static str = "musicFolderUnavailable";

    /// The family pool folder could not be reached when the action checked it.
    pub const POOL_FOLDER_UNAVAILABLE: &'static str = "poolFolderUnavailable";

    /// Something else keeps the song (Lidarr), so Octo leaves it as it is.
    pub const KEPT_ELSEWHERE: &'static str = "keptElsewhere";

    /// The request waits on Mornye's check, either way.
    pub fn waits_on_mornye(code: Option<&str>) -> bool {
        matches!(code, Some(Self::MORNYE_CHECK | Self::MORNYE_KEPT))
    }
}

/// The words of a request waiting for a Mornye that is not answering or cannot download.
const MORNYE_OUT_TEXT: &str =
    "Mornye is not answering or cannot download, and no other source can look for this song now.";

/// The words of a request waiting for Mornye's check.
fn mornye_wait_text(pause: &octo_core::spotiflac::check::CheckPause) -> String {
    format!(
        "Waiting for Mornye's check, which it could not pass for {}; it allows its next try at {}.",
        octo_core::spotiflac::check::names_list(pause.shared()),
        octo_core::spotiflac::check::until_words(pause.until_utc, Utc::now())
    )
}

/// Navidrome shows this id at this file. Tests set it; otherwise the resolver.
pub type ShowsAt = Arc<dyn Fn(String, String) -> BoxFuture<'static, bool> + Send + Sync>;

/// Asks Navidrome for a forced scan. Tests set it; otherwise the library service.
pub type ForceScan = Arc<dyn Fn() -> BoxFuture<'static, bool> + Send + Sync>;

/// What Navidrome answered for this id at this file: Some(true) shown, Some(false) answered and
/// not shown, None no readable answer. Tests set it; otherwise the resolver.
pub type AnswersAt = Arc<dyn Fn(String, String) -> BoxFuture<'static, Option<bool>> + Send + Sync>;

/// Song tags returned from Navidrome without touching any storage root.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SongTags {
    pub title: String,
    pub artist: String,
    pub album: String,
}

/// Looks up a song's tags from Navidrome without touching any storage root.
pub type SongTagsLookup = Arc<dyn Fn(String) -> BoxFuture<'static, Option<SongTags>> + Send + Sync>;

/// Test hook called at a named stage inside the press path or worker.
#[cfg(test)]
pub type StageHook = Arc<dyn Fn(&str) -> BoxFuture<'static, ()> + Send + Sync>;

/// Test hook replacing `Driver::start` for controlled fault injection.
#[cfg(test)]
pub type DriverStartHook = Arc<dyn Fn(&Arc<ActionDrivers>, DriverParts) -> RootHandle<()> + Send + Sync>;

/// Test hook intercepting a worker's `DriverMsg` before delivery to the driver inbox.
#[cfg(test)]
pub type EventSendHook = Arc<dyn Fn(&MailboxSend<DriverMsg>, DriverMsg) -> bool + Send + Sync>;

/// Test hook observing each restore call made by the executor or admission check.
#[cfg(test)]
pub type RestoreHook = Arc<dyn Fn(&str) + Send + Sync>;

/// Test hook observing each `RerunAsked` message received by the re-run desk.
#[cfg(test)]
pub type RerunAskedHook = Arc<dyn Fn(&ActionKey, WorkerId) + Send + Sync>;

/// Test hook observing each worker task spawned by a worker supervisor.
#[cfg(test)]
pub type WorkerSpawnHook = Arc<dyn Fn(&ActionKey, WorkerId) + Send + Sync>;

/// The executor's seams, which tests change: the history poll, its attempts, `ShowsAt`,
/// `AnswersAt`, `ForceScan`, `SongTagsLookup`, and deterministic test hooks.
#[derive(Clone)]
pub struct ExecutorSeams {
    pub history_poll: Duration,
    pub history_attempts: i32,
    pub shows_at: Option<ShowsAt>,
    pub answers_at: Option<AnswersAt>,
    pub force_scan: Option<ForceScan>,
    pub song_tags: Option<SongTagsLookup>,
    #[cfg(test)]
    pub timer_seam: Option<octo_gate_ticket::TimerSeam>,
    #[cfg(test)]
    pub stage_hook: Option<StageHook>,
    #[cfg(test)]
    pub driver_start: Option<DriverStartHook>,
    #[cfg(test)]
    pub event_send: Option<EventSendHook>,
    #[cfg(test)]
    pub on_restore: Option<RestoreHook>,
    #[cfg(test)]
    pub on_rerun_asked: Option<RerunAskedHook>,
    #[cfg(test)]
    pub on_worker_spawn: Option<WorkerSpawnHook>,
    #[cfg(test)]
    pub panic_worker_supervisor_after_end: bool,
    #[cfg(test)]
    pub panic_in_desk_press_gates: bool,
    #[cfg(test)]
    pub force_adopted_rerun: bool,
    #[cfg(test)]
    pub drop_worker_supervisor_unpolled: bool,
}

impl Default for ExecutorSeams {
    fn default() -> Self {
        ExecutorSeams {
            history_poll: Duration::from_secs(15),
            history_attempts: 40,
            shows_at: None,
            answers_at: None,
            force_scan: None,
            song_tags: None,
            #[cfg(test)]
            timer_seam: None,
            #[cfg(test)]
            stage_hook: None,
            #[cfg(test)]
            driver_start: None,
            #[cfg(test)]
            event_send: None,
            #[cfg(test)]
            on_restore: None,
            #[cfg(test)]
            on_rerun_asked: None,
            #[cfg(test)]
            on_worker_spawn: None,
            #[cfg(test)]
            panic_worker_supervisor_after_end: false,
            #[cfg(test)]
            panic_in_desk_press_gates: false,
            #[cfg(test)]
            force_adopted_rerun: false,
            #[cfg(test)]
            drop_worker_supervisor_unpolled: false,
        }
    }
}

/// What Wrong lyrics and Wrong cover work with: the lyrics lookups and pins, the lyrics files
/// beside songs, the cover upgrade's journaled writes, and what people turned down.
#[derive(Clone)]
pub struct SongAnswers {
    pub lyrics: Arc<LyricsService>,
    pub choices: Arc<LyricsChoiceService>,
    pub sidecars: Arc<LyricsSidecarWriter>,
    pub covers: Arc<CoverUpgradeWorker>,
    pub rejections: Arc<RejectionStore>,
}

/// What the executor is built from, the optional services last.
pub struct LibraryActionExecutorParts {
    pub resolver: Arc<dyn LibraryApi>,
    pub quarantine: Arc<LibraryActionQuarantine>,
    pub journal: Arc<LibraryActionJournal>,
    pub library: Arc<dyn ILocalLibraryService>,
    pub ids: Arc<ExternalIdRegistry>,
    pub rejected_peers: Arc<RejectedPeerRegistry>,
    pub acquisitions: Arc<TrackAcquisitionQueue>,
    /// The library action, Soulseek and Subsonic settings, read at use.
    pub settings: Arc<SettingsStore>,
    pub notices: Option<Arc<NoticeQueue>>,
    pub spectrum: Option<Arc<SpectrumAnalyzer>>,
    pub stars: Option<Arc<StarOnArrival>>,
    pub soulseek_link: Option<Arc<dyn ISoulseekLink>>,
    pub sources: Option<Arc<UpgradeSources>>,
    pub answers: Option<SongAnswers>,
}

/// A copy for a file a heart kept that its gate could not judge now: the replacement stops, and
/// the kept file waits for its next check.
#[derive(Debug, Clone, Copy, thiserror::Error)]
#[error("the copy could not be judged now")]
struct KeptUpgradeWaits;

/// How a replacement ended: the outcome, where the original waits, and the new file.
struct Replaced {
    outcome: LibraryActionOutcome,
    quarantine_path: Option<String>,
    new_path: Option<String>,
    /// The replacement's own title and album, before it took the original's identity.
    arrived: Option<ArrivedTags>,
}

impl Replaced {
    fn failed(detail: impl Into<String>) -> Self {
        Replaced {
            outcome: LibraryActionOutcome::said(LibraryActionState::Failed, detail),
            quarantine_path: None,
            new_path: None,
            arrived: None,
        }
    }
}

/// Applies one library action. The only code in this feature that touches a file.
///
/// Every path through here either proves what it is acting on or does nothing. The resolver
/// supplies the proof, the quarantine makes a wrong answer recoverable, and the journal makes
/// a half-finished action reconcilable rather than repeatable.
pub struct LibraryActionExecutor {
    resolver: Arc<dyn LibraryApi>,
    quarantine: Arc<LibraryActionQuarantine>,
    journal: Arc<LibraryActionJournal>,
    library: Arc<dyn ILocalLibraryService>,
    ids: Arc<ExternalIdRegistry>,
    rejected_peers: Arc<RejectedPeerRegistry>,
    acquisitions: Arc<TrackAcquisitionQueue>,
    settings: Arc<SettingsStore>,
    notices: Option<Arc<NoticeQueue>>,
    spectrum: Option<Arc<SpectrumAnalyzer>>,
    stars: Option<Arc<StarOnArrival>>,
    soulseek_link: Option<Arc<dyn ISoulseekLink>>,
    sources: Option<Arc<UpgradeSources>>,
    answers: Option<SongAnswers>,

    /// Main-runtime seats for open actions, keyed by `ActionKey`.
    joiners: Arc<Joiners>,
    /// Loaded pending entries adopted in `new`, waiting for `start_runtime` to start their
    /// drivers and settle workers.
    adopted: Mutex<Vec<AdoptedEntry>>,
    /// Ensures `start_runtime` spawns the startup adoption task and re-run desk at most once.
    runtime_started: AtomicBool,
    /// Cancels the re-run desk cleanly during shutdown even if the process token was not tripped.
    desk_stop: CancellationToken,
    /// Startup adoption task handle awaited during shutdown.
    start_handle: Mutex<Option<RootHandle<()>>>,
    /// Re-run desk loop handle awaited during shutdown.
    desk_handle: Mutex<Option<RootHandle<()>>>,
    /// Placement gate, locks, and root spawner wired by `AppState` (or standalone fallback).
    gate_parts: OnceLock<GateParts>,
    /// The library's known replacements, wired by `AppState`: a replacement with another name
    /// keeps its song's id.
    known: OnceLock<Arc<dyn KnownReplacements>>,
    /// Dedicated action-driver OS thread wired by `AppState` (or standalone fallback).
    action_drivers: OnceLock<Arc<ActionDrivers>>,
    /// Sender handed to every action driver so adopted actions can request a re-run.
    rerun_tx: MailboxSend<RerunAsked>,
    /// Receiver taken once by the re-run desk task at startup.
    rerun_rx: Mutex<Option<RootMailbox<RerunAsked>>>,
    /// Active action, worker, and desk-turn supervisor handles drained cleanly at shutdown.
    supervisors: Mutex<Vec<RootHandle<()>>>,
    seams: Mutex<ExecutorSeams>,
    /// Library health's duplicate fix, which Fix duplicates hands each request to.
    fixer: OnceLock<Arc<dyn DuplicateFixer>>,
    /// What a file a heart kept is replaced by: only a copy that heart's own gate passes. Also what
    /// a Wrong song's or Wrong version's original sounds like.
    kept: OnceLock<Arc<KeptRechecks>>,
    /// Whether a copy is the very master of a library file, window by window.
    master: OnceLock<Arc<HeardMasterCheck>>,
    /// The library's version check, which Check version hands each request to.
    version_checker: OnceLock<Weak<dyn super::version_check::VersionChecker>>,
    /// Where a replacement's R comes from.
    identities: OnceLock<Arc<dyn ReplacementIdentity>>,
    /// Told of each file whose title is written in place.
    edit_written: OnceLock<Arc<EditWritten>>,
    /// The library's scan asks: a removal's writes fold into one scan at its end.
    rescan: OnceLock<Arc<LibraryRescan>>,
    /// Family pool, so pooled symlinks are detached before Delete quarantines them.
    pool: OnceLock<Arc<FamilyPool>>,
    bad_copies: OnceLock<Arc<BadCopyRegistry>>,
    own_library: OnceLock<Arc<OwnLibraryService>>,
    fix_specs: OnceLock<Arc<FixSpecStore>>,
    candidate_deps: OnceLock<Arc<CandidateCheckDeps>>,
    /// What the last Check version requests found, newest first.
    version_checks: Mutex<std::collections::VecDeque<String>>,
}

/// Songs another fix holds in the action ledger's busy set; dropping it frees them.
pub struct SongsClaim<'a> {
    _guard: BusyGuard,
    _borrow: PhantomData<&'a ()>,
}

/// One pending journal entry adopted synchronously in [`LibraryActionExecutor::new`], holding its
/// already-opened row channels and busy guard until [`LibraryActionExecutor::start_runtime`] starts
/// its driver and settle worker.
pub(crate) struct AdoptedEntry {
    pub(crate) id: ActionKey,
    pub(crate) open_key: OpenKey,
    pub(crate) entry: LibraryActionEntry,
    pub(crate) answer_tx: Arc<RootSend<ActionAnswer>>,
    pub(crate) asks_rx: RootSignal<Asks>,
    pub(crate) guard: Option<BusyGuard>,
}

/// The error types the replacement loop tells apart.
fn is_rejected(error: &anyhow::Error) -> Option<&ReplacementRejectedException> {
    error.downcast_ref::<ReplacementRejectedException>()
}

/// `FileNotFoundException`: a search that found nothing usable. A download reports it as an
/// `io::Error` of kind `NotFound`, Lidarr's `FileNotFound`, or the download base's
/// `FileNotFoundException` (a file gone before it could be kept).
fn is_file_not_found(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        || error
            .downcast_ref::<crate::services::common::FileNotFoundException>()
            .is_some()
        || matches!(
            error.downcast_ref::<LidarrError>(),
            Some(LidarrError::FileNotFound(_))
        )
}

/// `InvalidOperationException`, as Lidarr's client and fetcher report it, and as the Soulseek
/// download service does (no artist or title, no Lidarr, no download path).
fn is_invalid_operation(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<LidarrError>(),
        Some(LidarrError::InvalidOperation(_))
    ) || error
        .downcast_ref::<crate::services::soulseek::soulseek_download_service::InvalidOperationException>()
        .is_some()
}

/// Everything after the last separator.
fn file_name(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_string()
}

/// The extension: the name's last dot onward, empty when there is none or it ends there.
fn extension(path: &str) -> String {
    let name = file_name(path);
    match name.rfind('.') {
        Some(dot) if dot + 1 < name.len() => name[dot..].to_string(),
        _ => String::new(),
    }
}

const MISSING_TICKS: i64 = 504_911_232_000_000_000;

/// The file's last write time in 100 ns ticks, 1601-01-01 for a file that is not there, read
/// through `gated_fs::stat`, propagating stale passes, missing target passes, and lost-disk errors.
fn last_write_ticks_with_pass(passes: &PassSet, path: &str) -> Result<i64, GatedFsError> {
    match gated_fs::stat(passes, path) {
        Ok(stat) => Ok(stat
            .modified_system_time()
            .map(|modified| dotnet_ticks(chrono::DateTime::<Utc>::from(modified)))
            .unwrap_or(MISSING_TICKS)),
        Err(err) if err.is_not_found() => Ok(MISSING_TICKS),
        Err(err) => Err(err),
    }
}

fn gated_to_exit(err: GatedFsError) -> Exit {
    match err {
        GatedFsError::Stale(target) => Exit::Stale(target),
        GatedFsError::NeedsGate(target) => Exit::NeedsGate(target),
        other => Exit::Judge(other.into_anyhow()),
    }
}

fn exit_from_anyhow(err: anyhow::Error) -> Exit {
    if let Some(gated) = err.downcast_ref::<GatedFsError>() {
        match gated {
            GatedFsError::Stale(target) => return Exit::Stale(*target),
            GatedFsError::NeedsGate(target) => return Exit::NeedsGate(*target),
            _ => {}
        }
    }
    Exit::Judge(err)
}

fn is_gate_or_lost_disk_anyhow(err: &anyhow::Error) -> bool {
    err.downcast_ref::<GatedFsError>().is_some_and(|e| {
        e.is_stale() || e.is_needs_gate() || e.as_root_file().is_some_and(RootFileError::is_lost_disk)
    }) || err
        .downcast_ref::<RootFileError>()
        .is_some_and(RootFileError::is_lost_disk)
}

fn describe(action: LibraryAction) -> &'static str {
    match action {
        LibraryAction::Delete => "remove",
        LibraryAction::WrongSong => "replace (wrong song)",
        LibraryAction::WrongVersion => "replace (wrong version)",
        LibraryAction::BetterQuality => "upgrade",
        LibraryAction::Keep => "keep",
        LibraryAction::WrongLyrics => "look for other lyrics for",
        LibraryAction::WrongCover => "look for another cover for",
        LibraryAction::FixDuplicates => "fix the copies of",
        LibraryAction::CheckVersion => "check the version of",
    }
}

/// The length a replacement is checked against, as the action states it: the picked song's for
/// Replace anyway (`anyway` is `Some` with that song's length, which may be unknown), the
/// original file's for Better quality; none for Wrong song and Wrong version, which the catalog
/// chain answers. A Replace anyway with no known length states none: the original's is another
/// take's.
pub(crate) fn carried_length(
    action: LibraryAction,
    anyway: Option<Option<i32>>,
    original: Option<i32>,
) -> Option<u32> {
    let stated = match (anyway, action) {
        (Some(stated), _) => stated,
        (None, LibraryAction::BetterQuality) => original,
        _ => None,
    };
    stated.filter(|s| *s > 0).and_then(|s| u32::try_from(s).ok())
}

/// Removes a seat from [`Joiners`] when dropped unless disarmed or transferred.
pub(crate) struct SeatDropGuard {
    joiners: Arc<Joiners>,
    id: Option<ActionKey>,
}

impl SeatDropGuard {
    pub(crate) fn new(joiners: Arc<Joiners>, id: ActionKey) -> Self {
        Self {
            joiners,
            id: Some(id),
        }
    }

    pub(crate) fn disarm(&mut self) {
        self.id = None;
    }
}

impl Drop for SeatDropGuard {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            let _ = self.joiners.remove(&id);
        }
    }
}

/// Ensures the action driver always receives `DriverMsg::WorkerEnded`, even if the worker's
/// supervisor panics or is dropped before polling.
pub(crate) struct WorkerEndedGuard {
    inbox: MailboxSend<DriverMsg>,
    worker: WorkerId,
    panicked: bool,
    sent: bool,
}

impl WorkerEndedGuard {
    pub(crate) fn new(inbox: MailboxSend<DriverMsg>, worker: WorkerId) -> Self {
        Self {
            inbox,
            worker,
            panicked: true,
            sent: false,
        }
    }

    pub(crate) fn record_result(&mut self, panicked: bool) {
        self.panicked = panicked;
    }

    pub(crate) fn finish(mut self) {
        self.send_once();
    }

    fn send_once(&mut self) {
        if !self.sent {
            self.sent = true;
            let _ = self.inbox.send(DriverMsg::WorkerEnded {
                worker: self.worker,
                panicked: self.panicked,
            });
        }
    }
}

impl Drop for WorkerEndedGuard {
    fn drop(&mut self) {
        self.send_once();
    }
}

impl LibraryActionExecutor {
    /// Marks the files at `paths` busy in the action ledger for a fix made outside the executor,
    /// so no library action runs on them meanwhile, and none of them twice. None, and nothing
    /// marked, when one is busy already.
    pub fn claim_songs(&self, paths: &[&str]) -> Option<SongsClaim<'_>> {
        let keys: Vec<BusyKey> = paths
            .iter()
            .map(|path| BusyKey::Path(get_full_path(path)))
            .collect();
        let guard = self.journal.take(&keys)?;
        Some(SongsClaim {
            _guard: guard,
            _borrow: PhantomData,
        })
    }

    pub const BUSY_TEXT: &'static str = BUSY_LINE;
    pub const JOINED_TEXT: &'static str =
        "Another download of this song was already running, so nothing changed.";
    pub const HISTORY_KEPT_TEXT: &'static str =
        "Navidrome kept it as the same song, so its plays, favorites and playlist places stayed with it.";
    pub const HISTORY_LOST_TEXT: &'static str =
        "Navidrome took it for a new song, so its plays and playlist places stayed with the old entry.";
    /// A Wrong version whose original AcoustID cannot tell apart from another mix: nothing is
    /// downloaded, and the person picks the copy they want.
    pub const WRONG_VERSION_FIND_SONGS: &'static str = "Octo cannot tell this version apart by sound. Open Find songs on this song and pick the copy you want";
    /// A copy picked for a Wrong version that is the very master of the file it was to replace.
    pub const SAME_AS_REJECTED: &'static str =
        "This copy is the same recording as the one you said is the wrong version";
    /// A keyless Better quality copy whose sound is another recording than the original's.
    pub const OTHER_RECORDING: &'static str = "is another recording than your copy";
    /// A keyless Better quality copy that is the clean or explicit version the original is not.
    pub const OTHER_ADVISORY: &'static str = "is the clean or explicit version your copy is not";
    /// A keyless Better quality copy that could not be shown to be the original's recording.
    pub const NOT_PROVEN_SAME: &'static str = "could not be proven the same recording as your copy";
    /// A keyless Wrong song copy that sounds like the original.
    pub const SOUNDS_LIKE_WRONG_SONG: &'static str = "sounds like the copy you said was wrong";
    /// A keyless Wrong version copy that is the original's own recording, version and all.
    pub const SAME_AS_WRONG_VERSION: &'static str = "is the same recording as the copy you said was wrong";
    /// The allowlist skip of a request whose record names nobody ([`JournalName::Shown`] with no
    /// name), as the dashboard's Better quality page shows it.
    pub const ASKER_NOT_ALLOWED: &'static str = "The person who asked is not on the allowlist.";
    /// [`Self::ASKER_NOT_ALLOWED`] as the apps' getUpgrades shows it, to the person whose job it is.
    pub const YOU_NOT_ALLOWED: &'static str = "You are not on the allowlist.";

    pub fn new(parts: LibraryActionExecutorParts) -> Self {
        let (rerun_tx, rerun_rx) = root_mailbox();
        let joiners = Arc::new(Joiners::default());
        let adopted = adopt_loaded_entries(&parts.journal, &joiners);
        LibraryActionExecutor {
            resolver: parts.resolver,
            quarantine: parts.quarantine,
            journal: parts.journal,
            library: parts.library,
            ids: parts.ids,
            rejected_peers: parts.rejected_peers,
            acquisitions: parts.acquisitions,
            settings: parts.settings,
            notices: parts.notices,
            spectrum: parts.spectrum,
            stars: parts.stars,
            soulseek_link: parts.soulseek_link,
            sources: parts.sources,
            answers: parts.answers,
            joiners,
            adopted: Mutex::new(adopted),
            runtime_started: AtomicBool::new(false),
            desk_stop: CancellationToken::new(),
            start_handle: Mutex::new(None),
            desk_handle: Mutex::new(None),
            gate_parts: OnceLock::new(),
            known: OnceLock::new(),
            action_drivers: OnceLock::new(),
            rerun_tx,
            rerun_rx: Mutex::new(Some(rerun_rx)),
            supervisors: Mutex::new(Vec::new()),
            fixer: OnceLock::new(),
            kept: OnceLock::new(),
            master: OnceLock::new(),
            version_checker: OnceLock::new(),
            identities: OnceLock::new(),
            edit_written: OnceLock::new(),
            rescan: OnceLock::new(),
            pool: OnceLock::new(),
            bad_copies: OnceLock::new(),
            own_library: OnceLock::new(),
            fix_specs: OnceLock::new(),
            candidate_deps: OnceLock::new(),
            version_checks: Mutex::new(std::collections::VecDeque::new()),
            seams: Mutex::new(ExecutorSeams::default()),
        }
    }

    /// Connects the Family pool so Delete detaches pooled symlinks before moving them to quarantine.
    pub fn use_family_pool(&self, pool: Arc<FamilyPool>) {
        let _ = self.pool.set(pool);
    }

    pub fn use_bad_copy_registry(&self, registry: Arc<BadCopyRegistry>) {
        let _ = self.bad_copies.set(registry);
    }

    pub fn use_own_library(&self, own_library: Arc<OwnLibraryService>) {
        let _ = self.own_library.set(own_library);
    }

    pub fn use_fix_specs(&self, store: Arc<FixSpecStore>) {
        let _ = self.fix_specs.set(store);
    }

    pub fn use_candidate_deps(&self, deps: Arc<CandidateCheckDeps>) {
        let _ = self.candidate_deps.set(deps);
    }

    fn fix_specs_store(&self) -> Arc<FixSpecStore> {
        self.fix_specs.get().cloned().unwrap_or_else(active_fix_specs)
    }

    fn candidate_deps(&self) -> Arc<CandidateCheckDeps> {
        self.candidate_deps
            .get()
            .cloned()
            .unwrap_or_else(|| Arc::new(CandidateCheckDeps::new()))
    }

    /// Starts the supervised re-run desk and the startup adoption task on the active Tokio
    /// runtime. Safe to call during synchronous test setup: if no Tokio runtime is active, no
    /// task is spawned and a later call inside a runtime still starts both tasks.
    pub fn start_runtime(self: &Arc<Self>) {
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        if self.runtime_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let spawner = self.gate_parts().spawner;
        if let Some(rerun_rx) = self.take_rerun_mailbox() {
            let desk_exec = Arc::clone(self);
            let desk = spawner.spawn_top(move |mut unlocked| async move {
                desk_exec.run_rerun_desk(&mut unlocked, rerun_rx).await;
            });
            *self.desk_handle.lock() = Some(desk);
        }
        let start_exec = Arc::clone(self);
        let start = spawner.spawn_top(move |_unlocked| async move {
            #[cfg(test)]
            start_exec.run_stage_hook("before_start_adopted").await;

            let adopted = std::mem::take(&mut *start_exec.adopted.lock());
            for item in adopted {
                start_exec.start_adopted(item);
            }
            start_exec.journal.mark_reconciled();
        });
        *self.start_handle.lock() = Some(start);
    }

    /// Wires the shared placement gate, borrow-checked locks, and root spawner.
    pub fn set_gate_parts(&self, gate: GateParts) {
        let _ = self.gate_parts.set(gate);
    }

    /// Returns the wired [`GateParts`], falling back to the acquisition queue's gate or a
    /// standalone gate for isolated unit tests.
    pub fn gate_parts(&self) -> GateParts {
        if let Some(parts) = self.gate_parts.get() {
            return parts.clone();
        }
        if let Some(parts) = self.acquisitions.gate_parts() {
            let _ = self.gate_parts.set(parts.clone());
            return parts;
        }
        self.gate_parts
            .get_or_init(|| {
                let music_folder = MusicFolder::new(&self.settings);
                #[cfg(test)]
                music_folder.set_for_tests(PathBuf::from(self.resolver.music_root()));
                PlacementGate::standalone_parts(
                    Arc::clone(&self.settings),
                    music_folder,
                    Locks::new(),
                    CancellationToken::new(),
                )
            })
            .clone()
    }

    /// Wires the shared `ActionDrivers` OS thread.
    pub fn set_action_drivers(&self, drivers: Arc<ActionDrivers>) {
        let _ = self.action_drivers.set(drivers);
    }

    /// Wires the library's known replacements. Only the first call counts.
    pub fn set_known_replacements(&self, known: Arc<dyn KnownReplacements>) {
        let _ = self.known.set(known);
    }

    /// Returns the wired `ActionDrivers` OS thread, lazily starting one for isolated tests.
    pub fn action_drivers(&self) -> Arc<ActionDrivers> {
        Arc::clone(
            self.action_drivers
                .get_or_init(|| Arc::new(ActionDrivers::start().expect("octo-action-drivers thread"))),
        )
    }

    /// Main-runtime seats for currently open actions.
    pub fn joiners(&self) -> &Arc<Joiners> {
        &self.joiners
    }

    /// Sender cloned into each action's [`DriverParts::to_executor`].
    pub(crate) fn rerun_sender(&self) -> MailboxSend<RerunAsked> {
        self.rerun_tx.clone()
    }

    /// Takes the re-run desk's mailbox once for startup wiring.
    pub fn take_rerun_mailbox(&self) -> Option<RootMailbox<RerunAsked>> {
        self.rerun_rx.lock().take()
    }

    /// Tracks an active action supervisor handle so shutdown drains it cleanly.
    pub(crate) fn register_supervisor(&self, handle: RootHandle<()>) {
        let mut active = self.supervisors.lock();
        active.retain(|existing| !existing.is_finished());
        active.push(handle);
    }

    /// Stops the re-run desk and waits for the startup task, desk loop, and every active action,
    /// worker, and desk-turn supervisor to finish on the main runtime and drop its [`Joiners`]
    /// seat. Called during host shutdown right after `ActionDrivers::shutdown()`.
    pub async fn shutdown_supervisors(&self) {
        self.desk_stop.cancel();
        let start_handle = self.start_handle.lock().take();
        let desk_handle = self.desk_handle.lock().take();
        let has_supervisors = !self.supervisors.lock().is_empty();
        if start_handle.is_none() && desk_handle.is_none() && !has_supervisors {
            return;
        }
        let gate = self.gate_parts().gate;
        gate.run_root(|mut unlocked| async move {
            if let Some(handle) = start_handle {
                let _ = handle.wait(&mut unlocked).await;
            }
            if let Some(handle) = desk_handle {
                let _ = handle.wait(&mut unlocked).await;
            }
            loop {
                let handles = std::mem::take(&mut *self.supervisors.lock());
                if handles.is_empty() {
                    break;
                }
                for handle in handles {
                    let _ = handle.wait(&mut unlocked).await;
                }
            }
        })
        .await;
    }

    /// Sets the test seams.
    pub fn configure(&self, change: impl FnOnce(&mut ExecutorSeams)) {
        change(&mut self.seams.lock());
    }

    pub fn journal(&self) -> &Arc<LibraryActionJournal> {
        &self.journal
    }

    /// Hands every Fix duplicates request to Library health's duplicate fix.
    pub fn use_duplicate_fixer(&self, fixer: Arc<dyn DuplicateFixer>) {
        let _ = self.fixer.set(fixer);
    }

    /// Notes every file whose title is written in place in `written`. Once only.
    pub fn use_edit_written(&self, written: Arc<EditWritten>) {
        let _ = self.edit_written.set(written);
    }

    /// Holds `rescan`'s scans while a removal moves its file, so its writes ask for one scan.
    /// Once only.
    pub fn use_rescan(&self, rescan: Arc<LibraryRescan>) {
        let _ = self.rescan.set(rescan);
    }

    /// The policy an action adopted after a restart re-runs under, for the person who asked,
    /// over the settings as they are now: its press's own policy did not outlive the process.
    fn adopted_policy(&self) -> impl Fn(&str) -> LibraryActionPolicy + use<> {
        let actions = self.settings.current().library_actions.clone();
        move |asker: &str| adopted_run_policy(asker, &actions)
    }

    /// Enforces `scope` on a resolved song file before already_applied, rehearsal, or busy checks.
    async fn check_scope(&self, scope: &EditScope, file: &ResolvedSongFile) -> Result<(), &'static str> {
        let EditScope::PersonalOnly { library_id, root, .. } = scope else {
            return Ok(());
        };
        if file.library_id.is_some_and(|lib| lib != *library_id) {
            return Err(OWNER_ONLY_SHARED);
        }
        let full = get_full_path(&file.absolute_path);
        if !is_inside(&full, root) {
            return Err(OWNER_ONLY_SHARED);
        }
        self.check_personal_paths(vec![full], scope).await
    }

    /// Judges every Better quality of a file a heart kept by that heart's own gate, and reads what
    /// a Wrong song's or Wrong version's original sounds like. Once only.
    pub fn use_kept_rechecks(&self, kept: Arc<KeptRechecks>) {
        let _ = self.kept.set(kept);
    }

    /// Compares a copy picked for a Wrong version with the song's own file, window by window.
    /// Once only.
    pub fn use_master(&self, master: Arc<HeardMasterCheck>) {
        let _ = self.master.set(master);
    }

    /// Builds every replacement's own gate R from `identities`. Once only.
    pub fn use_replacement_r(&self, identities: Arc<dyn ReplacementIdentity>) {
        let _ = self.identities.set(identities);
    }

    /// Hands every Check version request to the library's version check. The check edits files
    /// through services that own this executor, so it is held weakly: neither keeps the other
    /// alive.
    pub fn use_version_checker(&self, checker: &Arc<dyn super::version_check::VersionChecker>) {
        let _ = self.version_checker.set(Arc::downgrade(checker));
    }

    /// What the last few Check version requests found, newest first, for the action playlist's
    /// description.
    pub fn recent_version_checks(&self) -> Vec<String> {
        self.version_checks.lock().iter().cloned().collect()
    }

    /// How many Check version answers the playlist's description keeps.
    const VERSION_CHECKS_KEPT: usize = 5;

    /// Check version: the song's tags and version checked now, as Library health's Check now
    /// does. Never changes a file, so a dry run checks too. Consumed whatever it finds: what it
    /// found waits in Library health and on the playlist's description.
    async fn check_version(&self, request: &LibraryActionRequest) -> LibraryActionOutcome {
        let Some(checker) = self.version_checker.get().and_then(Weak::upgrade) else {
            return LibraryActionOutcome::said(
                LibraryActionState::Skipped,
                "This server cannot check versions.",
            );
        };
        match checker.check(&request.navidrome_id).await {
            Ok(words) => {
                let mut kept = self.version_checks.lock();
                kept.push_front(words.clone());
                kept.truncate(Self::VERSION_CHECKS_KEPT);
                LibraryActionOutcome::said(LibraryActionState::Applied, words)
            }
            Err(why) => LibraryActionOutcome::said(LibraryActionState::Failed, why),
        }
    }

    /// Fix duplicates: every copy of the song is fixed as Library health's Fix these copies
    /// would, through the Delete action, so removing songs has to be on too. The song's
    /// questions in the Duplicates playlist are answered once the fix has started, or kept when
    /// every copy stays.
    async fn fix_duplicates(&self, request: &LibraryActionRequest) -> LibraryActionOutcome {
        if request.policy.may(LibraryAction::Delete).is_err() {
            return LibraryActionOutcome::said(
                LibraryActionState::Skipped,
                "Removing songs is off: turn on the Delete action under Library actions.",
            );
        }
        if request.policy.rehearse() {
            return LibraryActionOutcome::said(
                LibraryActionState::Rehearsed,
                format!(
                    "Rehearsal: would fix every copy of the song {} is one of.",
                    request.navidrome_id
                ),
            );
        }
        let Some(fixer) = self.fixer.get() else {
            return LibraryActionOutcome::said(
                LibraryActionState::Skipped,
                "This server cannot fix duplicates.",
            );
        };
        let answer = fixer
            .fix_copies_of(
                &request.navidrome_id,
                &request.username,
                request.credential.as_ref(),
                &request.policy,
            )
            .await;
        if answer.state == LibraryActionState::Applied
            && let Some(notices) = &self.notices
        {
            if answer.all_kept {
                notices.mark_kept(&request.username, &request.navidrome_id);
            } else {
                for copy in &answer.copies {
                    notices.mark_acted(copy);
                }
            }
        }
        LibraryActionOutcome::said(answer.state, answer.detail)
    }

    /// Background and legacy entry point: runs on a fresh root capability and waits for the
    /// final outcome (`Closed`, `Done`, or `Errored`), ignoring intermediate `Pending`/`Unsaved`.
    pub async fn apply(
        self: &Arc<Self>,
        request: LibraryActionRequest,
    ) -> anyhow::Result<LibraryActionOutcome> {
        let gate = self.gate_parts().gate;
        gate.run_root(|mut unlocked| async move { self.apply_unlocked(&mut unlocked, request).await })
            .await
    }

    /// Background entry point for callers that already hold [`Unlocked`]: waits for the action's
    /// terminal answer (`Done`, `Closed`, or `Errored`).
    pub async fn apply_unlocked(
        self: &Arc<Self>,
        unlocked: &mut Unlocked,
        request: LibraryActionRequest,
    ) -> anyhow::Result<LibraryActionOutcome> {
        match self.start_press(unlocked, request).await? {
            PressStarted::Immediate(outcome) => Ok(outcome),
            PressStarted::Live(mut live) => Self::await_final_answer(unlocked, &mut live.answer).await,
        }
    }

    /// Interactive HTTP press entry: returns the first non-`Deciding` answer (`Pending`, `Closed`,
    /// `Unsaved`, `Done`, or `Errored`), bumping `Asks.promise` if a joined press outwaits its
    /// patience window while the open action is still deciding.
    pub async fn start_http(
        self: &Arc<Self>,
        unlocked: &mut Unlocked,
        request: LibraryActionRequest,
    ) -> anyhow::Result<LibraryActionOutcome> {
        let action = request.action;
        let patience = request.patience;
        let started = std::time::Instant::now();
        match self.start_press(unlocked, request).await? {
            PressStarted::Immediate(outcome) => Ok(outcome),
            PressStarted::Live(mut live) => {
                let remaining = patience.map(|dur| dur.saturating_sub(started.elapsed()));
                let answer = self.await_http_answer(unlocked, &mut live, remaining).await;
                let waiting_target = match &answer {
                    ActionAnswer::Pending { action_id, .. } => {
                        let recorded = match self.journal.query(Query::Entry(action_id.clone())) {
                            Answer::Entry(Some(entry)) => entry.waiting_for_folder.map(root_to_target),
                            _ => None,
                        };
                        recorded.or_else(|| {
                            (!self.settings.current().family.enabled).then_some(Target::MusicRoot)
                        })
                    }
                    _ => None,
                };
                answer_to_http_outcome(action, answer, waiting_target)
            }
        }
    }

    /// Starts or joins a library action through `press_gates`, [`Joiners`], and the action driver.
    pub async fn start_press(
        self: &Arc<Self>,
        unlocked: &mut Unlocked,
        mut request: LibraryActionRequest,
    ) -> anyhow::Result<PressStarted> {
        #[cfg(test)]
        self.press_policy_for_test(&mut request);
        request.settle_scope();
        let skipped = |line: String| {
            Ok(PressStarted::Immediate(LibraryActionOutcome::said(
                LibraryActionState::Skipped,
                line,
            )))
        };
        if !request.policy.on() {
            return skipped(GateRefusal::Off.line(request.action, &request.journal_name, &request.username));
        }
        if action_saves_outside(request.action)
            && let Err(refused) = outside_saves(&self.settings.current())
        {
            return skipped(refused.words().to_owned());
        }
        if let Err(refusal) = press_gates(std::slice::from_ref(&request.policy), request.action) {
            return skipped(refusal.line(request.action, &request.journal_name, &request.username));
        }

        if request.action == LibraryAction::FixDuplicates {
            return Ok(PressStarted::Immediate(self.fix_duplicates(&request).await));
        }
        if request.action == LibraryAction::CheckVersion {
            return Ok(PressStarted::Immediate(self.check_version(&request).await));
        }

        // Keep is an answer to a question, not a file change: it works even when the file cannot
        // be resolved or another action is busy, and it runs in a dry run too because keeping a
        // song changes nothing on disk.
        if request.action == LibraryAction::Keep {
            const KEPT_DETAIL: &str = "Kept as it is.";
            let kept = match &self.notices {
                Some(notices) => notices.mark_kept(&request.username, &request.navidrome_id),
                None => None,
            };
            let Some(kept) = kept else {
                return Ok(PressStarted::Immediate(LibraryActionOutcome::said(
                    LibraryActionState::Skipped,
                    "This song has no open question to keep.",
                )));
            };
            self.journal.record(LibraryActionEntry {
                key: LibraryActionJournal::make_key(
                    request.action,
                    &request.navidrome_id,
                    &format!("kept:{}", dotnet_ticks(Utc::now())),
                ),
                title: kept.title.clone(),
                artist: kept.artist.clone(),
                album: kept.album.clone().unwrap_or_default(),
                ..Self::entry(
                    &request,
                    None,
                    StoredActionState::Applied,
                    Some(KEPT_DETAIL),
                    JournalStamp::happened(&request.policy),
                )
            });
            info!("{} kept '{} - {}'", request.username, kept.artist, kept.title);
            return Ok(PressStarted::Immediate(LibraryActionOutcome::said(
                LibraryActionState::Applied,
                KEPT_DETAIL,
            )));
        }

        let press_started = std::time::Instant::now();
        loop {
            let action_id = ActionKey::new(
                request
                    .action_id
                    .clone()
                    .unwrap_or_else(|| format!("act-{}", uuid::Uuid::new_v4())),
            );
            let open_entry = LibraryActionEntry {
                key: LibraryActionJournal::make_key(
                    request.action,
                    &request.navidrome_id,
                    &format!("open:{}", action_id.as_str()),
                ),
                action_id: Some(action_id.as_str().to_string()),
                asker: request.username.clone(),
                by_person: request.by_person,
                anyway: request.anyway.clone(),
                only_source: request.only_source,
                picked: request.picked,
                picked_id: request.picked_id.clone(),
                ..Self::entry(
                    &request,
                    None,
                    StoredActionState::Pending,
                    None,
                    JournalStamp::of(&request.policy),
                )
            };
            let open_key = open_key_of(&open_entry);
            let (answer_tx, answer_rx) = root_channel(ActionAnswer::Deciding);
            let answer_tx = Arc::new(answer_tx);
            let asks_tx = Arc::new(RootSend::new(Asks::default()));
            let asks_rx = asks_tx.subscribe();
            let open_row = OpenRow {
                id: action_id.clone(),
                answer: answer_rx.clone(),
                asks: Arc::clone(&asks_tx),
            };

            let seat = JoinerSeat {
                names: vec![request.username.clone()],
                policies: vec![request.policy.clone()],
                credential: request.credential.clone(),
                listeners: request.on_replacement_queued.iter().cloned().collect(),
                queued: None,
                sealed: false,
            };
            self.joiners.insert_fresh(action_id.clone(), seat);
            let mut seat_guard = SeatDropGuard::new(Arc::clone(&self.joiners), action_id.clone());

            match self.journal.open(open_key.clone(), open_entry, open_row) {
                OpenResult::Joined(row) => {
                    #[cfg(test)]
                    self.run_stage_hook("after_joined_before_merge").await;

                    let merged = self.joiners.merge_joiner(&action_id, &row.id);
                    seat_guard.disarm();
                    match merged {
                        JoinMerge::Joined => {
                            row.asks.send_modify(|asks| asks.joined += 1);
                            return Ok(PressStarted::Live(LiveAction {
                                id: row.id,
                                answer: row.answer,
                                asks: row.asks,
                                joined: true,
                            }));
                        }
                        JoinMerge::JoinedAlreadyQueued { queued, listeners } => {
                            fire_listeners(&listeners, &queued.provider, &queued.id);
                            row.asks.send_modify(|asks| asks.joined += 1);
                            return Ok(PressStarted::Live(LiveAction {
                                id: row.id,
                                answer: row.answer,
                                asks: row.asks,
                                joined: true,
                            }));
                        }
                        JoinMerge::Ended(own) => {
                            if let Answer::Entry(Some(entry)) =
                                self.journal.query(Query::Entry(row.id.clone()))
                                && let Some(queued) = entry.queued
                            {
                                fire_listeners(&own.listeners, &queued.provider, &queued.id);
                            }
                            return Ok(PressStarted::Live(LiveAction {
                                id: row.id,
                                answer: row.answer,
                                asks: row.asks,
                                joined: true,
                            }));
                        }
                        JoinMerge::Sealed(own) => {
                            // The open action was refused and sealed; wait for it to finish and
                            // retry this press fresh with the caller's original seat fields and
                            // remaining patience.
                            let _ = row.answer.wait_for(unlocked, ActionAnswer::is_final).await;
                            request.credential = own.credential;
                            request.on_replacement_queued = own.listeners.into_iter().next();
                            request.action_id = None;
                            request.patience = request
                                .patience
                                .map(|dur| dur.saturating_sub(press_started.elapsed()));
                            continue;
                        }
                    }
                }
                OpenResult::Opened { .. } => {
                    #[cfg(test)]
                    self.run_stage_hook("after_opened_before_spawns").await;

                    let song_guard = self.journal.take(&[BusyKey::Song(request.navidrome_id.clone())]);
                    let (driver_guard, worker_guard, freed) = match song_guard {
                        Some(guard) => {
                            let freed = guard.freed();
                            let worker_share = guard.share();
                            (Some(guard), Some(worker_share), Some(freed))
                        }
                        None => (None, None, None),
                    };

                    let gate_settings = self.settings.current().gate.clone();
                    let times = Times {
                        patience: request.patience,
                        promise_save: gate_settings.promise_save(),
                        ack: gate_settings.config_watchdog(),
                    };

                    let (inbox_tx, inbox_rx) = root_mailbox();
                    let to_worker = RootSend::new(WorkerInput::default());
                    let worker_input = to_worker.subscribe();
                    let (report_tx, report_rx) = root_mailbox();

                    let parts = DriverParts {
                        id: action_id.clone(),
                        open_key: open_key.clone(),
                        inbox: inbox_rx,
                        answer: Arc::clone(&answer_tx),
                        asks: asks_rx,
                        to_worker,
                        to_executor: self.rerun_sender(),
                        report: report_tx,
                        ledger: self.journal.ledger(),
                        saved: self.journal.saved(),
                        save: self.journal.save_link(),
                        guard: driver_guard,
                        freed: freed.clone(),
                        adopted: false,
                        times,
                    };

                    let dry_run = request.policy.rehearse();
                    self.spawn_action_supervisors(
                        action_id.clone(),
                        open_key,
                        parts,
                        answer_tx,
                        freed,
                        report_rx,
                        seat_guard,
                        inbox_tx,
                        worker_input,
                        worker_guard,
                        request,
                        dry_run,
                    );

                    return Ok(PressStarted::Live(LiveAction {
                        id: action_id,
                        answer: answer_rx,
                        asks: asks_tx,
                        joined: false,
                    }));
                }
            }
        }
    }

    async fn await_http_answer(
        &self,
        unlocked: &mut Unlocked,
        live: &mut LiveAction,
        patience: Option<Duration>,
    ) -> ActionAnswer {
        let current = live.answer.current_and_mark();
        if current != ActionAnswer::Deciding {
            return current;
        }
        let mut patience_sleep = if live.joined {
            patience.map(|dur| {
                #[cfg(test)]
                let _guard = self
                    .seams
                    .lock()
                    .timer_seam
                    .as_ref()
                    .map(|seam| seam.install_on_thread());
                octo_gate_ticket::sleep("patience", dur)
            })
        } else {
            None
        };

        loop {
            let current = live.answer.current_and_mark();
            if current != ActionAnswer::Deciding {
                return current;
            }
            if let Some(sleep_fut) = patience_sleep.as_mut() {
                let (unlocked_ref, beside) = unlocked.beside();
                let _ = unlocked_ref;
                tokio::select! {
                    changed = live.answer.changed_beside(&beside) => {
                        if changed.is_err() {
                            return ActionAnswer::Errored(String::from(ACTION_STOPPED_LINE));
                        }
                    }
                    _ = sleep_fut => {
                        patience_sleep = None;
                        live.asks.send_modify(|asks| asks.promise += 1);
                    }
                }
            } else {
                if live.answer.changed(unlocked).await.is_err() {
                    return ActionAnswer::Errored(String::from(ACTION_STOPPED_LINE));
                }
            }
        }
    }

    async fn await_final_answer(
        unlocked: &mut Unlocked,
        answer: &mut RootSignal<ActionAnswer>,
    ) -> anyhow::Result<LibraryActionOutcome> {
        let final_answer = match answer.wait_for(unlocked, ActionAnswer::is_final).await {
            Ok(ans) => ans,
            Err(_) => ActionAnswer::Errored(String::from(ACTION_STOPPED_LINE)),
        };
        match final_answer {
            ActionAnswer::Done(outcome) => Ok(outcome_from_driver(outcome)),
            ActionAnswer::Closed { target } => Ok(folder_unavailable_outcome(root_to_target(target))),
            ActionAnswer::Errored(msg) => Err(anyhow::anyhow!(msg)),
            ActionAnswer::Deciding | ActionAnswer::Pending { .. } | ActionAnswer::Unsaved { .. } => {
                unreachable!("wait_for requires is_final")
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_action_supervisors(
        self: &Arc<Self>,
        action_id: ActionKey,
        open_key: OpenKey,
        driver_parts: DriverParts,
        answer_tx: Arc<RootSend<ActionAnswer>>,
        freed: Option<RootSignal<bool>>,
        mut report_rx: RootMailbox<Anomaly>,
        seat_guard: SeatDropGuard,
        inbox_tx: MailboxSend<DriverMsg>,
        worker_input: RootSignal<WorkerInput>,
        worker_guard: Option<BusyGuard>,
        request: LibraryActionRequest,
        dry_run: bool,
    ) {
        let executor = Arc::clone(self);
        let drivers = self.action_drivers();
        let spawner = self.gate_parts().spawner;
        let worker_ended_guard = WorkerEndedGuard::new(inbox_tx.clone(), WorkerId::FIRST);

        let supervisor = spawner.spawn_top(move |mut unlocked| async move {
            let _seat_guard = seat_guard;
            let driver_handle = {
                #[cfg(test)]
                let hook = executor.seams.lock().driver_start.clone();
                #[cfg(test)]
                if let Some(hook) = hook {
                    hook(&drivers, driver_parts)
                } else {
                    Driver::start(&drivers, driver_parts)
                }
                #[cfg(not(test))]
                Driver::start(&drivers, driver_parts)
            };

            let worker_sup = executor.spawn_worker_supervisor(
                action_id.clone(),
                WorkerId::FIRST,
                inbox_tx,
                worker_input,
                worker_guard,
                worker_ended_guard,
                request,
                dry_run,
            );

            let driver_res = {
                let (_unlocked_ref, beside) = unlocked.beside();
                let mut driver_wait = std::pin::pin!(driver_handle.wait_beside(&beside));
                loop {
                    tokio::select! {
                        res = &mut driver_wait => break res,
                        anomaly = report_rx.recv_beside(&beside) => {
                            match anomaly {
                                Ok(item) => log_anomaly(&action_id, item),
                                Err(_) => break driver_wait.await,
                            }
                        }
                    }
                }
            };
            while let Some(Ok(item)) = report_rx.try_recv() {
                log_anomaly(&action_id, item);
            }

            if let Err(RootEnded { panicked: true }) = driver_res {
                let _ = executor.journal.apply(Edit::CloseRow {
                    key: open_key,
                    id: action_id.clone(),
                });
                let _ = worker_sup.wait(&mut unlocked).await;
                if let Some(freed_sig) = freed {
                    let _ = freed_sig.wait_for(&mut unlocked, |free| *free).await;
                }
                answer_tx.send(ActionAnswer::Errored(String::from(ACTION_STOPPED_LINE)));
            } else {
                let _ = worker_sup.wait(&mut unlocked).await;
            }
            // `_seat_guard` drops here on the main runtime thread, removing the seat from Joiners.
        });
        self.register_supervisor(supervisor);
    }

    /// Starts the single driver and adopted settle worker for one entry adopted in `new`.
    /// Never overwrites the seat created in `new`; arms its drop guard before spawning.
    pub(crate) fn start_adopted(self: &Arc<Self>, adopted: AdoptedEntry) {
        let action_id = adopted.id;
        let open_key = adopted.open_key;
        let answer_tx = adopted.answer_tx;
        let entry = adopted.entry;
        let (driver_guard, worker_guard, freed) = match adopted.guard {
            Some(guard) => {
                let freed = guard.freed();
                let worker_share = guard.share();
                (Some(guard), Some(worker_share), Some(freed))
            }
            None => (None, None, None),
        };

        let gate_settings = self.settings.current().gate.clone();
        let times = Times {
            patience: None,
            promise_save: gate_settings.promise_save(),
            ack: gate_settings.config_watchdog(),
        };

        let (inbox_tx, inbox_rx) = root_mailbox();
        self.joiners.set_inbox(action_id.clone(), inbox_tx.clone());
        let initial_rerun = driver_guard.is_some()
            && match self.journal.query(Query::Entry(action_id.clone())) {
                Answer::Entry(Some(ledger_entry)) => {
                    !ledger_entry.refused
                        && (ledger_entry.promised
                            || ledger_entry.waiting_for_folder.is_some()
                            || adopted.asks_rx.current().joined > 0)
                }
                _ => false,
            };
        let to_worker = RootSend::new(WorkerInput {
            rerun: initial_rerun,
            ..WorkerInput::default()
        });
        let worker_input = to_worker.subscribe();
        let (report_tx, mut report_rx) = root_mailbox();

        let driver_parts = DriverParts {
            id: action_id.clone(),
            open_key: open_key.clone(),
            inbox: inbox_rx,
            answer: Arc::clone(&answer_tx),
            asks: adopted.asks_rx,
            to_worker,
            to_executor: self.rerun_sender(),
            report: report_tx,
            ledger: self.journal.ledger(),
            saved: self.journal.saved(),
            save: self.journal.save_link(),
            guard: driver_guard,
            freed: freed.clone(),
            adopted: true,
            times,
        };

        let seat_guard = SeatDropGuard::new(Arc::clone(&self.joiners), action_id.clone());
        let worker_ended_guard = WorkerEndedGuard::new(inbox_tx.clone(), WorkerId::FIRST);
        let executor = Arc::clone(self);
        let drivers = self.action_drivers();
        let spawner = self.gate_parts().spawner;

        let supervisor = spawner.spawn_top(move |mut unlocked| async move {
            let _seat_guard = seat_guard;
            let driver_handle = {
                #[cfg(test)]
                let hook = executor.seams.lock().driver_start.clone();
                #[cfg(test)]
                if let Some(hook) = hook {
                    hook(&drivers, driver_parts)
                } else {
                    Driver::start(&drivers, driver_parts)
                }
                #[cfg(not(test))]
                Driver::start(&drivers, driver_parts)
            };

            let worker_sup = executor.spawn_adopted_worker_supervisor(
                action_id.clone(),
                inbox_tx,
                worker_input,
                worker_guard,
                worker_ended_guard,
                entry,
            );

            let driver_res = {
                let (_unlocked_ref, beside) = unlocked.beside();
                let mut driver_wait = std::pin::pin!(driver_handle.wait_beside(&beside));
                loop {
                    tokio::select! {
                        res = &mut driver_wait => break res,
                        anomaly = report_rx.recv_beside(&beside) => {
                            match anomaly {
                                Ok(item) => log_anomaly(&action_id, item),
                                Err(_) => break driver_wait.await,
                            }
                        }
                    }
                }
            };
            while let Some(Ok(item)) = report_rx.try_recv() {
                log_anomaly(&action_id, item);
            }

            if let Err(RootEnded { panicked: true }) = driver_res {
                let _ = executor.journal.apply(Edit::CloseRow {
                    key: open_key,
                    id: action_id.clone(),
                });
                if let Some(sup) = worker_sup {
                    let _ = sup.wait(&mut unlocked).await;
                }
                if let Some(freed_sig) = freed {
                    let _ = freed_sig.wait_for(&mut unlocked, |free| *free).await;
                }
                answer_tx.send(ActionAnswer::Errored(String::from(ACTION_STOPPED_LINE)));
            } else if let Some(sup) = worker_sup {
                let _ = sup.wait(&mut unlocked).await;
            }
            // `_seat_guard` drops here on the main runtime, removing the seat and inbox.
        });
        self.register_supervisor(supervisor);
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_adopted_worker_supervisor(
        self: &Arc<Self>,
        action_id: ActionKey,
        inbox_tx: MailboxSend<DriverMsg>,
        worker_input: RootSignal<WorkerInput>,
        worker_guard: Option<BusyGuard>,
        mut ended_guard: WorkerEndedGuard,
        entry: LibraryActionEntry,
    ) -> Option<RootHandle<()>> {
        let executor = Arc::clone(self);
        let spawner = self.gate_parts().spawner;
        #[cfg(test)]
        if executor.seams.lock().drop_worker_supervisor_unpolled {
            // Simulate a runtime refusing to spawn an unpolled supervisor future: drop the
            // future carrying `ended_guard` so `Drop` still reports `WorkerEnded { panicked: true }`.
            let unpolled = async move {
                let _guard = ended_guard;
                let _busy = worker_guard;
                let _ = (action_id, inbox_tx, worker_input, entry);
            };
            drop(unpolled);
            return None;
        }
        Some(spawner.spawn_top(move |mut unlocked| async move {
            let worker_exec = Arc::clone(&executor);
            let worker_inbox = inbox_tx.clone();
            #[cfg(test)]
            if let Some(hook) = executor.seams.lock().on_worker_spawn.clone() {
                hook(&action_id, WorkerId::FIRST);
            }
            let worker_handle = executor
                .gate_parts()
                .spawner
                .spawn_top(move |mut w_unlocked| async move {
                    worker_exec
                        .run_adopted_worker_one(
                            &mut w_unlocked,
                            action_id,
                            worker_inbox,
                            worker_input,
                            worker_guard,
                            entry,
                        )
                        .await;
                });
            let res = worker_handle.wait(&mut unlocked).await;
            let panicked = matches!(res, Err(RootEnded { panicked: true }));
            ended_guard.record_result(panicked);
            #[cfg(test)]
            if executor.seams.lock().panic_worker_supervisor_after_end {
                panic!("injected worker supervisor panic after worker end");
            }
            ended_guard.finish();
        }))
    }

    async fn run_adopted_worker_one(
        self: &Arc<Self>,
        unlocked: &mut Unlocked,
        action_id: ActionKey,
        inbox: MailboxSend<DriverMsg>,
        input: RootSignal<WorkerInput>,
        worker_guard: Option<BusyGuard>,
        entry: LibraryActionEntry,
    ) {
        let _guard = worker_guard;
        let _ = self.library.await_loaded(unlocked).await;

        #[cfg(test)]
        self.run_stage_hook("adopted_worker_before_settle").await;

        let targets = if self.settings.current().family.enabled {
            TargetSet::both()
        } else {
            TargetSet::music_root()
        };

        let disk = loop {
            match self
                .inspect_adopted_files(unlocked, targets, &action_id, &entry)
                .await
            {
                LoopOutcome::Done(state) => break state,
                LoopOutcome::GateClosed(wait) => {
                    self.send_driver_event(
                        &inbox,
                        WorkerId::FIRST,
                        ActionEvent::Parked {
                            target: target_to_root(wait.target),
                            step: None,
                        },
                    );
                    let app_token = self.gate_parts().gate.app_token().clone();
                    let park = Park::new((), wait.ticket);
                    tokio::select! {
                        _ = park.wait() => {}
                        _ = app_token.cancelled() => return,
                    }
                }
                LoopOutcome::JudgedError(err) => {
                    let detail = err.to_string();
                    let outcome = LibraryActionOutcome::said(LibraryActionState::Failed, detail.clone());
                    self.send_driver_event(
                        &inbox,
                        WorkerId::FIRST,
                        ActionEvent::Done {
                            outcome: outcome_to_driver(&outcome),
                            finish: Finish::Complete {
                                state: EntryState::Failed,
                                detail: Some(detail),
                                quarantine_path: None,
                            },
                            at_ms: Some(utc_to_ledger_time(Utc::now())),
                        },
                    );
                    return;
                }
                LoopOutcome::GateCancelled | LoopOutcome::TakenBack => return,
            }
        };

        // 1. Replacement already revealed into place (recorded or discovered via `revealing_to`).
        if entry.action != LibraryAction::Delete
            && let Some(revealed_path) = disk.revealed.as_deref()
        {
            if entry.revealed_path.is_none() {
                self.send_driver_event(
                    &inbox,
                    WorkerId::FIRST,
                    ActionEvent::Record {
                        record: RecordEdit::Revealed(revealed_path.to_string()),
                        ack: None,
                    },
                );
            }
            if let Some(qpath) = disk.quarantine.as_deref()
                && entry.quarantine_path.is_none()
            {
                self.send_driver_event(
                    &inbox,
                    WorkerId::FIRST,
                    ActionEvent::Record {
                        record: RecordEdit::Quarantined(qpath.to_string()),
                        ack: None,
                    },
                );
            }
            let detail = match disk.quarantine.as_deref() {
                None => {
                    format!("Reconciled after a restart: the replacement is in place at {revealed_path}.")
                }
                Some(qpath) => format!(
                    "Reconciled after a restart: the replacement is in place at {revealed_path} and the original is in quarantine at {qpath}."
                ),
            };
            let outcome = LibraryActionOutcome {
                new_path: Some(revealed_path.to_string()),
                quarantine_path: disk.quarantine.clone(),
                ..LibraryActionOutcome::said(LibraryActionState::Applied, detail.clone())
            };
            self.send_driver_event(
                &inbox,
                WorkerId::FIRST,
                ActionEvent::Done {
                    outcome: outcome_to_driver(&outcome),
                    finish: Finish::Complete {
                        state: EntryState::Applied,
                        detail: Some(detail),
                        quarantine_path: disk.quarantine,
                    },
                    at_ms: Some(utc_to_ledger_time(Utc::now())),
                },
            );
            return;
        }

        // 2. Quarantined original found (recorded or discovered via manifest `action_id`).
        if let Some(qpath) = disk.quarantine.as_deref() {
            if entry.quarantine_path.is_none() {
                self.send_driver_event(
                    &inbox,
                    WorkerId::FIRST,
                    ActionEvent::Record {
                        record: RecordEdit::Quarantined(qpath.to_string()),
                        ack: None,
                    },
                );
            }
            if entry.action == LibraryAction::Delete {
                let (state, entry_state, detail) = if disk.source_present {
                    (
                        LibraryActionState::Failed,
                        EntryState::Failed,
                        format!(
                            "Octo stopped partway. The file is back at its path and a copy is in quarantine at {qpath}."
                        ),
                    )
                } else {
                    (
                        LibraryActionState::Applied,
                        EntryState::Applied,
                        "Reconciled after a restart.".to_string(),
                    )
                };
                let outcome = LibraryActionOutcome {
                    quarantine_path: Some(qpath.to_string()),
                    ..LibraryActionOutcome::said(state, detail.clone())
                };
                self.send_driver_event(
                    &inbox,
                    WorkerId::FIRST,
                    ActionEvent::Done {
                        outcome: outcome_to_driver(&outcome),
                        finish: Finish::Complete {
                            state: entry_state,
                            detail: Some(detail),
                            quarantine_path: Some(qpath.to_string()),
                        },
                        at_ms: Some(utc_to_ledger_time(Utc::now())),
                    },
                );
                return;
            }

            if disk.source_present {
                let detail = format!(
                    "Octo stopped while replacing this track. A file is at the original path and the original is also in quarantine at {qpath}; compare them before removing either."
                );
                let outcome = LibraryActionOutcome {
                    quarantine_path: Some(qpath.to_string()),
                    ..LibraryActionOutcome::said(LibraryActionState::Failed, detail.clone())
                };
                self.send_driver_event(
                    &inbox,
                    WorkerId::FIRST,
                    ActionEvent::Done {
                        outcome: outcome_to_driver(&outcome),
                        finish: Finish::Complete {
                            state: EntryState::Failed,
                            detail: Some(detail),
                            quarantine_path: Some(qpath.to_string()),
                        },
                        at_ms: Some(utc_to_ledger_time(Utc::now())),
                    },
                );
                return;
            }

            let restored = self
                .restore_quarantined_file_unlocked(unlocked, targets, Some((&inbox, WorkerId::FIRST)), qpath)
                .await;
            if restored.moved
                && let Some(mappings) = restored.mappings.as_deref().filter(|m| !m.is_empty())
                && let Some(orig_path) = restored.quarantine_path.as_deref()
            {
                let mappings_owned = mappings.to_vec();
                let orig_owned = orig_path.to_string();
                let _ = self
                    .run_gated_parked(
                        unlocked,
                        targets,
                        Some((&inbox, WorkerId::FIRST)),
                        |_locks, passes| {
                            let library = Arc::clone(&self.library);
                            let mappings_owned = mappings_owned.clone();
                            let orig_owned = orig_owned.clone();
                            let child = passes.for_child();
                            Box::pin(async move {
                                library
                                    .restore_mappings_with_pass(&mappings_owned, &orig_owned, &child)
                                    .await
                                    .map_err(exit_from_anyhow)
                            })
                        },
                    )
                    .await;
            }
            let detail = if restored.moved {
                "Octo stopped while replacing this track. The original was put back.".to_string()
            } else {
                format!("Octo stopped while replacing this track. The original is in quarantine at {qpath}.")
            };
            let outcome = LibraryActionOutcome {
                quarantine_path: Some(qpath.to_string()),
                ..LibraryActionOutcome::said(LibraryActionState::Failed, detail.clone())
            };
            self.send_driver_event(
                &inbox,
                WorkerId::FIRST,
                ActionEvent::Done {
                    outcome: outcome_to_driver(&outcome),
                    finish: Finish::Complete {
                        state: EntryState::Failed,
                        detail: Some(detail),
                        quarantine_path: Some(qpath.to_string()),
                    },
                    at_ms: Some(utc_to_ledger_time(Utc::now())),
                },
            );
            return;
        }

        // 3. Nothing quarantined and nothing revealed.
        let has_source = entry.source_path.as_deref().is_some_and(|s| !s.is_empty());
        let nothing_happened = !has_source || disk.source_present || disk.moved_elsewhere;

        #[cfg(test)]
        let force_rerun = self.seams.lock().force_adopted_rerun;
        #[cfg(not(test))]
        let force_rerun = false;

        if nothing_happened && force_rerun {
            let pending = LibraryActionOutcome::new(LibraryActionState::Pending, None);
            self.send_driver_event(
                &inbox,
                WorkerId::FIRST,
                ActionEvent::Done {
                    outcome: outcome_to_driver(&pending),
                    finish: Finish::Rerun,
                    at_ms: None,
                },
            );
            return;
        }

        if nothing_happened && _guard.is_none() {
            let (state, entry_state, detail) = if entry.promised || entry.waiting_for_folder.is_some() {
                (
                    LibraryActionState::Skipped,
                    EntryState::Skipped,
                    Self::BUSY_TEXT.to_string(),
                )
            } else {
                (
                    LibraryActionState::Failed,
                    EntryState::Failed,
                    "Octo stopped before this action was applied; nothing was changed.".to_string(),
                )
            };
            let outcome = LibraryActionOutcome::said(state, detail.clone());
            self.send_driver_event(
                &inbox,
                WorkerId::FIRST,
                ActionEvent::Done {
                    outcome: outcome_to_driver(&outcome),
                    finish: Finish::Complete {
                        state: entry_state,
                        detail: Some(detail),
                        quarantine_path: None,
                    },
                    at_ms: Some(utc_to_ledger_time(Utc::now())),
                },
            );
            return;
        }

        if nothing_happened && input.current().rerun {
            let pending = LibraryActionOutcome::new(LibraryActionState::Pending, None);
            self.send_driver_event(
                &inbox,
                WorkerId::FIRST,
                ActionEvent::Done {
                    outcome: outcome_to_driver(&pending),
                    finish: Finish::Rerun,
                    at_ms: None,
                },
            );
            return;
        }

        let detail = if disk.source_present || !has_source {
            "Octo stopped before this action was applied; nothing was changed.".to_string()
        } else {
            format!(
                "Octo stopped partway through. The file is no longer at {}; check the quarantine folder.",
                entry.source_path.as_deref().unwrap_or("")
            )
        };
        let outcome = LibraryActionOutcome::said(LibraryActionState::Failed, detail.clone());
        self.send_driver_event(
            &inbox,
            WorkerId::FIRST,
            ActionEvent::Done {
                outcome: outcome_to_driver(&outcome),
                finish: Finish::Complete {
                    state: EntryState::Failed,
                    detail: Some(detail),
                    quarantine_path: None,
                },
                at_ms: Some(utc_to_ledger_time(Utc::now())),
            },
        );
    }

    async fn inspect_adopted_files(
        &self,
        unlocked: &mut Unlocked,
        targets: TargetSet,
        action_id: &ActionKey,
        entry: &LibraryActionEntry,
    ) -> LoopOutcome<AdoptedDiskState> {
        let gate = self.gate_parts().gate;
        let quarantine = Arc::clone(&self.quarantine);
        let resolver = Arc::clone(&self.resolver);
        let music_root = self.resolver.music_root();
        let entry = entry.clone();
        let action_id = action_id.clone();
        let mut state = ();
        gate.outer_loop(
            unlocked,
            targets,
            &GateCancel::none(),
            &mut state,
            |_locks, passes, _s| {
                let quarantine = Arc::clone(&quarantine);
                let resolver = Arc::clone(&resolver);
                let music_root = music_root.clone();
                let entry = entry.clone();
                let action_id = action_id.clone();
                let child = passes.for_child();
                Box::pin(async move {
                    let entry_for_fs = entry.clone();
                    let action_id_for_fs = action_id.clone();
                    let child_for_fs = child.for_child();
                    let (qpath, revealed, source_present) = gated_fs::run_blocking(move || {
                        let is_file_if_rooted = |path: &str| {
                            if matches!(
                                child_for_fs.roots().match_path(Path::new(path)),
                                crate::services::gate::gated_fs::RootMatch::Outside { .. }
                            ) {
                                return Ok(false);
                            }
                            match gated_fs::is_file(&child_for_fs, path) {
                                Ok(present) => Ok(present),
                                Err(GatedFsError::UnrootedRefused { .. }) => Ok(false),
                                Err(err) => Err(err),
                            }
                        };
                        let mut found_q: Option<String> = None;
                        let mut manifest: Option<QuarantineManifest> = None;

                        if let Some(recorded) =
                            entry_for_fs.quarantine_path.as_deref().filter(|p| !p.is_empty())
                            && is_file_if_rooted(recorded)?
                        {
                            found_q = Some(recorded.to_string());
                            manifest = quarantine
                                .read_note_with_pass(&child_for_fs, recorded)?
                                .ok()
                                .flatten();
                        } else if let Some(source) =
                            entry_for_fs.source_path.as_deref().filter(|p| !p.is_empty())
                            && let Some((discovered, note)) = find_quarantine_by_action_id_with_pass(
                                &quarantine,
                                &child_for_fs,
                                &music_root,
                                source,
                                action_id_for_fs.as_str(),
                                entry_for_fs.at_utc,
                            )?
                        {
                            found_q = Some(discovered);
                            manifest = Some(note);
                        }

                        let revealed = if entry_for_fs.action != LibraryAction::Delete {
                            if let Some(recorded) =
                                entry_for_fs.revealed_path.as_deref().filter(|p| !p.is_empty())
                                && is_file_if_rooted(recorded)?
                            {
                                Some(recorded.to_string())
                            } else if let Some(target) = manifest
                                .as_ref()
                                .and_then(|note| note.revealing_to.as_deref())
                                .filter(|p| !p.is_empty())
                                && is_file_if_rooted(target)?
                            {
                                Some(target.to_string())
                            } else {
                                None
                            }
                        } else {
                            None
                        };

                        let source_present =
                            match entry_for_fs.source_path.as_deref().filter(|p| !p.is_empty()) {
                                Some(source) => is_file_if_rooted(source)?,
                                None => false,
                            };

                        Ok((found_q, revealed, source_present))
                    })
                    .await
                    .map_err(gated_to_exit)?;

                    let moved_elsewhere = if qpath.is_none()
                        && revealed.is_none()
                        && !source_present
                        && entry.source_path.as_deref().is_some_and(|p| !p.is_empty())
                    {
                        resolver
                            .resolve_with_pass(&child, &entry.navidrome_id)
                            .await
                            .map_err(gated_to_exit)?
                            .is_some()
                    } else {
                        false
                    };

                    Ok(AdoptedDiskState {
                        quarantine: qpath,
                        revealed,
                        source_present,
                        moved_elsewhere,
                    })
                })
            },
        )
        .await
    }

    /// Re-run desk loop: drains `RerunAsked` requests and spawns one turn supervisor per request
    /// so a failing or panicking turn can never stop later re-runs.
    async fn run_rerun_desk(
        self: &Arc<Self>,
        unlocked: &mut Unlocked,
        mut rerun_rx: RootMailbox<RerunAsked>,
    ) {
        let app_token = self.gate_parts().gate.app_token().clone();
        let desk_stop = self.desk_stop.clone();
        loop {
            let received = {
                let (_unlocked_ref, beside) = unlocked.beside();
                tokio::select! {
                    biased;
                    _ = desk_stop.cancelled() => break,
                    _ = app_token.cancelled() => break,
                    item = rerun_rx.recv_beside(&beside) => item,
                }
            };
            match received {
                Ok(asked) => {
                    #[cfg(test)]
                    if let Some(hook) = self.seams.lock().on_rerun_asked.clone() {
                        hook(&asked.id, asked.worker);
                    }
                    let turn_sup = self.spawn_desk_turn_supervisor(asked);
                    self.register_supervisor(turn_sup);
                }
                Err(_) => break,
            }
        }
    }

    /// Supervises one re-run desk turn: keeps `reply` in the supervisor, spawns the turn task,
    /// and delivers `Refused` or `Go` (spawning worker 2 only after `Go` delivers) or drops
    /// `reply` unsent on panic/`Gone` so the driver enters its lost-reply path.
    fn spawn_desk_turn_supervisor(self: &Arc<Self>, asked: RerunAsked) -> RootHandle<()> {
        let executor = Arc::clone(self);
        let spawner = self.gate_parts().spawner;
        spawner.spawn_top(move |mut unlocked| async move {
            let RerunAsked {
                id,
                worker,
                reply,
                input,
                share,
            } = asked;
            let turn_exec = Arc::clone(&executor);
            let turn_handle = executor
                .gate_parts()
                .spawner
                .spawn_top(move |_turn_unlocked| async move {
                    turn_exec.run_desk_turn(id, worker, input, share).await
                });
            match turn_handle.wait(&mut unlocked).await {
                Ok(TurnOutcome::Refused { line }) => {
                    let _ = reply.send(RerunReply::Refused { line });
                }
                Ok(TurnOutcome::Go(parts)) => {
                    #[cfg(test)]
                    executor.run_stage_hook("desk_supervisor_before_go_send").await;

                    let Some(inbox_tx) = executor.joiners.inbox(&parts.action_id) else {
                        drop(parts);
                        return;
                    };
                    if reply.send(RerunReply::Go { worker: parts.worker }).is_err() {
                        drop(parts);
                        return;
                    }
                    let ended_guard = WorkerEndedGuard::new(inbox_tx.clone(), parts.worker);
                    let worker_sup = executor.spawn_worker_supervisor(
                        parts.action_id,
                        parts.worker,
                        inbox_tx,
                        parts.input,
                        Some(parts.share),
                        ended_guard,
                        parts.request,
                        parts.dry_run,
                    );
                    executor.register_supervisor(worker_sup);
                }
                Ok(TurnOutcome::Gone) | Err(_) => {
                    drop(reply);
                }
            }
        })
    }

    async fn run_desk_turn(
        &self,
        id: ActionKey,
        worker: WorkerId,
        input: RootSignal<WorkerInput>,
        share: BusyGuard,
    ) -> TurnOutcome {
        #[cfg(test)]
        self.run_stage_hook("desk_turn_start").await;

        let Answer::Entry(Some(ledger_entry)) = self.journal.query(Query::Entry(id.clone())) else {
            drop(share);
            return TurnOutcome::Gone;
        };
        let entry = ledger_to_entry(ledger_entry);
        let adopted = self.adopted_policy();
        let mut request = rebuild_rerun_request(&entry, &adopted);
        #[cfg(test)]
        let panic_in_gates = self.seams.lock().panic_in_desk_press_gates;

        let gate_result = self.joiners.check_gates_and_maybe_seal(
            &id,
            &adopted,
            request.action,
            &request.username,
            #[cfg(test)]
            panic_in_gates,
        );
        if gate_result.is_ok()
            && action_saves_outside(request.action)
            && let Err(refused) = outside_saves(&self.settings.current())
        {
            drop(share);
            return TurnOutcome::Refused {
                line: refused.words().to_owned(),
            };
        }
        match gate_result {
            Ok(policy) => {
                #[cfg(test)]
                self.run_stage_hook("desk_turn_after_gates").await;
                let dry_run = policy.rehearse();
                request.policy = policy;
                TurnOutcome::Go(WorkerParts {
                    action_id: id,
                    worker,
                    request,
                    input,
                    share,
                    dry_run,
                })
            }
            Err(refusal) => {
                let line = refusal.line(request.action, &request.journal_name, &request.username);
                // Drop worker 2's busy-guard share before replying so the driver's `freed`
                // barrier resolves before `Done(Skipped)` is published to any sealed joiner.
                drop(share);
                TurnOutcome::Refused { line }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn spawn_worker_supervisor(
        self: &Arc<Self>,
        action_id: ActionKey,
        worker_id: WorkerId,
        inbox_tx: MailboxSend<DriverMsg>,
        worker_input: RootSignal<WorkerInput>,
        worker_guard: Option<BusyGuard>,
        mut ended_guard: WorkerEndedGuard,
        request: LibraryActionRequest,
        dry_run: bool,
    ) -> RootHandle<()> {
        let executor = Arc::clone(self);
        let spawner = self.gate_parts().spawner;
        spawner.spawn_top(move |mut unlocked| async move {
            let worker_exec = Arc::clone(&executor);
            let worker_inbox = inbox_tx.clone();
            #[cfg(test)]
            if let Some(hook) = executor.seams.lock().on_worker_spawn.clone() {
                hook(&action_id, worker_id);
            }
            let worker_handle = executor
                .gate_parts()
                .spawner
                .spawn_top(move |mut w_unlocked| async move {
                    worker_exec
                        .run_worker_one(
                            &mut w_unlocked,
                            action_id,
                            worker_id,
                            worker_inbox,
                            worker_input,
                            worker_guard,
                            request,
                            dry_run,
                        )
                        .await;
                });
            let res = worker_handle.wait(&mut unlocked).await;
            let panicked = matches!(res, Err(RootEnded { panicked: true }));
            ended_guard.record_result(panicked);
            #[cfg(test)]
            if executor.seams.lock().panic_worker_supervisor_after_end {
                panic!("injected worker supervisor panic after worker end");
            }
            ended_guard.finish();
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_worker_one(
        self: &Arc<Self>,
        unlocked: &mut Unlocked,
        action_id: ActionKey,
        worker_id: WorkerId,
        inbox: MailboxSend<DriverMsg>,
        mut input: RootSignal<WorkerInput>,
        worker_guard: Option<BusyGuard>,
        request: LibraryActionRequest,
        dry_run: bool,
    ) {
        let _guard = worker_guard;
        // Song busy at open: never check a storage root; fetch tags from Navidrome only and finish.
        if _guard.is_none() {
            let tags = self.song_tags_for_busy(&request.navidrome_id).await;
            let title = tags.as_ref().map(|t| t.title.clone()).unwrap_or_default();
            let artist = tags.as_ref().map(|t| t.artist.clone()).unwrap_or_default();
            let album = tags.as_ref().map(|t| t.album.clone()).unwrap_or_default();
            let match_key = SongIdentity::match_key(&artist, &title);
            let facts = Facts {
                key: LibraryActionJournal::make_key(
                    request.action,
                    &request.navidrome_id,
                    &format!("busy:{}", action_id.as_str()),
                ),
                source_path: None,
                title,
                artist,
                album,
                match_key,
                resolution: None,
            };
            let outcome = LibraryActionOutcome::said(LibraryActionState::Skipped, Self::BUSY_TEXT);
            self.send_driver_event(
                &inbox,
                worker_id,
                ActionEvent::Done {
                    outcome: outcome_to_driver(&outcome),
                    finish: Finish::Rekey {
                        state: EntryState::Skipped,
                        facts,
                        detail: Some(String::from(Self::BUSY_TEXT)),
                    },
                    at_ms: Some(utc_to_ledger_time(Utc::now())),
                },
            );
            return;
        }

        // Wait for initial mappings load before running any file or mapping work.
        let _ = self.library.await_loaded(unlocked).await;

        let targets = if self.settings.current().family.enabled {
            TargetSet::both()
        } else {
            TargetSet::music_root()
        };
        let mut step_num: u64 = 0;

        // Pre-touch outer loop: check required roots and resolve the file holding no gated locks.
        let resolved = loop {
            #[cfg(test)]
            self.run_stage_hook("worker_before_gate_check").await;

            match self
                .resolve_for_action(
                    unlocked,
                    targets,
                    &request.navidrome_id,
                    matches!(request.scope, EditScope::PersonalOnly { .. }),
                )
                .await
            {
                LoopOutcome::Done(found) => break found,
                LoopOutcome::GateClosed(wait) => {
                    if worker_id != WorkerId::FIRST {
                        self.send_driver_event(
                            &inbox,
                            worker_id,
                            ActionEvent::Parked {
                                target: target_to_root(wait.target),
                                step: None,
                            },
                        );
                        let app_token = self.gate_parts().gate.app_token().clone();
                        let park = Park::new((), wait.ticket);
                        tokio::select! {
                            _ = park.wait() => {}
                            _ = app_token.cancelled() => return,
                        }
                        continue;
                    }
                    step_num += 1;
                    let step = Step::new(step_num);
                    self.send_driver_event(
                        &inbox,
                        worker_id,
                        ActionEvent::Parked {
                            target: target_to_root(wait.target),
                            step: Some(step),
                        },
                    );
                    match Self::await_verdict(unlocked, &mut input, step).await {
                        Some(VerdictGo::Park) => {
                            let app_token = self.gate_parts().gate.app_token().clone();
                            let park = Park::new((), wait.ticket);
                            tokio::select! {
                                _ = park.wait() => {}
                                _ = app_token.cancelled() => return,
                            }
                        }
                        Some(VerdictGo::Close) | Some(VerdictGo::Stop(_)) | None => return,
                        Some(VerdictGo::Go) => {}
                    }
                }
                LoopOutcome::JudgedError(err) => {
                    let detail = err.to_string();
                    let outcome = LibraryActionOutcome::said(LibraryActionState::Failed, detail.clone());
                    self.send_driver_event(
                        &inbox,
                        worker_id,
                        ActionEvent::Done {
                            outcome: outcome_to_driver(&outcome),
                            finish: Finish::Complete {
                                state: EntryState::Failed,
                                detail: Some(detail),
                                quarantine_path: None,
                            },
                            at_ms: Some(utc_to_ledger_time(Utc::now())),
                        },
                    );
                    return;
                }
                LoopOutcome::GateCancelled | LoopOutcome::TakenBack => return,
            }
        };

        let Some((resolved, initial_last_write)) = resolved else {
            let detail = "Could not work out which file this is, so nothing was touched.";
            let outcome = LibraryActionOutcome::said(LibraryActionState::Unresolved, detail);
            let facts = Facts {
                key: LibraryActionJournal::make_key(request.action, &request.navidrome_id, "unresolved"),
                ..Facts::default()
            };
            self.send_driver_event(
                &inbox,
                worker_id,
                ActionEvent::Done {
                    outcome: outcome_to_driver(&outcome),
                    finish: Finish::Rekey {
                        state: EntryState::Unresolved,
                        facts,
                        detail: Some(detail.to_string()),
                    },
                    at_ms: Some(utc_to_ledger_time(Utc::now())),
                },
            );
            return;
        };
        if let Err(reason) = self.check_scope(&request.scope, &resolved).await {
            let outcome = LibraryActionOutcome::said(LibraryActionState::Skipped, reason);
            self.send_driver_event(
                &inbox,
                worker_id,
                ActionEvent::Done {
                    outcome: outcome_to_driver(&outcome),
                    finish: Finish::Forget,
                    at_ms: Some(utc_to_ledger_time(Utc::now())),
                },
            );
            return;
        }

        if let Some(why) = self
            .gate_parts()
            .gate
            .keeps_file(Path::new(&resolved.absolute_path))
        {
            let outcome = LibraryActionOutcome::coded(
                LibraryActionState::Skipped,
                why,
                Some(LibraryActionCodes::KEPT_ELSEWHERE),
            );
            self.send_driver_event(
                &inbox,
                worker_id,
                ActionEvent::Done {
                    outcome: outcome_to_driver(&outcome),
                    finish: Finish::Forget,
                    at_ms: Some(utc_to_ledger_time(Utc::now())),
                },
            );
            return;
        }

        // Wrong lyrics / Wrong cover: one entry per press, never "already done".
        if request.action.leaves_the_audio() {
            self.run_answer_worker(
                unlocked,
                targets,
                &inbox,
                worker_id,
                &mut input,
                &mut step_num,
                &request,
                &resolved,
                dry_run,
            )
            .await;
            return;
        }

        let mut fingerprint = LibraryActionJournal::fingerprint(resolved.size_bytes, initial_last_write);
        if request.picked {
            fingerprint.push_str(PICK_SUFFIX);
        }
        if self
            .journal
            .already_applied(request.action, &request.navidrome_id, &fingerprint)
        {
            let outcome = LibraryActionOutcome::said(LibraryActionState::Skipped, "Already done.");
            self.send_driver_event(
                &inbox,
                worker_id,
                ActionEvent::Done {
                    outcome: outcome_to_driver(&outcome),
                    finish: Finish::Forget,
                    at_ms: Some(utc_to_ledger_time(Utc::now())),
                },
            );
            return;
        }

        let key = LibraryActionJournal::make_key(request.action, &request.navidrome_id, &fingerprint);
        let facts = resolved_facts(&key, &resolved);

        if dry_run {
            let detail = format!(
                "Rehearsal: would {} {}",
                describe(request.action),
                resolved.absolute_path
            );
            info!(
                "Library action {} by {} (DRY RUN): would {} {}",
                action_name(request.action),
                request.username,
                describe(request.action),
                resolved.absolute_path
            );
            let outcome = LibraryActionOutcome::said(LibraryActionState::Rehearsed, detail.clone());
            self.send_driver_event(
                &inbox,
                worker_id,
                ActionEvent::Done {
                    outcome: outcome_to_driver(&outcome),
                    finish: Finish::Rekey {
                        state: EntryState::Rehearsed,
                        facts,
                        detail: Some(detail),
                    },
                    at_ms: Some(utc_to_ledger_time(Utc::now())),
                },
            );
            return;
        }

        if matches!(
            request.action,
            LibraryAction::BetterQuality | LibraryAction::WrongSong | LibraryAction::WrongVersion
        ) {
            let sources = self.sources_for(request.action, request.only_source).await;
            let replacing = request.action != LibraryAction::BetterQuality;
            if sources.is_empty() && (replacing || self.waiting_for_soulseek().await) {
                let out = match &self.sources {
                    Some(sources) => sources.waiting_for().await,
                    None => None,
                };
                let outcome = match out {
                    Some(SourcesOut::MornyeCheck(pause)) => LibraryActionOutcome {
                        mornye_wait: Some(Box::new(pause.clone())),
                        ..LibraryActionOutcome::coded(
                            LibraryActionState::Failed,
                            mornye_wait_text(&pause),
                            Some(LibraryActionCodes::MORNYE_CHECK),
                        )
                    },
                    Some(SourcesOut::Mornye) => LibraryActionOutcome::coded(
                        LibraryActionState::Failed,
                        MORNYE_OUT_TEXT,
                        Some(LibraryActionCodes::MORNYE_OUT),
                    ),
                    _ => LibraryActionOutcome::coded(
                        LibraryActionState::Failed,
                        OFFLINE_TEXT,
                        Some(LibraryActionCodes::SOULSEEK_OFFLINE),
                    ),
                };
                self.send_driver_event(
                    &inbox,
                    worker_id,
                    ActionEvent::Done {
                        outcome: outcome_to_driver(&outcome),
                        finish: Finish::Forget,
                        at_ms: Some(utc_to_ledger_time(Utc::now())),
                    },
                );
                return;
            }
            if sources.is_empty() {
                let outcome = LibraryActionOutcome::said(
                    LibraryActionState::Failed,
                    "Better quality has no source set up: it needs slskd or Lidarr.",
                );
                self.send_driver_event(
                    &inbox,
                    worker_id,
                    ActionEvent::Done {
                        outcome: outcome_to_driver(&outcome),
                        finish: Finish::Forget,
                        at_ms: Some(utc_to_ledger_time(Utc::now())),
                    },
                );
                return;
            }
        }

        // Read the winning credential from the seat before touching files.
        let seat_credential = self
            .joiners
            .credential(&action_id)
            .or_else(|| request.credential.clone());
        let star_request = LibraryActionRequest {
            credential: seat_credential.clone(),
            ..request.clone()
        };
        let carry_star = self.was_starred_by_requester(&star_request).await;

        // Pre-touch gate: driver extends busy guard with BusyKey::Path and persists the pending
        // entry to disk before returning Go.
        step_num += 1;
        let touch_step = Step::new(step_num);
        self.send_driver_event(
            &inbox,
            worker_id,
            ActionEvent::Touched {
                facts,
                kind: TouchKind::File,
                step: touch_step,
            },
        );
        match Self::await_verdict(unlocked, &mut input, touch_step).await {
            Some(VerdictGo::Go) => {}
            Some(VerdictGo::Stop(_)) | Some(VerdictGo::Close) | Some(VerdictGo::Park) | None => {
                return;
            }
        }

        #[cfg(test)]
        self.run_stage_hook("worker_after_touch").await;

        if let Some(spec) = &request.fix_spec {
            self.journal
                .set_fix_id(&key, Some(action_id.as_str()), &spec.fix_id);
        }

        let (music_root, targets) = match &request.edit_scope {
            Some(EditScope::PersonalOnly { root, .. }) => (root.clone(), TargetSet::both()),
            _ => {
                let resolved_root = self
                    .pool
                    .get()
                    .and_then(|pool| {
                        let full = get_full_path(&resolved.absolute_path);
                        pool.member_roots()
                            .into_iter()
                            .find(|member| is_inside(&full, member))
                    })
                    .unwrap_or_else(|| self.resolver.music_root());
                let resolved_targets = if self.pool.get().is_some_and(|pool| {
                    let members = pool.members_root();
                    !members.is_empty() && is_inside(&get_full_path(&resolved.absolute_path), &members)
                }) {
                    TargetSet::both()
                } else {
                    targets
                };
                (resolved_root, resolved_targets)
            }
        };
        let outcome;
        let mut replaced: Option<Replaced> = None;
        let quarantine_path: Option<String>;

        if request.action == LibraryAction::Delete {
            let _scan_hold = self.rescan.get().map(LibraryRescan::hold);
            match self
                .execute_delete_move(
                    unlocked,
                    targets,
                    &action_id,
                    worker_id,
                    &inbox,
                    &request,
                    &resolved,
                    &music_root,
                )
                .await
            {
                Ok((del_outcome, del_quarantine)) => {
                    outcome = del_outcome;
                    quarantine_path = del_quarantine;
                }
                Err(err) => {
                    let detail = err.to_string();
                    let outcome = LibraryActionOutcome::said(LibraryActionState::Failed, detail.clone());
                    self.send_driver_event(
                        &inbox,
                        worker_id,
                        ActionEvent::Done {
                            outcome: outcome_to_driver(&outcome),
                            finish: Finish::Complete {
                                state: EntryState::Failed,
                                detail: Some(detail),
                                quarantine_path: None,
                            },
                            at_ms: Some(utc_to_ledger_time(Utc::now())),
                        },
                    );
                    return;
                }
            }
        } else {
            let done = self
                .reacquire_with_driver(
                    unlocked,
                    targets,
                    &action_id,
                    worker_id,
                    &inbox,
                    &star_request,
                    &resolved,
                    &music_root,
                    initial_last_write,
                )
                .await;
            outcome = done.outcome.clone();
            quarantine_path = done.quarantine_path.clone();
            replaced = Some(done);
        }

        if outcome.state == LibraryActionState::Applied
            && let Some(notices) = &self.notices
        {
            notices.mark_acted(&request.navidrome_id);
        }

        let arrived = replaced.as_ref().and_then(|r| r.arrived.clone());
        let new_path = replaced.and_then(|r| r.new_path);

        if outcome.state == LibraryActionState::Applied
            && let Some(new_path_for_tail) = new_path.clone()
        {
            let executor = Arc::clone(self);
            let (tail_request, original, tail_key) = (star_request, resolved.clone(), key.clone());
            let spawner = self.gate_parts().spawner;
            let _ = spawner.spawn_top(move |mut tail_unlocked| async move {
                executor
                    .confirm_history_kept_unlocked(
                        &mut tail_unlocked,
                        &tail_request,
                        &original,
                        &new_path_for_tail,
                        &tail_key,
                        carry_star,
                    )
                    .await;
                if let Some(song) = tail_request.anyway.as_ref().filter(|song| song.retitle) {
                    executor
                        .retitle_unlocked(
                            &mut tail_unlocked,
                            &original,
                            &new_path_for_tail,
                            song,
                            arrived.as_ref(),
                        )
                        .await;
                }
            });
        }

        let final_outcome = LibraryActionOutcome {
            new_path,
            quarantine_path: quarantine_path.clone(),
            ..outcome
        };
        let finish_state = StoredActionState::from_outcome(final_outcome.state)
            .map(StoredActionState::to_entry_state)
            .unwrap_or(EntryState::Failed);
        self.send_driver_event(
            &inbox,
            worker_id,
            ActionEvent::Done {
                outcome: outcome_to_driver(&final_outcome),
                finish: Finish::Complete {
                    state: finish_state,
                    detail: final_outcome.detail.clone(),
                    quarantine_path,
                },
                at_ms: Some(utc_to_ledger_time(Utc::now())),
            },
        );
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_answer_worker(
        self: &Arc<Self>,
        unlocked: &mut Unlocked,
        targets: TargetSet,
        inbox: &MailboxSend<DriverMsg>,
        worker_id: WorkerId,
        input: &mut RootSignal<WorkerInput>,
        step_num: &mut u64,
        request: &LibraryActionRequest,
        resolved: &ResolvedSongFile,
        dry_run: bool,
    ) {
        let key = LibraryActionJournal::make_key(
            request.action,
            &request.navidrome_id,
            &format!("answer:{}", dotnet_ticks(Utc::now())),
        );
        let facts = resolved_facts(&key, resolved);

        if dry_run {
            let detail = format!(
                "Rehearsal: would {} {}",
                describe(request.action),
                resolved.absolute_path
            );
            let outcome = LibraryActionOutcome::said(LibraryActionState::Rehearsed, detail.clone());
            self.send_driver_event(
                inbox,
                worker_id,
                ActionEvent::Done {
                    outcome: outcome_to_driver(&outcome),
                    finish: Finish::Rekey {
                        state: EntryState::Rehearsed,
                        facts,
                        detail: Some(detail),
                    },
                    at_ms: Some(utc_to_ledger_time(Utc::now())),
                },
            );
            return;
        }

        *step_num += 1;
        let touch_step = Step::new(*step_num);
        self.send_driver_event(
            inbox,
            worker_id,
            ActionEvent::Touched {
                facts,
                kind: TouchKind::Answer,
                step: touch_step,
            },
        );
        match Self::await_verdict(unlocked, input, touch_step).await {
            Some(VerdictGo::Go) => {}
            Some(VerdictGo::Stop(_)) | Some(VerdictGo::Close) | Some(VerdictGo::Park) | None => {
                return;
            }
        }

        #[cfg(test)]
        self.run_stage_hook("worker_after_answer_touch").await;

        let Some(answers) = &self.answers else {
            let outcome = LibraryActionOutcome::said(
                LibraryActionState::Skipped,
                "This server cannot change lyrics or covers.",
            );
            self.send_driver_event(
                inbox,
                worker_id,
                ActionEvent::Done {
                    outcome: outcome_to_driver(&outcome),
                    finish: Finish::Forget,
                    at_ms: Some(utc_to_ledger_time(Utc::now())),
                },
            );
            return;
        };

        let outcome = match request.action {
            LibraryAction::WrongLyrics => {
                self.wrong_lyrics_unlocked(
                    unlocked,
                    targets,
                    inbox,
                    worker_id,
                    answers,
                    request,
                    resolved,
                    &request.scope,
                )
                .await
            }
            LibraryAction::WrongCover => {
                self.wrong_cover_unlocked(
                    unlocked,
                    targets,
                    inbox,
                    worker_id,
                    answers,
                    resolved,
                    &request.scope,
                )
                .await
            }
            _ => unreachable!("leaves_the_audio only matches WrongLyrics and WrongCover"),
        };
        if outcome.state == LibraryActionState::Applied
            && let Some(notices) = &self.notices
        {
            notices.mark_acted(&request.navidrome_id);
        }
        let finish_state = StoredActionState::from_outcome(outcome.state)
            .map(StoredActionState::to_entry_state)
            .unwrap_or(EntryState::Failed);
        self.send_driver_event(
            inbox,
            worker_id,
            ActionEvent::Done {
                outcome: outcome_to_driver(&outcome),
                finish: Finish::Complete {
                    state: finish_state,
                    detail: outcome.detail.clone(),
                    quarantine_path: None,
                },
                at_ms: Some(utc_to_ledger_time(Utc::now())),
            },
        );
    }

    /// Resolves `navidrome_id` and its last-write ticks under `PlacementGate::outer_loop` using
    /// `resolve_with_pass` and `last_write_ticks_with_pass` so closed roots return
    /// `LoopOutcome::GateClosed(WaitAnswer)` holding no locks. Under a personal-only scope the
    /// file is never guessed from tags across libraries.
    async fn resolve_for_action(
        &self,
        unlocked: &mut Unlocked,
        targets: TargetSet,
        navidrome_id: &str,
        personal_only: bool,
    ) -> LoopOutcome<Option<(ResolvedSongFile, i64)>> {
        let gate = self.gate_parts().gate;
        let resolver = Arc::clone(&self.resolver);
        let id = navidrome_id.to_string();
        let mut state = ();
        gate.outer_loop(
            unlocked,
            targets,
            &GateCancel::none(),
            &mut state,
            |_locks, passes, _s| {
                let resolver = Arc::clone(&resolver);
                let id = id.clone();
                let child = passes.for_child();
                Box::pin(async move {
                    let found = if personal_only {
                        resolver
                            .resolve_legs_with_pass(&child, &id)
                            .await
                            .map(|legs| legs.found)
                    } else {
                        resolver.resolve_with_pass(&child, &id).await
                    };
                    let Some(resolved) = found.map_err(gated_to_exit)? else {
                        return Ok(None);
                    };
                    let path = resolved.absolute_path.clone();
                    let ticks = gated_fs::run_blocking(move || last_write_ticks_with_pass(&child, &path))
                        .await
                        .map_err(gated_to_exit)?;
                    Ok(Some((resolved, ticks)))
                })
            },
        )
        .await
    }

    /// Reads song tags from Navidrome for a busy-skip record without checking any storage root or
    /// stating any file on disk.
    async fn song_tags_for_busy(&self, navidrome_id: &str) -> Option<SongTags> {
        let seam = self.seams.lock().song_tags.clone();
        if let Some(lookup) = seam {
            return lookup(navidrome_id.to_string()).await;
        }
        for entry in self.journal.recent(64) {
            if entry.navidrome_id == navidrome_id && (!entry.title.is_empty() || !entry.artist.is_empty()) {
                return Some(SongTags {
                    title: entry.title,
                    artist: entry.artist,
                    album: entry.album,
                });
            }
        }
        self.resolver
            .song_tags(navidrome_id)
            .await
            .map(|(title, artist, album)| SongTags { title, artist, album })
    }

    /// Runs a gated closure inside `PlacementGate::outer_loop`, parking on closed roots until the
    /// root recovers or the app shuts down. When `driver` is `Some`, notifies the action driver
    /// with `ActionEvent::Parked` (`step: None`) before parking so the driver tracks the parked
    /// root.
    async fn run_gated_parked<T, F>(
        &self,
        unlocked: &mut Unlocked,
        targets: TargetSet,
        driver: Option<(&MailboxSend<DriverMsg>, WorkerId)>,
        mut body: F,
    ) -> anyhow::Result<T>
    where
        F: for<'l, 'p> FnMut(
            crate::services::gate::LocksRef<'l>,
            &'p PassSet,
        ) -> BoxFuture<'l, Result<T, Exit>>,
    {
        let gate = self.gate_parts().gate;
        let app_token = gate.app_token().clone();
        let mut state = ();
        loop {
            match gate
                .outer_loop(
                    unlocked,
                    targets,
                    &GateCancel::none(),
                    &mut state,
                    |locks, passes, _s| body(locks, passes),
                )
                .await
            {
                LoopOutcome::Done(value) => return Ok(value),
                LoopOutcome::GateClosed(wait) => {
                    if let Some((inbox, worker_id)) = driver {
                        self.send_driver_event(
                            inbox,
                            worker_id,
                            ActionEvent::Parked {
                                target: target_to_root(wait.target),
                                step: None,
                            },
                        );
                    }
                    let park = Park::new((), wait.ticket);
                    tokio::select! {
                        _ = park.wait() => {}
                        () = app_token.cancelled() => {
                            return Err(anyhow::anyhow!("shutdown while waiting for folder"));
                        }
                    }
                }
                LoopOutcome::JudgedError(err) => return Err(err),
                LoopOutcome::GateCancelled | LoopOutcome::TakenBack => {
                    return Err(anyhow::anyhow!("cancelled while waiting for folder"));
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_delete_move(
        &self,
        unlocked: &mut Unlocked,
        targets: TargetSet,
        action_id: &ActionKey,
        worker_id: WorkerId,
        inbox: &MailboxSend<DriverMsg>,
        request: &LibraryActionRequest,
        resolved: &ResolvedSongFile,
        music_root: &str,
    ) -> anyhow::Result<(LibraryActionOutcome, Option<String>)> {
        let driver = Some((inbox, worker_id));
        // A pooled Family link is separated from the pool first, so the trash takes a real file
        // and another member's shared copy is neither deleted nor broken.
        let song_path = [resolved.absolute_path.clone()];
        if let Err(refused) = self
            .detach_paths_for_edit(unlocked, targets, driver, &song_path, &request.scope, "file")
            .await
        {
            let detail = if refused.state == LibraryActionState::Skipped {
                "The song is still a symbolic link, so it was left untouched.".to_string()
            } else {
                refused.detail.unwrap_or_default()
            };
            return Ok((
                LibraryActionOutcome::said(LibraryActionState::Failed, detail),
                None,
            ));
        }
        let moved = self
            .run_gated_parked(unlocked, targets, driver, |locks, passes| {
                let quarantine = Arc::clone(&self.quarantine);
                let resolved = resolved.clone();
                let music_root = music_root.to_string();
                let action = request.action;
                let username = request.username.clone();
                let action_id_str = action_id.as_str().to_string();
                let child = passes.for_child();
                Box::pin(async move {
                    let _share = locks.write_share().await;
                    gated_fs::run_blocking(move || {
                        quarantine.move_file_with_sidecars_with_pass(
                            &child,
                            &resolved,
                            &music_root,
                            action,
                            &username,
                            true,
                            Some(action_id_str.as_str()),
                        )
                    })
                    .await
                    .map_err(gated_to_exit)
                })
            })
            .await?;
        if !moved.moved {
            return Ok((
                LibraryActionOutcome::new(LibraryActionState::Failed, moved.error),
                None,
            ));
        }
        let quarantine_path = moved.quarantine_path;
        if let Some(trashed) = quarantine_path.as_deref() {
            let (event, ack_wait) = ActionEvent::with_ack(RecordEdit::Quarantined(trashed.to_string()));
            self.send_driver_event(inbox, worker_id, event);
            if ack_wait.wait().await == AckAnswer::NotSaved {
                let put_back = self
                    .restore_quarantined_file_unlocked(unlocked, targets, driver, trashed)
                    .await;
                if put_back.moved {
                    return Ok((
                        LibraryActionOutcome::said(
                            LibraryActionState::Failed,
                            "Could not write the action journal, so the file was put back.",
                        ),
                        None,
                    ));
                }
                return Ok((
                    LibraryActionOutcome::said(
                        LibraryActionState::Failed,
                        format!(
                            "Could not write the action journal, and could not put the file back ({}).",
                            put_back.error.unwrap_or_default()
                        ),
                    ),
                    quarantine_path,
                ));
            }
        }
        let forgotten = self
            .run_gated_parked(unlocked, targets, driver, |_locks, passes| {
                let library = Arc::clone(&self.library);
                let path = resolved.absolute_path.clone();
                let child = passes.for_child();
                Box::pin(async move {
                    library
                        .forget_mapping_with_pass(&path, &child)
                        .await
                        .map_err(exit_from_anyhow)
                })
            })
            .await?;
        if let Some(trashed) = quarantine_path.as_deref()
            && !forgotten.is_empty()
        {
            let _ = self
                .run_gated_parked(unlocked, targets, driver, |_locks, passes| {
                    let quarantine = Arc::clone(&self.quarantine);
                    let trashed = trashed.to_string();
                    let forgotten = forgotten.clone();
                    let child = passes.for_child();
                    Box::pin(async move {
                        gated_fs::run_blocking(move || {
                            quarantine.record_mappings_with_pass(&child, &trashed, &forgotten)
                        })
                        .await
                        .map_err(gated_to_exit)
                    })
                })
                .await;
        }
        let outcome = LibraryActionOutcome::said(
            LibraryActionState::Applied,
            if request.only_a_copy {
                "Removed this copy. The song stays in the library."
            } else {
                "Removed. It will not be downloaded again."
            },
        );
        Ok((outcome, quarantine_path))
    }

    #[cfg(test)]
    fn restore_quarantined_file(&self, quarantine_path: &str) -> QuarantineResult {
        #[cfg(test)]
        if let Some(hook) = self.seams.lock().on_restore.clone() {
            hook(quarantine_path);
        }
        self.quarantine.restore(quarantine_path, None)
    }

    pub(crate) async fn restore_quarantined_file_unlocked(
        &self,
        unlocked: &mut Unlocked,
        targets: TargetSet,
        driver: Option<(&MailboxSend<DriverMsg>, WorkerId)>,
        quarantine_path: &str,
    ) -> QuarantineResult {
        #[cfg(test)]
        if let Some(hook) = self.seams.lock().on_restore.clone() {
            hook(quarantine_path);
        }
        match self
            .run_gated_parked(unlocked, targets, driver, |locks, passes| {
                let quarantine = Arc::clone(&self.quarantine);
                let qpath = quarantine_path.to_string();
                let child = passes.for_child();
                Box::pin(async move {
                    let _share = locks.write_share().await;
                    gated_fs::run_blocking(move || quarantine.restore_with_pass(&child, &qpath, None))
                        .await
                        .map_err(gated_to_exit)
                })
            })
            .await
        {
            Ok(result) => result,
            Err(err) => QuarantineResult {
                moved: false,
                quarantine_path: None,
                error: Some(err.to_string()),
                mappings: None,
            },
        }
    }

    async fn check_personal_paths(&self, paths: Vec<String>, scope: &EditScope) -> Result<(), &'static str> {
        let EditScope::PersonalOnly { user, root, .. } = scope else {
            return Ok(());
        };
        let user = user.clone();
        let root = root.clone();
        let pool = self.pool.get().cloned();
        tokio::task::spawn_blocking(move || {
            let pool_ref = pool.as_deref();
            for path in &paths {
                check_canonical_personal_scope(path, &user, &root, pool_ref)?;
            }
            Ok(())
        })
        .await
        .unwrap_or(Err(crate::services::library::OWNER_ONLY_SHARED))
    }

    /// Separates each of `paths` that is a Family pool link from the pool, through the gate, and
    /// refuses to change any path that is still a symbolic link afterwards.
    async fn detach_paths_for_edit(
        &self,
        unlocked: &mut Unlocked,
        targets: TargetSet,
        driver: Option<(&MailboxSend<DriverMsg>, WorkerId)>,
        paths: &[String],
        scope: &EditScope,
        what: &str,
    ) -> Result<(), LibraryActionOutcome> {
        let pool = self.pool.get().cloned();
        let personal_user = match scope {
            EditScope::PersonalOnly { user, .. } => Some(user.clone()),
            EditScope::Any => None,
        };
        let detached = self
            .run_gated_parked(unlocked, targets, driver, |locks, passes| {
                let pool = pool.clone();
                let personal_user = personal_user.clone();
                let paths = paths.to_vec();
                let passes = passes.for_child();
                Box::pin(async move {
                    let passes = &passes;
                    if let Some(pool) = &pool {
                        for path in &paths {
                            let child = passes.for_child();
                            let lookup = Arc::clone(pool);
                            let user = personal_user.clone();
                            let at = path.clone();
                            let pooled = gated_fs::run_blocking(move || match user.as_deref() {
                                Some(user) => lookup
                                    .is_pooled_for_with_pass(&child, user, &at)
                                    .map(|found| found.map(|pool_path| (user.to_string(), pool_path))),
                                None => lookup.pooled_owner_of_with_pass(&child, &at),
                            })
                            .await
                            .map_err(gated_to_exit)?;
                            if let Some((owner, pool_path)) = pooled {
                                pool.detach_for_edit_in_part(locks, passes, &pool_path, &owner)
                                    .await?;
                            }
                        }
                    }
                    for path in &paths {
                        let child = passes.for_child();
                        let at = path.clone();
                        let linked = gated_fs::run_blocking(move || match gated_fs::lstat(&child, &at) {
                            Ok(stat) => Ok(stat.is_symlink()),
                            Err(err) if err.is_not_found() => Ok(false),
                            Err(err) => Err(err),
                        })
                        .await
                        .map_err(gated_to_exit)?;
                        if linked {
                            return Ok(Some(path.clone()));
                        }
                    }
                    Ok(None)
                })
            })
            .await;
        match detached {
            Ok(None) => Ok(()),
            Ok(Some(path)) => {
                warn!("Refusing to modify symlink {path} while replacing {what}");
                Err(LibraryActionOutcome::said(
                    LibraryActionState::Skipped,
                    OWNER_ONLY_SHARED,
                ))
            }
            Err(err) => {
                warn!("Could not detach from the family pool before replacing {what}: {err}");
                Err(LibraryActionOutcome::said(
                    LibraryActionState::Failed,
                    format!(
                        "Could not separate this song from the family pool, so its {what} was left as it is."
                    ),
                ))
            }
        }
    }

    /// [`Self::detach_paths_for_edit`] on a root of its own, for a caller outside an action run.
    async fn detach_paths_for_edit_rooted(
        &self,
        paths: &[String],
        scope: &EditScope,
        what: &str,
    ) -> Result<(), LibraryActionOutcome> {
        let targets = if self.settings.current().family.enabled {
            TargetSet::both()
        } else {
            TargetSet::music_root()
        };
        let gate = self.gate_parts().gate;
        gate.run_root(|mut unlocked| async move {
            self.detach_paths_for_edit(&mut unlocked, targets, None, paths, scope, what)
                .await
        })
        .await
    }

    /// Turns down the lyrics the song shows now (its pin, or what the lookup would show) and
    /// shows the next source's, pinned so every player gets them. Under `EditScope::PersonalOnly`,
    /// checks canonical scope on audio + sidecars, detaches pooled files before writing, and pins
    /// strictly by Navidrome `song_id` so global `(artist, title)` pins are never mutated.
    #[allow(clippy::too_many_arguments)]
    async fn wrong_lyrics_unlocked(
        &self,
        unlocked: &mut Unlocked,
        targets: TargetSet,
        inbox: &MailboxSend<DriverMsg>,
        worker_id: WorkerId,
        answers: &SongAnswers,
        request: &LibraryActionRequest,
        resolved: &ResolvedSongFile,
        scope: &EditScope,
    ) -> LibraryActionOutcome {
        let id = request.navidrome_id.as_str();
        let (artist, title) = (resolved.artist.as_str(), resolved.title.as_str());
        let personal_only = matches!(scope, EditScope::PersonalOnly { .. });
        let audio = Path::new(&resolved.absolute_path);
        let stem = crate::services::lyrics::song_lyrics::stem(audio);
        let mut lrc_os = stem.as_os_str().to_os_string();
        lrc_os.push(".lrc");
        let lrc_path = PathBuf::from(lrc_os).to_string_lossy().into_owned();
        let mut txt_os = stem.as_os_str().to_os_string();
        txt_os.push(".txt");
        let txt_path = PathBuf::from(txt_os).to_string_lossy().into_owned();

        let inspected = self
            .run_gated_parked(unlocked, targets, Some((inbox, worker_id)), |_locks, passes| {
                let sidecars = Arc::clone(&answers.sidecars);
                let audio = audio.to_path_buf();
                let known_duration = resolved.duration_seconds;
                let beside = [lrc_path.clone(), txt_path.clone()];
                let child = passes.for_child();
                Box::pin(async move {
                    gated_fs::run_blocking(move || {
                        let duration = match known_duration {
                            Some(d) => Some(d),
                            None => sidecars.duration_seconds_with_pass(&child, &audio)?,
                        };
                        let has = sidecars.song_lyrics_with_pass(&child, &audio)?;
                        let mut present = Vec::new();
                        for sidecar in beside {
                            match gated_fs::lstat(&child, &sidecar) {
                                Ok(_) => present.push(sidecar),
                                Err(err) if err.is_not_found() => {}
                                Err(err) => return Err(err),
                            }
                        }
                        Ok((duration, has, present))
                    })
                    .await
                    .map_err(gated_to_exit)
                })
            })
            .await;
        let (duration, has, present) = match inspected {
            Ok(found) => found,
            Err(err) => {
                return LibraryActionOutcome::said(
                    LibraryActionState::Failed,
                    format!("Could not read the song's lyrics right now: {err}"),
                );
            }
        };

        let mut scoped_paths = vec![resolved.absolute_path.clone()];
        scoped_paths.extend(present);
        if let Err(reason) = self.check_personal_paths(scoped_paths.clone(), scope).await {
            return LibraryActionOutcome::said(LibraryActionState::Skipped, reason);
        }

        let query = LyricsQuery::new(
            artist,
            title,
            Some(resolved.album.clone()).filter(|album| !album.trim().is_empty()),
            duration,
        );
        let (own, octos_own) = (has.timing, has.octos);
        let ct = CancellationToken::new();
        let unanswered =
            || LibraryActionOutcome::said(LibraryActionState::Failed, Self::NO_LYRICS_ANSWER_TEXT);

        let mut skip = answers.rejections.rejected_lyrics(id);
        let mut turned_down: Vec<String> = Vec::new();
        let current_pin = if personal_only {
            answers.choices.pin_for(id)
        } else {
            answers.choices.pin_for_song(id, Some(artist), Some(title))
        };
        match current_pin {
            Some(pin) if pin.is_hidden() => {}
            Some(pin) => {
                turned_down.push(pin.choice);
                if octos_own {
                    turned_down.push(MetadataSettings::SONG_LYRICS_SOURCE.to_string());
                }
            }
            None => {
                let now = answers.lyrics.find_skipping(&query, &ct, own, &skip).await;
                if now.transient {
                    return unanswered();
                }
                match now.result {
                    Some(shown) if shown.is_songs_own() => {
                        turned_down.push(MetadataSettings::SONG_LYRICS_SOURCE.to_string());
                        if octos_own {
                            let found = answers
                                .lyrics
                                .find_skipping(&query, &ct, LyricsTiming::None, &skip)
                                .await;
                            if found.transient {
                                return unanswered();
                            }
                            turned_down.extend(found.result.and_then(|found| found.candidate_id));
                        }
                    }
                    Some(shown) => turned_down.extend(shown.candidate_id),
                    None => {}
                }
            }
        }
        skip.extend(turned_down.iter().cloned());

        let next = answers.lyrics.find_skipping(&query, &ct, own, &skip).await;
        if next.transient {
            return unanswered();
        }
        for candidate in &turned_down {
            if !answers.rejections.reject_lyrics_async(id, candidate).await {
                return LibraryActionOutcome::said(
                    LibraryActionState::Failed,
                    "Could not write down the rejected lyrics, so nothing was changed.",
                );
            }
        }

        let who = Some(request.username.as_str());
        let (pin_artist, pin_title) = if personal_only {
            (None, None)
        } else {
            (Some(artist), Some(title))
        };
        let mut next = next.result;
        for _ in 0..4 {
            match next.take() {
                Some(own) if own.is_songs_own() => {
                    answers.choices.clear_song_async(id, pin_artist, pin_title).await;
                    return LibraryActionOutcome::said(
                        LibraryActionState::Applied,
                        "Now showing the lyrics the song has.",
                    );
                }
                Some(found) if Self::showable(&found) => {
                    let candidate = found.candidate_id.clone().unwrap_or_default();
                    // Detach pooled audio/sidecars BEFORE sidecars.replace acquires write_gate.
                    if let Err(outcome) = self
                        .detach_paths_for_edit(
                            unlocked,
                            targets,
                            Some((inbox, worker_id)),
                            &scoped_paths,
                            scope,
                            "lyrics",
                        )
                        .await
                    {
                        return outcome;
                    }
                    if answers
                        .choices
                        .pin(id, &candidate, pin_artist, pin_title, who, &ct)
                        .await
                    {
                        if let Err(error) = answers
                            .sidecars
                            .replace_unlocked(unlocked, audio, &found, &ct)
                            .await
                        {
                            warn!(
                                "Wrong lyrics could not rewrite the lyrics beside {}: {error}",
                                resolved.absolute_path
                            );
                        }
                        return LibraryActionOutcome::said(
                            LibraryActionState::Applied,
                            format!("Now showing lyrics from {}.", found.source),
                        );
                    }
                    skip.insert(candidate);
                    let again = answers.lyrics.find_skipping(&query, &ct, own, &skip).await;
                    next = again.result;
                }
                _ => break,
            }
        }
        answers.choices.hide_async(id, pin_artist, pin_title, who).await;
        LibraryActionOutcome::said(LibraryActionState::Applied, Self::NO_OTHER_LYRICS_TEXT)
    }

    #[allow(clippy::too_many_arguments)]
    async fn wrong_cover_unlocked(
        &self,
        unlocked: &mut Unlocked,
        targets: TargetSet,
        inbox: &MailboxSend<DriverMsg>,
        worker_id: WorkerId,
        answers: &SongAnswers,
        resolved: &ResolvedSongFile,
        scope: &EditScope,
    ) -> LibraryActionOutcome {
        let album = match self
            .run_gated_parked(unlocked, targets, Some((inbox, worker_id)), |_locks, passes| {
                let covers = Arc::clone(&answers.covers);
                let path = resolved.absolute_path.clone();
                let child = passes.for_child();
                Box::pin(async move {
                    covers
                        .album_on_disk_with_pass(&child, &path)
                        .await
                        .map_err(gated_to_exit)
                })
            })
            .await
        {
            Ok(Some(album)) => album,
            Ok(None) | Err(_) => {
                return LibraryActionOutcome::said(
                    LibraryActionState::Failed,
                    "Could not read this song's tags, so its cover was left as it is.",
                );
            }
        };
        let mut cover_paths = album.paths.clone();
        if let Some(folder_cover) = &album.folder_cover {
            cover_paths.push(folder_cover.clone());
        }
        if let Err(reason) = self.check_personal_paths(cover_paths.clone(), scope).await {
            return LibraryActionOutcome::said(LibraryActionState::Skipped, reason);
        }
        if answers.covers.is_busy() {
            return LibraryActionOutcome::said(
                LibraryActionState::Failed,
                "The cover upgrade is running; this waits until it is done.",
            );
        }
        if let Some(shown) = album.shown.as_deref()
            && !answers
                .rejections
                .reject_cover_async(
                    &album.key,
                    &RejectedCovers::sha256(shown),
                    octo_media::cover::cover_image::looks_hash(Some(shown)),
                )
                .await
        {
            return LibraryActionOutcome::said(
                LibraryActionState::Failed,
                "Could not write down the rejected cover, so nothing was changed.",
            );
        }
        let rejected = answers.rejections.rejected_covers(&album.key);
        let found = match answers.covers.find_replacement_cover(&album, &rejected).await {
            Err(reason) => return LibraryActionOutcome::said(LibraryActionState::Failed, reason),
            Ok(None) => {
                return LibraryActionOutcome::said(LibraryActionState::Skipped, Self::NO_OTHER_COVER_TEXT);
            }
            Ok(Some(found)) => found,
        };
        if let Err(outcome) = self
            .detach_paths_for_edit(
                unlocked,
                targets,
                Some((inbox, worker_id)),
                &cover_paths,
                scope,
                "cover",
            )
            .await
        {
            return outcome;
        }
        match answers
            .covers
            .put_album_cover(&album, found.bytes, found.source)
            .await
        {
            Err(reason) => LibraryActionOutcome::said(LibraryActionState::Failed, reason),
            Ok(replaced) => LibraryActionOutcome::said(
                LibraryActionState::Applied,
                format!(
                    "Put in another cover from {} on {} song(s){}.",
                    replaced.source,
                    replaced.files,
                    if replaced.folder_cover {
                        " and the folder's cover file"
                    } else {
                        ""
                    }
                ),
            ),
        }
    }

    async fn try_delete_unlocked(
        &self,
        unlocked: &mut Unlocked,
        targets: TargetSet,
        driver: Option<(&MailboxSend<DriverMsg>, WorkerId)>,
        path: &str,
    ) {
        if path.is_empty() {
            return;
        }
        let _ = self
            .run_gated_parked(unlocked, targets, driver, |_locks, passes| {
                let path = path.to_string();
                let child = passes.for_child();
                Box::pin(async move {
                    gated_fs::run_blocking(move || match gated_fs::remove_file(&child, &path) {
                        Ok(()) => Ok(()),
                        Err(err) if err.is_not_found() => Ok(()),
                        Err(err) => Err(err),
                    })
                    .await
                    .map_err(gated_to_exit)
                })
            })
            .await;
    }

    async fn restore_original_unlocked(
        &self,
        unlocked: &mut Unlocked,
        targets: TargetSet,
        driver: Option<(&MailboxSend<DriverMsg>, WorkerId)>,
        quarantine_path: &str,
        detail: &str,
    ) -> LibraryActionOutcome {
        let restored = self
            .restore_quarantined_file_unlocked(unlocked, targets, driver, quarantine_path)
            .await;
        if restored.moved {
            LibraryActionOutcome::said(LibraryActionState::Failed, detail)
        } else {
            LibraryActionOutcome::said(
                LibraryActionState::Failed,
                format!(
                    "{detail} The original could not be put back automatically and is in the quarantine folder."
                ),
            )
        }
    }

    async fn settle_original_unlocked(
        &self,
        unlocked: &mut Unlocked,
        targets: TargetSet,
        driver: Option<(&MailboxSend<DriverMsg>, WorkerId)>,
        quarantined: Option<&str>,
        revealed: &str,
    ) {
        let Some(path) = quarantined else {
            return;
        };
        if !self.settings.current().library_actions.keep_replaced_originals {
            self.try_delete_unlocked(unlocked, targets, driver, path).await;
            return;
        }
        if revealed.is_empty() {
            return;
        }
        let revealed = revealed.to_string();
        let updated = self
            .run_gated_parked(unlocked, targets, driver, |_locks, passes| {
                let quarantine = Arc::clone(&self.quarantine);
                let path = path.to_string();
                let revealed = revealed.clone();
                let child = passes.for_child();
                Box::pin(async move {
                    gated_fs::run_blocking(move || {
                        quarantine.update_note_with_pass(&child, &path, |note| {
                            note.revealed_path = Some(revealed);
                        })
                    })
                    .await
                    .map_err(gated_to_exit)
                })
            })
            .await;
        match updated {
            Ok(Ok(())) => {}
            Ok(Err(why)) => {
                warn!("The note of {path} could not say which file took its place: {why}");
            }
            Err(why) => {
                warn!("The note of {path} could not say which file took its place: {why}");
            }
        }
    }

    fn send_driver_event(&self, inbox: &MailboxSend<DriverMsg>, worker: WorkerId, event: ActionEvent) {
        let msg = DriverMsg::Event { worker, event };
        #[cfg(test)]
        if let Some(hook) = self.seams.lock().event_send.clone() {
            if hook(inbox, msg) {
                return;
            }
            return;
        }
        let _ = inbox.send(msg);
    }

    async fn await_verdict(
        unlocked: &mut Unlocked,
        input: &mut RootSignal<WorkerInput>,
        step: Step,
    ) -> Option<VerdictGo> {
        let res = input
            .wait_for(unlocked, |state| {
                state.verdict.as_ref().is_some_and(|v| v.step == step)
            })
            .await
            .ok()?;
        res.verdict.map(|v| v.go)
    }

    #[cfg(test)]
    async fn run_stage_hook(&self, stage: &str) {
        let hook = self.seams.lock().stage_hook.clone();
        if let Some(hook) = hook {
            hook(stage).await;
        }
    }

    pub const NO_LYRICS_ANSWER_TEXT: &'static str =
        "No lyrics service answered, so the lyrics were left as they are. It will be tried again.";
    pub const NO_OTHER_LYRICS_TEXT: &'static str = "No other lyrics found; hidden.";
    pub const NO_OTHER_COVER_TEXT: &'static str = "No other cover found.";

    /// Lyrics a pin can name and show: words from a source, not an "instrumental".
    fn showable(found: &LyricsResult) -> bool {
        found.candidate_id.as_deref().is_some_and(|id| !id.is_empty())
            && !found.instrumental
            && (found.has_synced() || found.has_plain())
    }

    /// Turns down the picture the song's album shows now and puts another cover on the album,
    /// through the cover upgrade's journaled writes, so its Undo puts the old one back.
    /// Replace cover, from Library health's version check: the song's album cover is another
    /// artist's release's, so it is rejected and another found as Wrong cover finds one, whether
    /// or not that action is on. When no cover of the album by its own artist exists, `drawn`
    /// (Octo's own cover for it) goes in instead: never another artist's art. Undo puts the old
    /// picture back as it does for a cover run.
    pub async fn replace_cover_from_check(
        &self,
        navidrome_id: &str,
        drawn: impl FnOnce(&str, &str) -> Vec<u8>,
    ) -> LibraryActionOutcome {
        let Some(answers) = self.answers.as_ref() else {
            return LibraryActionOutcome::said(
                LibraryActionState::Skipped,
                "This server cannot change covers.",
            );
        };
        let Some(resolved) = self.resolver.resolve(navidrome_id).await else {
            return LibraryActionOutcome::said(
                LibraryActionState::Unresolved,
                "Octo could not find that song's file.",
            );
        };
        let outcome = self.wrong_cover_scoped(answers, &resolved, &EditScope::Any).await;
        if outcome.state != LibraryActionState::Skipped {
            return outcome;
        }
        let Some(album) = answers.covers.album_on_disk(&resolved.absolute_path).await else {
            return outcome;
        };
        let mut cover_paths = album.paths.clone();
        if let Some(folder_cover) = &album.folder_cover {
            cover_paths.push(folder_cover.clone());
        }
        if let Err(err_outcome) = self
            .detach_paths_for_edit_rooted(&cover_paths, &EditScope::Any, "cover")
            .await
        {
            return err_outcome;
        }
        let title = if resolved.album.trim().is_empty() {
            &resolved.title
        } else {
            &resolved.album
        };
        let by = resolved.album_artist.as_deref().unwrap_or(&resolved.artist);
        let bytes = drawn(title, by);
        match answers
            .covers
            .put_album_cover(&album, bytes, "Octo's drawn cover".to_string())
            .await
        {
            Ok(put) => LibraryActionOutcome::said(
                LibraryActionState::Applied,
                format!(
                    "No cover of this album by its own artist was found, so Octo's drawn cover went in on {} song(s).",
                    put.files
                ),
            ),
            Err(reason) => LibraryActionOutcome::said(LibraryActionState::Failed, reason),
        }
    }

    async fn wrong_cover_scoped(
        &self,
        answers: &SongAnswers,
        resolved: &ResolvedSongFile,
        scope: &EditScope,
    ) -> LibraryActionOutcome {
        let Some(album) = answers.covers.album_on_disk(&resolved.absolute_path).await else {
            return LibraryActionOutcome::said(
                LibraryActionState::Failed,
                "Could not read this song's tags, so its cover was left as it is.",
            );
        };
        let mut cover_paths = album.paths.clone();
        if let Some(folder_cover) = &album.folder_cover {
            cover_paths.push(folder_cover.clone());
        }
        if let Err(reason) = self.check_personal_paths(cover_paths.clone(), scope).await {
            return LibraryActionOutcome::said(LibraryActionState::Skipped, reason);
        }
        if answers.covers.is_busy() {
            return LibraryActionOutcome::said(
                LibraryActionState::Failed,
                "The cover upgrade is running; this waits until it is done.",
            );
        }
        // Written down first, so a stop part way can never bring this picture back.
        if let Some(shown) = album.shown.as_deref()
            && !answers.rejections.reject_cover(
                &album.key,
                &RejectedCovers::sha256(shown),
                octo_media::cover::cover_image::looks_hash(Some(shown)),
            )
        {
            return LibraryActionOutcome::said(
                LibraryActionState::Failed,
                "Could not write down the rejected cover, so nothing was changed.",
            );
        }
        let rejected = answers.rejections.rejected_covers(&album.key);
        let found = match answers.covers.find_replacement_cover(&album, &rejected).await {
            Err(reason) => return LibraryActionOutcome::said(LibraryActionState::Failed, reason),
            Ok(None) => {
                return LibraryActionOutcome::said(LibraryActionState::Skipped, Self::NO_OTHER_COVER_TEXT);
            }
            Ok(Some(found)) => found,
        };
        if let Err(outcome) = self
            .detach_paths_for_edit_rooted(&cover_paths, scope, "cover")
            .await
        {
            return outcome;
        }
        match answers
            .covers
            .put_album_cover(&album, found.bytes, found.source)
            .await
        {
            Err(reason) => LibraryActionOutcome::said(LibraryActionState::Failed, reason),
            Ok(replaced) => LibraryActionOutcome::said(
                LibraryActionState::Applied,
                format!(
                    "Put in another cover from {} on {} song(s){}.",
                    replaced.source,
                    replaced.files,
                    if replaced.folder_cover {
                        " and the folder's cover file"
                    } else {
                        ""
                    }
                ),
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn reacquire_with_driver(
        self: &Arc<Self>,
        unlocked: &mut Unlocked,
        targets: TargetSet,
        action_id: &ActionKey,
        worker_id: WorkerId,
        inbox: &MailboxSend<DriverMsg>,
        request: &LibraryActionRequest,
        original: &ResolvedSongFile,
        music_root: &str,
        started_last_write: i64,
    ) -> Replaced {
        // A file a heart kept (as heard, or anyway) is replaced only by a copy proven against it:
        // its own gate, from what it remembers of that heart, is the one every candidate meets.
        let kept = match (request.action, self.kept.get()) {
            (LibraryAction::BetterQuality, Some(kept)) => {
                kept.gate_for(&original.absolute_path, &request.username).await
            }
            _ => KeptFor::NotKept,
        };
        let kept_gate = match kept {
            KeptFor::NotKept => None,
            KeptFor::Gate(gate) => Some(*gate),
            KeptFor::Nothing(why) => {
                info!(
                    "Library action {}: nothing is tried for the kept {}: {why}",
                    action_name(request.action),
                    original.absolute_path
                );
                // AcoustID not answering leaves the action open for its next try.
                let state = if why == KEPT_BUSY {
                    LibraryActionState::Failed
                } else {
                    LibraryActionState::Skipped
                };
                return Replaced {
                    outcome: LibraryActionOutcome::said(state, why),
                    quarantine_path: None,
                    new_path: None,
                    arrived: None,
                };
            }
        };

        // A Wrong song or a Wrong version is decided by what the original's own sound says, read
        // once before anything is downloaded: what it clearly is, or for a Wrong song the song it
        // is, is refused again. A Wrong version AcoustID cannot tell apart from another mix, or
        // does not know at all, downloads nothing; the person picks the copy they want in Find
        // songs.
        let fix_spec = request.fix_spec.as_ref();
        let bypass_sound_deny =
            fix_spec.is_some_and(|spec| spec.issue.bypasses_sound_deny_recordings(spec.mismatch));
        let mut deny = None;
        if matches!(
            request.action,
            LibraryAction::WrongSong | LibraryAction::WrongVersion
        ) && !request.picked
            && !bypass_sound_deny
        {
            match self.original_sound(request, original).await {
                OriginalSound::Clear(recording) => deny = Some(SoundDeny::Recordings(recording)),
                OriginalSound::Ambiguous { song, recordings }
                    if request.action == LibraryAction::WrongSong =>
                {
                    deny = Some(SoundDeny::Song { recordings, song });
                }
                OriginalSound::Ambiguous { .. } | OriginalSound::Unknown | OriginalSound::Empty
                    if request.action == LibraryAction::WrongVersion && fix_spec.is_none() =>
                {
                    info!(
                        "Library action {}: AcoustID cannot tell '{} - {}' apart from another version; nothing is downloaded",
                        action_name(request.action),
                        original.artist,
                        original.title
                    );
                    return Replaced {
                        outcome: LibraryActionOutcome::said(
                            LibraryActionState::Skipped,
                            Self::WRONG_VERSION_FIND_SONGS,
                        ),
                        quarantine_path: None,
                        new_path: None,
                        arrived: None,
                    };
                }
                OriginalSound::Busy => {
                    return Replaced {
                        outcome: LibraryActionOutcome::said(LibraryActionState::Failed, KEPT_BUSY),
                        quarantine_path: None,
                        new_path: None,
                        arrived: None,
                    };
                }
                _ => {}
            }
        }
        // Better quality is held to the original's own recording when its sound reads clear.
        let original_clear =
            if request.action == LibraryAction::BetterQuality && kept_gate.is_none() && fix_spec.is_none() {
                match self.original_sound(request, original).await {
                    OriginalSound::Clear(recording) => Some(recording),
                    _ => None,
                }
            } else {
                None
            };
        // With AcoustID unusable, the original's whole sound and names, read once: every copy that
        // is not a pick is compared with them as it arrives.
        let keyless = self
            .keyless_original(request, original, kept_gate.is_some() || fix_spec.is_some())
            .await;

        // The replacement's song, minted before anything is refused for it or judged: its id is
        // what a refusal of the original's source and every candidate's check are for. Replaced
        // anyway, the download looks for, and checks the copy against, the song the person picked
        // it as, which is the plain song when the library file is another take.
        let routing = match &request.anyway {
            Some(song) => {
                info!(
                    "Library action {}: replacing '{} - {}' anyway for {}, held to '{}'{} and to no quality check",
                    action_name(request.action),
                    original.artist,
                    original.title,
                    request.username,
                    song.title,
                    song.length
                        .map_or_else(String::new, |length| format!(", {length} s long")),
                );
                SoulseekRouting {
                    kind: RoutingKind::Song,
                    artist: Some(original.artist.clone()),
                    title: Some(song.title.clone()),
                    album: song.album.clone(),
                    duration: song.length,
                    replaces_library_file: true,
                    ..Default::default()
                }
            }
            None => SoulseekRouting {
                kind: RoutingKind::Song,
                artist: Some(original.artist.clone()),
                title: Some(original.title.clone()),
                album: Some(original.album.clone()),
                duration: original.duration_seconds,
                replaces_library_file: true,
                ..Default::default()
            },
        };
        let external_id = self.ids.register(routing.clone());
        let scope = SongScope::of_routing(SoulseekMetadataService::PROVIDER_NAME, &external_id, &routing);
        // The length this action states, worked out once: the replacement's own gate and the
        // request carry the same value.
        let carried = carried_length(
            request.action,
            request.anyway.as_ref().map(|song| song.length),
            original.duration_seconds,
        );
        let own_gate = self
            .replacement_gate(
                request,
                &external_id,
                kept_gate.is_some(),
                original_clear.as_ref(),
                &routing,
                carried,
            )
            .await;

        if (request.action == LibraryAction::WrongSong || fix_spec.is_some())
            && let Some(denied) = self.blacklist_source(original, request, &scope).await
        {
            self.send_driver_event(
                inbox,
                worker_id,
                ActionEvent::Record {
                    record: RecordEdit::Denied(denied_to_peer(&denied)),
                    ack: None,
                },
            );
        }

        let bad_copy_scope = match (fix_spec, &request.edit_scope) {
            (Some(spec), _) => spec.scope.normalized(),
            (None, Some(EditScope::PersonalOnly { user, .. })) => BadCopyScope::personal(user),
            (None, _) => BadCopyScope::Shared,
        };
        let is_better_quality =
            request.action == LibraryAction::BetterQuality && !request.picked && request.picked_id.is_none();
        let _fix_pin = self.fix_specs_store().pin(
            external_id.clone(),
            ActiveCandidateContext::new(
                original.navidrome_id.clone(),
                request.fix_spec.clone(),
                is_better_quality,
                request.anyway.is_some(),
                Some(original.absolute_path.clone()),
                original.title.clone(),
                original.album.clone(),
                original.duration_seconds.map(f64::from),
                bad_copy_scope,
                self.bad_copies.get().cloned(),
            ),
        );

        // Read while the original is in place through gated_fs: Navidrome built this song's ids
        // from these tags.
        let driver = Some((inbox, worker_id));
        let identity = self
            .run_gated_parked(unlocked, targets, driver, |_locks, passes| {
                let path = PathBuf::from(&original.absolute_path);
                let album_artist = original.album_artist.clone();
                let child = passes.for_child();
                Box::pin(async move {
                    gated_fs::run_blocking(move || match gated_fs::open_read(&child, &path) {
                        Ok(mut reader) => Ok(read_kept_identity_handle(
                            &path,
                            &mut reader,
                            album_artist.as_deref(),
                        )),
                        Err(err)
                            if err.is_stale()
                                || err.is_needs_gate()
                                || err.as_root_file().is_some_and(RootFileError::is_lost_disk) =>
                        {
                            Err(err)
                        }
                        Err(_) => Ok(None),
                    })
                    .await
                    .map_err(gated_to_exit)
                })
            })
            .await
            .unwrap_or(None);
        // What the original looked like when the action started. A download takes minutes, and
        // whatever is at that path by the end may no longer be the file this action was about.
        let admission = Arc::new(Admission {
            executor: Arc::clone(self),
            action: request.action,
            username: request.username.clone(),
            action_id: action_id.clone(),
            original: original.clone(),
            music_root: music_root.to_string(),
            started_last_write,
            quarantine_path: Mutex::new(None),
            handoff: OnceLock::new(),
            driver_inbox: inbox.clone(),
            worker_id,
            any_quality: request.anyway.is_some(),
            forgotten: Mutex::new(Vec::new()),
            picked: request.picked,
            has_picked_id: request.picked_id.is_some(),
            known: KnownSwap::default(),
            fix_spec: request.fix_spec.clone(),
            edit_scope: request.edit_scope.clone(),
            candidate_deps: self.candidate_deps(),
            keyless,
            link: Mutex::new(std::sync::Weak::new()),
        });
        // What each source tried before the last one said, for the words when all of them miss.
        let mut misses: Vec<String> = Vec::new();
        // Mornye's check keeping the song on a source before the last: the request still waits
        // for it when the last source has no copy either.
        let mut kept_by_mornye: Option<crate::services::spotiflac::MornyeWaiting> = None;
        let earlier = |misses: &[String]| {
            if misses.is_empty() {
                String::new()
            } else {
                format!(" Before that, {}.", misses.join("; "))
            }
        };

        let mut handoff: Option<Arc<ReplacementHandoff>> = None;
        let attempt: Result<Option<String>, Arc<anyhow::Error>> = async {
            let queued_download = QueuedActionDownload {
                provider: SoulseekMetadataService::PROVIDER_NAME.to_string(),
                id: external_id.clone(),
            };
            self.send_driver_event(
                inbox,
                worker_id,
                ActionEvent::Record {
                    record: RecordEdit::Queued(QueuedDownload {
                        provider: queued_download.provider.clone(),
                        id: queued_download.id.clone(),
                    }),
                    ack: None,
                },
            );
            let listeners = self.joiners.record_queued(action_id, queued_download);
            fire_listeners(&listeners, SoulseekMetadataService::PROVIDER_NAME, &external_id);
            if identity.is_none() {
                warn!(
                    "Library action {}: could not read the tags of {}, so Navidrome will treat its replacement as a new song",
                    action_name(request.action),
                    original.absolute_path
                );
            }
            handoff = identity.clone().map(|identity| {
                let built = Arc::new(admission.clone().handoff(identity));
                let _ = admission.handoff.set(Arc::downgrade(&built));
                built
            });
            // The download's own title and album are read from this handoff when the copy arrives.
            if let Some(handoff) = &handoff {
                *admission.link.lock() = Arc::downgrade(handoff);
            }
            // `download_song_internal` hands back a file it has a mapping for instead of
            // fetching. The handoff skips that, so only a download without one needs this.
            if handoff.is_none() {
                let forgotten = self
                    .run_gated_parked(unlocked, targets, driver, |_locks, passes| {
                        let library = Arc::clone(&self.library);
                        let path = original.absolute_path.clone();
                        let child = passes.for_child();
                        Box::pin(async move {
                            library
                                .forget_mapping_with_pass(&path, &child)
                                .await
                                .map_err(exit_from_anyhow)
                        })
                    })
                    .await
                    .map_err(Arc::new)?;
                admission.forgotten.lock().extend(forgotten);
            }

            // In order, and on to the next when one finds nothing or its copy fails the checks:
            // Soulseek first, then Lidarr, for Better quality with both set up.
            let sources = self.sources_for(request.action, request.only_source).await;
            let upgrade_search = request.action == LibraryAction::BetterQuality && fix_spec.is_none();
            let acquisition_target = match &request.edit_scope {
                Some(EditScope::PersonalOnly { user, .. }) => {
                    crate::services::common::AcquisitionTarget::Member(user.clone())
                }
                _ => crate::services::common::AcquisitionTarget::Shared,
            };
            let requested_by = (!octo_core::common::dotnet::is_blank(&request.username))
                .then_some(request.username.as_str());
            let mut attempt = 0;
            // The file a replacement's check left waiting for AcoustID's bulk turn, with the labels
            // of a file Lidarr brought and its candidate origins / refusal progress.
            let mut waiting: Vec<String> = Vec::new();
            let mut waiting_lidarr = Vec::new();
            let mut waiting_origins = Vec::new();
            let mut waiting_refusals: u32 = 0;
            let mut waiting_mornye_refused = false;
            let waiting_progress = crate::services::common::HeldProgress::new(0, false);
            loop {
                let Some(&source) = sources.get(attempt) else {
                    return Err(Arc::new(anyhow::anyhow!(
                        "Index was out of range. Must be non-negative and less than the size of the collection. (Parameter 'index')"
                    )));
                };
                // A replacement is work nobody waits on: its file's check takes the bulk turn, and
                // waits for it in the one hold path rather than keeping the download worker. A file
                // a heart kept is replaced only by a copy that heart's own gate passes.
                let completion = self.acquisitions.enqueue_denying(
                    deny.clone(),
                    own_gate.as_ref().is_some_and(|(_, import_rule)| *import_rule),
                    Some(match &kept_gate {
                        Some(_) => octo_core::fingerprint::heart_gate::AcquisitionOrigin::Heart,
                        None => octo_core::fingerprint::heart_gate::AcquisitionOrigin::Replacement,
                    }),
                    kept_gate
                        .iter()
                        .cloned()
                        .chain(own_gate.iter().map(|(gate, _)| gate.clone()))
                        .collect(),
                    crate::services::common::HeldFiles::of(
                        std::mem::take(&mut waiting),
                        std::mem::take(&mut waiting_lidarr),
                    )
                    .with_context(
                        std::mem::take(&mut waiting_origins),
                        waiting_refusals.max(waiting_progress.hold_refusals()),
                        waiting_mornye_refused || waiting_progress.mornye_refused(),
                        waiting_progress.clone(),
                    ),
                    &acquisition_target,
                    false,
                    SoulseekMetadataService::PROVIDER_NAME,
                    &external_id,
                    true,
                    false,
                    true,
                    source,
                    false,
                    requested_by,
                    upgrade_search,
                    handoff.clone(),
                    carried,
                );
                let mut parked = completion.parked_signal();
                if let Some(target) = parked.current_and_mark() {
                    self.send_driver_event(
                        inbox,
                        worker_id,
                        ActionEvent::Parked {
                            target: target_to_root(target),
                            step: None,
                        },
                    );
                }
                let outcome = {
                    let (unlocked_ref, beside) = unlocked.beside();
                    let mut wait_fut = std::pin::pin!(completion.wait_unlocked(unlocked_ref));
                    loop {
                        tokio::select! {
                            res = &mut wait_fut => break res,
                            changed = parked.changed_beside(&beside) => {
                                if changed.is_err() {
                                    break wait_fut.await;
                                }
                                if let Some(target) = parked.current_and_mark() {
                                    self.send_driver_event(
                                        inbox,
                                        worker_id,
                                        ActionEvent::Parked {
                                            target: target_to_root(target),
                                            step: None,
                                        },
                                    );
                                }
                            }
                        }
                    }
                };
                // A copy whose held files cannot be told (their folder unreachable) deletes nothing: it waits for the
                // folder, then goes on with the same files from the same source.
                if let Err(e) = &outcome
                    && let Some(held) = e.downcast_ref::<crate::services::common::AcquisitionHeld>()
                    && held.waits_for_folder()
                {
                    info!(
                        "Library action {}: the copy of '{} - {}' waits for its download folder to come back",
                        action_name(request.action),
                        original.artist,
                        original.title
                    );
                    crate::services::common::folder_token::shared()
                        .wait_told_unlocked(unlocked, held.files.clone())
                        .await;
                    waiting = held.files.clone();
                    waiting_lidarr = held.lidarr.clone();
                    waiting_origins = held.origins.clone();
                    waiting_refusals = held.hold_refusals;
                    waiting_mornye_refused = held.mornye_refused;
                    continue;
                }
                // A file a heart kept is never held for: a copy its gate cannot judge now (AcoustID
                // or MusicBrainz not answering) is thrown away, and the next check tries again.
                if kept_gate.is_some()
                    && let Err(e) = &outcome
                    && let Some(held) = e.downcast_ref::<crate::services::common::AcquisitionHeld>()
                {
                    for file in &held.files {
                        self.try_delete_unlocked(unlocked, targets, driver, file).await;
                    }
                    return Err(Arc::new(anyhow::Error::new(KeptUpgradeWaits)));
                }
                // Its file waits in the one hold path for AcoustID's bulk turn: once the lane gives
                // turns again, the same source goes on with that file.
                if let Err(e) = &outcome
                    && let Some(held) = e.downcast_ref::<crate::services::common::AcquisitionHeld>()
                    && self.acquisitions.wait_for_turn().await
                {
                    info!(
                        "Library action {}: the copy of '{} - {}' waited for AcoustID; going on with it",
                        action_name(request.action),
                        original.artist,
                        original.title
                    );
                    waiting = held.files.clone();
                    waiting_lidarr = held.lidarr.clone();
                    waiting_origins = held.origins.clone();
                    waiting_refusals = held.hold_refusals;
                    waiting_mornye_refused = held.mornye_refused;
                    continue;
                }
                match outcome {
                    Ok(path) => return Ok(Some(path)),
                    Err(e)
                        if attempt + 1 < sources.len()
                            && handoff.as_ref().is_none_or(|h| h.revealed_path().is_none())
                            && (is_file_not_found(&e) || is_rejected(&e).is_some() || is_invalid_operation(&e)) =>
                    {
                        let why = is_rejected(&e)
                            .map(|rejected| rejected.problem.clone())
                            .unwrap_or_else(|| e.to_string());
                        if let Some(wait) = crate::services::spotiflac::mornye_waited(&e) {
                            kept_by_mornye = Some(wait.clone());
                        }
                        let word_of = |source: Option<DownloadSource>| {
                            let source = source.unwrap_or(DownloadSource::Soulseek);
                            match &self.sources {
                                Some(sources) => sources.step_word(source),
                                None => UpgradeSources::word(source),
                            }
                        };
                        let word = word_of(source);
                        misses.push(format!("{word}: {why}"));
                        info!(
                            "Library action {}: {word} had no copy of '{} - {}' ({why}); trying {}",
                            action_name(request.action),
                            original.artist,
                            original.title,
                            word_of(sources[attempt + 1])
                        );
                        attempt += 1;
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        .await;

        admission
            .known
            .settle(handoff.as_ref().and_then(|h| h.revealed_path()).as_deref())
            .await;
        let quarantine_path = || admission.quarantine_path.lock().clone();
        let replacement = match attempt {
            Ok(replacement) => replacement.unwrap_or_default(),
            Err(e) if e.downcast_ref::<KeptUpgradeWaits>().is_some() => {
                // Nothing moved: the kept file stays as it is, with the outside songs it had.
                let forgotten = std::mem::take(&mut *admission.forgotten.lock());
                if !forgotten.is_empty()
                    && let Err(e) = self
                        .run_gated_parked(unlocked, targets, driver, |_locks, passes| {
                            let library = Arc::clone(&self.library);
                            let forgotten = forgotten.clone();
                            let path = original.absolute_path.clone();
                            let child = passes.for_child();
                            Box::pin(async move {
                                library
                                    .restore_mappings_with_pass(&forgotten, &path, &child)
                                    .await
                                    .map_err(exit_from_anyhow)
                            })
                        })
                        .await
                {
                    warn!(
                        "The outside songs of {} could not be linked to it again: {e}",
                        original.absolute_path
                    );
                }
                info!(
                    "Library action {}: the copy for the kept {} could not be judged now; it waits for the next check",
                    action_name(request.action),
                    original.absolute_path
                );
                // No words, and nothing that counts as done: the next check runs it again.
                return Replaced {
                    outcome: LibraryActionOutcome::new(LibraryActionState::Failed, None),
                    quarantine_path: None,
                    new_path: None,
                    arrived: None,
                };
            }
            Err(e) => {
                if let Some(rejected) = is_rejected(&e) {
                    self.log_refused(request, original, &rejected.problem);
                    let detail = Self::refused_words(&rejected.problem, &earlier(&misses));
                    if let Some(quarantined) = quarantine_path() {
                        return Replaced {
                            outcome: self
                                .restore_original_unlocked(unlocked, targets, driver, &quarantined, &detail)
                                .await,
                            quarantine_path: Some(quarantined),
                            new_path: None,
                            arrived: None,
                        };
                    }
                    return Replaced::failed(detail);
                }
                if let Some(revealed) = handoff.as_ref().and_then(|h| h.revealed_path()) {
                    // The replacement already took the original's place and only the bookkeeping
                    // after it failed. Putting the original back now would undo a finished swap.
                    warn!(
                        "Library action {}: the replacement for '{} - {}' is in place at {revealed}, but what followed failed: {e}",
                        action_name(request.action),
                        original.artist,
                        original.title
                    );
                    let quarantined = quarantine_path();
                    self.settle_original_unlocked(
                        unlocked,
                        targets,
                        driver,
                        quarantined.as_deref(),
                        &revealed,
                    )
                    .await;
                    return Replaced {
                        outcome: LibraryActionOutcome::said(
                            LibraryActionState::Applied,
                            format!("Replaced with {}.", file_name(&revealed)),
                        ),
                        quarantine_path: quarantined,
                        new_path: Some(revealed),
                        arrived: handoff.as_ref().and_then(|h| h.arrived()),
                    };
                }
                // Mornye's check kept the copy from Mornye, on this source or one before it, and no
                // source had one: the request waits for Mornye's next try instead of reading as
                // "no copy found".
                let wait = crate::services::spotiflac::mornye_waited(&e)
                    .cloned()
                    .or_else(|| kept_by_mornye.clone().filter(|_| is_file_not_found(&e)));
                if quarantine_path().is_none()
                    && let Some(wait) = wait
                {
                    return Replaced {
                        outcome: LibraryActionOutcome {
                            mornye_wait: Some(Box::new(wait.pause.clone())),
                            ..LibraryActionOutcome::coded(
                                LibraryActionState::Failed,
                                mornye_wait_text(&wait.pause),
                                Some(LibraryActionCodes::MORNYE_KEPT),
                            )
                        },
                        quarantine_path: None,
                        new_path: None,
                        arrived: None,
                    };
                }
                // A search that found nothing usable reports not found, passed through the queue
                // unchanged, and the upgrade queue reports exactly that case as "no FLAC found".
                let Some(quarantined) = quarantine_path() else {
                    return Replaced {
                        outcome: LibraryActionOutcome::coded(
                            LibraryActionState::Failed,
                            format!(
                                "Could not find a replacement ({e}), so nothing changed.{}",
                                earlier(&misses)
                            ),
                            is_file_not_found(&e).then_some(LibraryActionCodes::NO_REPLACEMENT),
                        ),
                        quarantine_path: None,
                        new_path: None,
                        arrived: None,
                    };
                };
                // Out, and nothing moved in: back to its exact path, whose row Navidrome still has.
                return Replaced {
                    outcome: self
                        .restore_original_unlocked(
                            unlocked,
                            targets,
                            driver,
                            &quarantined,
                            &format!("Could not finish the replacement ({e}), so nothing changed."),
                        )
                        .await,
                    quarantine_path: Some(quarantined),
                    new_path: None,
                    arrived: None,
                };
            }
        };

        // A handoff that was never used: this joined a download of the same song already in
        // flight, whose file belongs to whoever started it. Judging it here could quarantine
        // or delete a replacement that action had just put in place, so nothing is touched.
        if handoff.as_ref().is_some_and(|h| h.revealed_path().is_none()) {
            self.log_refused(request, original, "was another action's download");
            return Replaced::failed(Self::JOINED_TEXT);
        }
        // Without the handoff the file is already in the library under its own name: judged now.
        if handoff.is_none() {
            match admission.admit_unlocked(unlocked, targets, &replacement).await {
                Ok(None) => {}
                Ok(Some(late)) => {
                    self.log_refused(request, original, &late);
                    if !replacement.is_empty() {
                        self.try_delete_unlocked(unlocked, targets, driver, &replacement)
                            .await;
                    }
                    return Replaced::failed(Self::refused_words(&late, ""));
                }
                Err(e) => {
                    // Any other failure after the download.
                    return match quarantine_path() {
                        None => Replaced::failed(format!(
                            "Could not find a replacement ({e}), so nothing changed.{}",
                            earlier(&misses)
                        )),
                        Some(quarantined) => Replaced {
                            outcome: self
                                .restore_original_unlocked(
                                    unlocked,
                                    targets,
                                    driver,
                                    &quarantined,
                                    &format!("Could not finish the replacement ({e}), so nothing changed."),
                                )
                                .await,
                            quarantine_path: Some(quarantined),
                            new_path: None,
                            arrived: None,
                        },
                    };
                }
            }
        }
        let quarantined = quarantine_path();
        if handoff.is_none() {
            let ids = Arc::clone(&self.ids);
            let song_id = original.navidrome_id.clone();
            let _ = tokio::task::spawn_blocking(move || ids.record_library_change(&song_id)).await;
        }
        self.settle_original_unlocked(unlocked, targets, driver, quarantined.as_deref(), &replacement)
            .await;
        Replaced {
            outcome: LibraryActionOutcome::said(
                LibraryActionState::Applied,
                format!("Replaced with {}.", file_name(&replacement)),
            ),
            quarantine_path: quarantined,
            new_path: Some(replacement),
            arrived: handoff.as_ref().and_then(|h| h.arrived()),
        }
    }

    /// Gives a replacement that took another take's place the plain song's title and album, in
    /// place: its own, as the download tagged it, or else the ones it was held to. The album is
    /// left as it is when neither says one. Then scans, so the apps show the new names.
    pub async fn retitle(
        &self,
        original: &ResolvedSongFile,
        path: &str,
        song: &AnywaySong,
        arrived: Option<&ArrivedTags>,
    ) {
        let gate = self.gate_parts().gate;
        gate.run_root(|mut unlocked| async move {
            self.retitle_unlocked(&mut unlocked, original, path, song, arrived)
                .await;
        })
        .await;
    }

    pub(crate) async fn retitle_unlocked(
        &self,
        unlocked: &mut Unlocked,
        original: &ResolvedSongFile,
        path: &str,
        song: &AnywaySong,
        arrived: Option<&ArrivedTags>,
    ) {
        let title = arrived
            .and_then(|tags| tags.title.clone())
            .filter(|title| !title.trim().is_empty())
            .unwrap_or_else(|| song.title.clone());
        let album = arrived
            .and_then(|tags| tags.album.clone())
            .filter(|album| !album.trim().is_empty())
            .or_else(|| song.album.clone());
        let mut changes: IndexMap<String, Option<String>> = IndexMap::new();
        changes.insert(song_tag_fields::TITLE.to_string(), Some(title.clone()));
        if let Some(album) = &album {
            changes.insert(song_tag_fields::ALBUM.to_string(), Some(album.clone()));
        }
        let targets = if self.settings.current().family.enabled {
            TargetSet::both()
        } else {
            TargetSet::music_root()
        };
        let done = self
            .run_gated_parked(unlocked, targets, None, |locks, passes| {
                let path = PathBuf::from(path);
                let changes = changes.clone();
                let child = passes.for_child();
                Box::pin(async move {
                    let _share = locks.write_share().await;
                    gated_fs::run_blocking(move || {
                        let size_before = match gated_fs::stat(&child, &path) {
                            Ok(st) => st.len(),
                            Err(err) if err.is_not_found() => 0,
                            Err(err) => return Err(err),
                        };
                        let time_before = time_of_with_pass(&child, &path)?;
                        let written = library_tag_edits::write_with_pass(&child, &path, &changes)?;
                        let stamped = if written.changed {
                            Some(Stamper::default().stamp_with_pass(
                                &child,
                                StampTarget::Path,
                                &path,
                                time_before,
                            )?)
                        } else {
                            None
                        };
                        Ok((size_before, written, stamped))
                    })
                    .await
                    .map_err(gated_to_exit)
                })
            })
            .await;
        let (size_before, written, stamped) = match done {
            Ok(tuple) => tuple,
            Err(error) => {
                warn!(
                    "Library action Better quality: '{} - {}' was replaced anyway, but its new title could not be written ({error})",
                    original.artist, original.title
                );
                return;
            }
        };
        if let Some(error) = &written.error {
            warn!(
                "Library action Better quality: '{} - {}' was replaced anyway, but its new title could not be written ({error})",
                original.artist, original.title
            );
            return;
        }
        if let (Some(edited), Some(stamp)) = (
            self.edit_written.get(),
            stamped.as_ref().and_then(|stamped| stamped.stamp()),
        ) {
            edited.note_path(stamp, size_before);
        }
        info!(
            "Library action Better quality: '{} - {}' replaced anyway is now titled '{title}'{}",
            original.artist,
            original.title,
            album
                .as_deref()
                .map_or_else(String::new, |album| format!(" on '{album}'"))
        );
        let scan = self.seams.lock().force_scan.clone();
        match scan {
            Some(scan) => {
                scan().await;
            }
            None => {
                self.library.trigger_library_scan(false).await;
            }
        }
    }

    /// The handoff a replacement download takes: the original's place, its identity, the check
    /// before the swap and the note right after it.
    pub fn handoff_for(
        original: &ResolvedSongFile,
        identity: KeptIdentity,
        admit: BeforeReveal,
        revealed: Option<OnRevealed>,
    ) -> ReplacementHandoff {
        ReplacementHandoff::new(original.absolute_path.clone(), identity, admit, revealed)
    }

    fn log_refused(&self, request: &LibraryActionRequest, original: &ResolvedSongFile, problem: &str) {
        info!(
            "Library action {}: the replacement for '{} - {}' {problem}; the original stays",
            action_name(request.action),
            original.artist,
            original.title
        );
    }

    /// One scan, then watch the ORIGINAL id until it shows the replacement: proof that the
    /// plays, favorites and playlist places stayed with the song. About ten minutes, scanning
    /// again every two in case Navidrome was busy. If not shown, the rater's favorite.
    pub async fn confirm_history_kept(
        &self,
        request: &LibraryActionRequest,
        original: &ResolvedSongFile,
        new_path: &str,
        key: &str,
        carry_star: bool,
    ) -> bool {
        let kept = self.wait_until_shown(&original.navidrome_id, new_path).await;
        self.record_history(request, original, new_path, key, carry_star, kept)
    }

    async fn confirm_history_kept_unlocked(
        &self,
        unlocked: &mut Unlocked,
        request: &LibraryActionRequest,
        original: &ResolvedSongFile,
        new_path: &str,
        key: &str,
        carry_star: bool,
    ) -> bool {
        let kept = self
            .wait_until_shown_unlocked(unlocked, &original.navidrome_id, new_path)
            .await;
        self.record_history(request, original, new_path, key, carry_star, kept)
    }

    /// [`Self::confirm_history_kept`] over [`Self::wait_for_answer`]: when no attempt got an
    /// answer from Navidrome, the entry is left as it is and the answer is None, so the move can
    /// be checked again later instead of being taken for one Navidrome did not keep.
    pub async fn confirm_history_answer(
        &self,
        request: &LibraryActionRequest,
        original: &ResolvedSongFile,
        new_path: &str,
        key: &str,
        carry_star: bool,
    ) -> Option<bool> {
        let Some(kept) = self.wait_for_answer(&original.navidrome_id, new_path).await else {
            info!(
                "Navidrome gave no answer about '{} - {}' at {new_path}, so it was not checked yet",
                original.artist, original.title
            );
            return None;
        };
        Some(self.record_history(request, original, new_path, key, carry_star, kept))
    }

    /// What Navidrome showed after a replacement goes into its entry; when it did not keep the
    /// song as the same song, the rater's favorite is carried over. Answers `kept`.
    fn record_history(
        &self,
        request: &LibraryActionRequest,
        original: &ResolvedSongFile,
        new_path: &str,
        key: &str,
        carry_star: bool,
        kept: bool,
    ) -> bool {
        self.journal.complete(
            key,
            StoredActionState::Applied,
            Some(&format!(
                "Replaced with {}. {}",
                file_name(new_path),
                if kept {
                    Self::HISTORY_KEPT_TEXT
                } else {
                    Self::HISTORY_LOST_TEXT
                }
            )),
            None,
            Some(kept),
            None,
        );
        self.journal.want_saved(self.journal.ledger().seq());
        if kept {
            info!(
                "Navidrome kept '{} - {}' as the same song after {}",
                original.artist,
                original.title,
                action_name(request.action)
            );
            return true;
        }
        warn!(
            "Navidrome did not keep '{} - {}' as the same song after {}; its plays and playlist places stay with the old entry",
            original.artist,
            original.title,
            action_name(request.action)
        );
        if carry_star && let (Some(stars), Some(credential)) = (&self.stars, &request.credential) {
            stars.star_when_visible(
                credential,
                &request.username,
                &original.artist,
                &original.title,
                new_path,
            );
        }
        false
    }

    /// Scans, then watches until Navidrome shows `navidrome_id` as a present song at exactly
    /// `path`: about ten minutes, scanning again every two in case Navidrome was busy. Outages
    /// on the music root extend the deadline through [`GateDeadline`].
    pub async fn wait_until_shown(&self, navidrome_id: &str, path: &str) -> bool {
        let gate = self.gate_parts().gate;
        gate.run_root(|mut unlocked| async move {
            self.wait_until_shown_unlocked(&mut unlocked, navidrome_id, path)
                .await
        })
        .await
    }

    pub async fn wait_until_shown_unlocked(
        &self,
        unlocked: &mut Unlocked,
        navidrome_id: &str,
        path: &str,
    ) -> bool {
        let seams = self.seams.lock().clone();
        let max_attempts = seams.history_attempts.max(1) as u32;
        if seams.history_poll.is_zero() {
            for attempt in 0..max_attempts {
                if attempt.is_multiple_of(8) {
                    self.trigger_history_scan(&seams).await;
                }
                let shown = match &seams.shows_at {
                    Some(shows_at) => shows_at(navidrome_id.to_string(), path.to_string()).await,
                    None => self.resolver.shows_at(navidrome_id, path).await,
                };
                if shown {
                    return true;
                }
            }
            return false;
        }

        let gate = self.gate_parts().gate;
        let app_token = gate.app_token().clone();
        let total = seams.history_poll.saturating_mul(max_attempts);
        let deadline = gate.deadline(Target::MusicRoot, total);
        let mut attempt: u32 = 0;

        loop {
            if app_token.is_cancelled() {
                return false;
            }
            if attempt.is_multiple_of(8) {
                self.trigger_history_scan(&seams).await;
            }
            let wait = seams.history_poll.min(deadline.remaining());
            if !wait.is_zero() {
                tokio::select! {
                    _ = tokio::time::sleep(wait) => {}
                    _ = app_token.cancelled() => return false,
                }
            }
            let shown = match &seams.shows_at {
                Some(shows_at) => shows_at(navidrome_id.to_string(), path.to_string()).await,
                None => self.resolver.shows_at(navidrome_id, path).await,
            };
            if shown {
                return true;
            }
            attempt = attempt.saturating_add(1);
            if deadline.remaining().is_zero() {
                if deadline.is_expired() {
                    if attempt >= max_attempts {
                        return false;
                    }
                } else if gate
                    .await_free(unlocked, TargetSet::music_root(), &GateCancel::none())
                    .await
                    .is_err()
                {
                    return false;
                }
            }
        }
    }

    /// [`Self::wait_until_shown`]'s attempts and scans, telling Navidrome's answers apart:
    /// Some(true) as soon as it shows `navidrome_id` at `path`, Some(false) when at least one
    /// attempt got an answer and none showed it, None when no attempt got an answer (Navidrome
    /// down, or no admin sign-in). With only the `ShowsAt` seam set, its answer counts as one.
    pub async fn wait_for_answer(&self, navidrome_id: &str, path: &str) -> Option<bool> {
        let gate = self.gate_parts().gate;
        gate.run_root(|mut unlocked| async move {
            self.wait_for_answer_unlocked(&mut unlocked, navidrome_id, path)
                .await
        })
        .await
    }

    pub async fn wait_for_answer_unlocked(
        &self,
        unlocked: &mut Unlocked,
        navidrome_id: &str,
        path: &str,
    ) -> Option<bool> {
        let seams = self.seams.lock().clone();
        let max_attempts = seams.history_attempts.max(1) as u32;
        let mut answered = false;

        if seams.history_poll.is_zero() {
            for attempt in 0..max_attempts {
                if attempt.is_multiple_of(8) {
                    self.trigger_history_scan(&seams).await;
                }
                match self.poll_history_answer(&seams, navidrome_id, path).await {
                    Some(true) => return Some(true),
                    Some(false) => answered = true,
                    None => {}
                }
            }
            return answered.then_some(false);
        }

        let gate = self.gate_parts().gate;
        let app_token = gate.app_token().clone();
        let total = seams.history_poll.saturating_mul(max_attempts);
        let deadline = gate.deadline(Target::MusicRoot, total);
        let mut attempt: u32 = 0;

        loop {
            if app_token.is_cancelled() {
                return answered.then_some(false);
            }
            if attempt.is_multiple_of(8) {
                self.trigger_history_scan(&seams).await;
            }
            let wait = seams.history_poll.min(deadline.remaining());
            if !wait.is_zero() {
                tokio::select! {
                    _ = tokio::time::sleep(wait) => {}
                    _ = app_token.cancelled() => return answered.then_some(false),
                }
            }
            match self.poll_history_answer(&seams, navidrome_id, path).await {
                Some(true) => return Some(true),
                Some(false) => answered = true,
                None => {}
            }
            attempt = attempt.saturating_add(1);
            if deadline.remaining().is_zero() {
                if deadline.is_expired() {
                    if attempt >= max_attempts {
                        return answered.then_some(false);
                    }
                } else if gate
                    .await_free(unlocked, TargetSet::music_root(), &GateCancel::none())
                    .await
                    .is_err()
                {
                    return answered.then_some(false);
                }
            }
        }
    }

    async fn trigger_history_scan(&self, seams: &ExecutorSeams) {
        match &seams.force_scan {
            Some(scan) => {
                scan().await;
            }
            None => {
                self.library.trigger_library_scan(true).await;
            }
        }
    }

    async fn poll_history_answer(
        &self,
        seams: &ExecutorSeams,
        navidrome_id: &str,
        path: &str,
    ) -> Option<bool> {
        match (&seams.answers_at, &seams.shows_at) {
            (Some(answers_at), _) => answers_at(navidrome_id.to_string(), path.to_string()).await,
            (None, Some(shows_at)) => Some(shows_at(navidrome_id.to_string(), path.to_string()).await),
            (None, None) => self.resolver.answers_at(navidrome_id, path).await,
        }
    }

    /// The trash this executor moves originals to (tests).
    #[cfg(test)]
    pub(crate) fn quarantine(&self) -> &Arc<LibraryActionQuarantine> {
        &self.quarantine
    }

    /// Where a replacement may come from, in the order tried. Better quality uses the upgrade
    /// sources that are set up and can search now (never YouTube, whose MP3 a lossless check
    /// refuses anyway), and searches the slow way, because nobody is waiting (#70). Wrong song and
    /// wrong version use the download source, except that Lidarr there means Lidarr too: before,
    /// those replacements went to Soulseek whatever was configured. A None entry is the default.
    /// A source picked by the request (`only`) is the one tried for any of the three, and none
    /// when it is Soulseek and Soulseek is out.
    pub async fn sources_for(
        &self,
        action: LibraryAction,
        only: Option<DownloadSource>,
    ) -> Vec<Option<DownloadSource>> {
        if matches!(
            action,
            LibraryAction::BetterQuality | LibraryAction::WrongSong | LibraryAction::WrongVersion
        ) && let Some(picked) = only
        {
            return if picked == DownloadSource::Soulseek && self.soulseek_out().await {
                Vec::new()
            } else {
                vec![Some(picked)]
            };
        }
        if action == LibraryAction::BetterQuality {
            // Without the plan (hosts that build the executor by hand): Soulseek, as it always was.
            let Some(sources) = &self.sources else {
                return if self.soulseek_out().await {
                    Vec::new()
                } else {
                    vec![Some(DownloadSource::Soulseek)]
                };
            };
            return sources.available().await.into_iter().map(Some).collect();
        }
        let lidarr_hearts = self.settings.current().subsonic.download_source == DownloadSource::Lidarr
            && self
                .sources
                .as_ref()
                .is_some_and(|s| s.plan().contains(&DownloadSource::Lidarr));
        if lidarr_hearts {
            vec![Some(DownloadSource::Lidarr), None]
        } else {
            vec![None]
        }
    }

    async fn waiting_for_soulseek(&self) -> bool {
        match &self.sources {
            Some(sources) => sources.waiting_for_soulseek().await,
            None => self.soulseek_out().await,
        }
    }

    /// Whether a wait on Mornye's check may end before its pause does (see
    /// [`UpgradeSources::mornye_wait_over`]).
    pub async fn mornye_wait_over(&self, hold: &MornyeHold) -> bool {
        match &self.sources {
            Some(sources) => sources.mornye_wait_over(&hold.url, &hold.labels).await,
            None => true,
        }
    }

    /// slskd is in use, by [`UpgradeSources::slskd_in_use_with`] on this executor's link.
    pub fn slskd_in_use(&self, soulseek: &octo_core::settings::SoulseekSettings) -> bool {
        UpgradeSources::slskd_in_use_with(soulseek, self.soulseek_link.as_deref())
    }

    async fn soulseek_out(&self) -> bool {
        match &self.soulseek_link {
            Some(link) => link
                .read(false)
                .await
                .is_some_and(|reading| reading.link == SoulseekLinkState::NotLoggedIn),
            None => false,
        }
    }

    /// Whether the person asking for a replacement had favorited the song. False when nothing
    /// will replace it, when the request carries no sign-in (playlist actions never do), or when
    /// Navidrome cannot say.
    pub async fn was_starred_by_requester(&self, request: &LibraryActionRequest) -> bool {
        if !matches!(
            request.action,
            LibraryAction::WrongSong | LibraryAction::WrongVersion | LibraryAction::BetterQuality
        ) {
            return false;
        }
        let (Some(credential), Some(stars)) = (&request.credential, &self.stars) else {
            return false;
        };
        stars.is_starred(credential, &request.navidrome_id).await
    }

    /// Why a replacement is not good enough to keep, or None when it is. With `any_quality`, a
    /// replacement the person said to take whatever its quality only has to have arrived.
    fn unacceptable_with_pass(
        passes: &PassSet,
        action: LibraryAction,
        path: &str,
        original: &ResolvedSongFile,
        any_quality: bool,
        has_fix_spec: bool,
    ) -> Result<Option<String>, GatedFsError> {
        if path.is_empty() {
            return Ok(Some("never arrived".into()));
        }
        let stat = match gated_fs::stat(passes, path) {
            Ok(stat) if stat.is_file() => stat,
            Ok(_) => return Ok(Some("never arrived".into())),
            Err(err) if err.is_not_found() => return Ok(Some("never arrived".into())),
            Err(err) => return Err(err),
        };
        let length = stat.len() as i64;
        if length == 0 {
            return Ok(Some("was empty".into()));
        }
        if action != LibraryAction::BetterQuality || any_quality || has_fix_spec {
            return Ok(None);
        }
        const LOSSLESS: [&str; 6] = [".flac", ".wav", ".aiff", ".aif", ".alac", ".ape"];
        let ext = extension(path);
        if !LOSSLESS
            .iter()
            .any(|l| octo_core::common::dotnet::eq_ignore_case(l, &ext))
        {
            return Ok(Some("is not lossless".into()));
        }
        if length <= original.size_bytes {
            return Ok(Some("is no larger than the original".into()));
        }
        Ok(None)
    }

    /// Better quality means genuinely lossless: a FLAC made from an MP3 is no upgrade over the MP3
    /// it replaces, and over a real FLAC it is a downgrade. None when the spectrum says nothing
    /// against it, which includes the check being off or unable to run.
    pub fn not_really_lossless(report: &SpectrumReport) -> Option<String> {
        report
            .is_likely_lossy()
            .then(|| format!("is {}", report.describe()))
    }

    async fn spectrum_of(&self, path: &str) -> SpectrumReport {
        let settings = self.settings.current().soulseek.clone();
        match &self.spectrum {
            Some(spectrum) if settings.detect_transcodes => {
                while_child_reads(
                    Path::new(path),
                    spectrum.analyze(
                        Path::new(path),
                        settings.effective_transcode_check_timeout_seconds(),
                    ),
                )
                .await
            }
            _ => SpectrumReport::unknown("not checked", 0),
        }
    }

    /// What a Wrong song's or Wrong version's original says it is by its own sound: a person's
    /// action asks on the person's lane, any other on the bulk lane. Nothing is known without the
    /// kept-file checks, which read it.
    async fn original_sound(
        &self,
        request: &LibraryActionRequest,
        original: &ResolvedSongFile,
    ) -> OriginalSound {
        let Some(kept) = self.kept.get() else {
            return OriginalSound::Unread;
        };
        // A person pressing Wrong song or Wrong version waits on the person lane; background
        // sweeps wait on the bulk lane.
        let class = if request.by_person || request.credential.is_some() {
            LookupClass::Person
        } else {
            LookupClass::Bulk
        };
        kept.original_sound(&original.absolute_path, original.duration_seconds, class)
            .await
    }

    /// Whether `candidate` is the very master of the library file `original`, window by window,
    /// both ways. False when it cannot be told.
    async fn is_original_master_with_pass(
        &self,
        passes: &PassSet,
        candidate: &str,
        original: &str,
    ) -> Result<bool, GatedFsError> {
        let Some(master) = self.master.get() else {
            return Ok(false);
        };
        Ok(matches!(
            master
                .check_once_with_pass(
                    passes,
                    HeardAudio::File(PathBuf::from(original)),
                    Path::new(candidate),
                )
                .await?,
            HeardMaster::Same
        ))
    }

    /// The words a refused replacement ends with: the reason as a sentence about it, or a copy
    /// picked for a Wrong version that is the very master refused, in the words for that.
    fn refused_words(problem: &str, earlier: &str) -> String {
        if problem == Self::SAME_AS_REJECTED {
            Self::SAME_AS_REJECTED.to_string()
        } else {
            format!("The replacement {problem}, so nothing changed.{earlier}")
        }
    }

    /// Remember the peer that delivered a wrong file, so the ranking never offers it again.
    ///
    /// Only possible when the download recorded who sent it, which Octo started doing alongside
    /// this feature. For a file downloaded before that, or one Octo never downloaded, there is
    /// nothing to blacklist and the re-acquire is an ordinary search.
    /// Denies the Soulseek file the original came from, when Octo knows who sent it, and says
    /// which one it denied.
    async fn blacklist_source(
        &self,
        original: &ResolvedSongFile,
        request: &LibraryActionRequest,
        scope: &SongScope,
    ) -> Option<DeniedSource> {
        if !self.settings.current().soulseek.verify_downloads {
            return None;
        }

        let mapping = self
            .library
            .find_mapping_by_tags(
                Some(&original.artist),
                Some(&original.title),
                Some(&original.album),
            )
            .await;

        let peer = mapping
            .as_ref()
            .and_then(|m| m.source_peer.clone())
            .filter(|p| !p.is_empty());
        let file = mapping
            .as_ref()
            .and_then(|m| m.source_file.clone())
            .filter(|f| !f.is_empty());
        let (Some(peer), Some(file)) = (peer, file) else {
            info!(
                "Library action Wrong song: no record of who sent '{} - {}', so the search runs again without a blacklist",
                original.artist, original.title
            );
            return None;
        };

        // Refused for the replacement's song only. A file refused for it already was not refused
        // by this action, so Put back leaves it refused.
        denied_source(
            &self.rejected_peers,
            scope,
            peer,
            file,
            &format!("reported as the wrong song by {}", request.username),
            &format!("{} - {}", original.artist, original.title),
        )
    }

    /// The gate a replacement's file is judged by when no heart's kept gate judges it: origin
    /// Replacement, R as [`replacement_r`] gives it from the catalog's answer for the minted song
    /// `external_id`. With it, whether the import rule holds the file to R. `carried` is the length
    /// the action states ([`carried_length`], worked out once beside the routing's mint): the
    /// gate's expectation, and what its R is asked with.
    async fn replacement_gate(
        &self,
        request: &LibraryActionRequest,
        external_id: &str,
        kept: bool,
        original_clear: Option<&HeardRecording>,
        routing: &SoulseekRouting,
        carried: Option<u32>,
    ) -> Option<(HeartGate, bool)> {
        if kept {
            return None;
        }
        let catalog = match self.identities.get() {
            Some(identities) => {
                identities
                    .catalog_r(
                        SoulseekMetadataService::PROVIDER_NAME,
                        external_id,
                        &request.username,
                        carried,
                    )
                    .await
            }
            None => CatalogR::Unknown,
        };
        let named = HeardRecording {
            isrcs: routing
                .isrc
                .as_deref()
                .and_then(SongIdentity::normalize_isrc)
                .into_iter()
                .collect(),
            title: routing.title.clone().unwrap_or_default(),
            artist: routing.artist.clone().unwrap_or_default(),
            ..Default::default()
        };
        let (r, import_rule) = replacement_r(request.action, kept, original_clear, catalog, named)?;
        Some((
            HeartGate {
                user: request.username.trim().to_string(),
                origin: AcquisitionOrigin::Replacement,
                r: Some(r),
                heard: None,
                heard_seconds: None,
                expected_seconds: match carried {
                    Some(seconds) => ExpectedSeconds::Some(seconds),
                    None => ExpectedSeconds::NotComputed,
                },
                legacy_heard_seconds: None,
                keyless_clip: octo_core::fingerprint::keyless::KeylessClip::NotAsked,
                reading: HeardReading::NotHeard,
            },
            import_rule,
        ))
    }

    fn entry(
        request: &LibraryActionRequest,
        resolved: Option<&ResolvedSongFile>,
        state: StoredActionState,
        detail: Option<&str>,
        stamp: JournalStamp,
    ) -> LibraryActionEntry {
        LibraryActionEntry {
            key: LibraryActionJournal::make_key(
                request.action,
                &request.navidrome_id,
                if resolved.is_none() {
                    "unresolved"
                } else {
                    "pending"
                },
            ),
            action: request.action,
            navidrome_id: request.navidrome_id.clone(),
            username: request.journal_name.username(&request.username),
            title: resolved.map(|r| r.title.clone()).unwrap_or_default(),
            artist: resolved.map(|r| r.artist.clone()).unwrap_or_default(),
            album: resolved.map(|r| r.album.clone()).unwrap_or_default(),
            source_path: resolved.map(|r| r.absolute_path.clone()),
            quarantine_path: None,
            resolution: resolved.map(|r| r.source),
            state,
            detail: detail.map(str::to_string),
            dry_run: stamp.rehearsed,
            via: stamp.via,
            at_utc: Utc::now(),
            history_kept: None,
            revealed_path: None,
            copy: request.only_a_copy,
            download_allowed: false,
            denied_source: None,
            ..Default::default()
        }
    }
}

fn resolved_facts(key: &str, resolved: &ResolvedSongFile) -> Facts {
    Facts {
        key: key.to_string(),
        source_path: Some(get_full_path(&resolved.absolute_path)),
        title: resolved.title.clone(),
        artist: resolved.artist.clone(),
        album: resolved.album.clone(),
        match_key: SongIdentity::match_key(&resolved.artist, &resolved.title),
        resolution: Some(path_source_to_resolution(resolved.source)),
    }
}

fn outcome_to_driver(outcome: &LibraryActionOutcome) -> Outcome {
    Outcome {
        state: outcome.state.to_outcome_state(),
        detail: outcome.detail.clone(),
        code: outcome.code.clone(),
        new_path: outcome.new_path.clone(),
        quarantine_path: outcome.quarantine_path.clone(),
        mornye_wait: outcome.mornye_wait.as_deref().map(|pause| PauseWindow {
            until_ms: utc_to_ledger_time(pause.until_utc),
            labels: pause.labels.clone(),
            holding: pause.holding.clone(),
            url: pause.url.clone(),
        }),
    }
}

fn outcome_from_driver(outcome: Outcome) -> LibraryActionOutcome {
    LibraryActionOutcome {
        state: LibraryActionState::from_outcome_state(outcome.state),
        detail: outcome.detail,
        code: outcome.code,
        new_path: outcome.new_path,
        quarantine_path: outcome.quarantine_path,
        mornye_wait: outcome.mornye_wait.map(|window| {
            Box::new(octo_core::spotiflac::check::CheckPause {
                until_utc: ledger_time_to_utc(window.until_ms),
                labels: window.labels,
                holding: window.holding,
                url: window.url,
            })
        }),
    }
}

fn folder_unavailable_outcome(target: Target) -> LibraryActionOutcome {
    match target {
        Target::MusicRoot => LibraryActionOutcome::coded(
            LibraryActionState::FolderUnavailable,
            "The music folder is not available right now, so nothing was changed.",
            Some(LibraryActionCodes::MUSIC_FOLDER_UNAVAILABLE),
        ),
        Target::Pool => LibraryActionOutcome::coded(
            LibraryActionState::FolderUnavailable,
            "The family folder is not available right now, so nothing was changed.",
            Some(LibraryActionCodes::POOL_FOLDER_UNAVAILABLE),
        ),
    }
}

fn pending_line_for(_action: LibraryAction, target: Option<Target>) -> &'static str {
    match target {
        Some(Target::MusicRoot) => "Will finish when the music folder answers.",
        Some(Target::Pool) => "Will finish when the members folder answers.",
        None => "Will finish when the folders answer.",
    }
}

fn answer_to_http_outcome(
    action: LibraryAction,
    answer: ActionAnswer,
    waiting_target: Option<Target>,
) -> anyhow::Result<LibraryActionOutcome> {
    match answer {
        ActionAnswer::Done(outcome) => Ok(outcome_from_driver(outcome)),
        ActionAnswer::Pending { line, .. } => Ok(LibraryActionOutcome::said(
            LibraryActionState::Pending,
            line.unwrap_or_else(|| pending_line_for(action, waiting_target).to_string()),
        )),
        ActionAnswer::Closed { target } => Ok(folder_unavailable_outcome(root_to_target(target))),
        ActionAnswer::Unsaved { line } => Ok(LibraryActionOutcome::said(LibraryActionState::Failed, line)),
        ActionAnswer::Errored(msg) => Err(anyhow::anyhow!(msg)),
        ActionAnswer::Deciding => Err(anyhow::anyhow!(ACTION_STOPPED_LINE)),
    }
}

fn fire_listeners(listeners: &[OnReplacementQueued], provider: &str, external_id: &str) {
    for listener in listeners {
        let told = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| listener(provider, external_id)));
        if told.is_err() {
            debug!("Replacement listener failed: it panicked");
        }
    }
}

fn log_anomaly(action_id: &ActionKey, anomaly: Anomaly) {
    warn!(
        target: "library_actions",
        "Action driver anomaly for {}: {anomaly:?}",
        action_id.as_str()
    );
}

struct AdoptedDiskState {
    quarantine: Option<String>,
    revealed: Option<String>,
    source_present: bool,
    moved_elsewhere: bool,
}

struct WorkerParts {
    action_id: ActionKey,
    worker: WorkerId,
    request: LibraryActionRequest,
    input: RootSignal<WorkerInput>,
    share: BusyGuard,
    dry_run: bool,
}

enum TurnOutcome {
    Gone,
    Refused { line: String },
    Go(WorkerParts),
}

fn is_gate_or_lost_disk_gated(err: &GatedFsError) -> bool {
    err.is_stale() || err.is_needs_gate() || err.as_root_file().is_some_and(RootFileError::is_lost_disk)
}

/// Rebuilds a [`LibraryActionRequest`] from a persisted journal entry for an adopted re-run.
/// Credential and listener start empty because the worker reads them from [`Joiners`].
pub(crate) fn rebuild_rerun_request(
    entry: &LibraryActionEntry,
    adopted: &dyn Fn(&str) -> LibraryActionPolicy,
) -> LibraryActionRequest {
    let asker = if !entry.asker.is_empty() {
        entry.asker.clone()
    } else {
        entry.username.clone()
    };
    let policy = adopted(&asker);
    let journal_name = if entry.username.is_empty() {
        JournalName::Shown(None)
    } else if entry.username != asker {
        JournalName::Shown(Some(entry.username.clone()))
    } else {
        JournalName::Asker
    };
    LibraryActionRequest {
        action: entry.action,
        navidrome_id: entry.navidrome_id.clone(),
        username: asker,
        credential: None,
        on_replacement_queued: None,
        only_a_copy: entry.copy,
        only_source: entry.only_source,
        anyway: entry.anyway.clone(),
        picked: entry.picked || entry.key.ends_with(PICK_SUFFIX),
        picked_id: entry.picked_id.clone(),
        action_id: entry.action_id.clone(),
        patience: None,
        by_person: entry.by_person,
        journal_name,
        fix_spec: None,
        edit_scope: None,
        policy,
        scope: EditScope::Any,
    }
}

/// Adopts loaded non-keep-marks pending entries synchronously in memory during executor
/// construction: settles promise-refused entries as failed, forgets untouched unpromised
/// action-id entries, and opens rows, [`Joiners`] seats, and busy guards for the rest.
fn adopt_loaded_entries(journal: &Arc<LibraryActionJournal>, joiners: &Arc<Joiners>) -> Vec<AdoptedEntry> {
    let mut adopted = Vec::new();
    let pending = journal.pending();
    for entry in pending
        .into_iter()
        .filter(|entry| !entry.key.contains(KEEP_MARKS_MARK))
    {
        let existing_id = entry
            .action_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .map(str::to_string);

        // A promise-save refusal is never adopted to run, even if `promised` was also set on disk.
        if entry.refused {
            let target = match existing_id {
                Some(id) => EntryTarget::Id(ActionKey::new(id)),
                None => EntryTarget::Key(entry.key.clone()),
            };
            let outcome = journal.apply(Edit::Complete {
                target,
                state: EntryState::Failed,
                detail: Some(String::from(UNRECORDED_LINE)),
                quarantine_path: None,
                history_kept: None,
                revealed_path: None,
                at_ms: Some(utc_to_ledger_time(Utc::now())),
                close_row: None,
            });
            if outcome.changed > 0 {
                journal.want_saved(outcome.seq);
            }
            continue;
        }

        // An untouched, unpromised action-id entry never reached pre-touch and made no promise.
        let untouched = entry.source_path.as_deref().is_none_or(str::is_empty)
            && entry.quarantine_path.as_deref().is_none_or(str::is_empty)
            && entry.revealed_path.as_deref().is_none_or(str::is_empty);
        if let Some(ref id) = existing_id
            && untouched
            && !entry.promised
            && entry.waiting_for_folder.is_none()
        {
            let outcome = journal.apply(Edit::Forget {
                id: ActionKey::new(id.clone()),
                close_row: None,
            });
            if outcome.changed > 0 {
                journal.want_saved(outcome.seq);
            }
            continue;
        }

        let target = match existing_id.as_deref() {
            Some(id) => EntryTarget::Id(ActionKey::new(id.to_string())),
            None => EntryTarget::Key(entry.key.clone()),
        };
        let target_is_non_empty = match &target {
            EntryTarget::Id(id) => !id.as_str().is_empty(),
            EntryTarget::Key(key) => !key.is_empty(),
        };
        let fallback_target = match existing_id.as_deref() {
            Some(id) => EntryTarget::Id(ActionKey::new(id.to_string())),
            None => EntryTarget::Key(entry.key.clone()),
        };
        let action_id =
            ActionKey::new(existing_id.unwrap_or_else(|| format!("act-{}", uuid::Uuid::new_v4())));
        let open_key = open_key_of(&entry);
        let (answer_tx, answer_rx) = root_channel(ActionAnswer::Deciding);
        let answer_tx = Arc::new(answer_tx);
        let asks_tx = Arc::new(RootSend::new(Asks::default()));
        let asks_rx = asks_tx.subscribe();
        let row = OpenRow {
            id: action_id.clone(),
            answer: answer_rx,
            asks: asks_tx,
        };

        let asker = if !entry.asker.is_empty() {
            entry.asker.clone()
        } else {
            entry.username.clone()
        };
        let names = if asker.is_empty() { Vec::new() } else { vec![asker] };
        // Adopted seats always start with `queued: None` so joiners never hear a dead download id
        // from before the restart.
        joiners.insert_fresh(
            action_id.clone(),
            JoinerSeat {
                names,
                policies: Vec::new(),
                credential: None,
                listeners: Vec::new(),
                queued: None,
                sealed: false,
            },
        );

        if !journal.adopt_entry(target, action_id.clone(), open_key.clone(), row) {
            let _ = joiners.remove(&action_id);
            if target_is_non_empty {
                let outcome = journal.apply(Edit::Complete {
                    target: fallback_target,
                    state: EntryState::Skipped,
                    detail: Some(LibraryActionExecutor::BUSY_TEXT.into()),
                    quarantine_path: None,
                    history_kept: None,
                    revealed_path: None,
                    at_ms: Some(utc_to_ledger_time(Utc::now())),
                    close_row: None,
                });
                if outcome.changed > 0 {
                    journal.want_saved(outcome.seq);
                }
            }
            continue;
        }

        let mut busy_keys = vec![BusyKey::Song(entry.navidrome_id.clone())];
        if let Some(source) = entry.source_path.as_deref().filter(|p| !p.is_empty()) {
            busy_keys.push(BusyKey::Path(get_full_path(source)));
        }
        let guard = journal.take(&busy_keys);
        let mut entry = entry;
        entry.action_id = Some(action_id.as_str().to_string());

        adopted.push(AdoptedEntry {
            id: action_id,
            open_key,
            entry,
            answer_tx,
            asks_rx,
            guard,
        });
    }
    adopted
}

/// Scans recorded trash folders from `started_at`'s UTC day through today through `passes` for a
/// quarantine manifest whose `action_id` matches `action_id`, recovering moves whose journal save
/// did not land before a restart.
fn find_quarantine_by_action_id_with_pass(
    quarantine: &LibraryActionQuarantine,
    passes: &PassSet,
    music_root: &str,
    source_path: &str,
    action_id: &str,
    started_at: chrono::DateTime<Utc>,
) -> Result<Option<(String, QuarantineManifest)>, GatedFsError> {
    let full_root = get_full_path(music_root);
    let full_source = get_full_path(source_path);
    if !is_inside(&full_source, &full_root) {
        return Ok(None);
    }
    let relative = get_relative_path(&full_root, &full_source);
    let today = Utc::now().date_naive();
    let earliest = today - TimeDelta::days(365);
    let start_day = started_at.date_naive().clamp(earliest, today);
    let mut days = Vec::new();
    let mut day = start_day;
    while day <= today {
        days.push(day.format("%Y-%m-%d").to_string());
        let Some(next) = day.succ_opt() else {
            break;
        };
        day = next;
    }

    for trash_name in quarantine.trash_folder_names() {
        let trash_root = combine(music_root, &trash_name);
        for day_str in &days {
            let base = combine(&combine(&trash_root, day_str), &relative);
            let dir = match Path::new(&base).parent() {
                Some(parent) if !parent.as_os_str().is_empty() => parent.to_string_lossy().into_owned(),
                _ => continue,
            };
            let entries = match gated_fs::read_dir(passes, &dir) {
                Ok(entries) => entries,
                Err(err) if err.is_not_found() => continue,
                Err(err) if is_gate_or_lost_disk_gated(&err) => return Err(err),
                Err(_) => continue,
            };
            for item in entries {
                let name = item.name.to_string_lossy();
                let Some(audio_name) = name.strip_suffix(LibraryActionQuarantine::MANIFEST_SUFFIX) else {
                    continue;
                };
                let kind = match item.kind {
                    Some(kind) => kind,
                    None => {
                        let manifest_path = combine(&dir, &name);
                        match gated_fs::lstat(passes, &manifest_path) {
                            Ok(stat) => stat.kind,
                            Err(err) if err.is_not_found() => continue,
                            Err(err) if is_gate_or_lost_disk_gated(&err) => return Err(err),
                            Err(_) => continue,
                        }
                    }
                };
                if kind != EntryKind::File {
                    continue;
                }
                let candidate_trash = combine(&dir, audio_name);
                if let Ok(Some(note)) = quarantine.read_note_with_pass(passes, &candidate_trash)?
                    && note.action_id.as_deref() == Some(action_id)
                    && gated_fs::is_file(passes, &candidate_trash)?
                {
                    return Ok(Some((candidate_trash, note)));
                }
            }
        }
    }
    Ok(None)
}

/// The extension of `path` with its dot (".flac"), or empty when it has none.
fn extension_of(path: &str) -> String {
    Path::new(path)
        .extension()
        .map(|extension| format!(".{}", extension.to_string_lossy()))
        .unwrap_or_default()
}

/// The known replacement an action records before its replacement moves in, so the song keeps
/// its id when the replacement has another name.
#[derive(Default)]
struct KnownSwap {
    begun: Mutex<Option<(String, KnownReplace)>>,
}

impl KnownSwap {
    /// Where the replacement lands when it takes the original's name with its own extension, or
    /// `None` when that is the original's own path or another file holds it.
    async fn target_with_pass(
        handoff: &ReplacementHandoff,
        passes: &PassSet,
        candidate: &str,
    ) -> Option<String> {
        handoff
            .target_for_with_pass_async(passes, &extension_of(candidate))
            .await
            .ok()
            .flatten()
    }

    /// Records `original` replaced by the file about to land at `target`. Nothing without a
    /// library, without a target, or when the target is the original's own path. A record made
    /// earlier for this action is settled from the disk first.
    async fn begin(
        &self,
        known: Option<&Arc<dyn KnownReplacements>>,
        original: &str,
        target: Option<String>,
    ) {
        let (Some(known), Some(target)) = (known, target) else {
            return;
        };
        if target == original {
            return;
        }
        let Some(begun) = known.begin(&[PathBuf::from(original)], Path::new(&target)).await else {
            return;
        };
        let earlier = self.begun.lock().replace((target, begun));
        if let Some((_, earlier)) = earlier {
            earlier.failed().await;
        }
    }

    /// Settles the record: kept when the replacement moved in at its target, else settled from
    /// what is on disk.
    async fn settle(&self, revealed: Option<&str>) {
        let taken = self.begun.lock().take();
        let Some((target, begun)) = taken else {
            return;
        };
        if revealed == Some(target.as_str()) {
            begun.landed().await;
        } else {
            begun.failed().await;
        }
    }
}

/// What the admission check and the reveal note share: one replacement's original, where it
/// started, and where it went once it was moved out.
struct Admission {
    executor: Arc<LibraryActionExecutor>,
    action: LibraryAction,
    username: String,
    action_id: ActionKey,
    original: ResolvedSongFile,
    music_root: String,
    started_last_write: i64,
    quarantine_path: Mutex<Option<String>>,
    handoff: OnceLock<Weak<ReplacementHandoff>>,
    driver_inbox: MailboxSend<DriverMsg>,
    worker_id: WorkerId,
    /// The person said to take the replacement whatever its quality.
    any_quality: bool,
    /// The outside songs the original was mapped as, forgotten before a download that could not
    /// carry its identity: saved with the original once it is in the trash.
    forgotten: Mutex<Vec<LocalSongMapping>>,
    /// A copy picked for a Wrong version: refused when it is the original's very master.
    picked: bool,
    has_picked_id: bool,
    /// The known replacement recorded before the swap.
    known: KnownSwap,
    fix_spec: Option<Arc<FixSpec>>,
    edit_scope: Option<EditScope>,
    candidate_deps: Arc<CandidateCheckDeps>,
    /// The original's whole sound and names, read while AcoustID could not be asked, for a copy
    /// that is not a pick; None when every copy is judged as before.
    keyless: Option<SoundFile>,
    /// The handoff the current download carries: its `arrived` has the copy's own title and
    /// album, which the original's identity has replaced in the staged file by admit time.
    link: Mutex<std::sync::Weak<ReplacementHandoff>>,
}

impl Admission {
    /// The handoff over this admission's check and note.
    fn handoff(self: Arc<Self>, identity: KeptIdentity) -> ReplacementHandoff {
        let admit: BeforeReveal = Arc::new(move |_candidate: String| {
            async move { Some(crate::services::gate::tag_commit::words::NOT_SAFE.to_string()) }.boxed()
        });
        let admitting_gated = self.clone();
        let admit_gated: BeforeRevealWithPass = Arc::new(move |passes: PassSet, candidate: String| {
            let admission = admitting_gated.clone();
            async move { admission.admit_with_pass(&passes, &candidate).await }.boxed()
        });
        let admitting_locks = self.clone();
        let admit_locks: BeforeRevealWithLocks =
            Arc::new(move |lock_only: LockOnly, passes: PassSet, candidate: String| {
                let admission = admitting_locks.clone();
                async move {
                    let lref = LocksRef::from_lock_only(&lock_only);
                    admission.admit_with_locks(Some(lref), &passes, &candidate).await
                }
                .boxed()
            });
        let quarantine = Arc::clone(&self.executor.quarantine);
        let mark_revealing: MarkRevealing = Arc::new(move |passes: &PassSet, qpath: &str, target: &str| {
            quarantine.write_revealing_to_with_pass(passes, qpath, target)
        });
        let revealing = self.clone();
        let revealed: OnRevealed = Arc::new(move |path: &str| revealing.revealed(path));
        let ids_for_change = Arc::clone(&self.executor.ids);
        let song_id_for_change = self.original.navidrome_id.clone();
        let after_commit: OnRevealed = Arc::new(move |_path: &str| {
            ids_for_change.record_library_change(&song_id_for_change);
        });
        let mut handoff = LibraryActionExecutor::handoff_for(&self.original, identity, admit, Some(revealed))
            .with_gated_admit(admit_gated)
            .with_gated_admit_locks(admit_locks)
            .with_mark_revealing(mark_revealing)
            .with_after_commit(after_commit);
        if let Some(own_library) = self.executor.own_library.get() {
            handoff = handoff.with_own_library(Arc::clone(own_library));
        }
        if let Some(spec) = &self.fix_spec {
            handoff = handoff.with_fix_spec(Arc::clone(spec));
        }
        if let Some(scope) = &self.edit_scope {
            handoff = handoff.with_edit_scope(scope.clone());
        }
        handoff
    }

    async fn admit_with_pass(&self, passes: &PassSet, candidate: &str) -> Result<Option<String>, Exit> {
        self.admit_with_locks(None, passes, candidate).await
    }

    async fn admit_with_locks(
        &self,
        locks: Option<LocksRef<'_>>,
        passes: &PassSet,
        candidate: &str,
    ) -> Result<Option<String>, Exit> {
        let executor = &self.executor;
        let mut problem = LibraryActionExecutor::unacceptable_with_pass(
            passes,
            self.action,
            candidate,
            &self.original,
            self.any_quality,
            self.fix_spec.is_some(),
        )
        .map_err(gated_to_exit)?;
        if problem.is_none()
            && self.action == LibraryAction::BetterQuality
            && !self.any_quality
            && self.fix_spec.is_none()
        {
            problem = LibraryActionExecutor::not_really_lossless(&executor.spectrum_of(candidate).await);
        }
        if problem.is_some() {
            return Ok(problem);
        }
        if let Some(spec) = &self.fix_spec {
            let song = octo_core::models::domain::Song {
                id: self.original.navidrome_id.clone(),
                title: self.original.title.clone(),
                artist: self.original.artist.clone(),
                album: self.original.album.clone(),
                duration: self.original.duration_seconds,
                ..Default::default()
            };
            let duration_s = f64::from(self.original.duration_seconds.unwrap_or(0).max(0));
            if let CandidateCheckOutcome::Reject(rejection) = evaluate_fix_candidate(
                spec,
                Path::new(candidate),
                &song,
                None,
                None,
                duration_s,
                None,
                executor.bad_copies.get().map(Arc::as_ref),
                &self.candidate_deps,
            )
            .await
            {
                return Ok(Some(rejection.reason));
            }
        } else if self.action == LibraryAction::BetterQuality
            && !self.any_quality
            && !self.picked
            && !self.has_picked_id
        {
            let duration_s = f64::from(self.original.duration_seconds.unwrap_or(0).max(0));
            if let CandidateCheckOutcome::Reject(rejection) = evaluate_better_quality_vocal_guard(
                self.any_quality,
                Path::new(&self.original.absolute_path),
                &self.original.title,
                &self.original.album,
                duration_s,
                Path::new(candidate),
                duration_s,
                None,
                None,
                &self.candidate_deps,
            )
            .await
            {
                return Ok(Some(rejection.reason));
            }
        }
        if self.picked
            && executor
                .is_original_master_with_pass(passes, candidate, &self.original.absolute_path)
                .await
                .map_err(gated_to_exit)?
        {
            return Ok(Some(LibraryActionExecutor::SAME_AS_REJECTED.to_string()));
        }
        if let (Some(original), Some(kept)) = (&self.keyless, executor.kept.get()) {
            let mut copy = SoundFile::read(kept, candidate).await;
            // The staged file's tags are the original's by now; the copy's own are the ones the
            // download read as it arrived.
            let arrived = self.link.lock().upgrade().and_then(|handoff| handoff.arrived());
            if let Some(arrived) = arrived {
                copy.names = FileNames {
                    title: arrived.title.filter(|title| !title.trim().is_empty()),
                    album: arrived.album.filter(|album| !album.trim().is_empty()),
                    file: None,
                };
            }
            if let Some(problem) = keyless_refusal(self.action, original, &copy) {
                return Ok(Some(problem.to_string()));
            }
            info!(
                "Library action {}: {candidate} passed the sound comparison with {}",
                action_name(self.action),
                self.original.absolute_path
            );
        }
        let (changed, mut before_stat) = {
            let child = passes.for_child();
            let orig_path = self.original.absolute_path.clone();
            let expected_size = self.original.size_bytes;
            let started_ticks = self.started_last_write;
            gated_fs::run_blocking(move || match gated_fs::stat(&child, &orig_path) {
                Ok(stat) if stat.is_file() => {
                    let ticks = stat
                        .modified_system_time()
                        .map(|m| dotnet_ticks(chrono::DateTime::<Utc>::from(m)))
                        .unwrap_or(MISSING_TICKS);
                    let changed = stat.len() as i64 != expected_size || !same_second(ticks, started_ticks);
                    Ok((changed, Some(fs_stat(&stat))))
                }
                Ok(_) => Ok((true, None)),
                Err(err) if err.is_not_found() => Ok((true, None)),
                Err(err) => Err(err),
            })
            .await
            .map_err(gated_to_exit)?
        };
        if changed {
            return Ok(Some("found the original changed while it was downloading".into()));
        }
        if let (Some(pool), Some(lref)) = (executor.pool.get(), locks) {
            let pool_clone = Arc::clone(pool);
            let child = passes.for_child();
            let orig_path = self.original.absolute_path.clone();
            let personal_user = match &self.edit_scope {
                Some(EditScope::PersonalOnly { user, .. }) => Some(user.clone()),
                _ => None,
            };
            let pooled = gated_fs::run_blocking(move || match personal_user.as_deref() {
                Some(user) => pool_clone
                    .is_pooled_for_with_pass(&child, user, &orig_path)
                    .map(|p| p.map(|pool_path| (user.to_string(), pool_path))),
                None => pool_clone.pooled_owner_of_with_pass(&child, &orig_path),
            })
            .await
            .map_err(gated_to_exit)?;
            if let Some((owner, pool_path)) = pooled {
                let _ = pool
                    .detach_for_edit_in_part(lref, passes, &pool_path, &owner)
                    .await?;
                let child = passes.for_child();
                let orig_path = self.original.absolute_path.clone();
                if let Some(detached_stat) =
                    gated_fs::run_blocking(move || match gated_fs::stat(&child, &orig_path) {
                        Ok(st) if st.is_file() => Ok(Some(fs_stat(&st))),
                        Ok(_) => Ok(None),
                        Err(err) if err.is_not_found() => Ok(None),
                        Err(err) => Err(err),
                    })
                    .await
                    .map_err(gated_to_exit)?
                {
                    before_stat = Some(detached_stat);
                }
            }
            let child = passes.for_child();
            let orig_path = self.original.absolute_path.clone();
            let still_linked = gated_fs::run_blocking(move || match gated_fs::lstat(&child, &orig_path) {
                Ok(stat) => Ok(stat.is_symlink()),
                Err(err) if err.is_not_found() => Ok(false),
                Err(err) => Err(err),
            })
            .await
            .map_err(gated_to_exit)?;
            if still_linked {
                return Ok(Some(
                    "the original is still a symbolic link, so it was left untouched".into(),
                ));
            }
        }
        if let Some(handoff) = self.handoff.get().and_then(Weak::upgrade) {
            if let Some(before) = before_stat {
                handoff.set_before_stat(before);
            }
            if handoff.own_library().is_none() {
                let target = KnownSwap::target_with_pass(&handoff, passes, candidate).await;
                self.known
                    .begin(executor.known.get(), &self.original.absolute_path, target)
                    .await;
            }
        }
        let moved = {
            let quarantine = Arc::clone(&executor.quarantine);
            let original = self.original.clone();
            let music_root = self.music_root.clone();
            let action = self.action;
            let username = self.username.clone();
            let action_id = self.action_id.as_str().to_string();
            let fix_id = self.fix_spec.as_ref().map(|spec| spec.fix_id.clone());
            let child = passes.for_child();
            gated_fs::run_blocking(move || {
                quarantine.move_file_with_fix_id_with_pass(
                    &child,
                    &original,
                    &music_root,
                    action,
                    &username,
                    false,
                    Some(action_id.as_str()),
                    fix_id.as_deref(),
                )
            })
            .await
            .map_err(gated_to_exit)?
        };
        if !moved.moved {
            return Ok(Some(format!(
                "could not take the original's place ({})",
                moved.error.unwrap_or_default()
            )));
        }
        *self.quarantine_path.lock() = moved.quarantine_path.clone();
        if let Some(handoff) = self.handoff.get().and_then(Weak::upgrade) {
            handoff.set_quarantine_path(moved.quarantine_path.clone());
        }
        if let Some(trashed) = moved.quarantine_path.as_deref() {
            let (event, ack_wait) = ActionEvent::with_ack(RecordEdit::Quarantined(trashed.to_string()));
            executor.send_driver_event(&self.driver_inbox, self.worker_id, event);
            if ack_wait.wait().await == AckAnswer::NotSaved {
                #[cfg(test)]
                if let Some(hook) = executor.seams.lock().on_restore.clone() {
                    hook(trashed);
                }
                let put_back = {
                    let quarantine = Arc::clone(&executor.quarantine);
                    let trashed_owned = trashed.to_string();
                    let child = passes.for_child();
                    gated_fs::run_blocking(move || quarantine.restore_with_pass(&child, &trashed_owned, None))
                        .await
                        .map_err(gated_to_exit)?
                };
                if put_back.moved {
                    *self.quarantine_path.lock() = None;
                    if let Some(handoff) = self.handoff.get().and_then(Weak::upgrade) {
                        handoff.clear_quarantine_path();
                    }
                    return Ok(Some(
                        "Could not write the action journal, so the original was put back.".into(),
                    ));
                }
                return Ok(Some(format!(
                    "Could not write the action journal, and could not put the original back ({}).",
                    put_back.error.unwrap_or_default()
                )));
            }
        }
        let mut forgotten = std::mem::take(&mut *self.forgotten.lock());
        match executor
            .library
            .forget_mapping_with_pass(&self.original.absolute_path, passes)
            .await
        {
            Ok(more) => forgotten.extend(more),
            Err(err) if is_gate_or_lost_disk_anyhow(&err) => {
                return Err(exit_from_anyhow(err));
            }
            Err(err) => {
                warn!("Library action: the original's mapping could not be forgotten: {err}");
            }
        }
        if let Some(trashed) = moved.quarantine_path.as_deref()
            && !forgotten.is_empty()
        {
            let quarantine = Arc::clone(&executor.quarantine);
            let trashed_owned = trashed.to_string();
            let child = passes.for_child();
            gated_fs::run_blocking(move || {
                quarantine.record_mappings_with_pass(&child, &trashed_owned, &forgotten)
            })
            .await
            .map_err(gated_to_exit)?;
        }
        Ok(None)
    }

    /// Runs [`Self::admit_with_pass`] under `PlacementGate::outer_loop` for replacements that
    /// completed without a handoff.
    async fn admit_unlocked(
        self: &Arc<Self>,
        unlocked: &mut Unlocked,
        targets: TargetSet,
        candidate: &str,
    ) -> anyhow::Result<Option<String>> {
        self.executor
            .run_gated_parked(
                unlocked,
                targets,
                Some((&self.driver_inbox, self.worker_id)),
                |locks, passes| {
                    let admission = Arc::clone(self);
                    let candidate = candidate.to_string();
                    let child = passes.for_child();
                    Box::pin(async move { admission.admit_with_locks(Some(locks), &child, &candidate).await })
                },
            )
            .await
    }

    /// Recorded asynchronously the moment the replacement is in the original's place, never
    /// blocking the placement callback.
    fn revealed(&self, path: &str) {
        self.executor.send_driver_event(
            &self.driver_inbox,
            self.worker_id,
            ActionEvent::Record {
                record: RecordEdit::Revealed(path.to_string()),
                ack: None,
            },
        );
    }
}

#[cfg(test)]
impl LibraryActionRequest {
    /// A request built the way a music app's is. Its policy is a placeholder that refuses
    /// everything; [`LibraryActionExecutor::apply_app`], or any press of it, puts the app's
    /// policy in when it runs.
    pub(crate) fn app(
        action: LibraryAction,
        navidrome_id: impl Into<String>,
        username: impl Into<String>,
    ) -> Self {
        Self::new(
            action,
            navidrome_id,
            username,
            LibraryActionPolicy::for_run(
                &super::library_action_policy::RunCaller::Display,
                &octo_core::settings::LibraryActionSettings::default(),
            ),
        )
    }
}

#[cfg(test)]
impl LibraryActionExecutor {
    /// [`Self::apply`] with the policy a music app's request has: `App` for the request's
    /// username, over the settings as they are now.
    pub(crate) async fn apply_app(
        self: &Arc<Self>,
        mut request: LibraryActionRequest,
    ) -> anyhow::Result<LibraryActionOutcome> {
        request.policy = LibraryActionPolicy::for_run(
            &super::library_action_policy::RunCaller::App {
                user: Some(request.username.clone()),
            },
            &self.settings.current().library_actions,
        );
        self.apply(request).await
    }

    /// A request still holding [`LibraryActionRequest::app`]'s placeholder policy when it is
    /// pressed takes the app's policy over the settings as they are then, as [`Self::apply_app`]
    /// gives it, whichever entry point the test pressed it through.
    fn press_policy_for_test(&self, request: &mut LibraryActionRequest) {
        if request.policy.shown().is_some() {
            request.policy = LibraryActionPolicy::for_run(
                &super::library_action_policy::RunCaller::App {
                    user: Some(request.username.clone()),
                },
                &self.settings.current().library_actions,
            );
        }
    }
}

/// One file read for the sound comparison: its whole print, its names and its advisory tag.
struct SoundFile {
    print: Option<Vec<u32>>,
    names: FileNames,
    /// The file's own advisory tag: 1 explicit, 2 clean, 0 neither.
    advisory: Option<i32>,
}

impl SoundFile {
    /// The names and advisory `path` carries; no print.
    fn tagged(path: &str) -> Self {
        let facts = read_file_facts(path, true);
        let blank = |text: Option<String>| text.filter(|text| !text.trim().is_empty());
        SoundFile {
            print: None,
            names: FileNames {
                title: blank(facts.title),
                album: blank(facts.album),
                file: Path::new(path)
                    .file_stem()
                    .map(|stem| stem.to_string_lossy().into_owned()),
            },
            advisory: open_tags(path)
                .ok()
                .and_then(|file| tag_writer_extras::read_advisory(&file)),
        }
    }

    /// [`Self::tagged`] with the file's whole print.
    async fn read(kept: &KeptRechecks, path: &str) -> Self {
        let mut file = Self::tagged(path);
        file.print = kept.whole_print(path).await;
        file
    }

    fn seconds(&self) -> Option<f64> {
        self.print.as_ref().map(|print| print.len() as f64 * ITEM_SECONDS)
    }

    /// The advisory as the catalog numbers it, for [`advisory_opposes`].
    fn catalog_status(&self) -> Option<i32> {
        match self.advisory {
            Some(1) => Some(explicit_status::EXPLICIT),
            Some(2) => Some(explicit_status::CLEAN),
            _ => None,
        }
    }

    /// This file's title as a recording, for asking whether another file's names add a version.
    fn recording(&self) -> HeardRecording {
        HeardRecording {
            title: self.names.title.clone().unwrap_or_default(),
            ..Default::default()
        }
    }

    /// Whether either file's names carry a version the other's title does not.
    fn names_differ_in_version(&self, other: &SoundFile) -> bool {
        names_another_version(&other.names, &self.recording())
            || names_another_version(&self.names, &other.recording())
    }

    fn compared(&self, copy: &SoundFile) -> Option<RecordingCompare> {
        Some(compare_recordings(self.print.as_deref()?, copy.print.as_deref()?))
    }
}

/// Why `copy` is refused for `action` by sound, with `original` the file it was to replace or
/// stand in for; None when it is not. Only Better quality, Wrong song and Wrong version judge.
fn keyless_refusal(action: LibraryAction, original: &SoundFile, copy: &SoundFile) -> Option<&'static str> {
    let compared = original.compared(copy);
    let same = matches!(compared, Some(RecordingCompare::Same { .. }));
    let length_fits = length_fits_song(copy.seconds(), original.seconds());
    match action {
        LibraryAction::BetterQuality => {
            if matches!(compared, Some(RecordingCompare::Differs { .. })) {
                return Some(LibraryActionExecutor::OTHER_RECORDING);
            }
            if advisory_opposes(original.catalog_status(), copy.advisory) {
                return Some(LibraryActionExecutor::OTHER_ADVISORY);
            }
            (!(same && length_fits && !original.names_differ_in_version(copy)))
                .then_some(LibraryActionExecutor::NOT_PROVEN_SAME)
        }
        LibraryAction::WrongSong => match (&original.print, &copy.print) {
            (Some(wrong), Some(print)) if sounds_like(wrong, print) => {
                Some(LibraryActionExecutor::SOUNDS_LIKE_WRONG_SONG)
            }
            _ => None,
        },
        LibraryAction::WrongVersion => (same
            && length_fits
            && !original.names_differ_in_version(copy)
            && original.advisory.unwrap_or(0) == copy.advisory.unwrap_or(0))
        .then_some(LibraryActionExecutor::SAME_AS_WRONG_VERSION),
        _ => None,
    }
}

impl LibraryActionExecutor {
    /// The original's reading for the keyless comparison, or None when every copy is judged as
    /// before: AcoustID can be asked, verification is off, the action compares nothing, a heart's
    /// kept file has its own gate, or the copy is one the person picked.
    async fn keyless_original(
        &self,
        request: &LibraryActionRequest,
        original: &ResolvedSongFile,
        heart_kept: bool,
    ) -> Option<SoundFile> {
        let pick = request.picked
            || request.anyway.is_some()
            || (request.action == LibraryAction::BetterQuality && request.only_source.is_some());
        if heart_kept
            || pick
            || !matches!(
                request.action,
                LibraryAction::BetterQuality | LibraryAction::WrongSong | LibraryAction::WrongVersion
            )
            || !self.settings.current().soulseek.verify_downloads
        {
            return None;
        }
        let kept = self.kept.get().filter(|kept| kept.keyless())?;
        let mut file = SoundFile::read(kept, &original.absolute_path).await;
        let blank = |text: &str| (!text.trim().is_empty()).then(|| text.to_string());
        file.names.title = file.names.title.or_else(|| blank(&original.title));
        file.names.album = file.names.album.or_else(|| blank(&original.album));
        Some(file)
    }
}

#[cfg(test)]
#[path = "library_action_executor_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "library_action_one_at_a_time_tests.rs"]
mod one_at_a_time_tests;

#[cfg(test)]
#[path = "library_action_answer_tests.rs"]
mod answer_tests;

#[cfg(test)]
#[path = "library_action_known_tests.rs"]
mod known_tests;

#[cfg(test)]
#[path = "library_action_keyless_tests.rs"]
mod keyless_tests;
