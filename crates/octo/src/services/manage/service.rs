//! The Manage service: the parts it works with, the staged selections, and the clock every
//! Manage timer reads (settable in tests).

use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use octo_core::settings::SettingsStore;
use octo_store::Store;
use tokio_util::sync::CancellationToken;

use super::candidates::CandidateCache;
use super::counts::CountCache;
use super::errors::{ManageError, octo_code, words};
use super::run_store;
use super::runs::{EngineParts, RunEngine};
use super::selection::{Selection, read_rules};
use super::stage::{StageAck, StagePart, StageStore, Staged};
use crate::services::accounts::{AccountService, Principal};
use crate::services::family::pool::FamilyPool;
use crate::services::library::LibraryActionJournal;
use crate::services::library::own_library_api::LibraryStore;
use crate::services::own_library::service::OwnLibraryService;
use crate::services::user_data::UserDataService;

/// The time Manage reads: stage expiry, run times, waits between retries.
pub trait ManageClock: Send + Sync {
    /// Milliseconds since the Unix epoch.
    fn now_ms(&self) -> i64;
    /// Blocks the calling thread for `for_ms`, or until `stop` is cancelled. True when the whole
    /// wait passed. Call it on a blocking thread only.
    fn wait(&self, for_ms: u64, stop: &CancellationToken) -> bool;
}

/// The wall clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl ManageClock for SystemClock {
    fn now_ms(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX))
            .unwrap_or(0)
    }

    fn wait(&self, for_ms: u64, stop: &CancellationToken) -> bool {
        const SLICE_MS: u64 = 50;
        let mut left = for_ms;
        while left > 0 {
            if stop.is_cancelled() {
                return false;
            }
            let step = left.min(SLICE_MS);
            std::thread::sleep(Duration::from_millis(step));
            left -= step;
        }
        !stop.is_cancelled()
    }
}

/// A clock a test sets; a wait moves it on at once.
#[derive(Debug)]
pub struct TestClock {
    now: AtomicI64,
}

impl TestClock {
    pub fn new(start_ms: i64) -> Arc<TestClock> {
        Arc::new(TestClock {
            now: AtomicI64::new(start_ms),
        })
    }

    pub fn advance(&self, by_ms: i64) {
        self.now.fetch_add(by_ms, Ordering::SeqCst);
    }

    pub fn set(&self, to_ms: i64) {
        self.now.store(to_ms, Ordering::SeqCst);
    }
}

impl ManageClock for TestClock {
    fn now_ms(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }

    fn wait(&self, for_ms: u64, stop: &CancellationToken) -> bool {
        if stop.is_cancelled() {
            return false;
        }
        self.advance(i64::try_from(for_ms).unwrap_or(i64::MAX));
        true
    }
}

/// What the Manage service works with.
#[derive(Clone)]
pub struct ManageParts {
    /// `library.db` while Octo's library is open.
    pub library: LibraryStore,
    pub own_library: Arc<OwnLibraryService>,
    pub user_data: Arc<UserDataService>,
    pub accounts: Arc<AccountService>,
    pub settings: Arc<SettingsStore>,
    /// The Family pool, when Family is part of this server.
    pub family: Option<Arc<FamilyPool>>,
    /// Octo's data folder (run backups live under it).
    pub data_dir: PathBuf,
    /// The system root `/proc` and `/sys` are read under (a test folder in tests).
    pub sys_root: PathBuf,
    pub clock: Arc<dyn ManageClock>,
}

pub struct ManageService {
    pub(crate) parts: ManageParts,
    pub(crate) stages: StageStore,
    pub(crate) counts: CountCache,
    pub(crate) engine: Arc<RunEngine>,
    pub(crate) candidates: CandidateCache,
    /// Cover and artist picture runs of this service work one at a time.
    pub(crate) art_runs: tokio::sync::Mutex<()>,
    /// The app actions' history and the history keys the apps' Trash list shows (`app_trash`),
    /// handed over once at start.
    pub(crate) action_history: OnceLock<(Arc<LibraryActionJournal>, super::app_trash::ShownTrash)>,
}

impl ManageService {
    pub fn new(parts: ManageParts) -> Arc<Self> {
        Arc::new(Self {
            stages: StageStore::new(Arc::clone(&parts.clock)),
            counts: CountCache::new(),
            engine: RunEngine::new(EngineParts::live(&parts)),
            candidates: CandidateCache::default(),
            art_runs: tokio::sync::Mutex::new(()),
            action_history: OnceLock::new(),
            parts,
        })
    }

    pub fn parts(&self) -> &ManageParts {
        &self.parts
    }

    /// Whether this server runs its own library (fixed at start-up).
    pub fn is_octo(&self) -> bool {
        self.parts.settings.startup_mode().is_octo()
    }

    pub fn now_ms(&self) -> i64 {
        self.parts.clock.now_ms()
    }

    /// The open `library.db`.
    pub fn library(&self) -> Result<Store, ManageError> {
        (self.parts.library)().ok_or_else(|| ManageError::new(0, octo_code::NOT_OPEN, words::NOT_OPEN))
    }

    /// Stages one part of a large selection for `user`. A select-all part's rules are checked
    /// here, so a bad rule is refused before every part has been sent.
    pub async fn stage_part(&self, user: &str, part: StagePart) -> Result<StageAck, ManageError> {
        if let Some(text) = &part.rules {
            read_rules(text)?;
        }
        if self.run_named(&part.run_id).await? {
            return Err(ManageError::new(
                10,
                octo_code::STAGE_STARTED,
                words::STAGE_STARTED,
            ));
        }
        self.stages.put(user, part)
    }

    /// Whether an `edit_run` row already carries this id.
    pub async fn run_named(&self, run_id: &str) -> Result<bool, ManageError> {
        let store = self.library()?;
        let run_id = run_id.to_string();
        let found = store.read(move |conn| run_store::get_run(conn, &run_id)).await?;
        Ok(found.is_some())
    }

    /// Takes `user`'s whole staged selection; the stage is gone afterwards.
    pub fn take_stage(&self, user: &str, run_id: &str) -> Result<Staged, ManageError> {
        self.stages.take(user, run_id)
    }

    /// A selection that names a stage, filled from that stage; any other selection as it came.
    pub fn fill_stage(&self, user: &str, selection: Selection) -> Result<Selection, ManageError> {
        let Some(run_id) = selection.stage.clone() else {
            return Ok(selection);
        };
        let staged = self.take_stage(user, &run_id)?;
        let rules = staged.rules.as_deref().map(read_rules).transpose()?;
        Ok(Selection {
            kind: selection.kind,
            ids: staged.ids,
            exclude: staged.exclude,
            rules,
            stamps: staged.stamps,
            stage: Some(run_id),
        })
    }
}

/// The admin check every admin action makes, read live from the accounts on each request: an
/// admin disabled or demoted mid-session is refused at once. Answers the admin's username.
pub async fn manage_admin(accounts: &AccountService, principal: &Principal) -> Result<String, ManageError> {
    let Some(username) = principal.username() else {
        return Err(ManageError::not_admin());
    };
    if accounts.is_active_admin(username).await {
        Ok(username.to_string())
    } else {
        Err(ManageError::not_admin())
    }
}

/// A run a stop interrupted, as Needs attention lists it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunSummary {
    pub run_id: String,
    pub label: String,
    pub started_by: String,
    pub created_at: i64,
    /// Files the run finished, failed or skipped.
    pub done: u64,
    pub total: u64,
}

/// A file a run could not finish because it changed outside Octo during the edit.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileSummary {
    pub run_id: String,
    /// The run item; `manageUndo`'s `item` and the run view name it.
    pub pk: i64,
    pub song_id: Option<String>,
    pub title: String,
    pub artist: String,
    pub at: i64,
}

/// A song a Manage remove run moved to its library's trash.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrashedSong {
    /// The run item; Put back posts `manageUndo` with `run` and this as `item`.
    pub pk: i64,
    pub run: String,
    pub song_id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub removed_at: i64,
    pub removed_by: String,
}
