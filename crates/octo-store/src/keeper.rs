//! The keeper thread: it opens the store, proves every heartbeat that this server still holds it, and closes it.
//!
//! One attempt: clean leftover names, read the mount table, judge any owner file (a counter that does not move for
//! two and a half heartbeats is a stopped server's, taken over by a rename and a read back), take the lock, keep an
//! owner file when the folder needs one (created, then checked three intervals before the open), learn the live
//! generation, copy it to a new one first when a take-over calls for it, open SQLite, and run the session until it
//! closes, is taken over or turns out damaged.

use std::collections::HashMap;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::Duration;

use rusqlite::InterruptHandle;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::class::{FsClass, classify, parse_mountinfo};
use crate::conn::{self, OpenFail};
use crate::generation::{self, CopyEnd, Copying};
use crate::holder::{Holder, describe_bytes, mark};
use crate::host::{LockTry, StoreHost};
use crate::pool::Pool;
use crate::store::{DEFAULT_VFS, LockKind, SessionHandle, Shared, StoreError, StoreState};
use crate::ticker::Waited;
use crate::writer;

/// One heartbeat interval, in ticker units.
const INTERVAL_HALVES: u32 = 2;
/// How long an owner file's counter is watched before it is judged.
const WATCH_HALVES: u32 = 5;
/// How many intervals a new owner file is checked before the open.
const CREATE_INTERVALS: usize = 3;
/// How often a store that needs a person looks at its flags again, and the pause after a copy found the disk full.
pub(crate) const PARK_HALVES: u32 = 60;

type ProbeJob = Box<dyn FnOnce(&dyn StoreHost) + Send>;

/// One thread that makes the keeper's file calls, so a folder that stops answering holds that thread and not the
/// keeper.
pub(crate) struct Prober {
    jobs: mpsc::Sender<ProbeJob>,
    busy: Arc<AtomicBool>,
}

impl Prober {
    pub(crate) fn start(host: Arc<dyn StoreHost>) -> io::Result<Prober> {
        let (jobs, inbox) = mpsc::channel::<ProbeJob>();
        std::thread::Builder::new()
            .name("octo-store-probe".to_string())
            .spawn(move || {
                for job in inbox {
                    job(&*host);
                }
            })?;
        Ok(Prober {
            jobs,
            busy: Arc::new(AtomicBool::new(false)),
        })
    }
}

/// How the store is held in one session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Plan {
    Ofd,
    OfdWithOwner,
    OwnerOnly,
    Plain,
}

impl Plan {
    fn owner_file(self) -> bool {
        matches!(self, Plan::OfdWithOwner | Plan::OwnerOnly)
    }

    fn single(self) -> bool {
        self == Plan::OwnerOnly
    }

    fn lock_kind(self) -> LockKind {
        match self {
            Plan::Ofd => LockKind::Ofd,
            Plan::OfdWithOwner => LockKind::OfdWithOwnerFile,
            Plan::OwnerOnly => LockKind::OwnerFileOnly,
            Plan::Plain => LockKind::Plain,
        }
    }

    fn vfs(self) -> Option<&'static str> {
        if !cfg!(unix) {
            return None;
        }
        match self {
            Plan::Plain => None,
            Plan::OwnerOnly => Some("unix-none"),
            Plan::Ofd | Plan::OfdWithOwner => Some("unix-excl"),
        }
    }
}

enum Attempt {
    Ended(Ended),
    Held(String),
    Retry,
    Failed(String),
    Stopped(StoreState),
}

impl Attempt {
    fn describe(&self) -> String {
        match self {
            Attempt::Held(holder) => format!("library database is in use by {holder}"),
            Attempt::Retry => {
                "another server began opening the library database at the same time".to_string()
            }
            Attempt::Failed(error) => error.clone(),
            Attempt::Stopped(state) => state.describe(),
            Attempt::Ended(_) => "library database closed".to_string(),
        }
    }
}

enum Ended {
    Closing,
    Fenced,
    Corrupt(String),
}

type Rebuild = oneshot::Sender<Result<(), StoreError>>;

/// A running session.
struct Live {
    pool: Option<Arc<Pool>>,
    interrupt: InterruptHandle,
    ending: Arc<AtomicBool>,
    cancel: CancellationToken,
    done: mpsc::Receiver<()>,
    join: Option<JoinHandle<()>>,
}

struct Keeper {
    shared: Arc<Shared>,
    prober: Prober,
    lock_busy: Arc<AtomicBool>,
    /// Leftover take-over names of other servers, with the boot time each was first seen.
    seen_leftovers: HashMap<String, u64>,
    holder: Holder,
    asides: u64,
    note: Option<String>,
    /// Boot time of the last look that found this server's new owner file still ours, taken before that read.
    proved_ms: u64,
    /// A take-over happened, or another server's take-over aside was found, and no copy has been accepted since.
    owes_copy: bool,
    /// Asides of this server's take-overs, kept as their sign until a copy is accepted.
    taken: Vec<PathBuf>,
    /// Copies tried since the copy was owed.
    copy_attempts: u32,
    /// The generation this server opened last.
    live_gen: u64,
    /// The last attempt found the disk full: the next pause is `PARK_HALVES` long.
    park_next: bool,
}

pub(crate) fn run(shared: Arc<Shared>, prober: Prober) {
    let identity = shared.host.identity();
    let holder = Holder {
        host: identity.host,
        boot_id: identity.boot_id,
        instance: shared.instance.clone(),
        pid: identity.pid,
        start_ticks: identity.start_ticks,
        beat: 0,
    };
    let mut keeper = Keeper {
        shared,
        prober,
        lock_busy: Arc::new(AtomicBool::new(false)),
        seen_leftovers: HashMap::new(),
        holder,
        asides: 0,
        note: None,
        proved_ms: 0,
        owes_copy: false,
        taken: Vec::new(),
        copy_attempts: 0,
        live_gen: 0,
        park_next: false,
    };
    keeper.run();
}

impl Keeper {
    fn run(&mut self) {
        loop {
            if self.shared.closing() {
                break;
            }
            let mut rebuild = self.shared.flags.lock().rebuild.take();
            let outcome = self.attempt(&mut rebuild);
            if let Some(reply) = rebuild.take() {
                let _ = reply.send(Err(StoreError::Refused(format!(
                    "the library database was not rebuilt: {}",
                    outcome.describe()
                ))));
            }
            match outcome {
                Attempt::Ended(Ended::Closing) => break,
                Attempt::Ended(Ended::Fenced) | Attempt::Retry => {}
                Attempt::Ended(Ended::Corrupt(detail)) => {
                    self.stop_in(StoreState::Corrupt { detail });
                    continue;
                }
                Attempt::Held(holder) => {
                    self.shared.status.lock().holder = Some(holder.clone());
                    self.shared.set_state(StoreState::Held { holder });
                }
                Attempt::Failed(error) => {
                    warn!("library database could not be opened: {error}");
                    self.shared.status.lock().last_error = Some(error.clone());
                    self.shared.set_state(StoreState::Failed { error });
                }
                Attempt::Stopped(state) => {
                    self.stop_in(state);
                    continue;
                }
            }
            self.pause();
        }
        self.shared.lease.end();
        self.shared.status.lock().lock = LockKind::NotHeld;
        self.shared.set_state(StoreState::Closed);
    }

    fn watchdog(&self) -> Duration {
        Duration::from_millis(self.shared.times.watchdog_ms.max(1))
    }

    fn close_bound(&self) -> Duration {
        Duration::from_millis(
            self.shared
                .times
                .watchdog_ms
                .min(self.shared.times.close_grace_ms)
                .max(1),
        )
    }

    /// Waits between attempts, or not at all after a retry was asked for. After a full disk the wait is
    /// `PARK_HALVES`.
    fn pause(&mut self) {
        let halves = if std::mem::take(&mut self.park_next) {
            PARK_HALVES
        } else {
            INTERVAL_HALVES
        };
        if !self.shared.closing() && !self.take_retry() {
            self.shared.ticker.wait(halves);
        }
        self.take_retry();
    }

    fn take_retry(&self) -> bool {
        std::mem::take(&mut self.shared.flags.lock().retry)
    }

    /// Stays in a state that needs a person until a retry, a rebuild or the close.
    fn stop_in(&mut self, state: StoreState) {
        self.shared.status.lock().last_error = Some(state.describe());
        self.shared.set_state(state);
        loop {
            {
                let mut flags = self.shared.flags.lock();
                if flags.closing || flags.rebuild.is_some() || std::mem::take(&mut flags.retry) {
                    return;
                }
            }
            self.shared.ticker.wait(PARK_HALVES);
        }
    }

    /// Waits the full `halves`: a wake ends it early only for the close. False when closing.
    fn wait_full(&self, halves: u32) -> bool {
        loop {
            let waited = self.shared.ticker.wait(halves);
            if self.shared.closing() {
                return false;
            }
            if waited == Waited::Elapsed {
                return true;
            }
        }
    }

    /// Runs `f` on the probe thread, waiting at most `within` (less while closing). None when it did not answer, or
    /// when an earlier call has still not answered.
    fn ask<T: Send + 'static>(
        &self,
        within: Duration,
        f: impl FnOnce(&dyn StoreHost) -> T + Send + 'static,
    ) -> Option<T> {
        if self.prober.busy.swap(true, Ordering::SeqCst) {
            return None;
        }
        let (reply, answer) = mpsc::channel::<Option<T>>();
        let abort = reply.clone();
        // The close's way to end this wait is in place before the job can start, so a close that comes while the
        // job runs always ends the wait at once.
        *self.shared.abort_wait.lock() = Some(Box::new(move || {
            let _ = abort.send(None);
        }));
        let busy = Arc::clone(&self.prober.busy);
        let job: ProbeJob = Box::new(move |host| {
            let value = f(host);
            busy.store(false, Ordering::SeqCst);
            let _ = reply.send(Some(value));
        });
        if self.prober.jobs.send(job).is_err() {
            self.prober.busy.store(false, Ordering::SeqCst);
            self.shared.abort_wait.lock().take();
            return None;
        }
        let within = if self.shared.closing() {
            within.min(self.close_bound())
        } else {
            within
        };
        let value = answer.recv_timeout(within).ok().flatten();
        self.shared.abort_wait.lock().take();
        value
    }

    fn fs_within<T: Send + 'static>(
        &self,
        within: Duration,
        f: impl FnOnce(&dyn StoreHost) -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        self.ask(within, f).unwrap_or_else(|| {
            Err(io::Error::new(
                ErrorKind::TimedOut,
                format!(
                    "the library folder did not answer within {} ms",
                    within.as_millis()
                ),
            ))
        })
    }

    fn fs<T: Send + 'static>(
        &self,
        f: impl FnOnce(&dyn StoreHost) -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        self.fs_within(self.watchdog(), f)
    }

    fn is_ours(&self, bytes: &[u8]) -> bool {
        Holder::parse(&String::from_utf8_lossy(bytes)).is_some_and(|h| h.instance == self.holder.instance)
    }

    fn read_owner(&self) -> Result<Option<Vec<u8>>, Attempt> {
        let path = self.shared.owner_path.clone();
        match self.fs(move |host| host.read(&path)) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Attempt::Failed(format!(
                "could not read {}: {e}",
                self.shared.owner_path.display()
            ))),
        }
    }

    fn attempt(&mut self, rebuild: &mut Option<Rebuild>) -> Attempt {
        let (class, fs_type) = self.class_now();
        {
            let mut status = self.shared.status.lock();
            status.fs_class = Some(class);
            status.fs_type = fs_type;
        }
        self.clean_leftovers(None);
        match self.judge_owner() {
            Ok(None) => {}
            Ok(Some(holder)) => return Attempt::Held(holder),
            Err(stop) => return stop,
        }
        let (plan, mut lock) = match self.take_lock() {
            LockTry::Locked(handle) => {
                // On a network folder another server may mount the share without locks, so it is told by the owner
                // file even while this server's lock holds. A take-over of an owner file needs one on any folder: the
                // stopped server kept the store by that file, not by this lock, so only a new generation fences it.
                let plan = if class == FsClass::Local && !self.owes_copy {
                    Plan::Ofd
                } else {
                    Plan::OfdWithOwner
                };
                (plan, Some(handle))
            }
            LockTry::NotLinux => {
                let mut status = self.shared.status.lock();
                status.fs_class = None;
                status.fs_type = String::new();
                (Plan::Plain, None)
            }
            LockTry::Unsupported(why) => {
                self.note = Some(format!(
                    "the lock did not work ({why}); an owner file and one connection keep the store"
                ));
                (Plan::OwnerOnly, None)
            }
            LockTry::Held => return Attempt::Held(self.lock_holder()),
            LockTry::Failed(e) => {
                return Attempt::Failed(format!("could not lock {}: {e}", self.shared.lock_path.display()));
            }
        };
        // Every open that the owner file keeps makes new generations; a local folder kept by its lock, where no owner
        // file was taken over, makes none. Every plan opens the generation `library.gen` names.
        let generations = plan.owner_file();
        if !generations {
            self.forget_take_over();
        }
        self.holder.beat = 0;
        let record = self.holder.record();
        if let Some(handle) = lock.as_mut()
            && let Err(e) = handle.write_record(record.as_bytes())
        {
            return Attempt::Failed(format!(
                "could not write {}: {e}",
                self.shared.lock_path.display()
            ));
        }
        if plan.owner_file()
            && let Err(stop) = self.create_owner()
        {
            return stop;
        }
        let (mut live, missing) = match self.live_generation() {
            Ok(found) => found,
            Err(e) => {
                if plan.owner_file() {
                    self.remove_owner_if_ours(self.watchdog());
                }
                return Attempt::Failed(format!(
                    "could not learn which generation of the library database is live: {e}"
                ));
            }
        };
        let mut checked = false;
        if let Some(detail) = missing.clone()
            && rebuild.is_none()
        {
            // A recorded generation whose file is gone waits for a person: a retry looks again, a rebuild makes a
            // fresh file under the recorded name. It never falls back to an older file or the plain name.
            if plan.owner_file() {
                self.remove_owner_if_ours(self.watchdog());
            }
            return Attempt::Stopped(StoreState::Corrupt { detail });
        }
        if rebuild.is_some() && missing.is_some() {
            self.note = Some(format!(
                "a fresh library database was made as {}, the generation {} names",
                self.shared.names.file(live),
                self.shared.names.gen_file()
            ));
            // A fresh file has no writer left over from before, so it owes no copy.
            self.forget_take_over();
        } else if rebuild.is_some() {
            match self.move_damaged(live) {
                Ok(aside) => {
                    self.note = Some(format!("the damaged library database was moved to {aside}"));
                    // A fresh file has no writer left over from before, so it owes no copy.
                    self.forget_take_over();
                }
                Err(e) => {
                    if plan.owner_file() {
                        self.remove_owner_if_ours(self.watchdog());
                    }
                    return Attempt::Failed(format!(
                        "could not move the damaged library database aside: {e}"
                    ));
                }
            }
        } else if generations && self.owes_copy {
            match self.copy_generation(plan, live) {
                Ok(copied) => {
                    // A new generation has just passed `quick_check` in `check_copy`; the open does not run it again.
                    checked = copied != live;
                    live = copied;
                }
                Err(stop) => {
                    let within = if self.shared.closing() {
                        self.close_bound()
                    } else {
                        self.watchdog()
                    };
                    self.remove_owner_if_ours(within);
                    return stop;
                }
            }
        }
        self.live_gen = live;
        let session = match self.start_session(plan, live, checked) {
            Ok(session) => session,
            Err(fail) => {
                if plan.owner_file() {
                    self.remove_owner_if_ours(self.watchdog());
                }
                return match fail {
                    OpenFail::Corrupt(detail) => Attempt::Stopped(StoreState::Corrupt { detail }),
                    OpenFail::TooNew {
                        file_version,
                        min_reader_version,
                    } => Attempt::Stopped(StoreState::TooNew {
                        file_version,
                        min_reader_version,
                    }),
                    OpenFail::Failed(error) => Attempt::Failed(error),
                };
            }
        };
        if let Some(reply) = rebuild.take() {
            let _ = reply.send(Ok(()));
        }
        let ended = self.run_session(plan.owner_file());
        self.end_session(session, plan.owner_file());
        drop(lock);
        Attempt::Ended(ended)
    }

    /// The folder's class, `HostLocal` when the mount table cannot be read or does not answer.
    fn class_now(&self) -> (FsClass, String) {
        let folder = self.shared.folder.clone();
        let answer = self.ask(self.watchdog(), move |host| {
            let text = host.mountinfo().ok()?;
            let canonical = host.canonical(&folder).ok()?;
            let mounts = parse_mountinfo(&text);
            Some(classify(&mounts, &canonical.to_string_lossy(), &|p: &str| {
                host.visible(p)
            }))
        });
        answer
            .flatten()
            .unwrap_or_else(|| (FsClass::HostLocal, "unknown".to_string()))
    }

    /// None when no live server holds the owner file (there is none, or it was a stopped server's and is gone now);
    /// the holder when one does.
    fn judge_owner(&mut self) -> Result<Option<String>, Attempt> {
        let Some(first) = self.read_owner()? else {
            return Ok(None);
        };
        if !self.wait_full(WATCH_HALVES) {
            return Err(Attempt::Ended(Ended::Closing));
        }
        let Some(second) = self.read_owner()? else {
            // The owner file went while it was watched: another server may have taken it over and stopped before it
            // copied, so a copy is owed before this server writes.
            self.owes_copy = true;
            return Ok(None);
        };
        if mark(&first) != mark(&second) {
            return Ok(Some(describe_bytes(&second)));
        }
        self.take_over(&second)
    }

    /// Moves a stopped server's owner file aside and reads it back. The file judged is removed; any other (a newer
    /// owner) is put back and answers held.
    fn take_over(&mut self, judged: &[u8]) -> Result<Option<String>, Attempt> {
        self.asides += 1;
        let aside = self.shared.folder.join(format!(
            "{}.{}.{}",
            self.shared.owner_name, self.holder.instance, self.asides
        ));
        let (from, to) = (self.shared.owner_path.clone(), aside.clone());
        match self.fs(move |host| host.rename(&from, &to)) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {
                // Another server's take-over moved the file first; it may stop before it copies, so this server owes
                // the copy.
                self.owes_copy = true;
                return Ok(None);
            }
            Err(e) => {
                return Err(Attempt::Failed(format!(
                    "could not move aside the owner file of a stopped server: {e}"
                )));
            }
        }
        let path = aside.clone();
        let got = self.fs(move |host| host.read(&path));
        if let Ok(bytes) = &got
            && mark(bytes) == mark(judged)
        {
            // The aside stays until a copy is accepted, or until this attempt's plan makes no generations: until then
            // it tells any server that opens the store that a stopped server may still write the live generation.
            self.taken.push(aside);
            self.owes_copy = true;
            info!(
                "the library database's last holder, {}, stopped; taking it over",
                describe_bytes(judged)
            );
            return Ok(None);
        }
        let holder = got
            .as_deref()
            .map(describe_bytes)
            .unwrap_or_else(|_| "another server".to_string());
        Ok(Some(self.put_back(&aside, holder)))
    }

    fn put_back(&self, aside: &Path, holder: String) -> String {
        let (from, to) = (aside.to_path_buf(), self.shared.owner_path.clone());
        let answer = match self.fs(move |host| host.link(&from, &to)) {
            Ok(()) => holder,
            Err(e) if e.kind() == ErrorKind::AlreadyExists => match self.read_owner() {
                Ok(Some(bytes)) => describe_bytes(&bytes),
                _ => holder,
            },
            Err(e) => {
                warn!("could not put back the owner file of {holder}: {e}; removing it");
                holder
            }
        };
        let path = aside.to_path_buf();
        if let Err(e) = self.fs(move |host| host.remove(&path))
            && e.kind() != ErrorKind::NotFound
        {
            warn!("could not remove {}: {e}", aside.display());
        }
        answer
    }

    fn take_lock(&self) -> LockTry {
        if self.lock_busy.swap(true, Ordering::SeqCst) {
            return LockTry::Unsupported("an earlier lock request has not answered".to_string());
        }
        let (reply, answer) = mpsc::channel::<LockTry>();
        let abort = reply.clone();
        let host = Arc::clone(&self.shared.host);
        let path = self.shared.lock_path.clone();
        let busy = Arc::clone(&self.lock_busy);
        let spawned = std::thread::Builder::new()
            .name("octo-store-lock".to_string())
            .spawn(move || {
                let value = host.try_lock(&path);
                busy.store(false, Ordering::SeqCst);
                // A lock that comes back after the wait ended is dropped here, which releases it.
                let _ = reply.send(value);
            });
        if let Err(e) = spawned {
            self.lock_busy.store(false, Ordering::SeqCst);
            return LockTry::Failed(e);
        }
        *self.shared.abort_wait.lock() = Some(Box::new(move || {
            let _ = abort.send(LockTry::Failed(io::Error::other(
                "the library database is closing",
            )));
        }));
        if self.shared.closing() {
            self.shared.abort_wait.lock().take();
            return LockTry::Failed(io::Error::other("the library database is closing"));
        }
        let deadline = self.shared.times.lock_deadline_ms;
        let value = answer
            .recv_timeout(Duration::from_millis(deadline))
            .unwrap_or_else(|_| {
                LockTry::Unsupported(format!("the lock did not answer within {deadline} ms"))
            });
        self.shared.abort_wait.lock().take();
        value
    }

    /// The holder the lock file names.
    fn lock_holder(&self) -> String {
        let path = self.shared.lock_path.clone();
        match self.fs(move |host| host.read(&path)) {
            Ok(bytes) => describe_bytes(&bytes),
            Err(_) => "another server".to_string(),
        }
    }

    /// Creates this server's owner file, then checks it is still ours, and raises its counter, at each of three
    /// intervals.
    fn create_owner(&mut self) -> Result<(), Attempt> {
        let (path, record) = (self.shared.owner_path.clone(), self.holder.record());
        match self.fs(move |host| host.create_new(&path, record.as_bytes())) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::AlreadyExists => return Err(Attempt::Retry),
            Err(e) => {
                return Err(Attempt::Failed(format!(
                    "could not create {}: {e}",
                    self.shared.owner_path.display()
                )));
            }
        }
        for _ in 0..CREATE_INTERVALS {
            if !self.wait_full(INTERVAL_HALVES) {
                self.remove_owner_if_ours(self.close_bound());
                return Err(Attempt::Ended(Ended::Closing));
            }
            let looked = self.shared.host.boot_ms();
            match self.read_owner() {
                Ok(Some(bytes)) if self.is_ours(&bytes) => {
                    self.holder.beat += 1;
                    let (path, record) = (self.shared.owner_path.clone(), self.holder.record());
                    if let Err(e) = self.fs(move |host| host.overwrite(&path, record.as_bytes())) {
                        self.remove_owner_if_ours(self.watchdog());
                        return Err(Attempt::Failed(format!(
                            "could not update {}: {e}",
                            self.shared.owner_path.display()
                        )));
                    }
                    self.proved_ms = looked;
                }
                Ok(Some(bytes)) => return Err(Attempt::Held(describe_bytes(&bytes))),
                Ok(None) => return Err(Attempt::Retry),
                Err(stop) => {
                    self.remove_owner_if_ours(self.watchdog());
                    return Err(stop);
                }
            }
        }
        Ok(())
    }

    fn remove_owner_if_ours(&self, within: Duration) {
        let path = self.shared.owner_path.clone();
        if let Ok(bytes) = self.fs_within(within, move |host| host.read(&path))
            && self.is_ours(&bytes)
        {
            let path = self.shared.owner_path.clone();
            if let Err(e) = self.fs_within(within, move |host| host.remove(&path)) {
                warn!("could not remove {}: {e}", self.shared.owner_path.display());
            }
        }
    }

    /// Removes leftover names. A take-over aside goes at once when it is ours, and once it has stayed a full
    /// heartbeat interval on the boot clock when it is another server's (a live take-over keeps its name for
    /// milliseconds). Before this server holds the store (`live` None), another server's aside is a sign that a
    /// stopped server may still write the live generation: it stays, and this server owes a copy before it writes
    /// (an attempt whose plan makes no generations forgets that again). While this server holds generation `live`,
    /// older generations, and unfinished copies and generation records, go by the same rule as asides. With no
    /// `library.gen` the live generation is 0, so no numbered file counts as older and none is removed.
    fn clean_leftovers(&mut self, live: Option<u64>) {
        let folder = self.shared.folder.clone();
        let Ok(names) = self.fs(move |host| host.list(&folder)) else {
            return;
        };
        let now = self.shared.host.boot_ms();
        let prefix = format!("{}.", self.shared.owner_name);
        let own = format!("{prefix}{}.", self.holder.instance);
        let gens = self.shared.names.clone();
        let mut seen = HashMap::new();
        for name in names {
            let first = self.seen_leftovers.get(&name).copied();
            let stale = first.is_some_and(|at| now.saturating_sub(at) >= self.shared.times.heartbeat_ms);
            let path = self.shared.folder.join(&name);
            let remove = if name.starts_with(&prefix) {
                if live.is_none() {
                    if self.taken.contains(&path) {
                        false
                    } else if name.starts_with(&own) {
                        true
                    } else {
                        self.owes_copy = true;
                        false
                    }
                } else {
                    name.starts_with(&own) || stale
                }
            } else if let Some(live) = live {
                if gens
                    .generation_of(&name)
                    .is_some_and(|generation| generation < live)
                {
                    stale
                } else if let Some((_, instance)) = gens.copy_temp_of(&name) {
                    instance == self.holder.instance || stale
                } else if let Some(instance) = gens.gen_temp_of(&name) {
                    instance == self.holder.instance || stale
                } else {
                    continue;
                }
            } else {
                continue;
            };
            if remove {
                if let Err(e) = self.fs(move |host| host.remove(&path))
                    && e.kind() != ErrorKind::NotFound
                {
                    warn!("could not remove the leftover {name}: {e}");
                    seen.insert(name, first.unwrap_or(now));
                }
            } else {
                seen.insert(name, first.unwrap_or(now));
            }
        }
        self.seen_leftovers = seen;
    }

    /// Drops what a take-over left for a copy: the asides kept as its sign, and the copy owed.
    fn forget_take_over(&mut self) {
        for aside in std::mem::take(&mut self.taken) {
            let path = aside.clone();
            if let Err(e) = self.fs(move |host| host.remove(&path))
                && e.kind() != ErrorKind::NotFound
            {
                warn!("could not remove {}: {e}", aside.display());
            }
        }
        self.owes_copy = false;
        self.copy_attempts = 0;
    }

    /// The live generation, with a line when the file it names is missing. With no `library.gen` it is 0 whatever
    /// numbered files the folder holds: a numbered name is trusted only beside a record this program wrote. With a
    /// record it is the higher of the recorded number and the highest finished generation file. A recorded
    /// generation whose file is missing is never a reason to open an older file or the plain name.
    fn live_generation(&self) -> io::Result<(u64, Option<String>)> {
        let folder = self.shared.folder.clone();
        let names = self.shared.names.clone();
        self.fs(move |host| {
            let recorded = generation::recorded(host, &folder, &names)?;
            let listing = host.list(&folder)?;
            let live = generation::live(&names, recorded, &listing);
            let missing =
                (live > 0 && !listing.iter().any(|name| names.finished(name) == Some(live))).then(|| {
                    format!(
                        "{} names generation {live}, but {} is missing",
                        names.gen_file(),
                        names.file(live)
                    )
                });
            Ok((live, missing))
        })
    }

    /// The marks of `db` and its write-ahead log, as a failed attempt when the folder does not answer.
    fn marks(&self, db: &Path) -> Result<generation::Marks, Attempt> {
        let path = db.to_path_buf();
        self.fs(move |host| generation::marks(host, &path))
            .map_err(|e| Attempt::Failed(format!("could not look at {}: {e}", db.display())))
    }

    /// Copies generation `from` to a new generation while this server keeps proving it holds the store, checks the
    /// copy, names it, and answers its number. A copy that is not accepted is a failed attempt, which the keeper's
    /// loop tries again; a damaged copy of a source that did not change means the source is damaged.
    fn copy_generation(&mut self, plan: Plan, from: u64) -> Result<u64, Attempt> {
        let names = self.shared.names.clone();
        let source = self.shared.generation_path(from);
        let look = source.clone();
        let there = self
            .fs(move |host| host.exists(&look))
            .map_err(|e| Attempt::Failed(format!("could not look for {}: {e}", source.display())))?;
        if !there {
            if from > 0 {
                return Err(Attempt::Failed(format!(
                    "generation {from} of the library database ({}) is missing",
                    source.display()
                )));
            }
            // A library never written holds nothing a stopped server could still write to.
            self.forget_take_over();
            return Ok(from);
        }
        self.copy_attempts += 1;
        let note = format!(
            "Copying the library to a new generation (attempt {})",
            self.copy_attempts
        );
        info!("{note}");
        self.shared.status.lock().note = Some(note.clone());
        // A finished copy is trusted only beside a record this program wrote, so the record names the source before
        // the first copy is made; the switch to the copy comes only after its check.
        let (folder, gen_names) = (self.shared.folder.clone(), names.clone());
        let has_record = self
            .fs(move |host| generation::recorded(host, &folder, &gen_names))
            .map_err(|e| Attempt::Failed(format!("could not read {}: {e}", names.gen_file())))?
            .is_some();
        if !has_record {
            self.write_generation(from).map_err(|e| {
                Attempt::Failed(format!(
                    "could not record generation {from} in {}: {e}",
                    names.gen_file()
                ))
            })?;
        }
        let to = self.clear_copies().map_err(|e| {
            Attempt::Failed(format!(
                "could not clear unfinished copies of the library database: {e}"
            ))
        })?;
        let temp = self
            .shared
            .folder
            .join(names.copy_temp(to, &self.holder.instance));
        let mut copying = match Copying::open(&source, &temp, plan.vfs(), plan.single()) {
            Ok(copying) => copying,
            Err(e) => {
                self.remove_copy(&temp);
                // The source's first read found it damaged: retrying cannot help, and only `Corrupt` lets a rebuild
                // run.
                if generation::is_corrupt(&e) {
                    return Err(Attempt::Stopped(StoreState::Corrupt {
                        detail: e.to_string(),
                    }));
                }
                return Err(Attempt::Failed(format!(
                    "could not begin a copy of the library database: {e}"
                )));
            }
        };
        let before = match self.marks(&source) {
            Ok(before) => before,
            Err(stop) => {
                drop(copying);
                self.remove_copy(&temp);
                return Err(stop);
            }
        };
        let host = Arc::clone(&self.shared.host);
        let (pages, interval) = (self.shared.copy_step_pages, self.shared.times.heartbeat_ms);
        let ended = copying.run(pages, &*host, interval, &mut || self.copy_beat());
        let after = self.marks(&source);
        drop(copying);
        let unchanged = after.as_ref().is_ok_and(|after| *after == before);
        let failed = match ended {
            CopyEnd::Done if unchanged => None,
            CopyEnd::Done => Some(match after {
                Err(stop) => stop,
                Ok(_) => Attempt::Failed("the library database changed while it was copied".to_string()),
            }),
            CopyEnd::Stopped(stop) => Some(stop),
            CopyEnd::Busy => Some(Attempt::Failed(
                "the library database was busy while it was copied".to_string(),
            )),
            CopyEnd::Sql(e) if generation::is_corrupt(&e) && unchanged => {
                Some(Attempt::Stopped(StoreState::Corrupt {
                    detail: e.to_string(),
                }))
            }
            CopyEnd::Sql(e) if generation::is_full(&e) => Some(self.copy_found_disk_full(&source, &note)),
            CopyEnd::Sql(e) => Some(Attempt::Failed(format!(
                "could not copy the library database: {e}"
            ))),
        };
        if let Some(stop) = failed {
            self.remove_copy(&temp);
            return Err(stop);
        }
        if let Err(fail) = conn::check_copy(&temp, plan.vfs(), plan.single()) {
            self.remove_copy(&temp);
            return Err(match fail {
                OpenFail::Corrupt(detail) => Attempt::Stopped(StoreState::Corrupt { detail }),
                OpenFail::Failed(error) => Attempt::Failed(format!("could not check the copy: {error}")),
                OpenFail::TooNew { .. } => Attempt::Failed("could not check the copy".to_string()),
            });
        }
        if let Err(stop) = self.copy_beat() {
            self.remove_copy(&temp);
            return Err(stop);
        }
        let finished = self.shared.generation_path(to);
        let (from_path, to_path, folder) = (temp.clone(), finished.clone(), self.shared.folder.clone());
        if let Err(e) = self.fs(move |host| {
            host.rename(&from_path, &to_path)?;
            host.sync_dir(&folder)
        }) {
            self.remove_copy(&temp);
            return Err(Attempt::Failed(format!(
                "could not name the copy {}: {e}",
                finished.display()
            )));
        }
        // Clears anything SQLite left beside the temporary name.
        self.remove_copy(&temp);
        if let Err(e) = self.write_generation(to) {
            warn!(
                "could not record generation {to} in {}: {e}; its finished file keeps it live",
                names.gen_file()
            );
        }
        self.forget_take_over();
        info!(
            "the library database is now generation {to} ({})",
            finished.display()
        );
        Ok(to)
    }

    /// A copy that filled the disk: the note names the space the copy needs (the source and its write-ahead log),
    /// and the keeper waits `PARK_HALVES` before the next attempt instead of one interval, so a full disk does not
    /// turn into a loop of writes.
    fn copy_found_disk_full(&mut self, source: &Path, note: &str) -> Attempt {
        let (db, wal) = (source.to_path_buf(), generation::companion(source, "-wal"));
        let need = self
            .ask(self.watchdog(), move |host| {
                host.size(&db).unwrap_or(0) + host.size(&wal).unwrap_or(0)
            })
            .unwrap_or(0);
        let line = format!(
            "the disk is full: copying the library database needs about {} MB free beside it",
            need.div_ceil(1_048_576).max(1)
        );
        self.shared.status.lock().note = Some(format!("{note}: {line}"));
        self.park_next = true;
        Attempt::Failed(line)
    }

    /// One heartbeat during a copy: our owner file raises its counter; another server's file, or none, means the
    /// store was taken over. The copy also stops when this server has not proved it holds the store for two
    /// intervals, or the store is closing.
    fn copy_beat(&mut self) -> Result<(), Attempt> {
        if self.shared.closing() {
            return Err(Attempt::Ended(Ended::Closing));
        }
        let looked = self.shared.host.boot_ms();
        match self.read_owner() {
            Ok(Some(bytes)) if self.is_ours(&bytes) => {
                self.holder.beat += 1;
                let (path, record) = (self.shared.owner_path.clone(), self.holder.record());
                if self
                    .fs(move |host| host.overwrite(&path, record.as_bytes()))
                    .is_ok()
                {
                    self.proved_ms = looked;
                }
            }
            Ok(Some(bytes)) => return Err(Attempt::Held(describe_bytes(&bytes))),
            Ok(None) => return Err(Attempt::Retry),
            Err(_) => {}
        }
        let limit = self.shared.times.heartbeat_ms.saturating_mul(2);
        if self.shared.host.boot_ms().saturating_sub(self.proved_ms) > limit {
            return Err(Attempt::Failed(
                "this server could not prove it still holds the library database while copying it"
                    .to_string(),
            ));
        }
        Ok(())
    }

    /// Removes every unfinished copy and generation record (a stopped copier's, or this server's from an earlier
    /// attempt) and answers the number for a new generation: one above every generation still named in the folder.
    fn clear_copies(&self) -> io::Result<u64> {
        let folder = self.shared.folder.clone();
        let names = self.shared.names.clone();
        self.fs(move |host| {
            for name in host.list(&folder)? {
                if names.copy_temp_of(&name).is_some() || names.gen_temp_of(&name).is_some() {
                    // One that cannot be removed keeps its number taken, and the new generation goes above it.
                    let _ = host.remove(&folder.join(&name));
                }
            }
            let recorded = generation::recorded(host, &folder, &names)?;
            Ok(generation::next(&names, recorded, &host.list(&folder)?))
        })
    }

    /// Removes this server's copy under its temporary name, and the files SQLite keeps beside it.
    fn remove_copy(&self, temp: &Path) {
        let path = temp.to_path_buf();
        let result = self.fs(move |host| {
            for end in std::iter::once("").chain(generation::COMPANIONS) {
                match host.remove(&generation::companion(&path, end)) {
                    Ok(()) => {}
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        });
        if let Err(e) = result {
            warn!("could not remove the unfinished copy {}: {e}", temp.display());
        }
    }

    /// Records `generation` in `library.gen`: a temporary file written and synced, renamed over it, then the folder
    /// synced.
    fn write_generation(&self, generation: u64) -> io::Result<()> {
        let folder = self.shared.folder.clone();
        let temp = folder.join(self.shared.names.gen_temp(&self.holder.instance));
        let path = folder.join(self.shared.names.gen_file());
        let text = generation::gen_text(generation);
        self.fs(move |host| {
            match host.remove(&temp) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            host.create_new(&temp, text.as_bytes())?;
            host.rename(&temp, &path)?;
            host.sync_dir(&folder)
        })
    }

    fn move_damaged(&self, live: u64) -> io::Result<String> {
        let name = self.shared.names.file(live);
        let mut n = 1u32;
        let aside = loop {
            let candidate = format!("{name}.damaged-{n}");
            let path = self.shared.folder.join(&candidate);
            if !self.fs(move |host| host.exists(&path))? {
                break candidate;
            }
            n += 1;
        };
        for suffix in ["", "-wal", "-shm"] {
            let from = self.shared.folder.join(format!("{name}{suffix}"));
            let to = self.shared.folder.join(format!("{aside}{suffix}"));
            match self.fs(move |host| host.rename(&from, &to)) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(aside)
    }

    fn update_file_bytes(&self) {
        let db = self.shared.live.read().clone();
        let wal = generation::companion(&db, "-wal");
        if let Some(bytes) = self.ask(self.watchdog(), move |host| {
            host.size(&db).unwrap_or(0) + host.size(&wal).unwrap_or(0)
        }) {
            self.shared.status.lock().file_bytes = bytes;
        }
    }

    fn start_session(&mut self, plan: Plan, generation: u64, checked: bool) -> Result<Live, OpenFail> {
        let shared = Arc::clone(&self.shared);
        let db = shared.generation_path(generation);
        let before = conn::before_migration_path(&shared.db);
        let (conn, opened) =
            conn::open_writer(&db, &before, plan.vfs(), plan.single(), checked, &shared.schema)?;
        if let Some(init) = shared.reader_init {
            init(&conn).map_err(|e| {
                OpenFail::Failed(format!("could not set up the library database functions: {e}"))
            })?;
        }
        let interrupt = conn.get_interrupt_handle();
        let pool = if plan.single() {
            None
        } else {
            let pool = Pool::open(&db, plan.vfs(), shared.readers, shared.reader_init)
                .map_err(|e| OpenFail::Failed(format!("could not open the library database readers: {e}")))?;
            Some(Arc::new(pool))
        };
        let ending = Arc::new(AtomicBool::new(false));
        let cancel = shared.cancel.child_token();
        let (jobs, done, join) =
            writer::spawn(conn, Arc::clone(&shared), Arc::clone(&ending), cancel.clone())
                .map_err(|e| OpenFail::Failed(format!("could not start the library database writer: {e}")))?;
        {
            let mut flags = shared.flags.lock();
            flags.corrupt = None;
            flags.retry = false;
        }
        // The lease starts from the last time the owner file was seen ours, not from the end of the open: after a
        // slow check or a long open, the first write waits for a heartbeat to prove the store is still held.
        let proved = if plan.owner_file() {
            self.proved_ms
        } else {
            shared.host.boot_ms()
        };
        shared.lease.start(plan.owner_file(), proved);
        {
            let mut status = shared.status.lock();
            status.lock = plan.lock_kind();
            status.mode = opened.mode;
            status.vfs = plan.vfs().unwrap_or(DEFAULT_VFS).to_string();
            status.single_connection = plan.single();
            status.owner_file = plan.owner_file();
            status.holder = Some(self.holder.describe());
            status.schema_version = opened.schema_version;
            status.migrated_from = opened.migrated_from;
            status.generation = generation;
            status.last_error = None;
            status.note = self.note.take();
        }
        *shared.live.write() = db;
        *shared.session.write() = Some(SessionHandle {
            writer: jobs,
            pool: pool.clone(),
        });
        self.update_file_bytes();
        shared.set_state(StoreState::Open);
        info!(
            "library database open ({:?}, {})",
            plan.lock_kind(),
            plan.vfs().unwrap_or(DEFAULT_VFS)
        );
        Ok(Live {
            pool,
            interrupt,
            ending,
            cancel,
            done,
            join: Some(join),
        })
    }

    fn run_session(&mut self, owner: bool) -> Ended {
        loop {
            let _ = self.shared.ticker.wait(INTERVAL_HALVES);
            {
                let mut flags = self.shared.flags.lock();
                if flags.closing {
                    return Ended::Closing;
                }
                if let Some(detail) = flags.corrupt.take() {
                    return Ended::Corrupt(detail);
                }
            }
            match self.heartbeat(owner) {
                Err(ended) => return ended,
                Ok(true) => self.clean_leftovers(Some(self.live_gen)),
                Ok(false) => {}
            }
            self.fold_log_when_quiet();
            self.update_file_bytes();
        }
    }

    /// After a full heartbeat with no write, the writer folds the write-ahead log into the file, so
    /// the log does not sit at its checkpoint size on disk between bursts of writes.
    fn fold_log_when_quiet(&self) {
        let shared = &self.shared;
        let written = shared.writes.load(Ordering::SeqCst);
        if written == shared.folded.load(Ordering::SeqCst) {
            return;
        }
        let quiet = shared
            .host
            .boot_ms()
            .saturating_sub(shared.last_write_ms.load(Ordering::SeqCst));
        if quiet < shared.times.heartbeat_ms {
            return;
        }
        let writer = shared
            .session
            .read()
            .as_ref()
            .map(|session| session.writer.clone());
        if let Some(writer) = writer {
            let _ = writer.try_send(Box::new(move |core: &mut writer::WriterCore| {
                core.fold_log(written)
            }));
        }
    }

    /// With an owner file: read it; ours raises the counter and renews the lease (proved), another's fences.
    /// Without one: an owner file that appears fences, and none proves the lock still keeps the store out of reach.
    fn heartbeat(&mut self, owner: bool) -> Result<bool, Ended> {
        let path = self.shared.owner_path.clone();
        if owner {
            // Capture monotonic timestamp BEFORE blocking host I/O so slow NFS/SMB stalls cannot
            // stretch the fencing lease window past the configured timeout.
            let started_ms = self.shared.host.boot_ms();
            match self.ask(self.watchdog(), move |host| host.read(&path)) {
                Some(Ok(bytes)) if self.is_ours(&bytes) => {
                    self.holder.beat += 1;
                    let (path, record) = (self.shared.owner_path.clone(), self.holder.record());
                    if let Some(Ok(())) = self.ask(self.watchdog(), move |host| {
                        host.overwrite(&path, record.as_bytes())
                    }) {
                        self.shared.lease.good(started_ms);
                        return Ok(true);
                    }
                    Ok(false)
                }
                Some(Ok(bytes)) => Err(self.fence(describe_bytes(&bytes))),
                Some(Err(e)) if e.kind() == ErrorKind::NotFound => {
                    Err(self.fence("another server (this server's owner file was removed)".to_string()))
                }
                _ => Ok(false),
            }
        } else {
            match self.ask(self.watchdog(), move |host| host.exists(&path)) {
                Some(Ok(true)) => {
                    let path = self.shared.owner_path.clone();
                    let by = match self.ask(self.watchdog(), move |host| host.read(&path)) {
                        Some(Ok(bytes)) => describe_bytes(&bytes),
                        _ => "another server".to_string(),
                    };
                    Err(self.fence(by))
                }
                Some(Ok(false)) => Ok(true),
                _ => Ok(false),
            }
        }
    }

    fn fence(&mut self, by: String) -> Ended {
        self.shared.lease.fence();
        let line = format!("store taken over by {by}");
        warn!("{line}");
        {
            let mut status = self.shared.status.lock();
            status.note = Some(line.clone());
            status.last_error = Some(line);
        }
        self.shared.set_state(StoreState::TakenOver { by });
        Ended::Fenced
    }

    /// Ends a session: no new work, readers close first so the writer's final
    /// `PRAGMA wal_checkpoint(TRUNCATE)` is not blocked by active reader handles, the writer
    /// finishes or is interrupted every grace, and our owner file is removed.
    fn end_session(&mut self, live: Live, owner: bool) {
        live.ending.store(true, Ordering::SeqCst);
        live.cancel.cancel();
        let grace = Duration::from_millis(self.shared.times.close_grace_ms.max(1));
        if let Some(pool) = &live.pool {
            pool.shut(grace);
        }
        self.shared.lease.end();
        drop(self.shared.session.write().take());
        loop {
            match live.done.recv_timeout(grace) {
                Ok(()) | Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {
                    warn!(
                        "the library database writer is still busy after {} ms; interrupting it",
                        grace.as_millis()
                    );
                    live.interrupt.interrupt();
                }
            }
        }
        if let Some(join) = live.join {
            let _ = join.join();
        }
        if owner {
            self.remove_owner_if_ours(self.close_bound());
        }
        let mut status = self.shared.status.lock();
        status.lock = LockKind::NotHeld;
        status.owner_file = false;
    }
}
