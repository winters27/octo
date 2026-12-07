//! The counted seam every filesystem call on one library root goes through: eight slots
//! (six for the pass, one for ingest, one for the probe), each held from issue until its call
//! returns; a watchdog on every call; strikes per kind of call; the root's breaker; and the parse
//! deadline of reads, measured as the read's time outside its filesystem calls.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "library seam status watch and internal event channel; holds no gate lock"
)]

use std::collections::BTreeMap;
use std::io::{self, Read, Seek, SeekFrom};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use octo_core::settings::OwnLibrarySettings;
use octo_library::LibPath;
use octo_library::read::ParseBudget;
use parking_lot::Mutex;
use serde::Serialize;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tokio::time::Instant;

use super::clock::Clock;
use super::seam_types::{
    CallKind, FsEntry, FsFile, FsKind, FsStat, INGEST_SLOTS, MountFacts, PASS_SLOTS, PROBE_SLOTS, RootFs,
    SeamError, SlotClass,
};
use super::state::{Breaker, LibraryStateCell, WatchCell};
use crate::services::gate::gated_fs::{DirEntryInfo, EntryKind, FileStat, RootDir};

/// The block size reads are served in: one counted call per block.
pub const BLOCK_BYTES: usize = 64 * 1024;

/// Maximum number of cached blocks kept per open `CountedFile` (8 x 64 KB = 512 KB cap).
/// Prevents repeated head/tail/head block eviction when tag parsers probe EOF trailers and seek
/// back to headers on FLAC, MP3, Ogg, and MP4 files.
const CACHE_BLOCKS: usize = 8;

/// Abandoned parses in total before every container's reads stop until restart.
pub const ABANDONED_PARSE_CAP: usize = 4;

/// Strikes in total, over every kind, that open the breaker.
pub const BREAKER_STRIKES: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SeamConfig {
    pub watchdog: Duration,
    pub parse_deadline: Duration,
    pub racy_window: Duration,
}

impl SeamConfig {
    pub fn from_settings(settings: &OwnLibrarySettings) -> SeamConfig {
        SeamConfig {
            watchdog: settings.watchdog(),
            parse_deadline: settings.parse_deadline(),
            racy_window: settings.racy_window(),
        }
    }
}

/// The seam's state for the card and the log.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct SeamStatus {
    pub breaker: Option<CallKind>,
    pub strikes: usize,
    /// Slots held by a call past the watchdog or an abandoned parse.
    pub late_slots: usize,
    pub abandoned_parses: usize,
    /// Every container's reads stopped after the cap of abandoned parses (until restart).
    pub reads_stopped: bool,
    /// The system's watch limit was reached; no more watches are added until restart.
    pub watches_full: bool,
    pub in_flight: usize,
    pub max_in_flight: usize,
    pub calls: u64,
}

impl SeamStatus {
    /// The card's line for this state, if it has one.
    pub fn line(&self) -> Option<String> {
        if let Some(kind) = self.breaker {
            return Some(format!(
                "the music folder stopped answering ({} calls); waiting for it to come back",
                kind.name()
            ));
        }
        if self.reads_stopped {
            return Some(format!(
                "{ABANDONED_PARSE_CAP} file reads never finished; reading stopped until Octo restarts"
            ));
        }
        if self.watches_full {
            return Some(
                "the system's file watch limit is reached; outside changes in folders past it \
                 are seen at the next scan"
                    .to_owned(),
            );
        }
        None
    }
}

/// A call's start and end, with the time each happened on the reader thread.
enum Event {
    Start(CallKind, Instant),
    End(Instant),
}

struct Strike {
    call: u64,
    kind: CallKind,
    returned: bool,
}

#[derive(Default)]
struct Inner {
    next_call: u64,
    /// Calls holding a slot past the watchdog (or abandoned parses), by call, with their class.
    late: BTreeMap<u64, SlotClass>,
    strikes: Vec<Strike>,
    breaker: Option<CallKind>,
    abandoned: usize,
    reads_stopped: bool,
    watches_full: bool,
    in_flight: usize,
    max_in_flight: usize,
    calls: u64,
}

impl Inner {
    fn late_in(&self, class: SlotClass) -> usize {
        self.late.values().filter(|held| **held == class).count()
    }

    fn status(&self) -> SeamStatus {
        SeamStatus {
            breaker: self.breaker,
            strikes: self.strikes.len(),
            late_slots: self.late.len(),
            abandoned_parses: self.abandoned,
            reads_stopped: self.reads_stopped,
            watches_full: self.watches_full,
            in_flight: self.in_flight,
            max_in_flight: self.max_in_flight,
            calls: self.calls,
        }
    }
}

type BreakerOpenCb = Arc<dyn Fn(CallKind) + Send + Sync>;
type BreakerCloseCb = Arc<dyn Fn() + Send + Sync>;

struct Shared {
    inner: Mutex<Inner>,
    /// Moves when a refusal could change (a late call, a return, the breaker).
    refusals: watch::Sender<u64>,
    status: WatchCell<SeamStatus>,
    state: LibraryStateCell,
    on_breaker_open: Mutex<Option<BreakerOpenCb>>,
    on_breaker_close: Mutex<Option<BreakerCloseCb>>,
}

impl Shared {
    fn publish(&self, inner: &Inner, refusal_changed: bool) {
        let status = inner.status();
        self.status.set(status);
        if refusal_changed {
            self.refusals.send_modify(|count| *count += 1);
        }
    }

    fn set_breaker(&self, breaker: Option<CallKind>) {
        self.state.update(|state| {
            state.breaker = match breaker {
                Some(kind) => Breaker::Open { kind },
                None => Breaker::Closed,
            }
        });
        match breaker {
            Some(kind) => {
                if let Some(cb) = self.on_breaker_open.lock().clone() {
                    cb(kind);
                }
            }
            None => {
                if let Some(cb) = self.on_breaker_close.lock().clone() {
                    cb();
                }
            }
        }
    }

    fn begin(&self) -> u64 {
        let mut inner = self.inner.lock();
        inner.next_call += 1;
        inner.calls += 1;
        inner.in_flight += 1;
        inner.max_in_flight = inner.max_in_flight.max(inner.in_flight);
        let call = inner.next_call;
        self.publish(&inner, false);
        call
    }

    /// The job returned: its slot is free, and a late call's strike may be cleared by a later call.
    fn end(&self, call: u64) {
        let mut inner = self.inner.lock();
        inner.in_flight -= 1;
        let was_late = inner.late.remove(&call).is_some();
        if was_late {
            for strike in &mut inner.strikes {
                if strike.call == call {
                    strike.returned = true;
                }
            }
        }
        self.publish(&inner, was_late);
    }

    /// A call of `kind` returned inside the watchdog: the strikes of that kind whose calls have
    /// returned go, and a probe call of the breaker's kind closes it.
    fn returned_in_time(&self, kind: CallKind, class: SlotClass) {
        let mut inner = self.inner.lock();
        let before = inner.strikes.len();
        inner
            .strikes
            .retain(|strike| !(strike.kind == kind && strike.returned));
        let mut closed = false;
        if class == SlotClass::Probe && inner.breaker == Some(kind) {
            inner.breaker = None;
            closed = true;
        }
        let changed = closed || inner.strikes.len() != before;
        self.publish(&inner, changed);
        drop(inner);
        if closed {
            self.set_breaker(None);
        }
    }

    /// A call ran past the watchdog: a strike of its kind, its slot counted late.
    fn late(&self, call: u64, class: SlotClass, kind: CallKind) {
        let mut inner = self.inner.lock();
        inner.late.insert(call, class);
        inner.strikes.push(Strike {
            call,
            kind,
            returned: false,
        });
        let opened = self.maybe_open(&mut inner, kind);
        self.publish(&inner, true);
        drop(inner);
        if let Some(kind) = opened {
            self.set_breaker(Some(kind));
        }
    }

    /// A parse that neither returned nor read after its deadline: no strike; its slot counted
    /// late; at the cap every container's reads stop.
    fn abandoned(&self, call: u64, class: SlotClass, kind: CallKind) {
        let mut inner = self.inner.lock();
        inner.late.insert(call, class);
        inner.abandoned += 1;
        if inner.abandoned >= ABANDONED_PARSE_CAP {
            inner.reads_stopped = true;
        }
        let opened = self.maybe_open(&mut inner, kind);
        self.publish(&inner, true);
        drop(inner);
        if let Some(kind) = opened {
            self.set_breaker(Some(kind));
        }
    }

    fn maybe_open(&self, inner: &mut Inner, kind: CallKind) -> Option<CallKind> {
        if inner.breaker.is_some() {
            return None;
        }
        if inner.strikes.len() >= BREAKER_STRIKES || inner.late_in(SlotClass::Pass) >= PASS_SLOTS {
            inner.breaker = Some(kind);
            return Some(kind);
        }
        None
    }

    /// A late call came back: its slot is free and its strike may be cleared by a later call.
    fn late_returned(&self, call: u64) {
        let mut inner = self.inner.lock();
        inner.late.remove(&call);
        for strike in &mut inner.strikes {
            if strike.call == call {
                strike.returned = true;
            }
        }
        self.publish(&inner, true);
    }

    fn refusal(&self, class: SlotClass) -> Option<SeamError> {
        let inner = self.inner.lock();
        if class != SlotClass::Probe && inner.breaker.is_some() {
            return Some(SeamError::Wait);
        }
        if inner.late_in(class) >= slots_of(class) {
            return Some(SeamError::Wait);
        }
        None
    }
}

fn slots_of(class: SlotClass) -> usize {
    match class {
        SlotClass::Pass => PASS_SLOTS,
        SlotClass::Ingest => INGEST_SLOTS,
        SlotClass::Probe => PROBE_SLOTS,
    }
}

struct InFlight(Arc<Shared>, u64);

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.end(self.1);
    }
}

/// What a job on a reader thread calls the filesystem through; every call is timed.
pub struct CallCtx {
    fs: Arc<dyn RootFs>,
    events: mpsc::UnboundedSender<Event>,
    budget: ParseBudget,
}

impl CallCtx {
    fn call<T>(&self, kind: CallKind, f: impl FnOnce(&dyn RootFs) -> io::Result<T>) -> io::Result<T> {
        let _ = self.events.send(Event::Start(kind, Instant::now()));
        let result = f(self.fs.as_ref());
        let _ = self.events.send(Event::End(Instant::now()));
        result
    }

    pub fn stat(&self, path: &LibPath) -> io::Result<FsStat> {
        self.call(CallKind::Stat, |fs| fs.stat(path))
    }

    pub fn lstat(&self, path: &LibPath) -> io::Result<FsStat> {
        self.call(CallKind::Stat, |fs| fs.lstat(path))
    }

    pub fn list(&self, dir: &LibPath) -> io::Result<Vec<FsEntry>> {
        self.call(CallKind::List, |fs| fs.list(dir))
    }

    pub fn watch(&self, dir: &LibPath) -> io::Result<()> {
        self.call(CallKind::List, |fs| fs.watch(dir))
    }

    pub fn canonical_path(&self, path: &LibPath) -> io::Result<Option<std::path::PathBuf>> {
        self.call(CallKind::Stat, |fs| fs.canonical_path(path))
    }

    /// Opens a file for reading in counted blocks; the open is one read call.
    pub fn open(&self, path: &LibPath) -> io::Result<CountedFile> {
        let (file, len) = self.call(CallKind::Read, |fs| {
            let file = fs.open(path)?;
            let len = file.stat()?.size;
            Ok((file, len))
        })?;
        Ok(CountedFile {
            file,
            events: self.events.clone(),
            budget: self.budget.clone(),
            len,
            pos: 0,
            cache: Vec::new(),
            active_idx: None,
            lru_tick: 0,
        })
    }

    /// Runs one handle-rooted check filesystem call under the same watchdog timing as `RootFs`.
    pub(crate) fn call_rooted<T>(&self, kind: CallKind, f: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        let _ = self.events.send(Event::Start(kind, Instant::now()));
        let result = f();
        let _ = self.events.send(Event::End(Instant::now()));
        result
    }

    /// What the mount keeps across renames and whether it has birth times; one stat call.
    pub fn mount_facts(&self) -> io::Result<MountFacts> {
        self.call(CallKind::Stat, |fs| fs.mount_facts())
    }

    /// The read's parse budget; it expires when the parse deadline passes.
    pub fn budget(&self) -> &ParseBudget {
        &self.budget
    }
}

struct CachedBlock {
    start: u64,
    data: Vec<u8>,
    last_used: u64,
}

/// A file read in counted blocks of [`BLOCK_BYTES`] with a bounded LRU cache of [`CACHE_BLOCKS`]
/// reusable buffers: each cache miss is one call under the watchdog; once the parse deadline
/// passes, reads fail.
pub struct CountedFile {
    file: Box<dyn FsFile>,
    events: mpsc::UnboundedSender<Event>,
    budget: ParseBudget,
    len: u64,
    pos: u64,
    cache: Vec<CachedBlock>,
    active_idx: Option<usize>,
    lru_tick: u64,
}

impl CountedFile {
    /// The open handle's stat, one stat call.
    pub fn stat(&self) -> io::Result<FsStat> {
        let _ = self.events.send(Event::Start(CallKind::Stat, Instant::now()));
        let result = self.file.stat();
        let _ = self.events.send(Event::End(Instant::now()));
        result
    }

    fn next_tick(&mut self) -> u64 {
        self.lru_tick = self.lru_tick.wrapping_add(1);
        self.lru_tick
    }

    fn find_or_load(&mut self, at: u64) -> io::Result<usize> {
        let start = at - at % BLOCK_BYTES as u64;
        if let Some(idx) = self.active_idx
            && let Some(slot) = self.cache.get(idx)
            && slot.start == start
        {
            return Ok(idx);
        }
        if let Some(idx) = self.cache.iter().position(|b| b.start == start) {
            let tick = self.next_tick();
            self.cache[idx].last_used = tick;
            self.active_idx = Some(idx);
            return Ok(idx);
        }

        // Reuse the least-recently-used buffer once the cache is full to avoid churn.
        let mut recycle = if self.cache.len() >= CACHE_BLOCKS {
            let victim = self
                .cache
                .iter()
                .enumerate()
                .min_by_key(|(_, b)| b.last_used)
                .map(|(i, _)| i)
                .unwrap_or(0);
            let mut buf = std::mem::take(&mut self.cache[victim].data);
            buf.resize(BLOCK_BYTES, 0);
            Some((victim, buf))
        } else {
            None
        };

        let _ = self.events.send(Event::Start(CallKind::Read, Instant::now()));
        let result = (|| -> io::Result<Vec<u8>> {
            self.file.seek(SeekFrom::Start(start))?;
            let mut block = recycle
                .as_mut()
                .map(|(_, b)| std::mem::take(b))
                .unwrap_or_else(|| vec![0u8; BLOCK_BYTES]);
            let mut filled = 0;
            while filled < BLOCK_BYTES {
                let read = self.file.read(&mut block[filled..])?;
                if read == 0 {
                    break;
                }
                filled += read;
            }
            block.truncate(filled);
            Ok(block)
        })();
        let _ = self.events.send(Event::End(Instant::now()));

        let data = match result {
            Ok(data) => data,
            Err(err) => {
                // Keep cache consistent if a recycled slot was emptied before the read failed.
                if let Some((victim, _)) = recycle {
                    self.cache.remove(victim);
                    self.active_idx = None;
                }
                return Err(err);
            }
        };

        let tick = self.next_tick();
        let idx = if let Some((victim, _)) = recycle {
            self.cache[victim] = CachedBlock {
                start,
                data,
                last_used: tick,
            };
            victim
        } else {
            self.cache.push(CachedBlock {
                start,
                data,
                last_used: tick,
            });
            self.cache.len() - 1
        };
        self.active_idx = Some(idx);
        Ok(idx)
    }
}

impl Read for CountedFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.budget.expired() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the parse ran past its deadline",
            ));
        }
        if buf.is_empty() || self.pos >= self.len {
            return Ok(0);
        }
        let idx = self.find_or_load(self.pos)?;
        let slot = &self.cache[idx];
        let offset = (self.pos - slot.start) as usize;
        if offset >= slot.data.len() {
            return Ok(0);
        }
        let available = &slot.data[offset..];
        let count = available.len().min(buf.len());
        buf[..count].copy_from_slice(&available[..count]);
        self.pos += count as u64;
        Ok(count)
    }
}

impl Seek for CountedFile {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let target = match to {
            SeekFrom::Start(at) => i128::from(at),
            SeekFrom::End(delta) => i128::from(self.len) + i128::from(delta),
            SeekFrom::Current(delta) => i128::from(self.pos) + i128::from(delta),
        };
        let target = u64::try_from(target)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "seek before the start"))?;
        self.pos = target;
        Ok(target)
    }
}

/// One library root's seam.
pub struct RootSeam {
    fs: Arc<dyn RootFs>,
    clock: Arc<dyn Clock>,
    config: Mutex<SeamConfig>,
    pass: Arc<Semaphore>,
    ingest: Arc<Semaphore>,
    probe: Arc<Semaphore>,
    shared: Arc<Shared>,
}

impl RootSeam {
    pub fn new(
        fs: Arc<dyn RootFs>,
        clock: Arc<dyn Clock>,
        state: LibraryStateCell,
        config: SeamConfig,
    ) -> Arc<RootSeam> {
        Arc::new(RootSeam {
            fs,
            clock,
            config: Mutex::new(config),
            pass: Arc::new(Semaphore::new(PASS_SLOTS)),
            ingest: Arc::new(Semaphore::new(INGEST_SLOTS)),
            probe: Arc::new(Semaphore::new(PROBE_SLOTS)),
            shared: Arc::new(Shared {
                inner: Mutex::new(Inner::default()),
                refusals: watch::channel(0).0,
                status: WatchCell::new(SeamStatus::default()),
                state,
                on_breaker_open: Mutex::new(None),
                on_breaker_close: Mutex::new(None),
            }),
        })
    }

    pub fn config(&self) -> SeamConfig {
        *self.config.lock()
    }

    /// New durations apply to calls issued after this.
    pub fn set_config(&self, config: SeamConfig) {
        *self.config.lock() = config;
    }

    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.clock
    }

    pub fn status(&self) -> SeamStatus {
        self.shared.status.get()
    }

    pub fn subscribe_status(&self) -> watch::Receiver<SeamStatus> {
        self.shared.status.subscribe()
    }

    pub fn breaker(&self) -> Option<CallKind> {
        self.shared.inner.lock().breaker
    }

    pub fn uses_root_dir(&self) -> bool {
        self.fs.uses_root_dir()
    }

    /// Registers a callback invoked when the seam's breaker opens.
    pub fn set_on_breaker_open(&self, cb: Option<Arc<dyn Fn(CallKind) + Send + Sync>>) {
        *self.shared.on_breaker_open.lock() = cb;
    }

    /// Registers a callback invoked when the seam's breaker closes after a probe succeeds.
    pub fn set_on_breaker_close(&self, cb: Option<Arc<dyn Fn() + Send + Sync>>) {
        *self.shared.on_breaker_close.lock() = cb;
    }

    pub fn reads_stopped(&self) -> bool {
        self.shared.inner.lock().reads_stopped
    }

    pub fn watches_full(&self) -> bool {
        self.shared.inner.lock().watches_full
    }

    /// The system refused a watch for lack of room (`ENOSPC`): no more are added.
    pub fn note_watches_full(&self) {
        let mut inner = self.shared.inner.lock();
        if !inner.watches_full {
            inner.watches_full = true;
            self.shared.publish(&inner, false);
            tracing::warn!("own library: the system's file watch limit is reached; no more watches");
        }
    }

    async fn acquire(&self, class: SlotClass) -> Result<OwnedSemaphorePermit, SeamError> {
        let semaphore = match class {
            SlotClass::Pass => &self.pass,
            SlotClass::Ingest => &self.ingest,
            SlotClass::Probe => &self.probe,
        };
        let mut refusals = self.shared.refusals.subscribe();
        loop {
            let _ = refusals.borrow_and_update();
            if let Some(refused) = self.shared.refusal(class) {
                return Err(refused);
            }
            tokio::select! {
                permit = Arc::clone(semaphore).acquire_owned() => {
                    return Ok(permit.expect("the seam never closes its semaphores"));
                }
                changed = refusals.changed() => {
                    changed.expect("the seam holds its sender");
                }
            }
        }
    }

    /// Acquires a slot for a placement-gate check: uses the ingest slot normally, borrows any free
    /// pass slot when ingest is held by a late call, and never uses the probe slot.
    async fn acquire_check_slot(&self) -> Result<(OwnedSemaphorePermit, SlotClass), SeamError> {
        let mut refusals = self.shared.refusals.subscribe();
        loop {
            let _ = refusals.borrow_and_update();
            let (ingest_late, pass_late) = {
                let inner = self.shared.inner.lock();
                if inner.breaker.is_some() {
                    return Err(SeamError::Wait);
                }
                (
                    inner.late_in(SlotClass::Ingest) >= INGEST_SLOTS,
                    inner.late_in(SlotClass::Pass) >= PASS_SLOTS,
                )
            };
            if ingest_late && pass_late {
                return Err(SeamError::Wait);
            }
            if !ingest_late {
                tokio::select! {
                    biased;
                    permit = Arc::clone(&self.ingest).acquire_owned() => {
                        return Ok((
                            permit.expect("the seam never closes its semaphores"),
                            SlotClass::Ingest,
                        ));
                    }
                    changed = refusals.changed() => {
                        changed.expect("the seam holds its sender");
                    }
                }
            } else {
                tokio::select! {
                    biased;
                    permit = Arc::clone(&self.pass).acquire_owned() => {
                        return Ok((
                            permit.expect("the seam never closes its semaphores"),
                            SlotClass::Pass,
                        ));
                    }
                    changed = refusals.changed() => {
                        changed.expect("the seam holds its sender");
                    }
                }
            }
        }
    }

    /// Runs `job` on a reader thread holding a slot of `class`. Each filesystem call the job
    /// makes through its [`CallCtx`] is timed against the watchdog; with `parse`, the job's time
    /// outside its calls is timed against the parse deadline, which expires the job's budget,
    /// and a job that neither returns nor calls the filesystem for one more deadline is
    /// abandoned. A late or abandoned job keeps its slot until it returns.
    pub async fn run<T, F>(&self, class: SlotClass, parse: bool, job: F) -> Result<T, SeamError>
    where
        F: FnOnce(&mut CallCtx) -> T + Send + 'static,
        T: Send + 'static,
    {
        let permit = self.acquire(class).await?;
        self.run_with_permit(permit, class, parse, job).await
    }

    async fn run_check_on<T, F>(&self, job: F) -> Result<T, SeamError>
    where
        F: FnOnce(&mut CallCtx) -> T + Send + 'static,
        T: Send + 'static,
    {
        let (permit, class) = self.acquire_check_slot().await?;
        self.run_with_permit(permit, class, false, job).await
    }

    async fn run_with_permit<T, F>(
        &self,
        permit: OwnedSemaphorePermit,
        class: SlotClass,
        parse: bool,
        job: F,
    ) -> Result<T, SeamError>
    where
        F: FnOnce(&mut CallCtx) -> T + Send + 'static,
        T: Send + 'static,
    {
        let config = self.config();
        let call = self.shared.begin();
        let (events_tx, mut events) = mpsc::unbounded_channel();
        let budget = ParseBudget::new();
        let mut ctx = CallCtx {
            fs: Arc::clone(&self.fs),
            events: events_tx,
            budget: budget.clone(),
        };
        let in_flight = InFlight(Arc::clone(&self.shared), call);
        let mut handle = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let _in_flight = in_flight;
            catch_unwind(AssertUnwindSafe(|| job(&mut ctx)))
        });
        let mut in_call: Option<(CallKind, Instant)> = None;
        let mut last_kind = CallKind::Read;
        let mut parse_left = config.parse_deadline;
        let mut parse_from = Instant::now();
        let mut expired_at: Option<Instant> = None;
        loop {
            let deadline = match in_call {
                Some((_, started)) => Some(started + config.watchdog),
                None if !parse => None,
                None => Some(match expired_at {
                    Some(at) => at + config.parse_deadline,
                    None => parse_from + parse_left,
                }),
            };
            let sleep = async move {
                match deadline {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::select! {
                biased;
                // Events before the result: a job that ended before this task woke has its calls'
                // ends counted first, each judged by the times the reader thread took.
                Some(event) = events.recv() => match event {
                    Event::Start(kind, at) => {
                        if expired_at.is_none() {
                            parse_left = parse_left.saturating_sub(parse_from.elapsed());
                        }
                        last_kind = kind;
                        in_call = Some((kind, at));
                    }
                    Event::End(at) => {
                        if let Some((kind, started)) = in_call.take()
                            && at.saturating_duration_since(started) <= config.watchdog
                        {
                            self.shared.returned_in_time(kind, class);
                        }
                        parse_from = Instant::now();
                    }
                },
                joined = &mut handle => {
                    return match joined {
                        Ok(Ok(value)) => Ok(value),
                        Ok(Err(_)) | Err(_) => Err(SeamError::Panicked),
                    };
                }
                () = sleep => {
                    if let Some((kind, _)) = in_call {
                        self.shared.late(call, class, kind);
                        self.await_late(call, handle);
                        return Err(SeamError::TimedOut { kind });
                    }
                    if expired_at.is_none() {
                        budget.expire();
                        expired_at = Some(Instant::now());
                        continue;
                    }
                    self.shared.abandoned(call, class, last_kind);
                    self.await_late(call, handle);
                    return Err(SeamError::ParseDeadline);
                }
            }
        }
    }

    fn await_late<T: Send + 'static>(
        &self,
        call: u64,
        handle: tokio::task::JoinHandle<std::thread::Result<T>>,
    ) {
        let shared = Arc::clone(&self.shared);
        tokio::spawn(async move {
            let _ = handle.await;
            shared.late_returned(call);
        });
    }

    pub async fn stat(&self, class: SlotClass, path: &LibPath) -> Result<FsStat, SeamError> {
        let path = path.clone();
        Ok(self.run(class, false, move |ctx| ctx.stat(&path)).await??)
    }

    pub async fn lstat(&self, class: SlotClass, path: &LibPath) -> Result<FsStat, SeamError> {
        let path = path.clone();
        Ok(self.run(class, false, move |ctx| ctx.lstat(&path)).await??)
    }

    pub async fn list(&self, class: SlotClass, dir: &LibPath) -> Result<Vec<FsEntry>, SeamError> {
        let dir = dir.clone();
        Ok(self.run(class, false, move |ctx| ctx.list(&dir)).await??)
    }

    pub async fn watch(&self, class: SlotClass, dir: &LibPath) -> Result<(), SeamError> {
        let dir = dir.clone();
        Ok(self.run(class, false, move |ctx| ctx.watch(&dir)).await??)
    }

    pub async fn canonical_path(
        &self,
        class: SlotClass,
        path: &LibPath,
    ) -> Result<Option<std::path::PathBuf>, SeamError> {
        let path = path.clone();
        Ok(self
            .run(class, false, move |ctx| ctx.canonical_path(&path))
            .await??)
    }

    /// The first `cap` bytes of a small file (a `.ndignore`), read in counted blocks.
    pub async fn read_small(
        &self,
        class: SlotClass,
        path: &LibPath,
        cap: usize,
    ) -> Result<Vec<u8>, SeamError> {
        let path = path.clone();
        Ok(self
            .run(class, false, move |ctx| -> io::Result<Vec<u8>> {
                let file = ctx.open(&path)?;
                let mut text = Vec::new();
                file.take(cap as u64).read_to_end(&mut text)?;
                Ok(text)
            })
            .await??)
    }

    /// Opens a file and reads its first block (the probe's read).
    pub async fn read_block(&self, class: SlotClass, path: &LibPath) -> Result<usize, SeamError> {
        let path = path.clone();
        Ok(self
            .run(class, false, move |ctx| -> io::Result<usize> {
                let mut file = ctx.open(&path)?;
                let mut block = vec![0u8; BLOCK_BYTES];
                file.read(&mut block)
            })
            .await??)
    }

    /// Gate-check `stat`: runs on the check slot (ingest, or a free pass slot when ingest is late)
    /// and executes relative to `root_dir` when backed by a real OS directory.
    pub async fn check_stat(
        &self,
        root_dir: Option<&Arc<RootDir>>,
        path: &LibPath,
    ) -> Result<FsStat, SeamError> {
        if self.fs.uses_root_dir()
            && let Some(rd) = root_dir
        {
            let rd = Arc::clone(rd);
            let rel = lib_path_to_rel(path);
            return Ok(self
                .run_check_on(move |ctx| {
                    ctx.call_rooted(CallKind::Stat, || rd.stat_at(&rel).map(file_stat_to_fs_stat))
                })
                .await??);
        }
        let path = path.clone();
        Ok(self.run_check_on(move |ctx| ctx.stat(&path)).await??)
    }

    /// Gate-check directory listing on the check slot, relative to `root_dir` on real disks.
    pub async fn check_list(
        &self,
        root_dir: Option<&Arc<RootDir>>,
        dir: &LibPath,
    ) -> Result<Vec<FsEntry>, SeamError> {
        if self.fs.uses_root_dir()
            && let Some(rd) = root_dir
        {
            let rd = Arc::clone(rd);
            let rel = lib_path_to_rel(dir);
            return Ok(self
                .run_check_on(move |ctx| {
                    ctx.call_rooted(CallKind::List, || {
                        rd.read_dir_at(&rel).map(dir_entries_to_fs_entries)
                    })
                })
                .await??);
        }
        let dir = dir.clone();
        Ok(self.run_check_on(move |ctx| ctx.list(&dir)).await??)
    }

    /// Gate-check small-file read on the check slot, relative to `root_dir` on real disks.
    pub async fn check_read_small(
        &self,
        root_dir: Option<&Arc<RootDir>>,
        path: &LibPath,
        cap: usize,
    ) -> Result<Vec<u8>, SeamError> {
        if self.fs.uses_root_dir()
            && let Some(rd) = root_dir
        {
            let rd = Arc::clone(rd);
            let rel = lib_path_to_rel(path);
            return Ok(self
                .run_check_on(move |ctx| {
                    ctx.call_rooted(CallKind::Read, || {
                        let file = rd.open_read_at(&rel)?;
                        let mut text = Vec::new();
                        file.take(cap as u64).read_to_end(&mut text)?;
                        Ok(text)
                    })
                })
                .await??);
        }
        let path = path.clone();
        Ok(self
            .run_check_on(move |ctx| -> io::Result<Vec<u8>> {
                let file = ctx.open(&path)?;
                let mut text = Vec::new();
                file.take(cap as u64).read_to_end(&mut text)?;
                Ok(text)
            })
            .await??)
    }
}

fn lib_path_to_rel(path: &LibPath) -> PathBuf {
    if path.is_root() {
        return PathBuf::from(".");
    }
    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(OsStr::from_bytes(path.as_bytes()))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(path.as_bytes()).as_ref())
    }
}

fn file_stat_to_fs_stat(stat: FileStat) -> FsStat {
    let kind = match stat.kind {
        EntryKind::File => FsKind::File,
        EntryKind::Dir => FsKind::Dir,
        EntryKind::Symlink => FsKind::Symlink,
        EntryKind::Other => FsKind::Other,
    };
    let (dev, ino) = stat.id.map_or((0, 0), |id| (id.dev, id.ino));
    FsStat {
        kind,
        size: stat.size,
        mtime_ns: stat.mtime_ns,
        ctime_ns: stat.ctime_ns,
        birth_ns: None,
        dev,
        ino,
    }
}

fn dir_entries_to_fs_entries(entries: Vec<DirEntryInfo>) -> Vec<FsEntry> {
    entries
        .into_iter()
        .map(|entry| FsEntry {
            name: LibPath::from_os(&entry.name),
            kind: entry.kind.map(|k| match k {
                EntryKind::File => FsKind::File,
                EntryKind::Dir => FsKind::Dir,
                EntryKind::Symlink => FsKind::Symlink,
                EntryKind::Other => FsKind::Other,
            }),
            stat: None,
        })
        .collect()
}

/// Whether an error says nothing is at the path (as opposed to "cannot tell").
pub fn is_not_found(error: &SeamError) -> bool {
    matches!(error, SeamError::Io(io) if matches!(
        io.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    ))
}

#[cfg(test)]
#[path = "seam_tests.rs"]
mod tests;
