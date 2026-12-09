//! What the apps' Library health changes in a song's file other than removing it (tags written
//! in place, an album joined to another, a cover added where there was none, a lookup of the tags
//! a download would get, and the undo of each), putting a removed song back, and `LibraryRescan`,
//! the one Navidrome scan a little after a run of changes.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use chrono::{DateTime, TimeDelta, Utc};
use futures::future::BoxFuture;
use indexmap::IndexMap;
use octo_core::common::SongIdentity;
use octo_core::common::dotnet::is_blank;
use octo_core::library::generated_playlist_service::dotnet_ticks;
use octo_core::models::domain::Song;
use octo_core::settings::{LibraryAction, MetadataSettings, SettingsStore};
use octo_core::tagging::{AlbumTagContext, FingerprintVerifier, ReleaseIdentifier, TagPlan};
use octo_media::cover::cover_image;
use octo_media::tags::kept_identity::{KeptIdentity, KeptIdentityTags};
use octo_media::tags::tag_writer_extras::{self as extras, TagFields};
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use super::album_rule::{
    AlbumColumns, AlbumLevel, AlbumRuleReader, JoinSide, LibraryRule, Merge, MergeReason, RuleSource, dir_of,
    predict,
};
use super::edit_written::EditWritten;
use super::library_action_journal::{LibraryActionEntry, action_name};
use super::library_action_journal::{LibraryActionJournal, StoredActionState};
use super::library_action_quarantine::{LibraryActionQuarantine, TrashedNote};
use super::library_identity_sweep::{same_stamp, stamp_of};
use super::library_snapshot::LibrarySnapshot;
use super::library_tag_edits::{
    self as tag_edits, TagEditEntry, TagEditJournal, TagEditResult, TagValues, song_tag_fields as fields,
    tag_edit_kinds,
};
use super::library_write_gate::LibraryWriteGate;
use super::navidrome_song_path_resolver::{PathSource, ResolvedSongFile, get_full_path, is_inside};
use super::quality_upgrade_worker::LibrarySongRow;
use super::stamp_written::{Stamp, StampTarget, Stamper, same_second, time_of};
use super::upgrade_queue::AudioSummary;
use crate::services::common::MusicFolder;
use crate::services::common::base_download_service::BaseDownloadService;
use crate::services::cover_art::{AlbumCoverQuery, FoundCover, IAlbumCoverFinder};
use crate::services::family::store_file;
use crate::services::fingerprint::DownloadVerificationService;
use crate::services::gate::library_read::{open_tags, read_kept_identity, read_kept_identity_handle};
use crate::services::gate::tag_commit::GatedTagCommitter;
use crate::services::gate::{
    DeadlineEnd, Exit, GateCancel, GateParts, GatedFsError, Locks, LoopOutcome, PassSet, PlacementGate,
    RootFileError, Target, TargetSet, Unlocked, gated_fs,
};
use crate::services::health::health_words::{CROSS_LIBRARY_LINE, OLD_APP_LINE, join_detail};
use crate::services::library::library_api::LibraryApi;
use crate::services::local::ILocalLibraryService;
use crate::services::soulseek::RejectedPeerRegistry;

/// How one edit from an app went. State is one of the libraryAction states.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LibraryEditOutcome {
    pub state: String,
    pub detail: Option<String>,
    pub before: Option<TagValues>,
    pub after: Option<TagValues>,
    /// The edit wrote nothing because nothing needed changing.
    pub unchanged: bool,
    /// For a join: whether the song now shows on the lead's album ("yes", "no" or "unknown").
    pub merges: Option<String>,
    /// For a join that still shows apart, why ("folder", "folderOnly", "releaseIds", "libraries").
    pub merge_reason: Option<String>,
}

impl LibraryEditOutcome {
    pub fn new(state: &str, detail: impl Into<String>) -> Self {
        LibraryEditOutcome {
            state: state.to_string(),
            detail: Some(detail.into()),
            before: None,
            after: None,
            unchanged: false,
            merges: None,
            merge_reason: None,
        }
    }

    fn with(mut self, result: &TagEditResult) -> Self {
        self.before = Some(result.before.clone());
        self.after = Some(result.after.clone());
        self
    }
}

/// What a lookup found for one song: the file's tags now and what the lookup would write.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SongLookup {
    pub state: String,
    pub detail: Option<String>,
    pub current: TagValues,
    pub suggested: TagValues,
    pub confidence: Option<String>,
    pub source: Option<String>,
    pub release: Option<String>,
}

impl SongLookup {
    /// A lookup that found nothing to say, with empty tag sets.
    pub fn said(state: &str, detail: impl Into<String>) -> Self {
        SongLookup {
            state: state.to_string(),
            detail: Some(detail.into()),
            ..SongLookup::default()
        }
    }
}

/// A song taken out of the library that is still in the server's trash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashedSong {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub username: String,
    pub removed_utc: DateTime<Utc>,
    pub gone_utc: Option<DateTime<Utc>>,
    /// The removal's entry in the library actions history, which Allow downloading again takes.
    pub key: Option<String>,
    /// Whether this removal keeps the song from being downloaded again.
    pub blocks_downloads: bool,
    /// The song's own files (its lyrics) in the trash with it, by name.
    pub sidecars: Vec<String>,
    /// For a file another one replaced, rather than one removed: both files described.
    pub replaced: Option<ReplacedFiles>,
}

/// A replaced file in the trash and the one in the library in its place, each described from
/// its own header ("FLAC 16-bit 44.1 kHz").
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReplacedFiles {
    pub was: Option<String>,
    pub now: Option<String>,
}

/// What a Put back answers when the file another one replaced was not kept.
pub const NOT_KEPT_TEXT: &str = "Your old copy was not kept on this server, so there is nothing to put back.";

/// The services the edits use, each optional.
#[derive(Default, Clone)]
pub struct LibraryEditServices {
    /// `ILocalLibraryService`: the outside-song links a restore puts back.
    pub library: Option<Arc<dyn ILocalLibraryService>>,
    /// `ReleaseIdentifier`: the lookup.
    pub identifier: Option<Arc<ReleaseIdentifier>>,
    /// `DownloadVerificationService`: the lookup's fingerprint.
    pub verification: Option<Arc<DownloadVerificationService>>,
    /// `IAlbumCoverFinder`: the cover action.
    pub cover_finder: Option<Arc<dyn IAlbumCoverFinder>>,
    /// The music folder's one-writer gate: each change takes a share, so it waits while a job
    /// rewrites the folder.
    pub write_gate: Option<LibraryWriteGate>,
    /// `RejectedPeerRegistry`: the Soulseek file a Wrong song denied, lifted when it is put back.
    pub rejected_peers: Option<Arc<RejectedPeerRegistry>>,
    /// `NoticeQueue`: the library sweep's note of a replacement, reworded when it is put back.
    pub notices: Option<Arc<super::NoticeQueue>>,
    /// `AlbumRuleReader`: how the library server groups albums, for what a join says it did.
    pub rules: Option<Arc<AlbumRuleReader>>,
    /// `LibrarySnapshot`: Navidrome's song list as last read, marked old after a retag or a join,
    /// and where a song's library and folder are read when its file does not say.
    pub snapshot: Option<Arc<LibrarySnapshot>>,
    /// `EditWritten`: the files this service wrote that Navidrome has not read yet.
    pub edit_written: Option<Arc<EditWritten>>,
}

/// A file this service wrote, by Navidrome id: the path and what the file was right after.
#[derive(Clone)]
struct Written {
    path: String,
    size: u64,
    write_ticks: i64,
    at: Instant,
    file: ResolvedSongFile,
}

/// What the apps' Library health changes in a song's file, other than removing it: tags written
/// in place, an album joined to another, a cover added where there was none, a lookup of the
/// tags a download would get, and the undo of each, plus putting a removed song back.
///
/// The same gates as every library action (switched on, the caller on the allowed list, dry run
/// rehearses), and one more the controller checks: the caller is a Navidrome admin. Every file is
/// one the resolver proved, or one this service itself wrote a moment ago (Navidrome reports a
/// file's old size until it scans, and a second edit should not have to wait for that).
pub struct LibraryEditService {
    resolver: Arc<dyn LibraryApi>,
    quarantine: Arc<LibraryActionQuarantine>,
    actions: Arc<LibraryActionJournal>,
    journal: Arc<TagEditJournal>,
    rescan: Arc<LibraryRescan>,
    /// The library action settings, read at use.
    settings: Arc<SettingsStore>,
    services: LibraryEditServices,

    // The files being changed right now, so two edits of one file never interleave.
    busy: Mutex<HashSet<String>>,

    // Files this service wrote, by Navidrome id.
    written: Mutex<HashMap<String, Written>>,

    // Covers found lately, by album, so the songs of one album cost one lookup.
    covers: Mutex<HashMap<String, (Option<FoundCover>, Instant)>>,

    /// Marks the snapshot's copy old after a retag or a join, at most once a minute.
    stale: Option<StaleMarks>,

    /// The time each written file is given (the system clock unless a test names another).
    stamper: Mutex<Stamper>,

    /// Library health's keep-marks, which puts back what a duplicate fix moved or carried.
    kept: OnceLock<Arc<dyn KeptUndo>>,

    /// A test's hold on the next restore.
    #[cfg(test)]
    restore_hold: Mutex<Option<RestoreHold>>,
}

pub const BUSY_TEXT: &str = "Another change to this song is still running, so this one was skipped.";
pub const CHANGED_SINCE_TEXT: &str =
    "The file has changed since it was checked, so it was left as it is. Check it again first.";
const UNRESOLVED_TEXT: &str = "Could not work out which file this is, so nothing was touched.";
/// What the journal key of a put back's own entry carries.
const PUT_BACK_KEY: &str = "putback:";
/// The most songs the trash list shows.
const TRASH_LISTED: usize = 500;

/// Keep-marks' claim on the undo of one trashed copy, held while a restore of it runs and let go
/// when dropped.
pub struct KeptClaim {
    _guard: Box<dyn std::any::Any + Send + Sync>,
}

impl KeptClaim {
    /// A claim that lets go when `guard` is dropped.
    pub fn new(guard: impl std::any::Any + Send + Sync) -> Self {
        KeptClaim {
            _guard: Box::new(guard),
        }
    }
}

/// Library health's keep-marks, as a restore reaches it without this module naming it: the undo
/// of a duplicate fix that moved the best-sounding copy into the marked copy's place, and of a
/// removal that carried its marks onto the copy that stays, both written in the trash notes.
pub trait KeptUndo: Send + Sync {
    /// The claim on the undo `trash_path` belongs to (either copy of a move maps to its move), or
    /// None while another step holds it.
    fn claim<'a>(&'a self, trash_path: &'a str) -> BoxFuture<'a, Option<KeptClaim>>;

    /// Puts back the move one of whose copies is trashed at `trash_path`, under `claim`, as
    /// `username` asked; answers how it went.
    fn put_back<'a>(
        &'a self,
        trash_path: &'a str,
        claim: KeptClaim,
        username: &'a str,
    ) -> BoxFuture<'a, LibraryEditOutcome>;

    /// Takes back the marks and places the removal of the copy trashed at `trash_path` carried,
    /// now that the copy is back, from its restored note. Starts the work and returns at once.
    fn hand_back(&self, trash_path: &str);
}

/// A test's hold on the next restore: it says when it started, waits for the test's release, and
/// hands the test its answer when it ends.
#[cfg(test)]
#[allow(
    clippy::disallowed_types,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]
struct RestoreHold {
    reached: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
    done: tokio::sync::oneshot::Sender<LibraryEditOutcome>,
}

/// The test's side of [`RestoreHold`].
#[cfg(test)]
#[allow(
    clippy::disallowed_types,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]
pub(crate) struct HeldRestore {
    pub reached: tokio::sync::oneshot::Receiver<()>,
    pub release: tokio::sync::oneshot::Sender<()>,
    pub done: tokio::sync::oneshot::Receiver<LibraryEditOutcome>,
}

/// What a restore tells a test's hold when it ends; nothing outside tests.
#[cfg(not(test))]
struct RestoreHeld;

#[cfg(not(test))]
impl RestoreHeld {
    fn finished(self, _outcome: &LibraryEditOutcome) {}
}

/// What a restore tells a test's hold when it ends.
#[cfg(test)]
#[allow(
    clippy::disallowed_types,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]
struct RestoreHeld(Option<tokio::sync::oneshot::Sender<LibraryEditOutcome>>);

#[cfg(test)]
impl RestoreHeld {
    fn finished(self, outcome: &LibraryEditOutcome) {
        if let Some(done) = self.0 {
            let _ = done.send(outcome.clone());
        }
    }
}

impl LibraryEditService {
    const COVER_MEMORY: Duration = Duration::from_secs(15 * 60);
    const WRITTEN_MEMORY: Duration = Duration::from_secs(30 * 60);
    /// The copy of the library is marked old at most this often.
    const STALE_EVERY: Duration = Duration::from_secs(60);

    pub fn new(
        resolver: Arc<dyn LibraryApi>,
        quarantine: Arc<LibraryActionQuarantine>,
        actions: Arc<LibraryActionJournal>,
        journal: Arc<TagEditJournal>,
        rescan: Arc<LibraryRescan>,
        settings: Arc<SettingsStore>,
        services: LibraryEditServices,
    ) -> Self {
        let stale = services
            .snapshot
            .clone()
            .map(|snapshot| StaleMarks::new(snapshot, Self::STALE_EVERY));
        LibraryEditService {
            resolver,
            quarantine,
            actions,
            journal,
            rescan,
            settings,
            services,
            busy: Mutex::new(HashSet::new()),
            written: Mutex::new(HashMap::new()),
            covers: Mutex::new(HashMap::new()),
            stale,
            stamper: Mutex::new(Stamper::default()),
            kept: OnceLock::new(),
            #[cfg(test)]
            restore_hold: Mutex::new(None),
        }
    }

    /// Puts back a duplicate fix's moves and carries through Library health's keep-marks from now
    /// on. Once only.
    pub fn use_kept_undo(&self, kept: Arc<dyn KeptUndo>) {
        let _ = self.kept.set(kept);
    }

    /// Whether the song's newest edit not undone yet is one the library-wide run `run_id` made,
    /// so that run's undo still has it to put back.
    pub fn has_undo(&self, id: &str, run_id: &str) -> bool {
        self.journal
            .last(id)
            .is_some_and(|entry| entry.run_id.as_deref() == Some(run_id))
    }

    /// Whether the song is in the server's trash now, found the way [`Self::restore`] finds it.
    pub async fn in_trash(&self, id: &str) -> bool {
        self.find_trashed(id)
            .await
            .is_some_and(|found| file_exists(&found.trash_path()))
    }

    /// Gate parts shared with the write gate when configured, else a standalone gate.
    fn gate_parts(&self) -> GateParts {
        self.services
            .write_gate
            .as_ref()
            .and_then(LibraryWriteGate::gate_parts)
            .unwrap_or_else(|| {
                PlacementGate::standalone_parts(
                    Arc::clone(&self.settings),
                    MusicFolder::new(&self.settings),
                    Locks::new(),
                    CancellationToken::new(),
                )
            })
    }

    /// Holds the next restore until the test lets it go (tests).
    #[cfg(test)]
    #[allow(
        clippy::disallowed_methods,
        reason = "test harness hold points; the test body holds no gate guard at these waits"
    )]
    pub(crate) fn hold_next_restore(&self) -> HeldRestore {
        let (reached, reached_seen) = tokio::sync::oneshot::channel();
        let (release_sent, release) = tokio::sync::oneshot::channel();
        let (done, done_seen) = tokio::sync::oneshot::channel();
        *self.restore_hold.lock() = Some(RestoreHold {
            reached,
            release,
            done,
        });
        HeldRestore {
            reached: reached_seen,
            release: release_sent,
            done: done_seen,
        }
    }

    /// Whether an album cover finder is registered (getLibraryActions offers cover only then).
    pub fn has_cover_finder(&self) -> bool {
        self.services.cover_finder.is_some()
    }

    /// Why this caller may not change library files, or None when they may.
    pub fn refusal(&self, username: Option<&str>, admin: bool) -> Option<String> {
        let settings = self.settings.current().library_actions.clone();
        let username = username.filter(|name| !is_blank(name));
        let Some(username) = username else {
            return Some(
                "Sign in with a username to change songs; an API key alone does not say who is asking."
                    .into(),
            );
        };
        if !settings.enabled {
            return Some("Library actions are off.".into());
        }
        if !settings.is_allowed(Some(username)) {
            return Some(format!("{username} is not on the library actions allowed list."));
        }
        if !admin {
            return Some("Only a server admin can change the files in the library.".into());
        }
        None
    }

    fn dry_run(&self) -> bool {
        self.settings.current().library_actions.dry_run
    }

    /// Writes these tags into the song's file.
    pub async fn retag(
        self: &Arc<Self>,
        id: &str,
        username: &str,
        changes: IndexMap<String, Option<String>>,
    ) -> LibraryEditOutcome {
        self.retag_unchanged(id, username, changes, None).await
    }

    /// Writes these tags into the song's file, unless its size and last write are no longer
    /// `expected_stamp` (as the library tag check keeps them): values read from a file before it
    /// was replaced are never written over the new one. None writes whatever the file is now.
    pub async fn retag_unchanged(
        self: &Arc<Self>,
        id: &str,
        username: &str,
        changes: IndexMap<String, Option<String>>,
        expected_stamp: Option<&str>,
    ) -> LibraryEditOutcome {
        self.retag_as(id, username, changes, expected_stamp, None).await
    }

    /// [`Self::retag_unchanged`] as one step of a library-wide run, whose id the edit carries.
    pub async fn retag_in_run(
        self: &Arc<Self>,
        id: &str,
        username: &str,
        changes: IndexMap<String, Option<String>>,
        expected_stamp: Option<&str>,
        run_id: &str,
    ) -> LibraryEditOutcome {
        self.retag_as(id, username, changes, expected_stamp, Some(run_id.to_string()))
            .await
    }

    async fn retag_as(
        self: &Arc<Self>,
        id: &str,
        username: &str,
        changes: IndexMap<String, Option<String>>,
        expected_stamp: Option<&str>,
        run_id: Option<String>,
    ) -> LibraryEditOutcome {
        if let Some(invalid) = tag_edits::invalid(&changes) {
            return LibraryEditOutcome::new("failed", invalid);
        }
        let Some(file) = self.resolve(id).await else {
            return unresolved();
        };
        if self.dry_run() {
            return LibraryEditOutcome::new(
                "rehearsed",
                format!(
                    "Dry run: would change {} of {}",
                    field_words(changes.keys().map(String::as_str)),
                    file.absolute_path
                ),
            );
        }
        let username = username.to_string();
        let expected_stamp = expected_stamp.map(str::to_string);
        self.locked(&file, move |this, file, passes| {
            // Checked inside the lock, so no other edit lands between the check and the write.
            if let Some(expected) = expected_stamp
                && stamp_of(&file.absolute_path).is_none_or(|stamp| !same_stamp(&stamp, &expected))
            {
                return LibraryEditOutcome::new("skipped", CHANGED_SINCE_TEXT);
            }
            let before = time_of(Path::new(&file.absolute_path));
            let result = tag_edits::write(
                &GatedTagCommitter::new(passes),
                Path::new(&file.absolute_path),
                &changes,
            );
            let changed_text = format!("Changed the {}.", field_words(changed(&result)));
            this.finish(
                file,
                &username,
                tag_edit_kinds::RETAG,
                result,
                None,
                &changed_text,
                "Nothing to change: the file already says that.",
                None,
                before,
                run_id,
            )
        })
        .await
    }

    /// Makes the song part of the album the lead song is on.
    ///
    /// With `marker` (a client that reads "still shows apart" in the answer) only the album's tags
    /// are written, the song keeps its own MusicBrainz release id, and the answer says whether the
    /// song now shows on the lead's album. Without it (an app that cannot say so) the join is the
    /// one that also copies the lead's release id, and it runs only where that merges; anywhere
    /// else it is skipped and points to Octo's dashboard. Songs in different libraries are never
    /// joined, for anyone.
    pub async fn join_album(
        self: &Arc<Self>,
        id: &str,
        lead_id: &str,
        username: &str,
        marker: bool,
    ) -> LibraryEditOutcome {
        self.join_album_as(id, lead_id, username, marker, None).await
    }

    /// [`Self::join_album`] as one step of a library-wide run, whose id the edit carries.
    pub async fn join_album_in_run(
        self: &Arc<Self>,
        id: &str,
        lead_id: &str,
        username: &str,
        marker: bool,
        run_id: &str,
    ) -> LibraryEditOutcome {
        self.join_album_as(id, lead_id, username, marker, Some(run_id.to_string()))
            .await
    }

    async fn join_album_as(
        self: &Arc<Self>,
        id: &str,
        lead_id: &str,
        username: &str,
        marker: bool,
        run_id: Option<String>,
    ) -> LibraryEditOutcome {
        if id == lead_id {
            return LibraryEditOutcome::new("skipped", "The song is already on that album.");
        }
        let file = self.resolve(id).await;
        let lead = self.resolve(lead_id).await;
        let (Some(file), Some(lead)) = (file, lead) else {
            return unresolved();
        };
        let (rule, source) = match &self.services.rules {
            Some(rules) => rules.rules_waiting(self.library_of(&lead)).await,
            None => (LibraryRule::Unknown, RuleSource::None),
        };
        let username = username.to_string();
        self.locked(&file, move |this, file, passes| {
            this.join_locked(file, passes, &lead, &username, marker, &rule, source, run_id)
        })
        .await
    }

    /// The join, with the song's file held.
    #[allow(clippy::too_many_arguments)]
    fn join_locked(
        &self,
        file: &ResolvedSongFile,
        passes: &PassSet,
        lead: &ResolvedSongFile,
        username: &str,
        marker: bool,
        rule: &LibraryRule,
        source: RuleSource,
        run_id: Option<String>,
    ) -> LibraryEditOutcome {
        let plan = self.join_plan(file, lead, marker, rule, source);
        if plan.merge == Merge::No && plan.reason == Some(MergeReason::Libraries) {
            return plan.said("skipped", CROSS_LIBRARY_LINE);
        }
        // An app that cannot say "still shows apart" is told so before anything is written, and
        // before "nothing to change", which it would read as the song being on the album.
        if !marker && !plan.merges_today() {
            return plan.said("skipped", OLD_APP_LINE);
        }
        if self.dry_run() {
            return LibraryEditOutcome::new(
                "rehearsed",
                format!(
                    "Dry run: would put {} on the album of {}",
                    file.absolute_path, lead.absolute_path
                ),
            );
        }
        let album_before = read_kept_identity(Path::new(&file.absolute_path), file.album_artist.as_deref());
        let before = time_of(Path::new(&file.absolute_path));
        let result = tag_edits::join_album(
            &GatedTagCommitter::new(passes),
            Path::new(&file.absolute_path),
            Path::new(&lead.absolute_path),
            lead.album_artist.as_deref(),
            file.album_artist.as_deref(),
            marker,
        );
        let words = |unchanged: bool| join_detail(plan.merge, plan.reason, &lead.album, unchanged);
        let mut outcome = self.finish(
            file,
            username,
            tag_edit_kinds::JOIN_ALBUM,
            result,
            album_before,
            &words(false),
            &words(true),
            Some(lead),
            before,
            run_id,
        );
        if matches!(outcome.state.as_str(), "applied" | "skipped") {
            outcome.unchanged = outcome.state == "skipped";
            outcome.merges = Some(plan.merge.name().to_string());
            outcome.merge_reason = plan.reason.map(|reason| reason.name().to_string());
        }
        outcome
    }

    /// Whether the join would make the two songs one album, worked out before anything is
    /// written. Songs in different libraries are known from where each is filed. Otherwise the
    /// server's rule is run over the songs as their files say they are (or, for a rule only seen
    /// from the library, as the rows of Navidrome's song list say, when neither song was written
    /// since). What cannot be told is unknown.
    fn join_plan(
        &self,
        target: &ResolvedSongFile,
        lead: &ResolvedSongFile,
        marker: bool,
        rule: &LibraryRule,
        source: RuleSource,
    ) -> JoinPlan {
        let unknown = JoinPlan {
            merge: Merge::Unknown,
            reason: None,
            same_folder: false,
        };
        let rows_needed = source == RuleSource::Evidence
            || [lead, target]
                .iter()
                .any(|file| file.library_id.is_none() || file.raw_path.is_none());
        let (lead_row, target_row) = if rows_needed {
            self.rows_of(&lead.navidrome_id, &target.navidrome_id)
        } else {
            (None, None)
        };
        let lead_library = lead
            .library_id
            .or_else(|| lead_row.as_ref().and_then(|row| row.library_id));
        let target_library = target
            .library_id
            .or_else(|| target_row.as_ref().and_then(|row| row.library_id));
        if let (Some(a), Some(b)) = (lead_library, target_library)
            && a != b
        {
            return JoinPlan {
                merge: Merge::No,
                reason: Some(MergeReason::Libraries),
                same_folder: false,
            };
        }
        let sides = match (rule, source) {
            (LibraryRule::Seen { .. }, RuleSource::Evidence) => match (&lead_row, &target_row) {
                (Some(lead_row), Some(target_row))
                    if !self.wrote_unread(lead) && !self.wrote_unread(target) =>
                {
                    Some((JoinSide::from_row(lead_row), JoinSide::from_row(target_row)))
                }
                _ => None,
            },
            _ => self
                .side_of_file(lead, lead_row.as_deref())
                .zip(self.side_of_file(target, target_row.as_deref())),
        };
        let Some((lead_side, target_side)) = sides else {
            return unknown;
        };
        let mut after = target_side.after_join(&lead_side);
        if !marker {
            // The old join gives the song the lead's release id too.
            after.album_id = lead_side.album_id.clone();
        }
        let (merge, reason) = predict(rule, source, &lead_side, &after);
        JoinPlan {
            merge,
            reason,
            same_folder: lead_side.dir.is_some()
                && lead_side.dir == target_side.dir
                && lead_side.library_id == target_side.library_id,
        }
    }

    /// A song as its file says it is, with the folder and library Navidrome files it under (from
    /// the file's own resolution, else from its row).
    fn side_of_file(&self, file: &ResolvedSongFile, row: Option<&LibrarySongRow>) -> Option<JoinSide> {
        let identity = read_kept_identity(Path::new(&file.absolute_path), file.album_artist.as_deref())?;
        Some(JoinSide {
            library_id: file.library_id.or_else(|| row.and_then(|row| row.library_id)),
            dir: file
                .raw_path
                .as_deref()
                .and_then(dir_of)
                .or_else(|| row.and_then(|row| dir_of(&row.path))),
            album_id: identity.album_id.clone().filter(|id| !is_blank(id)),
            album_version: identity.album_version.clone(),
            release_date: identity.release_date.clone(),
            compilation: identity.compilation,
            album_level: AlbumLevel::new(
                AlbumColumns {
                    album: identity.album.clone().unwrap_or_default(),
                    album_artist: identity.album_artist.join("; "),
                    compilation: identity.compilation,
                    ..Default::default()
                },
                [],
            ),
            ..Default::default()
        })
    }

    /// The rows of Navidrome's song list for two songs, from the copy last read, never waiting
    /// for a read.
    fn rows_of(
        &self,
        first: &str,
        second: &str,
    ) -> (Option<Arc<LibrarySongRow>>, Option<Arc<LibrarySongRow>>) {
        let Some(index) = self
            .services
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.latest())
        else {
            return (None, None);
        };
        (
            index.row_by_id(first).map(Arc::clone),
            index.row_by_id(second).map(Arc::clone),
        )
    }

    /// The Navidrome library a song is in, when its file or its row says.
    fn library_of(&self, file: &ResolvedSongFile) -> Option<i64> {
        file.library_id.or_else(|| {
            let index = self.services.snapshot.as_ref()?.latest()?;
            index.row_by_id(&file.navidrome_id)?.library_id
        })
    }

    /// Whether this service wrote the song's file and Navidrome has not read it since, so its row
    /// is older than its file.
    fn wrote_unread(&self, file: &ResolvedSongFile) -> bool {
        self.services
            .edit_written
            .as_ref()
            .is_some_and(|written| written.holds(&file.navidrome_id))
    }

    /// Finds a cover for the song's album and puts it inside the file, when the file has none.
    pub async fn add_cover(self: &Arc<Self>, id: &str, username: &str, preview: bool) -> LibraryEditOutcome {
        self.add_cover_as(id, username, preview, None).await
    }

    /// [`Self::add_cover`] as one step of a library-wide run, whose id the edit carries.
    pub async fn add_cover_in_run(
        self: &Arc<Self>,
        id: &str,
        username: &str,
        run_id: &str,
    ) -> LibraryEditOutcome {
        self.add_cover_as(id, username, false, Some(run_id.to_string()))
            .await
    }

    async fn add_cover_as(
        self: &Arc<Self>,
        id: &str,
        username: &str,
        preview: bool,
        run_id: Option<String>,
    ) -> LibraryEditOutcome {
        let Some(file) = self.resolve(id).await else {
            return unresolved();
        };
        if tag_edits::has_picture(Path::new(&file.absolute_path)) {
            return LibraryEditOutcome::new(
                "skipped",
                "The song has a picture of its own already, so it was left alone.",
            );
        }
        let Some(found) = self.find_cover(&file).await else {
            return LibraryEditOutcome::new("failed", "No cover for this album could be found.");
        };
        let words = format!("a {} pixel cover from {}", found.side, found.source);
        if preview {
            return LibraryEditOutcome::new("found", format!("Found {words}."));
        }
        if self.dry_run() {
            return LibraryEditOutcome::new(
                "rehearsed",
                format!("Dry run: would put {words} inside {}", file.absolute_path),
            );
        }
        let cover = cover_image::fit_within(&found.bytes, MetadataSettings::EMBEDDED_COVER_SIDE as u32);
        let username = username.to_string();
        self.locked(&file, move |this, file, passes| {
            let before = time_of(Path::new(&file.absolute_path));
            let result = tag_edits::add_cover(
                &GatedTagCommitter::new(passes),
                Path::new(&file.absolute_path),
                &cover,
            );
            this.finish(
                file,
                &username,
                tag_edit_kinds::COVER,
                result,
                None,
                &format!("Added {words}."),
                "The song has a picture already.",
                None,
                before,
                run_id,
            )
        })
        .await
    }

    /// Puts back the song's last edit made here, when the file has not changed since.
    pub async fn undo(self: &Arc<Self>, id: &str, username: &str) -> LibraryEditOutcome {
        let Some(entry) = self.journal.last(id) else {
            return LibraryEditOutcome::new("skipped", "There is no change to this song to undo.");
        };
        let file = self.resolve(id).await;
        let path = file
            .as_ref()
            .map_or_else(|| entry.path.clone(), |file| file.absolute_path.clone());
        let metadata = std::fs::metadata(&path).ok().filter(|m| m.is_file());
        let Some(metadata) = metadata.filter(|_| {
            same_path(&path, &entry.path) && is_inside(&get_full_path(&path), &self.resolver.music_root())
        }) else {
            return unresolved();
        };
        if metadata.len() as i64 != entry.size_after
            || !same_second(last_write_ticks(&path), entry.write_ticks_after)
            || !tag_edits::reads_back(&entry.kind, Path::new(&path), entry.read_back.as_ref())
        {
            return LibraryEditOutcome::new("failed", "The file has changed since, so it was left as it is.");
        }
        if self.dry_run() {
            return LibraryEditOutcome::new(
                "rehearsed",
                format!("Dry run: would undo the last change to {path}"),
            );
        }
        let target = file.unwrap_or_else(|| ResolvedSongFile {
            navidrome_id: id.to_string(),
            absolute_path: path.clone(),
            size_bytes: metadata.len() as i64,
            title: String::new(),
            artist: String::new(),
            album: String::new(),
            suffix: String::new(),
            duration_seconds: None,
            source: PathSource::LocalMappings,
            album_artist: None,
            raw_path: None,
            library_id: None,
        });
        let username = username.to_string();
        self.locked(&target, move |this, target, passes| {
            let at = Path::new(&path);
            let before = time_of(at);
            let tags = GatedTagCommitter::new(passes);
            let result = match entry.kind.as_str() {
                tag_edit_kinds::COVER => tag_edits::remove_cover(&tags, at),
                tag_edit_kinds::ADVISORY => tag_edits::set_advisory(
                    &tags,
                    at,
                    entry
                        .before
                        .get(tag_edit_kinds::ADVISORY)
                        .cloned()
                        .flatten()
                        .and_then(|advisory| advisory.trim().parse::<i32>().ok()),
                ),
                tag_edit_kinds::JOIN_ALBUM if entry.album_before.is_some() => tag_edits::restore_album(
                    &tags,
                    at,
                    entry.album_before.as_ref().expect("checked just above"),
                    entry.before.get(fields::YEAR).cloned().flatten().as_deref(),
                ),
                _ => {
                    let back: IndexMap<String, Option<String>> = entry
                        .before
                        .iter()
                        .filter(|(key, value)| entry.after.get(*key).cloned().flatten() != **value)
                        .map(|(key, value)| (key.clone(), value.clone()))
                        .collect();
                    tag_edits::write(&tags, at, &back)
                }
            };
            if let Some(error) = &result.error {
                return LibraryEditOutcome::new("failed", format!("Could not undo it: {error}."));
            }
            let stamped = this.stamper().stamp(StampTarget::Path, at, before);
            this.journal.mark_undone(&entry.id, true);
            this.remember(target, stamped.stamp());
            this.rescan.soon();
            if matches!(
                entry.kind.as_str(),
                tag_edit_kinds::RETAG | tag_edit_kinds::JOIN_ALBUM
            ) {
                this.mark_stale();
            }
            info!("{username} undid the {} of {path} from an app", entry.kind);
            LibraryEditOutcome::new("applied", "Put back as it was.").with(&result)
        })
        .await
    }

    /// Puts a removed song back where it was, from the server's trash, or the file another one
    /// replaced back in that one's place. The library actions history finds it, or, once the
    /// history no longer keeps its entry, the trash's own note. A copy a duplicate fix moved is
    /// put back by keep-marks, both copies as they were; a copy whose removal carried its marks
    /// onto another is put back here and then hands them back. Keep-marks' claim on the undo is
    /// taken before the note is read, so no step of the fix can land in between.
    pub async fn restore(&self, id: &str, username: &str) -> LibraryEditOutcome {
        let gate = self.gate_parts().gate;
        gate.run_root(|mut unlocked| async move { self.restore_unlocked(&mut unlocked, id, username).await })
            .await
    }

    /// [`Self::restore`] for a caller that already holds an [`Unlocked`] root capability.
    pub async fn restore_unlocked(
        &self,
        unlocked: &mut Unlocked,
        id: &str,
        username: &str,
    ) -> LibraryEditOutcome {
        let held = self.held_restore().await;
        // The put back's writes and its own ask fold into one scan at its end. A follow-up the put
        // back spawns asks for its own scan later.
        let scan_hold = self.rescan.hold();
        let outcome = self.restore_now(unlocked, id, username).await;
        drop(scan_hold);
        held.finished(&outcome);
        outcome
    }

    #[cfg(not(test))]
    async fn held_restore(&self) -> RestoreHeld {
        RestoreHeld
    }

    #[cfg(test)]
    async fn held_restore(&self) -> RestoreHeld {
        let hold = self.restore_hold.lock().take();
        let Some(hold) = hold else {
            return RestoreHeld(None);
        };
        let _ = hold.reached.send(());
        let _ = hold.release.await;
        RestoreHeld(Some(hold.done))
    }

    async fn restore_now(&self, unlocked: &mut Unlocked, id: &str, username: &str) -> LibraryEditOutcome {
        let Some(found) = self.find_trashed(id).await else {
            return LibraryEditOutcome::new("skipped", "This song is not in the server's trash.");
        };
        let trash_path = found.trash_path();
        let kept = match self.kept.get() {
            None => None,
            Some(kept) => match kept.claim(&trash_path).await {
                Some(claim) => Some((kept, claim)),
                None => return LibraryEditOutcome::new("skipped", BUSY_TEXT),
            },
        };
        let note = match store_file::blocking(|| self.quarantine.read_note(&trash_path)) {
            Ok(note) => note,
            Err(why) => {
                debug!("The note of {trash_path} could not be read, so it is put back on its own: {why}");
                None
            }
        };
        let moved = note
            .as_ref()
            .is_some_and(|note| note.kept_move.is_some() || note.kept_aside.is_some());
        if moved && let Some((kept, claim)) = kept {
            if self.dry_run() {
                return LibraryEditOutcome::new(
                    "rehearsed",
                    format!("Dry run: would put back {}", found.original_path()),
                );
            }
            let outcome = kept.put_back(&trash_path, claim, username).await;
            if outcome.state == "applied" {
                self.rescan.soon();
            }
            return outcome;
        }
        let carried = note
            .as_ref()
            .and_then(|note| note.kept_carry.as_ref())
            .is_some_and(|carry| carry.has_work());
        let outcome = match &found {
            Trashed::Row(entry) if entry.action != LibraryAction::Delete => {
                self.put_back_replaced(unlocked, entry, username).await
            }
            Trashed::Note(noted) if action_named(&noted.action).is_some_and(is_replacement_action) => {
                self.put_back_noted(unlocked, noted, username).await
            }
            _ => self.restore_plain(unlocked, &found, username).await,
        };
        if let Some((kept, claim)) = kept {
            drop(claim);
            // The copy is back: what its removal carried onto the copy that stays comes off it.
            if carried && outcome.state == "applied" {
                kept.hand_back(&trash_path);
            }
        }
        outcome
    }

    /// The song in the trash `restore` puts back: the newest Applied removal or replacement in
    /// the history, else the newest note in the trash's index for the id whose file is there.
    /// An index not filled yet (in the first minutes after a start) is filled once, off the
    /// async threads, and looked at again.
    async fn find_trashed(&self, id: &str) -> Option<Trashed> {
        let entry = self.actions.recent(usize::MAX).into_iter().find(|e| {
            e.navidrome_id == id
                && !e.dry_run
                && e.state == StoredActionState::Applied
                && ((e.action == LibraryAction::Delete && e.quarantine_path.is_some()) || is_replacement(e))
        });
        if let Some(entry) = entry {
            return Some(Trashed::Row(entry));
        }
        if let Some(note) = self.noted(id) {
            return Some(Trashed::Note(note));
        }
        if !self.quarantine.trashed_notes().is_empty() {
            return None;
        }
        let quarantine = Arc::clone(&self.quarantine);
        let journal = Arc::clone(&self.actions);
        let music_root = self.resolver.music_root();
        tokio::task::spawn_blocking(move || quarantine.fill_index(&music_root, &journal))
            .await
            .ok()?;
        self.noted(id).map(Trashed::Note)
    }

    /// The newest note in the trash's index for this song whose file is still in the trash.
    fn noted(&self, id: &str) -> Option<TrashedNote> {
        self.quarantine
            .trashed_notes()
            .into_iter()
            .filter(|note| note.navidrome_id == id && file_exists(&note.trash_path))
            .max_by_key(|note| note.at_utc)
    }

    /// The plain restore: the file and its own files back where they were, the outside songs it
    /// was known as linked to it again, its history entry (while the history keeps it) marked put
    /// back, and a scan asked for.
    async fn restore_plain(
        &self,
        unlocked: &mut Unlocked,
        found: &Trashed,
        username: &str,
    ) -> LibraryEditOutcome {
        let trashed = found.trash_path();
        if self.dry_run() {
            if !file_exists(&trashed) {
                return LibraryEditOutcome::new("failed", "The file is no longer in the server's trash.");
            }
            return LibraryEditOutcome::new(
                "rehearsed",
                format!("Dry run: would put back {}", found.original_path()),
            );
        }
        if let Some(library) = &self.services.library {
            library.await_loaded(unlocked).await;
        }
        let gate = self.gate_parts().gate;
        let mut state = (self, found, username, trashed);
        let outcome = gate
            .outer_loop(
                unlocked,
                TargetSet::music_root(),
                &GateCancel::none(),
                &mut state,
                |locks, passes, state| {
                    Box::pin(async move {
                        let (this, found, username, trashed) = state;
                        let _share = if this.services.write_gate.is_some() {
                            Some(locks.write_share_owned().await)
                        } else {
                            None
                        };
                        let exists = {
                            let child = passes.for_child();
                            let trashed_path = PathBuf::from(trashed.as_str());
                            gated_fs::run_blocking(move || gated_fs::is_file(&child, &trashed_path))
                                .await
                                .map_err(Exit::from)?
                        };
                        if !exists {
                            return Ok(LibraryEditOutcome::new(
                                "failed",
                                "The file is no longer in the server's trash.",
                            ));
                        }
                        let music_root = this.resolver.music_root();
                        let restored = {
                            let child = passes.for_child();
                            let quarantine = Arc::clone(&this.quarantine);
                            let trashed_owned = trashed.clone();
                            let root_owned = music_root.clone();
                            gated_fs::run_blocking(move || {
                                quarantine.restore_with_pass(&child, &trashed_owned, Some(&root_owned))
                            })
                            .await
                            .map_err(Exit::from)?
                        };
                        if !restored.moved {
                            return Ok(LibraryEditOutcome::new(
                                "failed",
                                format!(
                                    "Could not put it back: {}.",
                                    restored.error.as_deref().unwrap_or("")
                                ),
                            ));
                        }
                        let put_back = restored.quarantine_path.clone().unwrap_or_default();
                        // The outside songs Octo knew this file as point at it again, as before it was removed.
                        if let Some(mappings) =
                            restored.mappings.as_ref().filter(|mappings| !mappings.is_empty())
                            && let Some(library) = &this.services.library
                            && let Err(e) = library
                                .restore_mappings_with_pass(mappings, &put_back, passes)
                                .await
                        {
                            warn!("The outside songs of {put_back} could not be linked to it again: {e}");
                        }
                        if let Trashed::Row(entry) = found {
                            this.actions.complete(
                                &entry.key,
                                StoredActionState::Restored,
                                Some(&format!("Put back by {username}.")),
                                None,
                                None,
                                None,
                            );
                            this.actions.flush();
                        }
                        this.rescan.soon();
                        info!("{username} put back {put_back} from the trash");
                        Ok(LibraryEditOutcome::new("applied", "Put back in your library."))
                    })
                },
            )
            .await;
        match outcome {
            LoopOutcome::Done(result) => result,
            LoopOutcome::GateClosed(wait) => LibraryEditOutcome::new("folderunavailable", wait.line),
            LoopOutcome::JudgedError(err) => {
                LibraryEditOutcome::new("failed", format!("Could not put it back: {err}."))
            }
            LoopOutcome::GateCancelled | LoopOutcome::TakenBack => {
                LibraryEditOutcome::new("failed", "Octo is stopping.")
            }
        }
    }

    /// Swaps the file a replacement took the place of back in: the file in the library now goes
    /// to the trash (so it can be swapped in again the same way), the old one back in the
    /// library, carrying the identity the song has now so Navidrome keeps it as the same song,
    /// with its plays, favorites, ratings and playlist places. When the old file lands at
    /// another path (another kind of file), its own names go back once Navidrome shows the
    /// song there; at the same path they never left it.
    async fn put_back_replaced(
        &self,
        unlocked: &mut Unlocked,
        entry: &LibraryActionEntry,
        username: &str,
    ) -> LibraryEditOutcome {
        let now = entry.revealed_path.clone().unwrap_or_default();
        self.swap_back(unlocked, entry, &now, username, true).await
    }

    /// [`Self::put_back_replaced`] for a replacement the history no longer keeps, from its trash
    /// note: the file in the library now is the one Navidrome shows for the song's id, since the
    /// swap kept the id, even when it is another kind of file at another path. With no history
    /// entry, nothing is marked put back, no denial is lifted and no notice is reworded; the
    /// swap's own entry is recorded as usual.
    async fn put_back_noted(
        &self,
        unlocked: &mut Unlocked,
        noted: &TrashedNote,
        username: &str,
    ) -> LibraryEditOutcome {
        let Some(now) = self.resolve(&noted.navidrome_id).await else {
            return LibraryEditOutcome::new(
                "failed",
                "Could not work out which file is in your library now, so nothing was swapped.",
            );
        };
        let entry = LibraryActionEntry {
            key: String::new(),
            action: action_named(&noted.action).unwrap_or(LibraryAction::BetterQuality),
            navidrome_id: noted.navidrome_id.clone(),
            username: noted.username.clone(),
            title: noted.title.clone(),
            artist: noted.artist.clone(),
            album: noted.album.clone(),
            source_path: Some(noted.original_path.clone()),
            quarantine_path: Some(noted.trash_path.clone()),
            resolution: Some(now.source),
            state: StoredActionState::Applied,
            detail: None,
            dry_run: false,
            at_utc: noted.at_utc,
            history_kept: None,
            revealed_path: Some(now.absolute_path.clone()),
            copy: false,
            download_allowed: false,
            denied_source: None,
            ..Default::default()
        };
        self.swap_back(unlocked, &entry, &now.absolute_path, username, false)
            .await
    }

    /// The swap itself, `now` being the file in the library in the old one's place. `has_row`
    /// says whether `entry` is the history's own entry, which is then marked put back and whose
    /// denial and notice are taken back.
    async fn swap_back(
        &self,
        unlocked: &mut Unlocked,
        entry: &LibraryActionEntry,
        now: &str,
        username: &str,
        has_row: bool,
    ) -> LibraryEditOutcome {
        let old = entry.quarantine_path.clone().unwrap_or_default();
        let now = now.to_string();
        if self.dry_run() {
            if !file_exists(&old) {
                return if self.settings.current().library_actions.keep_replaced_originals {
                    LibraryEditOutcome::new("failed", "The old file is no longer in the server's trash.")
                } else {
                    LibraryEditOutcome::new("skipped", NOT_KEPT_TEXT)
                };
            }
            if !file_exists(&now) {
                return LibraryEditOutcome::new(
                    "failed",
                    "The file in your library now is missing, so nothing was swapped.",
                );
            }
            return LibraryEditOutcome::new(
                "rehearsed",
                format!("Dry run: would put back {old} in place of {now}"),
            );
        }
        if let Some(library) = &self.services.library {
            library.await_loaded(unlocked).await;
        }
        let gate_parts = self.gate_parts();
        let gate = Arc::clone(&gate_parts.gate);
        let spawner = gate_parts.spawner.clone();
        let mut state = (self, entry, old, now, username, has_row, gate.clone(), spawner);
        let outcome = gate
            .outer_loop(
                unlocked,
                TargetSet::music_root(),
                &GateCancel::none(),
                &mut state,
                |locks, passes, state| {
                    Box::pin(async move {
                        let (this, entry, old, now, username, has_row, gate_ref, spawner) = state;
                        let _share = if this.services.write_gate.is_some() {
                            Some(locks.write_share_owned().await)
                        } else {
                            None
                        };
                        let (old_exists, now_stat) = {
                            let child = passes.for_child();
                            let old_path = PathBuf::from(old.as_str());
                            let now_path = PathBuf::from(now.as_str());
                            gated_fs::run_blocking(move || {
                                let old_exists = gated_fs::is_file(&child, &old_path)?;
                                if !old_exists {
                                    return Ok::<_, GatedFsError>((false, None));
                                }
                                let now_stat = match gated_fs::stat(&child, &now_path) {
                                    Ok(stat) if stat.is_file() => Some(stat),
                                    Ok(_) => None,
                                    Err(err) if err.is_not_found() => None,
                                    Err(err) => return Err(err),
                                };
                                Ok((true, now_stat))
                            })
                            .await
                            .map_err(Exit::from)?
                        };
                        if !old_exists {
                            return Ok(
                                if this.settings.current().library_actions.keep_replaced_originals {
                                    LibraryEditOutcome::new(
                                        "failed",
                                        "The old file is no longer in the server's trash.",
                                    )
                                } else {
                                    LibraryEditOutcome::new("skipped", NOT_KEPT_TEXT)
                                },
                            );
                        }
                        let Some(now_stat) = now_stat else {
                            return Ok(LibraryEditOutcome::new(
                                "failed",
                                "The file in your library now is missing, so nothing was swapped.",
                            ));
                        };
                        let music_root = this.resolver.music_root();
                        let (current, own) = {
                            let child = passes.for_child();
                            let now_path = PathBuf::from(now.as_str());
                            let old_path = PathBuf::from(old.as_str());
                            gated_fs::run_blocking(move || {
                                let current = read_identity_with_pass(&child, &now_path)?;
                                let own = read_identity_with_pass(&child, &old_path)?;
                                Ok::<_, GatedFsError>((current, own))
                            })
                            .await
                            .map_err(Exit::from)?
                        };
                        let renamed = matches!((&current, &own), (Some(current), Some(own))
                            if KeptIdentityTags::pid_inputs(current) != KeptIdentityTags::pid_inputs(own));
                        if renamed && let Some(current) = &current {
                            let applied = {
                                let child = passes.for_child();
                                let old_path = PathBuf::from(old.as_str());
                                let current_owned = current.clone();
                                gated_fs::run_blocking(move || {
                                    apply_identity_with_pass(&child, &old_path, &current_owned)
                                })
                                .await
                                .map_err(Exit::from)?
                            };
                            if let Err(e) = applied {
                                return Ok(LibraryEditOutcome::new(
                                    "failed",
                                    format!("Could not get the old file ready ({e})."),
                                ));
                            }
                        }
                        let size = now_stat.size as i64;
                        let out = {
                            let child = passes.for_child();
                            let quarantine = Arc::clone(&this.quarantine);
                            let file_info = ResolvedSongFile {
                                navidrome_id: entry.navidrome_id.clone(),
                                absolute_path: now.clone(),
                                size_bytes: size,
                                title: entry.title.clone(),
                                artist: entry.artist.clone(),
                                album: entry.album.clone(),
                                suffix: String::new(),
                                duration_seconds: None,
                                source: entry.resolution.unwrap_or(PathSource::NativeApi),
                                album_artist: None,
                                raw_path: None,
                                library_id: None,
                            };
                            let root_owned = music_root.clone();
                            let user_owned = (*username).to_string();
                            gated_fs::run_blocking(move || {
                                quarantine.move_file_with_pass(
                                    &child,
                                    &file_info,
                                    &root_owned,
                                    LibraryAction::BetterQuality,
                                    &user_owned,
                                    None,
                                )
                            })
                            .await
                            .map_err(Exit::from)?
                        };
                        if !out.moved {
                            if renamed && let Some(own) = &own {
                                let child = passes.for_child();
                                let old_path = PathBuf::from(old.as_str());
                                let own_owned = own.clone();
                                let _ = gated_fs::run_blocking(move || {
                                    apply_identity_with_pass(&child, &old_path, &own_owned)
                                })
                                .await;
                            }
                            return Ok(LibraryEditOutcome::new(
                                "failed",
                                format!(
                                    "Could not move the file in your library now aside: {}.",
                                    out.error.as_deref().unwrap_or("")
                                ),
                            ));
                        }
                        let newer = out.quarantine_path.clone().unwrap_or_default();
                        let back = {
                            let child = passes.for_child();
                            let quarantine = Arc::clone(&this.quarantine);
                            let old_owned = old.clone();
                            let root_owned = music_root.clone();
                            gated_fs::run_blocking(move || {
                                quarantine.restore_with_pass(&child, &old_owned, Some(&root_owned))
                            })
                            .await
                            .map_err(Exit::from)?
                        };
                        if !back.moved {
                            // The library is never left without the song: the newer file goes back.
                            let undone = {
                                let child = passes.for_child();
                                let quarantine = Arc::clone(&this.quarantine);
                                let newer_owned = newer.clone();
                                let root_owned = music_root.clone();
                                gated_fs::run_blocking(move || {
                                    quarantine.restore_with_pass(&child, &newer_owned, Some(&root_owned))
                                })
                                .await
                                .map_err(Exit::from)?
                            };
                            if renamed && let Some(own) = &own {
                                let child = passes.for_child();
                                let old_path = PathBuf::from(old.as_str());
                                let own_owned = own.clone();
                                let _ = gated_fs::run_blocking(move || {
                                    apply_identity_with_pass(&child, &old_path, &own_owned)
                                })
                                .await;
                            }
                            return Ok(LibraryEditOutcome::new(
                                "failed",
                                format!(
                                    "Could not put the old file back: {}.{}",
                                    back.error.as_deref().unwrap_or(""),
                                    if undone.moved {
                                        " The song is as it was."
                                    } else {
                                        ""
                                    }
                                ),
                            ));
                        }
                        let restored = back.quarantine_path.clone().unwrap_or_default();
                        this.note_restored(entry, &restored);
                        let revealed = restored.clone();
                        let updated = {
                            let child = passes.for_child();
                            let quarantine = Arc::clone(&this.quarantine);
                            let newer_owned = newer.clone();
                            gated_fs::run_blocking(move || {
                                quarantine.update_note_with_pass(&child, &newer_owned, |note| {
                                    note.revealed_path = Some(revealed);
                                })
                            })
                            .await
                            .map_err(Exit::from)?
                        };
                        if let Err(why) = updated {
                            warn!("The note of {newer} could not say which file took its place: {why}");
                        }
                        // The outside songs follow their files: the newer one's go to the trash with it, so
                        // swapping it in again gives them back, and the old file's come back to it, a file kept
                        // as heard still kept as heard.
                        if let Some(library) = &this.services.library {
                            match library.forget_mapping_with_pass(now, passes).await {
                                Ok(newer_songs) => {
                                    let child = passes.for_child();
                                    let quarantine = Arc::clone(&this.quarantine);
                                    let newer_owned = newer.clone();
                                    gated_fs::run_blocking(move || {
                                        quarantine.record_mappings_with_pass(
                                            &child,
                                            &newer_owned,
                                            &newer_songs,
                                        )
                                    })
                                    .await
                                    .map_err(Exit::from)?;
                                }
                                Err(e) => {
                                    warn!("The outside songs of {now} could not be moved aside with it: {e}");
                                }
                            }
                            if let Some(mappings) =
                                back.mappings.as_ref().filter(|mappings| !mappings.is_empty())
                                && let Err(e) = library
                                    .restore_mappings_with_pass(mappings, &restored, passes)
                                    .await
                            {
                                warn!("The outside songs of {restored} could not be linked to it again: {e}");
                            }
                        }
                        if *has_row {
                            this.actions.complete(
                                &entry.key,
                                StoredActionState::Restored,
                                Some(&format!("Put back by {username}.")),
                                None,
                                None,
                                None,
                            );
                        }
                        this.actions.record(LibraryActionEntry {
                            key: LibraryActionJournal::make_key(
                                LibraryAction::BetterQuality,
                                &entry.navidrome_id,
                                &format!("{PUT_BACK_KEY}{}", dotnet_ticks(Utc::now())),
                            ),
                            source_path: Some(now.clone()),
                            quarantine_path: Some(newer.clone()),
                            revealed_path: Some(restored.clone()),
                            state: StoredActionState::Applied,
                            detail: Some(format!(
                                "Put back by {username}: the old copy took the newer one's place."
                            )),
                            username: (*username).to_string(),
                            at_utc: Utc::now(),
                            history_kept: None,
                            // The denial is lifted below, once; swapping back again denies nothing.
                            denied_source: None,
                            action_id: None,
                            promised: false,
                            refused: false,
                            waiting_for_folder: None,
                            queued: None,
                            ..(*entry).clone()
                        });
                        this.actions.flush();
                        if *has_row {
                            this.undo_replacement_marks(entry);
                        }
                        this.rescan.soon();
                        info!("{username} put back {restored} in place of {now}, which went to {newer}");
                        if renamed && let Some(own) = own {
                            if restored == *now {
                                // The same path keeps the same song, so its own names go back at once.
                                let child = passes.for_child();
                                let restored_path = PathBuf::from(&restored);
                                let own_owned = own.clone();
                                if let Ok(Err(e)) = gated_fs::run_blocking(move || {
                                    apply_identity_with_pass(&child, &restored_path, &own_owned)
                                })
                                .await
                                {
                                    warn!("The old names of {restored} could not be written back: {e}");
                                }
                                this.note_restored(entry, &restored);
                                this.rescan.soon();
                            } else {
                                let (resolver, rescan, id) = (
                                    this.resolver.clone(),
                                    this.rescan.clone(),
                                    entry.navidrome_id.clone(),
                                );
                                let gate_task = Arc::clone(gate_ref);
                                let _ = spawner.spawn_top(move |mut task_unlocked| async move {
                                    let deadline =
                                        gate_task.deadline(Target::MusicRoot, Duration::from_secs(600));
                                    let app_token = gate_task.app_token().clone();
                                    let cancel = GateCancel::none();
                                    loop {
                                        let mut probe_state = ();
                                        let matched = gate_task
                                            .outer_loop(
                                                &mut task_unlocked,
                                                TargetSet::music_root(),
                                                &cancel,
                                                &mut probe_state,
                                                |_locks, passes, _s| {
                                                    let resolver = Arc::clone(&resolver);
                                                    let id = id.clone();
                                                    let restored = restored.clone();
                                                    let child = passes.for_child();
                                                    Box::pin(async move {
                                                        let found = resolver
                                                            .resolve_with_pass(&child, &id)
                                                            .await
                                                            .map_err(Exit::from)?;
                                                        Ok(found.is_some_and(|song| {
                                                            song.absolute_path == restored
                                                        }))
                                                    })
                                                },
                                            )
                                            .await;
                                        if matches!(matched, LoopOutcome::Done(true)) {
                                            break;
                                        }
                                        if matches!(
                                            matched,
                                            LoopOutcome::GateCancelled | LoopOutcome::TakenBack
                                        ) {
                                            return;
                                        }
                                        if deadline.is_expired() {
                                            if matches!(
                                                deadline.wait(&mut task_unlocked, &cancel).await,
                                                DeadlineEnd::Expired
                                                    | DeadlineEnd::Cancelled
                                                    | DeadlineEnd::TakenBack
                                            ) {
                                                break;
                                            }
                                            continue;
                                        }
                                        tokio::select! {
                                            _ = app_token.cancelled() => return,
                                            _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                                        }
                                    }
                                    let mut apply_state = ();
                                    let applied = gate_task
                                        .outer_loop(
                                            &mut task_unlocked,
                                            TargetSet::music_root(),
                                            &cancel,
                                            &mut apply_state,
                                            |locks, passes, _s| {
                                                let path_for_tags = PathBuf::from(&restored);
                                                let own = own.clone();
                                                let child = passes.for_child();
                                                Box::pin(async move {
                                                    let _share = locks.write_share_owned().await;
                                                    gated_fs::run_blocking(move || {
                                                        apply_identity_with_pass(&child, &path_for_tags, &own)
                                                    })
                                                    .await
                                                    .map_err(Exit::from)
                                                })
                                            },
                                        )
                                        .await;
                                    if let LoopOutcome::Done(Err(e)) = applied {
                                        warn!("The old names of {restored} could not be written back: {e}");
                                    }
                                    rescan.soon();
                                });
                            }
                        }
                        Ok(LibraryEditOutcome::new(
                            "applied",
                            "Put back your old copy. The one that replaced it is in Recently removed.",
                        ))
                    })
                },
            )
            .await;
        match outcome {
            LoopOutcome::Done(result) => result,
            LoopOutcome::GateClosed(wait) => LibraryEditOutcome::new("folderunavailable", wait.line),
            LoopOutcome::JudgedError(err) => {
                LibraryEditOutcome::new("failed", format!("Could not put the old file back: {err}."))
            }
            LoopOutcome::GateCancelled | LoopOutcome::TakenBack => {
                LibraryEditOutcome::new("failed", "Octo is stopping.")
            }
        }
    }

    /// What a Wrong song or Wrong version left besides the swap, taken back once its original is
    /// in place again: the Soulseek file it denied as the wrong song (that one denial and no
    /// other), and the library sweep's note, which then says the original was put back. A swap
    /// back of a put back lifts no denial; it brings the replacement in again, so the note reads
    /// as replaced again, and whichever way the files last went, the note says so.
    fn undo_replacement_marks(&self, entry: &LibraryActionEntry) {
        if !matches!(
            entry.action,
            LibraryAction::WrongSong | LibraryAction::WrongVersion
        ) {
            return;
        }
        let swapped_back = entry.key.contains(PUT_BACK_KEY);
        if !swapped_back
            && let (Some(denied), Some(rejected)) = (&entry.denied_source, &self.services.rejected_peers)
        {
            // One song's refusal is lifted by its scope; an older entry's, for every song, by the
            // file alone.
            match denied.scope.as_deref() {
                Some(scope) => rejected.allow_scoped(&denied.username, &denied.filename, scope),
                None => rejected.allow(&denied.username, &denied.filename),
            };
        }
        if let Some(notices) = &self.services.notices {
            let reworded = if swapped_back {
                notices.mark_replaced_again(&entry.navidrome_id) || notices.mark_put_back(&entry.navidrome_id)
            } else {
                notices.mark_put_back(&entry.navidrome_id)
            };
            if reworded {
                notices.flush();
            }
        }
    }

    /// The songs removed from the apps or the playlists that are still in the trash, newest first:
    /// the history's entries, and the trash's own notes for songs whose entry the history no
    /// longer keeps. Never walks the trash: the notes come from its index as it is now.
    pub fn trash(&self) -> Vec<TrashedSong> {
        let days = self
            .settings
            .current()
            .library_actions
            .effective_quarantine_retention_days();
        let rows = self.actions.recent(usize::MAX);
        let listed: Vec<&LibraryActionEntry> = rows
            .iter()
            .filter(|e| {
                (e.action == LibraryAction::Delete || is_replacement(e))
                    && !e.dry_run
                    && e.state == StoredActionState::Applied
                    && e.quarantine_path.as_deref().is_some_and(file_exists)
            })
            .collect();
        // Only a row that is listed stands in for its note: a note whose rows are all left out
        // (one still Pending, say) is listed from the note itself.
        let named: HashSet<&str> = listed
            .iter()
            .filter_map(|e| e.quarantine_path.as_deref())
            .collect();
        let mut notes: Vec<TrashedNote> = self
            .quarantine
            .trashed_notes()
            .into_iter()
            .filter(|note| !named.contains(note.trash_path.as_str()) && file_exists(&note.trash_path))
            .collect();
        notes.sort_by_key(|note| std::cmp::Reverse(note.at_utc));
        let mut notes = notes.into_iter().peekable();
        let music_root = self.resolver.music_root();
        let mut seen: HashSet<String> = HashSet::new();
        let mut songs = Vec::new();
        'rows: for e in listed {
            while let Some(note) = notes.next_if(|note| note.at_utc > e.at_utc) {
                if songs.len() == TRASH_LISTED {
                    break 'rows;
                }
                if seen.insert(note.navidrome_id.clone()) {
                    songs.push(self.noted_song(&note, days, &music_root));
                }
            }
            if songs.len() == TRASH_LISTED {
                break;
            }
            if seen.insert(e.navidrome_id.clone()) {
                songs.push(self.journaled_song(e, days));
            }
        }
        for note in notes {
            if songs.len() == TRASH_LISTED {
                break;
            }
            if seen.insert(note.navidrome_id.clone()) {
                songs.push(self.noted_song(&note, days, &music_root));
            }
        }
        songs
    }

    /// A song in the trash as the history's entry tells it.
    fn journaled_song(&self, e: &LibraryActionEntry, days: i32) -> TrashedSong {
        let trashed = e.quarantine_path.clone().unwrap_or_default();
        TrashedSong {
            id: e.navidrome_id.clone(),
            title: e.title.clone(),
            artist: e.artist.clone(),
            album: e.album.clone(),
            username: e.username.clone(),
            removed_utc: e.at_utc,
            gone_utc: gone_at(e.at_utc, days),
            key: Some(e.key.clone()),
            blocks_downloads: e.blocks_downloads(),
            sidecars: self.quarantine.sidecar_names(&trashed),
            replaced: is_replacement(e).then(|| ReplacedFiles {
                was: AudioSummary::describe(Some(&trashed)).0,
                now: AudioSummary::describe(e.revealed_path.as_deref()).0,
            }),
        }
    }

    /// A song in the trash as its own note tells it, once the history no longer keeps its entry:
    /// no entry to allow downloading again from, so it blocks nothing. A replacement's file in
    /// the library now is the one its note names, or for a copy a duplicate fix set aside, the
    /// moved-in file at its old place; a place outside the music folder is never read.
    fn noted_song(&self, note: &TrashedNote, days: i32, music_root: &str) -> TrashedSong {
        let replacement = action_named(&note.action).is_some_and(is_replacement_action);
        let now = if note.has_aside {
            Some(note.original_path.clone())
        } else {
            note.revealed_path.clone()
        }
        .filter(|now| self.quarantine.library_path_ok(now, music_root).is_ok());
        TrashedSong {
            id: note.navidrome_id.clone(),
            title: note.title.clone(),
            artist: note.artist.clone(),
            album: note.album.clone(),
            username: note.username.clone(),
            removed_utc: note.at_utc,
            gone_utc: gone_at(note.at_utc, days),
            key: None,
            blocks_downloads: false,
            sidecars: self.quarantine.sidecar_names(&note.trash_path),
            replaced: replacement.then(|| ReplacedFiles {
                was: AudioSummary::describe(Some(&note.trash_path)).0,
                now: AudioSummary::describe(now.as_deref()).0,
            }),
        }
    }

    /// The tags a download of this song would get, found the way a download finds them (its
    /// fingerprint when that is set up, then the catalogs), beside what the file says now.
    /// Writes nothing.
    pub async fn lookup(&self, id: &str) -> SongLookup {
        let Some(file) = self.resolve(id).await else {
            return SongLookup::said("unresolved", UNRESOLVED_TEXT);
        };
        let Some(identifier) = &self.services.identifier else {
            return SongLookup::said("failed", "This server cannot look songs up.");
        };

        let current = match tag_edits::read(Path::new(&file.absolute_path)) {
            Ok(current) => current,
            Err(e) => {
                return SongLookup::said("failed", format!("Could not read the song's tags ({e})."));
            }
        };

        let mut song = Song {
            artist: current
                .get(fields::ARTIST)
                .cloned()
                .flatten()
                .unwrap_or_else(|| file.artist.clone()),
            title: current
                .get(fields::TITLE)
                .cloned()
                .flatten()
                .unwrap_or_else(|| file.title.clone()),
            album: String::new(),
            duration: file.duration_seconds,
            ..Song::default()
        };
        if let Some(verification) = &self.services.verification
            && verification.is_fingerprinting_enabled()
        {
            let verdict = FingerprintVerifier::verify(
                verification.as_ref(),
                &file.absolute_path,
                &song.artist,
                &song.title,
            )
            .await;
            song.verification = Some(Box::new(verdict));
        }
        let request = ReleaseIdentifier::request_for(&song, &song.artist, &song.title, None, None);
        // Never canceled: the handler's future is dropped when the client goes, which stops
        // the lookup.
        let token = CancellationToken::new();
        let plan = match identifier
            .identify::<()>(
                &song,
                request,
                &file.absolute_path,
                true,
                None::<&AlbumTagContext>,
                &token,
            )
            .await
        {
            Ok(plan) => plan,
            Err(_) => {
                info!("Lookup of {} failed: cancelled", file.absolute_path);
                return SongLookup {
                    state: "failed".into(),
                    detail: Some("The lookup did not work (The operation was canceled.).".into()),
                    current,
                    ..SongLookup::default()
                };
            }
        };
        let mut plan = plan;
        plan.apply_to(&mut song);
        BaseDownloadService::fill_blanks_from_catalog(&mut song, plan.catalog_best.as_ref());
        let chosen = plan.chosen.as_ref().map(|chosen| &chosen.candidate);
        SongLookup {
            state: "found".into(),
            detail: None,
            current,
            suggested: suggested(&song),
            confidence: Some(plan.confidence.name().to_string()),
            source: chosen.map(|chosen| chosen.source.name().to_string()).or_else(|| {
                plan.catalog_best.as_ref().map(|best| {
                    // An id above Deezer's range is Apple's: Apple's catalog answered.
                    octo_core::metadata::apple_as_deezer::catalog_name(best.track_id.as_deref().unwrap_or(""))
                        .to_string()
                })
            }),
            release: chosen.map(TagPlan::describe),
        }
    }

    async fn find_cover(&self, file: &ResolvedSongFile) -> Option<FoundCover> {
        let finder = self.services.cover_finder.as_ref()?;
        let tags = tag_edits::read(Path::new(&file.absolute_path)).ok()?;
        let tag = |name: &str| tags.get(name).cloned().flatten();
        let artist = tag(fields::ALBUM_ARTIST)
            .or_else(|| file.album_artist.clone())
            .or_else(|| tag(fields::ARTIST))
            .unwrap_or_else(|| file.artist.clone());
        let album = tag(fields::ALBUM).unwrap_or_else(|| file.album.clone());
        let key = SongIdentity::match_key(&artist, &album);
        if let Some((cover, at)) = self.covers.lock().get(&key)
            && at.elapsed() < Self::COVER_MEMORY
        {
            return cover.clone();
        }

        // The names alone still find most covers when the file cannot be read again.
        let (release_id, barcode) = match open_tags(&file.absolute_path) {
            Ok(tag_file) => (
                extras::read_text(&tag_file, TagFields::ALBUM_ID),
                extras::read_text(&tag_file, TagFields::BARCODE),
            ),
            Err(_) => (None, None),
        };

        let query = AlbumCoverQuery {
            artist: artist.clone(),
            album: Some(album.clone()),
            title: Some(tag(fields::TITLE).unwrap_or_else(|| file.title.clone())),
            music_brainz_release_id: release_id,
            music_brainz_release_group_id: None,
            barcode,
        };
        let found = finder.find(&query).await;
        let mut covers = self.covers.lock();
        covers.retain(|_, (_, at)| at.elapsed() < Self::COVER_MEMORY);
        covers.insert(key, (found.clone(), Instant::now()));
        found
    }

    /// The file Navidrome's answers prove; else the one this service wrote lately, when Navidrome
    /// still reports its size from before the write; and only then the file Octo's own record of
    /// a download with these tags names, which is a guess.
    async fn resolve(&self, id: &str) -> Option<ResolvedSongFile> {
        let legs = self.resolver.resolve_legs(id).await;
        if let Some(found) = &legs.found {
            return Some(found.clone());
        }
        if let Some(written) = self.written_file(id) {
            return Some(written);
        }
        self.resolver.resolve_guess(id, &legs).await
    }

    /// The file this service wrote for the song, as long as it still stands as it was left.
    fn written_file(&self, id: &str) -> Option<ResolvedSongFile> {
        if let Some(written) = &self.services.edit_written {
            return written.find(id);
        }
        let written = self.written.lock().get(id).cloned()?;
        if written.at.elapsed() > Self::WRITTEN_MEMORY {
            return None;
        }
        let metadata = std::fs::metadata(&written.path).ok().filter(|m| m.is_file())?;
        if metadata.len() != written.size
            || !same_second(last_write_ticks(&written.path), written.write_ticks)
        {
            return None;
        }
        if !is_inside(&get_full_path(&written.path), &self.resolver.music_root()) {
            return None;
        }
        Some(ResolvedSongFile {
            size_bytes: metadata.len() as i64,
            ..written.file
        })
    }

    /// The old file put back in the library at `path`, as the song `entry` was about.
    fn note_restored(&self, entry: &LibraryActionEntry, path: &str) {
        // A move back from the trash is not stamped, so the memory takes nothing of it.
        self.remember(
            &ResolvedSongFile {
                navidrome_id: entry.navidrome_id.clone(),
                absolute_path: path.to_string(),
                size_bytes: 0,
                title: entry.title.clone(),
                artist: entry.artist.clone(),
                album: entry.album.clone(),
                suffix: Path::new(path)
                    .extension()
                    .map(|extension| extension.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                duration_seconds: None,
                source: entry.resolution.unwrap_or(PathSource::NativeApi),
                album_artist: None,
                raw_path: None,
                library_id: None,
            },
            None,
        );
    }

    fn stamper(&self) -> Stamper {
        self.stamper.lock().clone()
    }

    /// Stamps the files this service writes with `stamper` from now on (tests).
    pub fn use_stamper(&self, stamper: Stamper) {
        *self.stamper.lock() = stamper;
    }

    /// Marks the snapshot's copy of the library old, at most once a minute.
    fn mark_stale(&self) {
        if let Some(stale) = &self.stale {
            stale.mark();
        }
    }

    /// Remembers the file this service wrote: in the memory only with the stamp Octo gave it.
    fn remember(&self, file: &ResolvedSongFile, stamp: Option<&Stamp>) {
        if let Some(written) = &self.services.edit_written {
            if let Some(stamp) = stamp {
                written.note(file, stamp);
            }
            return;
        }
        if let Some(metadata) = std::fs::metadata(&file.absolute_path)
            .ok()
            .filter(|m| m.is_file())
        {
            self.written.lock().insert(
                file.navidrome_id.clone(),
                Written {
                    path: file.absolute_path.clone(),
                    size: metadata.len(),
                    write_ticks: last_write_ticks(&file.absolute_path),
                    at: Instant::now(),
                    file: file.clone(),
                },
            );
        }
    }

    /// One change to one file at a time; the file work runs off the async threads, under the music-root pass it is handed.
    async fn locked<F>(self: &Arc<Self>, file: &ResolvedSongFile, work: F) -> LibraryEditOutcome
    where
        F: FnOnce(&LibraryEditService, &ResolvedSongFile, &PassSet) -> LibraryEditOutcome + Send + 'static,
    {
        struct BusyClaim<'a> {
            busy: &'a Mutex<HashSet<String>>,
            key: String,
        }

        impl Drop for BusyClaim<'_> {
            fn drop(&mut self) {
                self.busy.lock().remove(&self.key);
            }
        }

        // Every write of the change and the edit's own ask fold into one scan at its end, however
        // long the change takes.
        let _scan_hold = self.rescan.hold();
        let key = get_full_path(&file.absolute_path);
        let gate = self.gate_parts().gate;
        let gate_inner = Arc::clone(&gate);
        let mut state = (Arc::clone(self), file.clone(), key, Some(work));
        let outcome = gate
            .run_root(|mut unlocked| async move {
                gate_inner
                    .outer_loop(
                        &mut unlocked,
                        TargetSet::music_root(),
                        &GateCancel::none(),
                        &mut state,
                        |locks, passes, state| {
                            let child = passes.for_child();
                            Box::pin(async move {
                                let (this, file, key, work_slot) = state;
                                if !this.busy.lock().insert(key.clone()) {
                                    return Ok(LibraryEditOutcome::new("skipped", BUSY_TEXT));
                                }
                                let _busy_claim = BusyClaim {
                                    busy: &this.busy,
                                    key: key.clone(),
                                };
                                let _share = if this.services.write_gate.is_some() {
                                    Some(locks.write_share_owned().await)
                                } else {
                                    None
                                };
                                let work = work_slot.take().expect("locked edit runs once");
                                let service = Arc::clone(this);
                                let file = file.clone();
                                let done =
                                    tokio::task::spawn_blocking(move || work(&service, &file, &child)).await;
                                Ok(done.unwrap_or_else(|e| {
                                    LibraryEditOutcome::new(
                                        "failed",
                                        format!("Could not change the song: {e}."),
                                    )
                                }))
                            })
                        },
                    )
                    .await
            })
            .await;
        match outcome {
            LoopOutcome::Done(result) => result,
            LoopOutcome::GateClosed(wait) => LibraryEditOutcome::new("folderunavailable", wait.line),
            LoopOutcome::JudgedError(err) => {
                LibraryEditOutcome::new("failed", format!("Could not change the song: {err}."))
            }
            LoopOutcome::GateCancelled | LoopOutcome::TakenBack => {
                LibraryEditOutcome::new("failed", "Octo is stopping.")
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finish(
        &self,
        file: &ResolvedSongFile,
        username: &str,
        kind: &str,
        result: TagEditResult,
        album_before: Option<KeptIdentity>,
        changed_text: &str,
        same_text: &str,
        lead: Option<&ResolvedSongFile>,
        before: Option<SystemTime>,
        run_id: Option<String>,
    ) -> LibraryEditOutcome {
        if let Some(error) = &result.error {
            return LibraryEditOutcome::new("failed", format!("Could not change the song: {error}."));
        }
        if !result.changed {
            return LibraryEditOutcome::new("skipped", same_text).with(&result);
        }
        // The tag library has closed the file: its time is set before anything else.
        let at = Path::new(&file.absolute_path);
        let stamped = self.stamper().stamp(StampTarget::Path, at, before);
        let (size, write_ticks_after) = stamped.file_state();
        let keys: Vec<String> = result.after.keys().cloned().collect();
        let read_back = tag_edits::read_back(kind, at, &keys);
        let lead_size = lead.map_or(0, |lead| {
            std::fs::metadata(&lead.absolute_path).map_or(0, |m| m.len() as i64)
        });
        let lead_write_ticks = lead.map_or(0, |lead| last_write_ticks(&lead.absolute_path));
        let kept = self.journal.record(
            TagEditEntry {
                id: uuid::Uuid::new_v4().simple().to_string(),
                navidrome_id: file.navidrome_id.clone(),
                path: file.absolute_path.clone(),
                kind: kind.to_string(),
                username: username.to_string(),
                before: result.before.clone(),
                after: result.after.clone(),
                size_after: size,
                write_ticks_after,
                at_utc: Utc::now(),
                album_before,
                undone: false,
                run_id,
                lead_id: lead.map(|lead| lead.navidrome_id.clone()),
                lead_path: lead.map(|lead| lead.absolute_path.clone()),
                lead_size,
                lead_write_ticks,
                read_back,
            },
            true,
        );
        if !kept {
            warn!(
                "The {kind} of {} was written but could not be kept for an undo",
                file.absolute_path
            );
        }
        self.remember(file, stamped.stamp());
        self.rescan.soon();
        if matches!(kind, tag_edit_kinds::RETAG | tag_edit_kinds::JOIN_ALBUM) {
            self.mark_stale();
        }
        info!(
            "{username} made a {kind} of {} from an app: {changed_text}",
            file.absolute_path
        );
        LibraryEditOutcome::new("applied", changed_text).with(&result)
    }
}

/// What a join would do to the songs' albums, worked out before anything is written.
struct JoinPlan {
    merge: Merge,
    reason: Option<MergeReason>,
    /// Both songs are in one folder of one library.
    same_folder: bool,
}

impl JoinPlan {
    /// Whether the join that also copies the lead's release id merges, or is no worse than it was
    /// before the server could say: unknown, with both songs in one folder.
    fn merges_today(&self) -> bool {
        self.merge == Merge::Yes || (self.merge == Merge::Unknown && self.same_folder)
    }

    /// A skipped join, with what the plan knows of the albums.
    fn said(&self, state: &str, words: &str) -> LibraryEditOutcome {
        let mut outcome = LibraryEditOutcome::new(state, words);
        outcome.merges = Some(self.merge.name().to_string());
        outcome.merge_reason = self.reason.map(|reason| reason.name().to_string());
        outcome
    }
}

/// Marks the library snapshot's copy old after a change, at most once a `every`: the first change
/// marks at once, and a change inside that time marks again when it ends, so the copy read next
/// is one that follows the last change of a run.
pub struct StaleMarks {
    snapshot: Arc<LibrarySnapshot>,
    every: Duration,
    window: Arc<Mutex<StaleWindow>>,
}

#[derive(Default)]
struct StaleWindow {
    last: Option<tokio::time::Instant>,
    /// A mark waits for the time to end.
    trailing: bool,
}

impl StaleMarks {
    pub fn new(snapshot: Arc<LibrarySnapshot>, every: Duration) -> Self {
        StaleMarks {
            snapshot,
            every,
            window: Arc::new(Mutex::new(StaleWindow::default())),
        }
    }

    pub fn mark(&self) {
        let now = tokio::time::Instant::now();
        let mut window = self.window.lock();
        let last = window.last;
        let wait = match last {
            Some(last) if now.duration_since(last) < self.every => self.every - now.duration_since(last),
            _ => {
                window.last = Some(now);
                drop(window);
                self.snapshot.mark_stale();
                return;
            }
        };
        if window.trailing {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            // Nothing to wait on: mark now rather than not at all.
            drop(window);
            self.snapshot.mark_stale();
            return;
        };
        window.trailing = true;
        let (snapshot, shared) = (Arc::clone(&self.snapshot), Arc::clone(&self.window));
        runtime.spawn(async move {
            tokio::time::sleep(wait).await;
            {
                let mut window = shared.lock();
                window.trailing = false;
                window.last = Some(tokio::time::Instant::now());
            }
            snapshot.mark_stale();
        });
    }
}

/// The lookup's suggestion in the apps' names, keeping only what it found.
pub fn suggested(song: &Song) -> TagValues {
    fn text(value: Option<&str>) -> Option<String> {
        value
            .filter(|value| !is_blank(value))
            .map(|value| value.trim().to_string())
    }
    fn number(value: Option<i32>) -> Option<String> {
        value.filter(|value| *value > 0).map(|value| value.to_string())
    }
    let found: [(&str, Option<String>); 9] = [
        (fields::TITLE, text(Some(&song.title))),
        (fields::ARTIST, text(Some(&song.artist))),
        (fields::ALBUM, text(Some(&song.album))),
        (fields::ALBUM_ARTIST, text(song.album_artist.as_deref())),
        (fields::YEAR, number(song.year)),
        (fields::GENRE, text(song.genre.as_deref())),
        (fields::TRACK, number(song.track)),
        (fields::DISC, number(song.disc_number)),
        (
            fields::ISRC,
            song.isrc.as_deref().and_then(SongIdentity::normalize_isrc),
        ),
    ];
    found
        .into_iter()
        .filter(|(_, value)| value.is_some())
        .map(|(name, value)| (name.to_string(), value))
        .collect()
}

fn unresolved() -> LibraryEditOutcome {
    LibraryEditOutcome::new("unresolved", UNRESOLVED_TEXT)
}

/// The fields an edit changed, by name.
fn changed(result: &TagEditResult) -> impl Iterator<Item = &str> {
    result
        .after
        .iter()
        .filter(|(key, value)| result.before.get(*key).cloned().flatten() != **value)
        .map(|(key, _)| key.as_str())
}

/// Field names in a sentence: "tags", "genre", "genre and track number", "a, b and c".
fn field_words<'a>(names: impl Iterator<Item = &'a str>) -> String {
    let mut words: Vec<&str> = Vec::new();
    for name in names {
        let word = tag_edits::words(fields::canonical(name).unwrap_or(name));
        if !words.contains(&word) {
            words.push(word);
        }
    }
    match words.len() {
        0 => "tags".to_string(),
        1 => words[0].to_string(),
        n => format!("{} and {}", words[..n - 1].join(", "), words[n - 1]),
    }
}

fn same_path(a: &str, b: &str) -> bool {
    get_full_path(a) == get_full_path(b)
}

fn file_exists(path: &str) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file())
}

fn read_identity_with_pass(passes: &PassSet, path: &Path) -> Result<Option<KeptIdentity>, GatedFsError> {
    match gated_fs::open_read(passes, path) {
        Ok(mut reader) => Ok(read_kept_identity_handle(path, &mut reader, None)),
        Err(err)
            if err.is_stale()
                || err.is_needs_gate()
                || err.as_root_file().is_some_and(RootFileError::is_lost_disk) =>
        {
            Err(err)
        }
        Err(_) => Ok(None),
    }
}

fn apply_identity_with_pass(
    passes: &PassSet,
    path: &Path,
    identity: &KeptIdentity,
) -> Result<Result<(), String>, GatedFsError> {
    Ok(KeptIdentityTags::apply(&GatedTagCommitter::new(passes), path, identity).map_err(|e| e.to_string()))
}

/// The file's last write time in 100 ns ticks since 0001-01-01, or the ticks of 1601-01-01 for a
/// missing file.
fn last_write_ticks(path: &str) -> i64 {
    const MISSING: i64 = 504_911_232_000_000_000;
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .map(|modified| dotnet_ticks(DateTime::<Utc>::from(modified)))
        .unwrap_or(MISSING)
}

/// One Navidrome scan a little after a run of changes, rather than one per change. A normal
/// scan, never a full one: over the cloud mount a full scan reads every file again (over fifteen
/// minutes for 2,500 songs), and a normal one finds a changed or missing file by its folder.
pub struct LibraryRescan {
    library: Option<Arc<dyn ILocalLibraryService>>,
    delay: Mutex<Duration>,
    pending: Arc<AtomicBool>,
    // While held (a run of fixes from the dashboard), a change only marks a scan as wanted; the
    // last release asks for that one scan.
    holds: AtomicI32,
    held_asks: AtomicI32,
    /// Counted for tests.
    asked: AtomicUsize,
    /// Counted for tests: scans actually asked for, held asks folded into one.
    scheduled: AtomicUsize,
}

impl LibraryRescan {
    /// Over the library service that asks Navidrome to scan; None asks nobody (the tests').
    pub fn new(library: Option<Arc<dyn ILocalLibraryService>>) -> Self {
        LibraryRescan {
            library,
            delay: Mutex::new(Duration::from_secs(8)),
            pending: Arc::new(AtomicBool::new(false)),
            holds: AtomicI32::new(0),
            held_asks: AtomicI32::new(0),
            asked: AtomicUsize::new(0),
            scheduled: AtomicUsize::new(0),
        }
    }

    /// How long a change waits before its scan (eight seconds; the tests shorten it).
    pub fn set_delay(&self, delay: Duration) {
        *self.delay.lock() = delay;
    }

    /// How many changes asked for a scan.
    pub fn asked(&self) -> usize {
        self.asked.load(Ordering::SeqCst)
    }

    /// How many scans were scheduled, held asks folded into one.
    pub fn scheduled(&self) -> usize {
        self.scheduled.load(Ordering::SeqCst)
    }

    /// Holds scans back until the returned handle is dropped, then asks for one if any change
    /// came in meanwhile: a run of a hundred fixes is one scan at its end.
    pub fn hold(self: &Arc<Self>) -> RescanHold {
        self.holds.fetch_add(1, Ordering::SeqCst);
        RescanHold {
            rescan: Arc::clone(self),
            done: AtomicBool::new(false),
        }
    }

    pub fn soon(&self) {
        self.asked.fetch_add(1, Ordering::SeqCst);
        if self.holds.load(Ordering::SeqCst) > 0 {
            self.held_asks.store(1, Ordering::SeqCst);
            // The hold may have ended in between; then nobody else will ask.
            if self.holds.load(Ordering::SeqCst) > 0 || self.held_asks.swap(0, Ordering::SeqCst) == 0 {
                return;
            }
        }
        self.schedule();
    }

    fn schedule(&self) {
        self.scheduled.fetch_add(1, Ordering::SeqCst);
        let Some(library) = self.library.clone() else {
            return;
        };
        if self.pending.swap(true, Ordering::SeqCst) {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            self.pending.store(false, Ordering::SeqCst);
            return;
        };
        let delay = *self.delay.lock();
        let pending = Arc::clone(&self.pending);
        runtime.spawn(async move {
            tokio::time::sleep(delay).await;
            pending.store(false, Ordering::SeqCst);
            if !library.trigger_library_scan(true).await {
                debug!("Scan after a library change failed");
            }
        });
    }
}

/// [`LibraryRescan::hold`]'s handle: dropping it lets the held scan go.
pub struct RescanHold {
    rescan: Arc<LibraryRescan>,
    done: AtomicBool,
}

impl Drop for RescanHold {
    fn drop(&mut self) {
        if self.done.swap(true, Ordering::SeqCst) {
            return;
        }
        let rescan = &self.rescan;
        if rescan.holds.fetch_sub(1, Ordering::SeqCst) == 1 && rescan.held_asks.swap(0, Ordering::SeqCst) == 1
        {
            rescan.schedule();
        }
    }
}

/// A song in the server's trash, as `restore` finds it: by the library actions history's entry,
/// or by the trash's own note once the history no longer keeps the entry.
enum Trashed {
    Row(LibraryActionEntry),
    Note(TrashedNote),
}

impl Trashed {
    /// Where the song's file is in the trash.
    fn trash_path(&self) -> String {
        match self {
            Trashed::Row(entry) => entry.quarantine_path.clone().unwrap_or_default(),
            Trashed::Note(note) => note.trash_path.clone(),
        }
    }

    /// Where the song's file was in the library.
    fn original_path(&self) -> &str {
        match self {
            Trashed::Row(entry) => entry.source_path.as_deref().unwrap_or(""),
            Trashed::Note(note) => &note.original_path,
        }
    }
}

/// The library action a trash note names, by its name.
fn action_named(name: &str) -> Option<LibraryAction> {
    LibraryAction::ALL
        .into_iter()
        .find(|action| action_name(*action) == name)
}

/// A Better quality, Wrong song or Wrong version: an action that put another file in the song's
/// place.
fn is_replacement_action(action: LibraryAction) -> bool {
    matches!(
        action,
        LibraryAction::BetterQuality | LibraryAction::WrongSong | LibraryAction::WrongVersion
    )
}

/// When the sweep takes a file trashed at `at`: it goes by the day folder, so at the start of that
/// day plus the days kept. None while the trash is kept for good.
fn gone_at(at: DateTime<Utc>, days: i32) -> Option<DateTime<Utc>> {
    (days > 0).then(|| {
        at.date_naive()
            .and_hms_opt(0, 0, 0)
            .expect("midnight exists")
            .and_utc()
            + TimeDelta::days(i64::from(days) + 1)
    })
}

/// A Better quality replacement that went in, whose current file is still where it went: what
/// Put back swaps.
/// A Better quality, Wrong song or Wrong version that put another file in the song's place,
/// which is still there.
fn is_replacement(entry: &LibraryActionEntry) -> bool {
    matches!(
        entry.action,
        LibraryAction::BetterQuality | LibraryAction::WrongSong | LibraryAction::WrongVersion
    ) && entry.revealed_path.as_deref().is_some_and(file_exists)
}

#[cfg(test)]
#[path = "library_edit_restore_tests.rs"]
mod restore_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suggested_keeps_only_what_the_lookup_found_in_the_apps_names() {
        let found = suggested(&Song {
            title: "Teardrop".into(),
            artist: "Massive Attack".into(),
            album: "Mezzanine".into(),
            album_artist: Some("Massive Attack".into()),
            year: Some(1998),
            genre: Some("Trip Hop".into()),
            track: Some(3),
            disc_number: Some(1),
            isrc: Some("gb-aaa-98-00003".into()),
            ..Song::default()
        });
        assert_eq!(found.get("year"), Some(&Some("1998".to_string())));
        assert_eq!(found.get("track"), Some(&Some("3".to_string())));
        assert_eq!(found.get("isrc"), Some(&Some("GBAAA9800003".to_string())));
        assert_eq!(found.get("genre"), Some(&Some("Trip Hop".to_string())));

        let thin = suggested(&Song {
            title: "Teardrop".into(),
            artist: "Massive Attack".into(),
            ..Song::default()
        });
        let mut keys: Vec<&str> = thin.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["artist", "title"]);
    }

    #[test]
    fn field_words_read_as_a_sentence() {
        assert_eq!(field_words([].into_iter()), "tags");
        assert_eq!(field_words(["genre"].into_iter()), "genre");
        assert_eq!(
            field_words(["GENRE", "track"].into_iter()),
            "genre and track number"
        );
        assert_eq!(
            field_words(["albumartist", "disc", "isrc", "disc"].into_iter()),
            "album artist, disc number and ISRC"
        );
    }

    #[tokio::test]
    async fn a_hold_folds_every_change_into_one_scan_at_its_end() {
        let rescan = Arc::new(LibraryRescan::new(None));
        {
            let _hold = rescan.hold();
            let _inner = rescan.hold();
            rescan.soon();
            rescan.soon();
            assert_eq!(rescan.scheduled(), 0);
        }
        assert_eq!((rescan.asked(), rescan.scheduled()), (2, 1));

        // Nothing changed while held: nothing to scan.
        drop(rescan.hold());
        assert_eq!(rescan.scheduled(), 1);
        rescan.soon();
        assert_eq!(rescan.scheduled(), 2);
    }

    fn snapshot_over_one_song() -> Arc<LibrarySnapshot> {
        Arc::new(LibrarySnapshot::with(
            Arc::new(|start, _| {
                let page = if start == 0 {
                    vec![LibrarySongRow {
                        id: "a".into(),
                        title: "Song".into(),
                        ..Default::default()
                    }]
                } else {
                    Vec::new()
                };
                let count = page.len();
                Box::pin(async move { Some((page, count)) })
            }),
            octo_core::common::Clock::system(),
        ))
    }

    #[tokio::test(start_paused = true)]
    async fn a_run_of_changes_marks_the_copy_old_at_once_and_again_when_the_minute_ends() {
        let snapshot = snapshot_over_one_song();
        snapshot.current().await.expect("a read");
        let marks = StaleMarks::new(Arc::clone(&snapshot), Duration::from_secs(60));

        marks.mark();
        assert!(snapshot.is_stale(), "the first change marks at once");
        snapshot.refresh().await.expect("a read");
        assert!(!snapshot.is_stale());

        marks.mark();
        marks.mark();
        assert!(!snapshot.is_stale(), "changes inside the minute wait for its end");
        // The paused clock jumps to each timer in turn while the test sleeps, so the waiting mark
        // has run by the time a sleep past the minute ends, and not before.
        tokio::time::sleep(Duration::from_secs(59)).await;
        assert!(!snapshot.is_stale(), "not before the minute ends");
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(
            snapshot.is_stale(),
            "the two changes marked it once, when the minute ended"
        );

        snapshot.refresh().await.expect("a read");
        assert!(!snapshot.is_stale());
        // A change after a quiet minute marks at once again.
        tokio::time::advance(Duration::from_secs(61)).await;
        marks.mark();
        assert!(snapshot.is_stale());
    }

    #[test]
    fn with_no_runtime_to_wait_on_a_change_marks_at_once() {
        let snapshot = snapshot_over_one_song();
        let marks = StaleMarks::new(Arc::clone(&snapshot), Duration::from_secs(60));
        marks.mark();
        marks.mark();
        assert!(snapshot.is_stale());
    }
}
