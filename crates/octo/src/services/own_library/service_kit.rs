//! A running own library for the service, route and drain tests: Octo mode, the music folder on
//! in-memory roots (one per folder path), the scripted extractor, a manual clock and timer, and a
//! real store in the test's own config folder. A test waits on work: the library state channel
//! and the count of whole passes that ended.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use octo_core::settings::AppSettings;
use octo_library::ids::{IdSource, OsRandom};
use octo_library::read::Extractor;
use octo_store::Store;
use parking_lot::Mutex;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::{Extracting, LIBRARY_DB, MakeFollow, Mode, MusicRoot, OpenStore, OwnLibraryService, Seams};
use crate::app::{AppState, TestServices};
use crate::services::own_library::clock::{Clock, ManualClock};
use crate::services::own_library::disk_fs::DiskFs;
use crate::services::own_library::mem_fs::MemFs;
use crate::services::own_library::meta::{self, LibraryRow};
use crate::services::own_library::placement::LibraryList;
use crate::services::own_library::root_change::MAIN_LIBRARY;
use crate::services::own_library::scan_follow::{FollowTimes, NavidromeFollow};
use crate::services::own_library::scanner::PassRequest;
use crate::services::own_library::schema;
use crate::services::own_library::seam_types::RootFs;
use crate::services::own_library::state::LibraryState;
use crate::services::own_library::test_kit::{KIT_START_MS, ScriptedExtractor};
use crate::services::own_library::timer::{ManualTimer, Timer};

pub const MUSIC: &str = "/music";

pub struct Setup {
    pub enabled: bool,
    pub folder_known: bool,
    pub mode: Mode,
    pub libraries: Option<Arc<dyn LibraryList>>,
    pub follow: Option<Arc<dyn NavidromeFollow>>,
    /// The music folder as production finds it (the shared `MusicFolder`, with Navidrome's
    /// detection off) instead of the kit's `move_music` folder.
    pub music_from_settings: bool,
    /// Optional existing config folder to reuse across restarts or rebuilds.
    pub config_dir: Option<PathBuf>,
    /// Optional initial music root path (defaults to `/music`).
    pub music_root: Option<PathBuf>,
    /// When true, backs the root seam with real `DiskFs` instead of `MemFs`.
    pub use_disk_fs: bool,
    /// Optional custom `open_store` seam for testing initial open failures and recovery.
    pub open_store: Option<OpenStore>,
}

impl Default for Setup {
    fn default() -> Setup {
        Setup {
            enabled: true,
            folder_known: true,
            mode: Mode::Octo,
            libraries: None,
            follow: None,
            music_from_settings: false,
            config_dir: None,
            music_root: None,
            use_disk_fs: false,
            open_store: None,
        }
    }
}

pub struct ServiceKit {
    pub state: octo_gate_ticket::Guarded<AppState>,
    pub service: Arc<OwnLibraryService>,
    opens: Arc<AtomicUsize>,
    shutdowns: Arc<AtomicUsize>,
    roots: Arc<Mutex<BTreeMap<PathBuf, Arc<MemFs>>>>,
    music: Arc<Mutex<PathBuf>>,
    timer: Arc<ManualTimer>,
    stopping: CancellationToken,
    worker: Option<JoinHandle<anyhow::Result<()>>>,
    _owned_config_dir: Option<tempfile::TempDir>,
    config_path: PathBuf,
}

impl ServiceKit {
    /// The service built as `AppState` builds it, with the worker not yet running: a test applies
    /// the settings itself (`apply`) or starts the worker (`run_worker`).
    pub async fn start(setup: Setup) -> ServiceKit {
        let (owned_config_dir, config_path) = match setup.config_dir {
            Some(path) => (None, path),
            None => {
                let dir = tempfile::tempdir().expect("a config folder");
                let path = dir.path().to_path_buf();
                (Some(dir), path)
            }
        };
        let clock = ManualClock::new(KIT_START_MS);
        let timer = ManualTimer::new();
        let extractor = ScriptedExtractor::new();
        let opens = Arc::new(AtomicUsize::new(0));
        let shutdowns = Arc::new(AtomicUsize::new(0));
        let roots: Arc<Mutex<BTreeMap<PathBuf, Arc<MemFs>>>> = Arc::new(Mutex::new(BTreeMap::new()));
        let initial_music = setup.music_root.unwrap_or_else(|| PathBuf::from(MUSIC));
        let music = Arc::new(Mutex::new(initial_music.clone()));
        let use_disk_fs = setup.use_disk_fs;
        let custom_open = setup.open_store;
        let seams = Seams {
            open_store: {
                let opens = Arc::clone(&opens);
                Arc::new(move |path: &Path| {
                    opens.fetch_add(1, Ordering::SeqCst);
                    if let Some(open) = &custom_open {
                        open(path)
                    } else {
                        Store::open(path, schema::schema())
                    }
                })
            },
            root_fs: {
                let roots = Arc::clone(&roots);
                Arc::new(move |root: &Path, events| {
                    if use_disk_fs {
                        return Arc::new(DiskFs::new(root.to_path_buf(), events)) as Arc<dyn RootFs>;
                    }
                    let fs = Arc::clone(
                        roots
                            .lock()
                            .entry(root.to_path_buf())
                            .or_insert_with(|| Arc::new(MemFs::new())),
                    );
                    if let Some(sink) = events {
                        fs.set_events(sink);
                    }
                    fs as Arc<dyn RootFs>
                })
            },
            extractor: {
                let (extractor, shutdowns) = (Arc::clone(&extractor), Arc::clone(&shutdowns));
                Arc::new(move || {
                    let shutdowns = Arc::clone(&shutdowns);
                    Extracting {
                        extractor: Arc::clone(&extractor) as Arc<dyn Extractor>,
                        shutdown: Arc::new(move || {
                            shutdowns.fetch_add(1, Ordering::SeqCst);
                        }),
                    }
                })
            },
            ids: Arc::new(|| Box::new(OsRandom) as Box<dyn IdSource>),
            clock: Arc::clone(&clock) as Arc<dyn Clock>,
            timer: Arc::clone(&timer) as Arc<dyn Timer>,
            mode: setup.mode,
            music_root: (!setup.music_from_settings).then(|| {
                let music = Arc::clone(&music);
                Arc::new(move || Some(music.lock().clone())) as MusicRoot
            }),
            folder_exists: Arc::new(|_: &Path| true),
            folder_known: setup.folder_known,
            follow_times: FollowTimes::default(),
            follow: setup
                .follow
                .map(|follow| Arc::new(move || Arc::clone(&follow)) as MakeFollow),
            libraries: setup.libraries,
        };
        let mut settings = AppSettings::default();
        settings.own_library.enabled = setup.enabled;
        if setup.music_from_settings {
            settings.subsonic.auto_detect_download_path = false;
        }
        let state = AppState::for_tests_with(
            settings,
            TestServices {
                config_dir: Some(config_path.clone()),
                own_library: Some(Arc::new(move || seams.clone())),
                ..TestServices::default()
            },
        );
        if !setup.music_from_settings {
            state.music_folder.set_for_tests(&initial_music);
        }
        let service = Arc::clone(&state.own_library);
        ServiceKit {
            state,
            service,
            opens,
            shutdowns,
            roots,
            music,
            timer,
            stopping: CancellationToken::new(),
            worker: None,
            _owned_config_dir: owned_config_dir,
            config_path,
        }
    }

    /// The in-memory folder at `root` (made empty on first use).
    pub fn fs(&self, root: &str) -> Arc<MemFs> {
        Arc::clone(
            self.roots
                .lock()
                .entry(PathBuf::from(root))
                .or_insert_with(|| Arc::new(MemFs::new())),
        )
    }

    /// Where the music folder is from now on (`apply` or a settings change acts on it).
    pub fn move_music(&self, to: &str) {
        *self.music.lock() = PathBuf::from(to);
        self.state.music_folder.set_for_tests(to);
    }

    /// Placement gate parts wired on the kit's `AppState`.
    #[allow(dead_code)]
    pub fn gate_parts(&self) -> crate::services::gate::GateParts {
        self.state.gate_parts()
    }

    /// Applies the current settings as the worker does, and returns when the switch is done.
    pub async fn apply(&self) {
        let settings = self.state.settings.current();
        self.service.apply(&settings).await;
    }

    /// Changes `OwnLibrary:Enabled` in the settings only (the worker, when running, acts on it).
    pub fn switch(&self, on: bool) {
        let mut settings: AppSettings = (*self.state.settings.current()).clone();
        settings.own_library.enabled = on;
        self.state.settings.set(settings);
    }

    /// Changes `OwnLibrary:Enabled` and applies it.
    pub async fn set_enabled(&self, on: bool) {
        self.switch(on);
        self.apply().await;
    }

    pub fn run_worker(&mut self) {
        self.worker = Some(tokio::spawn(Arc::clone(&self.service).run(self.stopping.clone())));
    }

    pub async fn until(&self, what: &str, test: impl Fn(&LibraryState) -> bool) {
        let mut states = self.service.state().subscribe();
        states
            .wait_for(|state| test(state))
            .await
            .unwrap_or_else(|_| panic!("{what}: the state cell closed"));
    }

    /// Returns once `count` whole passes have ended since the service was made.
    pub async fn wholes(&self, count: u64) {
        let mut ended = self.service.wholes.subscribe();
        ended
            .wait_for(|ended| *ended >= count)
            .await
            .expect("the pass count stays open");
    }

    /// Returns once `count` root-retry waits have started since the service was made.
    #[allow(dead_code)]
    pub async fn retries(&self, count: u64) {
        let mut seen = self.service.retries.subscribe();
        seen.wait_for(|seen| *seen >= count)
            .await
            .expect("the retry count stays open");
    }

    pub fn timer(&self) -> Arc<ManualTimer> {
        Arc::clone(&self.timer)
    }

    pub fn opens(&self) -> usize {
        self.opens.load(Ordering::SeqCst)
    }

    pub fn shutdowns(&self) -> usize {
        self.shutdowns.load(Ordering::SeqCst)
    }

    #[allow(dead_code)]
    pub fn config_dir_path(&self) -> &Path {
        &self.config_path
    }

    pub fn db_path(&self) -> PathBuf {
        self.config_path.join(LIBRARY_DB)
    }

    /// Requests a scan pass on the running scanner and waits for the next whole pass to finish.
    pub async fn run_whole(&self, request: PassRequest) {
        let before = *self.service.wholes.borrow();
        let scanner = self
            .service
            .live
            .lock()
            .root
            .as_ref()
            .expect("root running")
            .scanner
            .clone();
        scanner.request(request);
        self.wholes(before + 1).await;
    }

    pub fn store(&self) -> Store {
        self.service.live.lock().store.clone().expect("the store is open")
    }

    /// Every song row's id with its path (none for a missing row), in key order.
    pub async fn ids(&self) -> Vec<(String, Option<String>)> {
        self.store()
            .read(|conn| {
                let mut statement = conn.prepare("SELECT id, rel_path FROM song ORDER BY sk")?;
                statement
                    .query_map([], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, Option<Vec<u8>>>(1)?
                                .map(|path| String::from_utf8_lossy(&path).into_owned()),
                        ))
                    })?
                    .collect()
            })
            .await
            .expect("the songs read")
    }

    /// The main library's row.
    pub async fn main_row(&self) -> LibraryRow {
        self.store()
            .read(|conn| {
                let lib: i64 = meta::get(conn, MAIN_LIBRARY)?
                    .and_then(|lib| lib.parse().ok())
                    .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
                meta::library(conn, lib)?.ok_or(rusqlite::Error::QueryReturnedNoRows)
            })
            .await
            .expect("the main library row")
    }

    /// The worker's stop, then the drain's close; safe after either already ran.
    pub async fn stop(mut self) {
        self.stopping.cancel();
        if let Some(worker) = self.worker.take() {
            worker
                .await
                .expect("the worker ends")
                .expect("the worker ends well");
        }
        self.service.stop_work().await;
        self.service
            .close_after_drain(std::future::ready(()), Duration::from_secs(8))
            .await;
    }
}
