//! Octo's own library service: follows `OwnLibrary:Enabled` live, opens the store, decides the
//! root (where it sits in Navidrome's library, and a re-base when it moved), runs the root's
//! scanner and watcher, follows Navidrome's scans in Navidrome mode, and closes the store after
//! the server's requests have drained.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "own-library service control watches and scan kick; holds no gate lock"
)]

use std::collections::BTreeSet;
use std::future::Future;
use std::io::{self, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use async_trait::async_trait;
use futures::FutureExt;
use futures::future::BoxFuture;
use octo_core::settings::{AppSettings, OwnLibrarySettings, SettingsStore};
use octo_library::LibPath;
use octo_library::derive::NavidromeDeriver;
use octo_library::extract::RustExtractor;
use octo_library::ids::{IdSource, OsRandom};
use octo_library::read::{AudioProperties, Extractor, ParseBudget, ReadSeek};
use octo_store::{Store, StoreError, StoreState as StoreLife, StoreStatus, WriteOptions};
use parking_lot::Mutex;
use serde::Serialize;
use tokio::sync::{Notify, mpsc, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use super::card::{self, AcceptSeen, CardFacts, CardInput, CardView, Phase, WaitingWork};
use super::carry::CarryWake;
use super::clock::{Clock, SystemClock};
use super::disk_fs::DiskFs;
use super::drain;
use super::error::LibraryError;
use super::ingest::{Ingest, IngestParts, Pending, ReadersOf};
use super::kinds::{PassKind, ReportKind};
use super::meta::{self, LibraryRow};
use super::navidrome_walk::{self, LiveNavidrome, NavidromeSync, StoredReaders, SyncParts};
use super::pass_reports;
use super::pending_move;
use super::placement::{self, AdminList, LibraryList, NavLibrary, Target, Verified};
use super::proof;
use super::report::{NavidromeSink, OctoSink, OwnDoors};
use super::reports::{self, StoredReport};
use super::root_change::{self, Judged, MAIN_LIBRARY, PARKED_LIBRARIES, RebaseInput, Relation};
use super::rows;
use super::scan_follow::{self, FollowDeps, FollowHooks, FollowTimes, NavidromeFollow, SyncFollow};
use super::scanner::{
    AcceptMode, PassError, PassHooks, PassOutcome, PassRequest, ReaderSet, RootCounts, ScanDeps, Scanner,
    WindowMark, recover_album_refresh, write_lib,
};
use super::schema;
use super::seam::{RootSeam, SeamConfig};
use super::seam_types::RootFs;
use super::seam_types::{SeamError, to_stored};
use super::skips::SkipRules;
use super::state::{LibraryState, LibraryStateCell, Mounted, ScanNoticeCell, StoreState};
use super::timer::{RealTimer, Timer};
use super::watcher::{FsEvent, RootTasks, spawn_root_with_gate};
use super::witness_copy::{
    OctoChange, ReadCopy, RealWitnessCopyOps, WitnessCopyOps, WitnessTracker, read_copy,
};
use crate::services::common::MusicFolder;
use crate::services::common::folder_token;
use crate::services::family::NavidromeAdmin;
use crate::services::gate::check::{CheckReport, CheckVerdict, MusicRootChecker};
use crate::services::gate::file_lock::{FileLocks, StreamRegistry};
use crate::services::gate::gated_fs::{
    HandleTracker, MusicSink, RootDir, Target as GateTarget, WriteHooks, normalize_lexical,
};
use crate::services::gate::tag_commit::{self, CopyCheck, RealFreeSpace, RetagDoor, TagCommitEnv};
use crate::services::gate::tag_journal::TagJournal;
use crate::services::gate::{GateParts, PlacementGate};
use crate::services::library::NavidromePlaylistApi;
use crate::services::library::library_edit_service::LibraryRescan;
use crate::services::subsonic::NavidromeIdentityService;

/// The library's file, beside `settings.json`.
pub const LIBRARY_DB: &str = "library.db";

/// How long a request waits for a library database that is still opening. It covers an ordinary
/// start and the five seconds a server watches another one's owner file, and an app still gets
/// its answer before it gives up on the server.
pub const REQUEST_OPEN_WAIT: Duration = Duration::from_secs(8);

/// How long an import waits for a library database that is still opening. The person who started
/// it expects minutes of work, so a slow first open (a schema upgrade) is worth waiting out.
pub const IMPORT_OPEN_WAIT: Duration = Duration::from_secs(30);

const NO_FOLDER: &str =
    "Octo does not know the music folder yet. It learns it from Navidrome, or from the download path.";
const NO_FOLDER_OCTO: &str = "Octo does not know the music folder yet. Choose it on the Library folder page.";
const NONE_FITS: &str = "The music folder moved and its songs are not where they were. Octo checks the new folder before it changes anything.";

/// Who serves the music: Navidrome, with Octo following it, or Octo itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Navidrome serves the music; Octo follows its scans and adopts its ids.
    Navidrome,
    /// Octo serves the music; no setting picks it yet, so only tests build it.
    Octo,
}

/// The extractor one switch-on reads with, and how to stop its children.
#[derive(Clone)]
pub struct Extracting {
    pub extractor: Arc<dyn Extractor>,
    pub shutdown: Arc<dyn Fn() + Send + Sync>,
}

pub type OpenStore = Arc<dyn Fn(&Path) -> Result<Store, StoreError> + Send + Sync>;
pub type MakeRootFs =
    Arc<dyn Fn(&Path, Option<mpsc::UnboundedSender<FsEvent>>) -> Arc<dyn RootFs> + Send + Sync>;
pub type MakeExtractor = Arc<dyn Fn() -> Extracting + Send + Sync>;
pub type MakeIds = Arc<dyn Fn() -> Box<dyn IdSource> + Send + Sync>;
pub type MusicRoot = Arc<dyn Fn() -> Option<PathBuf> + Send + Sync>;
pub type FolderExists = Arc<dyn Fn(&Path) -> bool + Send + Sync>;
pub type MakeFollow = Arc<dyn Fn() -> Arc<dyn NavidromeFollow> + Send + Sync>;

/// What the tests replace.
#[derive(Clone)]
pub struct Seams {
    pub open_store: OpenStore,
    pub root_fs: MakeRootFs,
    pub extractor: MakeExtractor,
    pub ids: MakeIds,
    pub clock: Arc<dyn Clock>,
    pub timer: Arc<dyn Timer>,
    pub mode: Mode,
    /// `None`: the shared [`MusicFolder`] (`ServiceParts::music_folder`).
    pub music_root: Option<MusicRoot>,
    pub folder_exists: FolderExists,
    /// Whether the music folder is known at start; production waits for `first_run`'s detection.
    pub folder_known: bool,
    pub follow_times: FollowTimes,
    /// `None`: Navidrome itself, through Octo's admin sign-in.
    pub follow: Option<MakeFollow>,
    /// `None`: Navidrome's `/api/library` and `/api/song`, through Octo's admin sign-in.
    pub libraries: Option<Arc<dyn LibraryList>>,
}

impl Seams {
    pub fn real() -> Seams {
        Seams {
            open_store: Arc::new(|path: &Path| {
                Store::open_with(
                    path,
                    schema::schema(),
                    crate::services::user_data::rule_fns::library_open_options(),
                )
            }),
            root_fs: Arc::new(|root: &Path, events: Option<mpsc::UnboundedSender<FsEvent>>| {
                Arc::new(DiskFs::new(root.to_path_buf(), events)) as Arc<dyn RootFs>
            }),
            extractor: Arc::new(|| {
                let rust = RustExtractor::new(Some(PathBuf::from("ffprobe")));
                let stop = Arc::clone(&rust);
                Extracting {
                    extractor: rust,
                    shutdown: Arc::new(move || stop.shutdown()),
                }
            }),
            ids: Arc::new(|| Box::new(OsRandom) as Box<dyn IdSource>),
            clock: Arc::new(SystemClock),
            timer: RealTimer::new(),
            mode: Mode::Navidrome,
            music_root: None,
            folder_exists: Arc::new(|folder: &Path| folder.is_dir()),
            folder_known: false,
            follow_times: FollowTimes::default(),
            follow: None,
            libraries: None,
        }
    }
}

/// Whether a present folder has never recorded its sidecar lyrics (rows from before they were
/// recorded). One whole listing fills them all.
async fn lyrics_unknown(store: &Store) -> bool {
    store
        .read(|conn| {
            conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM folder WHERE lyrics IS NULL AND missing_since IS NULL)",
                [],
                |row| row.get::<_, bool>(0),
            )
        })
        .await
        .unwrap_or(false)
}

pub struct NavidromeParts {
    pub identity: NavidromeIdentityService,
    pub admin: Arc<NavidromeAdmin>,
    pub api: Arc<NavidromePlaylistApi>,
}

pub struct ServiceParts {
    pub settings: Arc<SettingsStore>,
    pub config_dir: PathBuf,
    /// `None` in Octo mode: nothing here talks to Navidrome.
    pub navidrome: Option<NavidromeParts>,
    /// Ids held outside the store (`ExternalIdRegistry::peek`).
    pub reserved: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    /// Told whenever Octo starts a Navidrome scan.
    pub kick: Arc<Notify>,
    /// The shared music folder every writer and reader resolves against.
    pub music_folder: MusicFolder,
    pub gate: GateParts,
    pub seams: Seams,
}

/// What the dashboard asks of `accept-root`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AcceptAsk {
    Preview,
    /// Apply, while the root still shows the counts the admin confirmed.
    Apply(RootCounts),
}

/// Why a dashboard request was not done.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    Off,
    NotOpen(String),
    NotUnproven,
    NoCounts,
    NotDamaged,
    Store(String),
}

impl Refusal {
    pub fn status_code(&self) -> axum::http::StatusCode {
        use axum::http::StatusCode;
        match self {
            Refusal::NoCounts => StatusCode::BAD_REQUEST,
            Refusal::Store(_) => StatusCode::SERVICE_UNAVAILABLE,
            Refusal::Off | Refusal::NotOpen(_) | Refusal::NotUnproven | Refusal::NotDamaged => {
                StatusCode::CONFLICT
            }
        }
    }

    pub fn words(&self) -> String {
        match self {
            Refusal::Off => "Octo's own library is off. Turn it on under Library folder.".to_owned(),
            Refusal::NotOpen(why) => format!("Octo's own library is not ready: {why}."),
            Refusal::NotUnproven => {
                "The music folder is already the library; there is nothing to accept.".to_owned()
            }
            Refusal::NoCounts => {
                "Send the counts you confirmed, so Octo applies only what you saw.".to_owned()
            }
            Refusal::NotDamaged => "Only a damaged library database is rebuilt; this one is fine.".to_owned(),
            Refusal::Store(error) => format!("The library database did not answer: {error}."),
        }
    }

    /// The bare reason, for a caller that names what it was doing.
    pub fn reason(&self) -> String {
        match self {
            Refusal::NotOpen(why) | Refusal::Store(why) => why.clone(),
            other => other.words(),
        }
    }
}

/// The store's facts for the dashboard.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StoreFacts {
    pub state: String,
    pub lock: String,
    pub fs_type: String,
    pub file_bytes: u64,
    pub schema_version: u32,
    /// The live generation of the library file (0 is `library.db` itself).
    pub generation: u64,
    pub note: Option<String>,
    pub last_error: Option<String>,
}

impl From<&StoreStatus> for StoreFacts {
    fn from(status: &StoreStatus) -> StoreFacts {
        StoreFacts {
            state: status.state.describe(),
            lock: format!("{:?}", status.lock),
            fs_type: status.fs_type.clone(),
            file_bytes: status.file_bytes,
            schema_version: status.schema_version,
            generation: status.generation,
            note: status.note.clone(),
            last_error: status.last_error.clone(),
        }
    }
}

/// The `GET status` answer.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub enabled: bool,
    pub mode: Mode,
    pub library: LibraryState,
    pub store: Option<StoreFacts>,
    pub root: Option<String>,
    pub card: CardView,
}

/// One switch-on: its store, its extractor and its life task.
struct Life {
    store: Store,
    extracting: Extracting,
    cancel: CancellationToken,
    task: Option<JoinHandle<()>>,
}

/// Background retry loop when `open_store` fails during `turn_on`.
struct OpenRetry {
    cancel: CancellationToken,
    task: Option<JoinHandle<()>>,
}

/// A parent/child root move whose probes did not fit yet: we keep the stored `library.root`
/// untouched so a remount still rebases cleanly, while running the scanner on `root` so the admin
/// can preview counts and accept or re-check.
#[derive(Clone)]
struct DeferredRebase {
    lib: i64,
    root: PathBuf,
    navidrome_library_id: i64,
    prefix: LibPath,
}

/// Settles a known replacement once its caller's file operation ended.
pub trait KnownSettle: Send {
    /// The new file is in place: the replaced songs take it and keep their ids.
    fn landed(self: Box<Self>) -> BoxFuture<'static, ()>;
    /// The file operation failed or the file went elsewhere: settled from what is on disk.
    fn failed(self: Box<Self>) -> BoxFuture<'static, ()>;
}

/// A recorded known replacement waiting for its file. Dropped unsettled, the library settles it
/// from the disk before its next pass.
pub struct KnownReplace(Box<dyn KnownSettle>);

impl KnownReplace {
    pub fn new(settle: Box<dyn KnownSettle>) -> KnownReplace {
        KnownReplace(settle)
    }

    /// The new file is in place.
    pub async fn landed(self) {
        self.0.landed().await;
    }

    /// The file operation failed, or the file landed somewhere else.
    pub async fn failed(self) {
        self.0.failed().await;
    }
}

/// Where Octo records that a file it is about to place replaces songs the library already has,
/// so those songs keep their ids whatever the new file is called.
#[async_trait]
pub trait KnownReplacements: Send + Sync {
    /// Records that the songs at `olds` (absolute paths, each in whichever library holds it) are
    /// replaced by the file about to appear at `new`. `None` when nothing was recorded: no
    /// running library holds `new`, none of `olds` is a song, or the library refused.
    async fn begin(&self, olds: &[PathBuf], new: &Path) -> Option<KnownReplace>;
}

/// What the music write funnel shares with the rest of the server.
pub struct WriteParts {
    pub journal: Arc<dyn TagJournal>,
    pub locks: Arc<FileLocks>,
    pub streams: Arc<StreamRegistry>,
    /// How long a write in place waits for streams of the file to end.
    pub stream_wait: Duration,
    /// The app's stop.
    pub cancel: CancellationToken,
    /// Asks Navidrome to rescan, for Navidrome mode.
    pub rescan: Arc<LibraryRescan>,
    pub runtime: tokio::runtime::Handle,
}

/// What [`OwnLibraryService::install_write_hooks`] set up: the Octo-mode sink, whose worker the
/// caller runs, and the tag funnel's setup, for start-up recovery.
pub struct WritesInstalled {
    pub sink: Option<Arc<OctoSink>>,
    pub env: Arc<TagCommitEnv>,
}

/// Two lengths closer than this are the same.
const SAME_LENGTH_MS: i64 = 100;

/// The copy check over Octo's own extractor: both files read, the same codec, and lengths within
/// a tenth of a second.
struct ServiceCopyCheck {
    service: Weak<OwnLibraryService>,
    /// An extractor without `ffprobe`, for when the library is not running.
    spare: OnceLock<Arc<dyn Extractor>>,
}

impl ServiceCopyCheck {
    fn extractor(&self) -> Arc<dyn Extractor> {
        let running = self.service.upgrade().and_then(|service| {
            let live = service.live.lock();
            live.root
                .as_ref()
                .map(|root| Arc::clone(&root.scanner.readers().extractor))
        });
        match running {
            Some(extractor) => extractor,
            None => Arc::clone(
                self.spare
                    .get_or_init(|| RustExtractor::new(None) as Arc<dyn Extractor>),
            ),
        }
    }
}

fn audio_of(
    extractor: &dyn Extractor,
    file: &mut dyn ReadSeek,
    name: &LibPath,
) -> Result<AudioProperties, String> {
    let size = file.seek(SeekFrom::End(0)).map_err(|error| error.to_string())?;
    file.seek(SeekFrom::Start(0)).map_err(|error| error.to_string())?;
    extractor
        .extract(file, name, size, &ParseBudget::new())
        .map(|read| read.audio)
        .map_err(|error| error.to_string())
}

impl CopyCheck for ServiceCopyCheck {
    fn same_audio(
        &self,
        original: &mut dyn ReadSeek,
        copy: &mut dyn ReadSeek,
        path: &Path,
    ) -> Result<(), String> {
        let extractor = self.extractor();
        let name = LibPath::from_os(path.file_name().unwrap_or_default());
        let was = audio_of(&*extractor, original, &name)
            .map_err(|error| format!("the file could not be read: {error}"))?;
        let now = audio_of(&*extractor, copy, &name)
            .map_err(|error| format!("the copy could not be read: {error}"))?;
        if now.codec != was.codec {
            return Err(format!(
                "the copy reads as {} where the file was {}",
                now.codec, was.codec
            ));
        }
        if (now.duration_ms - was.duration_ms).abs() > SAME_LENGTH_MS {
            return Err(format!(
                "the copy is {} ms long where the file was {} ms",
                now.duration_ms, was.duration_ms
            ));
        }
        Ok(())
    }
}

/// What the routes and the download path reach while the library is on.
#[derive(Clone, Default)]
struct Live {
    store: Option<Store>,
    root: Option<RootLive>,
}

#[derive(Clone)]
struct RootLive {
    root: PathBuf,
    /// The music folder the root was decided from.
    from: PathBuf,
    scanner: Scanner,
    ingest: Ingest,
    deferred_rebase: Option<DeferredRebase>,
}

/// Running tasks for a secondary library (`lib > 1`, such as a Family member's personal library).
struct SecondaryRoot {
    root: PathBuf,
    scanner: Scanner,
    /// The door for files Octo places in this library.
    ingest: Ingest,
    /// The scanner's state handle: its commits count toward every root's commits, and tests read
    /// the member library's state through it.
    state: LibraryStateCell,
    cancel: CancellationToken,
    tasks: Option<RootTasks>,
    _events: mpsc::UnboundedSender<FsEvent>,
}

impl SecondaryRoot {
    async fn stop(mut self) {
        self.cancel.cancel();
        if let Some(tasks) = self.tasks.take() {
            let _ = tasks.scanner.await;
            let _ = tasks.watcher.await;
        }
    }
}

impl Drop for SecondaryRoot {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// A root's running tasks.
struct Running {
    cancel: CancellationToken,
    tasks: RootTasks,
    follow: Option<JoinHandle<()>>,
    /// Kept so a watcher with no events (Navidrome mode, `Watch` off) waits instead of ending.
    _events: mpsc::UnboundedSender<FsEvent>,
}

enum Started {
    Running(Running),
    /// The root cannot be decided now; tried again after `ProofRetrySeconds`.
    Retry(String),
    /// Something needs a person or a change; tried again when the folder or the store changes.
    Failed(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stop {
    Cancel,
    Again,
}

pub struct OwnLibraryService {
    settings: Arc<SettingsStore>,
    config_dir: PathBuf,
    navidrome: Option<NavidromeParts>,
    reserved: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    kick: Arc<Notify>,
    seams: Seams,
    music_root: MusicRoot,
    gate: GateParts,
    witness_tracker: Arc<WitnessTracker>,
    /// Seam used by gate checks from library-on, including while the store is closed or opening.
    check_seam: Mutex<Option<(PathBuf, Arc<RootSeam>)>>,
    proof_passes_asked: AtomicU64,
    pending_proof_pass: AtomicBool,
    /// Navidrome's libraries; `None` in Octo mode.
    libraries: Option<Arc<dyn LibraryList>>,
    state: LibraryStateCell,
    scan: ScanNoticeCell,
    own: watch::Sender<OwnLibrarySettings>,
    folder_known: watch::Sender<bool>,
    /// The root's placement or `Watch` changed: the life task decides the root again.
    relocate: Notify,
    /// Counts whole passes that ended.
    wholes: watch::Sender<u64>,
    /// Counts `Started::Retry` outcomes (card `root_line` updated).
    retries: watch::Sender<u64>,
    /// True while `life` is waiting inside `Started::Retry` so `apply` can wake it cleanly.
    retrying: AtomicBool,
    /// Wakes `Started::Retry` when settings or folder configuration change while waiting.
    retry_wake: watch::Sender<u64>,
    /// Serializes switching on, off and the worker's stop.
    switch: tokio::sync::Mutex<()>,
    /// Serializes secondary-library sync and teardown so no watcher or task can outlive stop.
    secondary_sync: tokio::sync::Mutex<()>,
    life: Mutex<Option<Life>>,
    open_retry: Mutex<Option<OpenRetry>>,
    live: Mutex<Live>,
    secondary_roots: Mutex<std::collections::HashMap<i64, SecondaryRoot>>,
    facts: Mutex<CardFacts>,
    ingest_calls: AtomicU64,
    /// The carry worker's wake, set once by `AppState`; every committed write rings it.
    carry_wake: Arc<OnceLock<Arc<CarryWake>>>,
    /// Reads the song ids the trash notes name, for the one-time `missing_kind` fill.
    trash_notes: OnceLock<missing_kind::TrashNotes>,
}

fn into_store(error: LibraryError) -> StoreError {
    match error {
        LibraryError::Sql(error) => StoreError::Sql(error),
        other => StoreError::Refused(other.to_string()),
    }
}

fn mirrored(state: &StoreLife) -> StoreState {
    match state {
        StoreLife::Open | StoreLife::WriteFailed { .. } => StoreState::Open,
        StoreLife::Held { .. } => StoreState::Held,
        StoreLife::Corrupt { .. } => StoreState::Corrupt,
        StoreLife::TakenOver { .. } => StoreState::Fenced,
        _ => StoreState::Closed,
    }
}

/// The shared music folder resolved to an absolute path, or `None` while blank.
fn real_music_root(folder: MusicFolder) -> MusicRoot {
    Arc::new(move || {
        let current = folder.current_string();
        let current = current.trim();
        if current.is_empty() {
            return None;
        }
        std::path::absolute(current).ok()
    })
}

fn no_folder_words(octo_mode: bool) -> &'static str {
    if octo_mode { NO_FOLDER_OCTO } else { NO_FOLDER }
}

/// The quarantine folder inside the root, when it lies there.
fn trash_in(music_root: &Path, root: &Path, settings: &AppSettings) -> Option<LibPath> {
    let trash = music_root.join(settings.library_actions.effective_quarantine_directory());
    trash
        .strip_prefix(root)
        .ok()
        .map(|inside| LibPath::from_os(inside.as_os_str()))
}

fn make_readers(
    extractor: &Arc<dyn Extractor>,
    stored: &StoredReaders,
    trash: Option<LibPath>,
    watching: bool,
    navidrome_library_id: i64,
    prefix: LibPath,
) -> ReaderSet {
    let skips = SkipRules::new(&stored.settings, stored.version, trash, watching);
    ReaderSet::new(
        Arc::clone(extractor),
        Arc::new(NavidromeDeriver::new()),
        stored.settings.clone(),
        stored.rules.clone(),
        stored.version,
        skips,
        navidrome_library_id,
        prefix,
    )
}

fn stored_main(conn: &rusqlite::Connection) -> rusqlite::Result<Option<LibraryRow>> {
    let Some(text) = meta::get(conn, MAIN_LIBRARY)? else {
        return Ok(None);
    };
    match text.parse::<i64>() {
        Ok(lib) => meta::library(conn, lib),
        Err(_) => Ok(None),
    }
}

/// The main library: the one the store names, else the one over `root`, else a new one, which the
/// store then names. Whoever asks first after an open makes it, and everyone after finds it.
fn main_library(
    conn: &rusqlite::Connection,
    root: &Path,
    navidrome_library_id: i64,
    prefix: &LibPath,
    now_ms: i64,
) -> rusqlite::Result<i64> {
    if let Some(row) = stored_main(conn)? {
        return Ok(row.lib);
    }
    let lib = match meta::library_over(conn, root)? {
        Some(lib) => lib,
        None => meta::create_library(conn, "Music", root, navidrome_library_id, prefix, now_ms)?,
    };
    meta::set(conn, MAIN_LIBRARY, &lib.to_string())?;
    Ok(lib)
}

/// The placement the store holds, for when Navidrome cannot be asked.
fn stored_target(stored: &Option<LibraryRow>, music_root: &Path) -> Target {
    match stored {
        Some(row) => Target {
            root: row.root.clone(),
            library: Some(NavLibrary {
                id: row.navidrome_library_id,
                name: row.name.clone(),
                folder: row.root.clone(),
                path: String::new(),
            }),
            prefix: row.navidrome_prefix.clone(),
            by_name: true,
        },
        None => Target {
            root: music_root.to_path_buf(),
            library: None,
            prefix: LibPath::root(),
            by_name: true,
        },
    }
}

fn multi_library_summary(libraries: &[NavLibrary], chosen: Option<&NavLibrary>) -> (Option<String>, usize) {
    if libraries.len() <= 1 {
        return (None, 0);
    }
    let name = chosen.map(|library| {
        if !library.name.is_empty() {
            library.name.clone()
        } else {
            library.folder.display().to_string()
        }
    });
    let others = libraries.len().saturating_sub(usize::from(chosen.is_some()));
    (name, others)
}

async fn mirror_store(
    store: Store,
    state: LibraryStateCell,
    gate: Arc<PlacementGate>,
    witness_tracker: Arc<WitnessTracker>,
    cancel: CancellationToken,
) {
    let mut receiver = store.state();
    loop {
        let now = mirrored(&receiver.borrow_and_update());
        let prev = state.get().store;
        if prev != now {
            state.update(|state| state.store = now);
            if prev == StoreState::Open && now != StoreState::Open {
                witness_tracker.reset_synced();
                gate.trust_lowered(GateTarget::MusicRoot);
            }
        }
        tokio::select! {
            () = cancel.cancelled() => return,
            changed = receiver.changed() => {
                if changed.is_err() {
                    return;
                }
            }
        }
    }
}

impl OwnLibraryService {
    pub fn new(parts: ServiceParts) -> Arc<OwnLibraryService> {
        let music_root = parts
            .seams
            .music_root
            .clone()
            .unwrap_or_else(|| real_music_root(parts.music_folder));
        let libraries = match parts.seams.mode {
            Mode::Octo => None,
            Mode::Navidrome => parts.seams.libraries.clone().or_else(|| {
                parts.navidrome.as_ref().map(|navidrome| {
                    Arc::new(AdminList::new(Arc::clone(&navidrome.admin))) as Arc<dyn LibraryList>
                })
            }),
        };
        let own = parts.settings.current().own_library.clone();
        let witness_tracker = WitnessTracker::new(parts.config_dir.clone(), Arc::new(RealWitnessCopyOps));
        let service = Arc::new(OwnLibraryService {
            settings: parts.settings,
            config_dir: parts.config_dir,
            navidrome: parts.navidrome,
            reserved: parts.reserved,
            kick: parts.kick,
            folder_known: watch::channel(parts.seams.folder_known).0,
            seams: parts.seams,
            music_root,
            gate: parts.gate,
            witness_tracker,
            check_seam: Mutex::new(None),
            proof_passes_asked: AtomicU64::new(0),
            pending_proof_pass: AtomicBool::new(false),
            libraries,
            state: LibraryStateCell::new(),
            scan: ScanNoticeCell::new(Default::default()),
            own: watch::channel(own).0,
            relocate: Notify::new(),
            wholes: watch::channel(0).0,
            retries: watch::channel(0).0,
            retrying: AtomicBool::new(false),
            retry_wake: watch::channel(0).0,
            switch: tokio::sync::Mutex::new(()),
            secondary_sync: tokio::sync::Mutex::new(()),
            life: Mutex::new(None),
            open_retry: Mutex::new(None),
            live: Mutex::new(Live::default()),
            secondary_roots: Mutex::new(std::collections::HashMap::new()),
            facts: Mutex::new(CardFacts::default()),
            ingest_calls: AtomicU64::new(0),
            carry_wake: Arc::new(OnceLock::new()),
            trash_notes: OnceLock::new(),
        });
        service
            .gate
            .gate
            .attach_music_root_checker(Arc::clone(&service) as Arc<dyn MusicRootChecker>);
        service
    }

    pub fn state(&self) -> LibraryStateCell {
        self.state.clone()
    }

    pub fn scan_notice(&self) -> ScanNoticeCell {
        self.scan.clone()
    }

    /// The live SQLite store handle while Octo's own library is running.
    pub fn live_store(&self) -> Option<Store> {
        self.live.lock().store.clone()
    }

    /// Waits while the library database is opening, for at most `wait`. Returns at once in every
    /// other state, and as soon as the library is told to stop.
    pub async fn wait_while_opening(&self, wait: Duration) {
        let Some(store) = self.live_store() else {
            return;
        };
        if *store.state().borrow() != StoreLife::Opening {
            return;
        }
        let Some(stopping) = self.life.lock().as_ref().map(|life| life.cancel.clone()) else {
            return;
        };
        let until = self.seams.timer.now() + wait;
        tokio::select! {
            _ = store.wait_state(|state| *state != StoreLife::Opening) => {}
            () = stopping.cancelled() => {}
            () = self.seams.timer.sleep_until(until) => {}
        }
    }

    /// [`Self::live_store`] for a request, after an opening database had [`REQUEST_OPEN_WAIT`] to
    /// open. A store that is not open then, or cannot name its main library, answers the request's
    /// own read or write with its own words.
    pub async fn request_store(&self) -> Option<Store> {
        if *self.live_store()?.state().borrow() == StoreLife::Opening {
            let _ = self.opened_store(REQUEST_OPEN_WAIT).await;
        }
        self.live_store()
    }

    /// The library's store, once it takes reads and writes and, in Octo mode, has its main library.
    /// An opening store is waited for, for at most `wait`; one that is held, damaged, too new, taken
    /// over, failed or closed refuses at once with its own words.
    pub async fn opened_store(&self, wait: Duration) -> Result<Store, Refusal> {
        self.wait_while_opening(wait).await;
        let store = self.open_store()?;
        let state = store.state().borrow().clone();
        if !state.is_usable() {
            return Err(Refusal::NotOpen(state.describe()));
        }
        self.name_main_library(&store)
            .await
            .map_err(|error| Refusal::Store(error.to_string()))?;
        Ok(store)
    }

    /// Octo mode: gives a new store its main library, so a caller that arrives before the library's
    /// own start never adds another one over the same folder.
    async fn name_main_library(&self, store: &Store) -> Result<(), StoreError> {
        if !self.octo_mode() || store.read(stored_main).await?.is_some() {
            return Ok(());
        }
        let Some(root) = (self.music_root)() else {
            return Ok(());
        };
        let now = self.seams.clock.now_ms();
        store
            .write_with(WriteOptions { durable: true }, move |ctx| {
                Ok(main_library(ctx, &root, 1, &LibPath::root(), now)?)
            })
            .await?;
        self.committed();
        Ok(())
    }

    /// [`Self::opened_store`] while Octo's own library runs, and `None` while it does not.
    pub async fn opened_store_if_on(&self, wait: Duration) -> Result<Option<Store>, Refusal> {
        if self.live_store().is_none() {
            return Ok(None);
        }
        self.opened_store(wait).await.map(Some)
    }

    /// Path of the own-library SQLite database file in the config folder.
    pub fn db_path(&self) -> PathBuf {
        crate::services::config_folder::at(&self.config_dir, LIBRARY_DB)
    }

    /// Placement gate parts handed to this service at construction.
    #[allow(dead_code)]
    pub(crate) fn gate_parts(&self) -> &GateParts {
        &self.gate
    }

    /// Shared in-memory witness tracker and durable copy writer.
    pub fn witness_tracker(&self) -> &Arc<WitnessTracker> {
        &self.witness_tracker
    }

    /// Replaces the witness-copy file operations seam (used by tests).
    pub fn set_witness_copy_ops(&self, ops: Arc<dyn WitnessCopyOps>) {
        self.witness_tracker.set_ops(ops);
    }

    /// Reports a file retag, move, or removal performed by Octo so the live witness set stays
    /// accurate without blocking the caller on disk I/O.
    pub fn octo_changed(&self, change: OctoChange) {
        let (seam, store_lib) = {
            let live = self.live.lock();
            let seam = live.root.as_ref().map(|r| r.scanner.seam().clone());
            let store_lib = match (&live.store, &live.root) {
                (Some(store), Some(root)) => Some((store.clone(), root.scanner.lib())),
                _ => None,
            };
            (seam, store_lib)
        };
        self.witness_tracker.note_octo_change(change, seam, store_lib);
    }

    /// Requests one coalesced whole proof pass on the active scanner (or queues it until the
    /// scanner starts).
    pub fn request_proof_pass(&self) {
        self.proof_passes_asked.fetch_add(1, Ordering::AcqRel);
        if let Some(root) = self.live.lock().root.clone() {
            root.scanner.request(PassRequest::Whole {
                full: false,
                accept: AcceptMode::No,
            });
        } else {
            self.pending_proof_pass.store(true, Ordering::Release);
        }
    }

    /// Total number of proof passes requested through [`Self::request_proof_pass`].
    pub fn proof_passes_asked(&self) -> u64 {
        self.proof_passes_asked.load(Ordering::Acquire)
    }

    fn wire_seam_gate(&self, seam: &Arc<RootSeam>) {
        let gate_open = Arc::clone(&self.gate.gate);
        seam.set_on_breaker_open(Some(Arc::new(move |_kind| {
            gate_open.trust_lowered(GateTarget::MusicRoot);
        })));
        let gate_close = Arc::clone(&self.gate.gate);
        seam.set_on_breaker_close(Some(Arc::new(move || {
            gate_close.watch_event(GateTarget::MusicRoot);
        })));
    }

    /// Returns the active root's seam when running, or an owned check seam for `root` while the
    /// store is closed or opening.
    pub(crate) fn seam_for_root(&self, root: &Path) -> Arc<RootSeam> {
        let norm = normalize_lexical(root).path;
        if let Some(live_root) = self.live.lock().root.as_ref()
            && normalize_lexical(&live_root.root).path == norm
        {
            return live_root.scanner.seam().clone();
        }
        let mut slot = self.check_seam.lock();
        if let Some((cached_root, cached_seam)) = slot.as_ref()
            && *cached_root == norm
        {
            return Arc::clone(cached_seam);
        }
        let fs = (self.seams.root_fs)(&norm, None);
        let seam = RootSeam::new(
            fs,
            Arc::clone(&self.seams.clock),
            self.state.clone(),
            SeamConfig::from_settings(&self.own.borrow()),
        );
        self.wire_seam_gate(&seam);
        *slot = Some((norm, Arc::clone(&seam)));
        seam
    }

    /// `first_run` found (or failed to find) Navidrome's music folder: the root can be decided.
    pub fn music_folder_known(&self) {
        self.folder_known.send_replace(true);
    }

    /// The `OwnLibrary` worker: follows the settings until `stopping`, then stops passes and the
    /// watcher. The store stays open for the drain (`close_after_drain`).
    pub async fn run(self: Arc<Self>, stopping: CancellationToken) -> anyhow::Result<()> {
        let mut settings = self.settings.subscribe();
        loop {
            let current = settings.borrow_and_update().clone();
            self.apply(&current).await;
            tokio::select! {
                () = stopping.cancelled() => break,
                changed = settings.changed() => {
                    if changed.is_err() {
                        break;
                    }
                }
            }
        }
        self.stop_work().await;
        Ok(())
    }

    async fn apply(self: &Arc<Self>, settings: &AppSettings) {
        let own = settings.own_library.clone();
        let enabled = self.is_enabled(&own);
        let watch_changed = self.own.borrow().watch != own.watch;
        self.own.send_if_modified(|held| {
            if *held == own {
                false
            } else {
                *held = own.clone();
                true
            }
        });
        if enabled {
            self.turn_on().await;
        } else {
            self.turn_off().await;
        }
        let root = self.live.lock().root.clone();
        if let Some(root) = root {
            root.scanner.seam().set_config(SeamConfig::from_settings(&own));
            let music = (self.music_root)();
            let moved = music.as_ref().is_some_and(|music| *music != root.from);
            let trash_moved = music.is_some_and(|music| {
                trash_in(&music, &root.root, settings) != root.scanner.readers().skips.trash
            });
            if moved
                || trash_moved
                || root.deferred_rebase.is_some()
                || (watch_changed && self.seams.mode == Mode::Octo)
            {
                self.relocate.notify_one();
            }
        } else if enabled && self.retrying.load(Ordering::Acquire) {
            self.retry_wake.send_modify(|count| *count += 1);
        }
    }

    fn is_enabled(&self, own: &OwnLibrarySettings) -> bool {
        own.enabled || self.settings.startup_mode().is_octo()
    }

    fn is_enabled_now(&self) -> bool {
        self.is_enabled(&self.own.borrow())
    }

    fn start_life_locked(self: &Arc<Self>, store: Store) {
        let extracting = (self.seams.extractor)();
        {
            let mut facts = self.facts.lock();
            *facts = CardFacts::default();
            facts.phase = Phase::Opening;
        }
        self.state.update(|state| state.enabled = true);
        self.gate.gate.trust_lowered(GateTarget::MusicRoot);
        *self.live.lock() = Live {
            store: Some(store.clone()),
            root: None,
        };
        let cancel = CancellationToken::new();
        let task = tokio::spawn(Arc::clone(self).life(store.clone(), extracting.clone(), cancel.clone()));
        *self.life.lock() = Some(Life {
            store,
            extracting,
            cancel,
            task: Some(task),
        });
        info!("Octo's own library is on");
    }

    fn ensure_open_retry_locked(self: &Arc<Self>) {
        let mut slot = self.open_retry.lock();
        if slot.is_some() {
            return;
        }
        let cancel = CancellationToken::new();
        let task = tokio::spawn(Arc::clone(self).open_retry_loop(cancel.clone()));
        *slot = Some(OpenRetry {
            cancel,
            task: Some(task),
        });
    }

    async fn stop_open_retry(&self) {
        let retry = self.open_retry.lock().take();
        if let Some(retry) = retry {
            retry.cancel.cancel();
            if let Some(task) = retry.task {
                let _ = task.await;
            }
        }
    }

    async fn open_retry_loop(self: Arc<Self>, cancel: CancellationToken) {
        loop {
            let at = self.seams.timer.now() + self.own.borrow().effective_proof_retry();
            tokio::select! {
                () = cancel.cancelled() => return,
                () = self.seams.timer.sleep_until(at) => {}
            }
            if cancel.is_cancelled() {
                return;
            }
            let _switch = tokio::select! {
                () = cancel.cancelled() => return,
                guard = self.switch.lock() => guard,
            };
            if cancel.is_cancelled() || !self.is_enabled_now() || self.life.lock().is_some() {
                return;
            }
            let path = crate::services::config_folder::at(&self.config_dir, LIBRARY_DB);
            match (self.seams.open_store)(&path) {
                Ok(store) => {
                    let _ = self.open_retry.lock().take();
                    self.start_life_locked(store);
                    return;
                }
                Err(error) => {
                    warn!(
                        "Octo's own library still could not open {}: {error}",
                        path.display()
                    );
                    self.facts.lock().open_error = Some(error.to_string());
                }
            }
        }
    }

    async fn turn_on(self: &Arc<Self>) {
        let _switch = self.switch.lock().await;
        if self.life.lock().is_some() {
            return;
        }
        let path = crate::services::config_folder::at(&self.config_dir, LIBRARY_DB);
        let store = match (self.seams.open_store)(&path) {
            Ok(store) => store,
            Err(error) => {
                warn!("Octo's own library could not open {}: {error}", path.display());
                self.facts.lock().open_error = Some(error.to_string());
                self.state.update(|state| state.enabled = true);
                self.ensure_open_retry_locked();
                return;
            }
        };
        self.stop_open_retry().await;
        self.start_life_locked(store);
    }

    async fn turn_off(&self) {
        let _switch = self.switch.lock().await;
        self.stop_open_retry().await;
        let taken = self.life.lock().take();
        let Some(life) = taken else {
            if self.facts.lock().open_error.take().is_some() {
                self.reset_state();
            }
            self.witness_tracker.reset_synced();
            *self.check_seam.lock() = None;
            self.gate.gate.trust_lowered(GateTarget::MusicRoot);
            return;
        };
        life.cancel.cancel();
        if let Some(task) = life.task {
            let _ = task.await;
        }
        life.store.close().await;
        self.witness_tracker.reset_synced();
        (life.extracting.shutdown)();
        *self.live.lock() = Live::default();
        *self.facts.lock() = CardFacts::default();
        *self.check_seam.lock() = None;
        self.reset_state();
        self.gate.gate.trust_lowered(GateTarget::MusicRoot);
        info!("Octo's own library is off");
    }

    /// Off: enabled false, mounted unknown, nothing running; the commit count and the
    /// generation keep moving forward.
    fn reset_state(&self) {
        self.state.update(|state| {
            let (commits, generation) = (state.commits, state.generation);
            *state = LibraryState {
                commits,
                generation,
                ..LibraryState::default()
            };
        });
    }

    /// The worker's stop: passes and the watcher end; the store stays open for the drain.
    async fn stop_work(&self) {
        let _switch = self.switch.lock().await;
        self.stop_open_retry().await;
        let task = {
            let mut life = self.life.lock();
            life.as_mut().and_then(|life| {
                life.cancel.cancel();
                life.task.take()
            })
        };
        if let Some(task) = task {
            let _ = task.await;
        }
    }

    /// Closes the store once `drained` resolves or `close_in` has passed, whichever is first,
    /// and stops the extractor's children. With the library off it returns at once.
    pub async fn close_after_drain(&self, drained: impl Future<Output = ()>, close_in: Duration) {
        self.stop_open_retry().await;
        let taken = self.life.lock().take();
        let Some(life) = taken else {
            return;
        };
        life.cancel.cancel();
        let closed = drain::close_after_drain(&life.store, &*self.seams.timer, drained, close_in).await;
        (life.extracting.shutdown)();
        if let Some(task) = life.task {
            let _ = task.await;
        }
        *self.live.lock() = Live::default();
        info!("Octo's own library closed its database ({closed:?})");
    }

    /// Counts a commit, so whatever is kept by the library's commits is read again.
    pub(crate) fn committed(&self) {
        self.state.update(|state| state.commits += 1);
    }

    fn set_phase(&self, phase: Phase) {
        self.facts.lock().phase = phase;
    }

    async fn life(self: Arc<Self>, store: Store, extracting: Extracting, cancel: CancellationToken) {
        let mirror = tokio::spawn(mirror_store(
            store.clone(),
            self.state.clone(),
            Arc::clone(&self.gate.gate),
            Arc::clone(&self.witness_tracker),
            cancel.clone(),
        ));
        let mut known = self.folder_known.subscribe();
        if !*known.borrow() {
            self.set_phase(Phase::WaitingForFolder);
            tokio::select! {
                () = cancel.cancelled() => {
                    let _ = mirror.await;
                    return;
                }
                // The guard `wait_for` returns ends inside this future, so none is held while the cancel branch
                // awaits the mirror.
                () = async {
                    let _ = known.wait_for(|known| *known).await;
                } => {}
            }
        }
        loop {
            self.set_phase(Phase::Opening);
            let usable = tokio::select! {
                () = cancel.cancelled() => break,
                state = store.wait_state(|state| state.is_usable() || *state == StoreLife::Closed) => state,
            };
            if usable == StoreLife::Closed {
                break;
            }
            self.set_phase(Phase::CheckingRoot);
            let stop = match self.start_root(&store, &extracting, &cancel).await {
                Started::Running(running) => {
                    self.set_phase(Phase::Running);
                    let stop = tokio::select! {
                        () = cancel.cancelled() => Stop::Cancel,
                        () = self.relocate.notified() => Stop::Again,
                        _ = store.wait_state(|state| !state.is_usable()) => Stop::Again,
                    };
                    self.stop_root(running).await;
                    stop
                }
                Started::Retry(line) => {
                    self.facts.lock().root_line = Some(line);
                    let mut retry_wake = self.retry_wake.subscribe();
                    retry_wake.borrow_and_update();
                    self.retrying.store(true, Ordering::Release);
                    self.retries.send_modify(|count| *count += 1);
                    let at = self.seams.timer.now() + self.own.borrow().effective_proof_retry();
                    let stop = tokio::select! {
                        () = cancel.cancelled() => Stop::Cancel,
                        () = self.seams.timer.sleep_until(at) => Stop::Again,
                        () = self.relocate.notified() => Stop::Again,
                        _ = retry_wake.changed() => Stop::Again,
                    };
                    self.retrying.store(false, Ordering::Release);
                    stop
                }
                Started::Failed(error) => {
                    warn!("Octo's own library: {error}");
                    self.facts.lock().last_error = Some(error);
                    tokio::select! {
                        () = cancel.cancelled() => Stop::Cancel,
                        () = self.relocate.notified() => Stop::Again,
                        _ = store.wait_state(|state| !state.is_usable()) => Stop::Again,
                    }
                }
            };
            if stop == Stop::Cancel {
                break;
            }
        }
        cancel.cancel();
        let _ = mirror.await;
    }

    async fn stop_root(&self, running: Running) {
        self.live.lock().root = None;
        self.stop_all_secondary_roots().await;
        running.cancel.cancel();
        let _ = running.tasks.scanner.await;
        let _ = running.tasks.watcher.await;
        if let Some(follow) = running.follow {
            let _ = follow.await;
        }
        self.state.update(|state| {
            state.pass = None;
            state.mounted = Mounted::Unknown;
        });
    }

    async fn stop_all_secondary_roots(&self) {
        let _sync = self.secondary_sync.lock().await;
        let taken: Vec<SecondaryRoot> = {
            let mut map = self.secondary_roots.lock();
            map.drain().map(|(_, v)| v).collect()
        };
        for sec in taken {
            sec.stop().await;
        }
    }

    /// Synchronizes scanners and watchers for all active secondary libraries (`lib > 1`, e.g.
    /// Family personal libraries in Octo mode) against the `library` table in `library.db`.
    pub async fn sync_secondary_libraries(self: &Arc<Self>) {
        let _sync = self.secondary_sync.lock().await;
        let (store, main_readers) = {
            let live = self.live.lock();
            let Some(store) = live.store.clone() else {
                return;
            };
            let Some(root) = live.root.as_ref() else {
                return;
            };
            (store, root.scanner.readers())
        };
        let rows: Vec<(i64, PathBuf, i64, LibPath)> = match store
            .read(|conn| {
                let parked: Vec<i64> = meta::get_json::<Vec<i64>>(conn, PARKED_LIBRARIES)
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                let mut stmt = conn.prepare(
                    "SELECT lib, root, navidrome_library_id, navidrome_prefix
                     FROM library
                     WHERE lib > 1
                     ORDER BY lib ASC",
                )?;
                let list = stmt
                    .query_map([], |r| {
                        let lib: i64 = r.get(0)?;
                        let root_bytes: Vec<u8> = r.get(1)?;
                        let nd_lib: i64 = r.get(2)?;
                        let prefix_bytes: Vec<u8> = r.get(3)?;
                        Ok((lib, root_bytes, nd_lib, prefix_bytes))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(list
                    .into_iter()
                    .filter(|(lib, _, _, _)| !parked.contains(lib))
                    .filter_map(|(lib, root_bytes, nd_lib, prefix_bytes)| {
                        let root_str = String::from_utf8_lossy(&root_bytes).into_owned();
                        if root_str.trim().is_empty() {
                            return None;
                        }
                        Some((
                            lib,
                            PathBuf::from(root_str),
                            nd_lib,
                            LibPath::from_bytes(prefix_bytes),
                        ))
                    })
                    .collect())
            })
            .await
        {
            Ok(list) => list,
            Err(error) => {
                warn!("Octo could not list secondary libraries: {error}");
                return;
            }
        };

        let desired: std::collections::HashMap<i64, (PathBuf, i64, LibPath)> = rows
            .into_iter()
            .map(|(lib, root, nd_lib, prefix)| (lib, (root, nd_lib, prefix)))
            .collect();

        // Stop any secondary library that was deleted or whose root changed.
        let to_stop: Vec<SecondaryRoot> = {
            let mut map = self.secondary_roots.lock();
            let stale_ids: Vec<i64> = map
                .iter()
                .filter(|(lib, sec)| desired.get(lib).is_none_or(|(root, _, _)| root != &sec.root))
                .map(|(lib, _)| *lib)
                .collect();
            stale_ids.into_iter().filter_map(|id| map.remove(&id)).collect()
        };
        for sec in to_stop {
            sec.stop().await;
        }

        let own = self.own.borrow().clone();
        let watching = own.watch && (self.seams.mode == Mode::Octo || self.settings.startup_mode().is_octo());
        let clock = Arc::clone(&self.seams.clock);

        for (lib, (root, nd_lib, prefix)) in desired {
            if self.live.lock().root.is_none() {
                break;
            }
            if self.secondary_roots.lock().contains_key(&lib) {
                continue;
            }
            if !(self.seams.folder_exists)(&root) {
                continue;
            }
            let (events, events_in) = mpsc::unbounded_channel();
            let fs = (self.seams.root_fs)(&root, watching.then(|| events.clone()));
            let seam = RootSeam::new(
                fs,
                Arc::clone(&clock),
                LibraryStateCell::new(),
                SeamConfig::from_settings(&own),
            );
            let readers = Arc::new(
                ReaderSet::new(
                    Arc::clone(&main_readers.extractor),
                    Arc::clone(&main_readers.deriver),
                    main_readers.settings.clone(),
                    main_readers.rules.clone(),
                    main_readers.version,
                    SkipRules::new(&main_readers.settings, main_readers.version, None, watching),
                    nd_lib,
                    prefix,
                )
                .with_octo_ids(self.octo_mode()),
            );
            let state = LibraryStateCell::new();
            let ingest = Ingest::new(IngestParts {
                lib,
                store: store.clone(),
                seam: Arc::clone(&seam),
                readers: Arc::clone(&readers),
                state: state.clone(),
                clock: Arc::clone(&clock),
                reserved: Arc::clone(&self.reserved),
                ids: (self.seams.ids)(),
            });
            ingest.set_after_commit(self.carry_hook());
            ingest.set_readers_of(self.readers_of_hook());
            finish_album_refresh(&store, &readers, lib, clock.now_ms()).await;
            if let Err(error) = ingest.finish_pending().await {
                warn!(
                    "Octo's own library could not settle Octo's own changes in library {lib} at start: {error}"
                );
            }
            if self.live.lock().root.is_none() {
                break;
            }
            let scanner = Scanner::new(ScanDeps {
                lib,
                store: store.clone(),
                state: state.clone(),
                clock: Arc::clone(&clock),
                timer: Arc::clone(&self.seams.timer),
                seam,
                readers,
                ids: (self.seams.ids)(),
                reserved: Arc::clone(&self.reserved),
                settings: self.own.subscribe(),
            });
            scanner.set_after_commit(self.carry_hook());
            scanner.set_pass_hooks(Some(Arc::new(MemberAround {
                ingest: ingest.clone(),
            })));
            scanner.request(PassRequest::Whole {
                full: false,
                accept: AcceptMode::No,
            });
            let sec_cancel = CancellationToken::new();
            let tasks = spawn_root_with_gate(
                scanner.clone(),
                events_in,
                Arc::clone(&self.seams.timer),
                self.own.subscribe(),
                None,
                sec_cancel.clone(),
            );
            let sec = SecondaryRoot {
                root,
                scanner,
                ingest,
                state,
                cancel: sec_cancel,
                tasks: Some(tasks),
                _events: events,
            };
            let inserted = {
                let live = self.live.lock();
                if live.root.is_some() {
                    Ok(self.secondary_roots.lock().insert(lib, sec))
                } else {
                    Err(sec)
                }
            };
            match inserted {
                Ok(Some(prev)) => prev.stop().await,
                Ok(None) => {}
                Err(sec) => {
                    sec.stop().await;
                    break;
                }
            }
        }
    }

    /// Decides the root, re-bases the store when it moved, and starts its tasks.
    async fn start_root(
        self: &Arc<Self>,
        store: &Store,
        extracting: &Extracting,
        cancel: &CancellationToken,
    ) -> Started {
        let Some(music_root) = (self.music_root)() else {
            return Started::Retry(no_folder_words(self.octo_mode()).to_owned());
        };
        let settings = self.settings.current();
        let own = self.own.borrow().clone();
        let clock = Arc::clone(&self.seams.clock);
        let stored = match store.read(stored_main).await {
            Ok(stored) => stored,
            Err(error) => return Started::Retry(error.to_string()),
        };
        let listed = match &self.libraries {
            Some(list) => Some(list.libraries().await),
            None => None,
        };
        let pinned = settings.subsonic.library_path.trim().to_owned();
        let (target, indexed_library_name, other_library_count) = match &listed {
            Some(Ok(libraries)) => {
                let target = placement::target(&music_root, &pinned, libraries, &*self.seams.folder_exists);
                let (name, others) = multi_library_summary(libraries, target.library.as_ref());
                (target, name, others)
            }
            Some(Err(error)) => {
                self.facts.lock().placement_line = Some(format!(
                    "Navidrome did not list its libraries ({error}), so Octo keeps the folder it used last."
                ));
                (stored_target(&stored, &music_root), None, 0)
            }
            None => (stored_target(&None, &music_root), None, 0),
        };
        let navidrome_library_id = target
            .library
            .as_ref()
            .map(|library| library.id)
            .or(stored.as_ref().map(|row| row.navidrome_library_id))
            .unwrap_or(1);

        // A new store gets its library row first, so every later write has its key.
        let lib = match &stored {
            Some(row) => row.lib,
            None => {
                let (root, prefix, now) = (target.root.clone(), target.prefix.clone(), clock.now_ms());
                let created = store
                    .write_with(WriteOptions { durable: true }, move |ctx| {
                        Ok(main_library(ctx, &root, navidrome_library_id, &prefix, now)?)
                    })
                    .await;
                match created {
                    Ok(lib) => {
                        self.committed();
                        lib
                    }
                    Err(error) => return Started::Retry(error.to_string()),
                }
            }
        };
        // Ensure the store has a persistent store_id (fresh UUID on a newly created or rebuilt DB).
        let store_id = match store
            .write_with(WriteOptions { durable: true }, |ctx| {
                Ok(meta::ensure_store_id(ctx)?)
            })
            .await
        {
            Ok(id) => {
                self.committed();
                id
            }
            Err(error) => return Started::Retry(error.to_string()),
        };

        // Sync the durable witness copy on open (migrating old witnesses into `inherited` when a
        // freshly rebuilt store opens with an empty song table).
        let open_witness_state = store
            .read(move |conn| -> rusqlite::Result<_> {
                let has_rows: bool = conn.query_row(
                    "SELECT EXISTS (SELECT 1 FROM song WHERE lib = ?1 AND rel_path IS NOT NULL)",
                    [lib],
                    |row| row.get(0),
                )?;
                let witnesses = match meta::witnesses(conn, lib).ok().flatten() {
                    Some(meta::WitnessSet::List(list)) => list,
                    _ => Vec::new(),
                };
                let reserve = meta::witness_reserve(conn, lib).unwrap_or_default();
                Ok((has_rows, witnesses, reserve))
            })
            .await;
        match open_witness_state {
            Ok((has_rows, witnesses, reserve)) => {
                if let Err(error) = self.witness_tracker.sync_on_open(
                    store_id,
                    target.root.clone(),
                    has_rows,
                    witnesses,
                    reserve,
                ) {
                    warn!("Octo's own library could not sync its witness copy at start: {error}");
                }
            }
            Err(error) => return Started::Retry(error.to_string()),
        }

        // Pairing rows are read only by the Navidrome follow; in Octo mode none are kept or written.
        let followed = self.seams.mode != Mode::Octo;
        match store
            .write(move |ctx| Ok(meta::set_pairing_followed(ctx, followed)?))
            .await
        {
            Ok(()) => self.committed(),
            Err(error) => return Started::Retry(error.to_string()),
        }
        let read_readers = store
            .read(move |conn| Ok(navidrome_walk::stored_readers(conn, lib)))
            .await;
        let stored_readers = match read_readers {
            Ok(Ok(readers)) => readers,
            Ok(Err(error)) => return Started::Failed(error.to_string()),
            Err(error) => return Started::Retry(error.to_string()),
        };
        let watching = self.seams.mode == Mode::Octo && own.watch;
        let trash = trash_in(&music_root, &target.root, &settings);
        let readers = Arc::new(
            make_readers(
                &extracting.extractor,
                &stored_readers,
                trash.clone(),
                watching,
                navidrome_library_id,
                target.prefix.clone(),
            )
            .with_octo_ids(self.octo_mode()),
        );
        let (events, events_in) = mpsc::unbounded_channel();
        let fs = (self.seams.root_fs)(&target.root, watching.then(|| events.clone()));
        let seam = RootSeam::new(
            fs,
            Arc::clone(&clock),
            self.state.clone(),
            SeamConfig::from_settings(&own),
        );
        self.wire_seam_gate(&seam);
        *self.check_seam.lock() = Some((normalize_lexical(&target.root).path, Arc::clone(&seam)));

        // A moved root, a moved placement, or parked rows the new root holds again.
        let mut rebased = false;
        let mut none_fits = false;
        let mut deferred_rebase: Option<DeferredRebase> = None;
        if let Some(row) = &stored {
            let moved = row.root != target.root
                || row.navidrome_prefix != target.prefix
                || row.navidrome_library_id != navidrome_library_id;
            let parked = store
                .read(|conn| Ok(meta::get_json::<Vec<i64>>(conn, PARKED_LIBRARIES)))
                .await;
            let has_parked = matches!(parked, Ok(Ok(Some(ref list))) if !list.is_empty());
            if moved || has_parked {
                let relation = if row.root == target.root {
                    Relation::Same
                } else {
                    root_change::relation(&row.root, &target.root)
                };
                let judged = if relation == Relation::Same {
                    Judged::Fits(Relation::Same)
                } else {
                    let probed = store.read(move |conn| Ok(root_change::probes(conn, lib))).await;
                    let probes = match probed {
                        Ok(Ok(probes)) => probes,
                        Ok(Err(error)) => return Started::Failed(error.to_string()),
                        Err(error) => return Started::Retry(error.to_string()),
                    };
                    root_change::judge(&seam, &relation, &probes).await
                };
                let apply_relation = match judged {
                    Judged::CannotTell(line) => return Started::Retry(line),
                    Judged::Fits(relation) => Some(relation),
                    Judged::NoneFits
                        if matches!(relation, Relation::NewInsideOld(_) | Relation::OldInsideNew(_)) =>
                    {
                        none_fits = true;
                        deferred_rebase = Some(DeferredRebase {
                            lib,
                            root: target.root.clone(),
                            navidrome_library_id,
                            prefix: target.prefix.clone(),
                        });
                        None
                    }
                    Judged::NoneFits => {
                        none_fits = true;
                        Some(Relation::Same)
                    }
                };
                if let Some(relation) = apply_relation {
                    let input = RebaseInput {
                        lib,
                        relation,
                        root: target.root.clone(),
                        navidrome_library_id,
                        prefix: target.prefix.clone(),
                        now_ms: clock.now_ms(),
                    };
                    let for_write = Arc::clone(&readers);
                    let applied = store
                        .write_with(WriteOptions { durable: true }, move |ctx| {
                            ctx.check_lease()?;
                            root_change::apply(ctx, &input, &for_write).map_err(into_store)
                        })
                        .await;
                    match applied {
                        Ok(outcome) => {
                            self.committed();
                            info!(
                                "Octo's own library moved to {}: {} paths re-based, {} parked, {} back, {} folders re-keyed",
                                target.root.display(),
                                outcome.moved,
                                outcome.parked,
                                outcome.unparked,
                                outcome.rekeyed
                            );
                            rebased = true;
                        }
                        Err(error) => {
                            return Started::Retry(format!(
                                "Octo could not move the library to its new folder: {error}"
                            ));
                        }
                    }
                }
            }
        }

        // Where the root sits in Navidrome's library (adoption waits for it).
        let library = target.library.clone();
        if let (Some(list), Some(library)) = (&self.libraries, &library) {
            if matches!(listed, Some(Ok(_))) {
                self.verify(&**list, &seam, &target, library).await;
            } else {
                self.facts.lock().verified = false;
            }
        }

        let ingest = Ingest::new(IngestParts {
            lib,
            store: store.clone(),
            seam: Arc::clone(&seam),
            readers: Arc::clone(&readers),
            state: self.state.clone(),
            clock: Arc::clone(&clock),
            reserved: Arc::clone(&self.reserved),
            ids: (self.seams.ids)(),
        });
        ingest.set_after_commit(self.carry_hook());
        ingest.set_readers_of(self.readers_of_hook());
        finish_album_refresh(store, &readers, lib, clock.now_ms()).await;
        if let Err(error) = ingest.finish_pending().await {
            warn!("Octo's own library could not settle Octo's own changes at start: {error}");
        }
        if let Some(notes) = self.trash_notes.get() {
            missing_kind::run_once(store, notes, music_root.to_string_lossy().into_owned()).await;
        }
        let scanner = Scanner::new(ScanDeps {
            lib,
            store: store.clone(),
            state: self.state.clone(),
            clock: Arc::clone(&clock),
            timer: Arc::clone(&self.seams.timer),
            seam: Arc::clone(&seam),
            readers: Arc::clone(&readers),
            ids: (self.seams.ids)(),
            reserved: Arc::clone(&self.reserved),
            settings: self.own.subscribe(),
        });
        scanner.set_witness_tracker(Some(Arc::clone(&self.witness_tracker)));
        scanner.set_after_commit(self.carry_hook());
        scanner.set_pass_hooks(Some(Arc::new(Around {
            service: Arc::downgrade(self),
            store: store.clone(),
            lib,
            ingest: ingest.clone(),
            clock: Arc::clone(&clock),
        })));
        if rebased || deferred_rebase.is_some() {
            scanner.request(PassRequest::Whole {
                full: true,
                accept: AcceptMode::No,
            });
        } else if self.pending_proof_pass.swap(false, Ordering::AcqRel) || lyrics_unknown(store).await {
            scanner.request(PassRequest::Whole {
                full: false,
                accept: AcceptMode::No,
            });
        }
        let root_cancel = cancel.child_token();
        let watch_gate = Arc::clone(&self.gate.gate);
        let tasks = spawn_root_with_gate(
            scanner.clone(),
            events_in,
            Arc::clone(&self.seams.timer),
            self.own.subscribe(),
            Some(Arc::new(move || {
                watch_gate.watch_event(GateTarget::MusicRoot);
            })),
            root_cancel.clone(),
        );
        let follow = match (&self.libraries, library) {
            (Some(list), Some(library)) => 'follow: {
                let follow = match &self.seams.follow {
                    Some(make) => make(),
                    None => {
                        let Some(navidrome) = self.navidrome.as_ref() else {
                            break 'follow None;
                        };
                        Arc::new(SyncFollow(NavidromeSync::new(SyncParts {
                            lib,
                            store: store.clone(),
                            source: Arc::new(LiveNavidrome::new(
                                (*navidrome.admin).clone(),
                                Arc::clone(&navidrome.api),
                            )),
                            deriver: Arc::clone(&readers.deriver),
                            state: self.state.clone(),
                            scan: self.scan.clone(),
                            clock: Arc::clone(&clock),
                        }))) as Arc<dyn NavidromeFollow>
                    }
                };
                let hooks = Arc::new(FollowSide {
                    service: Arc::downgrade(self),
                    store: store.clone(),
                    lib,
                    scanner: scanner.clone(),
                    list: Arc::clone(list),
                    library,
                    target: target.clone(),
                    from: music_root.clone(),
                    seam: Arc::clone(&seam),
                });
                Some(tokio::spawn(scan_follow::run(
                    FollowDeps {
                        follow,
                        hooks,
                        scan: self.scan.clone(),
                        kick: Arc::clone(&self.kick),
                        timer: Arc::clone(&self.seams.timer),
                        times: self.seams.follow_times,
                        settings: self.own.subscribe(),
                        wholes: self.wholes.subscribe(),
                    },
                    root_cancel.clone(),
                )))
            }
            _ => None,
        };
        *self.live.lock() = Live {
            store: Some(store.clone()),
            root: Some(RootLive {
                root: target.root.clone(),
                from: music_root,
                scanner,
                ingest,
                deferred_rebase,
            }),
        };
        {
            let mut facts = self.facts.lock();
            facts.root = Some(target.root.display().to_string());
            facts.indexed_library_name = indexed_library_name;
            facts.other_library_count = other_library_count;
            // The card keeps saying the songs are not where they were until a pass proves the root.
            facts.root_line = none_fits.then(|| NONE_FITS.to_owned());
            facts.last_error = None;
        }
        if self.seams.mode == Mode::Octo || self.settings.startup_mode().is_octo() {
            self.sync_secondary_libraries().await;
        }
        Started::Running(Running {
            cancel: root_cancel,
            tasks,
            follow,
            _events: events,
        })
    }

    /// Samples Navidrome's songs of `library` against the root and keeps the answer for the card.
    async fn verify(
        &self,
        list: &dyn LibraryList,
        seam: &RootSeam,
        target: &Target,
        library: &NavLibrary,
    ) -> bool {
        let verified = match list.sample(library).await {
            Ok(samples) => placement::verify(seam, target, &samples).await,
            Err(error) => Verified::CannotTell(format!("Navidrome did not list its songs ({error})")),
        };
        let mut facts = self.facts.lock();
        facts.verified = verified.is_yes();
        facts.placement_line = verified.line();
        facts.verified
    }

    /// Readers built from what the store holds now; when they differ from the running ones,
    /// the scanner and the one ingest take them (a re-read pass follows).
    pub(crate) fn take_stored_readers(&self, stored: &StoredReaders) -> bool {
        let Some(root) = self.live.lock().root.clone() else {
            return false;
        };
        let current = root.scanner.readers();
        let next = ReaderSet::new(
            Arc::clone(&current.extractor),
            Arc::clone(&current.deriver),
            stored.settings.clone(),
            stored.rules.clone(),
            stored.version,
            SkipRules::new(
                &stored.settings,
                stored.version,
                current.skips.trash.clone(),
                current.skips.watch,
            ),
            current.navidrome_library_id,
            current.navidrome_prefix.clone(),
        )
        .with_octo_ids(self.octo_mode());
        if next.derive_key == current.derive_key
            && next.version == current.version
            && next.settings == current.settings
        {
            return false;
        }
        let next = Arc::new(next);
        root.ingest.set_readers(Arc::clone(&next));
        root.scanner.set_readers(next);
        true
    }

    fn running(&self) -> Result<RootLive, Refusal> {
        if !self.is_enabled_now() {
            return Err(Refusal::Off);
        }
        let live = self.live.lock().clone();
        match live.root {
            Some(root) => Ok(root),
            None => Err(Refusal::NotOpen(self.not_ready_words(&live))),
        }
    }

    fn not_ready_words(&self, live: &Live) -> String {
        if let Some(error) = self.facts.lock().open_error.clone() {
            return error;
        }
        match &live.store {
            Some(store) => {
                let state = store.status().state;
                if state.is_usable() {
                    match self.facts.lock().phase {
                        Phase::WaitingForFolder => "it is waiting for the music folder".to_owned(),
                        _ => "it is checking the music folder".to_owned(),
                    }
                } else {
                    state.describe()
                }
            }
            None => "the library database is closed".to_owned(),
        }
    }

    fn open_store(&self) -> Result<Store, Refusal> {
        if !self.is_enabled_now() {
            return Err(Refusal::Off);
        }
        let live = self.live.lock().clone();
        live.store
            .ok_or_else(|| Refusal::NotOpen(self.not_ready_words(&Live::default())))
    }

    /// Asks a whole pass now (`full` reads every file again) on the main library and any active
    /// secondary libraries (e.g. Family personal libraries).
    pub fn scan(&self, full: bool) -> Result<(), Refusal> {
        let root = self.running()?;
        root.scanner.request(PassRequest::Whole {
            full,
            accept: AcceptMode::No,
        });
        let secondary: Vec<Scanner> = self
            .secondary_roots
            .lock()
            .values()
            .map(|sec| sec.scanner.clone())
            .collect();
        for scanner in secondary {
            scanner.request(PassRequest::Whole {
                full,
                accept: AcceptMode::No,
            });
        }
        Ok(())
    }

    pub fn accept(&self, ask: AcceptAsk) -> Result<(), Refusal> {
        let root = self.running()?;
        match ask {
            AcceptAsk::Preview => {
                if root.deferred_rebase.is_some() {
                    self.relocate.notify_one();
                } else {
                    root.scanner.request(PassRequest::Whole {
                        full: false,
                        accept: AcceptMode::Preview,
                    });
                }
            }
            AcceptAsk::Apply(expect) => {
                if self.state.get().mounted != Mounted::Unproven {
                    return Err(Refusal::NotUnproven);
                }
                root.scanner.request_accept(expect);
            }
        }
        Ok(())
    }

    /// Retries opening the library database after an initial open failure.
    pub async fn retry_open(self: &Arc<Self>) -> Result<(), Refusal> {
        if !self.is_enabled_now() {
            return Err(Refusal::Off);
        }
        let _switch = self.switch.lock().await;
        if !self.is_enabled_now() {
            return Err(Refusal::Off);
        }
        if self.life.lock().is_some() {
            return Ok(());
        }
        let path = crate::services::config_folder::at(&self.config_dir, LIBRARY_DB);
        match (self.seams.open_store)(&path) {
            Ok(store) => {
                self.stop_open_retry().await;
                self.start_life_locked(store);
                Ok(())
            }
            Err(error) => {
                warn!("Octo's own library could not open {}: {error}", path.display());
                self.facts.lock().open_error = Some(error.to_string());
                self.ensure_open_retry_locked();
                Err(Refusal::Store(error.to_string()))
            }
        }
    }

    /// Moves a damaged database aside and opens a fresh one; the root is indexed again.
    pub async fn rebuild(&self) -> Result<(), Refusal> {
        let store = self.open_store()?;
        if !matches!(store.status().state, StoreLife::Corrupt { .. }) {
            return Err(Refusal::NotDamaged);
        }
        store
            .rebuild()
            .await
            .map_err(|error| Refusal::Store(error.to_string()))
    }

    pub async fn reports(&self, kind: ReportKind, limit: usize) -> Result<Vec<StoredReport>, Refusal> {
        let store = self.open_store()?;
        let listed = store.read(move |conn| Ok(reports::list(conn, kind, limit))).await;
        match listed {
            Ok(Ok(list)) => Ok(list),
            Ok(Err(error)) => Err(Refusal::Store(error.to_string())),
            Err(StoreError::NotOpen(why)) => Err(Refusal::NotOpen(why)),
            Err(error) => Err(Refusal::Store(error.to_string())),
        }
    }

    /// The door into the library for files Octo places: the running root's ingest. Counted, so
    /// a test proves the download path never opens it.
    pub fn ingest(&self) -> Option<Ingest> {
        self.ingest_calls.fetch_add(1, Ordering::SeqCst);
        self.live.lock().root.as_ref().map(|root| root.ingest.clone())
    }

    pub fn ingest_calls(&self) -> u64 {
        self.ingest_calls.load(Ordering::SeqCst)
    }

    /// The library whose root holds `abs` (the longest running root that is a prefix of it, the
    /// main library's or a member's), its key, its door and the path inside it. `None` for a
    /// root itself and for a path under no running root.
    fn route(&self, abs: &Path) -> Option<(i64, Ingest, LibPath)> {
        let abs = normalize_lexical(abs).path;
        let mut roots: Vec<(PathBuf, i64, Ingest)> = Vec::new();
        if let Some(root) = self.live.lock().root.as_ref() {
            roots.push((root.root.clone(), root.scanner.lib(), root.ingest.clone()));
        }
        for sec in self.secondary_roots.lock().values() {
            roots.push((sec.root.clone(), sec.scanner.lib(), sec.ingest.clone()));
        }
        roots
            .into_iter()
            .filter_map(|(root, lib, ingest)| {
                let root = normalize_lexical(&root).path;
                let inside = abs.strip_prefix(&root).ok()?;
                if inside.as_os_str().is_empty() {
                    return None;
                }
                Some((
                    root.components().count(),
                    lib,
                    ingest,
                    LibPath::from_os(inside.as_os_str()),
                ))
            })
            .max_by_key(|(depth, ..)| *depth)
            .map(|(_, lib, ingest, inside)| (lib, ingest, inside))
    }

    /// The door of the library whose root holds `abs`, with the path inside that library.
    pub fn ingest_for_path(&self, abs: &Path) -> Option<(Ingest, LibPath)> {
        self.route(abs).map(|(_, ingest, inside)| (ingest, inside))
    }

    /// The carry worker's wake, the same `Arc` the worker holds. Only the first call counts.
    pub fn set_carry_wake(&self, wake: Arc<CarryWake>) {
        let _ = self.carry_wake.set(wake);
    }

    /// Where the one-time `missing_kind` fill reads the trash notes. Only the first call counts;
    /// set before the service runs.
    pub fn set_trash_notes(&self, notes: missing_kind::TrashNotes) {
        let _ = self.trash_notes.set(notes);
    }

    /// Whether the one-time `missing_kind` fill has trash notes to read.
    #[cfg(test)]
    pub fn has_trash_notes(&self) -> bool {
        self.trash_notes.get().is_some()
    }

    /// Rings the carry worker after a committed write, once its wake is set.
    fn carry_hook(&self) -> Arc<dyn Fn() + Send + Sync> {
        let wake = Arc::clone(&self.carry_wake);
        Arc::new(move || {
            if let Some(wake) = wake.get() {
                wake.wake();
            }
        })
    }

    /// The state of the running member library `lib`.
    #[cfg(test)]
    pub(crate) fn member_state(&self, lib: i64) -> Option<LibraryStateCell> {
        self.secondary_roots.lock().get(&lib).map(|sec| sec.state.clone())
    }

    /// The running scanner of library `lib`, the main library's or a member's.
    fn scanner_of(&self, lib: i64) -> Option<Scanner> {
        if let Some(root) = self.live.lock().root.as_ref()
            && root.scanner.lib() == lib
        {
            return Some(root.scanner.clone());
        }
        self.secondary_roots
            .lock()
            .get(&lib)
            .map(|sec| sec.scanner.clone())
    }

    /// Asks a whole pass now of library `lib` alone (`full` reads every file again). False when
    /// no scanner runs for it, as when its folder was not there when Octo started it.
    pub fn scan_library(&self, lib: i64, full: bool) -> Result<bool, Refusal> {
        self.running()?;
        let Some(scanner) = self.scanner_of(lib) else {
            return Ok(false);
        };
        scanner.request(PassRequest::Whole {
            full,
            accept: AcceptMode::No,
        });
        Ok(true)
    }

    /// The state of running library `lib`, the main library's or another's; `None` when no
    /// scanner runs for it.
    pub fn library_state(&self, lib: i64) -> Option<LibraryState> {
        if let Some(root) = self.live.lock().root.as_ref()
            && root.scanner.lib() == lib
        {
            return Some(self.state.get());
        }
        self.secondary_roots.lock().get(&lib).map(|sec| sec.state.get())
    }

    /// The root folder of running library `lib`, the main library's or a member's.
    pub fn root_of(&self, lib: i64) -> Option<PathBuf> {
        if let Some(root) = self.live.lock().root.as_ref()
            && root.scanner.lib() == lib
        {
            return Some(root.root.clone());
        }
        self.secondary_roots.lock().get(&lib).map(|sec| sec.root.clone())
    }

    /// Rings the carry worker, once its wake is set: for merge rows written outside a door
    /// commit (a remove run's kept copy).
    pub fn wake_carry(&self) {
        if let Some(wake) = self.carry_wake.get() {
            wake.wake();
        }
    }

    /// The main library's commits plus every member library's: moves when any of them writes.
    pub fn total_commits(&self) -> u64 {
        self.secondary_roots
            .lock()
            .values()
            .fold(self.state.get().commits, |sum, sec| {
                sum.wrapping_add(sec.state.get().commits)
            })
    }

    /// The door of running library `lib`, the main library's or a member's.
    pub fn ingest_of(&self, lib: i64) -> Option<Ingest> {
        if let Some(root) = self.live.lock().root.as_ref()
            && root.scanner.lib() == lib
        {
            return Some(root.ingest.clone());
        }
        self.secondary_roots
            .lock()
            .get(&lib)
            .map(|sec| sec.ingest.clone())
    }

    /// The main library's door, with `rel` as a path inside it. A path alone names no member
    /// library; a caller that knows the library uses [`Self::ingest_of`].
    pub fn ingest_for_rel(&self, rel: &LibPath) -> Option<(Ingest, LibPath)> {
        if rel.is_root() {
            return None;
        }
        self.live
            .lock()
            .root
            .as_ref()
            .map(|root| (root.ingest.clone(), rel.clone()))
    }

    /// Whether library `lib`'s scanner skips `rel`. A library that is not running skips
    /// everything.
    pub fn skips(&self, lib: i64, rel: &LibPath, is_dir: bool) -> bool {
        self.scanner_of(lib)
            .is_none_or(|scanner| scanner.readers().skips.skip_entry(rel, is_dir))
    }

    /// One scoped pass over the folders `dirs` of library `lib`, as a closed watcher window
    /// asks for it. Nothing when the library is not running.
    pub fn scoped_pass(&self, lib: i64, dirs: BTreeSet<LibPath>) {
        if dirs.is_empty() {
            return;
        }
        if let Some(scanner) = self.scanner_of(lib) {
            scanner.request(PassRequest::Watcher {
                targets: dirs,
                window: WindowMark::Closes,
            });
        }
    }

    /// The absolute paths of every present song, in every running library, whose file is
    /// `dev`/`ino`. Waits for the store: call it from a blocking-pool thread, where tag commits
    /// run, never from a runtime worker.
    pub fn paths_with_inode(&self, dev: u64, ino: u64) -> Vec<PathBuf> {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return Vec::new();
        };
        runtime.block_on(self.inode_paths(dev, ino))
    }

    async fn inode_paths(&self, dev: u64, ino: u64) -> Vec<PathBuf> {
        // Rows of a root that keeps no file ids hold 0 and 0, which names no file.
        if dev == 0 && ino == 0 {
            return Vec::new();
        }
        let Some(store) = self.live.lock().store.clone() else {
            return Vec::new();
        };
        let mut roots: std::collections::HashMap<i64, PathBuf> = std::collections::HashMap::new();
        if let Some(root) = self.live.lock().root.as_ref() {
            roots.insert(root.scanner.lib(), root.root.clone());
        }
        for (lib, sec) in self.secondary_roots.lock().iter() {
            roots.insert(*lib, sec.root.clone());
        }
        let (dev, ino) = (to_stored(dev), to_stored(ino));
        let rows = store
            .read(move |conn| {
                let mut statement = conn.prepare(
                    "SELECT lib, rel_path FROM song
                     WHERE dev = ?1 AND ino = ?2 AND rel_path IS NOT NULL ORDER BY lib, sk",
                )?;
                statement
                    .query_map([dev, ino], |row| {
                        Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .await;
        let rows = match rows {
            Ok(rows) => rows,
            Err(error) => {
                warn!("Octo's own library could not find the other names of a file: {error}");
                return Vec::new();
            }
        };
        rows.into_iter()
            .filter_map(|(lib, rel)| {
                roots
                    .get(&lib)
                    .map(|root| root.join(LibPath::from_bytes(rel).to_os_string()))
            })
            .collect()
    }

    /// Whether this server serves the music itself, as it started (a saved mode change waits for
    /// the restart).
    fn octo_mode(&self) -> bool {
        self.seams.mode == Mode::Octo || self.settings.startup_mode().is_octo()
    }

    /// The copy check over the library's own extractor.
    pub fn copy_check(self: &Arc<Self>) -> Arc<dyn CopyCheck> {
        Arc::new(ServiceCopyCheck {
            service: Arc::downgrade(self),
            spare: OnceLock::new(),
        })
    }

    /// Sets where music writes report and the tag funnel's setup on the placement gate. In Octo
    /// mode reports become library changes through an [`OctoSink`], which is also the funnel's
    /// door; otherwise any music write asks Navidrome to rescan. The caller runs the sink's
    /// worker and the start-up recovery.
    pub fn install_write_hooks(self: &Arc<Self>, parts: WriteParts) -> WritesInstalled {
        let sink = self
            .octo_mode()
            .then(|| OctoSink::new(Arc::new(OwnDoors::new(self)), parts.runtime.clone()));
        let env = Arc::new(TagCommitEnv {
            journal: parts.journal,
            locks: parts.locks,
            streams: parts.streams,
            check: self.copy_check(),
            space: Arc::new(RealFreeSpace),
            door: sink.clone().map(|sink| sink as Arc<dyn RetagDoor>),
            stream_wait: parts.stream_wait,
            cancel: parts.cancel,
        });
        let reports: MusicSink = match &sink {
            Some(sink) => Arc::clone(sink) as MusicSink,
            None => NavidromeSink::new(&parts.rescan) as MusicSink,
        };
        self.gate.gate.set_write_hooks(WriteHooks {
            sink: reports,
            tags: Some(Arc::clone(&env)),
        });
        WritesInstalled { sink, env }
    }

    /// Finishes or undoes every tag write a stop interrupted, once: those under the music folder
    /// first, then, when an open one names a Family pool file and Family is on with a pool folder
    /// set, under both folders, which waits for the pool folder to be reachable. With Family off
    /// nothing waits (the default member folder inside the music folder is always set, so the
    /// folder alone says nothing); a pool intent left then is settled at a start with Family on.
    pub async fn recover_tag_writes(&self, env: Arc<TagCommitEnv>, cancel: &CancellationToken) {
        let music_env = Arc::clone(&env);
        let first = tag_commit::on_music_passes(&self.gate, cancel, move |passes| {
            let handled = tag_commit::recover(passes, &music_env);
            let pool_left = music_env
                .journal
                .open_intents()
                .map(|open| {
                    open.iter()
                        .any(|(_, intent)| tag_commit::needs_pool(passes, intent))
                })
                .unwrap_or(false);
            Ok((handled, pool_left))
        })
        .await;
        let family_on = self.settings.current().family.enabled
            && crate::services::gate::gated_fs::live_roots_snapshot()
                .path_for(crate::services::gate::gated_fs::Target::Pool)
                .is_some();
        let (first, rest) = tag_commit::recover_in_order(first, family_on, || {
            tag_commit::on_passes(
                &self.gate,
                crate::services::gate::TargetSet::both(),
                cancel,
                move |passes| Ok(tag_commit::recover(passes, &env)),
            )
        })
        .await;
        Self::report_recovered(first);
        if let Some(rest) = rest {
            Self::report_recovered(rest);
        }
    }

    fn report_recovered(recovered: tag_commit::RecoveryPass) {
        match recovered {
            Ok(None) => {}
            Ok(Some(Ok(done))) => {
                if done.settled > 0 {
                    info!(
                        "Octo finished or undid {} tag writes a stop interrupted",
                        done.settled
                    );
                }
                for path in &done.left {
                    warn!(
                        "Octo left an interrupted tag write of {} open; it tries again at the next start or the next edit of that file",
                        path.display()
                    );
                }
            }
            Ok(Some(Err(error))) => warn!("Octo could not finish the tag writes a stop interrupted: {error}"),
            Err(error) => {
                warn!("Octo could not reach the music folder to finish interrupted tag writes: {error}")
            }
        }
    }

    /// How a door's known-replacement settle finds the reader set another running library uses
    /// now: that library's door's. A library that is not running answers `None`.
    fn readers_of_hook(self: &Arc<Self>) -> ReadersOf {
        let service = Arc::downgrade(self);
        Arc::new(move |lib: i64| {
            service
                .upgrade()?
                .ingest_of(lib)
                .map(|ingest| ingest.current_readers())
        })
    }

    pub async fn status(&self) -> Status {
        self.status_with_waiting(None).await
    }

    pub async fn status_with_waiting(&self, waiting: Option<&WaitingWork>) -> Status {
        let enabled = self.is_enabled_now();
        let library = self.state.get();
        let live = self.live.lock().clone();
        let store_status = live.store.as_ref().map(Store::status);
        let seam = live.root.as_ref().map(|root| root.scanner.seam().status());
        let report_lines = match (&live.store, &store_status) {
            (Some(store), Some(status)) if status.state.is_usable() => store
                .read(|conn| Ok(reports::card_lines(conn)))
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        let facts = self.facts.lock().clone();
        let db_file = live
            .store
            .as_ref()
            .and_then(|store| {
                store
                    .path()
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
            })
            .unwrap_or_else(|| LIBRARY_DB.to_owned());
        let card = card::view(&CardInput {
            enabled,
            mode: self.seams.mode,
            store: store_status.as_ref().map(|status| &status.state),
            db_file: &db_file,
            library: &library,
            facts: &facts,
            seam: seam.as_ref(),
            report_lines: &report_lines,
            waiting,
            retry_seconds: self.own.borrow().effective_proof_retry().as_secs(),
            now_ms: self.seams.clock.now_ms(),
        });
        Status {
            enabled,
            mode: self.seams.mode,
            library,
            store: store_status.as_ref().map(StoreFacts::from),
            root: facts.root,
            card,
        }
    }
}

#[async_trait]
impl KnownReplacements for OwnLibraryService {
    async fn begin(&self, olds: &[PathBuf], new: &Path) -> Option<KnownReplace> {
        let (_, ingest, to) = self.route(new)?;
        let store = self.live.lock().store.clone()?;
        let new_at = normalize_lexical(new).path;
        let mut sources: Vec<i64> = Vec::new();
        for old in olds {
            if normalize_lexical(old).path == new_at {
                continue;
            }
            let Some((lib, _, from)) = self.route(old) else {
                continue;
            };
            let bytes = from.as_bytes().to_vec();
            match store
                .read(move |conn| pending_move::present_row(conn, lib, &bytes))
                .await
            {
                Ok(Some((sk, _))) => {
                    if !sources.contains(&sk) {
                        sources.push(sk);
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    warn!(
                        "Octo's own library could not look up {} before a replacement: {error}",
                        old.display()
                    );
                    return None;
                }
            }
        }
        let begun = match sources.as_slice() {
            [] => return None,
            [one] => ingest.begin_replace_song(*one, &to).await,
            several => ingest.begin_replace_songs(several, &to).await,
        };
        match begun {
            Ok(pending) => Some(KnownReplace::new(Box::new(IngestSettle { ingest, pending }))),
            Err(error) => {
                debug!(
                    "Octo's own library did not record the replacement at {}: {error}",
                    new.display()
                );
                None
            }
        }
    }
}

/// A known replacement held by the destination library's door.
struct IngestSettle {
    ingest: Ingest,
    pending: Pending,
}

impl KnownSettle for IngestSettle {
    fn landed(self: Box<Self>) -> BoxFuture<'static, ()> {
        let IngestSettle { ingest, pending } = *self;
        async move {
            if let Err(error) = ingest.replaced_by(pending).await {
                warn!("Octo's own library could not give the replaced songs their new file: {error}");
            }
        }
        .boxed()
    }

    fn failed(self: Box<Self>) -> BoxFuture<'static, ()> {
        let IngestSettle { ingest, pending } = *self;
        async move {
            if let Err(error) = ingest.abandon(pending).await {
                warn!("Octo's own library could not settle a replacement that did not finish: {error}");
            }
        }
        .boxed()
    }
}

/// Finishes, before anything else writes to library `lib` at its start, a batch whose album
/// refresh a stop cut off.
async fn finish_album_refresh(store: &Store, readers: &Arc<ReaderSet>, lib: i64, now_ms: i64) {
    let readers = Arc::clone(readers);
    match write_lib(store, false, move |conn| {
        recover_album_refresh(conn, &readers, lib, now_ms)
    })
    .await
    {
        Ok(true) => info!("Octo's own library finished the album refresh a stop cut off in library {lib}"),
        Ok(false) => {}
        Err(error) => {
            warn!(
                "Octo's own library could not finish the album refresh a stop cut off in library {lib}: {error}"
            );
        }
    }
}

/// Settles every intent no call holds, before a pass reads what it holds.
async fn settle_before_pass(ingest: &Ingest) {
    if let Err(error) = ingest.finish_pending().await {
        warn!("Octo's own library could not settle Octo's own changes before a pass: {error}");
    }
}

/// What runs around a member library's passes: Octo's own changes in that library settled
/// before each pass.
struct MemberAround {
    ingest: Ingest,
}

#[async_trait]
impl PassHooks for MemberAround {
    async fn pass_starting(&self) {
        settle_before_pass(&self.ingest).await;
    }

    async fn whole_starting(&self) -> Option<i64> {
        None
    }

    async fn pass_done(
        &self,
        _request: &PassRequest,
        _result: &Result<PassOutcome, PassError>,
        _whole_mark: Option<i64>,
    ) {
    }
}

/// What runs around every pass: Octo's own changes settled before a whole pass lists, the
/// reports and the card's facts after each pass, and the unresolved intents dropped after a
/// proven whole pass.
struct Around {
    service: Weak<OwnLibraryService>,
    store: Store,
    lib: i64,
    ingest: Ingest,
    clock: Arc<dyn Clock>,
}

#[async_trait]
impl PassHooks for Around {
    async fn pass_starting(&self) {
        settle_before_pass(&self.ingest).await;
    }

    async fn whole_starting(&self) -> Option<i64> {
        if let Err(error) = self.ingest.finish_pending().await {
            warn!("Octo's own library could not settle Octo's own changes before a pass: {error}");
        }
        match self.ingest.intent_mark().await {
            Ok(mark) => Some(mark),
            Err(error) => {
                warn!("Octo's own library could not mark the intents before a pass: {error}");
                None
            }
        }
    }

    async fn pass_done(
        &self,
        request: &PassRequest,
        result: &Result<PassOutcome, PassError>,
        whole_mark: Option<i64>,
    ) {
        let Some(service) = self.service.upgrade() else {
            return;
        };
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(PassError::Stopped) => return,
            Err(error) => {
                service.facts.lock().last_error = Some(error.to_string());
                return;
            }
        };
        if pass_reports::worth_writing(outcome) {
            let (lib, now) = (self.lib, self.clock.now_ms());
            let kind = outcome.end.kind;
            let unreadable = outcome.unreadable.clone();
            let written = self
                .store
                .write(move |ctx| {
                    pass_reports::write_pass(ctx, lib, now, kind, &unreadable).map_err(into_store)
                })
                .await;
            match written {
                Ok(written) => {
                    if !written.new.is_empty() {
                        service.committed();
                    }
                    let mut facts = service.facts.lock();
                    facts.unreadable = written.unreadable;
                    facts.raw_cut = written.raw_cut;
                    facts.held = written.held;
                }
                Err(error) => warn!("Octo's own library could not write a pass's reports: {error}"),
            }
        }
        let whole = outcome.end.kind == PassKind::Whole;
        {
            let mut facts = service.facts.lock();
            facts.last_error = None;
            if whole {
                facts.last_root = Some(outcome.root);
                facts.last_whole_ms = Some(outcome.end.ended_ms);
                if outcome.end.proven {
                    facts.root_line = None;
                }
            }
            if let PassRequest::Whole { accept, .. } = request
                && *accept != AcceptMode::No
            {
                facts.accept = Some(AcceptSeen {
                    asked: *accept,
                    accepted: outcome.accepted,
                    found: outcome.root,
                    changed: outcome.accept_mismatch.is_some(),
                });
            }
        }
        if outcome.accepted {
            let pending_root = service
                .live
                .lock()
                .root
                .as_ref()
                .and_then(|root| root.deferred_rebase.clone().map(|d| (d, root.scanner.readers())));
            if let Some((deferred, readers)) = pending_root {
                let input = RebaseInput {
                    lib: deferred.lib,
                    relation: Relation::Same,
                    root: deferred.root.clone(),
                    navidrome_library_id: deferred.navidrome_library_id,
                    prefix: deferred.prefix.clone(),
                    now_ms: self.clock.now_ms(),
                };
                match self
                    .store
                    .write_with(WriteOptions { durable: true }, move |ctx| {
                        ctx.check_lease()?;
                        root_change::apply(ctx, &input, &readers).map_err(into_store)
                    })
                    .await
                {
                    Ok(_) => {
                        service.committed();
                        if let Some(root) = service.live.lock().root.as_mut() {
                            root.deferred_rebase = None;
                        }
                    }
                    Err(error) => {
                        warn!(
                            "Octo's own library accepted {} but could not update the stored root: {error}",
                            deferred.root.display()
                        );
                    }
                }
            }
        }
        if whole
            && outcome.end.proven
            && let Some(mark) = whole_mark
            && let Err(error) = self.ingest.drop_unresolved(mark).await
        {
            warn!("Octo's own library could not drop unresolved intents: {error}");
        }
        if whole {
            if outcome.end.proven {
                service.gate.gate.watch_event(GateTarget::MusicRoot);
            } else {
                service.gate.gate.trust_lowered(GateTarget::MusicRoot);
            }
            service.wholes.send_modify(|ended| *ended += 1);
        }
    }
}

/// The follow's hooks: adoption only on a verified placement, a moved placement restarts the
/// root, and readers follow what a sync stored.
struct FollowSide {
    service: Weak<OwnLibraryService>,
    store: Store,
    lib: i64,
    scanner: Scanner,
    list: Arc<dyn LibraryList>,
    library: NavLibrary,
    target: Target,
    from: PathBuf,
    seam: Arc<RootSeam>,
}

#[async_trait]
impl FollowHooks for FollowSide {
    async fn ready(&self) -> bool {
        let Some(service) = self.service.upgrade() else {
            return false;
        };
        let pinned = service.settings.current().subsonic.library_path.trim().to_owned();
        match self.list.libraries().await {
            Ok(libraries) => {
                let now = placement::target(&self.from, &pinned, &libraries, &*service.seams.folder_exists);
                let (name, others) = multi_library_summary(&libraries, now.library.as_ref());
                {
                    let mut facts = service.facts.lock();
                    facts.indexed_library_name = name;
                    facts.other_library_count = others;
                }
                let same_library = now.library.as_ref().map(|library| library.id) == Some(self.library.id);
                if now.root != self.target.root || now.prefix != self.target.prefix || !same_library {
                    service.relocate.notify_one();
                    return false;
                }
            }
            // Navidrome is not answering; a sync now would skip anyway.
            Err(_) => return false,
        }
        if service.facts.lock().verified {
            return true;
        }
        service
            .verify(&*self.list, &self.seam, &self.target, &self.library)
            .await
    }

    async fn synced(&self) {
        let Some(service) = self.service.upgrade() else {
            return;
        };
        let lib = self.lib;
        let stored = self
            .store
            .read(move |conn| Ok(navidrome_walk::stored_readers(conn, lib)))
            .await;
        if let Ok(Ok(stored)) = stored {
            service.take_stored_readers(&stored);
        }
    }

    fn line(&self, line: Option<String>) {
        if let Some(service) = self.service.upgrade() {
            service.facts.lock().follow_line = line;
        }
    }

    fn request_whole(&self) {
        self.scanner.request(PassRequest::Whole {
            full: false,
            accept: AcceptMode::No,
        });
    }
}

async fn open_music_root_dir(
    root: &Path,
    tracker: Option<Arc<HandleTracker>>,
    uses_root_dir: bool,
    fallback_dir: &Path,
) -> io::Result<Arc<RootDir>> {
    let root_buf = root.to_path_buf();
    let fallback_buf = fallback_dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let open_path = |path: &Path| match &tracker {
            Some(t) => RootDir::open_tracked(path, Arc::clone(t)),
            None => RootDir::open(path),
        };
        match open_path(&root_buf) {
            Ok(dir) => Ok(Arc::new(dir)),
            Err(err) if uses_root_dir => Err(err),
            Err(_) => {
                let _ = std::fs::create_dir_all(&fallback_buf);
                open_path(&fallback_buf).map(Arc::new)
            }
        }
    })
    .await
    .map_err(|_| io::Error::other("music root handle open task canceled"))?
}

fn is_watchdog_or_wait(err: &SeamError) -> bool {
    matches!(err, SeamError::TimedOut { .. } | SeamError::Wait)
}

#[async_trait]
impl MusicRootChecker for OwnLibraryService {
    fn root_path(&self) -> PathBuf {
        if let Some(live) = self.live.lock().root.as_ref() {
            return live.root.clone();
        }
        (self.music_root)().unwrap_or_else(|| self.gate.gate.music_folder().current())
    }

    async fn check_music_root(
        &self,
        root: &Path,
        tracker: Option<Arc<HandleTracker>>,
    ) -> (CheckVerdict, CheckReport) {
        let mut report = CheckReport::default();

        // Step 1: own library is off -> NoGuard with zero witness I/O.
        let current_settings = self.settings.current();
        if !current_settings.own_library.enabled && !self.settings.startup_mode().is_octo() {
            let on_disk = self.seam_for_root(root).uses_root_dir();
            let root_dir = match open_music_root_dir(root, tracker.clone(), on_disk, &self.config_dir).await {
                Ok(dir) => dir,
                Err(_) => {
                    let root_buf = root.to_path_buf();
                    let _ = tokio::task::spawn_blocking(move || std::fs::create_dir_all(&root_buf)).await;
                    match open_music_root_dir(root, tracker, on_disk, &self.config_dir).await {
                        Ok(dir) => dir,
                        Err(err) => {
                            return (
                                CheckVerdict::Wait {
                                    root: root.to_path_buf(),
                                    line: format!("The music folder is not available right now. ({err})"),
                                    ask_proof: false,
                                },
                                report,
                            );
                        }
                    }
                }
            };
            return (
                CheckVerdict::NoGuard {
                    root: root.to_path_buf(),
                    root_dir,
                },
                report,
            );
        }

        let seam = self.seam_for_root(root);

        // Step 2: seam breaker open -> Wait immediately with zero stats.
        if seam.breaker().is_some() {
            report.breaker_open = true;
            return (
                CheckVerdict::Wait {
                    root: root.to_path_buf(),
                    line: "The music folder stopped answering.".to_string(),
                    ask_proof: false,
                },
                report,
            );
        }

        // Open the RootDir handle before any proof read so every check call runs relative to it.
        let root_dir = match open_music_root_dir(root, tracker, seam.uses_root_dir(), &self.config_dir).await
        {
            Ok(dir) => dir,
            Err(err) => {
                return (
                    CheckVerdict::Wait {
                        root: root.to_path_buf(),
                        line: format!("The music folder is not available right now. ({err})"),
                        ask_proof: false,
                    },
                    report,
                );
            }
        };

        let store_open = self.state.get().store == StoreState::Open;
        let (store_opt, lib_opt) = {
            let live = self.live.lock();
            (live.store.clone(), live.root.as_ref().map(|r| r.scanner.lib()))
        };

        // Step 3: store not open or witnesses not yet synced -> verify through <config>/library-witnesses.json.
        if !store_open || store_opt.is_none() || !self.witness_tracker.is_synced() {
            let copy_path = self.witness_tracker.copy_file_path();
            let ops = self.witness_tracker.ops();
            let read_res = tokio::task::spawn_blocking(move || read_copy(ops.as_ref(), &copy_path))
                .await
                .unwrap_or_else(|_| ReadCopy::Unreadable("witness copy read canceled".to_owned()));
            let copy = match read_res {
                ReadCopy::Present(copy) => copy,
                ReadCopy::Missing | ReadCopy::Unreadable(_) => {
                    return (
                        CheckVerdict::Wait {
                            root: root.to_path_buf(),
                            line: "Octo's library is not ready yet; waiting to verify the music folder."
                                .to_string(),
                            ask_proof: false,
                        },
                        report,
                    );
                }
            };
            if normalize_lexical(&copy.root).path != normalize_lexical(root).path {
                return (
                    CheckVerdict::Wait {
                        root: root.to_path_buf(),
                        line: "The music folder does not match Octo's saved witness copy.".to_string(),
                        ask_proof: false,
                    },
                    report,
                );
            }
            let candidates: Vec<_> = copy
                .witnesses
                .iter()
                .chain(copy.inherited.iter())
                .filter(|w| w.size > 0 && w.mtime_ns != 0)
                .cloned()
                .collect();
            if !copy.has_rows && candidates.is_empty() {
                return (
                    CheckVerdict::Pass {
                        root: root.to_path_buf(),
                        root_dir,
                        ensure_top_dirs: vec![PathBuf::from(".octo-incoming")],
                    },
                    report,
                );
            }
            if candidates.is_empty() {
                return (
                    CheckVerdict::Wait {
                        root: root.to_path_buf(),
                        line: "Octo's library has no usable witness yet; waiting for it to open.".to_string(),
                        ask_proof: false,
                    },
                    report,
                );
            }
            for witness in &candidates {
                report.stats_made += 1;
                match seam.check_stat(Some(&root_dir), &witness.path).await {
                    Ok(stat) if proof::witness_matches_stat(witness, stat.size, stat.mtime_ns) => {
                        return (
                            CheckVerdict::Pass {
                                root: root.to_path_buf(),
                                root_dir,
                                ensure_top_dirs: vec![PathBuf::from(".octo-incoming")],
                            },
                            report,
                        );
                    }
                    Ok(_) => {}
                    Err(err) if is_watchdog_or_wait(&err) => {
                        report.from_watchdog = true;
                        return (
                            CheckVerdict::Wait {
                                root: root.to_path_buf(),
                                line: "The music folder stopped answering.".to_string(),
                                ask_proof: false,
                            },
                            report,
                        );
                    }
                    Err(_) => {}
                }
            }
            return (
                CheckVerdict::Wait {
                    root: root.to_path_buf(),
                    line: "The music folder does not match Octo's library.".to_string(),
                    ask_proof: false,
                },
                report,
            );
        }

        // Step 4: store is open. Empty store (`none`) with no inherited witnesses passes at once.
        let snap = self.witness_tracker.snapshot();
        let usable_inherited: Vec<_> = snap
            .inherited
            .iter()
            .filter(|w| w.size > 0 && w.mtime_ns != 0)
            .cloned()
            .collect();
        if !snap.has_rows && usable_inherited.is_empty() {
            return (
                CheckVerdict::Pass {
                    root: root.to_path_buf(),
                    root_dir,
                    ensure_top_dirs: vec![PathBuf::from(".octo-incoming")],
                },
                report,
            );
        }

        // Step 5: check in-memory witnesses (plus inherited witnesses if present), stopping on the
        // first match.
        let mut seen_paths: std::collections::HashSet<octo_library::LibPath> =
            std::collections::HashSet::new();
        let mut checked_any_usable = false;
        let step_five: Vec<_> = snap
            .witnesses
            .iter()
            .chain(usable_inherited.iter())
            .filter(|w| w.size > 0 && w.mtime_ns != 0)
            .cloned()
            .collect();
        for witness in &step_five {
            if !seen_paths.insert(witness.path.clone()) {
                continue;
            }
            checked_any_usable = true;
            report.stats_made += 1;
            match seam.check_stat(Some(&root_dir), &witness.path).await {
                Ok(stat) if proof::witness_matches_stat(witness, stat.size, stat.mtime_ns) => {
                    return (
                        CheckVerdict::Pass {
                            root: root.to_path_buf(),
                            root_dir,
                            ensure_top_dirs: vec![PathBuf::from(".octo-incoming")],
                        },
                        report,
                    );
                }
                Ok(_) => {}
                Err(err) if is_watchdog_or_wait(&err) => {
                    report.from_watchdog = true;
                    return (
                        CheckVerdict::Wait {
                            root: root.to_path_buf(),
                            line: "The music folder stopped answering.".to_string(),
                            ask_proof: false,
                        },
                        report,
                    );
                }
                Err(_) => {}
            }
        }

        // Step 6: fallback to `rows::sample_present_excluding(conn, lib, 8, &exclude)` on a reader
        // connection when the store has rows, skipping paths already checked in Step 5.
        if snap.has_rows
            && let (Some(store), Some(lib)) = (store_opt, lib_opt)
        {
            let exclude = seen_paths.clone();
            let sample = store
                .read(move |conn| {
                    Ok(rows::sample_present_excluding(conn, lib, 8, &exclude).unwrap_or_default())
                })
                .await
                .unwrap_or_default();
            for witness in &sample {
                if !seen_paths.insert(witness.path.clone()) {
                    continue;
                }
                checked_any_usable = true;
                report.stats_made += 1;
                match seam.check_stat(Some(&root_dir), &witness.path).await {
                    Ok(stat) if proof::witness_matches_stat(witness, stat.size, stat.mtime_ns) => {
                        return (
                            CheckVerdict::Pass {
                                root: root.to_path_buf(),
                                root_dir,
                                ensure_top_dirs: vec![PathBuf::from(".octo-incoming")],
                            },
                            report,
                        );
                    }
                    Ok(_) => {}
                    Err(err) if is_watchdog_or_wait(&err) => {
                        report.from_watchdog = true;
                        return (
                            CheckVerdict::Wait {
                                root: root.to_path_buf(),
                                line: "The music folder stopped answering.".to_string(),
                                ask_proof: false,
                            },
                            report,
                        );
                    }
                    Err(_) => {}
                }
            }
        }

        // Step 7: store has rows, but zero usable rows existed across steps 5 and 6. Verify one
        // registered hold marker under root and one non-empty non-`.octo-*` root listing, tracking
        // the listing baseline so a new top-level entry requests one proof pass.
        if snap.has_rows && !checked_any_usable {
            let entries = match seam.check_list(Some(&root_dir), &LibPath::root()).await {
                Ok(entries) => entries,
                Err(err) if is_watchdog_or_wait(&err) => {
                    report.from_watchdog = true;
                    return (
                        CheckVerdict::Wait {
                            root: root.to_path_buf(),
                            line: "The music folder stopped answering.".to_string(),
                            ask_proof: false,
                        },
                        report,
                    );
                }
                Err(_) => {
                    return (
                        CheckVerdict::Wait {
                            root: root.to_path_buf(),
                            line: "The music folder could not be listed.".to_string(),
                            ask_proof: false,
                        },
                        report,
                    );
                }
            };
            let mut non_octo: Vec<Vec<u8>> = entries
                .into_iter()
                .map(|e| e.name.into_bytes())
                .filter(|name| !name.starts_with(b".octo-"))
                .collect();
            non_octo.sort();

            let norm_root = normalize_lexical(root).path;
            let holds = folder_token::registered_holds_under(&norm_root);
            let mut marker_matched = false;
            for (hold_root, tokens) in &holds {
                let Ok(rel_dir) = hold_root.strip_prefix(&norm_root) else {
                    continue;
                };
                let marker_rel = if rel_dir.as_os_str().is_empty() {
                    LibPath::from_text(folder_token::MARKER_NAME)
                } else {
                    LibPath::from_os(rel_dir.join(folder_token::MARKER_NAME).as_os_str())
                };
                match seam.check_read_small(Some(&root_dir), &marker_rel, 4096).await {
                    Ok(bytes) => {
                        if let Ok(text) = std::str::from_utf8(&bytes)
                            && let Some(token) = folder_token::token_in(text)
                            && tokens.contains(&token)
                        {
                            marker_matched = true;
                            break;
                        }
                    }
                    Err(err) if is_watchdog_or_wait(&err) => {
                        report.from_watchdog = true;
                        return (
                            CheckVerdict::Wait {
                                root: root.to_path_buf(),
                                line: "The music folder stopped answering.".to_string(),
                                ask_proof: false,
                            },
                            report,
                        );
                    }
                    Err(_) => {}
                }
            }

            if marker_matched && !non_octo.is_empty() {
                return (
                    CheckVerdict::Pass {
                        root: root.to_path_buf(),
                        root_dir,
                        ensure_top_dirs: vec![PathBuf::from(".octo-incoming")],
                    },
                    report,
                );
            }

            if self.witness_tracker.check_and_update_baseline(non_octo) {
                self.request_proof_pass();
            }
            return (
                CheckVerdict::Wait {
                    root: root.to_path_buf(),
                    line: "Octo is verifying the music folder.".to_string(),
                    ask_proof: false,
                },
                report,
            );
        }

        let ask_proof = self.state.get().mounted != Mounted::Unproven;
        (
            CheckVerdict::Wait {
                root: root.to_path_buf(),
                line: "The music folder does not match Octo's library.".to_string(),
                ask_proof,
            },
            report,
        )
    }

    fn request_proof_pass(&self) {
        OwnLibraryService::request_proof_pass(self);
    }
}

#[cfg(test)]
#[path = "service_kit.rs"]
pub(crate) mod service_kit;

#[cfg(test)]
#[path = "opening_kit_tests.rs"]
pub(crate) mod opening_kit;

#[cfg(test)]
#[path = "opening_tests.rs"]
mod opening_tests;

#[cfg(test)]
#[path = "service_tests.rs"]
mod tests;

#[path = "missing_kind.rs"]
pub mod missing_kind;

#[cfg(test)]
#[path = "known_fake.rs"]
pub(crate) mod known_fake;

#[cfg(test)]
#[path = "known_callers_tests.rs"]
mod known_callers_tests;

#[cfg(test)]
#[path = "missing_kind_tests.rs"]
mod missing_kind_tests;

#[cfg(test)]
#[path = "service_start_tests.rs"]
mod service_start_tests;

#[cfg(test)]
#[path = "write_doors_tests.rs"]
mod write_doors_tests;
