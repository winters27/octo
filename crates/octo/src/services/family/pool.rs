//! The family pool: one real file for every song a member downloaded, under
//! `<members>/.pool/<layout>`, and a relative link to it in the library of each member who has
//! it (`<members>/<user>/<layout>`). No Navidrome library points at the pool, so nobody browses
//! it; each member sees the song through their own library only.
//!
//! `family-pool.json` ([`FamilyPoolStore`]) is the record of who links what. When the last
//! member lets a file go it goes to Octo's trash (the library actions trash under the members
//! folder, kept for the same number of days). A better copy of a song replaces the old one for
//! everyone who had it, and a song the shared library wants moves there, leaving no links
//! behind. Stars and family playlist entries follow a song whose id changes with its file.
//!
//! Where links do not work (an rclone mount without `--vfs-links`, some network disks), each
//! member gets a real copy instead and [`FamilyPool::link_status`] says so in plain words.
//! What Octo learns about links (Navidrome showed one, or showed a copy where it never showed
//! the link) is kept in `family-pool.json`, so a restart does not forget it.
//!
//! Every change to the pool (a link, an unlink, a better copy, a move into the shared library,
//! a member let go, a sweep) claims the pool files it works on for its whole run, so two
//! changes to one file never overlap, while changes to different files go on side by side. The
//! pool's lock is held only while a change reads and writes the record and decides what to do,
//! never across a copy, a move or a call to Navidrome (its guard cannot cross an `.await` in a
//! change that builds), and every file operation runs on a blocking thread. Each change runs
//! as a task of its own, so it goes to its end even when whoever asked for it stops waiting:
//! its claims are let go of only once its last file operation is over, and a panic lets go of
//! them too.
//!
//! Octo writes a marker file ([`POOL_MARKER`]) with a random token in the pool folder when
//! Family is turned on, and keeps the token in `family-pool.json`. A pool folder whose marker
//! does not carry that token is taken for an empty mount point where the members disk should be:
//! no record is forgotten and no member download is placed there until it is back.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::io;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use octo_core::common::dotnet::eq_ignore_case;
use octo_core::common::path_helper::{PATH_BUDGET, POOL_BUDGET};
use octo_core::common::{
    AlbumHook, Clock, Layout, LayoutKind, LayoutValues, PathHelper, RenderedName, SettleHooks, SongIdentity,
};
use octo_core::family::facts::FactKind;
use octo_core::family::failure::{FailureKind, GateTarget};
use octo_core::i18n::words::Words;
use octo_core::models::domain::Song;
use octo_core::settings::{FolderStructure, LibraryAction, SettingsStore};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use super::family_playlist_store::FamilyPlaylistStore;
use super::family_pool_store::{FamilyPoolStore, MISSED_KEPT, PoolFile};
use super::family_service::valid_username;
use super::family_store::{FamilyStore, Member};
use super::library_index::{IndexedSong, LibraryIndex};
use super::member_credentials::MemberCredentials;
use crate::services::common::acquisition_tracker::key_of;
use crate::services::common::album_identity::{self, AlbumIdentity, LayoutTags, Shown};
use crate::services::gate::library_read::with_file_lock;
use octo_gate_ticket::{GatedOwnedMutexGuard, GatedOwnedRwLockReadGuard};
use tokio_util::sync::CancellationToken;

use crate::services::common::MusicFolder;
use crate::services::common::base_download_service::{
    Filed, choose_loose, copy_under_way_with_pass, file_values, mapping_at, recover_replacements,
    values_from_tags,
};
use crate::services::common::folder_token::{
    MarkerRead, ProofTimes, look_within, marker_text, new_token, place_marker_now, read_marker_file_now,
    remove_unplaced_markers_now, token_in,
};
use crate::services::gate::check::{
    CheckVerdict, GateCancel, PlacementGate, PoolChecker, TargetSet, WaitAnswer,
};
use crate::services::gate::gated_fs::{
    self, CommittedPass, EntryKind, GatedFsError, HandleTracker, PassSet, RootDir, RootFileError, Target,
};
use crate::services::gate::locks::{Claims, GateParts, LockOnly, Locks, LocksRef, Unlocked};
use crate::services::gate::outer_loop::{Exit, LoopOutcome};
use crate::services::gate::spawner::child;
use crate::services::library::library_write_gate::LibraryWriteGate as MusicFolderGate;
use crate::services::library::tidy::layout_pass::{LayoutMapping, kept_values};
use crate::services::library::{LibraryActionQuarantine, PathSource, ResolvedSongFile};
use crate::services::local::ILocalLibraryService;
use crate::services::own_library::service::KnownReplacements;
use crate::services::soulseek::soulseek_download_service::INCOMING_FOLDER_NAME;

/// The pool's folder under the members folder. The dot keeps it out of every member's
/// library and out of Navidrome's scans.
pub const POOL_FOLDER: &str = ".pool";

/// Where a removed member's files are kept aside, under the members folder. The dot keeps it
/// out of every library.
pub const KEPT_FOLDER: &str = ".kept";

/// The file Octo writes in the pool folder when Family is turned on. A pool folder whose marker
/// does not carry the token Octo keeps for it is not swept and takes no new member downloads.
pub const POOL_MARKER: &str = ".octo-pool";

/// The marker file's first line, for anyone who finds it; its token line follows.
const POOL_MARKER_HEAD: &str = "Octo keeps the family's downloads in this folder. Leave this file here; without it Octo takes the folder for a disk that is not mounted.";

/// What a member reads when their download cannot be placed because the pool folder lacks its
/// marker file.
pub const POOL_NOT_READY: &str = "The family library's disk is not ready. Try again later.";

/// Sweeps for pool files deleted by hand run at most this often, and a file goes only when it
/// has been missing at least this long, both measured by a [`SteadyClock`].
pub const SWEEP_SPACING: Duration = Duration::from_secs(10 * 60);

/// Time as it really passes for the pool, from when the pool was made. It only goes forward,
/// whatever the wall clock is set to, so a clock set by hand or by a time server never makes
/// sweeps run closer together or a file look missing for longer than it was.
#[derive(Clone)]
pub struct SteadyClock(Arc<dyn Fn() -> Duration + Send + Sync>);

impl SteadyClock {
    /// The system's steady clock.
    pub fn system() -> Self {
        let start = std::time::Instant::now();
        SteadyClock(Arc::new(move || start.elapsed()))
    }

    /// A clock that reads the given function, for tests that move time along. It must never
    /// go back.
    pub fn new(elapsed: impl Fn() -> Duration + Send + Sync + 'static) -> Self {
        SteadyClock(Arc::new(elapsed))
    }

    /// How long since the clock started.
    pub fn elapsed(&self) -> Duration {
        (self.0)()
    }
}

/// A pool file a sweep found missing: when, by the steady clock and by the wall clock.
#[derive(Debug, Clone, Copy)]
struct Miss {
    since: Duration,
    at: DateTime<Utc>,
}

/// What becomes of the files only a removed member had.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilesChoice {
    /// Kept aside for the owner, under `<members>/.kept/<user>/`.
    Keep,
    /// Moved into the shared library.
    Promote,
    /// Sent to Octo's trash.
    Delete,
}

impl FilesChoice {
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "keep" => Some(FilesChoice::Keep),
            "promote" => Some(FilesChoice::Promote),
            "delete" => Some(FilesChoice::Delete),
            _ => None,
        }
    }
}

/// What became of a removed member's pool files.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Released {
    pub kept: usize,
    pub promoted: usize,
    pub trashed: usize,
    /// Files another member still has, left where they are.
    pub shared: usize,
}

/// What the Family page says when the members folder cannot link files.
pub const COPY_MODE_MESSAGE: &str =
    "This disk cannot link files, so a song two members want takes space twice.";

/// How to make links work again, for the same page.
pub const COPY_MODE_FIX: &str = "Start the rclone mount of the members folder with --vfs-links, or keep the members folder on a local disk.";

/// Cover files a member's album folder gets beside its songs.
const COVER_FILES: [&str; 6] = [
    "cover.jpg",
    "cover.png",
    "folder.jpg",
    "folder.png",
    "front.jpg",
    "front.png",
];

/// How a member's library gets a pool song.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LinkMode {
    /// A relative link to the one pool file.
    Symlink,
    /// A real copy of the file (the disk cannot link).
    Copy,
}

/// The pool's link mode as the Family page shows it (`links`, `message`, `fix`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkStatus {
    pub links: LinkMode,
    /// What the owner reads when links do not work; None when they do.
    pub message: Option<String>,
    /// How to make them work; None when they do.
    pub fix: Option<String>,
}

impl LinkStatus {
    pub fn of(mode: LinkMode) -> Self {
        match mode {
            LinkMode::Symlink => LinkStatus {
                links: mode,
                message: None,
                fix: None,
            },
            LinkMode::Copy => LinkStatus {
                links: mode,
                message: Some(COPY_MODE_MESSAGE.to_string()),
                fix: Some(COPY_MODE_FIX.to_string()),
            },
        }
    }
}

/// Why a pool change could not be made.
#[derive(Debug, thiserror::Error)]
pub enum PoolError {
    #[error("{0} is not a family member")]
    NotMember(String),
    #[error("{0} is not a file in the family pool")]
    NotInPool(String),
    #[error("storage root {target} is not ready: {line}")]
    GateClosed { target: Target, line: String },
    #[error("pool operation was canceled")]
    GateCancelled,
    #[error("{0}")]
    Io(#[from] io::Error),
}

/// Outcome of a gate-aware pool operation run on a caller's `&mut Unlocked`.
#[derive(Debug)]
pub enum PoolMoveOutcome<T> {
    /// The operation finished and returned `T`.
    Done(T),
    /// A required storage root failed its gate check; the caller can park on `WaitAnswer`.
    GateClosed(WaitAnswer),
    /// Shutdown or run cancellation ended the loop.
    GateCancelled,
    /// The requester withdrew or took the operation back.
    TakenBack,
}

/// Summary error returned from a multi-member link pass when one or more member links failed.
///
/// Returning this once through `Exit::Judge` at the end of the member loop lets the outer loop
/// run one fresh gate check holding nothing: if the pool root closed, the caller gets `GateClosed`
/// with only the failed members still unlinked; if the pool root is healthy, the failure is logged
/// once without re-running.
#[derive(Debug, Clone)]
pub struct SettleLinkErrors {
    pub failed_members: Vec<String>,
    pub summary: String,
}

impl std::fmt::Display for SettleLinkErrors {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.summary)
    }
}

impl std::error::Error for SettleLinkErrors {}

/// What became of a pool file [`FamilyPool::relayout_held`] was asked to move.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelayoutOutcome {
    /// The file, its lyrics files, its record and every member's link are at the new place.
    Moved,
    /// Nothing moved, for the reason these words give (the tidy's row shows them).
    Held(String),
}

/// What the claim two changes copying one shared file into the pool take turns on starts with,
/// before the shared file's path. No pool path starts with it.
const COPY_OF: &str = "copy of:";

fn is_lost_disk(err: &GatedFsError) -> bool {
    err.as_root_file().is_some_and(RootFileError::is_lost_disk)
}

fn is_not_empty(err: &GatedFsError) -> bool {
    match err {
        GatedFsError::RootFile(e) => e.is_not_empty(),
        GatedFsError::UnrootedIo { source, .. } => source.kind() == io::ErrorKind::DirectoryNotEmpty,
        _ => false,
    }
}

/// Converts an `anyhow::Error` from a mapping helper into the matching gate [`Exit`], preserving
/// `Stale` and `NeedsGate` so the outer loop retries with widened targets.
fn exit_from_anyhow(err: anyhow::Error) -> Exit {
    if let Some(fs_err) = err.downcast_ref::<GatedFsError>() {
        match fs_err {
            GatedFsError::Stale(target) => return Exit::Stale(*target),
            GatedFsError::NeedsGate(target) => return Exit::NeedsGate(*target),
            _ => {}
        }
    }
    Exit::Judge(err)
}

/// Converts a judged `anyhow::Error` back into a [`PoolError::Io`].
fn io_from_judged(err: anyhow::Error) -> PoolError {
    match err.downcast::<io::Error>() {
        Ok(io_err) => PoolError::Io(io_err),
        Err(other) => PoolError::Io(io::Error::other(other.to_string())),
    }
}

/// Converts a [`LoopOutcome<Result<T, PoolError>>`] into a [`PoolMoveOutcome<Result<T, PoolError>>`].
fn outcome_of_result<T>(outcome: LoopOutcome<Result<T, PoolError>>) -> PoolMoveOutcome<Result<T, PoolError>> {
    match outcome {
        LoopOutcome::Done(value) => PoolMoveOutcome::Done(value),
        LoopOutcome::JudgedError(err) => PoolMoveOutcome::Done(Err(io_from_judged(err))),
        LoopOutcome::GateClosed(wait) => PoolMoveOutcome::GateClosed(wait),
        LoopOutcome::GateCancelled => PoolMoveOutcome::GateCancelled,
        LoopOutcome::TakenBack => PoolMoveOutcome::TakenBack,
    }
}

/// Collapses a [`PoolMoveOutcome<Result<T, PoolError>>`] into a plain `Result<T, PoolError>` for
/// legacy callers that do not park on a `WaitAnswer`.
fn flatten_pool_result<T>(outcome: PoolMoveOutcome<Result<T, PoolError>>) -> Result<T, PoolError> {
    match outcome {
        PoolMoveOutcome::Done(result) => result,
        PoolMoveOutcome::GateClosed(wait) => Err(PoolError::GateClosed {
            target: wait.target,
            line: wait.line,
        }),
        PoolMoveOutcome::GateCancelled | PoolMoveOutcome::TakenBack => Err(PoolError::GateCancelled),
    }
}

/// Why the pool folder's marker file was not written.
#[derive(Debug, thiserror::Error)]
pub enum NotMarked {
    /// Octo recorded pool files and none of them is in the pool folder: the members disk may
    /// not be mounted, and the folder may be its empty mount point.
    #[error(
        "none of the {recorded} family downloads Octo recorded is in the pool folder, so the members disk may not be mounted"
    )]
    DiskMissing { recorded: usize },
    /// The pool was marked before, its marker is not there, and nothing recorded shows the folder
    /// is the pool: only turning Family on again marks it.
    #[error("the pool folder has no Octo marker yet")]
    NoMarker,
    /// The pool folder, its marker or the members folder could not be read, or did not answer in
    /// time.
    #[error("the pool folder could not be read; its disk may not be mounted or may not be answering")]
    Unreadable,
    /// Writing it failed.
    #[error("{0}")]
    Io(io::Error),
}

impl PoolError {
    /// What a member reads about it, as the kind a request keeps: plain words, never a path
    /// inside the server.
    pub fn for_member(&self) -> FailureKind {
        match self {
            PoolError::NotMember(_) => FailureKind::NotMember,
            PoolError::NotInPool(_) => FailureKind::NotInPool,
            PoolError::GateClosed { target, .. } => FailureKind::GateClosed {
                target: gate_target(*target),
            },
            PoolError::GateCancelled => FailureKind::GateCancelled,
            PoolError::Io(_) => FailureKind::PoolIo,
        }
    }
}

/// The folder a closed gate names, as a request's failure names it.
pub fn gate_target(target: Target) -> GateTarget {
    match target {
        Target::MusicRoot => GateTarget::Music,
        Target::Pool => GateTarget::Pool,
    }
}

/// What a person reads when a closed gate keeps something from happening.
pub fn gate_closed_words(target: Target) -> Words {
    FailureKind::GateClosed {
        target: gate_target(target),
    }
    .words()
}

/// How many songs had a link a finished scan did not show, and a copy in its place that
/// Navidrome then showed, with no link ever shown, before Octo probes the members folder again
/// to decide whether every member gets copies.
pub const UNSHOWN_LINKS_FOR_COPIES: u32 = 2;

/// How patiently a moved or new file is waited for in the library index.
#[derive(Debug, Clone, Copy)]
pub struct PoolTiming {
    /// Ask again this often (and read the index again when it is older than this).
    pub poll: Duration,
    /// Give up after this long.
    pub max_wait: Duration,
}

impl Default for PoolTiming {
    fn default() -> Self {
        PoolTiming {
            poll: Duration::from_secs(15),
            max_wait: Duration::from_secs(10 * 60),
        }
    }
}

/// Stars as a member sees them, for a song whose id changes when its file moves.
#[async_trait]
pub trait MemberStars: Send + Sync {
    /// Whether `user` has starred library song `song_id`.
    async fn is_starred(&self, user: &str, song_id: &str) -> bool;
    /// Stars library song `song_id` as `user`. True when Navidrome said ok.
    async fn star(&self, user: &str, song_id: &str) -> bool;
    /// Whether `user` has starred the album library song `song_id` is on, when a move to another
    /// library would leave that star behind. Octo's own library carries it itself.
    async fn album_starred(&self, _user: &str, _song_id: &str) -> bool {
        false
    }
    /// Stars the album library song `song_id` is on as `user`; one already starred keeps its day.
    async fn star_album_of(&self, _user: &str, _song_id: &str) -> bool {
        true
    }
}

/// [`MemberStars`] through Navidrome, signed in as the member with a sign-in made at the
/// moment of use from their current hidden password.
pub struct NavidromeMemberStars {
    settings: Arc<SettingsStore>,
    http: reqwest::Client,
    credentials: Arc<MemberCredentials>,
}

impl NavidromeMemberStars {
    pub fn new(
        settings: Arc<SettingsStore>,
        http: reqwest::Client,
        credentials: Arc<MemberCredentials>,
    ) -> Self {
        NavidromeMemberStars {
            settings,
            http,
            credentials,
        }
    }

    /// The album a song is on, and whether `user` has starred it.
    async fn album_of(&self, user: &str, song_id: &str) -> Option<(String, bool)> {
        let song = self.call(user, "getSong", ("id", song_id)).await?;
        let album_id = song.pointer("/song/albumId")?.as_str()?;
        let album = self.call(user, "getAlbum", ("id", album_id)).await?;
        Some((album_id.to_string(), album.pointer("/album/starred").is_some()))
    }

    async fn call(&self, user: &str, endpoint: &str, about: (&str, &str)) -> Option<serde_json::Value> {
        let base = self.settings.current().subsonic.url.clone().unwrap_or_default();
        if base.trim().is_empty() {
            return None;
        }
        let credential = self.credentials.fresh(user)?;
        let parameters = credential.parameters(&[("f", "json"), about]);
        let url = format!("{}/rest/{endpoint}", base.trim_end_matches('/'));
        let response = self.http.get(&url).query(&parameters).send().await.ok()?;
        let body: serde_json::Value = response.json().await.ok()?;
        let envelope = body.get("subsonic-response")?.clone();
        (envelope.get("status").and_then(|s| s.as_str()) == Some("ok")).then_some(envelope)
    }
}

#[async_trait]
impl MemberStars for NavidromeMemberStars {
    async fn is_starred(&self, user: &str, song_id: &str) -> bool {
        self.call(user, "getSong", ("id", song_id))
            .await
            .is_some_and(|envelope| envelope.pointer("/song/starred").is_some())
    }

    async fn star(&self, user: &str, song_id: &str) -> bool {
        self.call(user, "star", ("id", song_id)).await.is_some()
    }

    async fn album_starred(&self, user: &str, song_id: &str) -> bool {
        self.album_of(user, song_id)
            .await
            .is_some_and(|(_, starred)| starred)
    }

    async fn star_album_of(&self, user: &str, song_id: &str) -> bool {
        match self.album_of(user, song_id).await {
            Some((_, true)) => true,
            Some((album_id, false)) => self.call(user, "star", ("albumId", &album_id)).await.is_some(),
            None => false,
        }
    }
}

/// What the download service asks of the family pool while it places a file. With Family off
/// [`FamilyPlacement::pool_root`] is None and the download goes exactly as it always has.
#[async_trait]
pub trait FamilyPlacement: Send + Sync {
    /// Where member downloads are placed (the pool folder); None while Family is off.
    fn pool_root(&self) -> Option<String>;
    /// Whether a member's download may be placed in the pool now: the pool folder's marker file
    /// ([`POOL_MARKER`]) carries the token Octo keeps for it, after the marker rules took a disk
    /// that came late. Always true while Family is off.
    async fn placement_ready(&self) -> bool;
    /// Whether a path is a file in the pool.
    fn is_pool_path(&self, path: &str) -> bool;
    /// A file in the pool holding this song: by its outside id, then its ISRC, then its artist
    /// and title.
    async fn find_song(&self, provider: &str, external_id: &str, song: &Song) -> Option<PoolFile>;
    /// Whether a pool file is a FLAC the spectrum check found was made from lossy audio.
    fn made_from_lossy(&self, path: &str) -> bool;
    /// The path the first member's link has, for a file about to be linked.
    fn link_path_for(&self, pool_path: &str, user: &str) -> Option<String>;
    /// The owner's copy of a song recorded at `path`: a file in the pool (with Family on or
    /// off) moves into the shared library, still one file, and the answer is where it is now;
    /// any other file is the answer as it is. None when a pool file could not be moved, so the
    /// owner's copy is fetched as usual: the pool is never the owner's copy.
    async fn for_owner(&self, path: &str) -> Option<String>;
    /// Records a file just placed in the pool and links it for `members`. A copy of the same
    /// song already in the pool that this one betters is replaced for everyone, unless the file
    /// is `personal` (judged by its own people's checks): then it replaces that copy only for
    /// those of `members` who have it, and everyone else keeps theirs. Answers the first
    /// member's link.
    async fn placed(
        &self,
        path: &str,
        song: &Song,
        provider: &str,
        external_id: &str,
        members: &[String],
        personal: bool,
    ) -> Option<String>;
    /// Links a finished download for every member who asked, and moves it into the shared
    /// library when someone wants it there. A download that is in a shared library already
    /// stays there, and each member who asked but cannot see that library gets a pool copy of
    /// it (recorded as a copy of `outside_key`). Answers where the file now is.
    async fn settle(
        &self,
        path: &str,
        members: &[String],
        wants_shared: bool,
        outside_key: Option<&str>,
    ) -> String;

    /// [`Self::for_owner`] running inside an existing outer-loop part with `locks` and `passes`.
    async fn for_owner_with_pass(
        &self,
        _locks: LocksRef<'_>,
        _passes: &PassSet,
        path: &str,
    ) -> Result<Option<String>, Exit> {
        Ok(self.for_owner(path).await)
    }

    /// [`Self::placed`] running inside an existing outer-loop part with `locks` and `passes`.
    #[allow(clippy::too_many_arguments)]
    async fn placed_with_pass(
        &self,
        _locks: LocksRef<'_>,
        _passes: &PassSet,
        path: &str,
        song: &Song,
        provider: &str,
        external_id: &str,
        members: &[String],
        personal: bool,
    ) -> Result<Option<String>, Exit> {
        Ok(self
            .placed(path, song, provider, external_id, members, personal)
            .await)
    }

    /// [`Self::settle`] running its own outer loop on the caller's `&mut Unlocked`.
    async fn settle_unlocked(
        &self,
        _unlocked: &mut Unlocked,
        _cancel: &GateCancel,
        path: &str,
        members: &[String],
        wants_shared: bool,
        outside_key: Option<&str>,
    ) -> PoolMoveOutcome<String> {
        PoolMoveOutcome::Done(self.settle(path, members, wants_shared, outside_key).await)
    }

    async fn trigger_library_scan_of(&self, _library_id: i64) {}

    fn is_member_root_path(&self, _path: &str) -> bool {
        false
    }
}

/// What favoriting a download on arrival asks of the family pool: a member who cannot see the
/// library a download landed in has their own copy, and the favorite goes on that copy.
#[async_trait]
pub trait MemberCopies: Send + Sync {
    /// The link to `who`'s own copy of the song with outside id `key` that landed as library
    /// song `library_id`, when `who` is a member and that library song is not theirs to see:
    /// in another member's library, or in a shared library they cannot see. None for everyone
    /// else, whose favorite goes on `library_id` itself.
    async fn own_copy_of(&self, who: &str, key: &str, library_id: &str) -> Option<String>;
    /// Whether the pool already holds a copy of that song for `who`: a record of one with their
    /// ref, never the place a copy would go. False when no copy was made or is recorded.
    async fn has_own_copy(&self, who: &str, key: &str, library_id: &str) -> bool {
        self.own_copy_of(who, key, library_id).await.is_some()
    }
    /// The library song id of `who`'s copy at `link`, once the library index finds it in their
    /// own library. None when it never shows.
    async fn own_song_at(&self, who: &str, link: &str) -> Option<String>;
    /// Whether `who` sees the library song `library_id`: the owner sees every library but a
    /// member's own, and a member sees their own and the shared libraries they are given. A song
    /// whose library is not known is seen.
    async fn sees(&self, who: &str, library_id: &str) -> bool {
        let _ = (who, library_id);
        true
    }
}

/// A member's star or playlist entry to carry over to the song's new id once the index finds
/// it.
#[derive(Debug, Clone)]
struct Remap {
    user: String,
    old_id: Option<String>,
    starred: bool,
    album_starred: bool,
    new_path: String,
    scope: String,
}

/// How many moves into the shared library the pool keeps for settles still to come; the oldest
/// goes first.
const MOVES_KEPT: usize = 256;

/// A pool file a move into the shared library took for the owner: where it was, the song's
/// outside ids, and where it is now.
#[derive(Debug, Clone)]
struct Moved {
    from: String,
    outside_ids: Vec<String>,
    to: String,
}

/// A member's star on a song, read before its file moves.
struct StarBefore {
    user: String,
    old_id: Option<String>,
    starred: bool,
    album_starred: bool,
}

/// What a finished Navidrome scan showed of a file in a member's library.
#[derive(Debug, Clone)]
pub enum ScanCheck {
    /// The index finds it.
    Shown(IndexedSong),
    /// Navidrome says its scan is finished, and the index read after that still does not find it.
    Missed,
    /// Navidrome is still scanning, or cannot say.
    Unsure,
}

/// The lock a change holds while it reads and writes the pool's records. Its guard
/// ([`RecordsHeld`]) may not move to another thread, so an `async` change that held it across
/// an `.await` would make a future that may not either; every change runs as a task of its own
/// ([`FamilyPool::whole`]), which needs a future that may, so such a change does not build.
#[derive(Default)]
struct RecordsLock(Mutex<()>);

/// A change's hold on the pool's records, let go of when dropped.
struct RecordsHeld<'a> {
    _held: parking_lot::MutexGuard<'a, ()>,
    /// Makes the hold one that may not move to another thread, whatever the mutex allows.
    _here: PhantomData<*const ()>,
}

impl RecordsLock {
    fn lock(&self) -> RecordsHeld<'_> {
        RecordsHeld {
            _held: self.0.lock(),
            _here: PhantomData,
        }
    }
}

/// A change's hold while it makes names ([`FamilyPool::naming`]): acquired in order write share,
/// placement mutex, naming mutex, and released in reverse order on drop.
struct Naming<'l> {
    _naming: GatedOwnedMutexGuard<'l, ()>,
    _placing: GatedOwnedMutexGuard<'l, ()>,
    _share: GatedOwnedRwLockReadGuard<'l, ()>,
}

/// The members folder and the pool folder as one change reads them, for the file work it does
/// on a blocking thread, and the music folder's staging folder, which keeps a record of each copy
/// while it is under way.
#[derive(Debug, Clone)]
struct Places {
    members: String,
    pool: String,
    staging: PathBuf,
}

impl Places {
    /// A pool file's path inside the pool.
    fn relative(&self, path: &str) -> Option<String> {
        relative_under(&self.pool, path)
    }

    /// A member's own folder.
    fn member_root(&self, name: &str) -> String {
        format!("{}/{}", self.members, folder_of(name))
    }

    /// Where `name`'s library has the pool file at `relative`.
    fn under(&self, name: &str, relative: &str) -> String {
        format!("{}/{}/{relative}", self.members, folder_of(name))
    }
}

/// The folder a member's library lives in. Adding a member makes it from the lower-case
/// username, while a member who joined with an existing Navidrome account keeps that account's
/// spelling ("Jamie"). Every path to a member's folder goes through here. A name with no capital
/// letter, which is every member Octo created itself, is borrowed as it is.
fn folder_of(name: &str) -> Cow<'_, str> {
    let name = name.trim();
    if name.bytes().any(|b| b.is_ascii_uppercase()) {
        Cow::Owned(name.to_ascii_lowercase())
    } else {
        Cow::Borrowed(name)
    }
}

/// Whether `name`'s folder is one plain folder name (see [`valid_username`]).
fn has_valid_folder(name: &str) -> bool {
    valid_username(&folder_of(name))
}

/// One-shot test pause inside `detach_for_edit`'s disk work for one pool file.
#[cfg(test)]
struct DetachPause {
    pool_path: String,
    reached: std::sync::mpsc::SyncSender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
impl DetachPause {
    fn arm(
        slot: &Mutex<Option<DetachPause>>,
        pool_path: &str,
    ) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::SyncSender<()>) {
        let (reached_tx, reached_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        *slot.lock() = Some(DetachPause {
            pool_path: pool_path.to_string(),
            reached: reached_tx,
            release: release_rx,
        });
        (reached_rx, release_tx)
    }

    fn take(slot: &Mutex<Option<DetachPause>>, pool_path: &str) -> Option<DetachPause> {
        let mut slot = slot.lock();
        if slot.as_ref().is_some_and(|p| p.pool_path == pool_path) {
            slot.take()
        } else {
            None
        }
    }

    fn hold(self) {
        let _ = self.reached.send(());
        let _ = self.release.recv();
    }
}

/// How [`remove_member_link_with_pass`] handles a regular (non-symlink) file at a member's path.
enum CopyMemberFile {
    /// Leave real files untouched (a file the member put there, and dangling-link sweeps).
    Keep,
    /// Move a copy Octo made to trash with metadata from the pool store.
    Quarantine {
        quarantine: Arc<LibraryActionQuarantine>,
        title: String,
        artist: String,
        album: String,
    },
    /// Delete a Copy-mode duplicate whose canonical file was just promoted to the shared library.
    DeletePromoted,
}

/// What stands at a member's place for a pool song once Octo has seen to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AtPlace {
    /// A link.
    Link,
    /// A real copy Octo just made.
    Copied,
    /// The real file that was there already.
    Already,
}

/// The family pool. See the module comment.
pub struct FamilyPool {
    me: Weak<FamilyPool>,
    settings: Arc<SettingsStore>,
    store: Arc<FamilyPoolStore>,
    family: Arc<FamilyStore>,
    index: Arc<LibraryIndex>,
    library: Arc<dyn ILocalLibraryService>,
    playlists: Arc<FamilyPlaylistStore>,
    stars: Arc<dyn MemberStars>,
    quarantine: Arc<LibraryActionQuarantine>,
    /// The shared library's folder, read at use (it follows Navidrome's detected folder).
    shared_root: Box<dyn Fn() -> String + Send + Sync>,
    mode: RwLock<LinkMode>,
    /// Held while a change reads and writes the records and decides what to do; never across a
    /// copy, a move, a call to Navidrome or any other `.await`.
    records: RecordsLock,
    /// The music folder's one-writer gate, registered for pool checks.
    write_gate: OnceLock<MusicFolderGate>,
    /// Server-wide placement gate, borrow-checked locks, and root spawner wired by `AppState`.
    gate_parts: OnceLock<GateParts>,
    /// The library's known replacements, wired by `AppState`.
    known: OnceLock<Arc<dyn KnownReplacements>>,
    /// Standalone fallback `GateParts` created lazily when no server gate is attached.
    fallback_gate: OnceLock<GateParts>,
    /// When the last sweep ran, by the steady clock.
    last_sweep: Mutex<Option<Duration>>,
    /// Pool files sweeps found missing, with when they were first found missing; a file goes
    /// only when a sweep at least [`SWEEP_SPACING`] later finds it missing still.
    misses: Mutex<HashMap<String, Miss>>,
    /// Held while the pool folder's marker is settled, so two settles never write different
    /// tokens.
    marking: Mutex<()>,
    /// Pool files [`Self::for_owner`] moved into the shared library, newest last, so a settle of
    /// the old path that comes after finds the file. Kept in memory only: the download a settle
    /// answers for runs in this process, so after a restart no settle of an old path comes. Each
    /// goes when a settle uses it or a new file is recorded at its old path, and only the newest
    /// [`MOVES_KEPT`] are kept.
    moves: Mutex<VecDeque<Moved>>,
    /// The wall clock, for what the log says.
    clock: RwLock<Clock>,
    /// The steady clock sweeps are spaced by.
    steady: RwLock<SteadyClock>,
    timing: PoolTiming,
    /// How long each copy waits before it starts (tests make copies slow with it).
    #[cfg(test)]
    copy_pause: Mutex<Duration>,
    /// One-shot test pause fired right after `move_pool_file` in `detach_for_edit`.
    #[cfg(test)]
    detach_after_move: Mutex<Option<DetachPause>>,
    /// One-shot test pause fired in `detach_for_edit`'s disk work before its copy or move starts.
    #[cfg(test)]
    detach_before_copy: Mutex<Option<DetachPause>>,
    /// How many sweeps got past the spacing (tests count them).
    #[cfg(test)]
    sweeps_run: std::sync::atomic::AtomicUsize,
    /// Optional override for the pool gate check watchdog window (tests).
    #[cfg(test)]
    check_limit: Mutex<Option<Duration>>,
    /// Optional hook replacing `settle_marker_now` during pool gate checks (tests).
    #[cfg(test)]
    marker_hook: Mutex<Option<Arc<dyn Fn(&Path, bool) -> Result<(), NotMarked> + Send + Sync>>>,
}

/// The services a [`FamilyPool`] works with.
pub struct PoolParts {
    pub settings: Arc<SettingsStore>,
    pub store: Arc<FamilyPoolStore>,
    pub family: Arc<FamilyStore>,
    pub index: Arc<LibraryIndex>,
    pub library: Arc<dyn ILocalLibraryService>,
    pub playlists: Arc<FamilyPlaylistStore>,
    pub stars: Arc<dyn MemberStars>,
    pub shared_root: Box<dyn Fn() -> String + Send + Sync>,
}

impl FamilyPool {
    pub fn new(parts: PoolParts) -> Arc<Self> {
        Self::with_timing(parts, PoolTiming::default())
    }

    /// The same pool, waiting for the index on another schedule (tests).
    pub fn with_timing(parts: PoolParts, timing: PoolTiming) -> Arc<Self> {
        super::members_place::start_legacy_look();
        let quarantine = Arc::new(LibraryActionQuarantine::new(Arc::clone(&parts.settings)));
        let mode = if parts.store.link_state().copies {
            LinkMode::Copy
        } else {
            LinkMode::Symlink
        };
        Arc::new_cyclic(|me| FamilyPool {
            me: me.clone(),
            settings: parts.settings,
            store: parts.store,
            family: parts.family,
            index: parts.index,
            library: parts.library,
            playlists: parts.playlists,
            stars: parts.stars,
            quarantine,
            shared_root: parts.shared_root,
            mode: RwLock::new(mode),
            records: RecordsLock::default(),
            write_gate: OnceLock::new(),
            gate_parts: OnceLock::new(),
            known: OnceLock::new(),
            fallback_gate: OnceLock::new(),
            last_sweep: Mutex::new(None),
            misses: Mutex::new(HashMap::new()),
            marking: Mutex::new(()),
            moves: Mutex::new(VecDeque::new()),
            clock: RwLock::new(Clock::system()),
            steady: RwLock::new(SteadyClock::system()),
            timing,
            #[cfg(test)]
            copy_pause: Mutex::new(Duration::ZERO),
            #[cfg(test)]
            detach_after_move: Mutex::new(None),
            #[cfg(test)]
            detach_before_copy: Mutex::new(None),
            #[cfg(test)]
            sweeps_run: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            check_limit: Mutex::new(None),
            #[cfg(test)]
            marker_hook: Mutex::new(None),
        })
    }

    fn arc(&self) -> Option<Arc<FamilyPool>> {
        self.me.upgrade()
    }

    /// The music folder's one-writer gate, shared with placements and the library jobs. Only the
    /// first call counts.
    pub fn set_write_gate(&self, gate: MusicFolderGate) {
        if let Some(pool) = self.arc() {
            gate.register_pool_checker(pool as Arc<dyn PoolChecker>);
        }
        let _ = self.write_gate.set(gate);
    }

    /// Wires the server's shared placement gate, borrow-checked locks, and root spawner into this
    /// pool and attaches this pool as the gate's `Target::Pool` checker.
    pub fn set_gate_parts(&self, gate: GateParts) {
        if let Some(pool) = self.arc() {
            gate.gate.attach_pool_checker(pool as Arc<dyn PoolChecker>);
        }
        let _ = self.gate_parts.set(gate);
    }

    /// Wires the library's known replacements: a promote and a members' better copy record which
    /// songs their new file replaces before it appears. Only the first call counts.
    pub fn set_known_replacements(&self, known: Arc<dyn KnownReplacements>) {
        let _ = self.known.set(known);
    }

    /// Returns the wired [`GateParts`], or lazily constructs a standalone fallback bundle anchored
    /// to this pool's music folder and registered as its `PoolChecker`.
    pub(crate) fn gate_parts(&self) -> GateParts {
        if let Some(parts) = self.gate_parts.get() {
            return parts.clone();
        }
        if let Some(parts) = self.write_gate.get().and_then(MusicFolderGate::gate_parts) {
            return parts;
        }
        self.fallback_gate
            .get_or_init(|| {
                let music_folder = MusicFolder::new(&self.settings);
                #[cfg(test)]
                music_folder.set_for_tests((self.shared_root)());
                let parts = PlacementGate::standalone_parts(
                    Arc::clone(&self.settings),
                    music_folder,
                    Locks::new(),
                    CancellationToken::new(),
                );
                if let Some(pool) = self.arc() {
                    parts.gate.attach_pool_checker(pool as Arc<dyn PoolChecker>);
                }
                parts
            })
            .clone()
    }

    /// What a change that makes names in the shared library or the pool holds while it settles
    /// and moves, taken after its claims: the write-gate share, then the placement mutex, then
    /// the pool naming mutex, recovering any interrupted replacement in staging through `passes`
    /// before returning.
    async fn naming<'l>(&self, locks: LocksRef<'l>, passes: &PassSet) -> Result<Naming<'l>, Exit> {
        let share = locks.write_share_owned().await;
        let placing = locks.placement_lock_owned().await;
        let naming = locks.naming_lock_owned().await;
        let staging = self.staging();
        let child_passes = passes.for_child();
        on_disk(move || recover_replacements(&staging, &child_passes))
            .await
            .map_err(|err| Exit::Judge(err.into()))?
            .map_err(Exit::from)?;
        Ok(Naming {
            _naming: naming,
            _placing: placing,
            _share: share,
        })
    }

    /// Reads the wall clock time from `clock` from now on (tests move it along).
    pub fn set_clock(&self, clock: Clock) {
        *self.clock.write() = clock;
    }

    /// Spaces sweeps by `steady` from now on (tests move it along).
    pub fn set_steady_clock(&self, steady: SteadyClock) {
        *self.steady.write() = steady;
    }

    fn now(&self) -> DateTime<Utc> {
        self.clock.read().now()
    }

    fn steady_now(&self) -> Duration {
        self.steady.read().elapsed()
    }

    /// Runs `change` in an awaited gate child task (`LockOnly` + `PassSet`), so the change holds
    /// its pool claims until its last file operation ends even if the parent future is dropped,
    /// while preserving borrow-checked lock rules and returning `Result<R, Exit>` to the outer
    /// loop.
    async fn whole_child<R, F, Fut>(
        &self,
        locks: LocksRef<'_>,
        passes: &PassSet,
        change: F,
    ) -> Result<R, Exit>
    where
        F: FnOnce(Arc<FamilyPool>, LockOnly, PassSet) -> Fut + Send + 'static,
        Fut: Future<Output = Result<R, Exit>> + Send + 'static,
        R: Send + 'static,
    {
        let Some(pool) = self.arc() else {
            return Err(Exit::Judge(anyhow::anyhow!("Octo is stopping")));
        };
        let handle = child(locks, passes.for_child(), move |lock_only, child_passes| {
            change(pool, lock_only, child_passes)
        });
        match handle.await {
            Ok(done) => done,
            Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
            Err(_) => Err(Exit::Judge(anyhow::anyhow!("Octo is stopping"))),
        }
    }

    /// Makes every copy wait `pause` before it starts.
    #[cfg(test)]
    pub(crate) fn slow_copies(&self, pause: Duration) {
        *self.copy_pause.lock() = pause;
    }

    /// Arms a one-shot pause right after `move_pool_file` in `detach_for_edit` for `pool_path`.
    /// Returns `(reached_rx, release_tx)` so tests wait deterministically without sleeps.
    #[cfg(test)]
    pub(crate) fn pause_detach_after_move(
        &self,
        pool_path: &str,
    ) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::SyncSender<()>) {
        DetachPause::arm(&self.detach_after_move, pool_path)
    }

    /// Arms a one-shot pause in `detach_for_edit`'s disk work for `pool_path`, before its copy or
    /// move starts. Returns `(reached_rx, release_tx)`: a caller seeing `reached` knows the change
    /// runs in its own task and holds the file's claim.
    #[cfg(test)]
    pub(crate) fn pause_detach_before_copy(
        &self,
        pool_path: &str,
    ) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::SyncSender<()>) {
        DetachPause::arm(&self.detach_before_copy, pool_path)
    }

    fn copy_quarantine_for(&self, pool_path: &str, name: &str) -> CopyMemberFile {
        let entry = self.store.get(pool_path);
        let octos_copy =
            self.mode() == LinkMode::Copy || entry.as_ref().is_some_and(|e| e.is_copied_for(name));
        if !octos_copy {
            return CopyMemberFile::Keep;
        }
        let mut title = entry.as_ref().map(|e| e.title.clone()).unwrap_or_default();
        if title.trim().is_empty() {
            title = Path::new(pool_path)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string();
        }
        let artist = entry.as_ref().map(|e| e.artist.clone()).unwrap_or_default();
        let album = entry.as_ref().map(|e| e.album.clone()).unwrap_or_default();
        CopyMemberFile::Quarantine {
            quarantine: Arc::clone(&self.quarantine),
            title,
            artist,
            album,
        }
    }

    /// Records whether `name`'s place for a pool file holds a copy Octo made, for a change that
    /// holds the records and has recorded `name` as having the file.
    fn note_place(&self, pool_path: &str, name: &str, at: AtPlace) {
        match at {
            AtPlace::Copied => {
                self.store.mark_copied(pool_path, name);
            }
            AtPlace::Link => self.store.unmark_copied(pool_path, name),
            AtPlace::Already => {}
        }
    }

    #[cfg(test)]
    fn copy_pause(&self) -> Duration {
        *self.copy_pause.lock()
    }

    #[cfg(not(test))]
    fn copy_pause(&self) -> Duration {
        Duration::ZERO
    }

    /// Whether Family is on.
    pub fn active(&self) -> bool {
        self.settings.current().family.enabled
    }

    pub fn store(&self) -> &Arc<FamilyPoolStore> {
        &self.store
    }

    pub fn index(&self) -> &Arc<LibraryIndex> {
        &self.index
    }

    pub fn timing(&self) -> PoolTiming {
        self.timing
    }

    /// The members folder, without a trailing slash.
    pub fn members_root(&self) -> String {
        super::members_place::resolve_in(&self.settings.current(), &(self.shared_root)())
    }

    /// The pool folder, `<members>/.pool`.
    pub fn pool_root_path(&self) -> String {
        format!("{}/{POOL_FOLDER}", self.members_root())
    }

    fn places(&self) -> Places {
        let members = self.members_root();
        let pool = format!("{members}/{POOL_FOLDER}");
        Places {
            members,
            pool,
            staging: self.staging(),
        }
    }

    /// The music folder's staging folder, which holds the records of moves and copies under way.
    /// The shared folder is the music folder.
    fn staging(&self) -> PathBuf {
        Path::new(&(self.shared_root)()).join(INCOMING_FOLDER_NAME)
    }

    /// A member's name as Octo keeps it (anyone else's as given).
    fn member_name(&self, user: &str) -> String {
        self.family
            .member(user)
            .map(|m| m.username)
            .unwrap_or_else(|| user.trim().to_string())
    }

    /// A member's own folder, `<members>/<user>`, named as [`folder_of`] says.
    pub fn member_root(&self, user: &str) -> String {
        format!("{}/{}", self.members_root(), folder_of(&self.member_name(user)))
    }

    pub fn member_roots(&self) -> Vec<String> {
        self.family
            .members()
            .into_iter()
            .map(|member| self.member_root(&member.username))
            .collect()
    }

    /// A pool file's path inside the pool (`Artist/Album/01 Song.flac`).
    pub fn relative_in_pool(&self, path: &str) -> Option<String> {
        relative_under(&self.pool_root_path(), path)
    }

    /// Where `user`'s link to a pool file is.
    pub fn link_path(&self, pool_path: &str, user: &str) -> Option<String> {
        let relative = self.relative_in_pool(pool_path)?;
        Some(format!("{}/{relative}", self.member_root(user)))
    }

    /// The pool file a member's link (or copy) stands for, by path layout alone.
    pub fn pool_path_of_link(&self, user: &str, link: &str) -> Option<String> {
        let root = self.member_root(user);
        let relative = link.strip_prefix(&root)?.strip_prefix('/')?;
        (!relative.is_empty()).then(|| format!("{}/{relative}", self.pool_root_path()))
    }

    /// Returns the pool path ONLY if `path` is actually pooled for `user`: either a symlink
    /// targeting `<members>/.pool/<rel>` or (in copy mode) still listed in `store.refs` for
    /// `user`. Returns `None` for detached or manually placed regular files.
    pub fn is_pooled_for(&self, user: &str, path: &str) -> Option<String> {
        let pool_path = self.pool_path_of_link(user, path)?;
        if is_symlink_to_pool(Path::new(path), &pool_path) {
            return Some(pool_path);
        }
        let canonical_user = self.member_name(user);
        if self
            .store
            .get(&pool_path)
            .is_some_and(|entry| entry.refs.iter().any(|r| eq_ignore_case(r, &canonical_user)))
        {
            return Some(pool_path);
        }
        None
    }

    pub fn is_pooled_for_with_pass(
        &self,
        passes: &PassSet,
        user: &str,
        path: &str,
    ) -> Result<Option<String>, GatedFsError> {
        let Some(pool_path) = self.pool_path_of_link(user, path) else {
            return Ok(None);
        };
        if is_symlink_to_pool_with_pass(passes, Path::new(path), &pool_path)? {
            return Ok(Some(pool_path));
        }
        let canonical_user = self.member_name(user);
        if self
            .store
            .get(&pool_path)
            .is_some_and(|entry| entry.refs.iter().any(|r| eq_ignore_case(r, &canonical_user)))
        {
            return Ok(Some(pool_path));
        }
        Ok(None)
    }

    /// Finds `(member_username, pool_path)` if `path` belongs to any Family member's folder and
    /// is currently pooled for that member. Used by admin (`EditScope::Any`) callers before
    /// editing or quarantining a member's file.
    pub fn pooled_owner_of(&self, path: &str) -> Option<(String, String)> {
        for member in self.family.members() {
            if let Some(pool_path) = self.is_pooled_for(&member.username, path) {
                return Some((member.username, pool_path));
            }
        }
        None
    }

    pub fn pooled_owner_of_with_pass(
        &self,
        passes: &PassSet,
        path: &str,
    ) -> Result<Option<(String, String)>, GatedFsError> {
        for member in self.family.members() {
            if let Some(pool_path) = self.is_pooled_for_with_pass(passes, &member.username, path)? {
                return Ok(Some((member.username, pool_path)));
            }
        }
        Ok(None)
    }

    /// Triggers a Navidrome library scan for a specific library id.
    pub async fn trigger_library_scan_of(&self, library_id: i64) {
        self.library.trigger_library_scan_of(library_id).await;
    }

    /// Detaches `user`'s pooled song (`pool_path`) into a regular file owned exclusively by
    /// `user` before an in-place tag/cover edit or quarantine move.
    ///
    /// Runs to completion as its own task (`whole_child`) so a dropped caller future never leaves
    /// the pool claim released while disk work runs or `FamilyPoolStore` out of sync with disk.
    /// Preserves source `mtime` on copy (best-effort) so pre-checked `expected_stamp` stays valid.
    pub async fn detach_for_edit(&self, pool_path: &str, user: &str) -> Result<bool, PoolError> {
        let parts = self.gate_parts();
        parts
            .gate
            .run_root(|mut unlocked| async move {
                flatten_pool_result(
                    self.detach_for_edit_unlocked(&mut unlocked, &GateCancel::none(), pool_path, user)
                        .await,
                )
            })
            .await
    }

    pub async fn detach_for_edit_unlocked(
        &self,
        unlocked: &mut Unlocked,
        cancel: &GateCancel,
        pool_path: &str,
        user: &str,
    ) -> PoolMoveOutcome<Result<bool, PoolError>> {
        let Some(pool_arc) = self.arc() else {
            return PoolMoveOutcome::GateCancelled;
        };
        let parts = self.gate_parts();
        let outcome = parts
            .gate
            .outer_loop(
                unlocked,
                TargetSet::both(),
                cancel,
                &mut (),
                |locks, passes, ()| {
                    let pool_arc = Arc::clone(&pool_arc);
                    let pool_path = pool_path.to_string();
                    let user = user.to_string();
                    Box::pin(async move {
                        pool_arc
                            .whole_child(locks, passes, move |pool, lock_only, child_passes| async move {
                                let lref = LocksRef::from_lock_only(&lock_only);
                                pool.detach_for_edit_in_part(lref, &child_passes, &pool_path, &user)
                                    .await
                                    .map(Ok)
                            })
                            .await
                    })
                },
            )
            .await;
        outcome_of_result(outcome)
    }

    pub async fn detach_for_edit_in_part(
        &self,
        locks: LocksRef<'_>,
        passes: &PassSet,
        pool_path: &str,
        user: &str,
    ) -> Result<bool, Exit> {
        let member_name = self.member_name(user);
        let Some(link) = self.link_path(pool_path, &member_name) else {
            return Ok(false);
        };
        let _claim = locks.pool_claim(&[pool_path]).await;
        let places = self.places();
        let Some(relative) = places.relative(pool_path) else {
            return Ok(false);
        };
        let other_names: Vec<String> = self
            .family
            .members()
            .into_iter()
            .map(|m| m.username)
            .filter(|name| !eq_ignore_case(name, &member_name) && has_valid_folder(name))
            .collect();
        let entry = {
            let _records = self.records.lock();
            self.store.get(pool_path)
        };
        let store_has_other = entry
            .as_ref()
            .is_some_and(|e| e.refs.iter().any(|r| !eq_ignore_case(r, &member_name)));
        let store_has_user = entry
            .as_ref()
            .is_some_and(|e| e.refs.iter().any(|r| eq_ignore_case(r, &member_name)));

        let pool_owned = pool_path.to_string();
        let link_owned = link.clone();
        let member_owned = member_name.clone();
        let pause = self.copy_pause();
        let child_passes = passes.for_child();
        #[cfg(test)]
        let after_move = DetachPause::take(&self.detach_after_move, pool_path);
        #[cfg(test)]
        let before_copy = DetachPause::take(&self.detach_before_copy, pool_path);
        let outcome = on_disk(move || -> Result<DetachedKind, GatedFsError> {
            let link_path = Path::new(&link_owned);
            let pool_file = Path::new(&pool_owned);
            if is_symlink_to_pool_with_pass(&child_passes, link_path, &pool_owned)? {
                let mut disk_has_other = false;
                for name in &other_names {
                    let other_link = places.under(name, &relative);
                    if is_symlink_to_pool_with_pass(&child_passes, Path::new(&other_link), &pool_owned)? {
                        disk_has_other = true;
                        break;
                    }
                }
                let sole_owner = !store_has_other && !disk_has_other;
                let source_mtime = match gated_fs::stat(&child_passes, pool_file) {
                    Ok(st) => st.modified_system_time(),
                    Err(err @ (GatedFsError::Stale(_) | GatedFsError::NeedsGate(_))) => return Err(err),
                    Err(err) if is_lost_disk(&err) => return Err(err),
                    Err(_) => None,
                };
                let sidecars = LibraryActionQuarantine::sidecars_of_with_pass(&child_passes, &pool_owned)?;
                let member_dir = link_path.parent().map(Path::to_path_buf);
                let norm_pool_root = gated_fs::normalize_lexical(Path::new(&places.pool)).path;
                let norm_pool_root_str = norm_pool_root.to_string_lossy().into_owned();

                let mut cover_symlinks: Vec<(PathBuf, PathBuf)> = Vec::new();
                if let Some(dir) = member_dir.as_deref() {
                    for cover in covers_in_with_pass(&child_passes, dir)? {
                        let cover_path = PathBuf::from(&cover);
                        if !is_symlink_with_pass(&child_passes, &cover_path)? {
                            continue;
                        }
                        let raw_target = match gated_fs::read_link(&child_passes, &cover_path) {
                            Ok(t) => t,
                            Err(err @ (GatedFsError::Stale(_) | GatedFsError::NeedsGate(_))) => {
                                return Err(err);
                            }
                            Err(err) if is_lost_disk(&err) => return Err(err),
                            Err(_) => continue,
                        };
                        let resolved = if raw_target.is_absolute() {
                            raw_target
                        } else {
                            cover_path.parent().unwrap_or(Path::new("/")).join(raw_target)
                        };
                        let target = gated_fs::normalize_lexical(&resolved).path;
                        if gated_fs::is_file(&child_passes, &target)?
                            && crate::services::library::navidrome_song_path_resolver::is_inside(
                                &target.to_string_lossy(),
                                &norm_pool_root_str,
                            )
                        {
                            cover_symlinks.push((target, cover_path));
                        }
                    }
                }

                #[cfg(test)]
                if let Some(gate) = before_copy {
                    gate.hold();
                }
                wait_before_copy(pause);

                if sole_owner {
                    for (cover_target, cover_link) in &cover_symlinks {
                        if let Err(err) =
                            copy_staged_with_pass(&child_passes, &places.staging, cover_target, cover_link)
                            && (matches!(err, GatedFsError::Stale(_) | GatedFsError::NeedsGate(_))
                                || is_lost_disk(&err))
                        {
                            return Err(err);
                        }
                    }
                    move_pool_file_with_pass(&child_passes, &places.staging, pool_file, link_path)?;
                    #[cfg(test)]
                    if let Some(gate) = after_move {
                        gate.hold();
                    }
                    if let Some(mtime) = source_mtime
                        && let Err(err) = gated_fs::set_modified(&child_passes, link_path, mtime)
                        && (matches!(err, GatedFsError::Stale(_) | GatedFsError::NeedsGate(_))
                            || is_lost_disk(&err))
                    {
                        return Err(err);
                    }
                    for sidecar in &sidecars {
                        if let Some(sidecar_rel) = places.relative(sidecar) {
                            let member_sidecar = PathBuf::from(places.under(&member_owned, &sidecar_rel));
                            if is_symlink_to_pool_with_pass(&child_passes, &member_sidecar, sidecar)?
                                && let Err(err) = move_file_with_pass(
                                    &child_passes,
                                    &places.staging,
                                    Path::new(sidecar),
                                    &member_sidecar,
                                )
                                && (matches!(err, GatedFsError::Stale(_) | GatedFsError::NeedsGate(_))
                                    || is_lost_disk(&err))
                            {
                                return Err(err);
                            }
                        }
                    }
                    if let Some(folder) = pool_file.parent() {
                        remove_lonely_covers_with_pass(&child_passes, folder)?;
                        prune_empty_with_pass(&child_passes, folder, Path::new(&places.pool))?;
                    }
                    return Ok(DetachedKind::SoleOwner);
                }

                copy_staged_with_pass(&child_passes, &places.staging, pool_file, link_path)?;
                if let Some(mtime) = source_mtime
                    && let Err(err) = gated_fs::set_modified(&child_passes, link_path, mtime)
                    && (matches!(err, GatedFsError::Stale(_) | GatedFsError::NeedsGate(_))
                        || is_lost_disk(&err))
                {
                    return Err(err);
                }
                for sidecar in &sidecars {
                    if let Some(sidecar_rel) = places.relative(sidecar) {
                        let member_sidecar = PathBuf::from(places.under(&member_owned, &sidecar_rel));
                        if is_symlink_to_pool_with_pass(&child_passes, &member_sidecar, sidecar)?
                            && let Err(err) = copy_staged_with_pass(
                                &child_passes,
                                &places.staging,
                                Path::new(sidecar),
                                &member_sidecar,
                            )
                            && (matches!(err, GatedFsError::Stale(_) | GatedFsError::NeedsGate(_))
                                || is_lost_disk(&err))
                        {
                            return Err(err);
                        }
                    }
                }
                for (cover_target, cover_link) in &cover_symlinks {
                    if let Err(err) =
                        copy_staged_with_pass(&child_passes, &places.staging, cover_target, cover_link)
                        && (matches!(err, GatedFsError::Stale(_) | GatedFsError::NeedsGate(_))
                            || is_lost_disk(&err))
                    {
                        return Err(err);
                    }
                }
                return Ok(DetachedKind::SharedCopy);
            }

            if store_has_user {
                match gated_fs::lstat(&child_passes, link_path) {
                    Ok(st) if st.is_file() => return Ok(DetachedKind::CopyMode),
                    Ok(_) => {}
                    Err(err) if err.is_not_found() => {}
                    Err(err) => return Err(err),
                }
            }

            Ok(DetachedKind::Noop)
        })
        .await
        .map_err(|err| Exit::Judge(err.into()))?
        .map_err(Exit::from)?;

        match outcome {
            DetachedKind::SoleOwner => {
                {
                    let _records = self.records.lock();
                    self.store.remove(pool_path);
                }
                match self.library.forget_mapping_with_pass(pool_path, passes).await {
                    Ok(mappings) if !mappings.is_empty() => {
                        if let Err(e) = self
                            .library
                            .restore_mappings_with_pass(&mappings, &link, passes)
                            .await
                        {
                            if let Some(fs_err) = e.downcast_ref::<GatedFsError>()
                                && matches!(fs_err, GatedFsError::Stale(_) | GatedFsError::NeedsGate(_))
                            {
                                return Err(exit_from_anyhow(e));
                            }
                            warn!("FAMILY could not re-point mapping after detach of {link}: {e}");
                        }
                    }
                    Ok(_) => {}
                    Err(e) => {
                        if let Some(fs_err) = e.downcast_ref::<GatedFsError>()
                            && matches!(fs_err, GatedFsError::Stale(_) | GatedFsError::NeedsGate(_))
                        {
                            return Err(exit_from_anyhow(e));
                        }
                        warn!("FAMILY could not forget mapping after detach of {pool_path}: {e}");
                    }
                }
                info!("FAMILY detached sole-owner {link} from pool {pool_path}");
                Ok(true)
            }
            DetachedKind::SharedCopy => {
                {
                    let _records = self.records.lock();
                    self.store.remove_ref(pool_path, &member_name);
                }
                info!("FAMILY copied pooled {pool_path} to {link} for {member_name}");
                Ok(true)
            }
            DetachedKind::CopyMode => {
                let left = {
                    let _records = self.records.lock();
                    self.store.remove_ref(pool_path, &member_name)
                };
                if left.is_none_or(|n| n == 0) {
                    let _ = self.gc_claimed_in_part(passes, pool_path).await?;
                }
                info!("FAMILY dropped pool ref for copy-mode {link} ({member_name})");
                Ok(true)
            }
            DetachedKind::Noop => Ok(false),
        }
    }

    /// How members' libraries get pool songs now.
    pub fn mode(&self) -> LinkMode {
        *self.mode.read()
    }

    /// The link mode with the words the Family page shows for it.
    pub fn link_status(&self) -> LinkStatus {
        LinkStatus::of(self.mode())
    }

    /// Tries a link in the members folder through the placement gate: makes a file, links it,
    /// reads through the link, and removes both. Links when that works, copies when it does not,
    /// and copies whenever Octo has learned that Navidrome does not show links here.
    pub async fn probe_links_gated(&self) -> LinkStatus {
        if self.store.link_state().copies {
            *self.mode.write() = LinkMode::Copy;
            info!("FAMILY members folder links: Copy");
            return self.link_status();
        }
        let parts = self.gate_parts();
        let gate = Arc::clone(&parts.gate);
        let gate_inner = Arc::clone(&gate);
        let root = PathBuf::from(self.members_root());
        let outcome = gate
            .run_root(|mut unlocked| async move {
                gate_inner
                    .outer_loop(
                        &mut unlocked,
                        TargetSet::pool(),
                        &GateCancel::none(),
                        &mut (),
                        |_locks, passes, ()| {
                            let root = root.clone();
                            let child_passes = passes.for_child();
                            Box::pin(async move {
                                on_disk(move || probe_with_pass(&child_passes, &root))
                                    .await
                                    .map_err(|err| Exit::Judge(err.into()))?
                                    .map_err(Exit::from)
                            })
                        },
                    )
                    .await
            })
            .await;
        let mode = match outcome {
            LoopOutcome::Done(true) => LinkMode::Symlink,
            _ => LinkMode::Copy,
        };
        *self.mode.write() = mode;
        info!("FAMILY members folder links: {mode:?}");
        self.link_status()
    }

    /// Creates a member's own folder (`<members>/<user>`) through the placement gate.
    pub async fn ensure_member_folder(&self, username: &str) -> Result<String, String> {
        let folder = PathBuf::from(self.member_root(username));
        let parts = self.gate_parts();
        let gate = Arc::clone(&parts.gate);
        let gate_inner = Arc::clone(&gate);
        let outcome = gate
            .run_root(|mut unlocked| {
                let folder = folder.clone();
                async move {
                    gate_inner
                        .outer_loop(
                            &mut unlocked,
                            TargetSet::pool(),
                            &GateCancel::none(),
                            &mut (),
                            |_locks, passes, ()| {
                                let folder = folder.clone();
                                let child_passes = passes.for_child();
                                Box::pin(async move {
                                    on_disk(move || make_dirs_with_pass(&child_passes, &folder))
                                        .await
                                        .map_err(|err| Exit::Judge(err.into()))?
                                        .map_err(Exit::from)
                                })
                            },
                        )
                        .await
                }
            })
            .await;
        match outcome {
            LoopOutcome::Done(()) => Ok(folder.to_string_lossy().into_owned()),
            LoopOutcome::GateClosed(wait) => Err(wait.line),
            LoopOutcome::JudgedError(err) => Err(format!("Octo could not make {}: {err}", folder.display())),
            LoopOutcome::GateCancelled | LoopOutcome::TakenBack => {
                Err(format!("Octo could not make {}", folder.display()))
            }
        }
    }

    /// Removes a member's own folder when it is empty, routed through the placement gate.
    pub async fn remove_empty_member_dir(&self, username: &str) {
        let folder = PathBuf::from(self.member_root(username));
        let parts = self.gate_parts();
        let gate = Arc::clone(&parts.gate);
        let gate_inner = Arc::clone(&gate);
        let _ = gate
            .run_root(|mut unlocked| async move {
                gate_inner
                    .outer_loop(
                        &mut unlocked,
                        TargetSet::pool(),
                        &GateCancel::none(),
                        &mut (),
                        |_locks, passes, ()| {
                            let folder = folder.clone();
                            let child_passes = passes.for_child();
                            Box::pin(async move {
                                on_disk(move || match gated_fs::remove_dir(&child_passes, &folder) {
                                    Ok(()) => Ok(()),
                                    Err(err) if err.is_not_found() || is_not_empty(&err) => Ok(()),
                                    Err(err) => Err(err),
                                })
                                .await
                                .map_err(|err| Exit::Judge(err.into()))?
                                .map_err(Exit::from)
                            })
                        },
                    )
                    .await
            })
            .await;
    }

    /// Synchronous probe kept for unit tests that verify link detection directly without a gate.
    #[cfg(test)]
    pub fn probe_links(&self) -> LinkStatus {
        let mode = if !self.store.link_state().copies && probe_direct(Path::new(&self.members_root())) {
            LinkMode::Symlink
        } else {
            LinkMode::Copy
        };
        *self.mode.write() = mode;
        info!("FAMILY members folder links: {mode:?}");
        self.link_status()
    }

    /// The token Octo keeps for the pool folder's marker, when it wrote or took one.
    fn marker_token(&self) -> Option<String> {
        self.store.link_state().marker_token
    }

    /// Whether the pool folder's marker carries the token Octo keeps for it: it is the disk Octo
    /// placed members' downloads on, and not an empty mount point where that disk should be.
    /// Reads the disk on the calling thread.
    pub fn pool_ready(&self) -> bool {
        marked_with(Path::new(&self.pool_root_path()), self.marker_token().as_deref())
    }

    /// Writes a marker with a fresh token in the pool folder `root`, making the folder first, and
    /// keeps the token. On the calling thread; the caller holds `marking`.
    fn mint_marker_now(&self, root: &Path) -> io::Result<()> {
        make_dirs(root)?;
        let marker = root.join(POOL_MARKER);
        remove_unplaced_markers_now(&marker);
        let token = new_token();
        place_marker_now(&marker, &marker_text(POOL_MARKER_HEAD, &token))?;
        self.store
            .set_link_state(|links| links.marker_token = Some(token));
        info!("FAMILY marked {} as the family pool", root.display());
        Ok(())
    }

    /// Marks the pool folder as the pool unless its marker already carries the token Octo keeps:
    /// a marker with a fresh token, the folder made first. For a pool known to be the pool (tests
    /// set their pool up with it).
    pub fn mark_pool_root(&self) -> io::Result<()> {
        let _turn = self.marking.lock();
        if self.pool_ready() {
            return Ok(());
        }
        self.mint_marker_now(Path::new(&self.pool_root_path()))
    }

    /// Settles the pool folder's marker by what plainly shows the folder is the pool, on the
    /// calling thread (the caller holds `marking`). "Proven" means a recorded file is there; the
    /// look stops at the first one.
    ///
    /// - The marker carries the kept token: ready.
    /// - A marker with another token, or one an older Octo wrote, with nothing recorded or one
    ///   record proven: taken (an older marker is written again with a fresh token), its token
    ///   kept. With records and none proven: [`NotMarked::DiskMissing`].
    /// - No marker (or no pool folder under a members folder that reads): one record proven, or
    ///   no token kept and nothing recorded (a fresh pool), or `explicit` (Family is being turned
    ///   on) with nothing recorded: a fresh marker. Records with none proven:
    ///   [`NotMarked::DiskMissing`]. A token kept, nothing recorded, not explicit:
    ///   [`NotMarked::NoMarker`].
    /// - Anything unreadable: [`NotMarked::Unreadable`].
    fn settle_marker_now(&self, explicit: bool) -> Result<(), NotMarked> {
        let root = PathBuf::from(self.pool_root_path());
        let stored = self.marker_token();
        let found = read_pool_marker_now(&root);
        match (&found, &stored) {
            (PoolMarker::Token(token), Some(stored)) if token == stored => return Ok(()),
            (PoolMarker::Unreadable, _) => return Err(NotMarked::Unreadable),
            _ => {}
        }
        let recorded = self.store.list();
        let proven = recorded
            .iter()
            .any(|file| std::fs::metadata(&file.path).is_ok_and(|meta| meta.is_file()));
        if !recorded.is_empty() && !proven {
            return Err(NotMarked::DiskMissing {
                recorded: recorded.len(),
            });
        }
        match found {
            PoolMarker::Token(token) => {
                self.store
                    .set_link_state(|links| links.marker_token = Some(token));
                info!("FAMILY took {} as the family pool", root.display());
                Ok(())
            }
            PoolMarker::OldText => self.mint_marker_now(&root).map_err(NotMarked::Io),
            PoolMarker::Absent | PoolMarker::FolderMissing => {
                if proven || stored.is_none() || explicit {
                    self.mint_marker_now(&root).map_err(NotMarked::Io)
                } else {
                    Err(NotMarked::NoMarker)
                }
            }
            PoolMarker::Unreadable => Err(NotMarked::Unreadable),
        }
    }

    fn effective_check_limit(&self) -> Duration {
        #[cfg(test)]
        if let Some(limit) = *self.check_limit.lock() {
            return limit;
        }
        ProofTimes::default().check_within
    }

    #[cfg(test)]
    pub(crate) fn set_check_limit(&self, limit: Option<Duration>) {
        *self.check_limit.lock() = limit;
    }

    #[cfg(test)]
    pub(crate) fn set_marker_hook(
        &self,
        hook: Option<Arc<dyn Fn(&Path, bool) -> Result<(), NotMarked> + Send + Sync>>,
    ) {
        *self.marker_hook.lock() = hook;
    }

    /// [`Self::settle_marker_now`] on a helper thread, waited on for at most the folder look
    /// limit ([`ProofTimes::check_within`]), taking `marking` with the same limit: a members disk
    /// that does not answer is [`NotMarked::Unreadable`] and never holds its caller longer. Blocks
    /// the calling thread; async callers run it on a blocking thread.
    fn settle_marker_within(&self, explicit: bool) -> Result<(), NotMarked> {
        let Some(pool) = self.arc() else {
            return Err(NotMarked::Unreadable);
        };
        let limit = self.effective_check_limit();
        look_within(limit, move || {
            let Some(_turn) = pool.marking.try_lock_for(limit) else {
                return Err(NotMarked::Unreadable);
            };
            #[cfg(test)]
            if let Some(hook) = pool.marker_hook.lock().clone() {
                let root = PathBuf::from(pool.pool_root_path());
                return hook(&root, explicit);
            }
            pool.settle_marker_now(explicit)
        })
        .unwrap_or(Err(NotMarked::Unreadable))
    }

    /// Runs the placement gate's check for `Target::Pool`: refreshes legacy detection, settles the
    /// pool marker within the watchdog window, opens a `RootDir` handle to `<members>`, and
    /// verifies `.pool/.octo-pool` relative to that handle.
    pub async fn check_for_gate(self: &Arc<Self>, tracker: Option<Arc<HandleTracker>>) -> CheckVerdict {
        super::members_place::refresh_legacy().await;
        let members_root = PathBuf::from(self.members_root());
        let pool = Arc::clone(self);
        let members_clone = members_root.clone();
        let outcome = tokio::task::spawn_blocking(move || -> CheckVerdict {
            let limit = pool.effective_check_limit();
            let started = std::time::Instant::now();
            if let Err(not_marked) = pool.settle_marker_within(false) {
                return CheckVerdict::Wait {
                    root: members_clone,
                    line: pool_not_marked_line(&not_marked),
                    ask_proof: false,
                };
            }
            let Some(remaining_limit) = limit.checked_sub(started.elapsed()).filter(|d| !d.is_zero()) else {
                return CheckVerdict::Wait {
                    root: members_clone,
                    line: pool_not_marked_line(&NotMarked::Unreadable),
                    ask_proof: false,
                };
            };
            let members_for_look = members_clone.clone();
            let pool_for_look = Arc::clone(&pool);
            look_within(remaining_limit, move || -> CheckVerdict {
                let open_res = match tracker {
                    Some(t) => RootDir::open_tracked(&members_for_look, t),
                    None => RootDir::open(&members_for_look),
                };
                let root_dir = match open_res {
                    Ok(dir) => Arc::new(dir),
                    Err(err) => {
                        return CheckVerdict::Wait {
                            root: members_for_look,
                            line: format!("{POOL_NOT_READY} ({err})"),
                            ask_proof: false,
                        };
                    }
                };
                #[cfg(test)]
                let hook_active = pool_for_look.marker_hook.lock().is_some();
                #[cfg(not(test))]
                let hook_active = false;
                if !hook_active {
                    let marker_rel = Path::new(POOL_FOLDER).join(POOL_MARKER);
                    let verified = root_dir
                        .read_at(&marker_rel)
                        .ok()
                        .and_then(|bytes| String::from_utf8(bytes).ok())
                        .and_then(|text| token_in(&text))
                        .is_some_and(|token| pool_for_look.marker_token().as_deref() == Some(token.as_str()));
                    if !verified {
                        return CheckVerdict::Wait {
                            root: members_for_look,
                            line: POOL_NOT_READY.to_string(),
                            ask_proof: false,
                        };
                    }
                }
                CheckVerdict::Pass {
                    root: members_for_look,
                    root_dir,
                    ensure_top_dirs: Vec::new(),
                }
            })
            .unwrap_or_else(|| CheckVerdict::Wait {
                root: members_clone,
                line: pool_not_marked_line(&NotMarked::Unreadable),
                ask_proof: false,
            })
        })
        .await;
        match outcome {
            Ok(verdict) => verdict,
            Err(_) => CheckVerdict::Wait {
                root: members_root,
                line: POOL_NOT_READY.to_string(),
                ask_proof: false,
            },
        }
    }

    /// Settles the pool folder's marker ([`Self::settle_marker_now`]) within the folder look
    /// limit. `explicit` is true when Family is being turned on, false at start. Answers why the
    /// folder is not taken for the pool now.
    pub fn mark_when_plainly_ours(&self, explicit: bool) -> Result<(), NotMarked> {
        self.settle_marker_within(explicit)
    }

    /// [`Self::mark_when_plainly_ours`] as Octo starts, saying in the log why the pool folder is
    /// not taken for the pool. Answers whether it is now.
    pub fn keep_marker(&self) -> bool {
        let root = self.pool_root_path();
        match self.mark_when_plainly_ours(false) {
            Ok(()) => true,
            Err(NotMarked::DiskMissing { recorded }) => {
                warn!(
                    "FAMILY {root} has no {POOL_MARKER} file of its own and none of the {recorded} pool files Octo recorded; its disk may not be mounted, so no member download is placed there until it is"
                );
                false
            }
            Err(NotMarked::NoMarker) => {
                warn!(
                    "FAMILY {root} has no {POOL_MARKER} file yet; turn Family on again once its disk is mounted. No member download is placed there until then"
                );
                false
            }
            Err(NotMarked::Unreadable) => {
                warn!(
                    "FAMILY could not read {root}; its disk may not be mounted or may not be answering, so no member download is placed there until it does"
                );
                false
            }
            Err(NotMarked::Io(e)) => {
                warn!("FAMILY could not write {POOL_MARKER} in {root}: {e}");
                false
            }
        }
    }

    /// Whether Navidrome has shown a linked song in a member's library yet.
    pub fn links_seen(&self) -> bool {
        self.mode() == LinkMode::Copy || self.store.link_state().seen
    }

    /// Navidrome showed a linked song in a member's library. Kept, so links are never given up
    /// on after that.
    pub fn confirm_links_seen(&self) {
        self.store.set_link_state(|links| links.seen = true);
    }

    /// Navidrome did not show `user`'s link at `link` in time. Only that one link becomes a
    /// real copy (written beside it first, then put in its place), and their library is scanned
    /// for it. Nothing changes once a link has ever been shown, or for anything but a link.
    /// Answers whether the link became a copy.
    pub async fn copy_unshown_link(&self, user: &str, link: &str) -> bool {
        let parts = self.gate_parts();
        parts
            .gate
            .run_root(|mut unlocked| async move {
                match self
                    .copy_unshown_link_unlocked(&mut unlocked, &GateCancel::none(), user, link)
                    .await
                {
                    PoolMoveOutcome::Done(copied) => copied,
                    _ => false,
                }
            })
            .await
    }

    /// [`Self::copy_unshown_link`] running its own outer loop on `unlocked`.
    pub async fn copy_unshown_link_unlocked(
        &self,
        unlocked: &mut Unlocked,
        cancel: &GateCancel,
        user: &str,
        link: &str,
    ) -> PoolMoveOutcome<bool> {
        let Some(pool_arc) = self.arc() else {
            return PoolMoveOutcome::GateCancelled;
        };
        let parts = self.gate_parts();
        match parts
            .gate
            .outer_loop(
                unlocked,
                TargetSet::both(),
                cancel,
                &mut (),
                |locks, passes, ()| {
                    let pool_arc = Arc::clone(&pool_arc);
                    let user = user.to_string();
                    let link = link.to_string();
                    Box::pin(async move {
                        pool_arc
                            .whole_child(locks, passes, move |pool, lock_only, child_passes| async move {
                                let lref = LocksRef::from_lock_only(&lock_only);
                                pool.copy_unshown_link_in_part(lref, &child_passes, &user, &link)
                                    .await
                            })
                            .await
                    })
                },
            )
            .await
        {
            LoopOutcome::Done(copied) => PoolMoveOutcome::Done(copied),
            LoopOutcome::JudgedError(err) => {
                warn!("FAMILY could not make a copy of {link} for {user}: {err}");
                PoolMoveOutcome::Done(false)
            }
            LoopOutcome::GateClosed(wait) => PoolMoveOutcome::GateClosed(wait),
            LoopOutcome::GateCancelled => PoolMoveOutcome::GateCancelled,
            LoopOutcome::TakenBack => PoolMoveOutcome::TakenBack,
        }
    }

    /// [`Self::copy_unshown_link`] inside an active outer-loop part. The copy is recorded as Octo's
    /// right after it takes the link's place, with nothing in between that can fail, so a stop there
    /// leaves at worst a copy nobody marked, which is kept as the member's own file.
    async fn copy_unshown_link_in_part(
        &self,
        locks: LocksRef<'_>,
        passes: &PassSet,
        user: &str,
        link: &str,
    ) -> Result<bool, Exit> {
        if self.links_seen() {
            return Ok(false);
        }
        let pool_path = self
            .pool_path_of_link(user, link)
            .unwrap_or_else(|| link.to_string());
        let _claim = locks.pool_claim(&[&pool_path]).await;
        let (path, pause, staging, child_passes) = (
            PathBuf::from(link),
            self.copy_pause(),
            self.staging(),
            passes.for_child(),
        );
        let copied = on_disk(move || -> Result<Option<u64>, GatedFsError> {
            if !is_symlink_with_pass(&child_passes, &path)? {
                return Ok(None);
            }
            let size = gated_fs::stat(&child_passes, &path)?.size;
            wait_before_copy(pause);
            copy_staged_with_pass(&child_passes, &staging, &path, &path)?;
            Ok(Some(size))
        })
        .await
        .map_err(|err| Exit::Judge(err.into()))?
        .map_err(Exit::from)?;
        let Some(size) = copied else {
            return Ok(false);
        };
        {
            let _records = self.records.lock();
            self.note_place(&pool_path, &self.member_name(user), AtPlace::Copied);
        }
        if let Some(library_id) = self.family.member(user).and_then(|m| m.personal_library_id) {
            self.index.note_placed(library_id, link, size);
            self.library.trigger_library_scan_of(library_id).await;
        }
        info!("FAMILY Navidrome did not show {user}'s link {link}; it is a copy now");
        Ok(true)
    }

    /// What a finished scan shows of `path` (in `library` when given): Navidrome is asked
    /// whether it is still scanning, and once it says it is not, the index is read again.
    pub async fn after_finished_scan(&self, path: &str, library: Option<i64>) -> ScanCheck {
        match self.library.get_scan_status().await {
            Some(status) if !status.scanning => {}
            _ => return ScanCheck::Unsure,
        }
        if let Err(e) = self.index.refresh().await {
            warn!("FAMILY could not read the library index: {e}");
            return ScanCheck::Unsure;
        }
        match self.shown_at(path, library).await {
            Some(song) => ScanCheck::Shown(song),
            None => ScanCheck::Missed,
        }
    }

    /// A finished scan did not show the link to the pool file `song`, and Navidrome then showed
    /// the copy that took the link's place. Each song counts once. Once
    /// [`UNSHOWN_LINKS_FOR_COPIES`] songs have, with no link ever shown, the members folder is
    /// probed for links again, and only when that probe fails does every member get copies from
    /// now on ([`Self::fall_back_to_copies`]). Answers whether that happened now.
    pub async fn copy_shown_where_link_was_not(&self, song: &str) -> bool {
        let parts = self.gate_parts();
        parts
            .gate
            .run_root(|mut unlocked| async move {
                match self
                    .copy_shown_where_link_was_not_unlocked(&mut unlocked, &GateCancel::none(), song)
                    .await
                {
                    PoolMoveOutcome::Done(fell_back) => fell_back,
                    _ => false,
                }
            })
            .await
    }

    /// [`Self::copy_shown_where_link_was_not`] running its own outer loop on `unlocked`.
    pub async fn copy_shown_where_link_was_not_unlocked(
        &self,
        unlocked: &mut Unlocked,
        cancel: &GateCancel,
        song: &str,
    ) -> PoolMoveOutcome<bool> {
        let Some(pool_arc) = self.arc() else {
            return PoolMoveOutcome::GateCancelled;
        };
        if self.links_seen() {
            return PoolMoveOutcome::Done(false);
        }
        let counted = {
            let _records = self.records.lock();
            let mut counted = false;
            self.store.set_link_state(|links| {
                if links.missed.iter().any(|missed| missed == song) {
                    return;
                }
                links.missed.push(song.to_string());
                if links.missed.len() > MISSED_KEPT {
                    links.missed.remove(0);
                }
                links.unshown = links.unshown.saturating_add(1);
                counted = true;
            });
            counted
        };
        let unshown = self.store.link_state().unshown;
        if !counted || unshown < UNSHOWN_LINKS_FOR_COPIES {
            return PoolMoveOutcome::Done(false);
        }
        let parts = self.gate_parts();
        match parts
            .gate
            .outer_loop(
                unlocked,
                TargetSet::both(),
                cancel,
                &mut (),
                |locks, passes, ()| {
                    let pool_arc = Arc::clone(&pool_arc);
                    Box::pin(async move {
                        pool_arc
                            .whole_child(locks, passes, move |pool, lock_only, child_passes| async move {
                                let lref = LocksRef::from_lock_only(&lock_only);
                                pool.probe_or_fall_back_to_copies_in_part(lref, &child_passes, unshown)
                                    .await
                            })
                            .await
                    })
                },
            )
            .await
        {
            LoopOutcome::Done(fell_back) => PoolMoveOutcome::Done(fell_back),
            LoopOutcome::JudgedError(err) => {
                warn!("FAMILY could not verify link support for {song}: {err}");
                PoolMoveOutcome::Done(false)
            }
            LoopOutcome::GateClosed(wait) => {
                if wait.target == Target::Pool
                    && self.store.list().is_empty()
                    && !Path::new(&self.members_root()).is_dir()
                {
                    let _records = self.records.lock();
                    *self.mode.write() = LinkMode::Copy;
                    self.store.set_link_state(|links| links.copies = true);
                    warn!("FAMILY links do not work for Navidrome here; members get copies from now on");
                    return PoolMoveOutcome::Done(true);
                }
                PoolMoveOutcome::GateClosed(wait)
            }
            LoopOutcome::GateCancelled => PoolMoveOutcome::GateCancelled,
            LoopOutcome::TakenBack => PoolMoveOutcome::TakenBack,
        }
    }

    async fn probe_or_fall_back_to_copies_in_part(
        &self,
        locks: LocksRef<'_>,
        passes: &PassSet,
        unshown: u32,
    ) -> Result<bool, Exit> {
        let root = PathBuf::from(self.members_root());
        let child_passes = passes.for_child();
        let works = on_disk(move || probe_with_pass(&child_passes, &root))
            .await
            .map_err(|err| Exit::Judge(err.into()))?
            .map_err(Exit::from)?;
        if works {
            warn!(
                "FAMILY Navidrome showed copies of {unshown} songs where it did not show their links, but links work in the members folder; members keep getting links"
            );
            return Ok(false);
        }
        self.fall_back_to_copies_in_part(locks, passes).await?;
        Ok(true)
    }

    /// Links do not work here: every member gets real copies from now on (kept across
    /// restarts), and every link made so far becomes a copy, written beside the link before it
    /// takes the link's place. Answers how many links were replaced.
    pub async fn fall_back_to_copies(&self) -> usize {
        let parts = self.gate_parts();
        parts
            .gate
            .run_root(|mut unlocked| async move {
                match self
                    .fall_back_to_copies_unlocked(&mut unlocked, &GateCancel::none())
                    .await
                {
                    PoolMoveOutcome::Done(count) => count,
                    _ => 0,
                }
            })
            .await
    }

    /// [`Self::fall_back_to_copies`] running its own outer loop on `unlocked`.
    pub async fn fall_back_to_copies_unlocked(
        &self,
        unlocked: &mut Unlocked,
        cancel: &GateCancel,
    ) -> PoolMoveOutcome<usize> {
        let Some(pool_arc) = self.arc() else {
            return PoolMoveOutcome::GateCancelled;
        };
        let parts = self.gate_parts();
        match parts
            .gate
            .outer_loop(
                unlocked,
                TargetSet::both(),
                cancel,
                &mut (),
                |locks, passes, ()| {
                    let pool_arc = Arc::clone(&pool_arc);
                    Box::pin(async move {
                        pool_arc
                            .whole_child(locks, passes, move |pool, lock_only, child_passes| async move {
                                let lref = LocksRef::from_lock_only(&lock_only);
                                pool.fall_back_to_copies_in_part(lref, &child_passes).await
                            })
                            .await
                    })
                },
            )
            .await
        {
            LoopOutcome::Done(count) => PoolMoveOutcome::Done(count),
            LoopOutcome::JudgedError(err) => {
                warn!("FAMILY could not finish replacing links with copies: {err}");
                PoolMoveOutcome::Done(0)
            }
            LoopOutcome::GateClosed(wait) => PoolMoveOutcome::GateClosed(wait),
            LoopOutcome::GateCancelled => PoolMoveOutcome::GateCancelled,
            LoopOutcome::TakenBack => PoolMoveOutcome::TakenBack,
        }
    }

    async fn fall_back_to_copies_in_part(
        &self,
        locks: LocksRef<'_>,
        passes: &PassSet,
    ) -> Result<usize, Exit> {
        {
            let _records = self.records.lock();
            *self.mode.write() = LinkMode::Copy;
            self.store.set_link_state(|links| links.copies = true);
        }
        warn!("FAMILY links do not work for Navidrome here; members get copies from now on");
        let mut replaced = 0;
        for listed in self.store.list() {
            let _claim = locks.pool_claim(&[&listed.path]).await;
            let Some(file) = self.store.get(&listed.path) else {
                continue;
            };
            let links: Vec<(String, PathBuf)> = file
                .refs
                .iter()
                .filter_map(|user| Some((user.clone(), PathBuf::from(self.link_path(&file.path, user)?))))
                .collect();
            let (pause, staging, child_passes) = (self.copy_pause(), self.staging(), passes.for_child());
            let (copied, finished) = on_disk(move || {
                let mut copied = Vec::new();
                let finished = links.into_iter().try_for_each(|(user, link)| {
                    if !is_symlink_with_pass(&child_passes, &link)? {
                        return Ok(());
                    }
                    wait_before_copy(pause);
                    match copy_staged_with_pass(&child_passes, &staging, &link, &link) {
                        Ok(()) => copied.push(user),
                        Err(err @ (GatedFsError::Stale(_) | GatedFsError::NeedsGate(_))) => {
                            return Err(err);
                        }
                        Err(err) if is_lost_disk(&err) => return Err(err),
                        Err(e) => {
                            warn!("FAMILY could not make a copy of {}: {e}", link.display());
                        }
                    }
                    Ok(())
                });
                (copied, finished)
            })
            .await
            .map_err(|err| Exit::Judge(err.into()))?;
            {
                let _records = self.records.lock();
                for user in &copied {
                    self.note_place(&file.path, user, AtPlace::Copied);
                }
            }
            finished.map_err(Exit::from)?;
            replaced += copied.len();
        }
        Ok(replaced)
    }

    /// A pool file holding this song: its outside id, then its ISRC, then its artist and title
    /// (one version: a live take is its own song). Only files still on disk count.
    pub async fn find(
        &self,
        outside_key: Option<&str>,
        isrc: Option<&str>,
        artist: &str,
        title: &str,
    ) -> Option<PoolFile> {
        let parts = self.gate_parts();
        let gate = Arc::clone(&parts.gate);
        let pool_arc = self.arc()?;
        let outside_key = outside_key.map(str::to_string);
        let isrc = isrc.map(str::to_string);
        let artist = artist.to_string();
        let title = title.to_string();
        let gate_inner = Arc::clone(&gate);
        gate.run_root(|mut unlocked| async move {
            match gate_inner
                .outer_loop(
                    &mut unlocked,
                    TargetSet::pool(),
                    &GateCancel::none(),
                    &mut (),
                    |_locks, passes, ()| {
                        let pool_arc = Arc::clone(&pool_arc);
                        let outside_key = outside_key.clone();
                        let isrc = isrc.clone();
                        let artist = artist.clone();
                        let title = title.clone();
                        Box::pin(async move {
                            pool_arc
                                .find_in_part(
                                    passes,
                                    outside_key.as_deref(),
                                    isrc.as_deref(),
                                    &artist,
                                    &title,
                                )
                                .await
                        })
                    },
                )
                .await
            {
                LoopOutcome::Done(found) => found,
                _ => None,
            }
        })
        .await
    }

    async fn find_in_part(
        &self,
        passes: &PassSet,
        outside_key: Option<&str>,
        isrc: Option<&str>,
        artist: &str,
        title: &str,
    ) -> Result<Option<PoolFile>, Exit> {
        let mut candidates = Vec::new();
        candidates.extend(outside_key.and_then(|key| self.store.find_by_outside_id(key)));
        candidates.extend(isrc.and_then(|isrc| self.store.find_by_isrc(isrc)));
        let wanted = SongIdentity::match_key(artist, title);
        if !wanted.is_empty() {
            candidates.extend(
                self.store
                    .list()
                    .into_iter()
                    .filter(|file| SongIdentity::match_key(&file.artist, &file.title) == wanted),
            );
        }
        if candidates.is_empty() {
            return Ok(None);
        }
        let child_passes = passes.for_child();
        on_disk(move || -> Result<Option<PoolFile>, GatedFsError> {
            for file in candidates {
                if gated_fs::is_file(&child_passes, &file.path)? {
                    return Ok(Some(file));
                }
            }
            Ok(None)
        })
        .await
        .map_err(|err| Exit::Judge(err.into()))?
        .map_err(Exit::from)
    }

    /// Records a file in the pool (or updates its record).
    pub fn record(&self, file: PoolFile) {
        let _records = self.records.lock();
        // A move of an older file from this path no longer says where this one is.
        self.moves.lock().retain(|moved| moved.from != file.path);
        self.store.upsert(file);
    }

    /// The member named `user`, when their name is one a member's own folder can have. A name
    /// that starts with a dot, or is not one plain folder name, would reach the pool or the
    /// members folder itself, so it never gets a library here.
    fn member_named(&self, user: &str) -> Result<Member, PoolError> {
        self.family
            .member(user)
            .filter(|member| has_valid_folder(&member.username))
            .ok_or_else(|| PoolError::NotMember(user.to_string()))
    }

    /// Whether `user` is a member the pool links files for ([`Self::member_named`]), whether or
    /// not their library is running now.
    pub fn has_member(&self, user: &str) -> bool {
        self.member_named(user).is_ok()
    }

    /// Puts a pool file in `user`'s library: a relative link (or a copy in copy mode), plus the
    /// song's lyrics files and the folder's cover. Records the member's reference, tells the
    /// index the file is there, and starts a scan of their library. Doing it twice changes
    /// nothing. Answers the link's path.
    pub async fn link(&self, pool_path: &str, user: &str) -> Result<String, PoolError> {
        let parts = self.gate_parts();
        parts
            .gate
            .run_root(|mut unlocked| async move {
                flatten_pool_result(
                    self.link_unlocked(&mut unlocked, &GateCancel::none(), pool_path, user)
                        .await,
                )
            })
            .await
    }

    /// [`Self::link`] running its own outer loop on `unlocked`.
    pub async fn link_unlocked(
        &self,
        unlocked: &mut Unlocked,
        cancel: &GateCancel,
        pool_path: &str,
        user: &str,
    ) -> PoolMoveOutcome<Result<String, PoolError>> {
        let _ = self.library.await_loaded(unlocked).await;
        let Some(pool_arc) = self.arc() else {
            return PoolMoveOutcome::GateCancelled;
        };
        let parts = self.gate_parts();
        let outcome = parts
            .gate
            .outer_loop(
                unlocked,
                TargetSet::both(),
                cancel,
                &mut (),
                |locks, passes, ()| {
                    let pool_arc = Arc::clone(&pool_arc);
                    let pool_path = pool_path.to_string();
                    let user = user.to_string();
                    Box::pin(async move {
                        pool_arc
                            .whole_child(locks, passes, move |pool, lock_only, child_passes| async move {
                                let lref = LocksRef::from_lock_only(&lock_only);
                                let _claim = lref.pool_claim(&[&pool_path]).await;
                                pool.link_claimed_in_part(&child_passes, &pool_path, &user).await
                            })
                            .await
                    })
                },
            )
            .await;
        outcome_of_result(outcome)
    }

    /// [`Self::link`] for a change that holds the file's claim and gate passes already. A copy made
    /// before a later step failed is recorded too: the next try finds it there and could not tell it
    /// from the member's own file.
    async fn link_claimed_in_part(
        &self,
        passes: &PassSet,
        pool_path: &str,
        user: &str,
    ) -> Result<Result<String, PoolError>, Exit> {
        let member = match self.member_named(user) {
            Ok(member) => member,
            Err(err) => return Ok(Err(err)),
        };
        let places = self.places();
        let Some(relative) = places.relative(pool_path) else {
            return Ok(Err(PoolError::NotInPool(pool_path.to_string())));
        };
        let link = places.under(&member.username, &relative);
        let mode = self.mode();
        let (at, made) = {
            let (name, path, link, child_passes) = (
                member.username.clone(),
                pool_path.to_string(),
                link.clone(),
                passes.for_child(),
            );
            on_disk(move || {
                let mut at = AtPlace::Already;
                let made = (|| -> Result<Option<u64>, GatedFsError> {
                    if !gated_fs::is_file(&child_passes, &path)? {
                        return Ok(None);
                    }
                    at = make_link_with_pass(&child_passes, &places.staging, mode, &path, &link, &relative)?;
                    for companion in companions_with_pass(&child_passes, &path)? {
                        let Some(companion_relative) = places.relative(&companion) else {
                            continue;
                        };
                        let companion_link = places.under(&name, &companion_relative);
                        match make_link_with_pass(
                            &child_passes,
                            &places.staging,
                            mode,
                            &companion,
                            &companion_link,
                            &companion_relative,
                        ) {
                            Ok(_) => {}
                            Err(err @ (GatedFsError::Stale(_) | GatedFsError::NeedsGate(_))) => {
                                return Err(err);
                            }
                            Err(err) if is_lost_disk(&err) => return Err(err),
                            Err(e) => {
                                warn!("FAMILY could not give {name} {companion}: {e}");
                            }
                        }
                    }
                    let size = gated_fs::stat(&child_passes, &path)?.size;
                    Ok(Some(size))
                })();
                (at, made)
            })
            .await
            .map_err(|err| Exit::Judge(err.into()))?
        };
        let size = match made {
            Ok(Some(size)) => size,
            Ok(None) => return Ok(Err(PoolError::NotInPool(pool_path.to_string()))),
            Err(err) => {
                if at == AtPlace::Copied {
                    let _records = self.records.lock();
                    self.store.add_ref(pool_path, &member.username);
                    self.note_place(pool_path, &member.username, at);
                }
                return Err(Exit::from(err));
            }
        };
        {
            let _records = self.records.lock();
            if self.store.get(pool_path).is_none() {
                self.store.upsert(unrecorded_file(pool_path, size, Vec::new()));
            }
            self.store.add_ref(pool_path, &member.username);
            self.note_place(pool_path, &member.username, at);
        }
        // Removing a member takes them out of the family, then lets go of every pool file still
        // recorded for them. A member taken out while this link was being made is seen here, and
        // gets nothing: either way no link is left for someone who is gone.
        if self.family.member(&member.username).is_none() {
            self.remove_link_claimed_in_part(passes, pool_path, &member.username)
                .await?;
            let left = {
                let _records = self.records.lock();
                self.store.remove_ref(pool_path, &member.username)
            };
            if left.is_none_or(|left| left == 0) {
                self.gc_claimed_in_part(passes, pool_path).await?;
            }
            return Ok(Err(PoolError::NotMember(member.username)));
        }
        if let Some(library_id) = member.personal_library_id {
            self.index.note_placed(library_id, &link, size);
            self.library.trigger_library_scan_of(library_id).await;
        }
        Ok(Ok(link))
    }

    /// Takes a pool file out of `user`'s library and drops their reference; the file goes to
    /// the trash once nobody has it.
    pub async fn unlink(&self, pool_path: &str, user: &str) -> Result<(), PoolError> {
        self.unlink_if_present(pool_path, user).await.map(|_| ())
    }

    /// Takes a pool file out of `user`'s library under the placement gate, answering `true` when
    /// either the member's link existed on disk or the pool store held a record for `pool_path`,
    /// and `false` when neither was present.
    pub async fn unlink_if_present(&self, pool_path: &str, user: &str) -> Result<bool, PoolError> {
        let parts = self.gate_parts();
        parts
            .gate
            .run_root(|mut unlocked| async move {
                flatten_pool_result(
                    self.unlink_if_present_unlocked(&mut unlocked, &GateCancel::none(), pool_path, user)
                        .await,
                )
            })
            .await
    }

    /// [`Self::unlink`] running its own outer loop on `unlocked`.
    pub async fn unlink_unlocked(
        &self,
        unlocked: &mut Unlocked,
        cancel: &GateCancel,
        pool_path: &str,
        user: &str,
    ) -> PoolMoveOutcome<Result<(), PoolError>> {
        match self
            .unlink_if_present_unlocked(unlocked, cancel, pool_path, user)
            .await
        {
            PoolMoveOutcome::Done(result) => PoolMoveOutcome::Done(result.map(|_| ())),
            PoolMoveOutcome::GateClosed(wait) => PoolMoveOutcome::GateClosed(wait),
            PoolMoveOutcome::GateCancelled => PoolMoveOutcome::GateCancelled,
            PoolMoveOutcome::TakenBack => PoolMoveOutcome::TakenBack,
        }
    }

    /// [`Self::unlink_if_present`] running its own outer loop on `unlocked`.
    pub async fn unlink_if_present_unlocked(
        &self,
        unlocked: &mut Unlocked,
        cancel: &GateCancel,
        pool_path: &str,
        user: &str,
    ) -> PoolMoveOutcome<Result<bool, PoolError>> {
        let member = match self.member_named(user) {
            Ok(member) => member,
            Err(err) => return PoolMoveOutcome::Done(Err(err)),
        };
        let _ = self.library.await_loaded(unlocked).await;
        let Some(pool_arc) = self.arc() else {
            return PoolMoveOutcome::GateCancelled;
        };
        let parts = self.gate_parts();
        let outcome = parts
            .gate
            .outer_loop(
                unlocked,
                TargetSet::pool(),
                cancel,
                &mut (),
                |locks, passes, ()| {
                    let pool_arc = Arc::clone(&pool_arc);
                    let pool_path = pool_path.to_string();
                    let member = member.clone();
                    Box::pin(async move {
                        pool_arc
                            .whole_child(locks, passes, move |pool, lock_only, child_passes| async move {
                                let lref = LocksRef::from_lock_only(&lock_only);
                                let existed = pool
                                    .unlink_in_part(lref, &child_passes, &pool_path, &member)
                                    .await?;
                                Ok(Ok(existed))
                            })
                            .await
                    })
                },
            )
            .await;
        outcome_of_result(outcome)
    }

    async fn unlink_in_part(
        &self,
        locks: LocksRef<'_>,
        passes: &PassSet,
        pool_path: &str,
        member: &Member,
    ) -> Result<bool, Exit> {
        let _claim = locks.pool_claim(&[pool_path]).await;
        let link_existed = self
            .remove_link_if_present_claimed_in_part(passes, pool_path, &member.username)
            .await?;
        let (had_record, left) = {
            let _records = self.records.lock();
            let had_record = self.store.get(pool_path).is_some();
            let left = self.store.remove_ref(pool_path, &member.username);
            (had_record, left)
        };
        if !link_existed && !had_record {
            return Ok(false);
        }
        if left.is_none_or(|left| left == 0) {
            self.gc_claimed_in_part(passes, pool_path).await?;
        }
        if let Some(library_id) = member.personal_library_id {
            self.library.trigger_library_scan_of(library_id).await;
        }
        Ok(true)
    }

    /// Lets go of a download that landed for `user` after they stopped wanting it (their
    /// request was closed while it was on its way, as they left the family, or it could not be
    /// put in their library): their link and their reference go, and the file goes to the
    /// trash when nobody else has it. Whether or not they are still a member.
    pub async fn let_go(&self, pool_path: &str, user: &str) {
        let parts = self.gate_parts();
        parts
            .gate
            .run_root(|mut unlocked| async move {
                let _ = self
                    .let_go_unlocked(&mut unlocked, &GateCancel::none(), pool_path, user)
                    .await;
            })
            .await;
    }

    /// [`Self::let_go`] running its own outer loop on `unlocked`.
    pub async fn let_go_unlocked(
        &self,
        unlocked: &mut Unlocked,
        cancel: &GateCancel,
        pool_path: &str,
        user: &str,
    ) -> PoolMoveOutcome<()> {
        if self.relative_in_pool(pool_path).is_none() {
            return PoolMoveOutcome::Done(());
        }
        let _ = self.library.await_loaded(unlocked).await;
        let name = self.member_name(user);
        let Some(pool_arc) = self.arc() else {
            return PoolMoveOutcome::GateCancelled;
        };
        let parts = self.gate_parts();
        match parts
            .gate
            .outer_loop(
                unlocked,
                TargetSet::pool(),
                cancel,
                &mut (),
                |locks, passes, ()| {
                    let pool_arc = Arc::clone(&pool_arc);
                    let pool_path = pool_path.to_string();
                    let name = name.clone();
                    Box::pin(async move {
                        pool_arc
                            .whole_child(locks, passes, move |pool, lock_only, child_passes| async move {
                                let lref = LocksRef::from_lock_only(&lock_only);
                                pool.let_go_in_part(lref, &child_passes, &pool_path, &name).await
                            })
                            .await
                    })
                },
            )
            .await
        {
            LoopOutcome::Done(()) => PoolMoveOutcome::Done(()),
            LoopOutcome::JudgedError(err) => {
                warn!("FAMILY could not let go of {pool_path} for {name}: {err}");
                PoolMoveOutcome::Done(())
            }
            LoopOutcome::GateClosed(wait) => PoolMoveOutcome::GateClosed(wait),
            LoopOutcome::GateCancelled => PoolMoveOutcome::GateCancelled,
            LoopOutcome::TakenBack => PoolMoveOutcome::TakenBack,
        }
    }

    async fn let_go_in_part(
        &self,
        locks: LocksRef<'_>,
        passes: &PassSet,
        pool_path: &str,
        name: &str,
    ) -> Result<(), Exit> {
        let _claim = locks.pool_claim(&[pool_path]).await;
        if has_valid_folder(name) {
            self.remove_link_claimed_in_part(passes, pool_path, name).await?;
        }
        let left = {
            let _records = self.records.lock();
            self.store.remove_ref(pool_path, name)
        };
        if left.is_none_or(|left| left == 0) {
            self.gc_claimed_in_part(passes, pool_path).await?;
        }
        info!("FAMILY let go of {pool_path} for {name}, who no longer wants it");
        Ok(())
    }

    /// Removes `name`'s link to a pool file (with its companions' links and any folders left
    /// empty), on a blocking thread under `passes`.
    async fn remove_link_claimed_in_part(
        &self,
        passes: &PassSet,
        pool_path: &str,
        name: &str,
    ) -> Result<(), Exit> {
        self.remove_link_if_present_claimed_in_part(passes, pool_path, name)
            .await
            .map(|_| ())
    }

    async fn remove_link_if_present_claimed_in_part(
        &self,
        passes: &PassSet,
        pool_path: &str,
        name: &str,
    ) -> Result<bool, Exit> {
        let copy_file = self.copy_quarantine_for(pool_path, name);
        let (places, name, path, child_passes) = (
            self.places(),
            name.to_string(),
            pool_path.to_string(),
            passes.for_child(),
        );
        on_disk(move || -> Result<bool, GatedFsError> {
            let companions = companions_with_pass(&child_passes, &path)?;
            remove_member_link_if_present_with_pass(
                &child_passes,
                &places,
                &name,
                &path,
                &companions,
                &copy_file,
            )
        })
        .await
        .map_err(|err| Exit::Judge(err.into()))?
        .map_err(Exit::from)
    }

    /// Forgets pool files that are no longer on disk (someone deleted one by hand): each
    /// member's link to it goes, and their library is scanned. Sweeps run at most every
    /// [`SWEEP_SPACING`], and a file goes only when a sweep at least that long after the one
    /// that first missed it misses it still. Nothing goes while the pool folder's marker does
    /// not carry the token Octo keeps for it (a members disk that is not mounted looks like every
    /// file gone, and a download onto its empty mount point makes the folder look alive), and a
    /// file counts as missing only when looking at it answers "not found". Time is read from the
    /// steady clock, so a wall clock set back or forward changes nothing. Answers how many
    /// files went.
    pub async fn sweep_dangling(&self) -> usize {
        let parts = self.gate_parts();
        parts
            .gate
            .run_root(|mut unlocked| async move {
                match self
                    .sweep_dangling_unlocked(&mut unlocked, &GateCancel::none())
                    .await
                {
                    PoolMoveOutcome::Done(count) => count,
                    _ => 0,
                }
            })
            .await
    }

    /// [`Self::sweep_dangling`] running its own outer loop on `unlocked`.
    pub async fn sweep_dangling_unlocked(
        &self,
        unlocked: &mut Unlocked,
        cancel: &GateCancel,
    ) -> PoolMoveOutcome<usize> {
        let _ = self.library.await_loaded(unlocked).await;
        let Some(pool_arc) = self.arc() else {
            return PoolMoveOutcome::GateCancelled;
        };
        let parts = self.gate_parts();
        match parts
            .gate
            .outer_loop(
                unlocked,
                TargetSet::pool(),
                cancel,
                &mut (),
                |locks, passes, ()| {
                    let pool_arc = Arc::clone(&pool_arc);
                    Box::pin(async move {
                        pool_arc
                            .whole_child(locks, passes, move |pool, lock_only, child_passes| async move {
                                let lref = LocksRef::from_lock_only(&lock_only);
                                pool.sweep_dangling_in_part(lref, &child_passes).await
                            })
                            .await
                    })
                },
            )
            .await
        {
            LoopOutcome::Done(count) => PoolMoveOutcome::Done(count),
            LoopOutcome::JudgedError(err) => {
                warn!("FAMILY could not finish dangling sweep: {err}");
                PoolMoveOutcome::Done(0)
            }
            LoopOutcome::GateClosed(wait) => PoolMoveOutcome::GateClosed(wait),
            LoopOutcome::GateCancelled => PoolMoveOutcome::GateCancelled,
            LoopOutcome::TakenBack => PoolMoveOutcome::TakenBack,
        }
    }

    /// [`Self::sweep_dangling`] inside an active outer-loop part.
    async fn sweep_dangling_in_part(&self, locks: LocksRef<'_>, passes: &PassSet) -> Result<usize, Exit> {
        let (now, wall) = (self.steady_now(), self.now());
        {
            let mut last = self.last_sweep.lock();
            if last.is_some_and(|at| now.saturating_sub(at) < SWEEP_SPACING) {
                return Ok(0);
            }
            *last = Some(now);
        }
        #[cfg(test)]
        self.sweeps_run.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let recorded = self.store.list();
        if recorded.is_empty() {
            self.misses.lock().clear();
            return Ok(0);
        }
        let root = self.pool_root_path();
        let paths: Vec<String> = recorded.into_iter().map(|file| file.path).collect();
        let checked = {
            let (root, stored, child_passes) = (root.clone(), self.marker_token(), passes.for_child());
            on_disk(move || -> Result<Option<HashSet<String>>, GatedFsError> {
                if !marked_with_pass(&child_passes, Path::new(&root), stored.as_deref())? {
                    return Ok(None);
                }
                let mut missing = HashSet::new();
                for path in paths {
                    match gated_fs::stat(&child_passes, &path) {
                        Ok(_) => {}
                        Err(err) if err.is_not_found() => {
                            missing.insert(path);
                        }
                        Err(err @ (GatedFsError::Stale(_) | GatedFsError::NeedsGate(_))) => {
                            return Err(err);
                        }
                        Err(err) if is_lost_disk(&err) => return Err(err),
                        Err(_) => {}
                    }
                }
                Ok(Some(missing))
            })
            .await
            .map_err(|err| Exit::Judge(err.into()))?
            .map_err(Exit::from)?
        };
        let Some(missing) = checked else {
            warn!(
                "FAMILY the pool folder {root} does not carry Octo's {POOL_MARKER} token (its disk may not be mounted); its records are kept as they are"
            );
            self.misses.lock().clear();
            return Ok(0);
        };
        let gone: Vec<(String, Miss)> = {
            let mut misses = self.misses.lock();
            misses.retain(|path, _| missing.contains(path));
            let mut gone = Vec::new();
            for path in missing {
                match misses.get(&path) {
                    Some(first) if now.saturating_sub(first.since) >= SWEEP_SPACING => {
                        gone.push((path, *first));
                    }
                    Some(_) => {}
                    None => {
                        misses.insert(path, Miss { since: now, at: wall });
                    }
                }
            }
            gone
        };
        let mut count = 0;
        for (path, first) in gone {
            let _claim = locks.pool_claim(&[&path]).await;
            self.misses.lock().remove(&path);
            let Some(file) = self.store.get(&path) else {
                continue;
            };
            let still_missing = {
                let (path, root, stored, child_passes) = (
                    path.clone(),
                    self.pool_root_path(),
                    self.marker_token(),
                    passes.for_child(),
                );
                on_disk(move || -> Result<bool, GatedFsError> {
                    if !marked_with_pass(&child_passes, Path::new(&root), stored.as_deref())? {
                        return Ok(false);
                    }
                    match gated_fs::stat(&child_passes, &path) {
                        Ok(_) => Ok(false),
                        Err(err) if err.is_not_found() => Ok(true),
                        Err(err @ (GatedFsError::Stale(_) | GatedFsError::NeedsGate(_))) => Err(err),
                        Err(err) if is_lost_disk(&err) => Err(err),
                        Err(_) => Ok(false),
                    }
                })
                .await
                .map_err(|err| Exit::Judge(err.into()))?
                .map_err(Exit::from)?
            };
            if !still_missing {
                continue;
            }
            for user in &file.refs {
                let (places, name, pool_path, child_passes) = (
                    self.places(),
                    self.member_name(user),
                    path.clone(),
                    passes.for_child(),
                );
                on_disk(move || {
                    remove_member_link_with_pass(
                        &child_passes,
                        &places,
                        &name,
                        &pool_path,
                        &[],
                        &CopyMemberFile::Keep,
                    )
                })
                .await
                .map_err(|err| Exit::Judge(err.into()))?
                .map_err(Exit::from)?;
                if let Some(library_id) = self.family.member(user).and_then(|m| m.personal_library_id) {
                    self.library.trigger_library_scan_of(library_id).await;
                }
            }
            {
                let _records = self.records.lock();
                self.store.remove(&path);
            }
            if let Err(e) = self.library.forget_mapping_with_pass(&path, passes).await {
                if let Some(fs_err) = e.downcast_ref::<GatedFsError>()
                    && matches!(fs_err, GatedFsError::Stale(_) | GatedFsError::NeedsGate(_))
                {
                    return Err(exit_from_anyhow(e));
                }
                warn!("FAMILY could not forget {path}'s mapping: {e}");
            }
            warn!(
                "FAMILY {path} is gone from the pool (missing since {}); removed the links of {}",
                first.at.to_rfc3339(),
                file.refs.join(", ")
            );
            count += 1;
        }
        Ok(count)
    }

    /// Sends a pool file nobody links any more to the trash (kept as long as library actions
    /// keep removed songs), with its lyrics files. A file a member's library still links on
    /// disk is never trashed, whatever the record says: the record learns of them again.
    /// True when it went.
    pub async fn gc(&self, pool_path: &str) -> bool {
        let parts = self.gate_parts();
        parts
            .gate
            .run_root(|mut unlocked| async move {
                match self
                    .gc_unlocked(&mut unlocked, &GateCancel::none(), pool_path)
                    .await
                {
                    PoolMoveOutcome::Done(gone) => gone,
                    _ => false,
                }
            })
            .await
    }

    /// [`Self::gc`] running its own outer loop on `unlocked`.
    pub async fn gc_unlocked(
        &self,
        unlocked: &mut Unlocked,
        cancel: &GateCancel,
        pool_path: &str,
    ) -> PoolMoveOutcome<bool> {
        let _ = self.library.await_loaded(unlocked).await;
        let Some(pool_arc) = self.arc() else {
            return PoolMoveOutcome::GateCancelled;
        };
        let parts = self.gate_parts();
        match parts
            .gate
            .outer_loop(
                unlocked,
                TargetSet::pool(),
                cancel,
                &mut (),
                |locks, passes, ()| {
                    let pool_arc = Arc::clone(&pool_arc);
                    let pool_path = pool_path.to_string();
                    Box::pin(async move {
                        pool_arc
                            .whole_child(locks, passes, move |pool, lock_only, child_passes| async move {
                                let lref = LocksRef::from_lock_only(&lock_only);
                                let _claim = lref.pool_claim(&[&pool_path]).await;
                                pool.gc_claimed_in_part(&child_passes, &pool_path).await
                            })
                            .await
                    })
                },
            )
            .await
        {
            LoopOutcome::Done(gone) => PoolMoveOutcome::Done(gone),
            LoopOutcome::JudgedError(err) => {
                warn!("FAMILY could not tidy {pool_path} away: {err}");
                PoolMoveOutcome::Done(false)
            }
            LoopOutcome::GateClosed(wait) => PoolMoveOutcome::GateClosed(wait),
            LoopOutcome::GateCancelled => PoolMoveOutcome::GateCancelled,
            LoopOutcome::TakenBack => PoolMoveOutcome::TakenBack,
        }
    }

    /// [`Self::gc`] for a change that holds the file's claim and gate passes already.
    async fn gc_claimed_in_part(&self, passes: &PassSet, pool_path: &str) -> Result<bool, Exit> {
        if self
            .store
            .get(pool_path)
            .is_some_and(|file| !file.refs.is_empty())
        {
            return Ok(false);
        }
        let names: Vec<String> = self
            .family
            .members()
            .into_iter()
            .map(|member| member.username)
            .filter(|name| has_valid_folder(name))
            .collect();
        let recorded = self.store.get(pool_path).is_some();
        let mode = self.mode();
        let (places, path, quarantine, child_passes) = (
            self.places(),
            pool_path.to_string(),
            Arc::clone(&self.quarantine),
            passes.for_child(),
        );
        let outcome = on_disk(move || {
            trash_unless_linked_with_pass(&child_passes, &places, &names, &path, &quarantine, mode, recorded)
        })
        .await
        .map_err(|err| Exit::Judge(err.into()))?
        .map_err(Exit::from)?;
        match outcome {
            Trashing::Held { holders, size } => {
                {
                    let _records = self.records.lock();
                    self.restore_refs(pool_path, &holders, size);
                }
                warn!(
                    "FAMILY {pool_path} had no record of who has it, but {} still do; it stays",
                    holders.join(", ")
                );
                Ok(false)
            }
            Trashing::Gone => {
                {
                    let _records = self.records.lock();
                    self.store.remove(pool_path);
                }
                if let Err(e) = self.library.forget_mapping_with_pass(pool_path, passes).await {
                    if let Some(fs_err) = e.downcast_ref::<GatedFsError>()
                        && matches!(fs_err, GatedFsError::Stale(_) | GatedFsError::NeedsGate(_))
                    {
                        return Err(exit_from_anyhow(e));
                    }
                    warn!("FAMILY could not forget {pool_path}'s mapping: {e}");
                }
                Ok(true)
            }
            Trashing::Stayed => Ok(false),
        }
    }

    /// Records `holders` as linking a pool file, recording the file first when it is not.
    fn restore_refs(&self, pool_path: &str, holders: &[String], size: u64) {
        if self.store.get(pool_path).is_none() {
            self.store
                .upsert(unrecorded_file(pool_path, size, holders.to_vec()));
            return;
        }
        for holder in holders {
            self.store.add_ref(pool_path, holder);
        }
    }

    /// Reads, from Navidrome, whether each of `users` has starred the song their own copy at
    /// `pool_path` is in their library.
    async fn stars_before(&self, pool_path: &str, users: &[String]) -> Vec<StarBefore> {
        let mut read = Vec::new();
        for user in users {
            let Some(link) = self.link_path(pool_path, user) else {
                continue;
            };
            let old_id = self.index.find_by_path(&link).map(|s| s.id);
            let (starred, album_starred) = match &old_id {
                Some(id) => (
                    self.stars.is_starred(user, id).await,
                    self.stars.album_starred(user, id).await,
                ),
                None => (false, false),
            };
            read.push(StarBefore {
                user: user.clone(),
                old_id,
                starred,
                album_starred,
            });
        }
        read
    }

    /// A better copy of a song replaces `old_path` for everyone who has it: each member's link
    /// moves to `new_path`, the old file goes to the trash, and their stars and family playlist
    /// entries follow the song once the index finds it again. Answers the members moved.
    pub async fn repoint(&self, old_path: &str, new_path: &str) -> Vec<String> {
        let parts = self.gate_parts();
        parts
            .gate
            .run_root(|mut unlocked| async move {
                match self
                    .repoint_unlocked(&mut unlocked, &GateCancel::none(), old_path, new_path)
                    .await
                {
                    PoolMoveOutcome::Done(moved) => moved,
                    _ => Vec::new(),
                }
            })
            .await
    }

    /// [`Self::repoint`] running its own outer loop on `unlocked`.
    pub async fn repoint_unlocked(
        &self,
        unlocked: &mut Unlocked,
        cancel: &GateCancel,
        old_path: &str,
        new_path: &str,
    ) -> PoolMoveOutcome<Vec<String>> {
        let _ = self.library.await_loaded(unlocked).await;
        let Some(pool_arc) = self.arc() else {
            return PoolMoveOutcome::GateCancelled;
        };
        let parts = self.gate_parts();
        match parts
            .gate
            .outer_loop(
                unlocked,
                TargetSet::both(),
                cancel,
                &mut (),
                |locks, passes, ()| {
                    let pool_arc = Arc::clone(&pool_arc);
                    let old_path = old_path.to_string();
                    let new_path = new_path.to_string();
                    Box::pin(async move {
                        pool_arc
                            .whole_child(locks, passes, move |pool, lock_only, child_passes| async move {
                                let lref = LocksRef::from_lock_only(&lock_only);
                                let _claim = lref.pool_claim(&[&old_path, &new_path]).await;
                                pool.repoint_claimed_in_part(&child_passes, &old_path, &new_path, None)
                                    .await
                            })
                            .await
                    })
                },
            )
            .await
        {
            LoopOutcome::Done(moved) => PoolMoveOutcome::Done(moved),
            LoopOutcome::JudgedError(err) => {
                warn!("FAMILY could not move holders from {old_path} to {new_path}: {err}");
                PoolMoveOutcome::Done(Vec::new())
            }
            LoopOutcome::GateClosed(wait) => PoolMoveOutcome::GateClosed(wait),
            LoopOutcome::GateCancelled => PoolMoveOutcome::GateCancelled,
            LoopOutcome::TakenBack => PoolMoveOutcome::TakenBack,
        }
    }

    /// [`Self::repoint`] for a change that holds both files' claims and gate passes already.
    async fn repoint_claimed_in_part(
        &self,
        passes: &PassSet,
        old_path: &str,
        new_path: &str,
        only: Option<&[String]>,
    ) -> Result<Vec<String>, Exit> {
        if old_path == new_path {
            return Ok(Vec::new());
        }
        let Some(old) = self.store.get(old_path) else {
            return Ok(Vec::new());
        };
        let moving: Vec<String> = old
            .refs
            .iter()
            .filter(|user| only.is_none_or(|only| only.iter().any(|member| eq_ignore_case(member, user))))
            .cloned()
            .collect();
        let mut remaps = Vec::new();
        let mut moved = Vec::new();
        for before in self.stars_before(old_path, &moving).await {
            let Some(new_link) = self.link_path(new_path, &before.user) else {
                continue;
            };
            // Recorded before the new link appears, so the member's song keeps its id. An exit
            // below leaves it unsettled, and the library settles it from the disk before its
            // next pass.
            let begun = match (self.known.get(), self.link_path(old_path, &before.user)) {
                (Some(known), Some(old_link)) => {
                    known
                        .begin(&[PathBuf::from(old_link)], Path::new(&new_link))
                        .await
                }
                _ => None,
            };
            match self.link_claimed_in_part(passes, new_path, &before.user).await? {
                Ok(_) => {
                    let name = self.member_name(&before.user);
                    self.remove_link_claimed_in_part(passes, old_path, &name).await?;
                    if let Some(begun) = begun {
                        begun.landed().await;
                    }
                    {
                        let _records = self.records.lock();
                        self.store.remove_ref(old_path, &before.user);
                    }
                    moved.push(before.user.clone());
                    remaps.push(Remap {
                        scope: format!("Personal:{}", before.user),
                        user: before.user,
                        old_id: before.old_id,
                        starred: before.starred,
                        album_starred: before.album_starred,
                        new_path: new_link,
                    });
                }
                Err(e) => {
                    if let Some(begun) = begun {
                        begun.failed().await;
                    }
                    warn!(
                        "FAMILY could not move {} to the better copy {new_path}: {e}",
                        before.user
                    );
                }
            }
        }
        if only.is_some() && self.store.get(old_path).is_some_and(|file| !file.refs.is_empty()) {
            info!(
                "FAMILY {} moved from {old_path} to the better copy {new_path}; everyone else keeps {old_path}",
                moved.join(", ")
            );
            self.carry_over(remaps);
            return Ok(moved);
        }
        // Whoever bettered the copy is recorded too, so the store follows the outside ids.
        {
            let _records = self.records.lock();
            if let Some(mut better) = self.store.get(new_path) {
                for id in old.outside_ids {
                    if !better.outside_ids.contains(&id) {
                        better.outside_ids.push(id);
                    }
                }
                if better.isrc.is_none() {
                    better.isrc = old.isrc;
                }
                self.store.upsert(better);
            }
        }
        self.gc_claimed_in_part(passes, old_path).await?;
        info!(
            "FAMILY {} moved from {old_path} to the better copy {new_path}",
            moved.join(", ")
        );
        self.carry_over(remaps);
        Ok(moved)
    }

    /// The shared library wants a pool song: the file moves into the shared library's layout,
    /// every member's link goes (they see it there now), and their stars and family playlist
    /// entries follow the song. Still one file. A member who cannot see that shared library
    /// keeps their link, and the pool keeps the file for them: then the shared library gets a
    /// copy. Answers its new path.
    pub async fn promote(&self, pool_path: &str) -> Result<String, PoolError> {
        let parts = self.gate_parts();
        parts
            .gate
            .run_root(|mut unlocked| async move {
                flatten_pool_result(
                    self.promote_unlocked(&mut unlocked, &GateCancel::none(), pool_path)
                        .await,
                )
            })
            .await
    }

    /// [`Self::promote`] running its own outer loop on `unlocked`.
    pub async fn promote_unlocked(
        &self,
        unlocked: &mut Unlocked,
        cancel: &GateCancel,
        pool_path: &str,
    ) -> PoolMoveOutcome<Result<String, PoolError>> {
        let _ = self.library.await_loaded(unlocked).await;
        let Some(pool_arc) = self.arc() else {
            return PoolMoveOutcome::GateCancelled;
        };
        let parts = self.gate_parts();
        let outcome = parts
            .gate
            .outer_loop(
                unlocked,
                TargetSet::both(),
                cancel,
                &mut (),
                |locks, passes, ()| {
                    let pool_arc = Arc::clone(&pool_arc);
                    let pool_path = pool_path.to_string();
                    Box::pin(async move {
                        pool_arc
                            .whole_child(locks, passes, move |pool, lock_only, child_passes| async move {
                                let lref = LocksRef::from_lock_only(&lock_only);
                                let _claim = lref.pool_claim(&[&pool_path]).await;
                                pool.promote_claimed_in_part(lref, &child_passes, &pool_path, None)
                                    .await
                            })
                            .await
                    })
                },
            )
            .await;
        outcome_of_result(outcome)
    }

    /// A song the owner already has a copy of at `path`, as the owner may have it: a pool file
    /// (with Family on or off) moves into the shared library like [`Self::promote`], still one
    /// file, and the answer is where it is now; any other file is the answer as it is. None
    /// when a pool file could not be moved: the pool is never the owner's copy.
    pub async fn for_owner(&self, path: &str) -> Option<String> {
        if self.relative_in_pool(path).is_none() {
            return Some(path.to_string());
        }
        let parts = self.gate_parts();
        parts
            .gate
            .run_root(|mut unlocked| async move {
                match self
                    .for_owner_unlocked(&mut unlocked, &GateCancel::none(), path)
                    .await
                {
                    PoolMoveOutcome::Done(moved) => moved,
                    _ => None,
                }
            })
            .await
    }

    /// [`Self::for_owner`] running its own outer loop on `unlocked`.
    pub async fn for_owner_unlocked(
        &self,
        unlocked: &mut Unlocked,
        cancel: &GateCancel,
        path: &str,
    ) -> PoolMoveOutcome<Option<String>> {
        if self.relative_in_pool(path).is_none() {
            return PoolMoveOutcome::Done(Some(path.to_string()));
        }
        let _ = self.library.await_loaded(unlocked).await;
        let Some(pool_arc) = self.arc() else {
            return PoolMoveOutcome::GateCancelled;
        };
        let parts = self.gate_parts();
        match parts
            .gate
            .outer_loop(
                unlocked,
                TargetSet::both(),
                cancel,
                &mut (),
                |locks, passes, ()| {
                    let pool_arc = Arc::clone(&pool_arc);
                    let path = path.to_string();
                    Box::pin(async move { pool_arc.for_owner_in_part(locks, passes, &path).await })
                },
            )
            .await
        {
            LoopOutcome::Done(moved) => PoolMoveOutcome::Done(moved),
            LoopOutcome::JudgedError(err) => {
                warn!("FAMILY could not move {path} into the shared library for the owner: {err}");
                PoolMoveOutcome::Done(None)
            }
            LoopOutcome::GateClosed(wait) => PoolMoveOutcome::GateClosed(wait),
            LoopOutcome::GateCancelled => PoolMoveOutcome::GateCancelled,
            LoopOutcome::TakenBack => PoolMoveOutcome::TakenBack,
        }
    }

    async fn for_owner_in_part(
        &self,
        locks: LocksRef<'_>,
        passes: &PassSet,
        path: &str,
    ) -> Result<Option<String>, Exit> {
        if self.relative_in_pool(path).is_none() {
            return Ok(Some(path.to_string()));
        }
        let path = path.to_string();
        self.whole_child(locks, passes, move |pool, lock_only, child_passes| async move {
            let lref = LocksRef::from_lock_only(&lock_only);
            let _claim = lref.pool_claim(&[&path]).await;
            let outside_ids = pool
                .store
                .get(&path)
                .map(|file| file.outside_ids)
                .unwrap_or_default();
            match pool
                .promote_claimed_in_part(lref, &child_passes, &path, None)
                .await?
            {
                Ok(moved) => {
                    // The file left the pool (no record stays for a member who keeps it there):
                    // a settle of the old path that comes after is answered where it is now.
                    if pool.store.get(&path).is_none() {
                        pool.remember_move(&path, outside_ids, &moved);
                    }
                    Ok(Some(moved))
                }
                Err(e) => {
                    warn!("FAMILY could not move {path} into the shared library for the owner: {e}");
                    Ok(None)
                }
            }
        })
        .await
    }

    /// Keeps that the pool file at `from`, of the song with `outside_ids`, moved to `to`, for a
    /// change that holds the claim on `from`. Only the newest [`MOVES_KEPT`] are kept.
    fn remember_move(&self, from: &str, outside_ids: Vec<String>, to: &str) {
        let mut moves = self.moves.lock();
        moves.retain(|moved| moved.from != from);
        while moves.len() >= MOVES_KEPT {
            moves.pop_front();
        }
        moves.push_back(Moved {
            from: from.to_string(),
            outside_ids,
            to: to.to_string(),
        });
    }

    /// Where the file of a move from `path` into the shared library is now, for a change that
    /// holds the claim on `path`: only while no file is at `path`, the move was of the song with
    /// `outside_key` (when one is given) and the file is still where it moved to. A move that
    /// answers is forgotten.
    async fn moved_away_in_part(
        &self,
        passes: &PassSet,
        path: &str,
        outside_key: Option<&str>,
    ) -> Result<Option<String>, Exit> {
        let gone = {
            let (path, child_passes) = (path.to_string(), passes.for_child());
            !on_disk(move || gated_fs::is_file(&child_passes, &path))
                .await
                .map_err(|err| Exit::Judge(err.into()))?
                .map_err(Exit::from)?
        };
        if !gone {
            return Ok(None);
        }
        let moved = {
            let mut moves = self.moves.lock();
            let Some(at) = moves.iter().position(|moved| {
                moved.from == path
                    && outside_key.is_none_or(|key| {
                        moved.outside_ids.is_empty()
                            || moved.outside_ids.iter().any(|id| eq_ignore_case(id, key))
                    })
            }) else {
                return Ok(None);
            };
            let Some(moved) = moves.remove(at) else {
                return Ok(None);
            };
            moved
        };
        let there = {
            let (to, child_passes) = (moved.to.clone(), passes.for_child());
            on_disk(move || gated_fs::is_file(&child_passes, &to))
                .await
                .map_err(|err| Exit::Judge(err.into()))?
                .map_err(Exit::from)?
        };
        Ok(there.then_some(moved.to))
    }

    /// [`Self::promote`] for a change that holds the file's claim and gate passes already.
    async fn promote_claimed_in_part(
        &self,
        locks: LocksRef<'_>,
        passes: &PassSet,
        pool_path: &str,
        leaving: Option<&str>,
    ) -> Result<Result<String, PoolError>, Exit> {
        let places = self.places();
        let Some(relative) = places.relative(pool_path) else {
            return Ok(Err(PoolError::NotInPool(pool_path.to_string())));
        };
        let there = {
            let (path, child_passes) = (pool_path.to_string(), passes.for_child());
            on_disk(move || gated_fs::is_file(&child_passes, &path))
                .await
                .map_err(|err| Exit::Judge(err.into()))?
                .map_err(Exit::from)?
        };
        if !there {
            return Ok(Err(PoolError::NotInPool(pool_path.to_string())));
        }
        let shared_root = (self.shared_root)().trim_end_matches('/').to_string();
        let refs = self.store.get(pool_path).map(|f| f.refs).unwrap_or_default();
        let shared_library = self.index.library_of_folder(&shared_root);
        let (seers, keepers): (Vec<String>, Vec<String>) = refs.into_iter().partition(|user| {
            leaving.is_some_and(|leaving| eq_ignore_case(leaving, user))
                || self
                    .family
                    .member(user)
                    .is_none_or(|member| self.index.member_sees(&member, shared_library))
        });
        let stars = self.stars_before(pool_path, &seers).await;

        let stays_pooled = !keepers.is_empty();
        let seer_places: Vec<(String, CopyMemberFile)> = seers
            .iter()
            .map(|user| {
                let name = self.member_name(user);
                let copy_file = if self.mode() == LinkMode::Copy {
                    CopyMemberFile::DeletePromoted
                } else {
                    self.copy_quarantine_for(pool_path, &name)
                };
                (name, copy_file)
            })
            .collect();
        let (path, pause) = (pool_path.to_string(), self.copy_pause());
        let layout = Layout::from_settings(&self.settings.current().subsonic);
        let naming = self.naming(locks, passes).await?;
        let target = self
            .file_by_tags_in_part(passes, pool_path, &shared_root, &relative, &layout, PATH_BUDGET)
            .await?;
        // Each seer's link is one song in that member's library. One record names them all, so
        // the oldest keeps its id and the others merge into it once the file is in place.
        let sources: Vec<PathBuf> = seers
            .iter()
            .filter_map(|user| self.link_path(pool_path, user))
            .map(PathBuf::from)
            .collect();
        let begun = match self.known.get() {
            Some(known) if !sources.is_empty() => known.begin(&sources, Path::new(&target)).await,
            _ => None,
        };
        let moved = {
            let (target, child_passes) = (target.clone(), passes.for_child());
            on_disk(move || -> Result<(), GatedFsError> {
                let companions = companions_with_pass(&child_passes, &path)?;
                wait_before_copy(pause);
                let committed = if stays_pooled {
                    copy_staged_commit_with_pass(
                        &child_passes,
                        &places.staging,
                        Path::new(&path),
                        Path::new(&target),
                    )?
                } else {
                    move_pool_file_commit_with_pass(
                        &child_passes,
                        &places.staging,
                        Path::new(&path),
                        Path::new(&target),
                    )?
                };
                // Post-commit companion work and pool cleanup: once the song committed to the
                // shared library, companion failures are logged without undoing the commit.
                carry_companions_with_pass(
                    &child_passes,
                    &places.staging,
                    &companions,
                    Path::new(&target),
                    stays_pooled,
                );
                for (name, copy_file) in &seer_places {
                    if let Err(e) = remove_member_link_with_pass(
                        &child_passes,
                        &places,
                        name,
                        &path,
                        &companions,
                        copy_file,
                    ) {
                        warn!("FAMILY could not remove {name}'s link to {path} after move: {e}");
                    }
                }
                if !stays_pooled && let Some(folder) = Path::new(&path).parent() {
                    let _ = remove_lonely_covers_with_pass(&child_passes, folder);
                    let _ = prune_empty_with_pass(&child_passes, folder, Path::new(&places.pool));
                }
                drop(committed);
                Ok(())
            })
            .await
        };
        drop(naming);
        // A join failure leaves the record unsettled, and the library settles it from the disk
        // before its next pass.
        let moved = moved.map_err(|err| Exit::Judge(err.into()))?;
        match moved {
            Ok(()) => {
                if let Some(begun) = begun {
                    begun.landed().await;
                }
            }
            Err(err)
                if err.is_stale()
                    || err.is_needs_gate()
                    || err.as_root_file().is_some_and(RootFileError::is_lost_disk) =>
            {
                if let Some(begun) = begun {
                    begun.failed().await;
                }
                return Err(Exit::from(err));
            }
            Err(err) => {
                if let Some(begun) = begun {
                    begun.failed().await;
                }
                let io_err = match err {
                    GatedFsError::RootFile(rf) => rf.source,
                    other => io::Error::other(other.to_string()),
                };
                return Ok(Err(PoolError::Io(io_err)));
            }
        }
        {
            let _records = self.records.lock();
            if stays_pooled {
                for user in &seers {
                    self.store.remove_ref(pool_path, user);
                }
            } else {
                self.store.remove(pool_path);
            }
        }
        // Post-commit mapping handoff: the file has already committed to `target` and left the
        // pool store, so never return `Exit::Stale` / `Exit::NeedsGate` back into the move phase.
        // Log any mapping failure and finish the scans and star carry-over.
        match self.library.forget_mapping_with_pass(pool_path, passes).await {
            Ok(mappings) => {
                if let Err(e) = self
                    .library
                    .restore_mappings_with_pass(&mappings, &target, passes)
                    .await
                {
                    warn!("FAMILY could not point {target}'s mappings at it: {e}");
                }
            }
            Err(e) => {
                warn!("FAMILY could not forget {pool_path}'s mapping: {e}");
            }
        }
        self.library.trigger_library_scan(true).await;
        for user in &seers {
            if let Some(library_id) = self.family.member(user).and_then(|m| m.personal_library_id) {
                self.library.trigger_library_scan_of(library_id).await;
            }
        }
        if stays_pooled {
            info!(
                "FAMILY {pool_path} was copied into the shared library as {target}; it stays in the pool for {}, who cannot see that library",
                keepers.join(", ")
            );
        } else {
            info!("FAMILY {pool_path} moved into the shared library as {target}");
        }
        let remaps = stars
            .into_iter()
            .map(|before| Remap {
                user: before.user,
                old_id: before.old_id,
                starred: before.starred,
                album_starred: before.album_starred,
                new_path: target.clone(),
                scope: "Shared".to_string(),
            })
            .collect();
        self.carry_over(remaps);
        Ok(Ok(target))
    }

    /// Whether `path` is a file of the shared library: neither in the pool nor in a member's
    /// own folder.
    pub fn is_shared_file(&self, path: &str) -> bool {
        let members = format!("{}/", self.members_root());
        !path.trim().is_empty() && !path.starts_with(&members)
    }

    /// The shared library a shared file is in: the index's answer for the file, else the
    /// library of the nearest folder above it that the index holds songs in, up to the shared
    /// folder. None when the index cannot tell yet.
    pub fn shared_library_of(&self, path: &str) -> Option<i64> {
        if let Some(library) = self.index.find_by_path(path).and_then(|song| song.library_id) {
            return Some(library);
        }
        let shared_root = (self.shared_root)();
        let shared_root = shared_root.trim_end_matches('/');
        if shared_root.is_empty() {
            return None;
        }
        let inside = format!("{shared_root}/");
        let mut folder = Path::new(path).parent();
        while let Some(dir) = folder {
            let text = dir.to_string_lossy();
            if text != shared_root && !text.starts_with(&inside) {
                return None;
            }
            if let Some(library) = self.index.library_of_folder(&text) {
                return Some(library);
            }
            if text == shared_root {
                return None;
            }
            folder = dir.parent();
        }
        None
    }

    /// Whether `user` sees the shared library a shared file is in. Anyone who is not a member
    /// (the owner) sees every library.
    pub fn sees_shared_file(&self, user: &str, path: &str) -> bool {
        self.family
            .member(user)
            .is_none_or(|member| self.index.member_sees(&member, self.shared_library_of(path)))
    }

    /// A shared file's path inside the pool, before it is settled there: its path under the
    /// shared folder, or its last three parts (`Artist/Album/file`) when it is somewhere else.
    fn pool_relative_of_shared(&self, shared_path: &str) -> Option<String> {
        let shared_root = (self.shared_root)();
        let shared_root = shared_root.trim_end_matches('/');
        let under_root = (!shared_root.is_empty())
            .then(|| shared_path.strip_prefix(shared_root)?.strip_prefix('/'))
            .flatten()
            .map(str::to_string);
        let relative = under_root.unwrap_or_else(|| {
            let mut parts: Vec<&str> = shared_path.rsplit('/').take(3).collect();
            parts.reverse();
            parts.join("/")
        });
        let plain = !relative.is_empty()
            && relative
                .split('/')
                .all(|part| !part.is_empty() && part != "." && part != "..");
        plain.then_some(relative)
    }

    /// Gives `user`, who cannot see the shared library a shared file is in, a copy they can
    /// play through the pool: the file, with its lyrics and its folder's cover, is copied once
    /// into the pool at its place in the shared layout (each name cleaned and settled there as a
    /// new song's is), recorded as a copy of that file and of `song`, and linked into their
    /// library like any pool song. Another member who needs it gets a link to that same pool
    /// file, found by its record (the copy of this file, or of this outside song), never by where
    /// a copy would go. Two changes for one shared file take turns. Answers their link.
    pub async fn copy_shared_for(
        &self,
        shared_path: &str,
        user: &str,
        outside_key: Option<&str>,
        song: Option<&Song>,
    ) -> Result<String, PoolError> {
        let parts = self.gate_parts();
        parts
            .gate
            .run_root(|mut unlocked| async move {
                flatten_pool_result(
                    self.copy_shared_for_unlocked(
                        &mut unlocked,
                        &GateCancel::none(),
                        shared_path,
                        user,
                        outside_key,
                        song,
                    )
                    .await,
                )
            })
            .await
    }

    /// [`Self::copy_shared_for`] running its own outer loop on `unlocked`.
    pub async fn copy_shared_for_unlocked(
        &self,
        unlocked: &mut Unlocked,
        cancel: &GateCancel,
        shared_path: &str,
        user: &str,
        outside_key: Option<&str>,
        song: Option<&Song>,
    ) -> PoolMoveOutcome<Result<String, PoolError>> {
        let member = match self.member_named(user) {
            Ok(member) => member,
            Err(err) => return PoolMoveOutcome::Done(Err(err)),
        };
        let Some(relative) = self.pool_relative_of_shared(shared_path) else {
            return PoolMoveOutcome::Done(Err(PoolError::NotInPool(shared_path.to_string())));
        };
        let _ = self.library.await_loaded(unlocked).await;
        let Some(pool_arc) = self.arc() else {
            return PoolMoveOutcome::GateCancelled;
        };
        let parts = self.gate_parts();
        let outcome = parts
            .gate
            .outer_loop(
                unlocked,
                TargetSet::both(),
                cancel,
                &mut (),
                |locks, passes, ()| {
                    let pool_arc = Arc::clone(&pool_arc);
                    let shared_path = shared_path.to_string();
                    let member = member.clone();
                    let relative = relative.clone();
                    let outside_key = outside_key.map(str::to_string);
                    let song = song.cloned();
                    Box::pin(async move {
                        pool_arc
                            .whole_child(locks, passes, move |pool, lock_only, child_passes| async move {
                                let lref = LocksRef::from_lock_only(&lock_only);
                                let source = format!("{COPY_OF}{shared_path}");
                                let _source = lref.pool_claim(&[&source]).await;
                                pool.copy_shared_claimed_in_part(
                                    lref,
                                    &child_passes,
                                    &shared_path,
                                    &member,
                                    &relative,
                                    outside_key.as_deref(),
                                    song.as_ref(),
                                )
                                .await
                            })
                            .await
                    })
                },
            )
            .await;
        outcome_of_result(outcome)
    }

    /// The pool's copy of a shared file, found by its record: the copy made of this file, else a
    /// pool file of this outside song. Only a file still on disk counts.
    async fn recorded_copy_in_part(
        &self,
        passes: &PassSet,
        shared_path: &str,
        outside_key: Option<&str>,
    ) -> Result<Option<String>, Exit> {
        let mut candidates: Vec<String> = Vec::new();
        candidates.extend(self.store.find_by_source(shared_path).map(|file| file.path));
        candidates.extend(
            outside_key
                .and_then(|key| self.store.find_by_outside_id(key))
                .map(|file| file.path),
        );
        if candidates.is_empty() {
            return Ok(None);
        }
        let child_passes = passes.for_child();
        on_disk(move || -> Result<Option<String>, GatedFsError> {
            for path in candidates {
                if gated_fs::is_file(&child_passes, &path)? {
                    return Ok(Some(path));
                }
            }
            Ok(None)
        })
        .await
        .map_err(|err| Exit::Judge(err.into()))?
        .map_err(Exit::from)
    }

    /// [`Self::copy_shared_for`] for a change that holds the claim on copies of `shared_path` and
    /// gate passes already.
    #[allow(clippy::too_many_arguments)]
    async fn copy_shared_claimed_in_part(
        &self,
        locks: LocksRef<'_>,
        passes: &PassSet,
        shared_path: &str,
        member: &Member,
        relative: &str,
        outside_key: Option<&str>,
        song: Option<&Song>,
    ) -> Result<Result<String, PoolError>, Exit> {
        if let Some(existing) = self
            .recorded_copy_in_part(passes, shared_path, outside_key)
            .await?
        {
            let _claim = locks.pool_claim(&[&existing]).await;
            if self.store.get(&existing).is_some() {
                let size = {
                    let (path, child_passes) = (existing.clone(), passes.for_child());
                    on_disk(move || match gated_fs::stat(&child_passes, &path) {
                        Ok(st) => Ok(Some(st.size)),
                        Err(err) if err.is_not_found() => Ok(None),
                        Err(err) => Err(err),
                    })
                    .await
                    .map_err(|err| Exit::Judge(err.into()))?
                    .map_err(Exit::from)?
                };
                if let Some(size) = size {
                    return self
                        .give_copy_in_part(passes, shared_path, member, &existing, size, outside_key, song)
                        .await;
                }
            }
        }
        let from = PathBuf::from(shared_path);
        let layout = Layout::from_settings(&self.settings.current().subsonic);
        let pool_root = self.pool_root_path();
        loop {
            let naming = self.naming(locks, passes).await?;
            let target = self
                .file_by_tags_in_part(passes, shared_path, &pool_root, relative, &layout, POOL_BUDGET)
                .await?;
            let Some(_claim) = locks.try_pool_claim(&[&target]) else {
                // Another change holds that name: once it is done, the name is settled again.
                drop(naming);
                drop(locks.pool_claim(&[&target]).await);
                continue;
            };
            let (from, to, pause, staging, child_passes) = (
                from.clone(),
                PathBuf::from(&target),
                self.copy_pause(),
                self.staging(),
                passes.for_child(),
            );
            let size = on_disk(move || -> Result<u64, GatedFsError> {
                wait_before_copy(pause);
                copy_with_companions_with_pass(&child_passes, &staging, &from, &to)?;
                Ok(gated_fs::stat(&child_passes, &to)?.size)
            })
            .await;
            drop(naming);
            let size = size.map_err(|err| Exit::Judge(err.into()))?.map_err(Exit::from)?;
            info!(
                "FAMILY {shared_path} was copied into the pool as {target} for {}, who cannot see its shared library",
                member.username
            );
            return self
                .give_copy_in_part(passes, shared_path, member, &target, size, outside_key, song)
                .await;
        }
    }

    /// Where the file at `path`, now at `relative`, goes under `root`: filed by the layout as a
    /// download is. For a change that holds the naming locks and gate passes.
    async fn file_by_tags_in_part(
        &self,
        passes: &PassSet,
        path: &str,
        root: &str,
        relative: &str,
        layout: &Layout,
        budget: usize,
    ) -> Result<String, Exit> {
        let name = relative.rsplit('/').next().unwrap_or(relative);
        let extension = match name.rfind('.') {
            Some(dot) if dot > 0 => name[dot..].to_string(),
            _ => String::new(),
        };
        let mappings = self.library.get_mappings().await;
        let placed = mapping_at(&mappings, path).map(|mapping| LayoutMapping {
            title: mapping.title.clone(),
            album: mapping.album.clone(),
            artist: mapping.artist.clone(),
            values: mapping.layout.clone(),
        });
        let first = {
            let (path, root, relative, layout, extension, child_passes) = (
                path.to_string(),
                root.to_string(),
                relative.to_string(),
                layout.clone(),
                extension.clone(),
                passes.for_child(),
            );
            on_disk(move || -> Result<Filing, Exit> {
                if !gated_fs::is_file(&child_passes, &path).map_err(Exit::from)? {
                    return Err(Exit::Judge(
                        io::Error::new(io::ErrorKind::NotFound, format!("{path} is not there")).into(),
                    ));
                }
                let tags = album_identity::read_layout_tags(Path::new(&path));
                let values = tags.as_ref().and_then(|tags| {
                    placed
                        .as_ref()
                        .and_then(|placed| kept_values(placed, tags))
                        .or_else(|| values_from_tags(tags))
                });
                let filing = match values {
                    Some(values) => Filing::Filed(
                        file_values(&layout, &root, values, &extension, budget)
                            .map_err(|err| Exit::Judge(err.into()))?,
                    ),
                    None => Filing::Path(
                        settle_relative(&root, &relative, tags.as_ref(), &layout, budget)
                            .map_err(|err| Exit::Judge(err.into()))?,
                    ),
                };
                Ok(filing)
            })
            .await
            .map_err(|err| Exit::Judge(err.into()))??
        };
        let filed = match first {
            Filing::Filed(filed) => filed,
            Filing::Path(target) => return Ok(target),
        };
        let (root, layout) = (root.to_string(), layout.clone());
        let filed = on_disk(move || choose_loose(&layout, &root, filed, &extension, budget))
            .await
            .map_err(|err| Exit::Judge(err.into()))?
            .map_err(|err| Exit::Judge(err.into()))?;
        Ok(match filed.settled.taken {
            Some(_) => PathHelper::resolve_unique_path(&filed.settled.path),
            None => filed.settled.path,
        })
    }

    /// Records the pool file at `target` as the copy of `shared_path` and of `song`, and links it
    /// into `member`'s library, for a change that holds its claim and gate passes.
    #[allow(clippy::too_many_arguments)]
    async fn give_copy_in_part(
        &self,
        passes: &PassSet,
        shared_path: &str,
        member: &Member,
        target: &str,
        size: u64,
        outside_key: Option<&str>,
        song: Option<&Song>,
    ) -> Result<Result<String, PoolError>, Exit> {
        {
            let _records = self.records.lock();
            self.record_shared_copy(target, size, outside_key, song);
            self.store.set_source(target, shared_path);
        }
        let linked = self
            .link_claimed_in_part(passes, target, &member.username)
            .await?;
        if linked.is_err() && self.store.get(target).is_some_and(|file| file.refs.is_empty()) {
            self.gc_claimed_in_part(passes, target).await?;
        }
        Ok(linked)
    }

    /// Records a pool copy of a shared file as a copy of `song`. A record it already has gains
    /// the outside id, and whatever titles and ISRC it was missing.
    fn record_shared_copy(&self, pool_path: &str, size: u64, outside_key: Option<&str>, song: Option<&Song>) {
        if let Some(mut file) = self.store.get(pool_path) {
            let mut changed = false;
            if let Some(key) = outside_key
                && !file.outside_ids.iter().any(|id| id == key)
            {
                file.outside_ids.push(key.to_string());
                changed = true;
            }
            if let Some(song) = song {
                for (kept, known) in [
                    (&mut file.title, &song.title),
                    (&mut file.artist, &song.artist),
                    (&mut file.album, &song.album),
                ] {
                    if kept.is_empty() && !known.is_empty() {
                        kept.clone_from(known);
                        changed = true;
                    }
                }
                if file.isrc.is_none()
                    && let Some(isrc) = song.isrc.clone().filter(|isrc| !isrc.trim().is_empty())
                {
                    file.isrc = Some(isrc);
                    changed = true;
                }
            }
            if changed {
                self.store.upsert(file);
            }
            return;
        }
        let format = extension_of(pool_path);
        self.store.upsert(PoolFile {
            path: pool_path.to_string(),
            size,
            transcoded_from: song
                .and_then(|s| s.transcoded_from.clone())
                .filter(|from| format == "flac" && !from.trim().is_empty()),
            format,
            outside_ids: outside_key.map(str::to_string).into_iter().collect(),
            isrc: song
                .and_then(|s| s.isrc.clone())
                .filter(|isrc| !isrc.trim().is_empty()),
            title: song.map(|s| s.title.clone()).unwrap_or_default(),
            artist: song.map(|s| s.artist.clone()).unwrap_or_default(),
            album: song.map(|s| s.album.clone()).unwrap_or_default(),
            refs: Vec::new(),
            copied_for: Vec::new(),
        });
    }

    /// Holds the pool files at `paths` for the library tidy's job, which holds the music folder's
    /// gate whole while it moves them: until the hold is dropped no other change touches them.
    /// It never waits: None when another change is working on one of them.
    pub fn try_hold(&self, paths: &[&str]) -> Option<PoolFilesHeld> {
        let claims = Arc::clone(&self.gate_parts().locks.claims);
        let paths = claims.try_hold_paths(paths)?;
        Some(PoolFilesHeld(Arc::new(HeldFiles { claims, paths })))
    }

    /// Moves a pool file from `old` to `new` (both in the pool, both in `held`) for the library
    /// tidy's File layout task, while its job holds the music folder's gate whole.
    pub async fn relayout_held(
        &self,
        held: &PoolFilesHeld,
        old: &str,
        new: &str,
        remap: Option<crate::services::lyrics::LyricsPathRemap>,
    ) -> anyhow::Result<RelayoutOutcome> {
        let parts = self.gate_parts();
        parts
            .gate
            .run_root(|mut unlocked| async move {
                match self
                    .relayout_held_unlocked(&mut unlocked, &GateCancel::none(), held, old, new, remap)
                    .await
                {
                    PoolMoveOutcome::Done(result) => result,
                    PoolMoveOutcome::GateClosed(wait) => anyhow::bail!("{}", wait.line),
                    PoolMoveOutcome::GateCancelled | PoolMoveOutcome::TakenBack => {
                        anyhow::bail!("Octo is stopping")
                    }
                }
            })
            .await
    }

    /// [`Self::relayout_held`] running its own outer loop on `unlocked`.
    pub async fn relayout_held_unlocked(
        &self,
        unlocked: &mut Unlocked,
        cancel: &GateCancel,
        held: &PoolFilesHeld,
        old: &str,
        new: &str,
        remap: Option<crate::services::lyrics::LyricsPathRemap>,
    ) -> PoolMoveOutcome<anyhow::Result<RelayoutOutcome>> {
        if !held.covers(old) || !held.covers(new) {
            return PoolMoveOutcome::Done(Err(anyhow::anyhow!(
                "{old} and {new} are not both held for the move"
            )));
        }
        let Some(pool_arc) = self.arc() else {
            return PoolMoveOutcome::GateCancelled;
        };
        let parts = self.gate_parts();
        match parts
            .gate
            .outer_loop(
                unlocked,
                TargetSet::both(),
                cancel,
                &mut (),
                |locks, passes, ()| {
                    let pool_arc = Arc::clone(&pool_arc);
                    let old = old.to_string();
                    let new = new.to_string();
                    let held = held.clone();
                    let remap = remap.clone();
                    Box::pin(async move {
                        pool_arc
                            .whole_child(locks, passes, move |pool, lock_only, child_passes| async move {
                                let lref = LocksRef::from_lock_only(&lock_only);
                                let _placing = lref.placement_lock_owned().await;
                                let moved = pool
                                    .relayout_claimed_in_part(&child_passes, &old, &new, remap.as_ref())
                                    .await;
                                drop(held);
                                moved
                            })
                            .await
                    })
                },
            )
            .await
        {
            LoopOutcome::Done(result) => PoolMoveOutcome::Done(result),
            LoopOutcome::JudgedError(err) => PoolMoveOutcome::Done(Err(err)),
            LoopOutcome::GateClosed(wait) => PoolMoveOutcome::GateClosed(wait),
            LoopOutcome::GateCancelled => PoolMoveOutcome::GateCancelled,
            LoopOutcome::TakenBack => PoolMoveOutcome::TakenBack,
        }
    }

    /// [`Self::relayout_held`] running directly under a caller's held `locks` and `passes`,
    /// with no `run_root` and no gate check, for whole-library jobs (such as library tidy) that
    /// already hold the write gate and pause/check on `Err(Exit::*)` themselves.
    pub async fn relayout_held_in_part(
        &self,
        locks: LocksRef<'_>,
        passes: &PassSet,
        held: &PoolFilesHeld,
        old: &str,
        new: &str,
        remap: Option<&crate::services::lyrics::LyricsPathRemap>,
    ) -> Result<anyhow::Result<RelayoutOutcome>, Exit> {
        if !held.covers(old) || !held.covers(new) {
            return Ok(Err(anyhow::anyhow!(
                "{old} and {new} are not both held for the move"
            )));
        }
        let _placing = locks.placement_lock_owned().await;
        self.relayout_claimed_in_part(passes, old, new, remap).await
    }

    /// [`Self::relayout_held`] for a test, holding both paths first.
    #[cfg(test)]
    pub(crate) async fn relayout(&self, old: &str, new: &str) -> anyhow::Result<RelayoutOutcome> {
        let held = self.try_hold(&[old, new]).expect("no other change holds them");
        self.relayout_held(&held, old, new, None).await
    }

    /// [`Self::relayout_held`] for a change that holds both paths, the placement lock, and gate
    /// passes already.
    async fn relayout_claimed_in_part(
        &self,
        passes: &PassSet,
        old: &str,
        new: &str,
        remap: Option<&crate::services::lyrics::LyricsPathRemap>,
    ) -> Result<anyhow::Result<RelayoutOutcome>, Exit> {
        let places = self.places();
        let (Some(old_relative), Some(new_relative)) = (places.relative(old), places.relative(new)) else {
            return Ok(Err(anyhow::anyhow!(
                "{old} and {new} are not both files in the family pool"
            )));
        };
        if old_relative == new_relative {
            return Ok(Ok(RelayoutOutcome::Moved));
        }
        let holders: Vec<String> = self
            .store
            .get(old)
            .or_else(|| self.store.get(new))
            .map(|file| file.refs)
            .unwrap_or_default()
            .iter()
            .filter_map(|user| self.family.member(user).map(|member| member.username))
            .filter(|name| has_valid_folder(name))
            .collect();
        let move_ = PoolMove {
            places,
            old: old.to_string(),
            new: new.to_string(),
            old_relative,
            new_relative,
        };
        let held = {
            let (move_, holders, child_passes) = (move_.clone(), holders.clone(), passes.for_child());
            on_disk(move || move_.held_by_with_pass(&child_passes, &holders))
                .await
                .map_err(|err| Exit::Judge(err.into()))?
                .map_err(Exit::from)?
        };
        if let Some(words) = held {
            info!("FAMILY {old} stays where it is: {words}");
            return Ok(Ok(RelayoutOutcome::Held(words)));
        }
        let sidecars = {
            let (move_, child_passes) = (move_.clone(), passes.for_child());
            on_disk(move || move_.move_in_pool_with_pass(&child_passes))
                .await
                .map_err(|err| Exit::Judge(err.into()))?
                .map_err(Exit::from)?
        };
        // Told before anything is let go of, so no lyrics job takes the gate between the move
        // and the record of it.
        let mut moved = vec![(old.to_string(), new.to_string())];
        moved.extend(holders.iter().map(|name| {
            (
                move_.places.under(name, &move_.old_relative),
                move_.places.under(name, &move_.new_relative),
            )
        }));
        if let Some(remap) = remap {
            remap.record(&moved);
        }
        {
            let _records = self.records.lock();
            self.store.move_file(old, new);
        }
        let mode = self.mode();
        let child_passes = passes.for_child();
        let (placed, relinked) = on_disk(move || {
            let mut placed = Vec::new();
            let relinked = holders.iter().try_for_each(|name| {
                move_.relink_with_pass(&child_passes, mode, name, &sidecars, &mut placed)
            });
            (placed, relinked)
        })
        .await
        .map_err(|err| Exit::Judge(err.into()))?;
        {
            let _records = self.records.lock();
            for (name, at) in &placed {
                self.note_place(new, name, *at);
            }
        }
        relinked.map_err(Exit::from)?;
        info!("FAMILY {old} moved to {new} for the file layout");
        Ok(Ok(RelayoutOutcome::Moved))
    }

    /// Lets go of everything a member who is leaving the family has: each of their links goes,
    /// and each pool file only they had follows `choice` (kept aside under
    /// `<members>/.kept/<user>/`, moved into the shared library, or sent to the trash). Files
    /// another member still has stay where they are.
    pub async fn release_member(&self, user: &str, choice: FilesChoice) -> Result<Released, PoolError> {
        let parts = self.gate_parts();
        parts
            .gate
            .run_root(|mut unlocked| async move {
                flatten_pool_result(
                    self.release_member_unlocked(&mut unlocked, &GateCancel::none(), user, choice)
                        .await,
                )
            })
            .await
    }

    /// [`Self::release_member`] running its own outer loop on `unlocked`.
    pub async fn release_member_unlocked(
        &self,
        unlocked: &mut Unlocked,
        cancel: &GateCancel,
        user: &str,
        choice: FilesChoice,
    ) -> PoolMoveOutcome<Result<Released, PoolError>> {
        let member = match self.member_named(user) {
            Ok(member) => member,
            Err(err) => return PoolMoveOutcome::Done(Err(err)),
        };
        let _ = self.library.await_loaded(unlocked).await;
        let Some(pool_arc) = self.arc() else {
            return PoolMoveOutcome::GateCancelled;
        };
        let parts = self.gate_parts();
        let outcome = parts
            .gate
            .outer_loop(
                unlocked,
                TargetSet::both(),
                cancel,
                &mut (),
                |locks, passes, ()| {
                    let pool_arc = Arc::clone(&pool_arc);
                    let username = member.username.clone();
                    Box::pin(async move {
                        pool_arc
                            .whole_child(locks, passes, move |pool, lock_only, child_passes| async move {
                                let lref = LocksRef::from_lock_only(&lock_only);
                                pool.release_member_in_part(lref, &child_passes, username, choice)
                                    .await
                            })
                            .await
                    })
                },
            )
            .await;
        outcome_of_result(outcome)
    }

    async fn release_member_in_part(
        &self,
        locks: LocksRef<'_>,
        passes: &PassSet,
        name: String,
        choice: FilesChoice,
    ) -> Result<Result<Released, PoolError>, Exit> {
        let mut released = Released::default();
        let mut failure: Option<PoolError> = None;
        for listed in self.store.refs_of(&name) {
            let _claim = locks.pool_claim(&[&listed.path]).await;
            let Some(file) = self
                .store
                .get(&listed.path)
                .filter(|file| file.refs.iter().any(|r| eq_ignore_case(r, &name)))
            else {
                continue;
            };
            let only_theirs = file.refs.iter().all(|r| eq_ignore_case(r, &name));
            if !only_theirs {
                self.remove_link_claimed_in_part(passes, &file.path, &name)
                    .await?;
                {
                    let _records = self.records.lock();
                    self.store.remove_ref(&file.path, &name);
                }
                released.shared += 1;
                continue;
            }
            let found = {
                let (path, root, stored, child_passes) = (
                    file.path.clone(),
                    self.pool_root_path(),
                    self.marker_token(),
                    passes.for_child(),
                );
                on_disk(move || -> Result<Option<bool>, GatedFsError> {
                    match gated_fs::stat(&child_passes, &path) {
                        Ok(st) if st.is_file() => Ok(Some(true)),
                        Ok(_) => Ok(None),
                        Err(err) if err.is_not_found() => {
                            if marked_with_pass(&child_passes, Path::new(&root), stored.as_deref())? {
                                Ok(Some(false))
                            } else {
                                Ok(None)
                            }
                        }
                        Err(err) => Err(err),
                    }
                })
                .await
                .map_err(|err| Exit::Judge(err.into()))?
                .map_err(Exit::from)?
            };
            match found {
                Some(true) => {}
                Some(false) => {
                    self.remove_link_claimed_in_part(passes, &file.path, &name)
                        .await?;
                    {
                        let _records = self.records.lock();
                        self.store.remove(&file.path);
                    }
                    continue;
                }
                None => {
                    warn!(
                        "FAMILY {}'s file {} could not be looked at (the pool's disk may not be mounted); it stays as it was",
                        name, file.path
                    );
                    failure.get_or_insert(PoolError::Io(io::Error::other(
                        "the family library's disk is not ready",
                    )));
                    continue;
                }
            }
            let outcome = match choice {
                FilesChoice::Keep => self
                    .keep_aside_claimed_in_part(passes, &file.path, &name)
                    .await?
                    .map(|()| released.kept += 1),
                FilesChoice::Promote => self
                    .promote_claimed_in_part(locks, passes, &file.path, Some(&name))
                    .await?
                    .map(|_| released.promoted += 1),
                FilesChoice::Delete => {
                    self.remove_link_claimed_in_part(passes, &file.path, &name)
                        .await?;
                    {
                        let _records = self.records.lock();
                        self.store.remove_ref(&file.path, &name);
                    }
                    if self.gc_claimed_in_part(passes, &file.path).await? {
                        released.trashed += 1;
                    } else {
                        let (path, child_passes) = (file.path.clone(), passes.for_child());
                        if on_disk(move || gated_fs::exists(&child_passes, &path))
                            .await
                            .map_err(|err| Exit::Judge(err.into()))?
                            .map_err(Exit::from)?
                        {
                            released.shared += 1;
                        }
                    }
                    Ok(())
                }
            };
            if let Err(e) = outcome {
                warn!("FAMILY {}'s file {} stays as it was: {e}", name, file.path);
                failure.get_or_insert(e);
            }
        }
        if let Some(e) = failure {
            return Ok(Err(e));
        }
        let (root, child_passes) = (PathBuf::from(self.member_root(&name)), passes.for_child());
        let _ = on_disk(move || prune_folder_tree_with_pass(&child_passes, &root)).await;
        info!(
            "FAMILY released {name}'s files ({choice:?}): {} kept, {} promoted, {} trashed, {} still with others",
            released.kept, released.promoted, released.trashed, released.shared
        );
        Ok(Ok(released))
    }

    /// Moves a pool file only `name` had to `<members>/.kept/<name>/<layout>`, with its lyrics
    /// and cover, out of every library, and removes their link to it.
    async fn keep_aside_claimed_in_part(
        &self,
        passes: &PassSet,
        pool_path: &str,
        name: &str,
    ) -> Result<Result<(), PoolError>, Exit> {
        let places = self.places();
        let Some(relative) = places.relative(pool_path) else {
            return Ok(Err(PoolError::NotInPool(pool_path.to_string())));
        };
        let target = format!("{}/{KEPT_FOLDER}/{name}/{relative}", places.members);
        let copy_file = self.copy_quarantine_for(pool_path, name);
        let (path, name, child_passes) = (pool_path.to_string(), name.to_string(), passes.for_child());
        on_disk(move || -> Result<(), GatedFsError> {
            let target = if gated_fs::exists(&child_passes, &target)? {
                PathHelper::resolve_unique_path(&target)
            } else {
                target
            };
            let companions = companions_with_pass(&child_passes, &path)?;
            move_pool_file_with_pass(
                &child_passes,
                &places.staging,
                Path::new(&path),
                Path::new(&target),
            )?;
            carry_companions_with_pass(
                &child_passes,
                &places.staging,
                &companions,
                Path::new(&target),
                false,
            );
            let _ =
                remove_member_link_with_pass(&child_passes, &places, &name, &path, &companions, &copy_file);
            if let Some(folder) = Path::new(&path).parent() {
                let _ = remove_lonely_covers_with_pass(&child_passes, folder);
                let _ = prune_empty_with_pass(&child_passes, folder, Path::new(&places.pool));
            }
            Ok(())
        })
        .await
        .map_err(|err| Exit::Judge(err.into()))?
        .map_err(Exit::from)?;
        {
            let _records = self.records.lock();
            self.store.remove(pool_path);
        }
        if let Err(e) = self.library.forget_mapping_with_pass(pool_path, passes).await {
            if let Some(fs_err) = e.downcast_ref::<GatedFsError>()
                && matches!(fs_err, GatedFsError::Stale(_) | GatedFsError::NeedsGate(_))
            {
                return Err(exit_from_anyhow(e));
            }
            warn!("FAMILY could not forget {pool_path}'s mapping: {e}");
        }
        Ok(Ok(()))
    }

    /// The index's song at `path` (in `library` when given). A member's link the index finds
    /// tells Octo that Navidrome shows links.
    async fn shown_at(&self, path: &str, library: Option<i64>) -> Option<IndexedSong> {
        let song = self
            .index
            .find_by_path(path)
            .filter(|song| library.is_none() || song.library_id == library)?;
        if library.is_some() {
            let path = path.to_string();
            if on_disk(move || is_symlink(Path::new(&path)))
                .await
                .unwrap_or(false)
            {
                self.confirm_links_seen();
            }
        }
        Some(song)
    }

    /// Waits until the library index finds a file at `path` (in `library_id` when given),
    /// reading the index again when it is older than the poll interval and not holding off
    /// after a read that failed part way. None after [`PoolTiming::max_wait`] (extended by any
    /// closed window of the target disk).
    pub async fn wait_for_path(&self, path: &str, library_id: Option<i64>) -> Option<IndexedSong> {
        let parts = self.gate_parts();
        parts
            .gate
            .run_root(|mut unlocked| async move {
                self.wait_for_path_unlocked(&mut unlocked, path, library_id, &GateCancel::none())
                    .await
            })
            .await
    }

    /// [`Self::wait_for_path`] running on the caller's `&mut Unlocked` with a held
    /// [`crate::services::gate::check::GateDeadline`] that pauses across storage outages.
    pub async fn wait_for_path_unlocked(
        &self,
        unlocked: &mut Unlocked,
        path: &str,
        library_id: Option<i64>,
        cancel: &GateCancel,
    ) -> Option<IndexedSong> {
        let parts = self.gate_parts();
        let target = if library_id.is_some() {
            Target::Pool
        } else {
            Target::MusicRoot
        };
        let deadline = parts.gate.deadline(target, self.timing.max_wait);
        let app_token = parts.gate.app_token().clone();
        loop {
            if cancel.is_cancelled(&app_token) || cancel.is_taken_back() {
                return None;
            }
            if let Some(song) = self.shown_at(path, library_id).await {
                return Some(song);
            }
            if deadline.is_expired() {
                return None;
            }
            if deadline.remaining().is_zero() {
                // The base window elapsed while the target was closed: wait holding nothing until
                // the disk opens again, then let the index check run on the open disk.
                match parts
                    .gate
                    .await_free(unlocked, TargetSet::single(target), cancel)
                    .await
                {
                    Ok(passes) => {
                        drop(passes);
                        continue;
                    }
                    Err(_) => return None,
                }
            }
            let poll = TimeDelta::from_std(self.timing.poll).unwrap_or(TimeDelta::seconds(15));
            let seen = self.index.refreshed_at().max(self.index.last_tried_at());
            let stale = seen.is_none_or(|at| at < Utc::now() - poll);
            if stale && !self.index.holding_off() && self.index.refresh().await.is_ok() {
                continue;
            }
            let (_, beside) = unlocked.beside();
            let sleep = tokio::time::sleep(self.timing.poll);
            let run_cancelled = async {
                match &cancel.run {
                    Some(tok) => tok.cancelled().await,
                    None => std::future::pending().await,
                }
            };
            let taken_back = async {
                match &cancel.taken_back {
                    Some(sig) => {
                        let _ = sig.wait_for_beside(&beside, |taken| *taken).await;
                    }
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                biased;
                () = app_token.cancelled() => return None,
                () = run_cancelled => return None,
                () = taken_back => return None,
                () = sleep => {}
            }
        }
    }

    /// Stars `user`'s copy at `path` once the index finds it, without holding anything up.
    pub fn star_when_indexed(&self, user: &str, path: &str) {
        let Some(pool) = self.arc() else { return };
        let (user, path) = (user.to_string(), path.to_string());
        let spawner = self.gate_parts().spawner;
        let _ = spawner.spawn_top(move |mut unlocked| async move {
            // A link is looked for in their own library; a shared song anywhere.
            let library = pool
                .pool_path_of_link(&user, &path)
                .and_then(|_| pool.family.member(&user))
                .and_then(|m| m.personal_library_id);
            if let Some(song) = pool
                .wait_for_path_unlocked(&mut unlocked, &path, library, &GateCancel::none())
                .await
            {
                pool.stars.star(&user, &song.id).await;
            }
        });
    }

    /// Carries stars and family playlist entries over to the new ids, once the index finds
    /// the files where they are now.
    fn carry_over(&self, remaps: Vec<Remap>) {
        if remaps.is_empty() {
            return;
        }
        let Some(pool) = self.arc() else { return };
        let spawner = self.gate_parts().spawner;
        let _ = spawner.spawn_top(move |mut unlocked| async move {
            pool.finish_remaps(&mut unlocked, remaps).await;
        });
    }

    async fn finish_remaps(&self, unlocked: &mut Unlocked, remaps: Vec<Remap>) {
        let paths: Vec<&str> = remaps.iter().map(|r| r.new_path.as_str()).collect();
        let mut done: HashSet<&str> = HashSet::new();
        for path in paths {
            if !done.insert(path) {
                continue;
            }
            let Some(song) = self
                .wait_for_path_unlocked(unlocked, path, None, &GateCancel::none())
                .await
            else {
                warn!("FAMILY {path} did not show up in the library; stars on its old id stay there");
                continue;
            };
            for remap in remaps.iter().filter(|r| r.new_path == path) {
                if remap.starred && !self.stars.star(&remap.user, &song.id).await {
                    warn!("FAMILY could not star {path} again for {}", remap.user);
                }
                if remap.album_starred && !self.stars.star_album_of(&remap.user, &song.id).await {
                    warn!(
                        "FAMILY could not star the album of {path} again for {}",
                        remap.user
                    );
                }
                if let Some(old) = &remap.old_id {
                    self.playlists.remap_library_id(old, &song.id, &remap.scope);
                }
            }
        }
    }
}

#[async_trait]
impl FamilyPlacement for FamilyPool {
    fn pool_root(&self) -> Option<String> {
        self.active().then(|| self.pool_root_path())
    }

    async fn placement_ready(&self) -> bool {
        if !self.active() {
            return true;
        }
        super::members_place::refresh_legacy().await;
        let Some(pool) = self.arc() else {
            return false;
        };
        let root = self.pool_root_path();
        match on_disk(move || pool.settle_marker_within(false)).await {
            Ok(Ok(())) => true,
            Ok(Err(why)) => {
                warn!(
                    "FAMILY the pool folder {root} is not ready ({why}); a member's download waits until it is"
                );
                false
            }
            Err(_) => false,
        }
    }

    fn is_pool_path(&self, path: &str) -> bool {
        self.active() && self.relative_in_pool(path).is_some()
    }

    async fn find_song(&self, provider: &str, external_id: &str, song: &Song) -> Option<PoolFile> {
        if !self.active() {
            return None;
        }
        let key = key_of(provider, external_id);
        self.find(Some(&key), song.isrc.as_deref(), &song.artist, &song.title)
            .await
    }

    fn made_from_lossy(&self, path: &str) -> bool {
        self.store
            .get(path)
            .is_some_and(|file| file.transcoded_from.is_some())
    }

    fn link_path_for(&self, pool_path: &str, user: &str) -> Option<String> {
        self.link_path(pool_path, user)
    }

    async fn for_owner(&self, path: &str) -> Option<String> {
        FamilyPool::for_owner(self, path).await
    }

    async fn for_owner_with_pass(
        &self,
        locks: LocksRef<'_>,
        passes: &PassSet,
        path: &str,
    ) -> Result<Option<String>, Exit> {
        self.for_owner_in_part(locks, passes, path).await
    }

    async fn placed(
        &self,
        path: &str,
        song: &Song,
        provider: &str,
        external_id: &str,
        members: &[String],
        personal: bool,
    ) -> Option<String> {
        let parts = self.gate_parts();
        parts
            .gate
            .run_root(|mut unlocked| async move {
                match self
                    .placed_unlocked(
                        &mut unlocked,
                        &GateCancel::none(),
                        path,
                        song,
                        provider,
                        external_id,
                        members,
                        personal,
                    )
                    .await
                {
                    PoolMoveOutcome::Done(link) => link,
                    _ => None,
                }
            })
            .await
    }

    async fn placed_with_pass(
        &self,
        locks: LocksRef<'_>,
        passes: &PassSet,
        path: &str,
        song: &Song,
        provider: &str,
        external_id: &str,
        members: &[String],
        personal: bool,
    ) -> Result<Option<String>, Exit> {
        let (path, song, provider, external_id, members) = (
            path.to_string(),
            song.clone(),
            provider.to_string(),
            external_id.to_string(),
            members.to_vec(),
        );
        self.whole_child(locks, passes, move |pool, lock_only, child_passes| async move {
            let lref = LocksRef::from_lock_only(&lock_only);
            pool.placed_in_part(
                lref,
                &child_passes,
                &path,
                &song,
                &provider,
                &external_id,
                &members,
                personal,
            )
            .await
        })
        .await
    }

    async fn settle(
        &self,
        path: &str,
        members: &[String],
        wants_shared: bool,
        outside_key: Option<&str>,
    ) -> String {
        if !self.active() {
            return path.to_string();
        }
        let parts = self.gate_parts();
        parts
            .gate
            .run_root(|mut unlocked| async move {
                match FamilyPool::settle_unlocked(
                    self,
                    &mut unlocked,
                    &GateCancel::none(),
                    path,
                    members,
                    wants_shared,
                    outside_key,
                )
                .await
                {
                    PoolMoveOutcome::Done(result) => result,
                    _ => path.to_string(),
                }
            })
            .await
    }

    async fn settle_unlocked(
        &self,
        unlocked: &mut Unlocked,
        cancel: &GateCancel,
        path: &str,
        members: &[String],
        wants_shared: bool,
        outside_key: Option<&str>,
    ) -> PoolMoveOutcome<String> {
        FamilyPool::settle_unlocked(self, unlocked, cancel, path, members, wants_shared, outside_key).await
    }

    async fn trigger_library_scan_of(&self, library_id: i64) {
        FamilyPool::trigger_library_scan_of(self, library_id).await;
    }

    fn is_member_root_path(&self, path: &str) -> bool {
        if !self.active() {
            return false;
        }
        let full = crate::services::library::navidrome_song_path_resolver::get_full_path(path);
        self.member_roots()
            .iter()
            .any(|root| crate::services::library::navidrome_song_path_resolver::is_inside(&full, root))
    }
}

impl FamilyPool {
    /// [`FamilyPlacement::placed`] running its own outer loop on `unlocked`.
    #[allow(clippy::too_many_arguments)]
    pub async fn placed_unlocked(
        &self,
        unlocked: &mut Unlocked,
        cancel: &GateCancel,
        path: &str,
        song: &Song,
        provider: &str,
        external_id: &str,
        members: &[String],
        personal: bool,
    ) -> PoolMoveOutcome<Option<String>> {
        let _ = self.library.await_loaded(unlocked).await;
        let parts = self.gate_parts();
        let Some(pool_arc) = self.arc() else {
            return PoolMoveOutcome::GateCancelled;
        };
        let mut first_link: Option<String> = None;
        match parts
            .gate
            .outer_loop(
                unlocked,
                TargetSet::both(),
                cancel,
                &mut first_link,
                |locks, passes, first_slot| {
                    let pool_arc = Arc::clone(&pool_arc);
                    let path = path.to_string();
                    let song = song.clone();
                    let provider = provider.to_string();
                    let external_id = external_id.to_string();
                    let members = members.to_vec();
                    Box::pin(async move {
                        let linked = pool_arc
                            .whole_child(locks, passes, move |pool, lock_only, child_passes| async move {
                                let lref = LocksRef::from_lock_only(&lock_only);
                                pool.placed_in_part(
                                    lref,
                                    &child_passes,
                                    &path,
                                    &song,
                                    &provider,
                                    &external_id,
                                    &members,
                                    personal,
                                )
                                .await
                            })
                            .await?;
                        if first_slot.is_none() {
                            *first_slot = linked.clone();
                        }
                        Ok(first_slot.clone())
                    })
                },
            )
            .await
        {
            LoopOutcome::Done(first) => PoolMoveOutcome::Done(first),
            LoopOutcome::JudgedError(err) => {
                warn!("FAMILY could not finish linking {path}: {err}");
                PoolMoveOutcome::Done(first_link)
            }
            LoopOutcome::GateClosed(wait) => PoolMoveOutcome::GateClosed(wait),
            LoopOutcome::GateCancelled => PoolMoveOutcome::GateCancelled,
            LoopOutcome::TakenBack => PoolMoveOutcome::TakenBack,
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn placed_in_part(
        &self,
        locks: LocksRef<'_>,
        passes: &PassSet,
        path: &str,
        song: &Song,
        provider: &str,
        external_id: &str,
        members: &[String],
        personal: bool,
    ) -> Result<Option<String>, Exit> {
        // Each new pool file is a moment to let go of any that went missing by hand.
        self.sweep_dangling_in_part(locks, passes).await?;
        let key = key_of(provider, external_id);
        let older = self
            .find_in_part(
                passes,
                Some(&key),
                song.isrc.as_deref(),
                &song.artist,
                &song.title,
            )
            .await?
            .filter(|file| file.path != path);
        let older_path = older.as_ref().map(|file| file.path.clone());
        let mut claimed = vec![path];
        claimed.extend(older_path.as_deref());
        let _claim = locks.pool_claim(&claimed).await;
        let size = {
            let (path, child_passes) = (path.to_string(), passes.for_child());
            on_disk(move || match gated_fs::stat(&child_passes, &path) {
                Ok(st) => Ok(st.size),
                Err(err) if err.is_not_found() => Ok(0),
                Err(err) => Err(err),
            })
            .await
            .map_err(|err| Exit::Judge(err.into()))?
            .map_err(Exit::from)?
        };
        let format = extension_of(path);
        let placed = PoolFile {
            path: path.to_string(),
            size,
            transcoded_from: song
                .transcoded_from
                .clone()
                .filter(|from| format == "flac" && !from.trim().is_empty()),
            format,
            outside_ids: vec![key],
            isrc: song.isrc.clone().filter(|i| !i.trim().is_empty()),
            title: song.title.clone(),
            artist: song.artist.clone(),
            album: song.album.clone(),
            refs: Vec::new(),
            copied_for: Vec::new(),
        };
        let bettered = older.filter(|older| better(&placed, older));
        self.record(placed);
        let mut first = None;
        let mut failed_members = Vec::new();
        let mut summaries = Vec::new();
        for member in members {
            match self.link_claimed_in_part(passes, path, member).await {
                Ok(Ok(link)) => {
                    first.get_or_insert(link);
                }
                Ok(Err(e)) => {
                    warn!("FAMILY could not give {member} {path}: {e}");
                }
                Err(err @ (Exit::Stale(_) | Exit::NeedsGate(_))) => return Err(err),
                Err(Exit::Judge(err)) => {
                    failed_members.push(member.clone());
                    summaries.push(format!("{member}: {err}"));
                }
            }
        }
        if !failed_members.is_empty() {
            return Err(Exit::Judge(
                SettleLinkErrors {
                    failed_members,
                    summary: summaries.join("; "),
                }
                .into(),
            ));
        }
        if let Some(older) = bettered {
            let only = personal.then_some(members);
            self.repoint_claimed_in_part(passes, &older.path, path, only)
                .await?;
        }
        Ok(first)
    }

    /// [`FamilyPlacement::settle`] running its own outer loop on `unlocked`.
    pub async fn settle_unlocked(
        &self,
        unlocked: &mut Unlocked,
        cancel: &GateCancel,
        path: &str,
        members: &[String],
        wants_shared: bool,
        outside_key: Option<&str>,
    ) -> PoolMoveOutcome<String> {
        if !self.active() {
            return PoolMoveOutcome::Done(path.to_string());
        }
        let _ = self.library.await_loaded(unlocked).await;
        let parts = self.gate_parts();
        let Some(pool_arc) = self.arc() else {
            return PoolMoveOutcome::GateCancelled;
        };
        let mut settled_path = path.to_string();
        match parts
            .gate
            .outer_loop(
                unlocked,
                TargetSet::both(),
                cancel,
                &mut settled_path,
                |locks, passes, current_path| {
                    let pool_arc = Arc::clone(&pool_arc);
                    let path = current_path.clone();
                    let members = members.to_vec();
                    let outside_key = outside_key.map(str::to_string);
                    Box::pin(async move {
                        let next = pool_arc
                            .whole_child(locks, passes, move |pool, lock_only, child_passes| async move {
                                let lref = LocksRef::from_lock_only(&lock_only);
                                pool.settle_in_part(
                                    lref,
                                    &child_passes,
                                    &path,
                                    &members,
                                    wants_shared,
                                    outside_key.as_deref(),
                                )
                                .await
                            })
                            .await?;
                        *current_path = next.clone();
                        Ok(next)
                    })
                },
            )
            .await
        {
            LoopOutcome::Done(final_path) => PoolMoveOutcome::Done(final_path),
            LoopOutcome::JudgedError(err) => {
                warn!("FAMILY could not finish settling {settled_path}: {err}");
                PoolMoveOutcome::Done(settled_path)
            }
            LoopOutcome::GateClosed(wait) => PoolMoveOutcome::GateClosed(wait),
            LoopOutcome::GateCancelled => PoolMoveOutcome::GateCancelled,
            LoopOutcome::TakenBack => PoolMoveOutcome::TakenBack,
        }
    }

    async fn settle_in_part(
        &self,
        locks: LocksRef<'_>,
        passes: &PassSet,
        path: &str,
        members: &[String],
        wants_shared: bool,
        outside_key: Option<&str>,
    ) -> Result<String, Exit> {
        if !self.is_pool_path(path) {
            self.settle_shared_in_part(locks, passes, path, members, outside_key)
                .await?;
            return Ok(path.to_string());
        }
        let claim = locks.pool_claim(&[path]).await;
        if let Some(moved) = self.moved_away_in_part(passes, path, outside_key).await? {
            drop(claim);
            info!("FAMILY {path} was moved into the shared library as {moved} before it was settled");
            self.settle_shared_in_part(locks, passes, &moved, members, outside_key)
                .await?;
            return Ok(moved);
        }
        let mut failed_members = Vec::new();
        let mut summaries = Vec::new();
        for member in members {
            match self.link_claimed_in_part(passes, path, member).await {
                Ok(Ok(_)) => {}
                Ok(Err(e)) => warn!("FAMILY could not give {member} {path}: {e}"),
                Err(err @ (Exit::Stale(_) | Exit::NeedsGate(_))) => return Err(err),
                Err(Exit::Judge(err)) => {
                    failed_members.push(member.clone());
                    summaries.push(format!("{member}: {err}"));
                }
            }
        }
        if !failed_members.is_empty() {
            return Err(Exit::Judge(
                SettleLinkErrors {
                    failed_members,
                    summary: summaries.join("; "),
                }
                .into(),
            ));
        }
        if !wants_shared {
            return Ok(path.to_string());
        }
        match self.promote_claimed_in_part(locks, passes, path, None).await? {
            Ok(moved) => Ok(moved),
            Err(e) => {
                warn!("FAMILY could not move {path} into the shared library: {e}");
                Ok(path.to_string())
            }
        }
    }

    async fn settle_shared_in_part(
        &self,
        locks: LocksRef<'_>,
        passes: &PassSet,
        path: &str,
        members: &[String],
        outside_key: Option<&str>,
    ) -> Result<(), Exit> {
        if !self.active() || members.is_empty() || !self.is_shared_file(path) {
            return Ok(());
        }
        let Some(relative) = self.pool_relative_of_shared(path) else {
            return Ok(());
        };
        let mut failed_members = Vec::new();
        let mut summaries = Vec::new();
        for member_name in members {
            if self.sees_shared_file(member_name, path) {
                continue;
            }
            let Ok(member) = self.member_named(member_name) else {
                continue;
            };
            let source = format!("{COPY_OF}{path}");
            let _source = locks.pool_claim(&[&source]).await;
            match self
                .copy_shared_claimed_in_part(locks, passes, path, &member, &relative, outside_key, None)
                .await
            {
                Ok(Ok(_)) => {}
                Ok(Err(e)) => warn!("FAMILY could not give {member_name} a copy of {path}: {e}"),
                Err(err @ (Exit::Stale(_) | Exit::NeedsGate(_))) => return Err(err),
                Err(Exit::Judge(err)) => {
                    failed_members.push(member_name.clone());
                    summaries.push(format!("{member_name}: {err}"));
                }
            }
        }
        if !failed_members.is_empty() {
            return Err(Exit::Judge(
                SettleLinkErrors {
                    failed_members,
                    summary: summaries.join("; "),
                }
                .into(),
            ));
        }
        Ok(())
    }
}

#[async_trait]
impl MemberCopies for FamilyPool {
    async fn own_copy_of(&self, who: &str, key: &str, library_id: &str) -> Option<String> {
        if !self.active() {
            return None;
        }
        let member = self.member_named(who).ok()?;
        let mut library = self.index.library_of(library_id);
        if library.is_none() {
            // A song that only just landed may be newer than the index.
            if let Err(e) = self.index.refresh().await {
                warn!("FAMILY could not read the library index: {e}");
            }
            library = self.index.library_of(library_id);
        }
        if library.is_some() && library == member.personal_library_id {
            return None;
        }
        // Their own pool file of this song, wherever the download itself landed.
        if let Some(file) = self
            .store
            .find_by_outside_id(key)
            .filter(|file| file.refs.iter().any(|r| eq_ignore_case(r, &member.username)))
        {
            return self.link_path(&file.path, &member.username);
        }
        // A shared song they cannot see: their copy, found by its record, else where the pool
        // would put it now.
        let song = self.index.song(library_id)?;
        if !self.is_shared_file(&song.path) || self.index.member_sees(&member, library) {
            return None;
        }
        if let Some(copy) = self.store.find_by_source(&song.path) {
            return self.link_path(&copy.path, &member.username);
        }
        let relative = self.pool_relative_of_shared(&song.path)?;
        let (pool_root, layout, shared) = (
            self.pool_root_path(),
            Layout::from_settings(&self.settings.current().subsonic),
            song.path.clone(),
        );
        let place = on_disk(move || {
            let tags = album_identity::read_layout_tags(Path::new(&shared));
            settle_relative(&pool_root, &relative, tags.as_ref(), &layout, POOL_BUDGET).ok()
        })
        .await
        .ok()
        .flatten()?;
        self.link_path(&place, &member.username)
    }

    async fn has_own_copy(&self, who: &str, key: &str, library_id: &str) -> bool {
        if !self.active() {
            return false;
        }
        let Ok(member) = self.member_named(who) else {
            return false;
        };
        let theirs = |file: &PoolFile| file.refs.iter().any(|r| eq_ignore_case(r, &member.username));
        if self
            .store
            .find_by_outside_id(key)
            .is_some_and(|file| theirs(&file))
        {
            return true;
        }
        self.index
            .song(library_id)
            .and_then(|song| self.store.find_by_source(&song.path))
            .is_some_and(|copy| theirs(&copy))
    }

    async fn own_song_at(&self, who: &str, link: &str) -> Option<String> {
        let library = self.family.member(who)?.personal_library_id?;
        self.wait_for_path(link, Some(library)).await.map(|song| song.id)
    }

    async fn sees(&self, who: &str, library_id: &str) -> bool {
        if !self.active() {
            return true;
        }
        let mut library = self.index.library_of(library_id);
        if library.is_none() {
            // A song that only just landed may be newer than the index.
            if let Err(e) = self.index.refresh().await {
                warn!("FAMILY could not read the library index: {e}");
            }
            library = self.index.library_of(library_id);
        }
        let Some(library) = library else {
            return true;
        };
        match self.family.member(who) {
            Some(member) => {
                member.personal_library_id == Some(library) || self.index.member_sees(&member, Some(library))
            }
            None => !self
                .family
                .members()
                .iter()
                .any(|member| member.personal_library_id == Some(library)),
        }
    }
}

/// Whether `new` is a better copy than `old`: a real FLAC for a lossy file, or for a FLAC made
/// from lossy audio.
fn better(new: &PoolFile, old: &PoolFile) -> bool {
    new.is_real_flac() && !old.is_real_flac()
}

/// The record of a pool file Octo knows nothing more about than where it is.
fn unrecorded_file(pool_path: &str, size: u64, refs: Vec<String>) -> PoolFile {
    PoolFile {
        path: pool_path.to_string(),
        size,
        format: extension_of(pool_path),
        outside_ids: Vec::new(),
        isrc: None,
        title: String::new(),
        artist: String::new(),
        album: String::new(),
        refs,
        transcoded_from: None,
        copied_for: Vec::new(),
    }
}

/// Runs file work on a blocking thread, so a slow disk never holds up the async workers.
async fn on_disk<R, F>(work: F) -> io::Result<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| io::Error::other(e.to_string()))
}

/// What the pool folder's marker file says.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PoolMarker {
    /// The marker carries this token.
    Token(String),
    /// The marker reads but carries no token (a marker an older Octo wrote).
    OldText,
    /// The pool folder is there and holds no marker.
    Absent,
    /// The pool folder is not there while the members folder above it reads.
    FolderMissing,
    /// The pool folder, its marker or the members folder could not be read.
    Unreadable,
}

/// Reads the pool folder `root`'s marker now, on the calling thread.
fn read_pool_marker_now(root: &Path) -> PoolMarker {
    match read_marker_file_now(root, &root.join(POOL_MARKER)) {
        MarkerRead::Token(token) => PoolMarker::Token(token),
        MarkerRead::OldText => PoolMarker::OldText,
        MarkerRead::Absent => PoolMarker::Absent,
        MarkerRead::Unknown => {
            let parent_reads = root
                .parent()
                .is_some_and(|parent| std::fs::metadata(parent).is_ok_and(|meta| meta.is_dir()));
            match std::fs::metadata(root) {
                Err(e) if e.kind() == io::ErrorKind::NotFound && parent_reads => PoolMarker::FolderMissing,
                _ => PoolMarker::Unreadable,
            }
        }
    }
}

/// Whether the pool folder `root`'s marker carries `stored`, read directly (marker setup path).
fn marked_with(root: &Path, stored: Option<&str>) -> bool {
    stored.is_some_and(|stored| read_pool_marker_now(root) == PoolMarker::Token(stored.to_string()))
}

/// Whether the pool folder `root`'s marker carries `stored`, read through `gated_fs` under
/// `passes` so a closed or moved pool root surfaces as `GatedFsError::Stale` instead of `false`.
fn marked_with_pass(passes: &PassSet, root: &Path, stored: Option<&str>) -> Result<bool, GatedFsError> {
    let Some(stored) = stored else {
        return Ok(false);
    };
    let marker = root.join(POOL_MARKER);
    match gated_fs::read_to_string(passes, &marker) {
        Ok(text) => Ok(token_in(&text).as_deref() == Some(stored)),
        Err(err) if err.is_not_found() => Ok(false),
        Err(err) => Err(err),
    }
}

/// Waits `pause` before a copy starts (none outside tests).
fn wait_before_copy(pause: Duration) {
    if !pause.is_zero() {
        std::thread::sleep(pause);
    }
}

/// `path`'s place under `root`, when it is a file under it and never climbs out of it.
fn relative_under(root: &str, path: &str) -> Option<String> {
    let rest = path.strip_prefix(root)?.strip_prefix('/')?;
    (!rest.is_empty() && !rest.split('/').any(|part| part == "..")).then(|| rest.to_string())
}

/// Whether `path` is a link (not following it), for non-deciding read hints.
fn is_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

/// Whether `path` is a symlink, read through `gated_fs` under `passes`.
fn is_symlink_with_pass(passes: &PassSet, path: &Path) -> Result<bool, GatedFsError> {
    match gated_fs::lstat(passes, path) {
        Ok(st) => Ok(st.is_symlink()),
        Err(err) if err.is_not_found() => Ok(false),
        Err(err) => Err(err),
    }
}

/// True when `link` is a symlink on disk whose target resolves to `pool_path`.
/// Never returns true for regular files (detached or manually placed).
fn is_symlink_to_pool(link: &Path, pool_path: &str) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(link) else {
        return false;
    };
    if !meta.file_type().is_symlink() {
        return false;
    }
    if let (Ok(canon_link), Ok(canon_pool)) = (std::fs::canonicalize(link), std::fs::canonicalize(pool_path))
    {
        return canon_link == canon_pool;
    }
    // Fallback when pool_path does not exist yet/anymore: resolve relative symlink lexically.
    let Ok(raw_target) = std::fs::read_link(link) else {
        return false;
    };
    let resolved = if raw_target.is_absolute() {
        raw_target
    } else {
        link.parent().unwrap_or(Path::new("/")).join(raw_target)
    };
    crate::services::library::navidrome_song_path_resolver::get_full_path(&resolved.to_string_lossy())
        == crate::services::library::navidrome_song_path_resolver::get_full_path(pool_path)
}

fn is_symlink_to_pool_with_pass(
    passes: &PassSet,
    link: &Path,
    pool_path: &str,
) -> Result<bool, GatedFsError> {
    if !is_symlink_with_pass(passes, link)? {
        return Ok(false);
    }
    let raw_target = match gated_fs::read_link(passes, link) {
        Ok(target) => target,
        Err(err) if err.is_not_found() => return Ok(false),
        Err(err) => return Err(err),
    };
    let resolved = if raw_target.is_absolute() {
        raw_target
    } else {
        link.parent().unwrap_or(Path::new("/")).join(raw_target)
    };
    let norm_resolved = gated_fs::normalize_lexical(&resolved).path;
    let norm_pool = gated_fs::normalize_lexical(Path::new(pool_path)).path;
    Ok(norm_resolved == norm_pool)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DetachedKind {
    SoleOwner,
    SharedCopy,
    CopyMode,
    Noop,
}

/// What became of a pool file on its way to the trash.
enum Trashing {
    /// Members' libraries still have it on disk, so it stays: these members, and its size.
    Held { holders: Vec<String>, size: u64 },
    /// It is in the trash, or was gone already.
    Gone,
    /// It could not be moved to the trash.
    Stayed,
}

/// Sends a pool file to the trash unless one of `names` (members) still holds it on disk:
/// - In symlink mode (or whenever a symlink exists): ONLY a symlink targeting `pool_path` counts,
///   so a detached or manually placed regular file at the same path is NEVER re-attached.
/// - In copy mode: if `recorded` is true (its `store` refs were explicitly emptied by unlink or
///   detach), no regular file is re-attached; only an unrecorded pool file falls back to checking
///   regular files during crash recovery.
fn trash_unless_linked_with_pass(
    passes: &PassSet,
    places: &Places,
    names: &[String],
    pool_path: &str,
    quarantine: &LibraryActionQuarantine,
    mode: LinkMode,
    recorded: bool,
) -> Result<Trashing, GatedFsError> {
    let mut holders = Vec::new();
    if let Some(relative) = places.relative(pool_path) {
        for name in names {
            let candidate = places.under(name, &relative);
            let path = Path::new(&candidate);
            if is_symlink_to_pool_with_pass(passes, path, pool_path)? {
                holders.push(name.clone());
                continue;
            }
            if mode != LinkMode::Copy || recorded {
                continue;
            }
            match gated_fs::lstat(passes, path) {
                Ok(st) if st.is_file() => holders.push(name.clone()),
                Ok(_) => {}
                Err(err) if err.is_not_found() => {}
                Err(err) => return Err(err),
            }
        }
    }
    if !holders.is_empty() {
        let size = match gated_fs::stat(passes, pool_path) {
            Ok(st) => st.size,
            Err(err) if err.is_not_found() => 0,
            Err(err) => return Err(err),
        };
        return Ok(Trashing::Held { holders, size });
    }
    if gated_fs::exists(passes, pool_path)? {
        let size = match gated_fs::stat(passes, pool_path) {
            Ok(st) => st.size as i64,
            Err(err) if err.is_not_found() => 0,
            Err(err) => return Err(err),
        };
        let file = ResolvedSongFile {
            navidrome_id: String::new(),
            absolute_path: pool_path.to_string(),
            size_bytes: size,
            title: String::new(),
            artist: String::new(),
            album: String::new(),
            suffix: extension_of(pool_path),
            duration_seconds: None,
            source: PathSource::LocalMappings,
            album_artist: None,
            raw_path: None,
            library_id: None,
        };
        let moved = quarantine.move_file_with_sidecars_with_pass(
            passes,
            &file,
            &places.members,
            LibraryAction::Delete,
            "family",
            true,
            None,
        )?;
        if !moved.moved {
            warn!(
                "FAMILY could not move {pool_path} to the trash: {}",
                moved.error.unwrap_or_default()
            );
            return Ok(Trashing::Stayed);
        }
        info!("FAMILY nobody has {pool_path} any more; it went to the trash");
    }
    if let Some(folder) = Path::new(pool_path).parent() {
        remove_lonely_covers_with_pass(passes, folder)?;
        prune_empty_with_pass(passes, folder, Path::new(&places.pool))?;
    }
    Ok(Trashing::Gone)
}

/// Makes `link` stand for `pool_path`: a relative link in link mode, or a copy (in copy mode,
/// and when the disk refuses the link). Nothing changes when something is there already. A
/// folder another change tidied away in the meantime is made again. Answers what stands there now.
fn make_link_with_pass(
    passes: &PassSet,
    staging: &Path,
    mode: LinkMode,
    pool_path: &str,
    link: &str,
    relative: &str,
) -> Result<AtPlace, GatedFsError> {
    let link_path = Path::new(link);
    let copied =
        || copy_staged_with_pass(passes, staging, Path::new(pool_path), link_path).map(|()| AtPlace::Copied);
    for _ in 0..3 {
        match gated_fs::lstat(passes, link_path) {
            Ok(st) if st.is_symlink() => return Ok(AtPlace::Link),
            Ok(_) => return Ok(AtPlace::Already),
            Err(err) if err.is_not_found() => {}
            Err(err) => return Err(err),
        }
        if let Some(parent) = link_path.parent() {
            make_dirs_with_pass(passes, parent)?;
        }
        let made = match mode {
            LinkMode::Symlink => match gated_fs::symlink(passes, relative_target(relative), link_path) {
                Ok(_) => Ok(AtPlace::Link),
                Err(err @ (GatedFsError::Stale(_) | GatedFsError::NeedsGate(_))) => Err(err),
                Err(err) if is_lost_disk(&err) => Err(err),
                Err(err) if err.is_already_exists() || err.is_not_found() => Err(err),
                Err(e) => {
                    warn!("FAMILY could not link {link}: {e}; copying it instead");
                    copied()
                }
            },
            LinkMode::Copy => copied(),
        };
        match made {
            Ok(at) => return Ok(at),
            Err(err) if err.is_already_exists() => return Ok(AtPlace::Already),
            Err(err) if err.is_not_found() && gated_fs::exists(passes, pool_path)? => continue,
            Err(err) => return Err(err),
        }
    }
    Err(GatedFsError::UnrootedIo {
        op: "make_link",
        path: link_path.to_path_buf(),
        source: io::Error::other(format!("the folder of {link} kept going away")),
    })
}

/// Removes `name`'s link to a pool file, their links to its `companions` (read before the pool
/// file moved; never the folder's cover, which the album shares), and their album folder's cover
/// link and folders once nothing else is in them.
///
/// Only symlinks are unlinked directly. If a real file stands at the member path:
/// - [`CopyMemberFile::Quarantine`] (every file in [`LinkMode::Copy`], and a copy recorded as Octo's
///   in [`LinkMode::Symlink`]): the regular file and its sidecars move to trash with
///   title/artist/album from the pool store;
/// - [`CopyMemberFile::DeletePromoted`] (promotion in [`LinkMode::Copy`]): the duplicate member
///   copy is deleted outright because the canonical song is already in the shared library;
/// - [`CopyMemberFile::Keep`] (any other real file in [`LinkMode::Symlink`], and dangling-link
///   sweeps): the real file is left untouched so a stop mid-detach can never lose the member's song.
fn remove_member_link_with_pass(
    passes: &PassSet,
    places: &Places,
    name: &str,
    pool_path: &str,
    companions: &[String],
    copy_file: &CopyMemberFile,
) -> Result<(), GatedFsError> {
    remove_member_link_if_present_with_pass(passes, places, name, pool_path, companions, copy_file)
        .map(|_| ())
}

fn remove_member_link_if_present_with_pass(
    passes: &PassSet,
    places: &Places,
    name: &str,
    pool_path: &str,
    companions: &[String],
    copy_file: &CopyMemberFile,
) -> Result<bool, GatedFsError> {
    let Some(relative) = places.relative(pool_path) else {
        return Ok(false);
    };
    let link = places.under(name, &relative);
    let link_path = Path::new(&link);
    let delete_regular_companions = matches!(copy_file, CopyMemberFile::DeletePromoted);
    let link_existed = match gated_fs::lstat(passes, link_path) {
        Ok(st) if st.is_symlink() => {
            match gated_fs::remove_file(passes, link_path) {
                Ok(()) => {}
                Err(err) if err.is_not_found() => {}
                Err(err @ (GatedFsError::Stale(_) | GatedFsError::NeedsGate(_))) => return Err(err),
                Err(err) if is_lost_disk(&err) => return Err(err),
                Err(e) => warn!("FAMILY could not remove {link}: {e}"),
            }
            true
        }
        Ok(st) => {
            match copy_file {
                CopyMemberFile::Quarantine {
                    quarantine,
                    title,
                    artist,
                    album,
                } => {
                    let file = ResolvedSongFile {
                        navidrome_id: String::new(),
                        absolute_path: link.clone(),
                        size_bytes: st.size as i64,
                        title: title.clone(),
                        artist: artist.clone(),
                        album: album.clone(),
                        suffix: extension_of(&link),
                        duration_seconds: None,
                        source: PathSource::LocalMappings,
                        album_artist: None,
                        raw_path: None,
                        library_id: None,
                    };
                    let moved = quarantine.move_file_with_sidecars_with_pass(
                        passes,
                        &file,
                        &places.members,
                        LibraryAction::Delete,
                        "family",
                        true,
                        None,
                    )?;
                    if !moved.moved {
                        warn!(
                            "FAMILY could not move copy-mode {link} to the trash: {}",
                            moved.error.unwrap_or_default()
                        );
                    }
                }
                CopyMemberFile::DeletePromoted => match gated_fs::remove_file(passes, link_path) {
                    Ok(()) => {}
                    Err(err) if err.is_not_found() => {}
                    Err(err @ (GatedFsError::Stale(_) | GatedFsError::NeedsGate(_))) => return Err(err),
                    Err(err) if is_lost_disk(&err) => return Err(err),
                    Err(e) => warn!("FAMILY could not remove promoted copy-mode file {link}: {e}"),
                },
                CopyMemberFile::Keep => {
                    warn!("FAMILY left real file at {link} untouched (not a pool symlink)");
                    return Ok(true);
                }
            }
            true
        }
        Err(err) if err.is_not_found() => false,
        Err(err) => return Err(err),
    };
    for companion in companions {
        if COVER_FILES
            .iter()
            .any(|cover| companion.to_lowercase().ends_with(&format!("/{cover}")))
        {
            continue;
        }
        if let Some(companion_relative) = places.relative(companion) {
            let member_comp = places.under(name, &companion_relative);
            let comp_path = Path::new(&member_comp);
            let removable = match gated_fs::lstat(passes, comp_path) {
                Ok(st) => st.is_symlink() || (delete_regular_companions && st.is_file()),
                Err(err) if err.is_not_found() => false,
                Err(err @ (GatedFsError::Stale(_) | GatedFsError::NeedsGate(_))) => return Err(err),
                Err(err) if is_lost_disk(&err) => return Err(err),
                Err(_) => false,
            };
            if !removable {
                continue;
            }
            match gated_fs::remove_file(passes, comp_path) {
                Ok(()) => {}
                Err(err) if err.is_not_found() => {}
                Err(err @ (GatedFsError::Stale(_) | GatedFsError::NeedsGate(_))) => return Err(err),
                Err(err) if is_lost_disk(&err) => return Err(err),
                Err(_) => {}
            }
        }
    }
    if let Some(folder) = link_path.parent() {
        remove_lonely_covers_with_pass(passes, folder)?;
        prune_empty_with_pass(passes, folder, Path::new(&places.member_root(name)))?;
    }
    Ok(link_existed)
}

/// Takes a song's `companions` along to `target`'s folder where nothing is there yet: covers
/// are always copied (the album folder keeps its own), lyrics files copied when `copy` and
/// moved otherwise.
fn carry_companions_with_pass(
    passes: &PassSet,
    staging: &Path,
    companions: &[String],
    target: &Path,
    copy: bool,
) {
    for companion in companions {
        let Some((destination, is_cover)) = companion_place(companion, target) else {
            continue;
        };
        if gated_fs::exists(passes, &destination).unwrap_or(true) {
            continue;
        }
        let result = if is_cover || copy {
            gated_fs::copy_atomic(passes, companion, &destination).map(|_| ())
        } else {
            move_file_with_pass(passes, staging, Path::new(companion), &destination)
        };
        if let Err(e) = result {
            warn!("FAMILY could not move {companion} with its song: {e}");
        }
    }
}

/// Copies `from` to `to` (through a link at `from`, when it is one), written beside `to` first
/// and then put in its place through `gated_fs`.
fn copy_staged_with_pass(
    passes: &PassSet,
    staging: &Path,
    from: &Path,
    to: &Path,
) -> Result<(), GatedFsError> {
    stage_copy_with_pass(passes, staging, from, to, Staged::Copy).map(|_| ())
}

/// [`copy_staged_with_pass`] returning the [`CommittedPass`] of the final reveal rename.
fn copy_staged_commit_with_pass(
    passes: &PassSet,
    staging: &Path,
    from: &Path,
    to: &Path,
) -> Result<CommittedPass, GatedFsError> {
    stage_copy_with_pass(passes, staging, from, to, Staged::Copy)
}

/// What a staged copy is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Staged {
    /// A copy: the file it is made from stays.
    Copy,
    /// A move whose caller follows the copy whatever the answer (a member's own copy, a song's
    /// lyrics): the file it is made from goes once the copy has its name, and one that cannot go
    /// yet goes with the next recovery, the move answered as done.
    Move,
    /// A move whose caller takes an error as nothing moved (a pool file moved, kept aside or
    /// promoted): one whose source cannot go, or whose name cannot be made to last, is taken back
    /// and answered as an error, and one a stop cut short is taken back by the next recovery.
    MoveOrNothing,
}

/// [`copy_staged_with_pass`], and for a move, `from` goes once the copy's name lasts a power cut
/// (its folder flushed), as `staged_for` says ([`Staged`]).
fn stage_copy_with_pass(
    passes: &PassSet,
    staging: &Path,
    from: &Path,
    to: &Path,
    staged_for: Staged,
) -> Result<CommittedPass, GatedFsError> {
    let moving = staged_for != Staged::Copy;
    let (staged, mut record) = copy_under_way_with_pass(
        passes,
        staging,
        to,
        moving.then_some(from),
        staged_for == Staged::MoveOrNothing,
    )?;
    // Whole on the disk, and its record says so, before it takes the name.
    // A whole copy of a library file reads every byte: a tag write in place waits for it.
    let whole = with_file_lock(from, || copy_file_with_pass(passes, from, &staged))
        .and_then(|()| {
            let file = gated_fs::open_read_write(passes, &staged)?;
            file.sync_all().map_err(|source| GatedFsError::UnrootedIo {
                op: "sync_all",
                path: staged.clone(),
                source,
            })
        })
        .and_then(|()| record.mark_whole_with_pass(passes));
    if let Err(e) = whole {
        if !is_lost_disk(&e) && !matches!(e, GatedFsError::Stale(_) | GatedFsError::NeedsGate(_)) {
            let _ = gated_fs::remove_file(passes, &staged);
        }
        return Err(e);
    }
    #[cfg(test)]
    STAGED_COPIES.lock().push((
        to.to_path_buf(),
        to.exists(),
        staged.is_file(),
        marked_whole(&staging.join("replacing")),
    ));
    let (_made, committed) = match gated_fs::commit_rename(passes, &staged, to) {
        Ok(pair) => pair,
        Err(e) => {
            if !is_lost_disk(&e) && !matches!(e, GatedFsError::Stale(_) | GatedFsError::NeedsGate(_)) {
                let _ = gated_fs::remove_file(passes, &staged);
            }
            return Err(e);
        }
    };
    match staged_for {
        Staged::Copy => {
            let _ = record.settle_with_pass(passes, None, to);
        }
        Staged::Move => {
            if record.settle_with_pass(passes, Some(from), to).is_err() {
                // `copy_under_way_with_pass(..., Some(from), false)` and `mark_whole_with_pass`
                // already persisted `{ whole: true, moved: true }`; keeping the record lets the
                // next recovery remove `from`.
                record.keep();
            }
        }
        Staged::MoveOrNothing => {
            record.settle_or_undo_with_pass(passes, from, to)?;
        }
    }
    Ok(committed)
}

/// Whether the records folder `records` holds a record that marks its copy whole.
#[cfg(test)]
fn marked_whole(records: &Path) -> bool {
    std::fs::read_dir(records).is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            std::fs::read(entry.path())
                .ok()
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                .is_some_and(|record| record["whole"] == serde_json::json!(true))
        })
    })
}

/// Copies a song to `to` ([`copy_staged_with_pass`]), then copies its lyrics files and its
/// folder's cover beside it where nothing is there yet.
fn copy_with_companions_with_pass(
    passes: &PassSet,
    staging: &Path,
    from: &Path,
    to: &Path,
) -> Result<(), GatedFsError> {
    copy_staged_with_pass(passes, staging, from, to)?;
    for companion in companions_with_pass(passes, &from.to_string_lossy())? {
        let Some((destination, _)) = companion_place(&companion, to) else {
            continue;
        };
        if gated_fs::exists(passes, &destination)? {
            continue;
        }
        match gated_fs::copy_atomic(passes, &companion, &destination) {
            Ok(_) => {}
            Err(err @ (GatedFsError::Stale(_) | GatedFsError::NeedsGate(_))) => return Err(err),
            Err(err) if is_lost_disk(&err) => return Err(err),
            Err(e) => warn!("FAMILY could not copy {companion} with its song: {e}"),
        }
    }
    Ok(())
}

/// The lower-case extension without its dot.
fn extension_of(path: &str) -> String {
    Path::new(path)
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

/// The link text that reaches `<members>/.pool/<relative>` from `<members>/<user>/<relative>`.
pub fn relative_target(relative: &str) -> String {
    let depth = relative.split('/').filter(|part| !part.is_empty()).count();
    format!("{}{POOL_FOLDER}/{relative}", "../".repeat(depth))
}

/// Files that go with a song: its own lyrics files and its folder's cover, read through `passes`.
fn companions_with_pass(passes: &PassSet, song_path: &str) -> Result<Vec<String>, GatedFsError> {
    let mut found = Vec::new();
    let stem_path = Path::new(song_path);
    for ext in ["lrc", "txt"] {
        let candidate = stem_path.with_extension(ext);
        if candidate != stem_path && gated_fs::is_file(passes, &candidate)? {
            found.push(candidate.to_string_lossy().into_owned());
        }
    }
    if let Some(folder) = stem_path.parent() {
        match gated_fs::read_dir(passes, folder) {
            Ok(entries) => {
                for entry in entries {
                    let name = entry.name.to_string_lossy().into_owned();
                    if COVER_FILES.iter().any(|cover| eq_ignore_case(cover, &name)) {
                        found.push(folder.join(&entry.name).to_string_lossy().into_owned());
                    }
                }
            }
            Err(err) if err.is_not_found() => {}
            Err(err) => return Err(err),
        }
    }
    Ok(found)
}

/// Where a song's `companion` goes beside the song at `target`, and whether it is a cover: a
/// cover keeps its name, and a lyrics file takes the song's name with its own extension, so the
/// two still pair when the song's name changed on the way.
fn companion_place(companion: &str, target: &Path) -> Option<(PathBuf, bool)> {
    let name = Path::new(companion).file_name()?;
    if COVER_FILES
        .iter()
        .any(|cover| eq_ignore_case(cover, &name.to_string_lossy()))
    {
        return Some((target.with_file_name(name), true));
    }
    let extension = Path::new(companion).extension()?;
    Some((target.with_extension(extension), false))
}

/// The cover files directly in `folder`, read through `passes`.
fn covers_in_with_pass(passes: &PassSet, folder: &Path) -> Result<Vec<String>, GatedFsError> {
    let entries = match gated_fs::read_dir(passes, folder) {
        Ok(entries) => entries,
        Err(err) if err.is_not_found() => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let mut found: Vec<String> = entries
        .into_iter()
        .filter(|entry| {
            let name = entry.name.to_string_lossy().into_owned();
            COVER_FILES.iter().any(|cover| eq_ignore_case(cover, &name))
        })
        .map(|entry| folder.join(&entry.name).to_string_lossy().into_owned())
        .collect();
    found.sort();
    Ok(found)
}

/// `relative`, a song's path, with the extension of `sidecar` in place of its own.
fn with_extension_of(relative: &str, sidecar: &str) -> String {
    let name_start = relative.rfind('/').map_or(0, |slash| slash + 1);
    let stem = match relative.rfind('.') {
        Some(dot) if dot > name_start => &relative[..dot],
        _ => relative,
    };
    let extension = Path::new(sidecar)
        .extension()
        .map(|extension| extension.to_string_lossy().into_owned())
        .unwrap_or_default();
    format!("{stem}.{extension}")
}

/// The first entry in the way of a file at `root/relative`, which is at `root/own` now, read
/// through `passes`.
fn in_the_way_with_pass(
    passes: &PassSet,
    root: &str,
    relative: &str,
    own: &str,
) -> Result<Option<String>, GatedFsError> {
    let parts: Vec<&str> = relative.split('/').collect();
    let own_parts: Vec<&str> = own.split('/').collect();
    let mut dir = PathBuf::from(root);
    for (at, part) in parts.iter().enumerate() {
        let last = at + 1 == parts.len();
        let own_here = (own_parts.len() > at && own_parts[..at] == parts[..at]).then(|| own_parts[at]);
        let entries = match gated_fs::read_dir(passes, &dir) {
            Ok(entries) => entries,
            Err(err) if err.is_not_found() => return Ok(None),
            Err(err) => return Err(err),
        };
        let mut names = Vec::new();
        for entry in entries {
            let Some(name) = entry.name.to_str().map(str::to_string) else {
                continue;
            };
            if Some(name.as_str()) == own_here {
                continue;
            }
            let is_dir = match entry.kind {
                Some(kind) => kind == EntryKind::Dir,
                None => gated_fs::is_dir(passes, dir.join(&entry.name))?,
            };
            names.push((name, is_dir));
        }
        if last {
            return Ok(names
                .into_iter()
                .find(|(name, _)| name == part || PathHelper::same_name(name, part, true))
                .map(|(name, _)| name));
        }
        if own_here == Some(*part) || names.iter().any(|(name, is_dir)| name == part && *is_dir) {
            dir.push(part);
            continue;
        }
        return Ok(names
            .into_iter()
            .find(|(name, _)| name == part || PathHelper::same_name(name, part, false))
            .map(|(name, _)| name));
    }
    Ok(None)
}

/// Puts a member's `old_link` at `new_link` for the pool file now at `target` (`relative` in
/// the pool), routed through `passes`.
fn move_link_with_pass(
    passes: &PassSet,
    staging: &Path,
    mode: LinkMode,
    (old_link, new_link): (&str, &str),
    target: &str,
    relative: &str,
) -> Result<AtPlace, GatedFsError> {
    match gated_fs::lstat(passes, old_link) {
        Ok(meta) if meta.is_symlink() => {
            if eq_ignore_case(old_link, new_link) {
                gated_fs::remove_file(passes, old_link)?;
                make_link_with_pass(passes, staging, LinkMode::Symlink, target, new_link, relative)
            } else {
                let at = make_link_with_pass(passes, staging, LinkMode::Symlink, target, new_link, relative)?;
                gated_fs::remove_file(passes, old_link)?;
                Ok(at)
            }
        }
        Ok(_) => move_file_with_pass(passes, staging, Path::new(old_link), Path::new(new_link))
            .map(|()| AtPlace::Already),
        Err(err) if err.is_not_found() => {
            make_link_with_pass(passes, staging, mode, target, new_link, relative)
        }
        Err(err) => Err(err),
    }
}

/// The library tidy's hold on pool files ([`FamilyPool::try_hold`]), let go of when the last
/// clone is dropped. Clones share it.
#[derive(Clone)]
pub struct PoolFilesHeld(Arc<HeldFiles>);

impl PoolFilesHeld {
    fn covers(&self, path: &str) -> bool {
        self.0.paths.iter().any(|held| held == path)
    }
}

struct HeldFiles {
    claims: Arc<Claims>,
    paths: Vec<String>,
}

impl Drop for HeldFiles {
    fn drop(&mut self) {
        self.claims.release_paths(&self.paths);
    }
}

/// One pool file's move for the File layout task, as its file work on a blocking thread reads
/// it. The relative paths are inside the pool, and the same inside each member's library.
#[derive(Debug, Clone)]
struct PoolMove {
    places: Places,
    old: String,
    new: String,
    old_relative: String,
    new_relative: String,
}

impl PoolMove {
    /// The file is at the new place and not at the old.
    fn done_with_pass(&self, passes: &PassSet) -> Result<bool, GatedFsError> {
        Ok(!gated_fs::is_file(passes, &self.old)? && gated_fs::is_file(passes, &self.new)?)
    }

    /// The song's own lyrics files that go with it, each as (where it is, where it goes), inside
    /// the pool. Once the move is done, the ones beside the new place.
    fn sidecars_with_pass(&self, passes: &PassSet) -> Result<Vec<(String, String)>, GatedFsError> {
        let done = self.done_with_pass(passes)?;
        let (from, to) = if done {
            (&self.new, &self.old_relative)
        } else {
            (&self.old, &self.new_relative)
        };
        let mut pairs = Vec::new();
        let stem = Path::new(from);
        for ext in ["lrc", "txt"] {
            let candidate = stem.with_extension(ext);
            if candidate != stem && gated_fs::is_file(passes, &candidate)? {
                let sidecar = candidate.to_string_lossy().into_owned();
                if let Some(here) = self.places.relative(&sidecar) {
                    let there = with_extension_of(to, &sidecar);
                    pairs.push(if done { (there, here) } else { (here, there) });
                }
            }
        }
        Ok(pairs)
    }

    /// Why the file may not move now, in the words its row shows; None when the way is clear in
    /// the pool and in each of `holders`' libraries.
    fn held_by_with_pass(
        &self,
        passes: &PassSet,
        holders: &[String],
    ) -> Result<Option<String>, GatedFsError> {
        let done = self.done_with_pass(passes)?;
        if !done && !gated_fs::is_file(passes, &self.old)? {
            return Err(GatedFsError::UnrootedIo {
                op: "stat",
                path: PathBuf::from(&self.old),
                source: io::Error::new(io::ErrorKind::NotFound, format!("{} is not there", self.old)),
            });
        }
        let mut moves = vec![(self.old_relative.clone(), self.new_relative.clone())];
        moves.extend(self.sidecars_with_pass(passes)?);
        if !done {
            for (at, (from, to)) in moves.iter().enumerate() {
                if let Some(name) = in_the_way_with_pass(passes, &self.places.pool, to, from)? {
                    return Ok(Some(if at == 0 {
                        format!("{name} is already there, so this song stays.")
                    } else {
                        format!("{name} is already there, so this song and its lyrics stay.")
                    }));
                }
            }
        }
        for holder in holders {
            let root = self.places.member_root(holder);
            for (from, to) in &moves {
                let (old_link, new_link) = (self.places.under(holder, from), self.places.under(holder, to));
                let old_present = match gated_fs::lstat(passes, &old_link) {
                    Ok(_) => true,
                    Err(err) if err.is_not_found() => false,
                    Err(err) => return Err(err),
                };
                let new_present = match gated_fs::lstat(passes, &new_link) {
                    Ok(_) => true,
                    Err(err) if err.is_not_found() => false,
                    Err(err) => return Err(err),
                };
                let moved = !old_present && new_present;
                if !moved && let Some(name) = in_the_way_with_pass(passes, &root, to, from)? {
                    return Ok(Some(format!(
                        "{holder}'s library already has {name}, so this song stays."
                    )));
                }
            }
        }
        Ok(None)
    }

    /// Moves the pool file and its lyrics files, then copies the covers of the folder it leaves
    /// into a new folder that has none, and tidies that folder away once nothing else is in it.
    fn move_in_pool_with_pass(&self, passes: &PassSet) -> Result<Vec<(String, String)>, GatedFsError> {
        let sidecars = self.sidecars_with_pass(passes)?;
        if self.done_with_pass(passes)? {
            return Ok(sidecars);
        }
        let leaving = match Path::new(&self.old).parent() {
            Some(parent) => covers_in_with_pass(passes, parent)?,
            None => Vec::new(),
        };
        move_pool_file_with_pass(
            passes,
            &self.places.staging,
            Path::new(&self.old),
            Path::new(&self.new),
        )?;
        let mut moved = Vec::new();
        for (from, to) in sidecars {
            let (here, there) = (
                format!("{}/{from}", self.places.pool),
                format!("{}/{to}", self.places.pool),
            );
            if gated_fs::exists(passes, &there)? {
                continue;
            }
            match move_file_with_pass(passes, &self.places.staging, Path::new(&here), Path::new(&there)) {
                Ok(()) => moved.push((from, to)),
                Err(err @ (GatedFsError::Stale(_) | GatedFsError::NeedsGate(_))) => return Err(err),
                Err(err) if is_lost_disk(&err) => return Err(err),
                Err(e) => warn!("FAMILY could not move {here} with its song: {e}"),
            }
        }
        if let Some(folder) = Path::new(&self.new).parent()
            && covers_in_with_pass(passes, folder)?.is_empty()
        {
            for cover in &leaving {
                let Some(name) = Path::new(cover).file_name() else {
                    continue;
                };
                match gated_fs::copy_atomic(passes, cover, folder.join(name)) {
                    Ok(_) => {}
                    Err(err @ (GatedFsError::Stale(_) | GatedFsError::NeedsGate(_))) => return Err(err),
                    Err(err) if is_lost_disk(&err) => return Err(err),
                    Err(e) => warn!("FAMILY could not copy {cover} with its album: {e}"),
                }
            }
        }
        if let Some(folder) = Path::new(&self.old).parent() {
            remove_lonely_covers_with_pass(passes, folder)?;
            prune_empty_with_pass(passes, folder, Path::new(&self.places.pool))?;
        }
        Ok(moved)
    }

    /// Makes `name`'s link at the new place, pointing at the moved file, with links to its moved
    /// lyrics files (`sidecars`, inside the pool) and its new folder's covers, then tidies away
    /// the folder the old link leaves once nothing else is in it. What stands at the song's new
    /// place goes on `placed` as soon as it does.
    fn relink_with_pass(
        &self,
        passes: &PassSet,
        mode: LinkMode,
        name: &str,
        sidecars: &[(String, String)],
        placed: &mut Vec<(String, AtPlace)>,
    ) -> Result<(), GatedFsError> {
        let mut moves = vec![(self.old_relative.clone(), self.new_relative.clone())];
        moves.extend(sidecars.iter().cloned());
        for (index, (from, to)) in moves.iter().enumerate() {
            let (old_link, new_link) = (self.places.under(name, from), self.places.under(name, to));
            let target = format!("{}/{to}", self.places.pool);
            let links = (old_link.as_str(), new_link.as_str());
            match move_link_with_pass(passes, &self.places.staging, mode, links, &target, to) {
                Ok(at) if index == 0 => placed.push((name.to_string(), at)),
                Ok(_) => {}
                Err(err @ (GatedFsError::Stale(_) | GatedFsError::NeedsGate(_))) => return Err(err),
                Err(err) if is_lost_disk(&err) => return Err(err),
                Err(e) => warn!("FAMILY could not move {name}'s {old_link} to {new_link}: {e}"),
            }
        }
        if let Some(folder) = Path::new(&self.new).parent() {
            for cover in covers_in_with_pass(passes, folder)? {
                let Some(relative) = self.places.relative(&cover) else {
                    continue;
                };
                let link = self.places.under(name, &relative);
                match make_link_with_pass(passes, &self.places.staging, mode, &cover, &link, &relative) {
                    Ok(_) => {}
                    Err(err @ (GatedFsError::Stale(_) | GatedFsError::NeedsGate(_))) => return Err(err),
                    Err(err) if is_lost_disk(&err) => return Err(err),
                    Err(e) => warn!("FAMILY could not give {name} {cover}: {e}"),
                }
            }
        }
        let old_link = self.places.under(name, &self.old_relative);
        if let Some(folder) = Path::new(&old_link).parent() {
            remove_lonely_covers_with_pass(passes, folder)?;
            prune_empty_with_pass(passes, folder, Path::new(&self.places.member_root(name)))?;
        }
        Ok(())
    }
}

/// What a song's own tags say its kind is, as placement decides it: a compilation by its flag,
/// its type or a Various Artists album artist; a single by its type or having no album.
fn kind_of(tags: &LayoutTags) -> LayoutKind {
    let various = tags
        .album_artist
        .as_deref()
        .is_some_and(|artist| album_identity::artist_key(artist) == album_identity::VARIOUS_ARTISTS);
    LayoutKind::of(
        tags.release_type.as_deref(),
        tags.compilation || various,
        tags.album.as_deref().is_none_or(|album| album.trim().is_empty()),
    )
}

/// How a path a layout made reads: where its album folder is, which folders an artist alone
/// names, and what the album folder's name shows.
struct Shape {
    album_at: Option<usize>,
    artist_level: Vec<bool>,
    shown: Shown,
}

/// The shape of a path `folders` deep: the template `layout` files a song of `kind` by when it
/// is that deep, else the built-in layout of that depth. None when neither is.
fn shape_of(layout: &Layout, kind: LayoutKind, folders: usize, extension: &str) -> Option<Shape> {
    let presets = [
        FolderStructure::Organized,
        FolderStructure::ByArtist,
        FolderStructure::Flat,
    ]
    .map(Layout::preset);
    let template = std::iter::once(layout.template(kind))
        .chain(presets.iter().map(|preset| preset.template(LayoutKind::Album)))
        .find(|template| template.folder_count() == folders)?;
    // Every name filled, so every folder of the template renders and says what names it.
    let probe = LayoutValues {
        artist: "a".into(),
        track_artist: "a".into(),
        album_artist: Some("a".into()),
        album: "b".into(),
        title: "c".into(),
        track: Some(1),
        disc: Some(1),
        disc_count: Some(2),
        multi_disc: true,
        year: Some(2000),
        album_type: Some("Album".into()),
        ..LayoutValues::default()
    };
    let mut artist_level = vec![false; folders];
    for name in template.render(&probe, extension, PATH_BUDGET) {
        if let Some(level) = artist_level.get_mut(name.segment) {
            *level = name.artist_level;
        }
    }
    let (year, album_type) = template.album_folder_shows();
    Some(Shape {
        album_at: template.album_folder_segment(),
        artist_level,
        shown: Shown { year, album_type },
    })
}

/// Where a file's own tags file it, before the choice a loose album leaves; or, for a file whose
/// tags cannot name the song, the path its own names settle to.
enum Filing {
    Filed(Filed),
    Path(String),
}

/// Where a song now at `relative` (a path the pool's layout made, or an older rule's) goes
/// under `root`: each name cleaned as the layout cleans one, then settled as a new song is, so it
/// joins the folder already there by that name or another spelling of it, and the folder that
/// already holds its album or its disc, whatever that is called. `tags` are the song's own. A
/// file already there by the same name or another spelling of it stays, and this one takes the
/// next free name.
fn settle_relative(
    root: &str,
    relative: &str,
    tags: Option<&LayoutTags>,
    layout: &Layout,
    budget: usize,
) -> io::Result<String> {
    let parts: Vec<&str> = relative.split('/').filter(|part| !part.is_empty()).collect();
    let Some((file, folders)) = parts.split_last() else {
        return Err(io::Error::other(format!("{relative} has no file name")));
    };
    let (stem, extension) = match file.rfind('.') {
        Some(dot) if dot > 0 => (&file[..dot], &file[dot..]),
        _ => (*file, ""),
    };
    let shape = tags.and_then(|tags| shape_of(layout, kind_of(tags), folders.len(), extension));
    let artist_level = |at: usize| {
        shape
            .as_ref()
            .and_then(|shape| shape.artist_level.get(at).copied())
            .unwrap_or(false)
    };
    let mut names: Vec<RenderedName> = folders
        .iter()
        .enumerate()
        .map(|(at, folder)| {
            let name = PathHelper::safe_name(&PathHelper::sanitize_folder_name(folder), None);
            RenderedName {
                uncut: name.clone(),
                name,
                segment: at,
                artist_level: artist_level(at),
                cap: budget,
                cut_caps: layout.cut_caps().to_vec(),
            }
        })
        .collect();
    let stem = PathHelper::safe_name(&PathHelper::clean_name(stem), Some(extension));
    names.push(RenderedName {
        uncut: stem.clone(),
        name: stem,
        segment: folders.len(),
        artist_level: false,
        cap: budget,
        cut_caps: layout.cut_caps().to_vec(),
    });

    let identity = tags.and_then(|tags| AlbumIdentity::of_files(std::slice::from_ref(tags)));
    let album_at = shape.as_ref().and_then(|shape| shape.album_at);
    let shown = shape.as_ref().map(|shape| shape.shown).unwrap_or_default();
    // A folder of another name under a parent no artist names is the album's only on a positive
    // sign.
    let positive = album_at
        .filter(|at| *at == 0 || !artist_level(at - 1))
        .and(tags)
        .map(LayoutTags::primary_credit);
    let find_album = |parent: &str| -> Option<String> {
        album_identity::find_album_folder(Path::new(parent), identity.as_ref()?, shown, positive.as_deref())
    };
    let disc = tags.and_then(|tags| tags.disc);
    let find_disc = |album_dir: &str| -> Option<String> {
        let disc = disc?;
        album_identity::disc_folders(Path::new(album_dir))
            .into_iter()
            .find(|(_, found)| *found == disc)
            .map(|(name, _)| name)
    };
    let hooks = SettleHooks {
        album: album_at.filter(|_| identity.is_some()).map(|at| AlbumHook {
            at,
            find: &find_album,
        }),
        disc: album_at
            .map(|at| at + 1)
            .filter(|at| *at < folders.len() && disc.is_some())
            .map(|at| AlbumHook { at, find: &find_disc }),
        fit: None,
    };
    let settled = PathHelper::settle(root, &names, extension, budget, hooks)?;
    Ok(match settled.taken {
        Some(_) => PathHelper::resolve_unique_path(&settled.path),
        None => settled.path,
    })
}

/// Removes cover files (or links) from a folder that holds nothing else, routed through `passes`.
fn remove_lonely_covers_with_pass(passes: &PassSet, folder: &Path) -> Result<(), GatedFsError> {
    let entries = match gated_fs::read_dir(passes, folder) {
        Ok(entries) => entries,
        Err(err) if err.is_not_found() => return Ok(()),
        Err(err) => return Err(err),
    };
    let names: Vec<PathBuf> = entries.into_iter().map(|e| folder.join(&e.name)).collect();
    let only_covers = names.iter().all(|path| {
        path.file_name().is_some_and(|name| {
            COVER_FILES
                .iter()
                .any(|cover| eq_ignore_case(cover, &name.to_string_lossy()))
        })
    });
    if only_covers {
        for path in names {
            match gated_fs::remove_file(passes, &path) {
                Ok(()) => {}
                Err(err) if err.is_not_found() => {}
                Err(err @ (GatedFsError::Stale(_) | GatedFsError::NeedsGate(_))) => return Err(err),
                Err(err) if is_lost_disk(&err) => return Err(err),
                Err(_) => {}
            }
        }
    }
    Ok(())
}

/// Removes empty folders from `folder` up to (not including) `stop`, routed through `passes`.
fn prune_empty_with_pass(passes: &PassSet, folder: &Path, stop: &Path) -> Result<(), GatedFsError> {
    let mut current = Some(folder.to_path_buf());
    while let Some(dir) = current {
        if dir == stop || !dir.starts_with(stop) {
            return Ok(());
        }
        match gated_fs::remove_dir(passes, &dir) {
            Ok(()) => {}
            Err(err) if err.is_not_found() || is_not_empty(&err) => return Ok(()),
            Err(err @ (GatedFsError::Stale(_) | GatedFsError::NeedsGate(_))) => return Err(err),
            Err(err) if is_lost_disk(&err) => return Err(err),
            Err(_) => return Ok(()),
        }
        current = dir.parent().map(Path::to_path_buf);
    }
    Ok(())
}

/// Removes every empty folder under `root` (and `root` itself when it ends up empty), and covers
/// left alone in a folder, routed through `passes`.
fn prune_folder_tree_with_pass(passes: &PassSet, root: &Path) -> Result<(), GatedFsError> {
    let entries = match gated_fs::read_dir(passes, root) {
        Ok(entries) => entries,
        Err(err) if err.is_not_found() => return Ok(()),
        Err(err) => return Err(err),
    };
    for entry in entries {
        let path = root.join(&entry.name);
        let is_dir = match entry.kind {
            Some(kind) => kind == EntryKind::Dir,
            None => gated_fs::is_dir(passes, &path)?,
        };
        if is_dir {
            prune_folder_tree_with_pass(passes, &path)?;
        }
    }
    remove_lonely_covers_with_pass(passes, root)?;
    match gated_fs::remove_dir(passes, root) {
        Ok(()) => Ok(()),
        Err(err) if err.is_not_found() || is_not_empty(&err) => Ok(()),
        Err(err @ (GatedFsError::Stale(_) | GatedFsError::NeedsGate(_))) => Err(err),
        Err(err) if is_lost_disk(&err) => Err(err),
        Err(_) => Ok(()),
    }
}

/// Creates a folder and its parents on a non-gated marker bootstrap path (used only by
/// `mint_marker_now`).
fn make_dirs(path: &Path) -> io::Result<()> {
    if path.is_dir() {
        return Ok(());
    }
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o775);
    }
    builder.create(path)
}

/// Creates a folder and its parents through `gated_fs`, group-writable for Navidrome.
fn make_dirs_with_pass(passes: &PassSet, path: &Path) -> Result<(), GatedFsError> {
    if gated_fs::is_dir(passes, path)? {
        return Ok(());
    }
    let _ = gated_fs::create_dir_all(passes, path)?;
    #[cfg(unix)]
    let _ = gated_fs::set_mode(passes, path, 0o775);
    Ok(())
}

/// Moves a file, copying it across disks, for a caller that follows it whatever the answer:
/// [`Staged::Move`].
fn move_file_with_pass(passes: &PassSet, staging: &Path, from: &Path, to: &Path) -> Result<(), GatedFsError> {
    move_with_pass(passes, staging, from, to, Staged::Move, |passes, from, to| {
        gated_fs::rename(passes, from, to).map(|_| ())
    })
}

/// Moves a pool file, copying it across disks, for a caller that takes an error as nothing moved:
/// [`Staged::MoveOrNothing`].
fn move_pool_file_with_pass(
    passes: &PassSet,
    staging: &Path,
    from: &Path,
    to: &Path,
) -> Result<(), GatedFsError> {
    move_with_pass(
        passes,
        staging,
        from,
        to,
        Staged::MoveOrNothing,
        |passes, from, to| gated_fs::rename(passes, from, to).map(|_| ()),
    )
}

/// Moves a pool file into the shared library and returns the [`CommittedPass`] of the reveal
/// rename.
fn move_pool_file_commit_with_pass(
    passes: &PassSet,
    staging: &Path,
    from: &Path,
    to: &Path,
) -> Result<CommittedPass, GatedFsError> {
    if let Some(parent) = to.parent() {
        make_dirs_with_pass(passes, parent)?;
    }
    match gated_fs::commit_rename(passes, from, to) {
        Ok((_made, committed)) => Ok(committed),
        Err(err @ (GatedFsError::Stale(_) | GatedFsError::NeedsGate(_))) => Err(err),
        Err(err) if is_lost_disk(&err) => Err(err),
        Err(_) => stage_copy_with_pass(passes, staging, from, to, Staged::MoveOrNothing),
    }
}

/// A move by `rename`: a rename, else a staged copy through `gated_fs`.
fn move_with_pass(
    passes: &PassSet,
    staging: &Path,
    from: &Path,
    to: &Path,
    staged_for: Staged,
    rename: impl Fn(&PassSet, &Path, &Path) -> Result<(), GatedFsError>,
) -> Result<(), GatedFsError> {
    if let Some(parent) = to.parent() {
        make_dirs_with_pass(passes, parent)?;
    }
    match rename(passes, from, to) {
        Ok(()) => return Ok(()),
        Err(err @ (GatedFsError::Stale(_) | GatedFsError::NeedsGate(_))) => return Err(err),
        Err(err) if is_lost_disk(&err) => return Err(err),
        Err(_) => {}
    }
    stage_copy_with_pass(passes, staging, from, to, staged_for).map(|_| ())
}

/// Each staged copy as it was about to take its name: the name, whether a file already stood
/// there, whether the copy stood beside it, and whether a record in the staging folder marked a
/// copy under way whole.
#[cfg(test)]
pub(crate) static STAGED_COPIES: std::sync::LazyLock<Mutex<Vec<(PathBuf, bool, bool, bool)>>> =
    std::sync::LazyLock::new(Mutex::default);

/// Copies a file through `gated_fs` (following a link at `from`), checking the copy's size.
fn copy_file_with_pass(passes: &PassSet, from: &Path, to: &Path) -> Result<(), GatedFsError> {
    if let Some(parent) = to.parent() {
        make_dirs_with_pass(passes, parent)?;
    }
    let length = gated_fs::stat(passes, from)?.size;
    let _ = gated_fs::copy(passes, from, to)?;
    if gated_fs::stat(passes, to)?.size != length {
        let _ = gated_fs::remove_file(passes, to);
        return Err(GatedFsError::UnrootedIo {
            op: "copy",
            path: to.to_path_buf(),
            source: io::Error::other("the copy did not match the original's size"),
        });
    }
    Ok(())
}

/// Makes a file in `root`, links to it, reads through the link, and removes both, routed through
/// `passes`.
fn probe_with_pass(passes: &PassSet, root: &Path) -> Result<bool, GatedFsError> {
    if let Err(err) = make_dirs_with_pass(passes, root) {
        if matches!(err, GatedFsError::Stale(_) | GatedFsError::NeedsGate(_)) || is_lost_disk(&err) {
            return Err(err);
        }
        return Ok(false);
    }
    let name = format!(".octo-link-probe-{}", hex::encode(rand::random::<[u8; 6]>()));
    let file = root.join(&name);
    let link = root.join(format!("{name}.link"));
    let write_res = gated_fs::write(passes, &file, b"octo");
    let works = match write_res {
        Ok(_) => match gated_fs::symlink(passes, &name, &link) {
            Ok(_) => match gated_fs::read(passes, &link) {
                Ok(read) => Ok(read == b"octo"),
                Err(err @ (GatedFsError::Stale(_) | GatedFsError::NeedsGate(_))) => Err(err),
                Err(err) if is_lost_disk(&err) => Err(err),
                Err(_) => Ok(false),
            },
            Err(err @ (GatedFsError::Stale(_) | GatedFsError::NeedsGate(_))) => Err(err),
            Err(err) if is_lost_disk(&err) => Err(err),
            Err(_) => Ok(false),
        },
        Err(err @ (GatedFsError::Stale(_) | GatedFsError::NeedsGate(_))) => Err(err),
        Err(err) if is_lost_disk(&err) => Err(err),
        Err(_) => Ok(false),
    };
    let _ = gated_fs::remove_file(passes, &link);
    let _ = gated_fs::remove_file(passes, &file);
    works
}

#[cfg(test)]
fn probe_direct(root: &Path) -> bool {
    if make_dirs(root).is_err() {
        return false;
    }
    let name = format!(".octo-link-probe-{}", hex::encode(rand::random::<[u8; 6]>()));
    let file = root.join(&name);
    let link = root.join(format!("{name}.link"));
    #[cfg(unix)]
    let link_res = std::os::unix::fs::symlink(&name, &link);
    #[cfg(not(unix))]
    let link_res: io::Result<()> = Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "links need a unix host",
    ));
    let works = std::fs::write(&file, b"octo").is_ok()
        && link_res.is_ok()
        && std::fs::read(&link).is_ok_and(|read| read == b"octo");
    let _ = std::fs::remove_file(&link);
    let _ = std::fs::remove_file(&file);
    works
}

fn pool_not_marked_line(reason: &NotMarked) -> String {
    match reason {
        NotMarked::Unreadable => "The family pool folder is not answering.".to_string(),
        NotMarked::DiskMissing { .. } | NotMarked::NoMarker => POOL_NOT_READY.to_string(),
        NotMarked::Io(err) => format!("{POOL_NOT_READY} ({err})"),
    }
}

#[async_trait]
impl PoolChecker for FamilyPool {
    fn root_path(&self) -> PathBuf {
        PathBuf::from(self.members_root())
    }

    async fn check_pool(&self, _root: &Path, tracker: Option<Arc<HandleTracker>>) -> CheckVerdict {
        let Some(pool) = self.arc() else {
            return CheckVerdict::Wait {
                root: PathBuf::from(self.members_root()),
                line: POOL_NOT_READY.to_string(),
                ask_proof: false,
            };
        };
        pool.check_for_gate(tracker).await
    }
}

#[cfg(test)]
#[path = "pool_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "pool_property_tests.rs"]
mod property_tests;

#[cfg(test)]
#[path = "pool_known_tests.rs"]
mod known_tests;

#[cfg(test)]
mod detach_tests {
    use std::path::Path;

    use crate::services::family::test_support::World;

    #[tokio::test]
    async fn detach_for_edit_sole_owner_moves_file_and_clears_pool_entry() {
        let world = World::new(None);
        let song = "Artist/Album/01 Track.flac";
        let pooled = world.pool_file(song, 128);
        let alex = world.pool.link(&pooled, "alex").await.expect("linked");

        assert_eq!(
            world.pool.is_pooled_for("alex", &alex).as_deref(),
            Some(pooled.as_str())
        );
        assert_eq!(
            world.pool.pooled_owner_of(&alex),
            Some(("alex".to_string(), pooled.clone()))
        );

        let detached = world
            .pool
            .detach_for_edit(&pooled, "alex")
            .await
            .expect("detached");
        assert!(detached);
        assert!(Path::new(&alex).is_file());
        assert!(
            !std::fs::symlink_metadata(&alex)
                .expect("lstat")
                .file_type()
                .is_symlink()
        );
        assert!(!Path::new(&pooled).exists());
        assert!(world.pool.is_pooled_for("alex", &alex).is_none());
        assert!(world.pool.store.get(&pooled).is_none());
    }

    #[tokio::test]
    async fn detach_for_edit_multi_owner_copies_member_and_preserves_other_link() {
        let world = World::new(None);
        let song = "Artist/Album/02 Shared.flac";
        let pooled = world.pool_file(song, 256);
        let alex = world.pool.link(&pooled, "alex").await.expect("linked alex");
        let sam = world.pool.link(&pooled, "sam").await.expect("linked sam");

        let detached = world
            .pool
            .detach_for_edit(&pooled, "alex")
            .await
            .expect("detached");
        assert!(detached);
        assert!(Path::new(&alex).is_file());
        assert!(
            !std::fs::symlink_metadata(&alex)
                .expect("lstat alex")
                .file_type()
                .is_symlink()
        );
        assert!(Path::new(&pooled).is_file());
        assert!(Path::new(&sam).is_file());
        assert!(world.pool.is_pooled_for("alex", &alex).is_none());
        assert_eq!(
            world.pool.is_pooled_for("sam", &sam).as_deref(),
            Some(pooled.as_str())
        );
    }
}
