//! Octo mode with its library database held at opening: the store's machine answers no lock request
//! until the test says how the open ends. The service runs on a manual timer, so a call that waits
//! is seen waiting and no clock ever ends the wait.

use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use octo_core::settings::{AppSettings, ServerMode};
use octo_store::{FileStamp, Identity, LockTry, RealHost, Store, StoreHost};
use parking_lot::{Condvar, Mutex};
use tokio_util::sync::CancellationToken;

use super::{Mode, OwnLibraryService, Seams};
use crate::app::{AppState, TestServices};
use crate::services::own_library::schema;
use crate::services::own_library::timer::{ManualTimer, Timer};
use crate::services::user_data::rule_fns::library_open_options;

/// How the held open ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ending {
    Open,
    Held,
    Failed,
}

/// The words of a failed open in these tests.
pub(crate) const LOCK_FAILED: &str = "the disk said no";

#[derive(Default)]
struct LockGate {
    ending: Mutex<Option<Ending>>,
    decided: Condvar,
}

impl LockGate {
    fn end(&self, ending: Ending) {
        *self.ending.lock() = Some(ending);
        self.decided.notify_all();
    }

    fn wait(&self) -> Ending {
        let mut ending = self.ending.lock();
        loop {
            if let Some(ending) = *ending {
                return ending;
            }
            self.decided.wait(&mut ending);
        }
    }
}

/// The real machine, whose lock answers wait for the gate.
struct GatedHost {
    real: RealHost,
    gate: Arc<LockGate>,
}

impl StoreHost for GatedHost {
    fn mountinfo(&self) -> io::Result<String> {
        self.real.mountinfo()
    }

    fn canonical(&self, path: &Path) -> io::Result<PathBuf> {
        self.real.canonical(path)
    }

    fn visible(&self, path: &str) -> bool {
        self.real.visible(path)
    }

    fn try_lock(&self, path: &Path) -> LockTry {
        match self.gate.wait() {
            Ending::Open => self.real.try_lock(path),
            Ending::Held => LockTry::Held,
            Ending::Failed => LockTry::Failed(io::Error::other(LOCK_FAILED)),
        }
    }

    fn identity(&self) -> Identity {
        self.real.identity()
    }

    fn boot_ms(&self) -> u64 {
        self.real.boot_ms()
    }

    fn create_new(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        self.real.create_new(path, bytes)
    }

    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        self.real.read(path)
    }

    fn overwrite(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        self.real.overwrite(path, bytes)
    }

    fn exists(&self, path: &Path) -> io::Result<bool> {
        self.real.exists(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.real.rename(from, to)
    }

    fn link(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.real.link(from, to)
    }

    fn remove(&self, path: &Path) -> io::Result<()> {
        self.real.remove(path)
    }

    fn list(&self, dir: &Path) -> io::Result<Vec<String>> {
        self.real.list(dir)
    }

    fn size(&self, path: &Path) -> io::Result<u64> {
        self.real.size(path)
    }

    fn stamp(&self, path: &Path) -> io::Result<Option<FileStamp>> {
        self.real.stamp(path)
    }

    fn head(&self, path: &Path, len: usize) -> io::Result<Vec<u8>> {
        self.real.head(path, len)
    }

    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        self.real.sync_dir(dir)
    }
}

/// A server whose library database is opening, and stays so until [`OpeningKit::end`].
pub(crate) struct OpeningKit {
    pub state: octo_gate_ticket::Guarded<AppState>,
    pub dir: tempfile::TempDir,
    gate: Arc<LockGate>,
    timer: Arc<ManualTimer>,
    stop: CancellationToken,
}

impl OpeningKit {
    pub async fn start() -> OpeningKit {
        let dir = tempfile::tempdir().expect("a folder");
        let music = dir.path().join("music");
        std::fs::create_dir_all(&music).expect("a music folder");
        let gate = Arc::new(LockGate::default());
        let timer = ManualTimer::new();
        let seams = Seams {
            open_store: {
                let gate = Arc::clone(&gate);
                Arc::new(move |path: &Path| {
                    let mut options = library_open_options();
                    options.host = Arc::new(GatedHost {
                        real: RealHost::new(),
                        gate: Arc::clone(&gate),
                    });
                    Store::open_with(path, schema::schema(), options)
                })
            },
            timer: Arc::clone(&timer) as Arc<dyn Timer>,
            mode: Mode::Octo,
            folder_known: true,
            ..Seams::real()
        };
        let mut settings = AppSettings::default();
        settings.server.mode = ServerMode::Octo;
        settings.subsonic.url = None;
        settings.family.enabled = true;
        let state = AppState::for_tests_with(
            settings,
            TestServices {
                config_dir: Some(dir.path().join("config")),
                raw_settings: vec![(
                    "Library:DownloadPath".to_string(),
                    music.to_string_lossy().into_owned(),
                )],
                own_library: Some(Arc::new(move || seams.clone())),
                ..TestServices::default()
            },
        );
        state.music_folder.set_for_tests(&music);
        let current = state.settings.current().clone();
        state.own_library.apply(&current).await;
        assert!(state.own_library.live_store().is_some(), "the open began");
        OpeningKit {
            state,
            dir,
            gate,
            timer,
            stop: CancellationToken::new(),
        }
    }

    /// Lets the open end.
    pub fn end(&self, ending: Ending) {
        self.gate.end(ending);
    }

    pub fn library(&self) -> Arc<OwnLibraryService> {
        Arc::clone(&self.state.own_library)
    }

    /// Moves the service's clock.
    pub fn advance(&self, by: Duration) {
        self.timer.advance(by);
    }

    /// Runs the service's worker to its stop, as a shutdown does.
    pub async fn shut_down(&self) {
        self.stop.cancel();
        self.library()
            .run(self.stop.clone())
            .await
            .expect("the worker stops");
    }

    /// Runs `call` until it waits for the open, does `then`, and answers what the call answers. A
    /// call that answers before it waits fails the test.
    pub async fn while_waiting<T>(&self, call: impl Future<Output = T>, then: impl AsyncFnOnce()) -> T {
        let waits = self.timer.started() + 1;
        let mut call = std::pin::pin!(call);
        tokio::select! {
            biased;
            _ = &mut call => panic!("the call did not wait for the library to open"),
            () = self.timer.wait_started(waits) => {}
        }
        let ((), answer) = tokio::join!(then(), call);
        answer
    }
}

impl Drop for OpeningKit {
    fn drop(&mut self) {
        self.gate.end(Ending::Failed);
    }
}
