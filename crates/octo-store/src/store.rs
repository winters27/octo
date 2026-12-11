//! The store's public handle, its states, its status and its errors.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "SQLite store state watch and writer-thread reply channels; never crosses a gate root"
)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::{Mutex, RwLock};
use rusqlite::ffi::ErrorCode;
use rusqlite::{Connection, Savepoint};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::class::FsClass;
use crate::conn::Schema;
use crate::generation::Names;
use crate::host::{RealHost, StoreHost};
use crate::keeper::{self, Prober};
use crate::lease::Lease;
use crate::pool::Pool;
use crate::ticker::{RealTicker, Ticker};
use crate::writer::{BatchOutcome, Job, RowError, WriteCtx, WriterCore};

/// The name the status gives SQLite's default file layer.
#[cfg(windows)]
pub(crate) const DEFAULT_VFS: &str = "win32";
#[cfg(not(windows))]
pub(crate) const DEFAULT_VFS: &str = "unix";

/// Pages a generation copy moves between two heartbeats (16 MiB at SQLite's default page size, so a 1 GB library
/// takes about 64 synced owner-file writes).
pub(crate) const COPY_STEP_PAGES: u32 = 4096;

/// How long the store waits for things, in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoreTimes {
    /// How often a server that holds the store proves it is alive.
    pub heartbeat_ms: u64,
    /// How long a lock request may take before the folder is treated as one that takes no locks.
    pub lock_deadline_ms: u64,
    /// How long one look at the folder may take, and how long a write may wait for the next heartbeat.
    pub watchdog_ms: u64,
    /// How long a close lets running SQLite work go on before it interrupts it.
    pub close_grace_ms: u64,
}

impl Default for StoreTimes {
    fn default() -> Self {
        StoreTimes {
            heartbeat_ms: 2_000,
            lock_deadline_ms: 75_000,
            watchdog_ms: 60_000,
            close_grace_ms: 1_500,
        }
    }
}

/// Where the store stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreState {
    Opening,
    /// Another server holds it; tried again every heartbeat interval.
    Held {
        holder: String,
    },
    Open,
    /// The last write failed with this SQLite code; the next write that commits clears it.
    WriteFailed {
        code: String,
    },
    /// The file is damaged; waits for a rebuild or a retry.
    Corrupt {
        detail: String,
    },
    /// The file was written by a newer Octo that this one cannot read; waits for a retry.
    TooNew {
        file_version: u32,
        min_reader_version: u32,
    },
    /// Another server took the store over; tried again every heartbeat interval.
    TakenOver {
        by: String,
    },
    /// The open failed; tried again every heartbeat interval.
    Failed {
        error: String,
    },
    Closed,
}

impl StoreState {
    /// The line for people.
    pub fn describe(&self) -> String {
        match self {
            StoreState::Opening => "library database is opening".to_string(),
            StoreState::Held { holder } => format!("library database is in use by {holder}"),
            StoreState::Open => "library database is open".to_string(),
            StoreState::WriteFailed { code } => format!("library database write failed: {code}"),
            StoreState::Corrupt { detail } => format!("library database is damaged: {detail}"),
            StoreState::TooNew {
                file_version,
                min_reader_version,
            } => format!(
                "library database is from a newer Octo (schema {file_version}, readable from schema \
                 {min_reader_version} on)"
            ),
            StoreState::TakenOver { by } => format!("store taken over by {by}"),
            StoreState::Failed { error } => format!("library database could not be opened: {error}"),
            StoreState::Closed => "library database is closed".to_string(),
        }
    }

    /// Open, or open with a failed last write: reads and writes are taken.
    pub fn is_usable(&self) -> bool {
        matches!(self, StoreState::Open | StoreState::WriteFailed { .. })
    }
}

/// How the store keeps other servers out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LockKind {
    #[default]
    NotHeld,
    Ofd,
    OfdWithOwnerFile,
    OwnerFileOnly,
    /// Not Linux: no lock and no owner file.
    Plain,
}

/// The store's status, for the dashboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreStatus {
    pub state: StoreState,
    pub lock: LockKind,
    pub mode: String,
    pub vfs: String,
    pub single_connection: bool,
    pub owner_file: bool,
    pub holder: Option<String>,
    pub fs_type: String,
    pub fs_class: Option<FsClass>,
    pub schema_version: u32,
    /// When the current session upgraded an existing database (`stored > 0`), the prior schema version.
    pub migrated_from: Option<u32>,
    /// The generation of the open file; 0 is the name the store was opened with.
    pub generation: u64,
    pub file_bytes: u64,
    pub last_error: Option<String>,
    pub note: Option<String>,
    pub lease_waits: u64,
}

/// How one write commits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WriteOptions {
    /// Commit with `synchronous=FULL`.
    pub durable: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("{0}")]
    NotOpen(String),
    #[error("library database is closed")]
    Closed,
    #[error("library database is closing; the work was not done")]
    Cancelled,
    #[error("store taken over by another server; the work was not done")]
    Fenced,
    /// The commit returned, but the lease was lost around it: the write may or may not be in the live library.
    /// Callers treat it like `Fenced`.
    #[error("store taken over by another server around this write; it may or may not be in the library")]
    LeaseLost,
    #[error("library database write failed: {code}")]
    WriteFailed { code: String },
    #[error(transparent)]
    Sql(#[from] rusqlite::Error),
    #[error("library database schema: {0}")]
    Schema(String),
    #[error("library database path: {0}")]
    Path(String),
    #[error("{0}")]
    Refused(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// The seams and settings of one open.
pub struct OpenOptions {
    pub host: Arc<dyn StoreHost>,
    /// None: a real ticker at `times.heartbeat_ms`.
    pub ticker: Option<Arc<dyn Ticker>>,
    pub times: StoreTimes,
    pub readers: usize,
    /// None: a random instance id.
    pub instance: Option<String>,
    /// Pages a generation copy moves between two heartbeats.
    pub copy_step_pages: u32,
    /// Run on every reader connection when it opens, and on the writer when reads run on it
    /// (a folder that allows one connection). None: nothing runs.
    pub reader_init: Option<fn(&Connection) -> rusqlite::Result<()>>,
}

impl Default for OpenOptions {
    fn default() -> Self {
        OpenOptions {
            host: Arc::new(RealHost::new()),
            ticker: None,
            times: StoreTimes::default(),
            readers: std::thread::available_parallelism()
                .map(|n| n.get().min(4))
                .unwrap_or(2),
            instance: None,
            copy_step_pages: COPY_STEP_PAGES,
            reader_init: None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct StatusFields {
    pub(crate) lock: LockKind,
    pub(crate) mode: String,
    pub(crate) vfs: String,
    pub(crate) single_connection: bool,
    pub(crate) owner_file: bool,
    pub(crate) holder: Option<String>,
    pub(crate) fs_type: String,
    pub(crate) fs_class: Option<FsClass>,
    pub(crate) schema_version: u32,
    pub(crate) migrated_from: Option<u32>,
    pub(crate) generation: u64,
    pub(crate) file_bytes: u64,
    pub(crate) last_error: Option<String>,
    pub(crate) note: Option<String>,
}

#[derive(Default)]
pub(crate) struct Flags {
    pub(crate) closing: bool,
    pub(crate) retry: bool,
    pub(crate) rebuild: Option<oneshot::Sender<Result<(), StoreError>>>,
    pub(crate) corrupt: Option<String>,
}

#[derive(Clone)]
pub(crate) struct SessionHandle {
    pub(crate) writer: mpsc::Sender<Job>,
    pub(crate) pool: Option<Arc<Pool>>,
}

/// What the handle, the keeper and the writer share.
pub(crate) struct Shared {
    /// The path the store was opened with: generation 0.
    pub(crate) db: PathBuf,
    pub(crate) names: Names,
    /// The file of the generation open now, or last.
    pub(crate) live: RwLock<PathBuf>,
    pub(crate) copy_step_pages: u32,
    pub(crate) folder: PathBuf,
    pub(crate) lock_path: PathBuf,
    pub(crate) owner_path: PathBuf,
    pub(crate) owner_name: String,
    pub(crate) host: Arc<dyn StoreHost>,
    pub(crate) ticker: Arc<dyn Ticker>,
    pub(crate) times: StoreTimes,
    pub(crate) readers: usize,
    pub(crate) reader_init: Option<fn(&Connection) -> rusqlite::Result<()>>,
    pub(crate) schema: Schema,
    pub(crate) instance: String,
    pub(crate) state: watch::Sender<StoreState>,
    pub(crate) status: Mutex<StatusFields>,
    pub(crate) flags: Mutex<Flags>,
    pub(crate) lease: Lease,
    pub(crate) cancel: CancellationToken,
    pub(crate) session: RwLock<Option<SessionHandle>>,
    /// Ends the keeper's current bounded wait at once, for the close.
    pub(crate) abort_wait: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Writes committed so far.
    pub(crate) writes: AtomicU64,
    /// The write count the write-ahead log was last folded into the file at.
    pub(crate) folded: AtomicU64,
    /// When the last write committed, on the host's boot clock.
    pub(crate) last_write_ms: AtomicU64,
}

impl Shared {
    /// The file of `generation`.
    pub(crate) fn generation_path(&self, generation: u64) -> PathBuf {
        if generation == 0 {
            self.db.clone()
        } else {
            self.folder.join(self.names.file(generation))
        }
    }

    pub(crate) fn state_now(&self) -> StoreState {
        self.state.borrow().clone()
    }

    pub(crate) fn set_state(&self, next: StoreState) {
        self.state.send_if_modified(|state| {
            if *state == next {
                false
            } else {
                *state = next;
                true
            }
        });
    }

    pub(crate) fn closing(&self) -> bool {
        self.flags.lock().closing
    }

    pub(crate) fn begin_close(&self) {
        self.flags.lock().closing = true;
        self.cancel.cancel();
        self.lease.end();
        let abort = self.abort_wait.lock().take();
        if let Some(abort) = abort {
            abort();
        }
        self.ticker.wake();
    }

    /// A write committed: a failed state clears.
    pub(crate) fn write_ok(&self) {
        self.last_write_ms.store(self.host.boot_ms(), Ordering::SeqCst);
        self.writes.fetch_add(1, Ordering::SeqCst);
        self.state.send_if_modified(|state| {
            if matches!(state, StoreState::WriteFailed { .. }) {
                *state = StoreState::Open;
                true
            } else {
                false
            }
        });
    }

    /// The error a failed write answers, setting the state an SQLite failure calls for.
    pub(crate) fn write_error(&self, err: StoreError, ending: bool) -> StoreError {
        let StoreError::Sql(sql) = &err else {
            return err;
        };
        let Some(code) = sql.sqlite_error_code() else {
            return err;
        };
        if code == ErrorCode::ConstraintViolation {
            return err;
        }
        if ending && code == ErrorCode::OperationInterrupted {
            return StoreError::Cancelled;
        }
        let name = code_name(sql);
        let line = format!("library database write failed: {name}");
        warn!("{line} ({sql})");
        self.status.lock().last_error = Some(line);
        if matches!(code, ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase) {
            self.report_corrupt(sql.to_string());
        } else if !ending {
            let failed = StoreState::WriteFailed { code: name.clone() };
            self.state.send_if_modified(|state| {
                if state.is_usable() && *state != failed {
                    *state = failed;
                    true
                } else {
                    false
                }
            });
        }
        StoreError::WriteFailed { code: name }
    }

    pub(crate) fn read_error(&self, err: rusqlite::Error, ending: bool) -> StoreError {
        match err.sqlite_error_code() {
            Some(ErrorCode::OperationInterrupted) if ending => StoreError::Cancelled,
            Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase) => {
                self.report_corrupt(err.to_string());
                StoreError::Sql(err)
            }
            _ => StoreError::Sql(err),
        }
    }

    /// Ends the session into the damaged state.
    pub(crate) fn report_corrupt(&self, detail: String) {
        {
            let mut flags = self.flags.lock();
            if flags.corrupt.is_none() {
                flags.corrupt = Some(detail);
            }
        }
        self.ticker.wake();
    }
}

/// The name of an SQLite failure's code, for "write failed" lines.
pub(crate) fn code_name(err: &rusqlite::Error) -> String {
    let Some(e) = err.sqlite_error() else {
        return err.to_string();
    };
    let name = match e.code {
        ErrorCode::DiskFull => "SQLITE_FULL",
        ErrorCode::SystemIoFailure => "SQLITE_IOERR",
        ErrorCode::OutOfMemory => "SQLITE_NOMEM",
        ErrorCode::DatabaseBusy => "SQLITE_BUSY",
        ErrorCode::DatabaseLocked => "SQLITE_LOCKED",
        ErrorCode::DatabaseCorrupt => "SQLITE_CORRUPT",
        ErrorCode::NotADatabase => "SQLITE_NOTADB",
        ErrorCode::ReadOnly => "SQLITE_READONLY",
        ErrorCode::CannotOpen => "SQLITE_CANTOPEN",
        ErrorCode::OperationInterrupted => "SQLITE_INTERRUPT",
        ErrorCode::FileLockingProtocolFailed => "SQLITE_PROTOCOL",
        ErrorCode::PermissionDenied => "SQLITE_PERM",
        ErrorCode::TooBig => "SQLITE_TOOBIG",
        _ => return format!("SQLite error {}", e.extended_code),
    };
    name.to_string()
}

/// Octo's library database. Clones share one store.
#[derive(Clone)]
pub struct Store {
    inner: Arc<Inner>,
}

struct Inner {
    shared: Arc<Shared>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.shared.begin_close();
    }
}

impl Store {
    /// Opens the library database at `path` with the real machine and default times. Returns at once.
    pub fn open(path: impl AsRef<Path>, schema: Schema) -> Result<Store, StoreError> {
        Store::open_with(path, schema, OpenOptions::default())
    }

    pub fn open_with(
        path: impl AsRef<Path>,
        schema: Schema,
        options: OpenOptions,
    ) -> Result<Store, StoreError> {
        schema.validate()?;
        let db = path.as_ref().to_path_buf();
        let db_name = db
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .ok_or_else(|| StoreError::Path(format!("{} names no file", db.display())))?;
        let names = Names::new(&db_name);
        if names.gen_file() == db_name {
            return Err(StoreError::Path(format!(
                "{} is the name the store keeps its generation record under",
                db.display()
            )));
        }
        let folder = match db.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
            _ => PathBuf::from("."),
        };
        let times = options.times;
        let ticker = options
            .ticker
            .unwrap_or_else(|| Arc::new(RealTicker::new(times.heartbeat_ms)));
        let instance = options
            .instance
            .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
        let (state, _) = watch::channel(StoreState::Opening);
        let shared = Arc::new(Shared {
            lock_path: folder.join(format!("{db_name}.lock")),
            owner_path: folder.join(format!("{db_name}.owner")),
            owner_name: format!("{db_name}.owner"),
            live: RwLock::new(db.clone()),
            db,
            names,
            copy_step_pages: options.copy_step_pages.max(1),
            folder,
            host: options.host,
            ticker,
            times,
            readers: options.readers.max(1),
            reader_init: options.reader_init,
            schema,
            instance,
            state,
            status: Mutex::new(StatusFields::default()),
            flags: Mutex::new(Flags::default()),
            lease: Lease::new(),
            cancel: CancellationToken::new(),
            session: RwLock::new(None),
            abort_wait: Mutex::new(None),
            writes: AtomicU64::new(0),
            folded: AtomicU64::new(0),
            last_write_ms: AtomicU64::new(0),
        });
        let prober = Prober::start(Arc::clone(&shared.host))?;
        let keeper_shared = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("octo-store-keeper".to_string())
            .spawn(move || keeper::run(keeper_shared, prober))?;
        Ok(Store {
            inner: Arc::new(Inner { shared }),
        })
    }

    fn shared(&self) -> &Arc<Shared> {
        &self.inner.shared
    }

    /// The file of the live generation: the opened path until a copy made a new generation.
    pub fn path(&self) -> PathBuf {
        self.shared().live.read().clone()
    }

    pub fn instance(&self) -> &str {
        &self.shared().instance
    }

    pub fn state(&self) -> watch::Receiver<StoreState> {
        self.shared().state.subscribe()
    }

    /// Waits until `pred` holds for the state, and answers that state.
    pub async fn wait_state(&self, mut pred: impl FnMut(&StoreState) -> bool) -> StoreState {
        let mut receiver = self.shared().state.subscribe();
        let seen = receiver
            .wait_for(|state| pred(state))
            .await
            .map(|state| state.clone());
        seen.unwrap_or_else(|_| self.shared().state_now())
    }

    /// Waits until the store is open (Ok), or stopped in a state that needs a person or closed (Err).
    pub async fn opened(&self) -> Result<(), StoreError> {
        let state = self
            .wait_state(|state| {
                state.is_usable()
                    || matches!(
                        state,
                        StoreState::Corrupt { .. } | StoreState::TooNew { .. } | StoreState::Closed
                    )
            })
            .await;
        match state {
            state if state.is_usable() => Ok(()),
            StoreState::Closed => Err(StoreError::Closed),
            other => Err(StoreError::NotOpen(other.describe())),
        }
    }

    pub fn status(&self) -> StoreStatus {
        let shared = self.shared();
        let fields = shared.status.lock().clone();
        StoreStatus {
            state: shared.state_now(),
            lock: fields.lock,
            mode: fields.mode,
            vfs: fields.vfs,
            single_connection: fields.single_connection,
            owner_file: fields.owner_file,
            holder: fields.holder,
            fs_type: fields.fs_type,
            fs_class: fields.fs_class,
            schema_version: fields.schema_version,
            migrated_from: fields.migrated_from,
            generation: fields.generation,
            file_bytes: fields.file_bytes,
            last_error: fields.last_error,
            note: fields.note,
            lease_waits: shared.lease.waits(),
        }
    }

    pub fn cancel_token(&self) -> CancellationToken {
        self.shared().cancel.clone()
    }

    /// A held, failed, damaged or too-new store tries again at once.
    pub fn retry_now(&self) {
        self.shared().flags.lock().retry = true;
        self.shared().ticker.wake();
    }

    /// Moves a damaged file aside and opens a fresh one.
    pub async fn rebuild(&self) -> Result<(), StoreError> {
        let state = self.shared().state_now();
        if !matches!(state, StoreState::Corrupt { .. }) {
            return Err(StoreError::Refused(format!(
                "only a damaged library database is rebuilt; this one: {}",
                state.describe()
            )));
        }
        let (reply, answer) = oneshot::channel();
        self.shared().flags.lock().rebuild = Some(reply);
        self.shared().ticker.wake();
        answer.await.map_err(|_| StoreError::Closed)?
    }

    /// Closes the store; every clone sees it closed.
    pub async fn close(&self) {
        self.shared().begin_close();
        let _ = self.wait_state(|state| *state == StoreState::Closed).await;
    }

    /// Records a write failure detected before opening a SQLite transaction, moving the store
    /// into `StoreState::WriteFailed` and returning the matching `StoreError::WriteFailed`.
    pub fn write_failed(&self, code: impl Into<String>, detail: impl Into<String>) -> StoreError {
        let code = code.into();
        let detail = detail.into();
        let shared = self.shared();
        shared.status.lock().last_error = Some(detail.clone());
        shared.set_state(StoreState::WriteFailed { code: code.clone() });
        warn!("library database write failed ({code}): {detail}");
        StoreError::WriteFailed { code }
    }

    fn session(&self) -> Result<SessionHandle, StoreError> {
        let shared = self.shared();
        if shared.cancel.is_cancelled() {
            return Err(StoreError::Closed);
        }
        let state = shared.state_now();
        if state == StoreState::Closed {
            return Err(StoreError::Closed);
        }
        let session = shared.session.read().clone();
        match session {
            Some(session) if state.is_usable() => Ok(session),
            _ => Err(StoreError::NotOpen(state.describe())),
        }
    }

    async fn run_on_writer<T, J>(&self, job: J) -> Result<T, StoreError>
    where
        T: Send + 'static,
        J: FnOnce(&mut WriterCore) -> Result<T, StoreError> + Send + 'static,
    {
        let writer = self.session()?.writer;
        let (reply, answer) = oneshot::channel();
        let boxed: Job = Box::new(move |core: &mut WriterCore| {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job(core)));
            let _ = reply.send(result);
        });
        let sent = writer.send(boxed).await;
        drop(writer);
        if sent.is_err() {
            return Err(StoreError::Closed);
        }
        match answer.await {
            Ok(Ok(result)) => result,
            Ok(Err(panic)) => std::panic::resume_unwind(panic),
            Err(_) => Err(StoreError::Closed),
        }
    }

    pub async fn write<T, F>(&self, f: F) -> Result<T, StoreError>
    where
        T: Send + 'static,
        F: FnOnce(&mut WriteCtx<'_>) -> Result<T, StoreError> + Send + 'static,
    {
        self.write_with(WriteOptions::default(), f).await
    }

    pub async fn write_with<T, F>(&self, options: WriteOptions, f: F) -> Result<T, StoreError>
    where
        T: Send + 'static,
        F: FnOnce(&mut WriteCtx<'_>) -> Result<T, StoreError> + Send + 'static,
    {
        self.run_on_writer(move |core| core.transact(options.durable, f))
            .await
    }

    pub async fn write_rows<R, F>(&self, rows: Vec<R>, each: F) -> Result<BatchOutcome, StoreError>
    where
        R: Send + 'static,
        F: FnMut(&Savepoint<'_>, &R) -> Result<(), RowError> + Send + 'static,
    {
        self.run_on_writer(move |core| core.rows(rows, each)).await
    }

    pub async fn read<T, F>(&self, f: F) -> Result<T, StoreError>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
    {
        let session = self.session()?;
        let Some(pool) = session.pool else {
            drop(session.writer);
            return self.run_on_writer(move |core| core.read(f)).await;
        };
        drop(session.writer);
        let shared = Arc::clone(self.shared());
        let task = tokio::task::spawn_blocking(move || {
            let lent = pool.take()?;
            let result = f(lent.conn());
            drop(lent);
            result.map_err(|e| shared.read_error(e, pool.is_shut()))
        });
        match task.await {
            Ok(result) => result,
            Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
            Err(_) => Err(StoreError::Closed),
        }
    }

    pub async fn snapshot(&self, dest: impl AsRef<Path>) -> Result<u64, StoreError> {
        let dest = dest.as_ref().to_path_buf();
        self.run_on_writer(move |core| core.snapshot(&dest)).await
    }

    /// Jobs waiting on the writer, for tests that need one queued.
    #[cfg(test)]
    pub(crate) fn queued_writes(&self) -> usize {
        match self.shared().session.read().as_ref() {
            Some(session) => session.writer.max_capacity() - session.writer.capacity(),
            None => 0,
        }
    }
}
