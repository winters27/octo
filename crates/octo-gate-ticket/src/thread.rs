//! Dedicated driver OS thread, short-hold data mutex, blocking want channel, single-shot
//! replies and labeled sleep timers with a deterministic test seam.

use core::cell::RefCell;
use core::error::Error;
use core::fmt;
use core::future::Future;
use core::marker::PhantomData;
use core::ops::{Deref, DerefMut};
use core::pin::Pin;
use core::task::{Context, Poll};
use core::time::Duration;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex as StdMutex, MutexGuard as StdMutexGuard, mpsc as std_mpsc};
use std::thread::JoinHandle;
use std::time::Instant;

use tokio::sync::oneshot::error::TryRecvError as OneshotTryRecvError;
use tokio::sync::{Notify, oneshot};

use crate::quiet::{QuietHold, QuietLevel, mark_thread};
use crate::root::{RootEnded, RootHandle};
use crate::unlocked::{Beside, Unlocked};

/// Error returned when [`DriverThread`] cannot start its OS thread or current-thread runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadStartError(String);

impl fmt::Display for ThreadStartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for ThreadStartError {}

/// Dedicated OS thread (`octo-action-drivers`) running a current-thread Tokio runtime with
/// time enabled and marked [`QuietLevel::Guarded`] before its runtime starts.
///
/// Spawning requires a reference to a key `K` whose constructor is private to the driver
/// crate so no outside crate can place arbitrary futures on this thread.
pub struct DriverThread<K> {
    handle: tokio::runtime::Handle,
    stop: StdMutex<Option<oneshot::Sender<()>>>,
    join: StdMutex<Option<JoinHandle<()>>>,
    _key: PhantomData<fn(&K)>,
}

impl<K> fmt::Debug for DriverThread<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DriverThread").finish()
    }
}

impl<K> DriverThread<K> {
    /// Starts the `octo-action-drivers` OS thread with real Tokio timers.
    pub fn start() -> Result<Self, ThreadStartError> {
        Self::start_inner(None)
    }

    /// Starts the `octo-action-drivers` OS thread with a deterministic [`TimerSeam`]
    /// installed on that thread for tests.
    pub fn start_with_timer(seam: TimerSeam) -> Result<Self, ThreadStartError> {
        Self::start_inner(Some(seam))
    }

    fn start_inner(timer: Option<TimerSeam>) -> Result<Self, ThreadStartError> {
        let (ready_tx, ready_rx) = std_mpsc::sync_channel::<Result<tokio::runtime::Handle, String>>(1);
        let (stop_tx, stop_rx) = oneshot::channel::<()>();

        let join_handle = std::thread::Builder::new()
            .name("octo-action-drivers".to_string())
            .spawn(move || {
                mark_thread("octo-action-drivers", QuietLevel::Guarded);
                let _timer_guard = timer.map(|seam| seam.install_on_thread());
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(err) => {
                        let _ = ready_tx.send(Err(err.to_string()));
                        return;
                    }
                };
                let handle = rt.handle().clone();
                let _ = ready_tx.send(Ok(handle));
                rt.block_on(async move {
                    let _ = stop_rx.await;
                });
                drop(rt);
            })
            .map_err(|err| ThreadStartError(format!("could not spawn driver thread: {err}")))?;

        match ready_rx.recv() {
            Ok(Ok(handle)) => Ok(Self {
                handle,
                stop: StdMutex::new(Some(stop_tx)),
                join: StdMutex::new(Some(join_handle)),
                _key: PhantomData,
            }),
            Ok(Err(msg)) => {
                let _ = join_handle.join();
                Err(ThreadStartError(format!("could not build driver runtime: {msg}")))
            }
            Err(_) => {
                let _ = join_handle.join();
                Err(ThreadStartError(
                    "driver thread ended before initializing runtime".to_string(),
                ))
            }
        }
    }

    /// Spawns `future` onto the driver runtime. Requires `&K` so only the key's owner can
    /// place work on this thread.
    pub fn spawn<Fut, T>(&self, _key: &K, future: Fut) -> RootHandle<T>
    where
        Fut: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        RootHandle::from_raw(self.handle.spawn(future))
    }

    /// Stops the driver runtime and joins the OS thread so every driver future drops on
    /// `octo-action-drivers`. Idempotent.
    pub fn shutdown(&self) {
        let stop = {
            let mut guard = match self.stop.lock() {
                Ok(guard) => guard,
                Err(poisoned) => {
                    self.stop.clear_poison();
                    poisoned.into_inner()
                }
            };
            guard.take()
        };
        if let Some(tx) = stop {
            let _ = tx.send(());
        }
        let join = {
            let mut guard = match self.join.lock() {
                Ok(guard) => guard,
                Err(poisoned) => {
                    self.join.clear_poison();
                    poisoned.into_inner()
                }
            };
            guard.take()
        };
        if let Some(handle) = join
            && handle.thread().id() != std::thread::current().id()
        {
            let _ = handle.join();
        }
    }
}

impl<K> Drop for DriverThread<K> {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Short-hold mutex keyed by `K` whose guard keeps a [`QuietLevel::Guarded`] mark active for
/// the entire lock hold and recovers from poison on every lock.
pub struct DataMutex<T, K> {
    inner: StdMutex<T>,
    _key: PhantomData<fn(&K)>,
}

impl<T: fmt::Debug, K> fmt::Debug for DataMutex<T, K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DataMutex")
            .field("poisoned", &self.inner.is_poisoned())
            .finish()
    }
}

impl<T: Default, K> Default for DataMutex<T, K> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T, K> DataMutex<T, K> {
    /// Creates a new `DataMutex` protecting `value`.
    pub fn new(value: T) -> Self {
        Self {
            inner: StdMutex::new(value),
            _key: PhantomData,
        }
    }

    /// Locks the mutex using `&K`, raising [`QuietLevel::Guarded`] before acquiring the lock
    /// and recovering from poison (clearing the poison flag) if a prior holder panicked.
    pub fn lock(&self, _key: &K) -> DataMutexGuard<'_, T> {
        let quiet = QuietHold::new(QuietLevel::Guarded);
        let guard = match self.inner.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                self.inner.clear_poison();
                poisoned.into_inner()
            }
        };
        DataMutexGuard { guard, _quiet: quiet }
    }

    /// Reports whether the underlying mutex currently reads as poisoned.
    pub fn is_poisoned(&self) -> bool {
        self.inner.is_poisoned()
    }
}

/// Guard returned by [`DataMutex::lock`].
///
/// Field declaration order drops `guard` before `_quiet` so the quiet mark stays up until
/// after the mutex is released. `!Send` and `!Sync`.
pub struct DataMutexGuard<'a, T> {
    guard: StdMutexGuard<'a, T>,
    _quiet: QuietHold,
}

impl<T: fmt::Debug> fmt::Debug for DataMutexGuard<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&*self.guard, f)
    }
}

impl<T> Deref for DataMutexGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

impl<T> DerefMut for DataMutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.guard
    }
}

struct WantState {
    value: u64,
    closed: bool,
}

struct WantInner {
    state: StdMutex<WantState>,
    cv: Condvar,
    senders: AtomicUsize,
}

impl WantInner {
    fn lock_recover(&self) -> StdMutexGuard<'_, WantState> {
        match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                self.state.clear_poison();
                poisoned.into_inner()
            }
        }
    }
}

/// Creates a monotonic sequence channel pairing [`WantSend`] with a blocking [`ThreadWait<u64>`].
pub fn want_channel() -> (WantSend, ThreadWait<u64>) {
    let inner = Arc::new(WantInner {
        state: StdMutex::new(WantState {
            value: 0,
            closed: false,
        }),
        cv: Condvar::new(),
        senders: AtomicUsize::new(1),
    });
    (
        WantSend {
            inner: Arc::clone(&inner),
        },
        ThreadWait {
            inner,
            _marker: PhantomData,
        },
    )
}

/// Monotonic sender for a [`ThreadWait<u64>`]. Raising or closing recovers from poison and
/// clears the poison flag.
pub struct WantSend {
    inner: Arc<WantInner>,
}

impl Clone for WantSend {
    fn clone(&self) -> Self {
        self.inner.senders.fetch_add(1, Ordering::AcqRel);
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl Drop for WantSend {
    fn drop(&mut self) {
        if self.inner.senders.fetch_sub(1, Ordering::AcqRel) == 1 {
            let mut guard = self.inner.lock_recover();
            guard.closed = true;
            self.inner.cv.notify_all();
        }
    }
}

impl fmt::Debug for WantSend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WantSend")
            .field("current", &self.current())
            .finish()
    }
}

impl WantSend {
    /// Raises the wanted sequence to at least `seq` and wakes any waiting thread.
    pub fn raise(&self, seq: u64) {
        let mut guard = self.inner.lock_recover();
        if seq > guard.value {
            guard.value = seq;
            self.inner.cv.notify_all();
        }
    }

    /// Marks the channel closed and wakes any waiting thread immediately.
    pub fn close(&self) {
        let mut guard = self.inner.lock_recover();
        guard.closed = true;
        self.inner.cv.notify_all();
    }

    /// Returns the highest sequence requested so far.
    pub fn current(&self) -> u64 {
        self.inner.lock_recover().value
    }

    /// Reports whether the internal mutex currently reads as poisoned.
    pub fn is_poisoned(&self) -> bool {
        self.inner.state.is_poisoned()
    }
}

/// Blocking-safe receiver for a dedicated OS thread (such as the journal flusher).
pub struct ThreadWait<T> {
    inner: Arc<WantInner>,
    _marker: PhantomData<T>,
}

impl<T> fmt::Debug for ThreadWait<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ThreadWait").finish()
    }
}

impl ThreadWait<u64> {
    /// Blocks until the wanted sequence rises strictly above `above`, the channel closes, or
    /// `within` elapses, returning the current sequence. Recovers from poison on every wait
    /// and clears the poison flag.
    pub fn wait_above(&self, above: u64, within: Duration) -> u64 {
        let deadline = Instant::now() + within;
        let mut guard = self.inner.lock_recover();
        while guard.value <= above && !guard.closed {
            let now = Instant::now();
            let Some(remaining) = deadline.checked_duration_since(now) else {
                break;
            };
            guard = match self.inner.cv.wait_timeout(guard, remaining) {
                Ok((g, result)) => {
                    if result.timed_out() {
                        return g.value;
                    }
                    g
                }
                Err(poisoned) => {
                    self.inner.state.clear_poison();
                    let (g, result) = poisoned.into_inner();
                    if result.timed_out() {
                        return g.value;
                    }
                    g
                }
            };
        }
        guard.value
    }

    /// Reports whether the channel has been closed or all senders dropped.
    pub fn is_closed(&self) -> bool {
        self.inner.lock_recover().closed
    }

    /// Returns the highest sequence requested so far without waiting.
    pub fn current(&self) -> u64 {
        self.inner.lock_recover().value
    }

    /// Reports whether the internal mutex currently reads as poisoned.
    pub fn is_poisoned(&self) -> bool {
        self.inner.state.is_poisoned()
    }
}

/// Creates a single-shot cross-root reply channel pairing [`OnceSend`] and [`Once`].
pub fn once_channel<T>() -> (OnceSend<T>, Once<T>) {
    let (tx, rx) = oneshot::channel();
    (OnceSend { tx }, Once { rx })
}

/// Sending half of a single-shot [`Once`] channel.
pub struct OnceSend<T> {
    tx: oneshot::Sender<T>,
}

impl<T> fmt::Debug for OnceSend<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OnceSend")
            .field("closed", &self.tx.is_closed())
            .finish()
    }
}

impl<T> OnceSend<T> {
    /// Delivers `value` to the paired [`Once`]. Returns `Err(value)` if the receiver dropped.
    pub fn send(self, value: T) -> Result<(), T> {
        self.tx.send(value)
    }

    /// Reports whether the matching [`Once`] has already dropped.
    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }
}

/// Receiving half of a single-shot cross-root reply channel.
pub struct Once<T> {
    rx: oneshot::Receiver<T>,
}

impl<T> fmt::Debug for Once<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Once").finish()
    }
}

impl<T> Once<T> {
    /// Awaits the reply, requiring `&mut Unlocked`.
    pub async fn wait<L, K>(self, _unlocked: &mut Unlocked<L, K>) -> Result<T, RootEnded> {
        self.rx.await.map_err(|_| RootEnded { panicked: false })
    }

    /// Awaits the reply while holding a [`Beside`] borrow.
    pub async fn wait_beside(self, _beside: &Beside<'_>) -> Result<T, RootEnded> {
        self.rx.await.map_err(|_| RootEnded { panicked: false })
    }

    /// Non-blocking take of an already delivered value or closed sender.
    ///
    /// Returns `None` if neither a value nor closure is ready yet.
    pub fn try_take(&mut self) -> Option<Result<T, RootEnded>> {
        match self.rx.try_recv() {
            Ok(value) => Some(Ok(value)),
            Err(OneshotTryRecvError::Empty) => None,
            Err(OneshotTryRecvError::Closed) => Some(Err(RootEnded { panicked: false })),
        }
    }

    /// Polls for the reply inside a manual `poll_fn` loop while holding [`Beside`].
    pub fn poll_beside(&mut self, cx: &mut Context<'_>, _beside: &Beside<'_>) -> Poll<Result<T, RootEnded>> {
        Pin::new(&mut self.rx)
            .poll(cx)
            .map_err(|_| RootEnded { panicked: false })
    }

    /// Awaits the reply without an `Unlocked` capability. Intended solely for the action
    /// driver's bounded acknowledgement wrapper.
    pub async fn wait_raw(self) -> Result<T, RootEnded> {
        self.rx.await.map_err(|_| RootEnded { panicked: false })
    }

    /// Polls the reply without an `Unlocked` capability. Intended solely for the action
    /// driver's bounded acknowledgement wrapper.
    pub fn poll_raw(&mut self, cx: &mut Context<'_>) -> Poll<Result<T, RootEnded>> {
        Pin::new(&mut self.rx)
            .poll(cx)
            .map_err(|_| RootEnded { panicked: false })
    }
}

/// Snapshot of a labeled sleep registered on a [`TimerSeam`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArmedSleep {
    pub id: u64,
    pub label: &'static str,
    pub duration: Duration,
}

enum WakeTarget {
    Async(oneshot::Sender<()>),
    Sync(Arc<(StdMutex<bool>, Condvar)>),
}

struct PendingTimer {
    info: ArmedSleep,
    wake: WakeTarget,
}

struct TimerSeamInner {
    next_id: AtomicU64,
    state: StdMutex<TimerSeamState>,
    armed_notify: Notify,
    armed_cv: Condvar,
}

#[derive(Default)]
struct TimerSeamState {
    armed: Vec<PendingTimer>,
    fired: Vec<ArmedSleep>,
    fire_on_arm: Vec<String>,
}

impl TimerSeamInner {
    fn lock_recover(&self) -> StdMutexGuard<'_, TimerSeamState> {
        match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                self.state.clear_poison();
                poisoned.into_inner()
            }
        }
    }

    fn wake_target(target: WakeTarget) {
        match target {
            WakeTarget::Async(tx) => {
                let _ = tx.send(());
            }
            WakeTarget::Sync(pair) => {
                let mut done = match pair.0.lock() {
                    Ok(guard) => guard,
                    Err(poisoned) => {
                        pair.0.clear_poison();
                        poisoned.into_inner()
                    }
                };
                *done = true;
                pair.1.notify_all();
            }
        }
    }
}

thread_local! {
    static ACTIVE_TIMER_SEAM: RefCell<Option<TimerSeam>> = const { RefCell::new(None) };
}

/// Guard returned by [`TimerSeam::install_on_thread`] that restores the previous thread-local
/// timer seam when dropped.
#[must_use = "dropping TimerSeamGuard immediately uninstalls the timer seam from this thread"]
pub struct TimerSeamGuard {
    previous: Option<TimerSeam>,
    _not_send_or_sync: PhantomData<*const ()>,
}

impl Drop for TimerSeamGuard {
    fn drop(&mut self) {
        let prev = self.previous.take();
        let _ = ACTIVE_TIMER_SEAM.try_with(|slot| {
            *slot.borrow_mut() = prev;
        });
    }
}

/// Deterministic test seam controlling labeled [`sleep`] calls on a [`DriverThread`] or
/// current thread without waiting on the wall clock.
#[derive(Clone)]
pub struct TimerSeam {
    inner: Arc<TimerSeamInner>,
}

impl fmt::Debug for TimerSeam {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TimerSeam")
            .field("armed", &self.armed())
            .field("fired", &self.fired())
            .finish()
    }
}

impl Default for TimerSeam {
    fn default() -> Self {
        Self::new()
    }
}

impl TimerSeam {
    /// Creates an empty timer seam.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(TimerSeamInner {
                next_id: AtomicU64::new(1),
                state: StdMutex::new(TimerSeamState::default()),
                armed_notify: Notify::new(),
                armed_cv: Condvar::new(),
            }),
        }
    }

    /// Installs this seam on the current thread until the returned guard drops.
    pub fn install_on_thread(&self) -> TimerSeamGuard {
        let previous = ACTIVE_TIMER_SEAM
            .try_with(|slot| slot.borrow_mut().replace(self.clone()))
            .ok()
            .flatten();
        TimerSeamGuard {
            previous,
            _not_send_or_sync: PhantomData,
        }
    }

    fn register_async(&self, label: &'static str, duration: Duration) -> (u64, oneshot::Receiver<()>) {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut state = self.inner.lock_recover();
            let info = ArmedSleep { id, label, duration };
            let asked = state.fire_on_arm.iter().position(|wanted| wanted == label);
            if let Some(asked) = asked {
                state.fire_on_arm.remove(asked);
                state.fired.push(info);
                let _ = tx.send(());
            } else {
                state.armed.push(PendingTimer {
                    info,
                    wake: WakeTarget::Async(tx),
                });
            }
        }
        self.inner.armed_notify.notify_waiters();
        self.inner.armed_cv.notify_all();
        (id, rx)
    }

    fn unarm(&self, id: u64) {
        let mut state = self.inner.lock_recover();
        state.armed.retain(|entry| entry.info.id != id);
    }

    /// Blocks the calling thread until a test fires this labeled timer through the seam.
    pub fn arm_blocking(&self, label: &'static str, duration: Duration) {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let pair = Arc::new((StdMutex::new(false), Condvar::new()));
        {
            let mut state = self.inner.lock_recover();
            state.armed.push(PendingTimer {
                info: ArmedSleep { id, label, duration },
                wake: WakeTarget::Sync(Arc::clone(&pair)),
            });
        }
        self.inner.armed_notify.notify_waiters();
        self.inner.armed_cv.notify_all();

        let mut done = match pair.0.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                pair.0.clear_poison();
                poisoned.into_inner()
            }
        };
        while !*done {
            done = match pair.1.wait(done) {
                Ok(guard) => guard,
                Err(poisoned) => {
                    pair.0.clear_poison();
                    poisoned.into_inner()
                }
            };
        }
    }

    /// Returns all currently armed (unfired, undropped) sleeps.
    pub fn armed(&self) -> Vec<ArmedSleep> {
        let state = self.inner.lock_recover();
        state.armed.iter().map(|entry| entry.info).collect()
    }

    /// Returns the history of all sleeps fired through this seam.
    pub fn fired(&self) -> Vec<ArmedSleep> {
        self.inner.lock_recover().fired.clone()
    }

    /// Fires the armed sleep with the given `id`. Returns `true` if found.
    pub fn fire_id(&self, id: u64) -> bool {
        let entry = {
            let mut state = self.inner.lock_recover();
            let pos = state.armed.iter().position(|e| e.info.id == id);
            pos.map(|idx| {
                let entry = state.armed.remove(idx);
                state.fired.push(entry.info);
                entry
            })
        };
        if let Some(entry) = entry {
            TimerSeamInner::wake_target(entry.wake);
            true
        } else {
            false
        }
    }

    /// Fires the oldest armed sleep whose label matches `label`. Returns `true` if found.
    pub fn fire_label(&self, label: &str) -> bool {
        let entry = {
            let mut state = self.inner.lock_recover();
            let pos = state.armed.iter().position(|e| e.info.label == label);
            pos.map(|idx| {
                let entry = state.armed.remove(idx);
                state.fired.push(entry.info);
                entry
            })
        };
        if let Some(entry) = entry {
            TimerSeamInner::wake_target(entry.wake);
            true
        } else {
            false
        }
    }

    /// Fires the next [`sleep`] with `label` the moment it is created, so it is already over when
    /// it is first polled.
    pub fn fire_when_armed(&self, label: &str) {
        self.inner.lock_recover().fire_on_arm.push(label.to_string());
    }

    /// Fires every armed sleep whose duration equals `duration`. Returns the count fired.
    pub fn fire_all_with_duration(&self, duration: Duration) -> usize {
        let entries = {
            let mut state = self.inner.lock_recover();
            let state = &mut *state;
            let mut matched = Vec::new();
            let mut kept = Vec::new();
            for entry in state.armed.drain(..) {
                if entry.info.duration == duration {
                    state.fired.push(entry.info);
                    matched.push(entry);
                } else {
                    kept.push(entry);
                }
            }
            state.armed = kept;
            matched
        };
        let count = entries.len();
        for entry in entries {
            TimerSeamInner::wake_target(entry.wake);
        }
        count
    }

    /// Fires every currently armed sleep. Returns the count fired.
    pub fn fire_all(&self) -> usize {
        let entries = {
            let mut state = self.inner.lock_recover();
            let all = core::mem::take(&mut state.armed);
            for entry in &all {
                state.fired.push(entry.info);
            }
            all
        };
        let count = entries.len();
        for entry in entries {
            TimerSeamInner::wake_target(entry.wake);
        }
        count
    }

    /// Waits asynchronously until an armed sleep with `label` is registered and returns it.
    pub async fn wait_armed(&self, label: &str) -> ArmedSleep {
        loop {
            let notified = self.inner.armed_notify.notified();
            {
                let state = self.inner.lock_recover();
                if let Some(found) = state.armed.iter().find(|e| e.info.label == label) {
                    return found.info;
                }
            }
            notified.await;
        }
    }

    /// Blocks the calling thread until an armed sleep with `label` is registered and returns it.
    pub fn wait_armed_blocking(&self, label: &str) -> ArmedSleep {
        let mut state = self.inner.lock_recover();
        loop {
            if let Some(found) = state.armed.iter().find(|e| e.info.label == label) {
                return found.info;
            }
            state = match self.inner.armed_cv.wait(state) {
                Ok(guard) => guard,
                Err(poisoned) => {
                    self.inner.state.clear_poison();
                    poisoned.into_inner()
                }
            };
        }
    }
}

enum SleepKind {
    Real(Pin<Box<tokio::time::Sleep>>),
    Seam {
        id: u64,
        seam: TimerSeam,
        rx: oneshot::Receiver<()>,
    },
}

/// Labeled sleep future created by [`sleep`]. Uses the thread's installed [`TimerSeam`] if
/// present, otherwise wraps a real Tokio sleep.
pub struct Sleep {
    kind: SleepKind,
}

impl fmt::Debug for Sleep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sleep").finish()
    }
}

impl Future for Sleep {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        match &mut this.kind {
            SleepKind::Real(sleep) => sleep.as_mut().poll(cx),
            SleepKind::Seam { rx, .. } => match Pin::new(rx).poll(cx) {
                Poll::Ready(_) => Poll::Ready(()),
                Poll::Pending => Poll::Pending,
            },
        }
    }
}

impl Drop for Sleep {
    fn drop(&mut self) {
        if let SleepKind::Seam { id, seam, .. } = &self.kind {
            seam.unarm(*id);
        }
    }
}

/// Creates a labeled [`Sleep`] future for `duration`.
pub fn sleep(label: &'static str, duration: Duration) -> Sleep {
    let active = ACTIVE_TIMER_SEAM
        .try_with(|slot| slot.borrow().clone())
        .ok()
        .flatten();
    if let Some(seam) = active {
        let (id, rx) = seam.register_async(label, duration);
        Sleep {
            kind: SleepKind::Seam { id, seam, rx },
        }
    } else {
        Sleep {
            kind: SleepKind::Real(Box::pin(tokio::time::sleep(duration))),
        }
    }
}

#[cfg(test)]
mod tests {
    use core::future::poll_fn;
    use core::time::Duration;
    use std::sync::Arc;

    use super::{DataMutex, DriverThread, TimerSeam, once_channel, sleep, want_channel};
    use crate::quiet::{QuietLevel, quiet_label, quiet_level};
    use crate::root::RootEnded;
    use crate::unlocked::Unlocked;

    struct TestKey;

    #[tokio::test]
    async fn driver_thread_marks_thread_guarded_and_drives_timer_seam() {
        let seam = TimerSeam::new();
        let driver = DriverThread::<TestKey>::start_with_timer(seam.clone()).expect("driver start");

        let info_handle = driver.spawn(&TestKey, async move {
            let name = std::thread::current().name().unwrap_or("").to_string();
            let level = quiet_level();
            let label = quiet_label();
            sleep("patience", Duration::from_millis(50)).await;
            (name, level, label)
        });

        let armed = seam.wait_armed("patience").await;
        assert_eq!(armed.label, "patience");
        assert_eq!(armed.duration, Duration::from_millis(50));
        assert!(seam.fire_label("patience"));

        let mut unlocked = Unlocked::new((), TestKey);
        let (name, level, label) = info_handle.wait(&mut unlocked).await.expect("completed");
        assert_eq!(name, "octo-action-drivers");
        assert_eq!(level, Some(QuietLevel::Guarded));
        assert_eq!(label, Some("octo-action-drivers"));
        assert_eq!(seam.fired(), vec![armed]);

        driver.shutdown();
        driver.shutdown();
    }

    #[test]
    fn data_mutex_marks_quiet_and_clears_poison_on_recovery() {
        let mutex = Arc::new(DataMutex::<u32, TestKey>::new(1));

        let m = Arc::clone(&mutex);
        let _ = std::thread::spawn(move || {
            let mut guard = m.lock(&TestKey);
            assert_eq!(quiet_level(), Some(QuietLevel::Guarded));
            *guard = 2;
            panic!("poison data mutex");
        })
        .join();

        assert!(mutex.is_poisoned());
        {
            let guard = mutex.lock(&TestKey);
            assert_eq!(*guard, 2);
            assert_eq!(quiet_level(), Some(QuietLevel::Guarded));
            assert!(!mutex.is_poisoned());
        }
        assert_eq!(quiet_level(), None);
        assert!(!mutex.is_poisoned());
    }

    #[test]
    fn want_channel_recovers_and_clears_poison_across_consecutive_waits() {
        let (tx, rx) = want_channel();

        // Poison the internal mutex by panicking while holding it.
        let inner = Arc::clone(&rx.inner);
        let _ = std::thread::spawn(move || {
            let mut state = inner.state.lock().expect("unpoisoned");
            state.value = 1;
            panic!("poison want channel");
        })
        .join();

        assert!(rx.is_poisoned());
        assert!(tx.is_poisoned());

        // Three waits in a row each return cleanly, and poison clears after the first recovery.
        assert_eq!(rx.wait_above(0, Duration::from_secs(1)), 1);
        assert!(!rx.is_poisoned());
        assert!(!tx.is_poisoned());

        tx.raise(2);
        assert_eq!(rx.wait_above(1, Duration::from_secs(1)), 2);
        assert!(!rx.is_poisoned());

        tx.raise(3);
        assert_eq!(rx.wait_above(2, Duration::from_secs(1)), 3);
        assert!(!rx.is_poisoned());

        // Poison again and prove WantSend::raise also recovers and clears poison.
        let inner2 = Arc::clone(&rx.inner);
        let _ = std::thread::spawn(move || {
            let _state = inner2.state.lock().expect("unpoisoned");
            panic!("poison want channel again");
        })
        .join();
        assert!(tx.is_poisoned());
        tx.raise(4);
        assert!(!tx.is_poisoned());
        assert_eq!(rx.wait_above(3, Duration::from_secs(1)), 4);

        tx.close();
        assert!(rx.is_closed());
        assert_eq!(rx.wait_above(10, Duration::from_secs(5)), 4);
    }

    #[tokio::test]
    async fn once_supports_try_take_poll_beside_and_wait_raw() {
        let (tx, mut rx) = once_channel::<u32>();
        assert!(rx.try_take().is_none());
        assert_eq!(tx.send(11), Ok(()));
        assert_eq!(rx.try_take(), Some(Ok(11)));

        let (tx2, mut rx2) = once_channel::<u32>();
        let mut unlocked = Unlocked::new((), TestKey);
        let (_inner, beside) = unlocked.beside();
        let sender = tokio::spawn(async move {
            tokio::task::yield_now().await;
            let _ = tx2.send(22);
        });
        let val = poll_fn(|cx| rx2.poll_beside(cx, &beside))
            .await
            .expect("delivered");
        assert_eq!(val, 22);
        sender.await.expect("sender done");

        let (tx3, rx3) = once_channel::<u32>();
        drop(tx3);
        assert_eq!(rx3.wait_raw().await, Err(RootEnded { panicked: false }));
    }

    #[test]
    fn timer_seam_supports_blocking_arm_and_duration_fire() {
        let seam = TimerSeam::new();
        let s = seam.clone();
        let waiter = std::thread::spawn(move || {
            s.arm_blocking("panic-note", Duration::from_millis(2000));
        });
        let armed = seam.wait_armed_blocking("panic-note");
        assert_eq!(armed.label, "panic-note");
        assert_eq!(armed.duration, Duration::from_millis(2000));
        assert_eq!(seam.fire_all_with_duration(Duration::from_millis(5000)), 0);
        assert_eq!(seam.fire_all_with_duration(Duration::from_millis(2000)), 1);
        waiter.join().expect("blocking waiter resumed");
    }
}
