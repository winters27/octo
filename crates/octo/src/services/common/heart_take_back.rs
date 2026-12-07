//! What Octo keeps while someone takes back a song heart whose download still runs: the heart
//! runs that are live, a mark per song and person whose cleanup waits for them, and arrival
//! numbers that order a star against an unstar. Memory only: a restart forgets all of it.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};

use octo_core::common::dotnet::to_lower_invariant;
use parking_lot::{Mutex, MutexGuard};
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

use super::acquisition_tracker::key_of;
use crate::services::gate::{RootSend, RootSignal};

/// A song and a person: the song's row key and the person's name, trimmed, in lower case.
pub(crate) type Pair = (String, String);

/// The pair of `person`'s heart of `provider:external_id`, or None for a blank id or person.
pub(crate) fn pair_of(provider: &str, external_id: &str, person: &str) -> Option<Pair> {
    let person = person.trim();
    if external_id.trim().is_empty() || person.is_empty() {
        return None;
    }
    Some((key_of(provider, external_id), to_lower_invariant(person)))
}

/// The names of `persons`, trimmed, in lower case, blanks and repeats left out.
pub(crate) fn names<'a>(persons: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for person in persons
        .into_iter()
        .map(str::trim)
        .filter(|person| !person.is_empty())
    {
        let person = to_lower_invariant(person);
        if !names.contains(&person) {
            names.push(person);
        }
    }
    names
}

/// A heart taken back while its download runs: today's removal runs once more for `who` when the
/// last run listing them ends.
#[derive(Debug, Clone)]
pub(crate) struct Mark {
    /// The arrival number of the newest unstar that set it; only ever raised.
    pub n: u64,
    pub provider: String,
    pub external_id: String,
    pub who: String,
}

/// What the cleaner is sent.
pub(crate) enum Clean {
    /// A song and person whose last run ended while marked.
    Pair(Pair),
    /// Answered once everything sent before it was handled.
    #[cfg(test)]
    #[allow(
        clippy::disallowed_types,
        reason = "test harness hold points; the test body holds no gate guard at these waits"
    )]
    Settle(tokio::sync::oneshot::Sender<()>),
}

/// One live registered heart run: the song key, the people listed on it, and an optional
/// cancellation token (set by an album-mode walk so taking back the trigger song stops the walk).
pub(crate) struct RunEntry {
    pub(crate) song: String,
    pub(crate) persons: Vec<String>,
    pub(crate) stop: Option<CancellationToken>,
}

/// The book's state, read and written only under its one lock.
#[derive(Default)]
pub(crate) struct BookState {
    next: u64,
    /// Unstar handlers open now, per song.
    open_unstars: HashMap<String, usize>,
    /// The newest star of each pair, kept only while an unstar of the song is open.
    starred: HashMap<String, HashMap<String, u64>>,
    pub(crate) marks: HashMap<Pair, Mark>,
    /// Per-pair sticky take-back signals awaited by chains and gate waits.
    mark_signals: HashMap<Pair, Vec<RootSend<bool>>>,
    /// Live heart runs: the song, the people each one lists, and any walk cancellation token.
    pub(crate) runs: HashMap<u64, RunEntry>,
    next_run: u64,
    /// People who took back a hold of a song while a run of theirs still listed them: when that
    /// run ends, they leave the row's owners if nothing of theirs is left on the song.
    pub(crate) leaving: HashSet<Pair>,
}

impl BookState {
    /// The next arrival number.
    pub(crate) fn number(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    /// Adds a live run of `song` listing `persons` (already as [`names`] gives them).
    pub(crate) fn register(&mut self, song: &str, persons: Vec<String>) -> u64 {
        self.next_run += 1;
        self.runs.insert(
            self.next_run,
            RunEntry {
                song: song.to_string(),
                persons,
                stop: None,
            },
        );
        self.next_run
    }

    /// Adds a live run of `song` listing `persons` carrying a `stop` token cancelled on take-back.
    #[allow(dead_code)]
    pub(crate) fn register_with_stop(
        &mut self,
        song: &str,
        persons: Vec<String>,
        stop: CancellationToken,
    ) -> u64 {
        self.next_run += 1;
        self.runs.insert(
            self.next_run,
            RunEntry {
                song: song.to_string(),
                persons,
                stop: Some(stop),
            },
        );
        self.next_run
    }

    /// Cancels the `stop` token of every live run entry listing `pair`.
    pub(crate) fn cancel_stops(&self, pair: &Pair) {
        for entry in self.runs.values() {
            if entry.song == pair.0
                && entry.persons.contains(&pair.1)
                && let Some(stop) = &entry.stop
            {
                stop.cancel();
            }
        }
    }

    /// Whether a live run lists the pair's person for the pair's song.
    pub(crate) fn lists(&self, pair: &Pair) -> bool {
        self.runs
            .values()
            .any(|entry| entry.song == pair.0 && entry.persons.contains(&pair.1))
    }

    /// The people the live runs of the song (a row key) list, as [`names`] gives them.
    pub(crate) fn people_of(&self, song: &str) -> Vec<String> {
        self.runs
            .values()
            .filter(|entry| entry.song == song)
            .flat_map(|entry| entry.persons.iter().cloned())
            .collect()
    }

    /// Whether a star of the pair numbered above `n` has run its section while an unstar of the
    /// song is open.
    pub(crate) fn starred_after(&self, pair: &Pair, n: u64) -> bool {
        self.starred
            .get(&pair.0)
            .and_then(|people| people.get(&pair.1))
            .is_some_and(|star| *star > n)
    }

    /// Notes the star `n` of the pair while an unstar of its song is open.
    pub(crate) fn note_star(&mut self, pair: &Pair, n: u64) {
        if self.open_unstars.get(&pair.0).copied().unwrap_or(0) == 0 {
            return;
        }
        let star = self
            .starred
            .entry(pair.0.clone())
            .or_default()
            .entry(pair.1.clone())
            .or_insert(0);
        *star = (*star).max(n);
    }

    /// Sets the pair's mark and wakes every subscriber watching it; an older mark's number is only
    /// ever raised.
    pub(crate) fn set_mark(&mut self, pair: Pair, mut mark: Mark) {
        if let Some(known) = self.marks.get(&pair) {
            mark.n = mark.n.max(known.n);
        }
        if let Some(signals) = self.mark_signals.get_mut(&pair) {
            signals.retain(|signal| {
                if signal.receiver_count() == 0 {
                    return false;
                }
                signal.send(true);
                true
            });
            if signals.is_empty() {
                self.mark_signals.remove(&pair);
            }
        }
        self.marks.insert(pair, mark);
    }

    /// Removes the pair's mark while leaving any already-subscribed signals latched at `true` so
    /// a waiting chain or gate check cannot miss a take-back that cleanup already cleared.
    pub(crate) fn remove_mark(&mut self, pair: &Pair) -> Option<Mark> {
        let removed = self.marks.remove(pair);
        if let Some(signals) = self.mark_signals.get_mut(pair) {
            signals.retain(|signal| signal.receiver_count() > 0);
            if signals.is_empty() {
                self.mark_signals.remove(pair);
            }
        }
        removed
    }

    /// Raises an existing mark of the pair to at least `n`; no mark, nothing.
    pub(crate) fn raise_mark(&mut self, pair: &Pair, n: u64) {
        if let Some(mark) = self.marks.get_mut(pair) {
            mark.n = mark.n.max(n);
        }
    }

    /// Returns a sticky [`RootSignal`] reflecting whether `pair` is already marked taken back or
    /// receives a subsequent [`Self::set_mark`].
    pub(crate) fn subscribe_mark(&mut self, pair: Pair) -> RootSignal<bool> {
        self.mark_signals.retain(|_, signals| {
            signals.retain(|sender| sender.receiver_count() > 0);
            !signals.is_empty()
        });
        let marked = self.marks.contains_key(&pair);
        let sender = RootSend::new(marked);
        let signal = sender.subscribe();
        self.mark_signals.entry(pair).or_default().push(sender);
        signal
    }
}

/// The book: one lock over its state, and the channel to the cleaner once a mark was set.
pub(crate) struct HeartBook {
    state: Mutex<BookState>,
    pub(crate) cleaner: OnceLock<UnboundedSender<Clean>>,
    #[cfg(test)]
    pub(crate) seams: Seams,
}

/// The book's lock, held.
pub(crate) struct BookGuard<'a> {
    guard: MutexGuard<'a, BookState>,
}

impl std::ops::Deref for BookGuard<'_> {
    type Target = BookState;
    fn deref(&self) -> &BookState {
        &self.guard
    }
}

impl std::ops::DerefMut for BookGuard<'_> {
    fn deref_mut(&mut self) -> &mut BookState {
        &mut self.guard
    }
}

impl HeartBook {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(HeartBook {
            state: Mutex::new(BookState::default()),
            cleaner: OnceLock::new(),
            #[cfg(test)]
            seams: Seams::default(),
        })
    }

    /// The book's one lock. Never taken twice on one thread, never across an await, and always
    /// before any store's lock.
    pub(crate) fn lock(&self) -> BookGuard<'_> {
        #[cfg(not(test))]
        let guard = self.state.lock();
        #[cfg(test)]
        let guard = self.test_lock();
        BookGuard { guard }
    }

    /// Whether the book's lock is held now, for tests that watch where ends are told.
    #[cfg(test)]
    pub(crate) fn locked(&self) -> bool {
        self.state.is_locked()
    }

    /// A guard for the run registered as `id`, which drops it.
    pub(crate) fn wrap(self: &Arc<Self>, id: u64) -> HeartRun {
        HeartRun {
            book: Arc::clone(self),
            id,
        }
    }

    /// Registers a walk run listing `person` for `(provider, external_id)` with a `stop` token
    /// cancelled when `person` takes back the trigger song.
    #[allow(dead_code)]
    pub(crate) fn register_walk_run(
        self: &Arc<Self>,
        provider: &str,
        external_id: &str,
        person: &str,
        stop: CancellationToken,
    ) -> Option<HeartRun> {
        let pair = pair_of(provider, external_id, person)?;
        let id = self.lock().register_with_stop(&pair.0, vec![pair.1], stop);
        Some(self.wrap(id))
    }

    /// Subscribes to the take-back mark signal for `(provider, external_id, person)`.
    pub(crate) fn take_back_signal(
        &self,
        provider: &str,
        external_id: &str,
        person: &str,
    ) -> Option<RootSignal<bool>> {
        let pair = pair_of(provider, external_id, person)?;
        Some(self.lock().subscribe_mark(pair))
    }

    /// Numbers an unstar of `songs` (row keys) as it arrives, and keeps them open until the
    /// answer drops.
    pub(crate) fn arrive_unstar(self: &Arc<Self>, songs: Vec<String>) -> UnstarArrival {
        let mut book = self.lock();
        let n = book.number();
        for song in &songs {
            *book.open_unstars.entry(song.clone()).or_insert(0) += 1;
        }
        drop(book);
        UnstarArrival {
            book: Arc::clone(self),
            n,
            songs,
        }
    }
}

/// A live heart run: while it lives, a mark of a person it lists waits. Dropped by the outermost
/// future that runs the work, however that ends.
pub(crate) struct HeartRun {
    book: Arc<HeartBook>,
    id: u64,
}

impl Drop for HeartRun {
    fn drop(&mut self) {
        #[cfg(test)]
        if let Some(hook) = self.book.seams.on_run_drop.lock().clone() {
            hook(&self.book, self.id);
        }
        let ended: Vec<Pair> = {
            let mut book = self.book.lock();
            match book.runs.remove(&self.id) {
                Some(entry) => entry
                    .persons
                    .into_iter()
                    .map(|person| (entry.song.clone(), person))
                    .filter(|pair| {
                        (book.marks.contains_key(pair) || book.leaving.contains(pair)) && !book.lists(pair)
                    })
                    .collect(),
                None => Vec::new(),
            }
        };
        if let Some(cleaner) = self.book.cleaner.get() {
            for pair in ended {
                let _ = cleaner.send(Clean::Pair(pair));
            }
        }
        #[cfg(test)]
        self.book.seams.live.send_modify(|n| *n += 1);
    }
}

/// An unstar's arrival: its number, and its songs kept open until it drops.
pub(crate) struct UnstarArrival {
    book: Arc<HeartBook>,
    pub n: u64,
    songs: Vec<String>,
}

impl Drop for UnstarArrival {
    fn drop(&mut self) {
        let mut book = self.book.lock();
        for song in &self.songs {
            let left = match book.open_unstars.get_mut(song) {
                Some(open) => {
                    *open = open.saturating_sub(1);
                    *open
                }
                None => 0,
            };
            if left == 0 {
                book.open_unstars.remove(song);
                book.starred.remove(song);
            }
        }
    }
}

/// How long a test waits on any seam or barrier before it fails.
#[cfg(test)]
pub(crate) const TEST_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

#[cfg(test)]
thread_local! {
    static DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
impl Drop for BookGuard<'_> {
    fn drop(&mut self) {
        DEPTH.with(|depth| depth.set(0));
    }
}

/// A pause a test arms in async code: the seam says it was reached, then waits to be let go.
#[cfg(test)]
#[allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]
#[derive(Default)]
pub(crate) struct Pause {
    pub reached: tokio::sync::Notify,
    pub go: tokio::sync::Notify,
}

/// A pause a test arms in synchronous code, met under the book's lock.
#[cfg(test)]
pub(crate) struct StdPause {
    pub reached: std::sync::mpsc::SyncSender<()>,
    pub go: std::sync::mpsc::Receiver<()>,
}

/// Drop observer invoked before [`HeartRun::drop`] acquires the book lock.
#[cfg(test)]
pub(crate) type RunDropHook = Arc<dyn Fn(&HeartBook, u64) + Send + Sync>;

/// The test seams, one set per book.
#[cfg(test)]
#[allow(
    clippy::disallowed_types,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]
pub(crate) struct Seams {
    pub contended: tokio::sync::watch::Sender<u64>,
    pub live: tokio::sync::watch::Sender<u64>,
    pub cleaned: tokio::sync::watch::Sender<u64>,
    pub ended: tokio::sync::watch::Sender<bool>,
    pub stops: std::sync::atomic::AtomicBool,
    pub panic_next_clean_up: std::sync::atomic::AtomicBool,
    /// How many times a cleanup's unwind guard showed a row again.
    pub unwind_unhides: std::sync::atomic::AtomicU64,
    pub take_back_off: std::sync::atomic::AtomicBool,
    pub in_take_back: Mutex<Option<StdPause>>,
    /// Met once an album chain's end found a person's heart of the album gone.
    pub in_album_left: Mutex<Option<StdPause>>,
    pub before_take_back: Mutex<Option<Arc<Pause>>>,
    pub after_take_back: Mutex<Option<Arc<Pause>>>,
    pub before_star_section: Mutex<Option<Arc<Pause>>>,
    pub after_star_section: Mutex<Option<Arc<Pause>>>,
    /// Invoked at the top of `HeartRun::drop` before taking `book.lock()`.
    pub on_run_drop: Mutex<Option<RunDropHook>>,
}

#[cfg(test)]
#[allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]
impl Default for Seams {
    fn default() -> Self {
        Seams {
            contended: tokio::sync::watch::Sender::new(0),
            live: tokio::sync::watch::Sender::new(0),
            cleaned: tokio::sync::watch::Sender::new(0),
            ended: tokio::sync::watch::Sender::new(false),
            stops: std::sync::atomic::AtomicBool::new(true),
            panic_next_clean_up: std::sync::atomic::AtomicBool::new(false),
            unwind_unhides: std::sync::atomic::AtomicU64::new(0),
            take_back_off: std::sync::atomic::AtomicBool::new(false),
            in_take_back: Mutex::new(None),
            in_album_left: Mutex::new(None),
            before_take_back: Mutex::new(None),
            after_take_back: Mutex::new(None),
            before_star_section: Mutex::new(None),
            after_star_section: Mutex::new(None),
            on_run_drop: Mutex::new(None),
        }
    }
}

#[cfg(test)]
#[allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]
impl HeartBook {
    fn test_lock(&self) -> MutexGuard<'_, BookState> {
        assert_eq!(
            DEPTH.with(std::cell::Cell::get),
            0,
            "the heart book's lock was taken again on the same thread"
        );
        let guard = match self.state.try_lock() {
            Some(guard) => guard,
            None => {
                self.seams.contended.send_modify(|n| *n += 1);
                self.state.lock()
            }
        };
        DEPTH.with(|depth| depth.set(1));
        guard
    }

    /// Meets an armed async pause: says it was reached, then waits to be let go.
    pub(crate) async fn pause(seam: &Mutex<Option<Arc<Pause>>>) {
        let armed = seam.lock().clone();
        if let Some(pause) = armed {
            pause.reached.notify_one();
            tokio::time::timeout(TEST_WAIT, pause.go.notified())
                .await
                .expect("a test pause was let go");
        }
    }

    /// Meets the armed pause inside a take-back, once: says it was reached, then waits.
    pub(crate) fn pause_in_take_back(&self) {
        Self::meet(&self.seams.in_take_back);
    }

    /// The same inside the end of an album chain.
    pub(crate) fn pause_in_album_left(&self) {
        Self::meet(&self.seams.in_album_left);
    }

    fn meet(seam: &Mutex<Option<StdPause>>) {
        let armed = seam.lock().take();
        if let Some(pause) = armed {
            let _ = pause.reached.send(());
            pause
                .go
                .recv_timeout(TEST_WAIT)
                .expect("the take-back pause was let go");
        }
    }

    /// A live run of `person` for the song, as a test holds one.
    pub(crate) fn register_run(
        self: &Arc<Self>,
        provider: &str,
        external_id: &str,
        persons: &[&str],
    ) -> HeartRun {
        let id = self
            .lock()
            .register(&key_of(provider, external_id), names(persons.iter().copied()));
        self.wrap(id)
    }

    /// The mark's number for the pair, if marked.
    pub(crate) fn marked(&self, provider: &str, external_id: &str, who: &str) -> Option<u64> {
        let pair = pair_of(provider, external_id, who)?;
        self.lock().marks.get(&pair).map(|mark| mark.n)
    }

    async fn wait_watch<T: Clone>(sender: &tokio::sync::watch::Sender<T>, done: impl FnMut(&T) -> bool) {
        let mut receiver = sender.subscribe();
        tokio::time::timeout(TEST_WAIT, receiver.wait_for(done))
            .await
            .expect("a test barrier was reached in time")
            .expect("the barrier's sender is alive");
    }

    pub(crate) async fn wait_cleaned(&self, k: u64) {
        Self::wait_watch(&self.seams.cleaned, |n| *n >= k).await;
    }

    pub(crate) async fn wait_contended(&self, k: u64) {
        Self::wait_watch(&self.seams.contended, |n| *n >= k).await;
    }

    pub(crate) async fn wait_live(&self, k: u64) {
        Self::wait_watch(&self.seams.live, |n| *n >= k).await;
    }

    pub(crate) async fn wait_ended(&self) {
        Self::wait_watch(&self.seams.ended, |ended| *ended).await;
    }

    /// Answers once everything sent to the cleaner so far was handled; at once with no cleaner.
    pub(crate) async fn settle(&self) {
        let Some(cleaner) = self.cleaner.get() else {
            return;
        };
        let (done, wait) = tokio::sync::oneshot::channel();
        if cleaner.send(Clean::Settle(done)).is_err() {
            return;
        }
        let _ = tokio::time::timeout(TEST_WAIT, wait)
            .await
            .expect("the cleaner settled in time");
    }

    /// Waits until no run lists the pair, then settles the cleaner.
    pub(crate) async fn quiet(&self, provider: &str, external_id: &str, who: &str) {
        let Some(pair) = pair_of(provider, external_id, who) else {
            return;
        };
        let mut live = self.seams.live.subscribe();
        let wait = async {
            while self.lock().lists(&pair) {
                live.changed().await.expect("the live sender is alive");
            }
        };
        tokio::time::timeout(TEST_WAIT, wait)
            .await
            .expect("the pair's runs ended in time");
        self.settle().await;
    }
}

#[cfg(test)]
#[path = "heart_take_back_tests.rs"]
mod tests;
