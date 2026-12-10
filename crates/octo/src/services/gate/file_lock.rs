//! One lock per audio file, keyed by device and inode, and the count of streams open on each.
//!
//! In-place tag writers hold the exclusive side for the length of their write. Header readers
//! in this process (the stream handlers' tag bytes, the scanner's tag read, lofty, embedded art
//! and tag lyrics) hold the shared side and let it go before any audio streams. An `ffmpeg` or
//! `ffprobe` child opens the file by its path, so the shared side is held for the child's whole
//! life, or for a stream until its [`StreamGuard`] drops.
//! Every stream of a library file holds a [`StreamGuard`] for as long as its body lives, so a
//! writer that must change bytes under the audio can wait for the file's streams to end.
//!
//! Order for readers: begin the stream first, then take the shared side. A writer that waits
//! for the streams takes the exclusive side and then checks the count, so a stream either shows
//! in the count or reads only after the write.

use std::collections::HashMap;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Weak};
use std::task::{Context, Poll};
use std::time::Duration;

use futures::Stream;
use octo_media::tags::Format;
use parking_lot::Mutex;
use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock, watch};
use tokio_util::sync::CancellationToken;

/// The size of an MP3's ID3v1 tag at the end of the file.
pub const ID3V1_TAIL: u64 = 128;

/// Above this many remembered files the map drops the entries nobody holds.
const PRUNE_FLOOR: usize = 256;

/// A file as the lock and the registry know it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FileKey {
    pub dev: u64,
    pub ino: u64,
}

impl FileKey {
    /// The key of the file at `path`, which `meta` describes: its device and inode. Systems
    /// without inode numbers key a file by device 0 and a hash of its canonical path, so two
    /// files never share a key there either.
    pub fn of_path(path: &Path, meta: &std::fs::Metadata) -> FileKey {
        #[cfg(unix)]
        {
            let _ = path;
            FileKey::of(meta)
        }
        #[cfg(not(unix))]
        {
            use std::hash::{Hash, Hasher};
            let _ = meta;
            let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
            let mut hasher = std::hash::DefaultHasher::new();
            canonical.hash(&mut hasher);
            FileKey {
                dev: 0,
                ino: hasher.finish(),
            }
        }
    }

    /// The key of the file `meta` describes, from its device and inode. Unix only: elsewhere a
    /// stat carries no inode, and [`FileKey::of_path`] keys the file by its path.
    #[cfg(unix)]
    pub fn of(meta: &std::fs::Metadata) -> FileKey {
        use std::os::unix::fs::MetadataExt;
        FileKey {
            dev: meta.dev(),
            ino: meta.ino(),
        }
    }
}

pub(crate) struct Slot {
    lock: Arc<RwLock<()>>,
    waiting: AtomicUsize,
    /// Writers waiting for the exclusive side that do not hold it yet.
    writers: AtomicUsize,
    #[allow(
        clippy::disallowed_types,
        reason = "a file lock's own wake between holders; a holder never waits on a gate root while it holds the file"
    )]
    released: tokio::sync::Notify,
}

impl Slot {
    fn notify_released(&self) {
        #[cfg(test)]
        ON_RELEASE_NOTIFY.with(|hook| {
            if let Some(callback) = hook.borrow_mut().as_mut() {
                callback(self);
            }
        });
        self.released.notify_waiters();
    }

    #[cfg(test)]
    pub(crate) fn is_free(&self) -> bool {
        self.lock.try_write().is_ok()
    }
}

#[cfg(test)]
type ReleaseNotifyHook = Box<dyn FnMut(&Slot)>;

#[cfg(test)]
thread_local! {
    static ON_RELEASE_NOTIFY: std::cell::RefCell<Option<ReleaseNotifyHook>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) struct ReleaseNotifyGuard {
    previous: Option<ReleaseNotifyHook>,
}

#[cfg(test)]
impl Drop for ReleaseNotifyGuard {
    fn drop(&mut self) {
        ON_RELEASE_NOTIFY.with(|hook| {
            *hook.borrow_mut() = self.previous.take();
        });
    }
}

#[cfg(test)]
pub(crate) fn on_release_notify(observer: impl FnMut(&Slot) + 'static) -> ReleaseNotifyGuard {
    let previous = ON_RELEASE_NOTIFY.with(|hook| hook.borrow_mut().replace(Box::new(observer)));
    ReleaseNotifyGuard { previous }
}

/// A test's stop for the readers of one file: a reader that takes the shared side marks it
/// entered, then waits, still holding the shared side, until the stop is released. The wait
/// is async, so a reader on an async worker yields its thread while it is stopped.
#[cfg(test)]
pub(crate) struct HeldStop {
    entered: std::sync::atomic::AtomicBool,
    gate: tokio::sync::Semaphore,
}

#[cfg(test)]
impl HeldStop {
    pub(crate) fn new() -> Arc<HeldStop> {
        Arc::new(HeldStop {
            entered: std::sync::atomic::AtomicBool::new(false),
            gate: tokio::sync::Semaphore::new(0),
        })
    }

    /// Whether a reader holds the shared side and waits in this stop.
    pub(crate) fn entered(&self) -> bool {
        self.entered.load(Ordering::SeqCst)
    }

    /// Lets every reader waiting in this stop, and every later one, go on.
    pub(crate) fn release(&self) {
        self.gate.close();
    }

    async fn hold(&self) {
        self.entered.store(true, Ordering::SeqCst);
        // The gate has no permits; it answers only once `release` closes it.
        let _ = self.gate.acquire().await;
    }
}

/// A test's hook for one file: the stop its readers wait in while they hold the shared side.
#[cfg(test)]
pub(crate) type HeldHook = Arc<HeldStop>;

#[cfg(test)]
static HELD_HOOKS: LazyLock<Mutex<HashMap<FileKey, HeldHook>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// Sets or clears the stop a reader of `key` waits in while it holds the shared side.
#[cfg(test)]
pub(crate) fn on_shared_held(key: FileKey, hook: Option<HeldHook>) {
    let mut hooks = HELD_HOOKS.lock();
    match hook {
        Some(hook) => hooks.insert(key, hook),
        None => hooks.remove(&key),
    };
}

/// Waits in the test stop for `key`, if one is set.
#[cfg(test)]
async fn shared_held(key: FileKey) {
    let stop = HELD_HOOKS.lock().get(&key).cloned();
    if let Some(stop) = stop {
        stop.hold().await;
    }
}

/// Runs `wait` to its end on the calling thread: on the runtime the thread belongs to (it must
/// be a blocking thread of it), or on a small runtime of its own when it belongs to none. None
/// when no runtime could be built.
fn block_on_wait<F: std::future::Future>(wait: F) -> Option<F::Output> {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => Some(handle.block_on(wait)),
        Err(_) => tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .ok()
            .map(|runtime| runtime.block_on(wait)),
    }
}

#[derive(Default)]
struct Slots {
    entries: HashMap<FileKey, Weak<Slot>>,
    prune_at: usize,
}

/// The per-file locks. One process-wide set is [`file_locks`]; tests build their own.
#[derive(Default)]
pub struct FileLocks {
    slots: Mutex<Slots>,
}

/// The exclusive side, held while tag bytes are rewritten in place. Letting go wakes the writers
/// waiting for the file.
pub struct FileWriteGuard {
    held: Option<OwnedRwLockWriteGuard<()>>,
    slot: Arc<Slot>,
}

impl Drop for FileWriteGuard {
    fn drop(&mut self) {
        drop(self.held.take());
        self.slot.notify_released();
    }
}

/// The shared side, held while header bytes are read. Letting go wakes the writers waiting for
/// the file.
pub struct FileReadGuard {
    held: Option<OwnedRwLockReadGuard<()>>,
    slot: Arc<Slot>,
}

impl Drop for FileReadGuard {
    fn drop(&mut self) {
        drop(self.held.take());
        self.slot.notify_released();
    }
}

/// Counts a reader from the moment it asks until it holds the lock or gives up.
struct Asking<'a>(&'a AtomicUsize);

impl<'a> Asking<'a> {
    fn new(waiting: &'a AtomicUsize) -> Asking<'a> {
        waiting.fetch_add(1, Ordering::SeqCst);
        Asking(waiting)
    }
}

impl Drop for Asking<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl FileLocks {
    #[allow(
        clippy::disallowed_types,
        reason = "a file lock's own wake between holders; a holder never waits on a gate root while it holds the file"
    )]
    fn slot(&self, key: FileKey) -> Arc<Slot> {
        let mut slots = self.slots.lock();
        if let Some(slot) = slots.entries.get(&key).and_then(Weak::upgrade) {
            return slot;
        }
        let slot = Arc::new(Slot {
            lock: Arc::new(RwLock::new(())),
            waiting: AtomicUsize::new(0),
            writers: AtomicUsize::new(0),
            released: tokio::sync::Notify::new(),
        });
        slots.entries.insert(key, Arc::downgrade(&slot));
        if slots.entries.len() > slots.prune_at.max(PRUNE_FLOOR) {
            slots.entries.retain(|_, held| held.strong_count() > 0);
            slots.prune_at = slots.entries.len() * 2;
        }
        slot
    }

    /// The exclusive side of the file's lock, waiting at most `limit` and never past `cancel`.
    /// A waiting writer never joins the lock's queue: it tries again each time a holder lets go,
    /// so readers that ask while it waits are served at once and it gets in between them. Blocks
    /// the calling thread: call it from a blocking thread.
    pub fn exclusive(
        &self,
        dev: u64,
        ino: u64,
        limit: Duration,
        cancel: &CancellationToken,
    ) -> Result<FileWriteGuard, StreamWait> {
        let slot = self.slot(FileKey { dev, ino });
        if let Ok(held) = Arc::clone(&slot.lock).try_write_owned() {
            return Ok(FileWriteGuard {
                held: Some(held),
                slot,
            });
        }
        if cancel.is_cancelled() {
            return Err(StreamWait::Cancelled);
        }
        if limit.is_zero() {
            return Err(StreamWait::TimedOut);
        }
        let held =
            block_on_wait(write_when_released(&slot, limit, cancel)).unwrap_or(Err(StreamWait::TimedOut))?;
        Ok(FileWriteGuard {
            held: Some(held),
            slot,
        })
    }

    /// The exclusive side once no stream of the file is open, waiting for open streams to end
    /// first. A stream that begins while this waits for the lock is seen by the count taken
    /// under the lock, which then lets go and waits again. Every wait, for the streams and for
    /// the lock, shares the one `limit` and ends on `cancel`. Blocks the calling thread.
    pub fn exclusive_when_idle(
        &self,
        streams: &StreamRegistry,
        dev: u64,
        ino: u64,
        limit: Duration,
        cancel: &CancellationToken,
    ) -> Result<FileWriteGuard, StreamWait> {
        let key = FileKey { dev, ino };
        let started = std::time::Instant::now();
        loop {
            streams.wait_idle(dev, ino, limit.saturating_sub(started.elapsed()), cancel)?;
            let guard = self.exclusive(dev, ino, limit.saturating_sub(started.elapsed()), cancel)?;
            if streams.active(key) == 0 {
                return Ok(guard);
            }
            drop(guard);
        }
    }

    /// The shared side of the file's lock.
    pub async fn shared(&self, key: FileKey) -> FileReadGuard {
        let slot = self.slot(key);
        let asking = Asking::new(&slot.waiting);
        let held = Arc::clone(&slot.lock).read_owned().await;
        drop(asking);
        #[cfg(test)]
        shared_held(key).await;
        FileReadGuard {
            held: Some(held),
            slot,
        }
    }

    /// The shared side of the file's lock, blocking the calling thread.
    pub fn shared_blocking(&self, key: FileKey) -> FileReadGuard {
        let slot = self.slot(key);
        let asking = Asking::new(&slot.waiting);
        let held = futures::executor::block_on(Arc::clone(&slot.lock).read_owned());
        drop(asking);
        #[cfg(test)]
        futures::executor::block_on(shared_held(key));
        FileReadGuard {
            held: Some(held),
            slot,
        }
    }

    /// The exclusive side if nobody holds the lock now.
    #[cfg(test)]
    pub(crate) fn try_exclusive(&self, key: FileKey) -> Option<FileWriteGuard> {
        let slot = self.slot(key);
        let held = Arc::clone(&slot.lock).try_write_owned().ok()?;
        Some(FileWriteGuard {
            held: Some(held),
            slot,
        })
    }

    /// The wait [`FileLocks::exclusive`] blocks on, as a future a test polls by hand.
    #[cfg(test)]
    pub(crate) fn exclusive_wait(
        &self,
        key: FileKey,
        limit: Duration,
        cancel: CancellationToken,
    ) -> impl std::future::Future<Output = Result<FileWriteGuard, StreamWait>> + Send + 'static {
        let slot = self.slot(key);
        async move {
            let held = write_when_released(&slot, limit, &cancel).await?;
            Ok(FileWriteGuard {
                held: Some(held),
                slot,
            })
        }
    }

    /// Readers that asked for the shared side and do not hold it yet.
    #[cfg(test)]
    pub(crate) fn readers_waiting(&self, key: FileKey) -> usize {
        let slots = self.slots.lock();
        slots
            .entries
            .get(&key)
            .and_then(Weak::upgrade)
            .map_or(0, |slot| slot.waiting.load(Ordering::SeqCst))
    }

    /// Writers that asked for the exclusive side and do not hold it yet.
    #[cfg(test)]
    pub(crate) fn writers_waiting(&self, key: FileKey) -> usize {
        let slots = self.slots.lock();
        slots
            .entries
            .get(&key)
            .and_then(Weak::upgrade)
            .map_or(0, |slot| slot.writers.load(Ordering::SeqCst))
    }
}

/// Takes the write side of `slot`'s lock once every holder has let go, trying again each time
/// one does, until `limit` passes or `cancel` fires. It counts as a waiting writer until it ends.
/// The wake is armed before each try, so a holder that lets go between the try and the wait is
/// never missed.
#[allow(
    clippy::disallowed_methods,
    reason = "a file lock's own wake between holders; a holder never waits on a gate root while it holds the file"
)]
async fn write_when_released(
    slot: &Slot,
    limit: Duration,
    cancel: &CancellationToken,
) -> Result<OwnedRwLockWriteGuard<()>, StreamWait> {
    let _waiting = Asking::new(&slot.writers);
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        let released = slot.released.notified();
        tokio::pin!(released);
        released.as_mut().enable();
        if let Ok(held) = Arc::clone(&slot.lock).try_write_owned() {
            return Ok(held);
        }
        tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(StreamWait::Cancelled),
            () = released => {}
            () = tokio::time::sleep_until(deadline) => return Err(StreamWait::TimedOut),
        }
    }
}

struct Streams {
    open: Mutex<HashMap<FileKey, usize>>,
    /// Moves on every stream end.
    ended: watch::Sender<u64>,
}

/// Every open stream of a library file. One process-wide registry is [`streams`].
pub struct StreamRegistry {
    inner: Arc<Streams>,
}

impl Default for StreamRegistry {
    fn default() -> StreamRegistry {
        StreamRegistry {
            inner: Arc::new(Streams {
                open: Mutex::new(HashMap::new()),
                ended: watch::Sender::new(0),
            }),
        }
    }
}

/// One open stream of a file; the count drops when this drops.
pub struct StreamGuard {
    streams: Arc<Streams>,
    key: FileKey,
}

impl Drop for StreamGuard {
    fn drop(&mut self) {
        {
            let mut open = self.streams.open.lock();
            if let Some(count) = open.get_mut(&self.key) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    open.remove(&self.key);
                }
            }
        }
        self.streams
            .ended
            .send_modify(|ended| *ended = ended.wrapping_add(1));
    }
}

/// Why a wait for a file's streams ended without them ending.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamWait {
    TimedOut,
    Cancelled,
}

impl StreamRegistry {
    /// Counts one stream of the file until the guard drops.
    pub fn begin(&self, key: FileKey) -> StreamGuard {
        *self.inner.open.lock().entry(key).or_insert(0) += 1;
        StreamGuard {
            streams: Arc::clone(&self.inner),
            key,
        }
    }

    /// Streams of the file open now.
    pub fn active(&self, key: FileKey) -> usize {
        self.inner.open.lock().get(&key).copied().unwrap_or(0)
    }

    /// Waits until no stream of the file is open, `cancel` fires, or `limit` passes. Blocks the
    /// calling thread: call it from a blocking thread.
    pub fn wait_idle(
        &self,
        dev: u64,
        ino: u64,
        limit: Duration,
        cancel: &CancellationToken,
    ) -> Result<(), StreamWait> {
        let key = FileKey { dev, ino };
        if self.active(key) == 0 {
            return Ok(());
        }
        if cancel.is_cancelled() {
            return Err(StreamWait::Cancelled);
        }
        if limit.is_zero() {
            return Err(StreamWait::TimedOut);
        }
        block_on_wait(self.wait_idle_async(key, limit, cancel)).unwrap_or(Err(StreamWait::TimedOut))
    }

    /// [`StreamRegistry::wait_idle`] for async callers.
    #[allow(
        clippy::disallowed_methods,
        clippy::disallowed_types,
        reason = "a stream registry's end signal; a stream's end never waits on a gate root"
    )]
    pub async fn wait_idle_async(
        &self,
        key: FileKey,
        limit: Duration,
        cancel: &CancellationToken,
    ) -> Result<(), StreamWait> {
        let mut ended = self.inner.ended.subscribe();
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            if self.active(key) == 0 {
                return Ok(());
            }
            tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(StreamWait::Cancelled),
                _ = ended.changed() => {}
                () = tokio::time::sleep_until(deadline) => return Err(StreamWait::TimedOut),
            }
        }
    }

    /// Waiters subscribed to stream ends now.
    #[cfg(test)]
    pub(crate) fn waiters(&self) -> usize {
        self.inner.ended.receiver_count()
    }
}

static LOCKS: LazyLock<Arc<FileLocks>> = LazyLock::new(|| Arc::new(FileLocks::default()));
static STREAMS: LazyLock<Arc<StreamRegistry>> = LazyLock::new(|| Arc::new(StreamRegistry::default()));

/// The process-wide file locks.
pub fn file_locks() -> Arc<FileLocks> {
    Arc::clone(&LOCKS)
}

/// The process-wide stream registry.
pub fn streams() -> Arc<StreamRegistry> {
    Arc::clone(&STREAMS)
}

/// Runs `read` holding the shared side of the file at `path`; a path that cannot be stat'd runs
/// it unlocked. Blocks the calling thread.
pub fn with_header_lock<T>(path: &Path, read: impl FnOnce() -> T) -> T {
    let _header = std::fs::metadata(path)
        .ok()
        .map(|meta| file_locks().shared_blocking(FileKey::of_path(path, &meta)));
    read()
}

/// A stream that counts as a stream of its file until it is dropped.
pub struct GuardedStream<S> {
    inner: S,
    _stream: StreamGuard,
}

impl<S> GuardedStream<S> {
    pub fn new(inner: S, stream: StreamGuard) -> GuardedStream<S> {
        GuardedStream {
            inner,
            _stream: stream,
        }
    }
}

impl<S: Stream + Unpin> Stream for GuardedStream<S> {
    type Item = S::Item;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<S::Item>> {
        Pin::new(&mut self.inner).poll_next(cx)
    }
}

/// What a header reader reads under the shared side: bytes before `head_end`, and from
/// `tail_from` to the end when set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeaderSpan {
    pub head_end: u64,
    pub tail_from: Option<u64>,
}

/// The tag bytes of a file of `total` bytes. The format comes from the file's first bytes, or
/// from `suffix` when they name none.
pub fn header_span<R: Read + Seek>(reader: &mut R, total: u64, suffix: &str) -> io::Result<HeaderSpan> {
    let format = match sniff_format(reader, total)? {
        Format::Other => format_for_suffix(suffix),
        known => known,
    };
    let head_end = audio_start(reader, format, total)?;
    let tail_from = if matches!(format, Format::Mpeg) && total >= ID3V1_TAIL {
        Some(total - ID3V1_TAIL)
    } else {
        None
    };
    Ok(HeaderSpan { head_end, tail_from })
}

/// The container a file's first bytes name; `Other` when they name none.
pub fn sniff_format<R: Read + Seek>(reader: &mut R, total: u64) -> io::Result<Format> {
    let mut head = [0u8; 12];
    let got = read_up_to(reader, 0, &mut head)?;
    let head = &head[..got];
    if head.len() >= 10 && head.starts_with(b"ID3") {
        let after = id3v2_end(head);
        if after + 4 <= total {
            let mut magic = [0u8; 4];
            if read_up_to(reader, after, &mut magic)? == 4 && &magic == b"fLaC" {
                return Ok(Format::Flac);
            }
        }
        return Ok(Format::Mpeg);
    }
    let format = if head.starts_with(b"fLaC") {
        Format::Flac
    } else if head.starts_with(b"OggS") {
        Format::Ogg
    } else if head.len() >= 8 && &head[4..8] == b"ftyp" {
        Format::Mp4
    } else if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WAVE" {
        Format::Wav
    } else if head.len() >= 12
        && &head[..4] == b"FORM"
        && (&head[8..12] == b"AIFF" || &head[8..12] == b"AIFC")
    {
        Format::Aiff
    } else if head.len() >= 2 && head[0] == 0xFF && head[1] & 0xE0 == 0xE0 {
        Format::Mpeg
    } else {
        Format::Other
    };
    Ok(format)
}

fn format_for_suffix(suffix: &str) -> Format {
    match suffix.to_ascii_lowercase().as_str() {
        "mp3" => Format::Mpeg,
        "flac" => Format::Flac,
        "ogg" | "oga" | "opus" => Format::Ogg,
        "m4a" | "m4b" | "m4p" | "mp4" => Format::Mp4,
        "wav" => Format::Wav,
        "aif" | "aiff" | "aifc" => Format::Aiff,
        _ => Format::Other,
    }
}

/// Where the audio starts: MP4 `mdat`, RIFF `data`, AIFF `SSND`, the first Ogg page with a
/// granule position, FLAC and MP3 after their tag region. 0 for an unknown or cut-short layout:
/// no byte of such a file is rewritten in place.
pub fn audio_start<R: Read + Seek>(reader: &mut R, format: Format, total: u64) -> io::Result<u64> {
    match audio_start_inner(reader, format, total) {
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(0),
        other => other,
    }
}

fn audio_start_inner<R: Read + Seek>(reader: &mut R, format: Format, total: u64) -> io::Result<u64> {
    match format {
        Format::Flac | Format::Mpeg => {
            let head = read_at(reader, 0, 10u64.min(total))?;
            let mut position = id3v2_end(&head);
            if position > total {
                // A tag that claims more bytes than the file holds: cut short.
                return Ok(0);
            }
            if matches!(format, Format::Mpeg) {
                return Ok(position);
            }
            if read_at(reader, position, 4)? != b"fLaC" {
                return Ok(0);
            }
            position += 4;
            loop {
                // A read past the end (no last block before it) answers 0 through `audio_start`.
                let block = read_at(reader, position, 4)?;
                let size = u64::from(block[1]) << 16 | u64::from(block[2]) << 8 | u64::from(block[3]);
                position += 4 + size;
                if position > total {
                    // A block that runs past the end of the file: cut short.
                    return Ok(0);
                }
                if block[0] & 0x80 != 0 {
                    return Ok(position);
                }
            }
        }
        Format::Mp4 => {
            let mut at = 0u64;
            while at.saturating_add(8) <= total {
                let head = read_at(reader, at, 8)?;
                let mut size = u64::from(u32::from_be_bytes([head[0], head[1], head[2], head[3]]));
                if size == 1 {
                    let large = read_at(reader, at + 8, 8)?;
                    size = u64::from_be_bytes(large.try_into().unwrap_or([0; 8]));
                    if size < 16 {
                        // A 64-bit size smaller than its own header.
                        return Ok(0);
                    }
                }
                if &head[4..8] == b"mdat" {
                    return Ok(at);
                }
                if size < 8 {
                    return Ok(0);
                }
                let Some(next) = at.checked_add(size) else {
                    return Ok(0);
                };
                at = next;
            }
            Ok(0)
        }
        Format::Wav | Format::Aiff => {
            let big = matches!(format, Format::Aiff);
            let audio_id: &[u8; 4] = if big { b"SSND" } else { b"data" };
            let mut at = 12u64;
            while at + 8 <= total {
                let head = read_at(reader, at, 8)?;
                let raw = [head[4], head[5], head[6], head[7]];
                let size = u64::from(if big {
                    u32::from_be_bytes(raw)
                } else {
                    u32::from_le_bytes(raw)
                });
                if &head[..4] == audio_id {
                    return Ok(at);
                }
                at += 8 + size + (size & 1);
            }
            Ok(0)
        }
        Format::Ogg => {
            let mut at = 0u64;
            while at + 27 <= total {
                let head = read_at(reader, at, 27)?;
                if &head[..4] != b"OggS" {
                    return Ok(0);
                }
                let granule = i64::from_le_bytes(head[6..14].try_into().unwrap_or([0; 8]));
                if granule > 0 {
                    return Ok(at);
                }
                let segments = u64::from(head[26]);
                let table = read_at(reader, at + 27, segments)?;
                let body: u64 = table.iter().map(|b| u64::from(*b)).sum();
                at += 27 + segments + body;
            }
            Ok(0)
        }
        Format::Other => Ok(0),
    }
}

/// The end of an ID3v2 tag at the start of `head`, or 0 when there is none.
fn id3v2_end(head: &[u8]) -> u64 {
    if head.len() >= 10 && &head[..3] == b"ID3" {
        let size = head[6..10]
            .iter()
            .fold(0u64, |s, b| (s << 7) | u64::from(*b & 0x7F));
        let footer = if head[5] & 0x10 != 0 { 10 } else { 0 };
        10 + size + footer
    } else {
        0
    }
}

fn read_at<R: Read + Seek>(reader: &mut R, at: u64, len: u64) -> io::Result<Vec<u8>> {
    reader.seek(SeekFrom::Start(at))?;
    let len = usize::try_from(len).map_err(|_| io::Error::from(io::ErrorKind::UnexpectedEof))?;
    let mut bytes = vec![0u8; len];
    reader.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// Fills as much of `buffer` as the file holds from `at`; the count read.
fn read_up_to<R: Read + Seek>(reader: &mut R, at: u64, buffer: &mut [u8]) -> io::Result<usize> {
    reader.seek(SeekFrom::Start(at))?;
    let mut got = 0;
    while got < buffer.len() {
        match reader.read(&mut buffer[got..])? {
            0 => break,
            n => got += n,
        }
    }
    Ok(got)
}
