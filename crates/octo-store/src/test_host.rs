//! The test machine: real files in a temp folder, a scripted mount table and lock, a boot clock that moves with
//! the ticker, and hooks that pause or fail file calls.
#![allow(dead_code)] // Not every platform runs every case, so some helpers go unused on one of them.

use std::collections::{HashSet, VecDeque};
use std::future::Future;
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};
use rusqlite::Connection;
use tokio::runtime::Runtime;

use crate::conn::{Migration, Schema};
use crate::holder::Holder;
use crate::host::{FileStamp, Identity, LockHandle, LockTry, StoreHost, head_of, stamp_of};
use crate::store::{OpenOptions, Store, StoreError, StoreState, StoreTimes};
use crate::ticker::{ManualTicker, Ticker};

pub(crate) const HB: u64 = 2_000;
pub(crate) const LIMIT: Duration = Duration::from_secs(10);

pub(crate) const LOCAL: &str = "25 1 8:1 / /config rw,relatime shared:1 - ext4 /dev/sda1 rw\n";
pub(crate) const NFS_NOLOCK: &str =
    "30 1 0:40 / /config rw,relatime - nfs nas:/octo rw,vers=3,nolock,local_lock=all\n";
pub(crate) const NFS: &str = "30 1 0:40 / /config rw,relatime - nfs4 nas:/octo rw,vers=4.2,local_lock=none\n";
pub(crate) const FUSE: &str = "31 1 0:41 / /config rw - fuse.sshfs me@box:/octo rw,user_id=0\n";

/// A query that runs until it is interrupted.
pub(crate) const ENDLESS: &str =
    "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) SELECT count(*) FROM c";

pub(crate) const T_V1: &[Migration] = &[Migration {
    to_version: 1,
    sql: "CREATE TABLE t (id TEXT PRIMARY KEY NOT NULL, body BLOB);",
}];

pub(crate) fn schema_v1() -> Schema {
    Schema {
        version: 1,
        min_reader_version: 1,
        migrations: T_V1,
    }
}

pub(crate) fn test_times() -> StoreTimes {
    StoreTimes {
        heartbeat_ms: HB,
        lock_deadline_ms: 10_000,
        watchdog_ms: 10_000,
        close_grace_ms: 10_000,
    }
}

/// One scripted answer to a lock request.
pub(crate) enum LockStep {
    /// Use the lock table.
    Table,
    Held,
    Unsupported(String),
    NotLinux,
    /// Wait at the gate, then use the lock table.
    Block(Arc<Gate>),
}

/// Locks held on one kernel: hosts that share a table see each other's locks.
#[derive(Default)]
pub(crate) struct LockTable {
    held: Mutex<HashSet<PathBuf>>,
}

impl LockTable {
    pub(crate) fn is_held(&self, path: &Path) -> bool {
        self.held.lock().contains(path)
    }

    fn try_lock(self: &Arc<Self>, path: &Path, writes: &Arc<AtomicU64>) -> LockTry {
        if !self.held.lock().insert(path.to_path_buf()) {
            return LockTry::Held;
        }
        LockTry::Locked(Box::new(TestLock {
            table: Arc::clone(self),
            path: path.to_path_buf(),
            writes: Arc::clone(writes),
        }))
    }
}

struct TestLock {
    table: Arc<LockTable>,
    path: PathBuf,
    writes: Arc<AtomicU64>,
}

impl LockHandle for TestLock {
    fn write_record(&mut self, record: &[u8]) -> io::Result<()> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        std::fs::write(&self.path, record)
    }
}

impl Drop for TestLock {
    fn drop(&mut self) {
        self.table.held.lock().remove(&self.path);
    }
}

/// A gate a file call or a lock request waits at until the test opens it.
#[derive(Default)]
pub(crate) struct Gate {
    state: Mutex<(bool, usize)>,
    cv: Condvar,
}

impl Gate {
    pub(crate) fn new() -> Arc<Gate> {
        Arc::new(Gate::default())
    }

    pub(crate) fn pass(&self) {
        let mut state = self.state.lock();
        state.1 += 1;
        self.cv.notify_all();
        while !state.0 {
            self.cv.wait(&mut state);
        }
        state.1 -= 1;
    }

    pub(crate) fn open(&self) {
        self.state.lock().0 = true;
        self.cv.notify_all();
    }

    /// Blocks until `n` calls wait at the gate.
    pub(crate) fn wait_blocked(&self, n: usize) {
        let end = Instant::now() + LIMIT;
        let mut state = self.state.lock();
        while state.1 < n {
            if self.cv.wait_until(&mut state, end).timed_out() {
                panic!("nothing reached the gate within 10 s");
            }
        }
    }
}

/// A turnstile calls wait at while it is armed, let through one at a time by the test.
#[derive(Default)]
pub(crate) struct Turnstile {
    state: Mutex<TurnState>,
    cv: Condvar,
}

#[derive(Default)]
struct TurnState {
    armed: bool,
    arrived: u64,
    passed: u64,
}

impl Turnstile {
    pub(crate) fn new() -> Arc<Turnstile> {
        let turn = Turnstile::default();
        turn.state.lock().armed = true;
        Arc::new(turn)
    }

    fn arrive(&self) {
        let mut state = self.state.lock();
        if !state.armed {
            return;
        }
        state.arrived += 1;
        let me = state.arrived;
        self.cv.notify_all();
        while state.armed && state.passed < me {
            self.cv.wait(&mut state);
        }
    }

    /// Blocks until `n` calls in all have arrived.
    pub(crate) fn wait_arrivals(&self, n: u64) {
        let end = Instant::now() + LIMIT;
        let mut state = self.state.lock();
        while state.arrived < n {
            if self.cv.wait_until(&mut state, end).timed_out() {
                panic!("fewer than {n} calls reached the turnstile within 10 s");
            }
        }
    }

    /// Lets the next waiting call through.
    pub(crate) fn pass_one(&self) {
        self.state.lock().passed += 1;
        self.cv.notify_all();
    }

    /// Lets every call through, now and from now on.
    pub(crate) fn disarm(&self) {
        self.state.lock().armed = false;
        self.cv.notify_all();
    }
}

pub(crate) struct TestHost {
    pub(crate) boot: Arc<AtomicU64>,
    pub(crate) ticker: Arc<ManualTicker>,
    mountinfo: Mutex<Option<String>>,
    visible: Mutex<HashSet<String>>,
    identity: Mutex<Identity>,
    locks: Arc<LockTable>,
    script: Mutex<VecDeque<LockStep>>,
    writes: Arc<AtomicU64>,
    before_rename: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    before_commit: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    link_error: Mutex<Option<ErrorKind>>,
    read_delay_ms: AtomicU64,
    read_gate: Mutex<Option<Arc<Gate>>>,
    owner_turnstile: Mutex<Option<Arc<Turnstile>>>,
    /// The copy step that answers `SQLITE_FULL` once.
    full_at_step: Mutex<Option<u32>>,
}

impl TestHost {
    pub(crate) fn new(host: &str, pid: u32, mountinfo: &str) -> Arc<TestHost> {
        TestHost::with_locks(host, pid, mountinfo, Arc::default())
    }

    pub(crate) fn with_locks(host: &str, pid: u32, mountinfo: &str, locks: Arc<LockTable>) -> Arc<TestHost> {
        let boot = Arc::new(AtomicU64::new(0));
        Arc::new(TestHost {
            ticker: ManualTicker::new(HB, Arc::clone(&boot)),
            boot,
            mountinfo: Mutex::new(Some(mountinfo.to_string())),
            visible: Mutex::new(HashSet::new()),
            identity: Mutex::new(Identity {
                host: host.to_string(),
                boot_id: format!("boot-{host}"),
                pid,
                start_ticks: 4242,
            }),
            locks,
            script: Mutex::new(VecDeque::new()),
            writes: Arc::new(AtomicU64::new(0)),
            before_rename: Mutex::new(None),
            before_commit: Mutex::new(None),
            link_error: Mutex::new(None),
            read_delay_ms: AtomicU64::new(0),
            read_gate: Mutex::new(None),
            owner_turnstile: Mutex::new(None),
            full_at_step: Mutex::new(None),
        })
    }

    /// The next generation copy's step `step` answers `SQLITE_FULL` instead of copying; later copies run as usual.
    pub(crate) fn fill_disk_at_copy_step(&self, step: u32) {
        *self.full_at_step.lock() = Some(step);
    }

    pub(crate) fn locks(&self) -> Arc<LockTable> {
        Arc::clone(&self.locks)
    }

    /// Writes made through the seam: creates, overwrites, renames, links, removes and lock records.
    pub(crate) fn writes(&self) -> u64 {
        self.writes.load(Ordering::SeqCst)
    }

    pub(crate) fn push_lock(&self, step: LockStep) {
        self.script.lock().push_back(step);
    }

    /// Runs `hook` once, right before the next rename.
    pub(crate) fn on_rename(&self, hook: impl FnOnce() + Send + 'static) {
        *self.before_rename.lock() = Some(Box::new(hook));
    }

    /// Stops the next write between its last lease check and its commit: the first channel hears it arrive, the
    /// second lets it go on. The stop counts on the boot clock, as a stopped process's pause does.
    pub(crate) fn pause_next_commit(&self) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (inside_tx, inside_rx) = mpsc::channel();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let boot = Arc::clone(&self.boot);
        *self.before_commit.lock() = Some(Box::new(move || {
            let _ = inside_tx.send(());
            let _ = go_rx.recv();
            boot.fetch_add(60_000, Ordering::SeqCst);
        }));
        (inside_rx, go_tx)
    }

    pub(crate) fn fail_link(&self, kind: ErrorKind) {
        *self.link_error.lock() = Some(kind);
    }

    /// Every read moves the boot clock on by `ms` first, as a slow read would.
    pub(crate) fn delay_reads(&self, ms: u64) {
        self.read_delay_ms.store(ms, Ordering::SeqCst);
    }

    /// Every read waits at the returned gate.
    pub(crate) fn gate_reads(&self) -> Arc<Gate> {
        let gate = Gate::new();
        *self.read_gate.lock() = Some(Arc::clone(&gate));
        gate
    }

    /// Every read of an owner file waits at the returned turnstile while it is armed.
    pub(crate) fn turnstile_owner_reads(&self) -> Arc<Turnstile> {
        let turn = Turnstile::new();
        *self.owner_turnstile.lock() = Some(Arc::clone(&turn));
        turn
    }

    pub(crate) fn options(self: &Arc<Self>) -> OpenOptions {
        OpenOptions {
            host: Arc::clone(self) as Arc<dyn StoreHost>,
            ticker: Some(Arc::clone(&self.ticker) as Arc<dyn Ticker>),
            times: test_times(),
            readers: 2,
            instance: None,
            copy_step_pages: 256,
            reader_init: None,
        }
    }

    pub(crate) fn open(self: &Arc<Self>, dir: &Path) -> Store {
        Store::open_with(dir.join("library.db"), schema_v1(), self.options()).expect("the store starts")
    }

    fn wrote(&self) {
        self.writes.fetch_add(1, Ordering::SeqCst);
    }
}

impl StoreHost for TestHost {
    fn mountinfo(&self) -> io::Result<String> {
        self.mountinfo
            .lock()
            .clone()
            .ok_or_else(|| io::Error::new(ErrorKind::NotFound, "no mount table"))
    }

    fn canonical(&self, _path: &Path) -> io::Result<PathBuf> {
        Ok(PathBuf::from("/config"))
    }

    fn visible(&self, path: &str) -> bool {
        self.visible.lock().contains(path)
    }

    fn try_lock(&self, path: &Path) -> LockTry {
        let step = self.script.lock().pop_front().unwrap_or(LockStep::Table);
        match step {
            LockStep::Table => self.locks.try_lock(path, &self.writes),
            LockStep::Held => LockTry::Held,
            LockStep::Unsupported(why) => LockTry::Unsupported(why),
            LockStep::NotLinux => LockTry::NotLinux,
            LockStep::Block(gate) => {
                gate.pass();
                self.locks.try_lock(path, &self.writes)
            }
        }
    }

    fn identity(&self) -> Identity {
        self.identity.lock().clone()
    }

    fn boot_ms(&self) -> u64 {
        self.boot.load(Ordering::SeqCst)
    }

    fn create_new(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        self.wrote();
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?;
        file.write_all(bytes)
    }

    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        let delay = self.read_delay_ms.load(Ordering::SeqCst);
        if delay > 0 {
            self.boot.fetch_add(delay, Ordering::SeqCst);
        }
        let gate = self.read_gate.lock().clone();
        if let Some(gate) = gate {
            gate.pass();
        }
        if path.extension().is_some_and(|ext| ext == "owner") {
            let turn = self.owner_turnstile.lock().clone();
            if let Some(turn) = turn {
                turn.arrive();
            }
        }
        std::fs::read(path)
    }

    fn overwrite(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        self.wrote();
        let mut file = std::fs::OpenOptions::new().write(true).open(path)?;
        file.write_all(bytes)
    }

    fn exists(&self, path: &Path) -> io::Result<bool> {
        path.try_exists()
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        let hook = self.before_rename.lock().take();
        if let Some(hook) = hook {
            hook();
        }
        self.wrote();
        std::fs::rename(from, to)
    }

    fn link(&self, from: &Path, to: &Path) -> io::Result<()> {
        let failure = *self.link_error.lock();
        if let Some(kind) = failure {
            return Err(io::Error::new(kind, "injected link failure"));
        }
        self.wrote();
        std::fs::hard_link(from, to)
    }

    fn remove(&self, path: &Path) -> io::Result<()> {
        self.wrote();
        std::fs::remove_file(path)
    }

    fn list(&self, dir: &Path) -> io::Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in std::fs::read_dir(dir)? {
            if let Ok(name) = entry?.file_name().into_string() {
                names.push(name);
            }
        }
        Ok(names)
    }

    fn size(&self, path: &Path) -> io::Result<u64> {
        Ok(std::fs::metadata(path)?.len())
    }

    fn stamp(&self, path: &Path) -> io::Result<Option<FileStamp>> {
        stamp_of(path)
    }

    fn head(&self, path: &Path, len: usize) -> io::Result<Vec<u8>> {
        head_of(path, len)
    }

    fn sync_dir(&self, _dir: &Path) -> io::Result<()> {
        Ok(())
    }

    fn copy_step_fault(&self, step: u32) -> Option<rusqlite::Error> {
        let mut full_at = self.full_at_step.lock();
        if *full_at != Some(step) {
            return None;
        }
        *full_at = None;
        Some(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL),
            Some("database or disk is full".to_string()),
        ))
    }

    fn before_commit(&self) {
        let hook = self.before_commit.lock().take();
        if let Some(hook) = hook {
            hook();
        }
    }
}

pub(crate) fn rt() -> Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("a runtime")
}

/// Runs `fut` to its end, failing the case after 10 s.
pub(crate) fn block<F: Future>(rt: &Runtime, fut: F) -> F::Output {
    rt.block_on(async {
        tokio::time::timeout(LIMIT, fut)
            .await
            .expect("the store did not answer within 10 s")
    })
}

pub(crate) fn wait_state(rt: &Runtime, store: &Store, pred: impl FnMut(&StoreState) -> bool) -> StoreState {
    block(rt, store.wait_state(pred))
}

/// Waits for a condition the code under test makes true, failing the case after 10 s.
pub(crate) fn until(what: &str, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + LIMIT;
    while !done() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

pub(crate) fn record(host: &str, pid: u32, instance: &str, beat: u64) -> String {
    Holder {
        host: host.to_string(),
        boot_id: format!("boot-{host}"),
        instance: instance.to_string(),
        pid,
        start_ticks: 1,
        beat,
    }
    .record()
}

pub(crate) fn owner_path(dir: &Path) -> PathBuf {
    dir.join("library.db.owner")
}

pub(crate) fn lock_path(dir: &Path) -> PathBuf {
    dir.join("library.db.lock")
}

pub(crate) fn owner_now(dir: &Path) -> Option<Holder> {
    std::fs::read_to_string(owner_path(dir))
        .ok()
        .and_then(|text| Holder::parse(&text))
}

/// Take-over names left in the folder.
pub(crate) fn leftovers(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .expect("the case folder lists")
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| name.starts_with("library.db.owner."))
        .collect()
}

/// Opens a store on a folder that needs an owner file and steps it through its three checks to open.
pub(crate) fn open_with_owner(rt: &Runtime, host: &Arc<TestHost>, dir: &Path) -> Store {
    let store = host.open(dir);
    for _ in 0..3 {
        host.ticker.tick();
    }
    block(rt, store.opened()).expect("the store opens");
    store
}

pub(crate) fn insert(rt: &Runtime, store: &Store, id: &str) -> Result<(), StoreError> {
    let id = id.to_string();
    block(
        rt,
        store.write(move |ctx| {
            ctx.execute("INSERT INTO t (id) VALUES (?1)", [&id])?;
            Ok(())
        }),
    )
}

pub(crate) fn count(rt: &Runtime, store: &Store) -> i64 {
    block(
        rt,
        store.read(|conn| conn.query_row("SELECT count(*) FROM t", [], |row| row.get(0))),
    )
    .expect("the rows count")
}

/// Counts `t` straight from the file, with no store.
pub(crate) fn raw_count(db: &Path) -> i64 {
    let conn = Connection::open(db).expect("the file opens");
    conn.query_row("SELECT count(*) FROM t", [], |row| row.get(0))
        .expect("the rows count")
}

pub(crate) fn held_by(state: &StoreState) -> Option<&str> {
    match state {
        StoreState::Held { holder } => Some(holder),
        _ => None,
    }
}
