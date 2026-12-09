//! Octo's own writes into its library: a placed file, a move, a replacement, a tag write, a trash
//! and a restore, each committed before the call answers. Every filesystem call runs on the root's
//! ingest slot before the write; the write itself never touches the filesystem. A path that is not
//! there writes nothing, and a call that cannot tell writes nothing.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io;
use std::sync::Arc;

use octo_library::LibPath;
use octo_library::ids::IdSource;
use octo_library::read::{ErrorClass, ReadError};
use octo_store::{Store, StoreError, WriteOptions};
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension};

use super::clock::Clock;
use super::error::{LibraryError, NOT_MOUNTED_LINE};
use super::id_authority::{self, IdKind};
use super::id_moves::{self, Origin, Unit};
use super::kinds::{IdOrigin, MissingKind, MoveKind, SongRef, Taint};
use super::meta::{self, WitnessSet};
use super::pending_move::{self, BeginRefused, Intent, RowNow, RowPlan, Settled};
use super::rows::{self, NewSong, TaintWrite};
use super::scanner::{ReadFailure, ReadFile, ReaderSet, read_one};
use super::seam::RootSeam;
use super::seam_types::{FsKind, FsStat, SeamError, SlotClass};
use super::skips;
use super::state::{Breaker, LibraryStateCell, Mounted};
use super::walk::{self, FolderSeen, SidecarSeen, TopImage};

/// How many times a call looks again when its file or row changed under it.
pub const ATTEMPTS: usize = 3;

/// The refusal a write closure answers when it carries a library error out of the store.
const LIBRARY_REFUSED: &str = "the library refused the write";

#[derive(Debug, thiserror::Error)]
pub enum IngestError {
    /// The root is unproven, its breaker is open, or a call on it did not answer in time. The
    /// caller awaits the placement gate and calls again.
    #[error("{}", NOT_MOUNTED_LINE)]
    NotMounted,
    /// Nothing is at the path; nothing was changed.
    #[error("no file at {path}")]
    Gone { path: String },
    /// The file is empty; its writer has not finished.
    #[error("{path} is empty")]
    Empty { path: String },
    /// The file kept changing while it was read.
    #[error("{path} kept changing while it was read")]
    Unstable { path: String },
    /// The file could not be read; nothing was changed.
    #[error("{path} could not be read: {error}")]
    Unreadable { path: String, error: ReadError },
    #[error("{path} is not a file")]
    NotAFile { path: String },
    /// A pass would not index this path.
    #[error("{path} is not a path the library indexes")]
    NotIndexed { path: String },
    #[error("no song is at {path}")]
    NoRow { path: String },
    #[error("{path} is still there")]
    StillThere { path: String },
    #[error("the move was not recorded: {}", .0.line())]
    Refused(BeginRefused),
    #[error("{id} is not a missing song")]
    NotMissing { id: String },
    #[error(transparent)]
    Library(#[from] LibraryError),
    #[error(transparent)]
    Store(StoreError),
    #[error("the music folder answered: {0}")]
    Io(io::Error),
}

pub struct IngestParts {
    pub lib: i64,
    pub store: Store,
    pub seam: Arc<RootSeam>,
    pub readers: Arc<ReaderSet>,
    pub state: LibraryStateCell,
    pub clock: Arc<dyn Clock>,
    /// Ids held outside the store (`ExternalIdRegistry`).
    pub reserved: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    pub ids: Box<dyn IdSource>,
}

struct Inner {
    lib: i64,
    store: Store,
    seam: Arc<RootSeam>,
    readers: Mutex<Arc<ReaderSet>>,
    state: LibraryStateCell,
    clock: Arc<dyn Clock>,
    reserved: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    ids: Arc<Mutex<Box<dyn IdSource>>>,
    /// Intents whose caller has not settled them yet.
    live: Arc<Mutex<HashSet<i64>>>,
    /// Called after every committed write.
    after_commit: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// The reader set another running library uses, for a settle that refreshes that library's
    /// albums.
    readers_of: Mutex<Option<ReadersOf>>,
}

/// Answers the reader set library `lib` runs with, or `None` when it is not running.
pub type ReadersOf = Arc<dyn Fn(i64) -> Option<Arc<ReaderSet>> + Send + Sync>;

#[derive(Clone)]
pub struct Ingest {
    inner: Arc<Inner>,
}

/// A recorded intent its caller has yet to settle. Dropped unsettled, it is left for
/// [`Ingest::finish_pending`].
pub struct Pending {
    intent: Intent,
    live: Arc<Mutex<HashSet<i64>>>,
}

impl Pending {
    pub fn intent(&self) -> &Intent {
        &self.intent
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.live.lock().remove(&self.intent.pk);
    }
}

/// What a write found when it looked at the row again.
pub(crate) enum Applied {
    Done(SongRef),
    /// The row changed since the call's look; read again.
    Retry,
}

/// What a stat on the ingest slot found.
enum Probe {
    File(FsStat),
    /// A folder or another kind of entry.
    Other,
    Absent,
    /// An answer that says nothing about the path.
    CannotTell(io::Error),
}

fn shown(path: &LibPath) -> String {
    path.display().into_owned()
}

fn not_mounted_or_io(error: SeamError) -> IngestError {
    match error {
        SeamError::Wait | SeamError::TimedOut { .. } => IngestError::NotMounted,
        SeamError::Io(error) => IngestError::Io(error),
        other => IngestError::Io(io::Error::other(other.to_string())),
    }
}

fn is_absent(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

impl Ingest {
    pub fn new(parts: IngestParts) -> Ingest {
        Ingest {
            inner: Arc::new(Inner {
                lib: parts.lib,
                store: parts.store,
                seam: parts.seam,
                readers: Mutex::new(parts.readers),
                state: parts.state,
                clock: parts.clock,
                reserved: parts.reserved,
                ids: Arc::new(Mutex::new(parts.ids)),
                live: Arc::new(Mutex::new(HashSet::new())),
                after_commit: Mutex::new(None),
                readers_of: Mutex::new(None),
            }),
        }
    }

    /// `hook` runs after every write this door commits (the carry worker's wake).
    pub fn set_after_commit(&self, hook: Arc<dyn Fn() + Send + Sync>) {
        *self.inner.after_commit.lock() = Some(hook);
    }

    /// How a known replacement's settle finds each source library's reader set, so each
    /// library's albums are refreshed under that library's own rules.
    pub fn set_readers_of(&self, readers_of: ReadersOf) {
        *self.inner.readers_of.lock() = Some(readers_of);
    }

    /// The reader set this door reads and refreshes with now.
    pub fn current_readers(&self) -> Arc<ReaderSet> {
        self.readers()
    }

    /// The library this door writes.
    pub fn lib(&self) -> i64 {
        self.inner.lib
    }

    /// Calls after this read with `readers` (the library's settings, rules or version changed).
    pub fn set_readers(&self, readers: Arc<ReaderSet>) {
        *self.inner.readers.lock() = readers;
    }

    /// Whether both handles are the same ingest.
    pub fn ptr_eq(&self, other: &Ingest) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    fn readers(&self) -> Arc<ReaderSet> {
        Arc::clone(&self.inner.readers.lock())
    }

    /// Refused while the root is unproven or its breaker is open; `unknown` reads normally.
    fn gate(&self) -> Result<(), IngestError> {
        let state = self.inner.state.get();
        if matches!(state.breaker, Breaker::Open { .. }) || state.mounted == Mounted::Unproven {
            return Err(IngestError::NotMounted);
        }
        Ok(())
    }

    async fn probe(&self, path: &LibPath) -> Result<Probe, IngestError> {
        match self.inner.seam.stat(SlotClass::Ingest, path).await {
            Ok(stat) if stat.kind == FsKind::File => Ok(Probe::File(stat)),
            Ok(_) => Ok(Probe::Other),
            Err(SeamError::Io(error)) if is_absent(&error) => Ok(Probe::Absent),
            Err(SeamError::Wait | SeamError::TimedOut { .. }) => Err(IngestError::NotMounted),
            Err(SeamError::Io(error)) => Ok(Probe::CannotTell(error)),
            Err(other) => Ok(Probe::CannotTell(io::Error::other(other.to_string()))),
        }
    }

    async fn check_indexed(&self, path: &LibPath) -> Result<(), IngestError> {
        let readers = self.readers();
        match skips::is_indexed(&self.inner.seam, &readers.skips, SlotClass::Ingest, path).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(IngestError::NotIndexed { path: shown(path) }),
            Err(error) => Err(not_mounted_or_io(error)),
        }
    }

    /// Stats and reads the file at `path` on the ingest slot, again while it changes under the read,
    /// with the reader set the caller took at its start, so the read and the album refresh after
    /// it use the same rules.
    async fn read_file(&self, readers: &Arc<ReaderSet>, path: &LibPath) -> Result<ReadFile, IngestError> {
        for _ in 0..ATTEMPTS {
            let stat = match self.probe(path).await? {
                Probe::File(stat) => stat,
                Probe::Other => return Err(IngestError::NotAFile { path: shown(path) }),
                Probe::Absent => return Err(IngestError::Gone { path: shown(path) }),
                Probe::CannotTell(error) => return Err(IngestError::Io(error)),
            };
            let read = read_one(
                &self.inner.seam,
                readers,
                SlotClass::Ingest,
                self.inner.lib,
                path,
                stat,
            )
            .await;
            match read {
                Ok(file) => return Ok(file),
                Err(ReadFailure::Unstable) => continue,
                Err(ReadFailure::Empty) => return Err(IngestError::Empty { path: shown(path) }),
                Err(ReadFailure::Seam(SeamError::Io(error))) if is_absent(&error) => {
                    return Err(IngestError::Gone { path: shown(path) });
                }
                Err(ReadFailure::Seam(error)) => return Err(not_mounted_or_io(error)),
                Err(ReadFailure::Read(error)) => {
                    return Err(IngestError::Unreadable {
                        path: shown(path),
                        error,
                    });
                }
            }
        }
        Err(IngestError::Unstable { path: shown(path) })
    }

    /// A read on the store's readers; a library error inside it comes back as itself.
    async fn look<T, F>(&self, f: F) -> Result<T, IngestError>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T, LibraryError> + Send + 'static,
    {
        self.inner
            .store
            .read(move |conn| Ok(f(conn)))
            .await
            .map_err(IngestError::Store)?
            .map_err(IngestError::Library)
    }

    /// One write on the store's writer; any error rolls the whole of it back. A library error
    /// that is not SQLite's comes back as itself.
    async fn write<T, F>(&self, durable: bool, f: F) -> Result<T, IngestError>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T, LibraryError> + Send + 'static,
    {
        let refused: Arc<Mutex<Option<LibraryError>>> = Arc::new(Mutex::new(None));
        let slot = Arc::clone(&refused);
        let result = self
            .inner
            .store
            .write_with(WriteOptions { durable }, move |ctx| {
                let conn: &Connection = ctx;
                match f(conn) {
                    Ok(value) => Ok(value),
                    Err(LibraryError::Sql(error)) => Err(StoreError::Sql(error)),
                    Err(error) => {
                        *slot.lock() = Some(error);
                        Err(StoreError::Refused(LIBRARY_REFUSED.to_owned()))
                    }
                }
            })
            .await;
        match result {
            Ok(value) => {
                self.inner.state.update(|state| state.commits += 1);
                let hook = self.inner.after_commit.lock().clone();
                if let Some(hook) = hook {
                    hook();
                }
                Ok(value)
            }
            Err(error) => match refused.lock().take() {
                Some(library) => Err(IngestError::Library(library)),
                None => Err(IngestError::Store(error)),
            },
        }
    }

    async fn present_at(&self, path: &LibPath) -> Result<Option<(i64, i64)>, IngestError> {
        let lib = self.inner.lib;
        let bytes = path.as_bytes().to_vec();
        self.look(move |conn| Ok(pending_move::present_row(conn, lib, &bytes)?))
            .await
    }

    /// Reads the file Octo placed at `path` and commits its row.
    pub async fn ingest(&self, path: &LibPath) -> Result<SongRef, IngestError> {
        self.gate()?;
        self.check_indexed(path).await?;
        let readers = self.readers();
        for _ in 0..ATTEMPTS {
            let before = self.present_at(path).await?;
            let file = self.read_file(&readers, path).await?;
            let lib = self.inner.lib;
            let readers = Arc::clone(&readers);
            let reserved = Arc::clone(&self.inner.reserved);
            let ids = Arc::clone(&self.inner.ids);
            let now_ms = self.inner.clock.now_ms();
            let applied = self
                .write(true, move |conn| {
                    apply_ingest(conn, &readers, lib, &file, before, &*reserved, &ids, now_ms)
                })
                .await?;
            match applied {
                Applied::Done(song) => return Ok(song),
                Applied::Retry => continue,
            }
        }
        Err(IngestError::Library(LibraryError::Changed))
    }

    /// Records a move of the file or folder at `from` to `to`, before the caller moves it.
    pub async fn begin_move(&self, from: &LibPath, to: &LibPath) -> Result<Pending, IngestError> {
        self.begin(MoveKind::Move, from, to).await
    }

    /// Records the replacement of the file at `old` by the file Octo is about to put at `new`.
    pub async fn begin_replace(&self, old: &LibPath, new: &LibPath) -> Result<Pending, IngestError> {
        self.begin(MoveKind::Replace, old, new).await
    }

    /// Records that the file Octo is about to put at `new` in this library replaces song
    /// `old_sk`, which may be in another library; the settle keeps its id whatever the file's tags.
    pub async fn begin_replace_song(&self, old_sk: i64, new: &LibPath) -> Result<Pending, IngestError> {
        self.begin_replace_songs(&[old_sk], new).await
    }

    /// Records that the file Octo is about to put at `new` in this library replaces every song in
    /// `sources`; the oldest keeps its id and the others merge into it at the settle.
    pub async fn begin_replace_songs(&self, sources: &[i64], new: &LibPath) -> Result<Pending, IngestError> {
        let to_lib = self.inner.lib;
        let sources = sources.to_vec();
        let new = new.clone();
        let now_ms = self.inner.clock.now_ms();
        let live = Arc::clone(&self.inner.live);
        let entered: Arc<Mutex<Option<i64>>> = Arc::new(Mutex::new(None));
        let entered_here = Arc::clone(&entered);
        let begun = self
            .write(true, move |conn| {
                let begun = pending_move::begin_known(conn, to_lib, &sources, &new, now_ms)?;
                if let Ok(intent) = &begun {
                    live.lock().insert(intent.pk);
                    *entered_here.lock() = Some(intent.pk);
                }
                Ok(begun)
            })
            .await;
        match begun {
            Ok(Ok(intent)) => Ok(Pending {
                intent,
                live: Arc::clone(&self.inner.live),
            }),
            Ok(Err(refused)) => Err(IngestError::Refused(refused)),
            Err(error) => {
                if let Some(pk) = entered.lock().take() {
                    self.inner.live.lock().remove(&pk);
                }
                Err(error)
            }
        }
    }

    async fn begin(&self, kind: MoveKind, from: &LibPath, to: &LibPath) -> Result<Pending, IngestError> {
        let lib = self.inner.lib;
        let (from, to) = (from.clone(), to.clone());
        let now_ms = self.inner.clock.now_ms();
        let live = Arc::clone(&self.inner.live);
        let entered: Arc<Mutex<Option<i64>>> = Arc::new(Mutex::new(None));
        let entered_here = Arc::clone(&entered);
        let begun = self
            .write(true, move |conn| {
                let begun = pending_move::begin(conn, lib, kind, &from, &to, now_ms)?;
                if let Ok(intent) = &begun {
                    // In the live set before the commit, so no settle can find it unheld.
                    live.lock().insert(intent.pk);
                    *entered_here.lock() = Some(intent.pk);
                }
                Ok(begun)
            })
            .await;
        match begun {
            Ok(Ok(intent)) => Ok(Pending {
                intent,
                live: Arc::clone(&self.inner.live),
            }),
            Ok(Err(refused)) => Err(IngestError::Refused(refused)),
            Err(error) => {
                if let Some(pk) = entered.lock().take() {
                    self.inner.live.lock().remove(&pk);
                }
                Err(error)
            }
        }
    }

    /// After the caller's move: the intent's rows take their new paths.
    pub async fn moved(&self, pending: Pending) -> Result<Settled, IngestError> {
        self.settle(pending.intent()).await
    }

    /// After the caller's replacement: the old row takes the new file.
    pub async fn replaced_by(&self, pending: Pending) -> Result<Settled, IngestError> {
        self.settle(pending.intent()).await
    }

    /// The caller's file operation failed: settled from the disk like the others.
    pub async fn abandon(&self, pending: Pending) -> Result<Settled, IngestError> {
        self.settle(pending.intent()).await
    }

    /// Every recorded intent no call holds, settled from the disk, oldest first. Stops at the
    /// first `NotMounted`; the rest stay recorded.
    pub async fn finish_pending(&self) -> Result<Vec<Settled>, IngestError> {
        let lib = self.inner.lib;
        let intents = self.look(move |conn| pending_move::load_all(conn, lib)).await?;
        let mut settled = Vec::new();
        for intent in intents {
            if self.inner.live.lock().contains(&intent.pk) {
                continue;
            }
            settled.push(self.settle(&intent).await?);
        }
        Ok(settled)
    }

    /// The newest intent's key; 0 when there is none.
    pub async fn intent_mark(&self) -> Result<i64, IngestError> {
        let lib = self.inner.lib;
        self.look(move |conn| Ok(pending_move::max_pk(conn, lib)?)).await
    }

    /// After a proven whole pass: intents up to `mark` that no call holds go.
    pub async fn drop_unresolved(&self, mark: i64) -> Result<usize, IngestError> {
        let lib = self.inner.lib;
        let live = self.inner.live.lock().clone();
        self.write(false, move |conn| {
            pending_move::drop_unresolved(conn, lib, mark, &live)
        })
        .await
    }

    async fn settle(&self, intent: &Intent) -> Result<Settled, IngestError> {
        if intent.sources.is_some() {
            return self.settle_known(intent).await;
        }
        self.gate()?;
        let readers = self.readers();
        let mut last = Settled::default();
        for _ in 0..ATTEMPTS {
            let looked = intent.clone();
            let rows = self
                .look(move |conn| Ok(pending_move::rows_now(conn, &looked)?))
                .await?;
            let mut plans = Vec::with_capacity(intent.sks.len());
            for _ in rows.len()..intent.sks.len() {
                plans.push(RowPlan::Skip);
            }
            for row in rows {
                plans.push(self.plan_row(&readers, intent, row).await?);
            }
            let applied = intent.clone();
            let readers = Arc::clone(&readers);
            let now_ms = self.inner.clock.now_ms();
            last = self
                .write(true, move |conn| {
                    pending_move::apply(conn, &readers, &applied, &plans, now_ms)
                })
                .await?;
            if last.changed == 0 {
                return Ok(last);
            }
        }
        Ok(last)
    }

    /// A known replacement: a readable file at `to` settles every source forward in one write;
    /// nothing at `to` drops the intent and touches no row; a file that cannot be judged now
    /// keeps the intent for a later call.
    async fn settle_known(&self, intent: &Intent) -> Result<Settled, IngestError> {
        self.gate()?;
        let readers = self.readers();
        let mut last = Settled::default();
        for _ in 0..ATTEMPTS {
            let looked = intent.clone();
            let rows = self
                .look(move |conn| Ok(pending_move::rows_now(conn, &looked)?))
                .await?;
            let file = match self.probe(&intent.to).await? {
                Probe::Absent => None,
                Probe::File(_) => match self.read_file(&readers, &intent.to).await {
                    Ok(file) => Some(file),
                    Err(IngestError::Gone { .. }) => None,
                    Err(IngestError::NotMounted) => return Err(IngestError::NotMounted),
                    Err(_) => {
                        return Ok(Settled {
                            unresolved: 1,
                            kept: true,
                            ..Settled::default()
                        });
                    }
                },
                Probe::Other | Probe::CannotTell(_) => {
                    return Ok(Settled {
                        unresolved: 1,
                        kept: true,
                        ..Settled::default()
                    });
                }
            };
            let applied = intent.clone();
            let readers = Arc::clone(&readers);
            let others = self.source_readers(intent);
            let now_ms = self.inner.clock.now_ms();
            last = self
                .write(true, move |conn| {
                    pending_move::apply_known(conn, &readers, &others, &applied, &rows, file.as_ref(), now_ms)
                })
                .await?;
            if last.changed == 0 {
                return Ok(last);
            }
        }
        Ok(last)
    }

    /// The reader set of every source library other than this door's, for the settle's album
    /// refresh. A library that is not running is left out, and the settle refreshes its albums
    /// with this door's readers (member libraries share the main library's rules, so that is
    /// the same answer today).
    fn source_readers(&self, intent: &Intent) -> BTreeMap<i64, Arc<ReaderSet>> {
        let Some(readers_of) = self.inner.readers_of.lock().clone() else {
            return BTreeMap::new();
        };
        let own = self.inner.lib;
        intent
            .sources
            .iter()
            .flatten()
            .map(|source| source.lib)
            .filter(|lib| *lib != own)
            .collect::<BTreeSet<i64>>()
            .into_iter()
            .filter_map(|lib| readers_of(lib).map(|readers| (lib, readers)))
            .collect()
    }

    /// One row of an intent, judged from the disk, read with the settle's reader set.
    async fn plan_row(
        &self,
        readers: &Arc<ReaderSet>,
        intent: &Intent,
        row: RowNow,
    ) -> Result<RowPlan, IngestError> {
        match intent.kind {
            MoveKind::Move => {
                let Some(rel) = row.path.strip_prefix(&intent.from) else {
                    return Ok(RowPlan::Skip);
                };
                let to = intent.to.join(&rel);
                match self.probe(&to).await? {
                    Probe::File(stat) => Ok(RowPlan::Move {
                        sk: row.sk,
                        generation: row.generation,
                        from: row.path,
                        to,
                        stat,
                    }),
                    Probe::Absent => self.stay_or_unresolved(&row.path).await,
                    Probe::Other | Probe::CannotTell(_) => Ok(RowPlan::Unresolved),
                }
            }
            MoveKind::Replace => {
                let to = intent.to.clone();
                let stat = match self.probe(&to).await? {
                    Probe::File(stat) => stat,
                    Probe::Absent => return self.stay_or_unresolved(&row.path).await,
                    Probe::Other | Probe::CannotTell(_) => return Ok(RowPlan::Unresolved),
                };
                match self.read_file(readers, &to).await {
                    Ok(file) => Ok(RowPlan::Replace {
                        sk: row.sk,
                        generation: row.generation,
                        from: row.path,
                        file,
                    }),
                    Err(IngestError::Unreadable { error, .. })
                        if error.class == ErrorClass::Permanent && !error.parse_deadline =>
                    {
                        Ok(RowPlan::ReplaceUnreadable {
                            sk: row.sk,
                            generation: row.generation,
                            from: row.path,
                            to,
                            stat,
                            error,
                        })
                    }
                    Err(IngestError::NotMounted) => Err(IngestError::NotMounted),
                    Err(IngestError::Gone { .. }) => self.stay_or_unresolved(&row.path).await,
                    Err(_) => Ok(RowPlan::Unresolved),
                }
            }
        }
    }

    /// The new path holds nothing: a file at the old path means the row stays; nothing there
    /// either is not a conclusion.
    async fn stay_or_unresolved(&self, old: &LibPath) -> Result<RowPlan, IngestError> {
        match self.probe(old).await? {
            Probe::File(_) | Probe::Other => Ok(RowPlan::Stay),
            Probe::Absent | Probe::CannotTell(_) => Ok(RowPlan::Unresolved),
        }
    }

    /// A tag write in place: the row at `path` takes the re-read file, id, dates and taint kept.
    /// `before` is the file's stat taken before the write.
    pub async fn replaced(&self, path: &LibPath, before: FsStat) -> Result<SongRef, IngestError> {
        self.replaced_as(path, before, Origin::door(id_moves::DOOR)).await
    }

    /// [`Ingest::replaced`] for a run: merges its commit causes are queued under `origin`.
    pub async fn replaced_as(
        &self,
        path: &LibPath,
        before: FsStat,
        origin: Origin,
    ) -> Result<SongRef, IngestError> {
        self.gate()?;
        let readers = self.readers();
        for _ in 0..ATTEMPTS {
            let Some(row) = self.present_at(path).await? else {
                return Err(IngestError::NoRow { path: shown(path) });
            };
            let file = self.read_file(&readers, path).await?;
            let lib = self.inner.lib;
            let readers = Arc::clone(&readers);
            let now_ms = self.inner.clock.now_ms();
            let origin = origin.clone();
            let applied = self
                .write(false, move |conn| {
                    apply_replaced(conn, &readers, lib, &file, row, &before, &origin, now_ms)
                })
                .await?;
            match applied {
                Applied::Done(song) => return Ok(song),
                Applied::Retry => continue,
            }
        }
        Err(IngestError::Library(LibraryError::Changed))
    }

    /// Several tag writes of this library in one commit, each as [`Ingest::replaced_as`] commits
    /// it, under one `origin`; `also` runs last in the same commit. Every file is read before the
    /// commit starts. Each path answers on its own: one with no row answers `NoRow`, one whose
    /// row changed under the read answers `Changed`, and the others still commit. An error from
    /// `also` rolls the whole commit back. The commit is durable: the caller deletes the files'
    /// backups once it returns.
    pub async fn replaced_batch(
        &self,
        items: Vec<(LibPath, FsStat)>,
        origin: Origin,
        also: Box<dyn FnOnce(&Connection) -> rusqlite::Result<()> + Send>,
    ) -> Result<Vec<Result<SongRef, IngestError>>, IngestError> {
        self.gate()?;
        let readers = self.readers();
        let mut reads: Vec<Result<(ReadFile, (i64, i64), FsStat), IngestError>> =
            Vec::with_capacity(items.len());
        for (path, before) in items {
            let read = match self.present_at(&path).await? {
                None => Err(IngestError::NoRow { path: shown(&path) }),
                Some(row) => self
                    .read_file(&readers, &path)
                    .await
                    .map(|file| (file, row, before)),
            };
            reads.push(read);
        }
        let lib = self.inner.lib;
        let now_ms = self.inner.clock.now_ms();
        self.write(true, move |conn| {
            let mut answers = Vec::with_capacity(reads.len());
            for read in reads {
                let answer = match read {
                    Err(error) => Err(error),
                    Ok((file, row, before)) => {
                        match apply_replaced(conn, &readers, lib, &file, row, &before, &origin, now_ms)? {
                            Applied::Done(song) => Ok(song),
                            Applied::Retry => Err(IngestError::Library(LibraryError::Changed)),
                        }
                    }
                };
                answers.push(answer);
            }
            also(conn).map_err(LibraryError::Sql)?;
            Ok(answers)
        })
        .await
    }

    /// The files a batch did not take, each committed on its own as [`Ingest::replaced_as`]
    /// commits it, retrying a row that changed under the read. Answers the folders of the files
    /// that still did not take (no row at the path, or another error), for one scoped pass.
    pub async fn settle_batch_misses(
        &self,
        misses: Vec<(LibPath, FsStat)>,
        origin: Origin,
    ) -> std::collections::BTreeSet<LibPath> {
        let mut folders = std::collections::BTreeSet::new();
        for (path, before) in misses {
            if self.replaced_as(&path, before, origin.clone()).await.is_err() {
                folders.insert(path.parent().unwrap_or_else(|| LibPath::from_text("")));
            }
        }
        folders
    }

    /// Octo trashed the file at `path`: its row goes missing now, its path kept.
    pub async fn removed(&self, path: &LibPath) -> Result<Option<SongRef>, IngestError> {
        self.gate()?;
        match self.probe(path).await? {
            Probe::Absent => {}
            Probe::File(_) | Probe::Other => {
                return Err(IngestError::StillThere { path: shown(path) });
            }
            Probe::CannotTell(error) => return Err(IngestError::Io(error)),
        }
        let lib = self.inner.lib;
        let path = path.clone();
        let readers = self.readers();
        let now_ms = self.inner.clock.now_ms();
        self.write(false, move |conn| {
            let Some((sk, _)) = pending_move::present_row(conn, lib, path.as_bytes())? else {
                return Ok(None);
            };
            let album = conn.query_row("SELECT album_fk FROM song WHERE sk = ?1", [sk], |row| {
                row.get::<_, Option<i64>>(0)
            })?;
            let unit = door_unit(conn, &readers, &[sk])?;
            rows::mark_missing_as(conn, sk, now_ms, MissingKind::Trashed)?;
            conn.execute(
                "DELETE FROM octo_written WHERE lib = ?1 AND rel_path = ?2",
                rusqlite::params![lib, path.as_bytes()],
            )?;
            pending_move::drop_witness(conn, lib, &path)?;
            finish_door(
                conn,
                &readers,
                lib,
                &[sk],
                album.as_slice(),
                unit.as_ref(),
                id_moves::DOOR,
                now_ms,
            )?;
            Ok(SongRef::load(conn, sk)?)
        })
        .await
    }

    /// Octo put a file back at `path`: the row claiming the path revives with its taint kept;
    /// with none, the file is ingested.
    pub async fn restored(&self, path: &LibPath) -> Result<SongRef, IngestError> {
        self.gate()?;
        self.check_indexed(path).await?;
        let readers = self.readers();
        for _ in 0..ATTEMPTS {
            let before = self.present_at(path).await?;
            let file = self.read_file(&readers, path).await?;
            let lib = self.inner.lib;
            let readers = Arc::clone(&readers);
            let reserved = Arc::clone(&self.inner.reserved);
            let ids = Arc::clone(&self.inner.ids);
            let now_ms = self.inner.clock.now_ms();
            let applied = self
                .write(false, move |conn| {
                    apply_restored(conn, &readers, lib, &file, before, &*reserved, &ids, now_ms)
                })
                .await?;
            match applied {
                Applied::Done(song) => return Ok(song),
                Applied::Retry => continue,
            }
        }
        Err(IngestError::Library(LibraryError::Changed))
    }

    /// Deletes a missing song with its aliases and links. `false` when no song has the id.
    pub async fn purge(&self, id: &str) -> Result<bool, IngestError> {
        let lib = self.inner.lib;
        let id = id.to_owned();
        let readers = self.readers();
        let now_ms = self.inner.clock.now_ms();
        let outcome = self
            .write(false, move |conn| {
                let Some(found) = id_authority::resolve(conn, IdKind::Song, &id)? else {
                    return Ok(Ok(false));
                };
                let (missing, album): (bool, Option<i64>) = conn.query_row(
                    "SELECT missing_since IS NOT NULL, album_fk FROM song WHERE sk = ?1",
                    [found.key],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                if !missing {
                    return Ok(Err(id));
                }
                let unit = door_unit(conn, &readers, &[found.key])?;
                if unit.is_some() {
                    id_moves::log_purge(conn, found.key, now_ms)?;
                }
                id_authority::purge(conn, IdKind::Song, found.key)?;
                finish_door(
                    conn,
                    &readers,
                    lib,
                    &[],
                    album.as_slice(),
                    unit.as_ref(),
                    id_moves::DOOR,
                    now_ms,
                )?;
                Ok(Ok(true))
            })
            .await?;
        outcome.map_err(|id| IngestError::NotMissing { id })
    }

    /// Re-reads every indexed file directly in folder `dir` that has a present row and commits
    /// them as one door unit (a cover or tag change Octo made to the whole folder). The same
    /// write refreshes the folder's row (its time, images, sidecar lyric stems and the version of
    /// the sidecar cover, chosen as a listing chooses them), also when no song row is re-read, so
    /// a new cover shows before the next pass. Files with no row are left for the next pass. A
    /// folder the library skips or ignores writes nothing.
    pub async fn folder_changed(&self, dir: &LibPath) -> Result<FolderChanged, IngestError> {
        self.folder_changed_with(dir, None).await
    }

    /// [`Ingest::folder_changed`] for a cover Octo set itself: `bump`'s songs and albums take a
    /// new cover version in the same write.
    pub async fn folder_changed_with(
        &self,
        dir: &LibPath,
        bump: Option<CoverBump>,
    ) -> Result<FolderChanged, IngestError> {
        self.gate()?;
        let readers = self.readers();
        let seam = &self.inner.seam;
        let rules = &readers.skips;
        let Some(stack) = skips::stack_for(seam, rules, SlotClass::Ingest, dir)
            .await
            .map_err(not_mounted_or_io)?
        else {
            return Ok(FolderChanged::default());
        };
        let own_lines = skips::folder_lines(seam, rules, SlotClass::Ingest, dir, None, None)
            .await
            .map_err(not_mounted_or_io)?;
        let stack = stack.push(&own_lines);
        let own = seam
            .stat(SlotClass::Ingest, dir)
            .await
            .map_err(not_mounted_or_io)?;
        let mut entries = seam
            .list(SlotClass::Ingest, dir)
            .await
            .map_err(not_mounted_or_io)?;
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        let mut seen = FolderSeen {
            mtime_ns: own.mtime_ns,
            images: Vec::new(),
            lyrics: Vec::new(),
            sidecar: SidecarSeen::Unread,
        };
        let mut top_image = TopImage::default();
        let mut files = Vec::new();
        let mut changed = FolderChanged::default();
        for entry in entries {
            let path = dir.join(&entry.name);
            let mut stat = entry.stat;
            let kind = match entry.kind {
                Some(kind) if kind != FsKind::Symlink => kind,
                _ => match seam.stat(SlotClass::Ingest, &path).await {
                    Ok(found) => {
                        stat = Some(found);
                        found.kind
                    }
                    Err(SeamError::Io(_)) => continue,
                    Err(error) => return Err(not_mounted_or_io(error)),
                },
            };
            if kind != FsKind::File || rules.skip_entry(&path, false) || stack.should_ignore(&path) {
                continue;
            }
            if rules.is_image(&path) {
                let name = entry.name.display().into_owned();
                top_image.offer(&name, &path, stat);
                seen.images.push(name);
                continue;
            }
            if rules.is_lyrics(&path) {
                seen.lyrics.push(walk::stem_of(&entry.name.display()));
                continue;
            }
            if !rules.is_audio(&path) {
                continue;
            }
            if self.present_at(&path).await?.is_none() {
                changed.skipped += 1;
                continue;
            }
            match self.read_file(&readers, &path).await {
                Ok(file) => files.push(file),
                Err(IngestError::NotMounted) => return Err(IngestError::NotMounted),
                Err(_) => changed.skipped += 1,
            }
        }
        seen.lyrics.sort();
        seen.lyrics.dedup();
        // An image that went between the listing and its stat keeps the stored version, as the
        // walk keeps it.
        seen.sidecar = match top_image.seen(seam, SlotClass::Ingest).await {
            Ok(sidecar) => sidecar,
            Err(SeamError::Io(_)) => SidecarSeen::Unread,
            Err(error) => return Err(not_mounted_or_io(error)),
        };
        let lib = self.inner.lib;
        let now_ms = self.inner.clock.now_ms();
        let readers_now = Arc::clone(&readers);
        let dir = dir.clone();
        let read = self
            .write(false, move |conn| {
                let library = meta::library(conn, lib)?.ok_or(LibraryError::Changed)?;
                rows::update_folder(conn, &library, &dir, &seen)?;
                let read = if files.is_empty() {
                    0
                } else {
                    apply_folder(conn, &readers_now, lib, &files, now_ms)?
                };
                if let Some(bump) = &bump {
                    bump.write(conn, lib, now_ms)?;
                }
                Ok(read)
            })
            .await?;
        changed.read = read;
        Ok(changed)
    }
}

/// What [`Ingest::folder_changed`] committed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FolderChanged {
    /// Rows that took their re-read file.
    pub read: usize,
    /// Files with no row, or that could not be read.
    pub skipped: usize,
}

/// Rows that take a new cover version in a [`Ingest::folder_changed_with`] write: a cover Octo
/// set itself never repeats the version it replaced.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CoverBump {
    pub songs: Vec<i64>,
    pub albums: Vec<i64>,
    /// Files of this library named by path: each one's song and its album take a new version.
    pub paths: Vec<LibPath>,
}

impl CoverBump {
    fn write(&self, conn: &Connection, lib: i64, now_ms: i64) -> Result<(), LibraryError> {
        let (mut songs, mut albums) = (self.songs.clone(), self.albums.clone());
        for path in &self.paths {
            let Some((sk, _)) = super::pending_move::present_row(conn, lib, path.as_bytes())? else {
                continue;
            };
            songs.push(sk);
            let album: Option<i64> = conn
                .prepare_cached("SELECT album_fk FROM song WHERE sk = ?1")?
                .query_row([sk], |row| row.get(0))
                .optional()?
                .flatten();
            if let Some(album) = album
                && !albums.contains(&album)
            {
                albums.push(album);
            }
        }
        for (table, key, ids) in [("song", "sk", &songs), ("album", "ak", &albums)] {
            let read = format!("SELECT cover_v FROM {table} WHERE {key} = ?1");
            let write = format!("UPDATE {table} SET cover_v = ?1 WHERE {key} = ?2");
            for id in ids {
                let previous: Option<String> = conn
                    .prepare_cached(&read)?
                    .query_row([id], |row| row.get(0))
                    .optional()?
                    .flatten();
                let version = super::cover_v::bumped(previous.as_deref(), now_ms);
                conn.prepare_cached(&write)?
                    .execute(rusqlite::params![version, id])?;
            }
        }
        Ok(())
    }
}

/// A door commit's snapshot of `sks`, when the server started in Octo mode.
fn door_unit(conn: &Connection, readers: &ReaderSet, sks: &[i64]) -> Result<Option<Unit>, LibraryError> {
    if !readers.octo_ids {
        return Ok(None);
    }
    let mut unit = Unit::new();
    unit.add(conn, sks)?;
    Ok(Some(unit))
}

/// The end of a door commit: the albums of `songs` and `albums` refreshed; with a unit (Octo
/// rules), the commit's id moves recorded, its artists re-checked and the albums and artists it
/// emptied merged; without one, every artist re-checked as before.
#[allow(clippy::too_many_arguments)]
fn finish_door(
    conn: &Connection,
    readers: &ReaderSet,
    lib: i64,
    songs: &[i64],
    albums: &[i64],
    unit: Option<&Unit>,
    origin: &str,
    now_ms: i64,
) -> Result<(), LibraryError> {
    finish_door_as(
        conn,
        readers,
        lib,
        songs,
        albums,
        unit,
        &Origin::door(origin),
        now_ms,
    )
}

#[allow(clippy::too_many_arguments)]
fn finish_door_as(
    conn: &Connection,
    readers: &ReaderSet,
    lib: i64,
    songs: &[i64],
    albums: &[i64],
    unit: Option<&Unit>,
    origin: &Origin,
    now_ms: i64,
) -> Result<(), LibraryError> {
    match unit {
        Some(unit) => {
            rows::refresh_albums_without_artist_prune(conn, readers, lib, songs, albums, now_ms)?;
            id_moves::finish_door(conn, unit, origin, now_ms)?;
        }
        None => rows::refresh_albums(conn, readers, lib, songs, albums, now_ms)?,
    }
    Ok(())
}

/// Inside the write: each read file's present row takes it, taint kept; a witness at the path
/// follows a file the store knew. One unit for the whole folder.
fn apply_folder(
    conn: &Connection,
    readers: &ReaderSet,
    lib: i64,
    files: &[ReadFile],
    now_ms: i64,
) -> Result<usize, LibraryError> {
    let mut rows_at = Vec::new();
    for file in files {
        if let Some((sk, _)) = pending_move::present_row(conn, lib, file.path.as_bytes())? {
            rows_at.push((sk, file));
        }
    }
    let sks: Vec<i64> = rows_at.iter().map(|(sk, _)| *sk).collect();
    let unit = door_unit(conn, readers, &sks)?;
    let pass = pending_move::pass_counter(conn)?;
    let mut witnesses = meta::witnesses(conn, lib)?;
    for (sk, file) in &rows_at {
        let (size, mtime_ns): (i64, i64) =
            conn.query_row("SELECT size, mtime_ns FROM song WHERE sk = ?1", [sk], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?;
        let was = row_before(conn, *sk)?;
        rows::take_file(conn, *sk, file, now_ms, TaintWrite::Keep)?;
        record_retag(conn, *sk, &was, file, pass, now_ms)?;
        if let Some(WitnessSet::List(list)) = &mut witnesses
            && let Some(at) = list.iter().position(|witness| witness.path == file.path)
        {
            if list[at].size == size && list[at].mtime_ns == mtime_ns {
                list[at].size = pending_move::stored_size(&file.stat);
                list[at].mtime_ns = file.stat.mtime_ns;
            } else {
                list.remove(at);
            }
        }
    }
    if let Some(list @ WitnessSet::List(_)) = &witnesses {
        meta::set_witnesses(conn, lib, list)?;
    }
    finish_door(
        conn,
        readers,
        lib,
        &sks,
        &[],
        unit.as_ref(),
        id_moves::DOOR,
        now_ms,
    )?;
    Ok(rows_at.len())
}

/// Whether row `sk` holds this stat already.
fn holds_stat(conn: &Connection, sk: i64, stat: &FsStat) -> Result<bool, LibraryError> {
    let stored: (i64, i64, i64) = conn.query_row(
        "SELECT size, mtime_ns, ctime_ns FROM song WHERE sk = ?1",
        [sk],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    Ok(stored == (pending_move::stored_size(stat), stat.mtime_ns, stat.ctime_ns))
}

/// Looks at the row at the read's path again. `Some` is the answer to give without writing.
fn look_again(
    conn: &Connection,
    lib: i64,
    file: &ReadFile,
    before: Option<(i64, i64)>,
) -> Result<(Option<(i64, i64)>, Option<Applied>), LibraryError> {
    let now = pending_move::present_row(conn, lib, file.path.as_bytes())?;
    if now == before {
        return Ok((now, None));
    }
    // Another writer changed the row between this call's look and its write.
    if let Some((sk, _)) = now
        && holds_stat(conn, sk, &file.stat)?
    {
        let song = SongRef::load(conn, sk)?.ok_or(LibraryError::Changed)?;
        return Ok((now, Some(Applied::Done(song))));
    }
    Ok((now, Some(Applied::Retry)))
}

/// What a row was before it takes a file: its id, track PID, derive key and last path.
struct Was {
    id: String,
    track_pid: String,
    derive_key: String,
    last_rel_path: LibPath,
}

fn row_before(conn: &Connection, sk: i64) -> Result<Was, LibraryError> {
    conn.query_row(
        "SELECT id, track_pid, derive_key, last_rel_path FROM song WHERE sk = ?1",
        [sk],
        |row| {
            Ok(Was {
                id: row.get(0)?,
                track_pid: row.get(1)?,
                derive_key: row.get(2)?,
                last_rel_path: LibPath::from_bytes(row.get::<_, Vec<u8>>(3)?),
            })
        },
    )
    .optional()?
    .ok_or(LibraryError::Changed)
}

/// A row that took a file at its own path keeps its id under another track PID: recorded as a
/// pass records it. A PID moved by a rule change (another derive key) is not.
fn record_retag(
    conn: &Connection,
    sk: i64,
    was: &Was,
    file: &ReadFile,
    pass: i64,
    now_ms: i64,
) -> Result<(), LibraryError> {
    if !was.track_pid.is_empty() && was.track_pid != file.facts.track_pid && was.derive_key == file.derive_key
    {
        rows::record_pairing(conn, sk, Some(&file.path), &file.path, &was.id, pass, now_ms)?;
    }
    Ok(())
}

/// Inside the write: the row at the path takes the file, else the row claiming the path,
/// else a missing row of its track (the ported matcher), else a new row. Rows carry taint `seen`
/// and an `octo_written` record until a proven whole pass finds them. A row that keeps its id across
/// the file change gets a pairing row.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_ingest(
    conn: &Connection,
    readers: &ReaderSet,
    lib: i64,
    file: &ReadFile,
    before: Option<(i64, i64)>,
    reserved: &dyn Fn(&str) -> bool,
    ids: &Mutex<Box<dyn IdSource>>,
    now_ms: i64,
) -> Result<Applied, LibraryError> {
    let (now, answer) = look_again(conn, lib, file, before)?;
    if let Some(answer) = answer {
        return Ok(answer);
    }
    let pass = pending_move::pass_counter(conn)?;
    let taint = TaintWrite::Set(Taint::Seen, pass);
    let mut unit = door_unit(conn, readers, &[])?;
    let sk = match now {
        Some((sk, _)) => {
            if let Some(unit) = &mut unit {
                unit.add(conn, &[sk])?;
            }
            let was = row_before(conn, sk)?;
            rows::take_file(conn, sk, file, now_ms, taint)?;
            record_retag(conn, sk, &was, file, pass, now_ms)?;
            sk
        }
        None => {
            let found = match rows::revive_candidate(conn, lib, &file.path)? {
                Some(sk) => Some(sk),
                None => rows::pair_missing(conn, lib, file)?,
            };
            match found {
                Some(sk) => {
                    if let Some(unit) = &mut unit {
                        unit.add(conn, &[sk])?;
                    }
                    let was = row_before(conn, sk)?;
                    rows::take_file(conn, sk, file, now_ms, taint)?;
                    rows::record_pairing(
                        conn,
                        sk,
                        Some(&was.last_rel_path),
                        &file.path,
                        &was.id,
                        pass,
                        now_ms,
                    )?;
                    sk
                }
                None => {
                    let id = id_authority::mint_song_id(conn, reserved, &mut **ids.lock())?;
                    let sk = rows::insert_song(
                        conn,
                        lib,
                        file,
                        NewSong {
                            id: &id,
                            id_source: IdOrigin::Minted,
                            created_pass: None,
                            now_ms,
                            taint,
                        },
                    )?;
                    if let Some(unit) = &mut unit {
                        unit.add_new(sk);
                    }
                    sk
                }
            }
        }
    };
    pending_move::mark_written(conn, lib, &file.path, now_ms)?;
    pending_move::drop_witness(conn, lib, &file.path)?;
    finish_door(
        conn,
        readers,
        lib,
        &[sk],
        &[],
        unit.as_ref(),
        id_moves::DOOR,
        now_ms,
    )?;
    Ok(Applied::Done(
        SongRef::load(conn, sk)?.ok_or(LibraryError::Changed)?,
    ))
}

/// Inside the write: a tag write's re-read, taint kept; the witness at the path follows only a
/// file that was the one the store knew. A retag that moves the track PID gets a pairing row.
#[allow(clippy::too_many_arguments)]
fn apply_replaced(
    conn: &Connection,
    readers: &ReaderSet,
    lib: i64,
    file: &ReadFile,
    row: (i64, i64),
    before: &FsStat,
    origin: &Origin,
    now_ms: i64,
) -> Result<Applied, LibraryError> {
    let (now, answer) = look_again(conn, lib, file, Some(row))?;
    if let Some(answer) = answer {
        return Ok(answer);
    }
    let Some((sk, _)) = now else {
        return Ok(Applied::Retry);
    };
    let unit = door_unit(conn, readers, &[sk])?;
    let was = row_before(conn, sk)?;
    rows::take_file(conn, sk, file, now_ms, TaintWrite::Keep)?;
    record_retag(conn, sk, &was, file, pending_move::pass_counter(conn)?, now_ms)?;
    if let Some(WitnessSet::List(mut list)) = meta::witnesses(conn, lib)?
        && let Some(at) = list.iter().position(|witness| witness.path == file.path)
    {
        if list[at].size == pending_move::stored_size(before) && list[at].mtime_ns == before.mtime_ns {
            list[at].size = pending_move::stored_size(&file.stat);
            list[at].mtime_ns = file.stat.mtime_ns;
        } else {
            list.remove(at);
        }
        meta::set_witnesses(conn, lib, &WitnessSet::List(list))?;
    }
    finish_door_as(conn, readers, lib, &[sk], &[], unit.as_ref(), origin, now_ms)?;
    Ok(Applied::Done(
        SongRef::load(conn, sk)?.ok_or(LibraryError::Changed)?,
    ))
}

/// Inside the write: a restored file. A present row there takes it, else the row claiming the
/// path revives, both with their taint kept (the mount proof counts rows `restored` revives);
/// else ingest.
/// The revive, and a present row whose track PID moved, get a pairing row.
#[allow(clippy::too_many_arguments)]
fn apply_restored(
    conn: &Connection,
    readers: &ReaderSet,
    lib: i64,
    file: &ReadFile,
    before: Option<(i64, i64)>,
    reserved: &dyn Fn(&str) -> bool,
    ids: &Mutex<Box<dyn IdSource>>,
    now_ms: i64,
) -> Result<Applied, LibraryError> {
    let (now, answer) = look_again(conn, lib, file, before)?;
    if let Some(answer) = answer {
        return Ok(answer);
    }
    let (sk, revived) = match now {
        Some((sk, _)) => (sk, false),
        None => match rows::revive_candidate(conn, lib, &file.path)? {
            Some(sk) => (sk, true),
            None => return apply_ingest(conn, readers, lib, file, None, reserved, ids, now_ms),
        },
    };
    let unit = door_unit(conn, readers, &[sk])?;
    let was = row_before(conn, sk)?;
    let pass = pending_move::pass_counter(conn)?;
    rows::take_file(conn, sk, file, now_ms, TaintWrite::Keep)?;
    if revived {
        rows::record_pairing(
            conn,
            sk,
            Some(&was.last_rel_path),
            &file.path,
            &was.id,
            pass,
            now_ms,
        )?;
    } else {
        record_retag(conn, sk, &was, file, pass, now_ms)?;
    }
    pending_move::drop_witness(conn, lib, &file.path)?;
    finish_door(
        conn,
        readers,
        lib,
        &[sk],
        &[],
        unit.as_ref(),
        id_moves::DOOR,
        now_ms,
    )?;
    Ok(Applied::Done(
        SongRef::load(conn, sk)?.ok_or(LibraryError::Changed)?,
    ))
}

#[cfg(test)]
#[path = "ingest_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "replaced_batch_tests.rs"]
mod replaced_batch_tests;

#[cfg(test)]
#[path = "door_ids_tests.rs"]
mod door_ids_tests;

#[cfg(test)]
#[path = "known_replace_tests.rs"]
mod known_replace_tests;

#[cfg(test)]
mod cover_bump_tests {
    use std::sync::Arc;

    use octo_library::ids::OsRandom;

    use super::*;
    use crate::services::own_library::test_kit::{Kit, song};

    #[tokio::test]
    async fn a_cover_bump_by_path_gives_the_song_and_its_album_a_new_cover_version() {
        let kit = Kit::new().await;
        kit.fs.put("A/1.flac", &song("One", "Alpha", "Band", 1));
        kit.fs.put("B/2.flac", &song("Two", "Beta", "Band", 1));
        kit.whole_pass().await;
        let ingest = Ingest::new(IngestParts {
            lib: kit.lib,
            store: kit.store.clone(),
            seam: Arc::clone(&kit.seam),
            readers: Arc::clone(&kit.readers),
            state: kit.state.clone(),
            clock: kit.clock.clone(),
            reserved: Arc::new(|_: &str| false),
            ids: Box::new(OsRandom),
        });
        let song_of = |path: &'static [u8]| {
            kit.query_with(
                "SELECT cover_v FROM song WHERE rel_path = ?1",
                path.to_vec(),
                |row| row.get::<_, Option<String>>(0),
            )
        };
        let album_of = |path: &'static [u8]| {
            kit.query_with(
                "SELECT a.cover_v FROM album a JOIN song s ON s.album_fk = a.ak WHERE s.rel_path = ?1",
                path.to_vec(),
                |row| row.get::<_, Option<String>>(0),
            )
        };
        let (song_before, album_before) = (song_of(b"A/1.flac").await, album_of(b"A/1.flac").await);
        let other_before = song_of(b"B/2.flac").await;
        let bump = CoverBump {
            paths: vec![
                LibPath::from_bytes(b"A/1.flac".to_vec()),
                LibPath::from_bytes(b"A/gone.flac".to_vec()),
            ],
            ..CoverBump::default()
        };
        ingest
            .folder_changed_with(&LibPath::from_bytes(b"A".to_vec()), Some(bump))
            .await
            .expect("the folder commit");
        assert_ne!(
            song_of(b"A/1.flac").await,
            song_before,
            "the named file's song takes a new version"
        );
        assert_ne!(album_of(b"A/1.flac").await, album_before, "and so does its album");
        assert_eq!(
            song_of(b"B/2.flac").await,
            other_before,
            "a file not named keeps its version"
        );
        kit.close().await;
    }
}
