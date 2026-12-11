//! `LibraryActionRequest`, `LibraryActionOutcome`, `LibraryActionCodes` and the executor.
//!
//! [`LibraryActionExecutor::apply`] takes no cancellation token: once started, an action runs to
//! its end, and the workers stop between actions instead. When the mappings file cannot be saved
//! after a delete, `apply` answers `Err`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use chrono::Utc;
use futures::FutureExt;
use futures::future::BoxFuture;
use indexmap::IndexMap;
use octo_core::library::generated_playlist_service::dotnet_ticks;
use octo_core::lidarr::lidarr_client::LidarrError;
use octo_core::lyrics::{LyricsQuery, LyricsResult, LyricsTiming};
use octo_core::settings::{DownloadSource, LibraryAction, MetadataSettings, SettingsStore};
use octo_core::soulseek::{RoutingKind, SoulseekRouting};
use octo_media::audio::spectrum_analyzer::{SpectrumAnalyzer, SpectrumReport};
use octo_media::tags::{KeptIdentity, KeptIdentityTags, TagFile, tag_writer_extras};
use octo_subsonic::SubsonicCredential;
use parking_lot::Mutex;
use tracing::{debug, info, warn};

use super::duplicate_fixer::DuplicateFixer;
use super::library_action_journal::{
    DeniedSource, JournalStamp, LibraryActionEntry, LibraryActionJournal, LibraryActionState, PICK_SUFFIX,
    action_name,
};
use super::library_action_policy::LibraryActionPolicy;
use super::library_action_quarantine::LibraryActionQuarantine;
use super::library_edit_service::{EditScope, OWNER_ONLY_SHARED, check_canonical_personal_scope};
use super::navidrome_song_path_resolver::{get_full_path, is_inside};
use super::notice_queue::NoticeQueue;
use super::rejections::RejectionStore;
use super::replacement_handoff::{
    BeforeReveal, OnRevealed, ReplacementHandoff, ReplacementRejectedException,
};
use super::stamp_written::{StampTarget, Stamper, same_second, time_of};
use super::upgrade_queue::{KEPT_BUSY, KeptFor, KeptRechecks, MornyeHold, OriginalSound};
use super::upgrade_sources::{SourcesOut, UpgradeSources};
use super::{EditWritten, NavidromeSongPathResolver, ResolvedSongFile};
use crate::services::common::download_picks::AnywaySong;
use crate::services::common::{SoundDeny, StarOnArrival, TrackAcquisitionQueue};
use crate::services::cover_art::{CoverUpgradeWorker, RejectedCovers};
use crate::services::family::store_file;
use crate::services::fingerprint::acoust_id_rate_limiter::LookupClass;
use crate::services::fingerprint::heard_master_check::{HeardAudio, HeardMasterCheck};
use crate::services::library::library_tag_edits::{self, song_tag_fields};
use crate::services::library::replacement_handoff::ArrivedTags;
use crate::services::local::{ILocalLibraryService, LocalSongMapping};
use crate::services::lyrics::{LyricsChoiceService, LyricsService, LyricsSidecarWriter};
use crate::services::outside_music::{action_saves_outside, outside_saves};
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
    /// The name the action's record is written under (Library actions history, the dashboard's
    /// trash and the apps' getLibraryTrash read it). The allowlist and every other gate still
    /// read `username`.
    pub journal_name: JournalName,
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
            journal_name: JournalName::Asker,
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
        self.scope = scope;
        self
    }

    pub fn with_credential(mut self, credential: Option<SubsonicCredential>) -> Self {
        self.credential = credential;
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

/// The executor's seams, which tests change: the history poll, its attempts, `ShowsAt`,
/// `AnswersAt` and `ForceScan`.
#[derive(Clone)]
pub struct ExecutorSeams {
    pub history_poll: Duration,
    pub history_attempts: i32,
    pub shows_at: Option<ShowsAt>,
    pub answers_at: Option<AnswersAt>,
    pub force_scan: Option<ForceScan>,
}

impl Default for ExecutorSeams {
    fn default() -> Self {
        ExecutorSeams {
            history_poll: Duration::from_secs(15),
            history_attempts: 40,
            shows_at: None,
            answers_at: None,
            force_scan: None,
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
    pub resolver: Arc<NavidromeSongPathResolver>,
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
    resolver: Arc<NavidromeSongPathResolver>,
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
    reconciled: AtomicBool,

    // The songs a library action is working on right now, by the original's full path. The
    // rating, playlist and weekly upgrade workers all call apply, and two replacements of
    // one song at once share one download: the second could quarantine or delete what the
    // first had just put in place. A set rather than a lock per song, because nobody waits for
    // it (the second action is skipped), so an entry can simply be removed when the action ends.
    // Paths compare ordinally, as on every platform but Windows.
    busy: Mutex<HashSet<String>>,
    seams: Mutex<ExecutorSeams>,
    /// Library health's duplicate fix, which Fix duplicates hands each request to.
    fixer: OnceLock<Arc<dyn DuplicateFixer>>,
    /// What a file a heart kept is replaced by: only a copy that heart's own gate passes. Also what
    /// a Wrong song's or Wrong version's original sounds like.
    kept: OnceLock<Arc<KeptRechecks>>,
    /// Whether a copy is the very master of a library file, window by window.
    master: OnceLock<Arc<HeardMasterCheck>>,
    /// The library's version check, which Check version hands each request to.
    version_checker: OnceLock<Arc<dyn super::version_check::VersionChecker>>,
    /// Where a replacement's R comes from.
    identities: OnceLock<Arc<dyn ReplacementIdentity>>,
    /// Told of each file whose title is written in place.
    edit_written: OnceLock<Arc<EditWritten>>,
    /// Family pool, so pooled symlinks are detached before Delete quarantines them.
    pool: OnceLock<Arc<crate::services::family::FamilyPool>>,
    /// What the last Check version requests found, newest first.
    version_checks: Mutex<std::collections::VecDeque<String>>,
}

/// Takes a song out of the busy set when the action on it ends, however it ends.
struct BusyGuard<'a> {
    busy: &'a Mutex<HashSet<String>>,
    key: String,
}

impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        self.busy.lock().remove(&self.key);
    }
}

/// Songs another fix holds in the executor's busy set; dropping it frees them.
pub struct SongsClaim<'a> {
    busy: &'a Mutex<HashSet<String>>,
    keys: Vec<String>,
}

impl Drop for SongsClaim<'_> {
    fn drop(&mut self) {
        let mut busy = self.busy.lock();
        for key in &self.keys {
            busy.remove(key);
        }
    }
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

/// The file's last write time in 100 ns ticks: 1601-01-01 for a file that is not there.
fn last_write_ticks(path: &str) -> i64 {
    const MISSING: i64 = 504_911_232_000_000_000;
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .map(|modified| dotnet_ticks(chrono::DateTime::<Utc>::from(modified)))
        .unwrap_or(MISSING)
}

fn file_exists(path: &str) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file())
}

fn try_delete(path: &str) {
    if file_exists(path) {
        // Best effort.
        let _ = std::fs::remove_file(path);
    }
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

impl LibraryActionExecutor {
    /// Marks the files at `paths` busy for a fix made outside the executor, so no library action
    /// runs on them meanwhile, and none of them twice. None, and nothing marked, when one is
    /// busy already.
    pub fn claim_songs(&self, paths: &[&str]) -> Option<SongsClaim<'_>> {
        let mut busy = self.busy.lock();
        let keys: Vec<String> = paths.iter().map(|path| get_full_path(path)).collect();
        if keys.iter().any(|key| busy.contains(key)) {
            return None;
        }
        for key in &keys {
            busy.insert(key.clone());
        }
        Some(SongsClaim {
            busy: &self.busy,
            keys,
        })
    }

    pub const BUSY_TEXT: &'static str =
        "Another action on this song is still running, so this one was skipped.";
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
            reconciled: AtomicBool::new(false),
            busy: Mutex::new(HashSet::new()),
            fixer: OnceLock::new(),
            kept: OnceLock::new(),
            master: OnceLock::new(),
            version_checker: OnceLock::new(),
            identities: OnceLock::new(),
            edit_written: OnceLock::new(),
            pool: OnceLock::new(),
            version_checks: Mutex::new(std::collections::VecDeque::new()),
            seams: Mutex::new(ExecutorSeams::default()),
        }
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

    /// Connects the Family pool so Delete detaches pooled symlinks before moving them to quarantine.
    pub fn use_family_pool(&self, pool: Arc<crate::services::family::FamilyPool>) {
        let _ = self.pool.set(pool);
    }

    /// Enforces `scope` on a resolved song file before already_applied, rehearsal, or busy checks.
    fn check_scope(&self, scope: &EditScope, file: &ResolvedSongFile) -> Result<(), &'static str> {
        let EditScope::PersonalOnly {
            user,
            library_id,
            root,
        } = scope
        else {
            return Ok(());
        };
        if file.library_id != Some(*library_id) {
            return Err(OWNER_ONLY_SHARED);
        }
        let full = get_full_path(&file.absolute_path);
        if !is_inside(&full, root) {
            return Err(OWNER_ONLY_SHARED);
        }
        check_canonical_personal_scope(&full, user, root, self.pool.get().map(Arc::as_ref))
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

    /// Hands every Check version request to the library's version check.
    pub fn use_version_checker(&self, checker: Arc<dyn super::version_check::VersionChecker>) {
        let _ = self.version_checker.set(checker);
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
        let Some(checker) = self.version_checker.get() else {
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

    pub async fn apply(
        self: &Arc<Self>,
        request: LibraryActionRequest,
    ) -> anyhow::Result<LibraryActionOutcome> {
        if !request.policy.on() {
            return Ok(LibraryActionOutcome::said(
                LibraryActionState::Skipped,
                "Library actions are off.",
            ));
        }
        if action_saves_outside(request.action)
            && let Err(refused) = outside_saves(&self.settings.current())
        {
            return Ok(LibraryActionOutcome::said(
                LibraryActionState::Skipped,
                refused.words(),
            ));
        }

        // Reconcile once per process before the first action. The playlist worker does this at
        // startup, but an install with only star ratings enabled never starts that worker, so an
        // interrupted action there was never looked at again.
        if !self.reconciled.swap(true, Ordering::SeqCst) {
            let quarantine = self.quarantine.clone();
            self.journal
                .reconcile(Some(&move |path: &str| quarantine.restore(path, None).moved));
        }
        if !request.policy.listed() {
            // The skip reaches the job's detail on the Better quality page, so a name the record
            // keeps back stays out of it too.
            let detail = match &request.journal_name {
                JournalName::Shown(None) => Self::ASKER_NOT_ALLOWED.to_string(),
                _ => format!("{} is not on the allowlist.", request.username),
            };
            return Ok(LibraryActionOutcome::said(LibraryActionState::Skipped, detail));
        }

        let enabled = request.policy.action_on(request.action);
        if !enabled {
            return Ok(LibraryActionOutcome::said(
                LibraryActionState::Skipped,
                format!("{} is not enabled.", action_name(request.action)),
            ));
        }

        if request.action == LibraryAction::FixDuplicates {
            return Ok(self.fix_duplicates(&request).await);
        }
        if request.action == LibraryAction::CheckVersion {
            return Ok(self.check_version(&request).await);
        }

        // Keep is an answer, not an operation. It touches no file, so there is nothing to rehearse
        // and nothing to prove about which file it is.
        if request.action == LibraryAction::Keep {
            let kept = self
                .notices
                .as_ref()
                .and_then(|notices| notices.mark_kept(&request.username, &request.navidrome_id));
            // Not something Octo asked about: nothing to answer and nothing to record. Five stars
            // on any other track is just a rating, and the journal holds real actions.
            let Some(kept) = kept else {
                return Ok(LibraryActionOutcome::said(
                    LibraryActionState::Skipped,
                    "Octo had not asked about this track.",
                ));
            };

            const KEPT_DETAIL: &str = "Kept. Octo will not ask about this track again.";
            self.journal.record(LibraryActionEntry {
                key: LibraryActionJournal::make_key(
                    request.action,
                    &request.navidrome_id,
                    &format!("keep:{}", dotnet_ticks(Utc::now())),
                ),
                title: kept.title.clone(),
                artist: kept.artist.clone(),
                album: kept.album.clone().unwrap_or_default(),
                ..Self::entry(
                    &request,
                    None,
                    LibraryActionState::Applied,
                    Some(KEPT_DETAIL),
                    JournalStamp::happened(&request.policy),
                )
            });
            info!("{} kept '{} - {}'", request.username, kept.artist, kept.title);
            return Ok(LibraryActionOutcome::said(
                LibraryActionState::Applied,
                KEPT_DETAIL,
            ));
        }

        let resolved = if matches!(request.scope, EditScope::PersonalOnly { .. }) {
            // Never guess from tags across libraries under a personal-only scope.
            self.resolver.resolve_legs(&request.navidrome_id).await.found
        } else {
            self.resolver.resolve(&request.navidrome_id).await
        };
        let Some(resolved) = resolved else {
            // Never a success and never a delete. The request stays where it is, so fixing a
            // mount and waiting makes it work rather than requiring the user to ask again.
            let detail = "Could not work out which file this is, so nothing was touched.";
            self.journal.record(Self::entry(
                &request,
                None,
                LibraryActionState::Unresolved,
                Some(detail),
                JournalStamp::of(&request.policy),
            ));
            return Ok(LibraryActionOutcome::said(LibraryActionState::Unresolved, detail));
        };
        if let Err(reason) = self.check_scope(&request.scope, &resolved) {
            return Ok(LibraryActionOutcome::said(LibraryActionState::Skipped, reason));
        }

        // An answer about the lyrics or the cover can be given again and again, each time turning
        // down what shows now, so it is never "already done".
        if request.action.leaves_the_audio() {
            return Ok(self.answer(&request, &resolved).await);
        }

        let mut fingerprint =
            LibraryActionJournal::fingerprint(resolved.size_bytes, last_write_ticks(&resolved.absolute_path));
        // A pick is an action of its own: never the Wrong version already answered on this file.
        if request.picked {
            fingerprint.push_str(PICK_SUFFIX);
        }
        if self
            .journal
            .already_applied(request.action, &request.navidrome_id, &fingerprint)
        {
            return Ok(LibraryActionOutcome::said(
                LibraryActionState::Skipped,
                "Already done.",
            ));
        }

        let key = LibraryActionJournal::make_key(request.action, &request.navidrome_id, &fingerprint);
        let pending = LibraryActionEntry {
            key: key.clone(),
            ..Self::entry(
                &request,
                Some(&resolved),
                LibraryActionState::Pending,
                None,
                JournalStamp::of(&request.policy),
            )
        };

        if request.policy.rehearse() {
            let detail = format!(
                "Rehearsal: would {} {}",
                describe(request.action),
                resolved.absolute_path
            );
            self.journal.record(LibraryActionEntry {
                state: LibraryActionState::Rehearsed,
                detail: Some(detail.clone()),
                ..pending
            });
            info!(
                "Library action {} by {} (DRY RUN): would {} {}",
                action_name(request.action),
                request.username,
                describe(request.action),
                resolved.absolute_path
            );
            // Deliberately NOT consumed: the same set replays every cycle so the operator sees
            // a stable list rather than a rehearsal that quietly emptied the playlist.
            return Ok(LibraryActionOutcome::said(LibraryActionState::Rehearsed, detail));
        }

        // Better quality with every source out could only fail, and before this it was journaled
        // as "no FLAC found" every sweep. Not consumed, so the request stays and runs once slskd
        // is back. Nothing is written and no file is touched. With Lidarr also set up, a Soulseek
        // outage just means Lidarr alone is asked. Wrong song and Wrong version have no source to
        // try only when a picked Soulseek is out, and wait the same way.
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
                return Ok(match out {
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
                });
            }
            if sources.is_empty() {
                return Ok(LibraryActionOutcome::said(
                    LibraryActionState::Failed,
                    "Better quality has no source set up: it needs slskd or Lidarr.",
                ));
            }
        }

        // Taken before the Pending entry is written: a second action on the same file content
        // has the same journal key and would overwrite the first one's entry.
        let song_key = get_full_path(&resolved.absolute_path);
        if !self.busy.lock().insert(song_key.clone()) {
            self.journal.record(LibraryActionEntry {
                key: LibraryActionJournal::make_key(
                    request.action,
                    &request.navidrome_id,
                    &format!("busy:{}", dotnet_ticks(Utc::now())),
                ),
                ..Self::entry(
                    &request,
                    Some(&resolved),
                    LibraryActionState::Skipped,
                    Some(Self::BUSY_TEXT),
                    JournalStamp::of(&request.policy),
                )
            });
            info!(
                "Library action {} by {} skipped: another action on {} is still running",
                action_name(request.action),
                request.username,
                resolved.absolute_path
            );
            return Ok(LibraryActionOutcome::said(
                LibraryActionState::Skipped,
                Self::BUSY_TEXT,
            ));
        }
        let _busy = BusyGuard {
            busy: &self.busy,
            key: song_key,
        };
        self.apply_on_file(&request, &resolved, &key, pending).await
    }

    /// Wrong lyrics or Wrong cover on a song whose file is known. Recorded like Keep: one entry
    /// per press, never a pending one, since no file moves.
    async fn answer(
        &self,
        request: &LibraryActionRequest,
        resolved: &ResolvedSongFile,
    ) -> LibraryActionOutcome {
        let stamp = JournalStamp::of(&request.policy);
        let key = LibraryActionJournal::make_key(
            request.action,
            &request.navidrome_id,
            &format!("answer:{}", dotnet_ticks(Utc::now())),
        );
        let record = |outcome: &LibraryActionOutcome| {
            self.journal.record(LibraryActionEntry {
                key: key.clone(),
                ..Self::entry(
                    request,
                    Some(resolved),
                    outcome.state,
                    outcome.detail.as_deref(),
                    stamp,
                )
            });
            self.journal.flush();
        };
        if stamp.rehearsed {
            let outcome = LibraryActionOutcome::said(
                LibraryActionState::Rehearsed,
                format!(
                    "Rehearsal: would {} {}",
                    describe(request.action),
                    resolved.absolute_path
                ),
            );
            record(&outcome);
            return outcome;
        }
        let Some(answers) = &self.answers else {
            return LibraryActionOutcome::said(
                LibraryActionState::Failed,
                "This server cannot change lyrics or covers.",
            );
        };

        let song_key = get_full_path(&resolved.absolute_path);
        if !self.busy.lock().insert(song_key.clone()) {
            let outcome = LibraryActionOutcome::said(LibraryActionState::Skipped, Self::BUSY_TEXT);
            record(&outcome);
            return outcome;
        }
        let _busy = BusyGuard {
            busy: &self.busy,
            key: song_key,
        };
        let outcome = if request.action == LibraryAction::WrongLyrics {
            self.wrong_lyrics_scoped(answers, request, resolved, &request.scope)
                .await
        } else {
            self.wrong_cover_scoped(answers, resolved, &request.scope).await
        };
        record(&outcome);
        info!(
            "Library action {} by {} on '{} - {}': {}",
            action_name(request.action),
            request.username,
            resolved.artist,
            resolved.title,
            outcome.detail.as_deref().unwrap_or("")
        );
        outcome
    }

    pub const NO_LYRICS_ANSWER_TEXT: &'static str =
        "No lyrics service answered, so the lyrics were left as they are. It will be tried again.";
    pub const NO_OTHER_LYRICS_TEXT: &'static str = "No other lyrics found; hidden.";
    pub const NO_OTHER_COVER_TEXT: &'static str = "No other cover found.";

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

    async fn detach_paths_for_edit(
        &self,
        paths: &[String],
        scope: &EditScope,
        what: &str,
    ) -> Result<(), LibraryActionOutcome> {
        if let Some(pool) = self.pool.get() {
            for path in paths {
                let target = match scope {
                    EditScope::PersonalOnly { user, .. } => pool
                        .is_pooled_for(user, path)
                        .map(|pool_path| (user.clone(), pool_path)),
                    EditScope::Any => pool.pooled_owner_of(path),
                };
                if let Some((owner, pool_path)) = target
                    && let Err(err) = pool.detach_for_edit(&pool_path, &owner).await
                {
                    warn!("Could not detach {path} from the family pool before replacing {what}: {err}");
                    return Err(LibraryActionOutcome::said(
                        LibraryActionState::Failed,
                        format!(
                            "Could not separate this song from the family pool, so its {what} was left as it is."
                        ),
                    ));
                }
            }
        }
        // After pool detachment, refuse to mutate through any remaining symlink.
        for path in paths {
            if let Ok(meta) = tokio::fs::symlink_metadata(path).await
                && meta.file_type().is_symlink()
            {
                warn!("Refusing to modify symlink {path} while replacing {what}");
                return Err(LibraryActionOutcome::said(
                    LibraryActionState::Skipped,
                    crate::services::library::OWNER_ONLY_SHARED,
                ));
            }
        }
        Ok(())
    }

    /// Turns down the lyrics the song shows now (its pin, or what the lookup would show) and
    /// shows the next source's, pinned so every player gets them. Under `EditScope::PersonalOnly`,
    /// checks canonical scope on audio + sidecars, detaches pooled files before writing, and pins
    /// strictly by Navidrome `song_id` so global `(artist, title)` pins are never mutated.
    async fn wrong_lyrics_scoped(
        &self,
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

        let mut scoped_paths = vec![resolved.absolute_path.clone()];
        for sidecar in [&lrc_path, &txt_path] {
            if tokio::fs::symlink_metadata(sidecar).await.is_ok() {
                scoped_paths.push(sidecar.clone());
            }
        }
        if let Err(reason) = self.check_personal_paths(scoped_paths.clone(), scope).await {
            return LibraryActionOutcome::said(LibraryActionState::Skipped, reason);
        }

        let query = LyricsQuery::new(
            artist,
            title,
            Some(resolved.album.clone()).filter(|album| !album.trim().is_empty()),
            resolved
                .duration_seconds
                .or_else(|| answers.sidecars.tags().duration_seconds(audio)),
        );
        let has = answers.sidecars.song_lyrics(audio);
        let (own, octos_own) = (has.timing, has.octos);
        let ct = tokio_util::sync::CancellationToken::new();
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
                // Lyrics Octo wrote beside the song are a copy of the pin's.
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
                        // Lyrics Octo wrote beside the song came from a source; that one is
                        // turned down as well, or it would come straight back.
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
        // Written down before anything changes, so the next press never offers them again.
        for candidate in &turned_down {
            if !answers.rejections.reject_lyrics(id, candidate) {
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
        // A candidate whose lyrics cannot be fetched again is passed over for the one after it.
        for _ in 0..4 {
            match next.take() {
                Some(own) if own.is_songs_own() => {
                    if personal_only {
                        answers.choices.clear(id);
                    } else {
                        answers.choices.clear_song(id, Some(artist), Some(title));
                    }
                    return LibraryActionOutcome::said(
                        LibraryActionState::Applied,
                        "Now showing the lyrics the song has.",
                    );
                }
                Some(found) if Self::showable(&found) => {
                    let candidate = found.candidate_id.clone().unwrap_or_default();
                    // Detach pooled audio/sidecars BEFORE sidecars.replace acquires write_gate.
                    if let Err(outcome) = self.detach_paths_for_edit(&scoped_paths, scope, "lyrics").await {
                        return outcome;
                    }
                    if answers
                        .choices
                        .pin(id, &candidate, pin_artist, pin_title, who, &ct)
                        .await
                    {
                        if let Err(error) = answers.sidecars.replace(audio, &found, &ct).await {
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
        answers.choices.hide(id, pin_artist, pin_title, who);
        LibraryActionOutcome::said(LibraryActionState::Applied, Self::NO_OTHER_LYRICS_TEXT)
    }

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
            .detach_paths_for_edit(&cover_paths, &EditScope::Any, "cover")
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
        if let Err(outcome) = self.detach_paths_for_edit(&cover_paths, scope, "cover").await {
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

    async fn apply_on_file(
        self: &Arc<Self>,
        request: &LibraryActionRequest,
        resolved: &ResolvedSongFile,
        key: &str,
        pending: LibraryActionEntry,
    ) -> anyhow::Result<LibraryActionOutcome> {
        // Read now, while Navidrome still knows the song here. Only the acting user's own
        // favorite can be read, with their own sign-in; anyone else's is out of reach.
        let carry_star = self.was_starred_by_requester(request).await;

        // Written BEFORE the file is touched. A crash between the two leaves this Pending, and
        // startup reconciles it against the filesystem rather than blindly re-running.
        self.journal.record(pending);
        if !self.journal.flush() {
            // The whole safety story rests on this entry being on disk before the file moves.
            const UNRECORDED: &str = "Could not write the action journal, so the file was not touched.";
            self.journal.complete(
                key,
                LibraryActionState::Failed,
                Some(UNRECORDED),
                None,
                None,
                None,
            );
            return Ok(LibraryActionOutcome::said(LibraryActionState::Failed, UNRECORDED));
        }

        let music_root = self
            .resolver
            .root_for(&resolved.absolute_path)
            .unwrap_or_else(|| self.resolver.music_root());
        let outcome;
        let mut replaced: Option<Replaced> = None;
        let quarantine_path: Option<String>;
        if request.action == LibraryAction::Delete {
            // Detach a pooled Family symlink before quarantining so quarantine moves a real file
            // without deleting or breaking another member's shared pool copy.
            if let Some(pool) = self.pool.get() {
                let target = match &request.scope {
                    EditScope::PersonalOnly { user, .. } => pool
                        .is_pooled_for(user, &resolved.absolute_path)
                        .map(|pool_path| (user.clone(), pool_path)),
                    EditScope::Any => pool.pooled_owner_of(&resolved.absolute_path),
                };
                if let Some((owner, pool_path)) = target
                    && let Err(err) = pool.detach_for_edit(&pool_path, &owner).await
                {
                    let detail = err.to_string();
                    self.journal
                        .complete(key, LibraryActionState::Failed, Some(&detail), None, None, None);
                    return Ok(LibraryActionOutcome::said(LibraryActionState::Failed, detail));
                }
                if std::fs::symlink_metadata(&resolved.absolute_path)
                    .ok()
                    .is_some_and(|m| m.file_type().is_symlink())
                {
                    let detail = "The song is still a symbolic link, so it was left untouched.";
                    self.journal
                        .complete(key, LibraryActionState::Failed, Some(detail), None, None, None);
                    return Ok(LibraryActionOutcome::said(LibraryActionState::Failed, detail));
                }
            }
            // The song's own lyrics go with it, so nothing of it stays behind in the library.
            let moved = self.quarantine.move_file_with_sidecars(
                resolved,
                &music_root,
                request.action,
                &request.username,
                true,
            );
            if !moved.moved {
                self.journal.complete(
                    key,
                    LibraryActionState::Failed,
                    moved.error.as_deref(),
                    None,
                    None,
                    None,
                );
                return Ok(LibraryActionOutcome::new(LibraryActionState::Failed, moved.error));
            }
            quarantine_path = moved.quarantine_path;
            self.journal.complete(
                key,
                LibraryActionState::Pending,
                Some("Moved to quarantine; finishing."),
                quarantine_path.as_deref(),
                None,
                None,
            );
            self.journal.flush();
            // Kept in the trash note, so Put back links the outside song to the file again.
            let forgotten = self.library.forget_mapping(&resolved.absolute_path).await?;
            if let Some(trashed) = quarantine_path.as_deref() {
                self.quarantine.record_mappings(trashed, &forgotten);
            }
            outcome = LibraryActionOutcome::said(
                LibraryActionState::Applied,
                if request.only_a_copy {
                    "Removed this copy. The song stays in the library."
                } else {
                    "Removed. It will not be downloaded again."
                },
            );
        } else {
            // The original stays in place, playable, until its replacement has passed; the two
            // swap places in one moment.
            let done = self.reacquire(request, resolved, key, &music_root).await;
            outcome = done.outcome.clone();
            quarantine_path = done.quarantine_path.clone();
            replaced = Some(done);
        }

        self.journal.complete(
            key,
            outcome.state,
            outcome.detail.as_deref(),
            quarantine_path.as_deref(),
            None,
            None,
        );
        if outcome.state == LibraryActionState::Applied
            && let Some(notices) = &self.notices
        {
            notices.mark_acted(&request.navidrome_id);
        }
        self.journal.flush();
        let arrived = replaced.as_ref().and_then(|r| r.arrived.clone());
        let new_path = replaced.and_then(|r| r.new_path);
        // Off this call, which the rating and playlist workers wait on: it can take ten minutes.
        if outcome.state == LibraryActionState::Applied
            && let Some(new_path) = new_path.clone()
        {
            let executor = Arc::clone(self);
            let (request, original, key) = (request.clone(), resolved.clone(), key.to_string());
            tokio::spawn(async move {
                executor
                    .confirm_history_kept(&request, &original, &new_path, &key, carry_star)
                    .await;
                // Only now that the song's place is settled: the same path keeps the same song
                // in Navidrome whatever its tags say.
                if let Some(song) = request.anyway.as_ref().filter(|song| song.retitle) {
                    executor
                        .retitle(&original, &new_path, song, arrived.as_ref())
                        .await;
                }
            });
        }
        Ok(LibraryActionOutcome {
            new_path,
            quarantine_path,
            ..outcome
        })
    }

    async fn reacquire(
        self: &Arc<Self>,
        request: &LibraryActionRequest,
        original: &ResolvedSongFile,
        key: &str,
        music_root: &str,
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
        let mut deny = None;
        if matches!(
            request.action,
            LibraryAction::WrongSong | LibraryAction::WrongVersion
        ) && !request.picked
        {
            match self.original_sound(request, original).await {
                OriginalSound::Clear(recording) => deny = Some(SoundDeny::Recordings(recording)),
                OriginalSound::Ambiguous { song, recordings }
                    if request.action == LibraryAction::WrongSong =>
                {
                    deny = Some(SoundDeny::Song { recordings, song });
                }
                OriginalSound::Ambiguous { .. } | OriginalSound::Unknown | OriginalSound::Empty
                    if request.action == LibraryAction::WrongVersion =>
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
                // Not answered is not an answer: the action stays open for its next try.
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
        let original_clear = if request.action == LibraryAction::BetterQuality && kept_gate.is_none() {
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
            .keyless_original(request, original, kept_gate.is_some())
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

        if request.action == LibraryAction::WrongSong
            && let Some(denied) = self.blacklist_source(original, request, &scope).await
        {
            // Kept on the action's entry, so Put back lifts exactly this denial.
            self.journal.set_denied_source(key, denied);
        }

        // Read while the original is in place: Navidrome built this song's ids from these tags.
        let identity = KeptIdentityTags::read(
            Path::new(&original.absolute_path),
            original.album_artist.as_deref(),
        );
        // What the original looked like when the action started. A download takes minutes, and
        // whatever is at that path by the end may no longer be the file this action was about.
        let admission = Arc::new(Admission {
            executor: Arc::clone(self),
            action: request.action,
            username: request.username.clone(),
            original: original.clone(),
            key: key.to_string(),
            music_root: music_root.to_string(),
            started_last_write: last_write_ticks(&original.absolute_path),
            quarantine_path: Mutex::new(None),
            any_quality: request.anyway.is_some(),
            forgotten: Mutex::new(Vec::new()),
            picked: request.picked,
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
            if let Some(listener) = &request.on_replacement_queued {
                let told = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    listener(SoulseekMetadataService::PROVIDER_NAME, &external_id)
                }));
                if told.is_err() {
                    debug!("Replacement listener failed: it panicked");
                }
            }
            if identity.is_none() {
                warn!(
                    "Library action {}: could not read the tags of {}, so Navidrome will treat its replacement as a new song",
                    action_name(request.action),
                    original.absolute_path
                );
            }
            handoff = identity
                .clone()
                .map(|identity| Arc::new(admission.clone().handoff(identity)));
            // The download's own title and album are read from this handoff when the copy arrives.
            if let Some(handoff) = &handoff {
                *admission.link.lock() = Arc::downgrade(handoff);
            }
            // `download_song_internal` hands back a file it has a mapping for instead of
            // fetching. The handoff skips that, so only a download without one needs this.
            if handoff.is_none() {
                let forgotten = self
                    .library
                    .forget_mapping(&original.absolute_path)
                    .await
                    .map_err(Arc::new)?;
                admission.forgotten.lock().extend(forgotten);
            }

            // In order, and on to the next when one finds nothing or its copy fails the checks:
            // Soulseek first, then Lidarr, for Better quality with both set up.
            let sources = self.sources_for(request.action, request.only_source).await;
            let upgrade_search = request.action == LibraryAction::BetterQuality;
            let requested_by = (!octo_core::common::dotnet::is_blank(&request.username))
                .then_some(request.username.as_str());
            let mut attempt = 0;
            // The file a replacement's check left waiting for AcoustID's bulk turn, with the labels
            // of a file Lidarr brought.
            let mut waiting: Vec<String> = Vec::new();
            let mut waiting_lidarr = Vec::new();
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
                    ),
                    &crate::services::common::AcquisitionTarget::Shared,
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
                let outcome = completion.wait().await;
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
                        .wait_told(held.files.clone())
                        .await;
                    waiting = held.files.clone();
                    waiting_lidarr = held.lidarr.clone();
                    continue;
                }
                // A file a heart kept is never held for: a copy its gate cannot judge now (AcoustID
                // or MusicBrainz not answering) is thrown away, and the next check tries again.
                if kept_gate.is_some()
                    && let Err(e) = &outcome
                    && let Some(held) = e.downcast_ref::<crate::services::common::AcquisitionHeld>()
                {
                    for file in &held.files {
                        try_delete(file);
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

        let quarantine_path = || admission.quarantine_path.lock().clone();
        let replacement = match attempt {
            Ok(replacement) => replacement.unwrap_or_default(),
            Err(e) if e.downcast_ref::<KeptUpgradeWaits>().is_some() => {
                // Nothing moved: the kept file stays as it is, with the outside songs it had.
                let forgotten = std::mem::take(&mut *admission.forgotten.lock());
                if !forgotten.is_empty()
                    && let Err(e) = self
                        .library
                        .restore_mappings(&forgotten, &original.absolute_path)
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
                    // Refused before it was ever in the library; the original never moved.
                    self.log_refused(request, original, &rejected.problem);
                    return Replaced::failed(Self::refused_words(&rejected.problem, &earlier(&misses)));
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
                    self.settle_original(quarantined.as_deref(), &revealed);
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
                    outcome: self.restore_original(
                        &quarantined,
                        &format!("Could not finish the replacement ({e}), so nothing changed."),
                    ),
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
            match admission.admit(&replacement).await {
                Ok(None) => {}
                Ok(Some(late)) => {
                    self.log_refused(request, original, &late);
                    if !replacement.is_empty() {
                        try_delete(&replacement);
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
                            outcome: self.restore_original(
                                &quarantined,
                                &format!("Could not finish the replacement ({e}), so nothing changed."),
                            ),
                            quarantine_path: Some(quarantined),
                            new_path: None,
                            arrived: None,
                        },
                    };
                }
            }
        }
        let quarantined = quarantine_path();
        self.settle_original(quarantined.as_deref(), &replacement);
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
        let size_before = std::fs::metadata(path).map_or(0, |metadata| metadata.len());
        let time_before = time_of(Path::new(path));
        let written = library_tag_edits::write(Path::new(path), &changes);
        // The tag library has closed the file: its time is set before anything else, so the
        // fingerprints read later see the stamped time.
        let stamped = written
            .changed
            .then(|| Stamper::default().stamp(StampTarget::Path, Path::new(path), time_before));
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
            LibraryActionState::Applied,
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
        self.journal.flush();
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
    /// `path`: about ten minutes, scanning again every two in case Navidrome was busy.
    pub async fn wait_until_shown(&self, navidrome_id: &str, path: &str) -> bool {
        let seams = self.seams.lock().clone();
        let mut shown = false;
        let mut attempt = 0;
        while attempt < seams.history_attempts.max(1) && !shown {
            if attempt % 8 == 0 {
                match &seams.force_scan {
                    Some(scan) => {
                        scan().await;
                    }
                    None => {
                        self.library.trigger_library_scan(true).await;
                    }
                }
            }
            tokio::time::sleep(seams.history_poll).await;
            shown = match &seams.shows_at {
                Some(shows_at) => shows_at(navidrome_id.to_string(), path.to_string()).await,
                None => self.resolver.shows_at(navidrome_id, path).await,
            };
            attempt += 1;
        }
        shown
    }

    /// [`Self::wait_until_shown`]'s attempts and scans, telling Navidrome's answers apart:
    /// Some(true) as soon as it shows `navidrome_id` at `path`, Some(false) when at least one
    /// attempt got an answer and none showed it, None when no attempt got an answer (Navidrome
    /// down, or no admin sign-in). With only the `ShowsAt` seam set, its answer counts as one.
    pub async fn wait_for_answer(&self, navidrome_id: &str, path: &str) -> Option<bool> {
        let seams = self.seams.lock().clone();
        let mut answered = false;
        for attempt in 0..seams.history_attempts.max(1) {
            if attempt % 8 == 0 {
                match &seams.force_scan {
                    Some(scan) => {
                        scan().await;
                    }
                    None => {
                        self.library.trigger_library_scan(true).await;
                    }
                }
            }
            tokio::time::sleep(seams.history_poll).await;
            let answer = match (&seams.answers_at, &seams.shows_at) {
                (Some(answers_at), _) => answers_at(navidrome_id.to_string(), path.to_string()).await,
                (None, Some(shows_at)) => Some(shows_at(navidrome_id.to_string(), path.to_string()).await),
                (None, None) => self.resolver.answers_at(navidrome_id, path).await,
            };
            match answer {
                Some(true) => return Some(true),
                Some(false) => answered = true,
                None => {}
            }
        }
        answered.then_some(false)
    }

    /// The original a replacement took the place of, now the replacement is in: deleted when
    /// replaced originals are not kept, else its trash note learns which file is in the library
    /// in its place.
    fn settle_original(&self, quarantined: Option<&str>, revealed: &str) {
        let Some(path) = quarantined else {
            return;
        };
        if !self.settings.current().library_actions.keep_replaced_originals {
            try_delete(path);
            return;
        }
        if revealed.is_empty() {
            return;
        }
        let revealed = revealed.to_string();
        if let Err(why) = store_file::blocking(|| {
            self.quarantine
                .update_note(path, |note| note.revealed_path = Some(revealed))
        }) {
            warn!("The note of {path} could not say which file took its place: {why}");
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
    fn unacceptable(
        action: LibraryAction,
        path: &str,
        original: &ResolvedSongFile,
        any_quality: bool,
    ) -> Option<String> {
        if path.is_empty() || !file_exists(path) {
            return Some("never arrived".into());
        }

        let length = std::fs::metadata(path).map(|m| m.len() as i64).unwrap_or(0);
        if length == 0 {
            return Some("was empty".into());
        }

        if action != LibraryAction::BetterQuality || any_quality {
            return None;
        }

        // Better quality has to actually be better, or the action quietly downgrades a library.
        const LOSSLESS: [&str; 6] = [".flac", ".wav", ".aiff", ".aif", ".alac", ".ape"];
        let ext = extension(path);
        if !LOSSLESS
            .iter()
            .any(|l| octo_core::common::dotnet::eq_ignore_case(l, &ext))
        {
            return Some("is not lossless".into());
        }
        if length <= original.size_bytes {
            return Some("is no larger than the original".into());
        }

        None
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
                spectrum
                    .analyze(
                        Path::new(path),
                        settings.effective_transcode_check_timeout_seconds(),
                    )
                    .await
            }
            _ => SpectrumReport::unknown("not checked", 0),
        }
    }

    fn restore_original(&self, quarantine_path: &str, detail: &str) -> LibraryActionOutcome {
        let restored = self.quarantine.restore(quarantine_path, None);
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
        let class = if request.credential.is_some() {
            LookupClass::Person
        } else {
            LookupClass::Bulk
        };
        kept.original_sound(&original.absolute_path, original.duration_seconds, class)
            .await
    }

    /// Whether `candidate` is the very master of the library file `original`, window by window,
    /// both ways. False when it cannot be told.
    async fn is_original_master(&self, candidate: &str, original: &str) -> bool {
        let Some(master) = self.master.get() else {
            return false;
        };
        matches!(
            master
                .check_once(HeardAudio::File(PathBuf::from(original)), Path::new(candidate))
                .await,
            HeardMaster::Same
        )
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
        state: LibraryActionState,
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
        }
    }
}

/// What the admission check and the reveal note share: one replacement's original, where it
/// started, and where it went once it was moved out.
struct Admission {
    executor: Arc<LibraryActionExecutor>,
    action: LibraryAction,
    username: String,
    original: ResolvedSongFile,
    key: String,
    music_root: String,
    started_last_write: i64,
    quarantine_path: Mutex<Option<String>>,
    /// The person said to take the replacement whatever its quality.
    any_quality: bool,
    /// The outside songs the original was mapped as, forgotten before a download that could not
    /// carry its identity: saved with the original once it is in the trash.
    forgotten: Mutex<Vec<LocalSongMapping>>,
    /// A copy picked for a Wrong version: refused when it is the original's very master.
    picked: bool,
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
        let admitting = self.clone();
        let admit: BeforeReveal = Arc::new(move |candidate: String| {
            let admission = admitting.clone();
            async move {
                // The download cannot be told of a failure here, so it is logged and the swap
                // goes ahead: the original is already out.
                admission.admit(&candidate).await.unwrap_or_else(|e| {
                    warn!("Library action: the original's mapping could not be forgotten: {e}");
                    None
                })
            }
            .boxed()
        });
        let revealing = self.clone();
        let revealed: OnRevealed = Arc::new(move |path: &str| revealing.revealed(path));
        LibraryActionExecutor::handoff_for(&self.original, identity, admit, Some(revealed))
    }

    /// Judges the new file and, only when it passes, moves the original out. Called by the
    /// download just before the replacement moves in, or by the executor for one that ran
    /// without the handoff, so a scan never sees the song missing for the length of a download.
    async fn admit(&self, candidate: &str) -> anyhow::Result<Option<String>> {
        let executor = &self.executor;
        let mut problem =
            LibraryActionExecutor::unacceptable(self.action, candidate, &self.original, self.any_quality);
        if problem.is_none() && self.action == LibraryAction::BetterQuality && !self.any_quality {
            problem = LibraryActionExecutor::not_really_lossless(&executor.spectrum_of(candidate).await);
        }
        if problem.is_some() {
            return Ok(problem);
        }
        // The person said the original is the wrong version: their pick must not be its master.
        if self.picked
            && executor
                .is_original_master(candidate, &self.original.absolute_path)
                .await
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
        let now = std::fs::metadata(&self.original.absolute_path)
            .ok()
            .filter(|m| m.is_file());
        let changed = match now {
            None => true,
            Some(now) => {
                now.len() as i64 != self.original.size_bytes
                    || !same_second(
                        last_write_ticks(&self.original.absolute_path),
                        self.started_last_write,
                    )
            }
        };
        if changed {
            return Ok(Some("found the original changed while it was downloading".into()));
        }
        // Detach a pooled Family symlink before quarantining the original during a replacement
        // swap. `admit` runs before `write_gate` is acquired, matching the strict lock order.
        if let Some(pool) = executor.pool.get() {
            if let Some((owner, pool_path)) = pool.pooled_owner_of(&self.original.absolute_path)
                && let Err(err) = pool.detach_for_edit(&pool_path, &owner).await
            {
                return Ok(Some(format!("could not detach pooled song ({err})")));
            }
            if std::fs::symlink_metadata(&self.original.absolute_path)
                .ok()
                .is_some_and(|m| m.file_type().is_symlink())
            {
                return Ok(Some(
                    "the original is still a symbolic link, so it was left untouched".into(),
                ));
            }
        }
        let moved =
            executor
                .quarantine
                .move_file(&self.original, &self.music_root, self.action, &self.username);
        if !moved.moved {
            return Ok(Some(format!(
                "could not take the original's place ({})",
                moved.error.unwrap_or_default()
            )));
        }
        *self.quarantine_path.lock() = moved.quarantine_path.clone();
        // On disk before the replacement moves in: a crash in between puts the original back.
        executor.journal.complete(
            &self.key,
            LibraryActionState::Pending,
            Some("Moved to quarantine; finishing."),
            moved.quarantine_path.as_deref(),
            None,
            None,
        );
        executor.journal.flush();
        // Only now that the original is out: a refused replacement leaves it with its
        // mapping, and so with the record of who sent it.
        let mut forgotten = std::mem::take(&mut *self.forgotten.lock());
        forgotten.extend(
            executor
                .library
                .forget_mapping(&self.original.absolute_path)
                .await?,
        );
        // Saved with the original, so Put back gives it its outside songs again, a kept-as-heard
        // file's heart with them.
        if let Some(trashed) = moved.quarantine_path.as_deref() {
            executor.quarantine.record_mappings(trashed, &forgotten);
        }
        Ok(None)
    }

    /// Written the moment the replacement is in the original's place, so a restart after it
    /// finds the swap done rather than putting the original back beside it.
    fn revealed(&self, path: &str) {
        let quarantine_path = self.quarantine_path.lock().clone();
        self.executor.journal.complete(
            &self.key,
            LibraryActionState::Pending,
            Some("Replacement placed; finishing."),
            quarantine_path.as_deref(),
            None,
            Some(path),
        );
        self.executor.journal.flush();
    }
}

#[cfg(test)]
impl LibraryActionRequest {
    /// A request built the way a music app's is. Its policy is a placeholder that refuses
    /// everything; [`LibraryActionExecutor::apply_app`] puts the app's policy in when it runs.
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
        let facts = tag_writer_extras::read_facts(path, true);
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
            advisory: TagFile::open(path)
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
#[path = "library_action_keyless_tests.rs"]
mod keyless_tests;
