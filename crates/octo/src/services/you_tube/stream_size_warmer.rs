//! Learns, in the background, what the rows of outside songs went out without: the exact size of
//! the stream the song's next play gets, that video's own length, and its loudness, so the next
//! answer that lists them carries them. Plays and searches learn most of it as they go (the shim
//! names the stream in the same run that picks it, and every `/stream` answer names its length);
//! this fills what nothing else reached, and settles one song at once when an answer waits on it.
//!
//! Gentle on YouTube by construction, since every lookup costs one extraction: at most
//! `Subsonic:StreamSizeWarmPerMinute` lookups a minute ([`PER_MINUTE`] by default, 0 turns them
//! off, settle's included), [`CONCURRENT`] at a time, one queued entry per song in one of two
//! queues (sizes; lengths and loudness, one turn in [`SIZE_TURNS_PER_FACTS_TURN`] + 1), and a
//! full queue drops new rows rather than growing. A song with no video yet is searched for only
//! when the answer that listed it had at most [`SEARCH_LISTING_MAX`] outside rows. A lookup the
//! shim answered with nothing is not asked again for the same song, video and fact until the pin,
//! or the shim's or yt-dlp's version, changes. After [`BREAKER_MISSES`] lookups in a row the shim
//! could not answer, one scout at a time goes until one is answered.
//!
//! Loudness ahead: the next songs of a play's queue and the first songs of a served list are
//! asked of the shim's queue (`/loudness/set`), and one held `/loudness/done` request per Octo
//! brings each measurement back the moment it ends; with nothing waiting in the shim, the feed
//! waits for Octo's next ask, never for a timer.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;
use indexmap::{IndexMap, IndexSet};
use octo_core::soulseek::row_facts::{FactsWanted, RowFacts, ServeShape};
use octo_core::soulseek::stream_facts::LoudnessState;
use octo_core::soulseek::{SoulseekRouting, StreamFacts};
use octo_subsonic::subsonic_response_builder::IdRegistry;
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
#[allow(
    clippy::disallowed_types,
    reason = "a network fetch's or encoder's progress, never a root's result"
)]
use tokio::sync::Notify;
use tokio::sync::{Semaphore, watch};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use super::you_tube_resolver::{
    CompletionState, Failure, Lane, Lookup, Loudness, LoudnessClass, LoudnessDone, LoudnessSetAnswer,
    ShimFeatures, YouTubeResolver,
};
use crate::middleware::serve_context;
use crate::services::prefetch::held_files::{Held, ServeBranch, next_play, serve_branch, served_row_facts};
use crate::services::soulseek::song_video_pick::{VideoPick, VideoPicker};
use crate::services::soulseek::{ExternalIdRegistry, RoutingFacts, SharedRouting};

/// How many songs can wait at once, both queues together; past this, new rows are dropped.
pub const QUEUE_CAPACITY: usize = 512;
/// Lookups started per minute when the setting does not say otherwise.
pub const PER_MINUTE: usize = 5;
/// Background lookups running at once, at most.
pub const CONCURRENT: usize = 1;
/// The most outside rows an answer may list for its unpinned songs to be searched for.
pub const SEARCH_LISTING_MAX: usize = 50;
/// Lookups in a row the shim could not answer that open the breaker.
pub const BREAKER_MISSES: u32 = 5;
/// Turns of the size queue for every turn of the lengths-and-loudness queue.
pub const SIZE_TURNS_PER_FACTS_TURN: usize = 3;
/// Settle's picks at once: getSong's waits never take more of the shim than this.
pub const SETTLE_AT_ONCE: usize = 1;
/// The next songs of one caller whose loudness is asked for.
pub const NEXT_ASKS: usize = 3;
/// The callers whose loudness asks are kept; one more forgets the oldest caller's asks.
pub const MAX_CALLERS: usize = 21;
/// How many answered misses are remembered; the oldest go first.
const MEMO_MAX: usize = 4096;
/// How many videos' askers are remembered for the completions; the oldest go first.
const INTEREST_MAX: usize = 4096;

/// What the shim answered a lookup with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// It named what was asked for, or some of it.
    Answered,
    /// It answered, with nothing for this song.
    Miss,
    /// It could not answer (busy, a timeout, another status, unreachable).
    Transient,
    /// Nothing was asked.
    Nothing,
}

/// A fact the warmer asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Fact {
    Pick,
    Size,
    Seconds,
    Loudness,
}

/// Where the warmer asks: the shim, through the play's own picker.
#[async_trait]
pub trait StreamFactsSource: Send + Sync {
    /// The facts of a video (`/facts`, background lane).
    async fn facts(&self, video_id: &str) -> Lookup<StreamFacts>;
    /// The warmer's pick for the song ([`VideoPicker::warm_pick`]): the play's own pick, adopting a
    /// video pinned meanwhile, for a song whose takes mark nothing.
    async fn pick(&self, id: &str, routing: &SharedRouting, lane: Lane) -> VideoPick;
    /// What the shim's last answer said it can do.
    fn features(&self) -> ShimFeatures;
    /// A number that moves whenever the shim's or yt-dlp's version changes.
    fn features_epoch(&self) -> u64;
    /// Waits until the shim answers anything but a loudness request.
    async fn next_answer(&self);
    /// `/loudness/set`.
    async fn loudness_set(
        &self,
        caller: &str,
        class: LoudnessClass,
        videos: &[String],
    ) -> Result<LoudnessSetAnswer, Failure>;
    /// `/loudness/done`.
    async fn loudness_done(&self, boot: Option<&str>, after: u64) -> Result<LoudnessDone, Failure>;
    /// Seconds remaining while the shim's background or interactive cooldown is active.
    fn rate_limited_for(&self) -> Option<u64> {
        None
    }
}

/// The shim, as the warmer asks it: the resolver for facts and loudness, the play's picker for
/// picks.
pub struct ShimSource {
    resolver: Arc<YouTubeResolver>,
    picker: Arc<VideoPicker>,
}

impl ShimSource {
    pub fn new(resolver: Arc<YouTubeResolver>, picker: Arc<VideoPicker>) -> Self {
        ShimSource { resolver, picker }
    }
}

#[async_trait]
impl StreamFactsSource for ShimSource {
    async fn facts(&self, video_id: &str) -> Lookup<StreamFacts> {
        self.resolver.facts_lookup(video_id, Lane::Background).await
    }

    async fn pick(&self, id: &str, routing: &SharedRouting, lane: Lane) -> VideoPick {
        self.picker.warm_pick(id, routing, lane).await
    }

    fn features(&self) -> ShimFeatures {
        self.resolver.features()
    }

    fn features_epoch(&self) -> u64 {
        self.resolver.features_epoch()
    }

    async fn next_answer(&self) {
        self.resolver.next_answer().await;
    }

    async fn loudness_set(
        &self,
        caller: &str,
        class: LoudnessClass,
        videos: &[String],
    ) -> Result<LoudnessSetAnswer, Failure> {
        self.resolver.loudness_set(caller, class, videos).await
    }

    async fn loudness_done(&self, boot: Option<&str>, after: u64) -> Result<LoudnessDone, Failure> {
        self.resolver.loudness_done(boot, after).await
    }

    fn rate_limited_for(&self) -> Option<u64> {
        self.resolver.bg_rate_limited_for()
    }
}

/// The caller key a loudness ask is filed under: a hash of the player key, so no name reaches the
/// shim.
pub fn loudness_caller(player_key: &str) -> String {
    let hash = Sha256::digest(player_key.as_bytes());
    hash.iter().take(8).map(|byte| format!("{byte:02x}")).collect()
}

/// A sliding minute of lookup starts.
#[derive(Debug)]
pub struct RateWindow {
    per_minute: usize,
    starts: VecDeque<Instant>,
}

impl RateWindow {
    pub fn new(per_minute: usize) -> Self {
        RateWindow {
            per_minute: per_minute.max(1),
            starts: VecDeque::new(),
        }
    }

    /// Lookups a minute from now on.
    pub fn set_per_minute(&mut self, per_minute: usize) {
        self.per_minute = per_minute.max(1);
    }

    /// None when a lookup may start at `now` (and counts it); else how long to wait first.
    pub fn wait_before_next(&mut self, now: Instant) -> Option<Duration> {
        const MINUTE: Duration = Duration::from_secs(60);
        while self
            .starts
            .front()
            .is_some_and(|start| now.duration_since(*start) >= MINUTE)
        {
            self.starts.pop_front();
        }
        if self.starts.len() < self.per_minute {
            self.starts.push_back(now);
            return None;
        }
        let oldest = *self.starts.front()?;
        Some(MINUTE.saturating_sub(now.duration_since(oldest)))
    }

    /// Like [`Self::wait_before_next`], plus enforces a minimum gap of `60s / per_minute` between
    /// consecutive background starts so a listing never fires a burst into YouTube.
    pub fn wait_before_next_paced(&mut self, now: Instant) -> Option<Duration> {
        const MINUTE: Duration = Duration::from_secs(60);
        while self
            .starts
            .front()
            .is_some_and(|start| now.duration_since(*start) >= MINUTE)
        {
            self.starts.pop_front();
        }
        let divisor = u32::try_from(self.per_minute).unwrap_or(u32::MAX);
        let min_gap = MINUTE / divisor;
        let gap_wait = self.starts.back().and_then(|last| {
            let elapsed = now.duration_since(*last);
            (elapsed < min_gap).then(|| min_gap - elapsed)
        });
        let window_wait = if self.starts.len() >= self.per_minute {
            self.starts
                .front()
                .map(|oldest| MINUTE.saturating_sub(now.duration_since(*oldest)))
        } else {
            None
        };
        match (gap_wait, window_wait) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => {
                self.starts.push_back(now);
                None
            }
        }
    }

    /// Whether a lookup may start at `now`, counting it when it may; never waits.
    pub fn try_start(&mut self, now: Instant) -> bool {
        self.wait_before_next(now).is_none()
    }
}

/// Counts lookups the shim could not answer in a row. Open after [`BREAKER_MISSES`] of them: one
/// scout at a time then, until one is answered (any answer, an empty one included, closes it).
#[derive(Debug, Default)]
pub struct Breaker {
    misses: u32,
    open: bool,
    scouting: bool,
}

impl Breaker {
    /// One lookup ended with `outcome`. True when this one opened the breaker.
    pub fn record(&mut self, outcome: Outcome) -> bool {
        match outcome {
            Outcome::Answered | Outcome::Miss => {
                self.misses = 0;
                self.open = false;
                false
            }
            Outcome::Transient => {
                self.misses += 1;
                if self.misses >= BREAKER_MISSES && !self.open {
                    self.open = true;
                    return true;
                }
                false
            }
            Outcome::Nothing => false,
        }
    }

    /// Whether lookups go one scout at a time.
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Takes the one scout's turn while open: true when no scout runs.
    fn take_scout(&mut self) -> bool {
        if self.scouting {
            return false;
        }
        self.scouting = true;
        true
    }

    /// The scout's lookup ended: another may go.
    fn scout_done(&mut self) {
        self.scouting = false;
    }
}

/// How a flight ended, as a joiner reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlightEnd {
    /// A video was picked (or adopted).
    Picked(String),
    /// Every lookup answered, and none had a video.
    Answered,
    /// A lookup could not answer, or the flight ended without one.
    Busy,
}

impl FlightEnd {
    pub fn of(pick: &VideoPick) -> FlightEnd {
        match pick {
            VideoPick::Picked(hit) => FlightEnd::Picked(hit.video_id.clone()),
            VideoPick::None => FlightEnd::Answered,
            VideoPick::Busy => FlightEnd::Busy,
        }
    }
}

/// The plays' own picks running, one per registered song id, so a settle of the song joins the
/// play's pick instead of searching again.
#[derive(Default)]
pub struct PickFlights {
    #[allow(
        clippy::disallowed_types,
        reason = "a network fetch's or encoder's progress, never a root's result"
    )]
    plays: Mutex<HashMap<String, (u64, watch::Receiver<Option<FlightEnd>>)>>,
    next: AtomicU64,
}

impl PickFlights {
    /// Registers a play's pick of the song registered under `id`; it lands with
    /// [`PlayFlight::land`] (a flight dropped unlanded ends as [`FlightEnd::Busy`]).
    pub fn play(self: &Arc<Self>, id: &str) -> PlayFlight {
        #[allow(
            clippy::disallowed_methods,
            reason = "a network fetch's or encoder's progress, never a root's result"
        )]
        let (sender, receiver) = watch::channel(None);
        let generation = self.next.fetch_add(1, Ordering::SeqCst);
        self.plays.lock().insert(id.to_string(), (generation, receiver));
        PlayFlight {
            flights: Arc::clone(self),
            id: id.to_string(),
            generation,
            sender: Some(sender),
        }
    }

    /// The running play pick of the song registered under `id`, to join.
    #[allow(
        clippy::disallowed_types,
        reason = "a network fetch's or encoder's progress, never a root's result"
    )]
    pub fn joining(&self, id: &str) -> Option<watch::Receiver<Option<FlightEnd>>> {
        self.plays
            .lock()
            .get(id)
            .filter(|(_, end)| end.borrow().is_none())
            .map(|(_, end)| end.clone())
    }
}

/// A play's pick, registered in [`PickFlights`].
pub struct PlayFlight {
    flights: Arc<PickFlights>,
    id: String,
    generation: u64,
    sender: Option<watch::Sender<Option<FlightEnd>>>,
}

impl PlayFlight {
    pub fn land(mut self, end: FlightEnd) {
        if let Some(sender) = self.sender.take() {
            sender.send_replace(Some(end));
        }
    }
}

impl Drop for PlayFlight {
    fn drop(&mut self) {
        if let Some(sender) = self.sender.take() {
            sender.send_replace(Some(FlightEnd::Busy));
        }
        let mut plays = self.flights.plays.lock();
        if plays
            .get(&self.id)
            .is_some_and(|(generation, _)| *generation == self.generation)
        {
            plays.remove(&self.id);
        }
    }
}

/// One of settle's flights, as its waiters hold it.
#[derive(Clone)]
struct Flight {
    generation: u64,
    #[allow(
        clippy::disallowed_types,
        reason = "a network fetch's or encoder's progress, never a root's result"
    )]
    end: watch::Receiver<Option<FlightEnd>>,
    /// Cancelled when the last waiter leaves before it landed: a flight still waiting for its
    /// gate then becomes a want instead.
    abandon: CancellationToken,
    /// The waiters holding it now.
    waiters: Arc<AtomicUsize>,
}

impl Flight {
    #[allow(
        clippy::disallowed_types,
        reason = "a network fetch's or encoder's progress, never a root's result"
    )]
    fn new(end: watch::Receiver<Option<FlightEnd>>, generation: u64) -> Self {
        Flight {
            generation,
            end,
            abandon: CancellationToken::new(),
            waiters: Arc::new(AtomicUsize::new(0)),
        }
    }
}

/// Ensures a settle flight publishes an end and removes its own `settles` entry on normal finish,
/// cancellation, or panic.
struct SettleGuard {
    warmer: Arc<StreamSizeWarmer>,
    key: String,
    generation: u64,
    sender: Option<watch::Sender<Option<FlightEnd>>>,
}

impl SettleGuard {
    fn land(mut self, end: FlightEnd) {
        if let Some(sender) = self.sender.take() {
            sender.send_replace(Some(end));
        }
    }
}

impl Drop for SettleGuard {
    fn drop(&mut self) {
        if let Some(sender) = self.sender.take() {
            sender.send_replace(Some(FlightEnd::Busy));
        }
        let mut settles = self.warmer.settles.lock();
        if settles
            .get(&self.key)
            .is_some_and(|flight| flight.generation == self.generation)
        {
            settles.remove(&self.key);
        }
    }
}

/// The outside rows of the answer being built: how many, and which facts each went out without.
#[derive(Debug, Default)]
struct Listing {
    rows: usize,
    wanted: Vec<(String, FactsWanted)>,
}

tokio::task_local! {
    static LISTING: RefCell<Listing>;
}

/// Which queue a song waits in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Which {
    Size,
    Facts,
}

/// The two queues and what waits in them.
#[derive(Debug, Default)]
struct Queues {
    size: VecDeque<String>,
    facts: VecDeque<String>,
    queued: HashMap<String, Which>,
    /// Songs whose want allowed the search that pins a video.
    search: HashSet<String>,
    turn: usize,
}

impl Queues {
    fn len(&self) -> usize {
        self.size.len() + self.facts.len()
    }

    /// The next song: one turn of the facts queue for every [`SIZE_TURNS_PER_FACTS_TURN`] of the
    /// size queue, either queue alone when the other is empty.
    fn pop(&mut self) -> Option<String> {
        self.turn = self.turn.wrapping_add(1);
        let facts_turn = self.turn.is_multiple_of(SIZE_TURNS_PER_FACTS_TURN + 1);
        if facts_turn {
            self.facts.pop_front().or_else(|| self.size.pop_front())
        } else {
            self.size.pop_front().or_else(|| self.facts.pop_front())
        }
    }

    fn remove(&mut self, id: &str) {
        self.size.retain(|known| known != id);
        self.facts.retain(|known| known != id);
        self.queued.remove(id);
        self.search.remove(id);
    }
}

/// One ask's key: the hashed caller and the class.
type AskKey = (String, LoudnessClass);

/// The most videos one caller's play or list asks keep; they go to the shim [`NEXT_ASKS`] to a
/// set.
const MERGED_MAX: usize = 4 * NEXT_ASKS;

/// The loudness asks Octo keeps and who asked for each video.
#[derive(Debug, Default)]
struct LoudnessAsks {
    /// Each caller's asks of a class, (song id, video) in the caller's order; the oldest ask first
    /// (an ask again moves to the end). At most [`MAX_CALLERS`] callers.
    asks: IndexMap<AskKey, Vec<(String, String)>>,
    /// The song ids an ask named, for its resend once one of them is pinned.
    by_ids: HashMap<AskKey, Vec<String>>,
    /// Songs with no video yet, and the asks waiting for their pin, oldest first; at most
    /// [`INTEREST_MAX`].
    waiting_pins: IndexMap<String, Vec<AskKey>>,
    /// Asks to send, oldest first.
    unsent: IndexSet<AskKey>,
    /// Who asked for each video, and who plays it.
    interest: IndexMap<String, Vec<String>>,
    /// Whether an ask the shim refused was logged yet.
    refusal_logged: bool,
}

impl LoudnessAsks {
    /// Keeps `videos` as `key`'s ask, at the end, forgetting the oldest caller past the cap. A
    /// next ask replaces the caller's next ask; a play or list ask joins the caller's earlier one
    /// of its class (a video asked again moves to the end), keeping the newest [`MERGED_MAX`].
    fn keep(&mut self, key: AskKey, videos: Vec<(String, String)>) {
        let mut kept = self.asks.shift_remove(&key).unwrap_or_default();
        if key.1 == LoudnessClass::Next {
            kept = videos;
        } else {
            for asked in videos {
                kept.retain(|(_, video)| *video != asked.1);
                kept.push(asked);
            }
            let over = kept.len().saturating_sub(MERGED_MAX);
            kept.drain(..over);
        }
        self.asks.insert(key.clone(), kept);
        self.unsent.shift_remove(&key);
        self.unsent.insert(key);
        loop {
            let callers: IndexSet<String> = self.asks.keys().map(|(caller, _)| caller.clone()).collect();
            if callers.len() <= MAX_CALLERS {
                break;
            }
            let Some(oldest) = callers.first().cloned() else {
                break;
            };
            self.asks.retain(|(caller, _), _| *caller != oldest);
            self.unsent.retain(|(caller, _)| *caller != oldest);
            self.by_ids.retain(|(caller, _), _| *caller != oldest);
            self.waiting_pins.retain(|_, keys| {
                keys.retain(|(caller, _)| *caller != oldest);
                !keys.is_empty()
            });
        }
    }

    /// Notes that `key`'s ask waits for the song `id`'s pin.
    fn wait_for_pin(&mut self, id: String, key: AskKey) {
        let waiting = self.waiting_pins.entry(id).or_default();
        if !waiting.contains(&key) {
            waiting.push(key);
        }
        while self.waiting_pins.len() > INTEREST_MAX {
            self.waiting_pins.shift_remove_index(0);
        }
    }

    /// Forgets who asked for each video no kept ask names (a play's interest included): after a
    /// new shim run nothing it measures was asked before.
    fn keep_asked_interest(&mut self) {
        let asked: HashSet<String> = self
            .asks
            .values()
            .flat_map(|asked| asked.iter().map(|(_, video)| video.clone()))
            .collect();
        self.interest.retain(|video, _| asked.contains(video));
    }
}

/// Lookups a minute, read at every use so a change applies at once.
pub type PerMinute = Arc<dyn Fn() -> usize + Send + Sync>;

/// The background learner, and the id registry the response builder reads row facts through (so
/// every row that goes out without a fact asks it to learn it).
pub struct StreamSizeWarmer {
    registry: Arc<ExternalIdRegistry>,
    source: Arc<dyn StreamFactsSource>,
    per_minute: PerMinute,
    queues: Mutex<Queues>,
    #[allow(
        clippy::disallowed_types,
        reason = "a network fetch's or encoder's progress, never a root's result"
    )]
    wake: Notify,
    memo: Mutex<IndexMap<(String, String, Fact), u64>>,
    epoch_seen: AtomicU64,
    breaker: Mutex<Breaker>,
    window: Mutex<RateWindow>,
    gate: Arc<Semaphore>,
    settle_gate: Arc<Semaphore>,
    settles: Mutex<HashMap<String, Flight>>,
    next_settle_gen: AtomicU64,
    flights: Arc<PickFlights>,
    loudness: Mutex<LoudnessAsks>,
    /// Told when an ask waits to be sent.
    #[allow(
        clippy::disallowed_types,
        reason = "a network fetch's or encoder's progress, never a root's result"
    )]
    sends_wake: Notify,
    /// Told (with a stored permit) when the shim has work Octo waits on: a set answer that queued
    /// something, or a play's interest in a video.
    #[allow(
        clippy::disallowed_types,
        reason = "a network fetch's or encoder's progress, never a root's result"
    )]
    feed_wake: Notify,
    me: Weak<StreamSizeWarmer>,
    /// Settle's joins of a running flight, for tests that wait on one.
    #[cfg(test)]
    joins: AtomicUsize,
}

fn is_extra_video(video: &str) -> bool {
    video.starts_with("sc:") || video.starts_with("bc:")
}

fn extra_media_ref(raw: &RoutingFacts) -> bool {
    raw.pinned.as_deref().is_some_and(is_extra_video)
}

impl StreamSizeWarmer {
    pub fn new(registry: Arc<ExternalIdRegistry>, source: Arc<dyn StreamFactsSource>) -> Self {
        StreamSizeWarmer {
            registry,
            epoch_seen: AtomicU64::new(source.features_epoch()),
            source,
            per_minute: Arc::new(|| PER_MINUTE),
            queues: Mutex::new(Queues::default()),
            #[allow(
                clippy::disallowed_types,
                clippy::disallowed_methods,
                reason = "a network fetch's or encoder's progress, never a root's result"
            )]
            wake: Notify::new(),
            memo: Mutex::new(IndexMap::new()),
            breaker: Mutex::new(Breaker::default()),
            window: Mutex::new(RateWindow::new(PER_MINUTE)),
            gate: Arc::new(Semaphore::new(CONCURRENT)),
            settle_gate: Arc::new(Semaphore::new(SETTLE_AT_ONCE)),
            settles: Mutex::new(HashMap::new()),
            next_settle_gen: AtomicU64::new(1),
            flights: Arc::new(PickFlights::default()),
            loudness: Mutex::new(LoudnessAsks::default()),
            #[allow(
                clippy::disallowed_types,
                clippy::disallowed_methods,
                reason = "a network fetch's or encoder's progress, never a root's result"
            )]
            sends_wake: Notify::new(),
            #[allow(
                clippy::disallowed_types,
                clippy::disallowed_methods,
                reason = "a network fetch's or encoder's progress, never a root's result"
            )]
            feed_wake: Notify::new(),
            me: Weak::new(),
            #[cfg(test)]
            joins: AtomicUsize::new(0),
        }
    }

    /// Reads the lookups a minute from `per_minute` (0 turns the lookups off).
    pub fn with_per_minute(mut self, per_minute: PerMinute) -> Self {
        self.per_minute = per_minute;
        self
    }

    /// The warmer, shared: settle's flights outlive the request that started them. Every pin the
    /// registry lands (a play's, a pick's, a person's) sends again the loudness asks that waited
    /// for it.
    pub fn shared(self) -> Arc<Self> {
        let warmer = Arc::new_cyclic(|me| StreamSizeWarmer {
            me: me.clone(),
            ..self
        });
        let weak = Arc::downgrade(&warmer);
        warmer.registry.on_pinned(Arc::new(move |id: &str| {
            if let Some(warmer) = weak.upgrade() {
                warmer.pin_landed(id);
            }
        }));
        warmer
    }

    /// The pick flights a play's own pick registers with.
    pub fn flights(&self) -> Arc<PickFlights> {
        Arc::clone(&self.flights)
    }

    /// The videos of the kept ask of class `class` for the player under `player`, in their kept
    /// order; empty when there is none. For tests.
    #[cfg(test)]
    pub(crate) fn asked_videos(&self, player: &str, class: LoudnessClass) -> Vec<String> {
        let asked = self
            .loudness
            .lock()
            .asks
            .get(&(loudness_caller(player), class))
            .cloned()
            .unwrap_or_default();
        asked.into_iter().map(|(_, video)| video).collect()
    }

    /// Lookups a minute now; 0 when they are off.
    pub fn per_minute(&self) -> usize {
        (self.per_minute)()
    }

    /// A version change of the shim or yt-dlp ends every answered miss and failed loudness mark.
    pub(crate) fn check_epoch(&self) {
        let now = self.source.features_epoch();
        if self.epoch_seen.swap(now, Ordering::SeqCst) != now {
            self.memo.lock().clear();
            self.registry.forget_failed_loudness();
        }
    }

    fn memo_key(id: &str, video: Option<&str>, fact: Fact) -> (String, String, Fact) {
        (id.to_string(), video.unwrap_or("").to_string(), fact)
    }

    fn memo_has(&self, id: &str, video: Option<&str>, fact: Fact) -> bool {
        let epoch = self.source.features_epoch();
        self.memo
            .lock()
            .get(&Self::memo_key(id, video, fact))
            .is_some_and(|at| *at == epoch)
    }

    fn remember_miss(&self, id: &str, video: Option<&str>, fact: Fact) {
        let epoch = self.source.features_epoch();
        let mut memo = self.memo.lock();
        memo.shift_remove(&Self::memo_key(id, video, fact));
        memo.insert(Self::memo_key(id, video, fact), epoch);
        while memo.len() > MEMO_MAX {
            memo.shift_remove_index(0);
        }
    }

    fn interested(&self, video: Option<&str>) -> bool {
        video.is_some_and(|video| self.loudness.lock().interest.contains_key(video))
    }

    /// What a row of the song still lacks that the shim can name: the size of the pin's stream
    /// (or, with no video, the search that pins one), the next video's length while the shim
    /// names lengths, and a queued loudness nobody waits on while the shim measures it. An
    /// answered miss is not asked again.
    pub(crate) fn wanted_of(&self, raw: &RoutingFacts) -> FactsWanted {
        let features = self.source.features();
        let video = raw.video.as_deref();
        let on_pin = video.is_some() && raw.video == raw.pinned;
        FactsWanted {
            size: match video {
                None => !self.memo_has(&raw.id, None, Fact::Pick),
                Some(_) => on_pin && raw.facts.size.is_none() && !self.memo_has(&raw.id, video, Fact::Size),
            },
            seconds: video.is_some()
                && features.has("seconds")
                && raw.seconds.is_none()
                && !self.memo_has(&raw.id, video, Fact::Seconds),
            loudness: on_pin
                && features.has("loudness")
                && raw.facts.loudness == LoudnessState::Queued
                && !self.interested(video)
                && !self.memo_has(&raw.id, video, Fact::Loudness),
        }
    }

    /// Queues `song_id` for what its rows lack, a song with no video only when `search` allows
    /// the search that would pin one. True when it was queued (or moved up).
    pub fn want(&self, song_id: &str, search: bool) -> bool {
        self.want_facts(
            song_id,
            FactsWanted {
                size: true,
                seconds: true,
                loudness: true,
            },
            search,
        )
    }

    /// A row of the song went out lacking `wanted`: noted in the answer's listing when called
    /// inside one, else queued at once with no search.
    pub fn facts_wanted(&self, song_id: &str, wanted: FactsWanted) {
        let noted =
            LISTING.try_with(|listing| listing.borrow_mut().wanted.push((song_id.to_string(), wanted)));
        if noted.is_err() {
            self.want_facts(song_id, wanted, false);
        }
    }

    /// [`Self::want`] for the facts `wanted` names, as far as the song still lacks them. A song
    /// waiting in the size queue that now lacks a length or loudness moves to the other queue.
    pub fn want_facts(&self, song_id: &str, wanted: FactsWanted, search: bool) -> bool {
        if song_id.is_empty() || self.per_minute() == 0 {
            return false;
        }
        self.check_epoch();
        let Some(raw) = self.registry.row_facts_raw(song_id).filter(|raw| raw.registered) else {
            return false;
        };
        if extra_media_ref(&raw) {
            return false;
        }
        let lacks = self.wanted_of(&raw);
        let size = wanted.size && lacks.size && (raw.video.is_some() || search);
        let seconds = wanted.seconds && lacks.seconds;
        let loudness = wanted.loudness && lacks.loudness;
        if !size && !seconds && !loudness {
            return false;
        }
        let which = if seconds || loudness {
            Which::Facts
        } else {
            Which::Size
        };
        {
            let mut queues = self.queues.lock();
            match queues.queued.get(&raw.id).copied() {
                Some(Which::Facts) => return false,
                Some(Which::Size) if which == Which::Size => return false,
                Some(Which::Size) => {
                    queues.size.retain(|known| *known != raw.id);
                    queues.facts.push_back(raw.id.clone());
                    queues.queued.insert(raw.id.clone(), Which::Facts);
                }
                None => {
                    if queues.len() >= QUEUE_CAPACITY {
                        return false;
                    }
                    match which {
                        Which::Size => queues.size.push_back(raw.id.clone()),
                        // A loudness read-back of a song that plays next goes first.
                        Which::Facts if loudness => queues.facts.push_front(raw.id.clone()),
                        Which::Facts => queues.facts.push_back(raw.id.clone()),
                    }
                    queues.queued.insert(raw.id.clone(), which);
                }
            }
            if search {
                queues.search.insert(raw.id.clone());
            }
        }
        self.wake.notify_one();
        true
    }

    /// Runs `answer`, the building of one answer, noting the outside rows it lists and what each
    /// went out without; then queues them, their searches only when the answer listed at most
    /// [`SEARCH_LISTING_MAX`] outside rows.
    pub async fn listing<F: Future>(&self, answer: F) -> F::Output {
        let (output, listing) = LISTING
            .scope(RefCell::new(Listing::default()), async {
                let output = answer.await;
                let listing = LISTING.with(|listing| std::mem::take(&mut *listing.borrow_mut()));
                (output, listing)
            })
            .await;
        let search = listing.rows <= SEARCH_LISTING_MAX;
        for (song_id, wanted) in &listing.wanted {
            self.want_facts(song_id, *wanted, search);
        }
        output
    }

    /// Learns what one song lacks: with no video, the play's own pick (adopting a video pinned
    /// meanwhile), only when its want allowed the search; with one, that video's facts. Facts of
    /// the pin go on the routing, a waiting choice's length on its record.
    pub async fn warm_one(&self, song_id: &str) -> Outcome {
        self.check_epoch();
        let search = self.queues.lock().search.remove(song_id);
        let Some(raw) = self.registry.row_facts_raw(song_id).filter(|raw| raw.registered) else {
            return Outcome::Nothing;
        };
        if raw.video.is_some() {
            return self.facts_of(&raw).await;
        }
        if !search || self.memo_has(&raw.id, None, Fact::Pick) {
            return Outcome::Nothing;
        }
        // A play's pick or settle's of the song is running: its pin lands without a second search.
        if self.pick_running(&raw.id) {
            return Outcome::Nothing;
        }
        let Some(routing) = self.registry.peek_song(&raw.id) else {
            return Outcome::Nothing;
        };
        match self.source.pick(&raw.id, &routing, Lane::Background).await {
            VideoPick::Picked(_) => {
                self.pin_landed(&raw.id);
                // The pick's own run may have named the stream; what it did not is asked now.
                match self.registry.row_facts_raw(&raw.id) {
                    Some(now)
                        if now.video.is_some() && (now.facts.size.is_none() || now.seconds.is_none()) =>
                    {
                        self.facts_of(&now).await
                    }
                    _ => Outcome::Answered,
                }
            }
            VideoPick::None => {
                self.remember_miss(&raw.id, None, Fact::Pick);
                // No video to measure: nothing waits for this song's pin.
                self.loudness.lock().waiting_pins.shift_remove(&raw.id);
                Outcome::Miss
            }
            VideoPick::Busy => Outcome::Transient,
        }
    }

    /// Whether a play's own pick or settle's pick of the song registered under `id` runs now.
    fn pick_running(&self, id: &str) -> bool {
        self.flights.joining(id).is_some()
            || self
                .settles
                .lock()
                .get(&format!("pick\n{id}"))
                .is_some_and(|flight| flight.end.borrow().is_none())
    }

    /// The facts of the video the next play of `raw` starts on.
    async fn facts_of(&self, raw: &RoutingFacts) -> Outcome {
        let Some(video) = raw.video.clone() else {
            return Outcome::Nothing;
        };
        let lists_seconds = self.source.features().has("seconds");
        match self.source.facts(&video).await {
            Lookup::Found(facts) => {
                if raw.video == raw.pinned {
                    self.registry.remember_stream(&raw.id, &video, &facts);
                    // The shim holds no measurement of it queued: a song still marked queued is
                    // back to nothing known, so it may be asked for again.
                    if facts.loudness == LoudnessState::None && raw.facts.loudness == LoudnessState::Queued {
                        self.registry.clear_queued_loudness(&raw.id, &video);
                    }
                } else {
                    self.registry.fill_choice_seconds(&raw.id, &video, facts.seconds);
                }
                if facts.size.is_none() {
                    self.remember_miss(&raw.id, Some(&video), Fact::Size);
                }
                if facts.seconds.is_none() && lists_seconds {
                    self.remember_miss(&raw.id, Some(&video), Fact::Seconds);
                }
                if facts.loudness == LoudnessState::Failed {
                    self.remember_miss(&raw.id, Some(&video), Fact::Loudness);
                }
                Outcome::Answered
            }
            Lookup::None => {
                self.remember_miss(&raw.id, Some(&video), Fact::Size);
                if lists_seconds {
                    self.remember_miss(&raw.id, Some(&video), Fact::Seconds);
                }
                Outcome::Miss
            }
            Lookup::Failed(_) => Outcome::Transient,
        }
    }

    /// A lookup of `song_id` ended with `outcome`; `scout` when it was the open breaker's scout.
    fn done(&self, song_id: &str, outcome: Outcome, scout: bool) {
        self.queues.lock().queued.remove(song_id);
        let opened = {
            let mut breaker = self.breaker.lock();
            let opened = breaker.record(outcome);
            if scout {
                breaker.scout_done();
            }
            opened
        };
        if opened {
            warn!(
                "Stream lookups go one at a time: the last {BREAKER_MISSES} could not be answered by the shim"
            );
        }
        self.wake.notify_one();
    }

    /// Whether the lookups go one scout at a time.
    pub fn breaker_open(&self) -> bool {
        self.breaker.lock().is_open()
    }

    /// Takes one start of the setting's minute for a flight, without waiting.
    fn take_start(&self) -> bool {
        let mut window = self.window.lock();
        window.set_per_minute(self.per_minute());
        window.try_start(Instant::now())
    }

    /// The next song to look up, or None when nothing waits.
    fn next_turn(&self) -> Option<String> {
        self.queues.lock().pop()
    }

    /// Puts a song back at the front of its queue.
    fn requeue_front(&self, id: &str) {
        let mut queues = self.queues.lock();
        match queues.queued.get(id).copied() {
            Some(Which::Facts) => queues.facts.push_front(id.to_string()),
            Some(Which::Size) => queues.size.push_front(id.to_string()),
            None => {}
        }
    }

    /// The worker: takes queued songs at most the setting's lookups a minute, [`CONCURRENT`] at a
    /// time, one scout at a time while the breaker is open, until shutdown. Waits on work only,
    /// and on the setting's pace.
    pub async fn run(self: Arc<Self>, token: CancellationToken) -> anyhow::Result<()> {
        'outer: loop {
            let id = loop {
                if token.is_cancelled() {
                    return Ok(());
                }
                if let Some(id) = self.next_turn() {
                    break id;
                }
                #[allow(
                    clippy::disallowed_methods,
                    reason = "a network fetch's or encoder's progress, never a root's result"
                )]
                {
                    tokio::select! {
                        () = token.cancelled() => return Ok(()),
                        () = self.wake.notified() => {}
                    }
                }
            };
            let per_minute = self.per_minute();
            if per_minute == 0 {
                // Turned off while it waited: dropped, free to be listed again.
                self.queues.lock().remove(&id);
                continue;
            }
            if let Some(secs) = self.source.rate_limited_for() {
                self.requeue_front(&id);
                tokio::select! {
                    () = token.cancelled() => return Ok(()),
                    () = tokio::time::sleep(Duration::from_secs(secs.max(1))) => {}
                }
                continue 'outer;
            }
            // Some(true): this lookup is the open breaker's scout; None: a scout is out.
            let scout = {
                let mut breaker = self.breaker.lock();
                if !breaker.is_open() {
                    Some(false)
                } else if breaker.take_scout() {
                    Some(true)
                } else {
                    None
                }
            };
            let Some(scout) = scout else {
                // A scout is out: this one waits for its answer.
                self.requeue_front(&id);
                #[allow(
                    clippy::disallowed_methods,
                    reason = "a network fetch's or encoder's progress, never a root's result"
                )]
                {
                    tokio::select! {
                        () = token.cancelled() => return Ok(()),
                        () = self.wake.notified() => {}
                    }
                }
                continue;
            };
            loop {
                if let Some(secs) = self.source.rate_limited_for() {
                    if scout {
                        self.breaker.lock().scout_done();
                    }
                    self.requeue_front(&id);
                    tokio::select! {
                        () = token.cancelled() => return Ok(()),
                        () = tokio::time::sleep(Duration::from_secs(secs.max(1))) => {}
                    }
                    continue 'outer;
                }
                let wait = {
                    let mut window = self.window.lock();
                    window.set_per_minute(per_minute);
                    window.wait_before_next_paced(Instant::now())
                };
                let Some(wait) = wait else { break };
                tokio::select! {
                    () = token.cancelled() => {
                        if scout {
                            self.breaker.lock().scout_done();
                        }
                        return Ok(());
                    }
                    () = tokio::time::sleep(wait) => {}
                }
            }
            let permit = tokio::select! {
                () = token.cancelled() => {
                    if scout {
                        self.breaker.lock().scout_done();
                    }
                    return Ok(());
                }
                permit = Arc::clone(&self.gate).acquire_owned() => permit?,
            };
            let warmer = Arc::clone(&self);
            tokio::spawn(async move {
                let outcome = warmer.warm_one(&id).await;
                warmer.done(&id, outcome, scout);
                debug!("stream facts lookup done for {id}: {outcome:?}");
                drop(permit);
            });
        }
    }

    // ---- Settle: one song at once, for an answer that waits ----------------------------------

    /// Settles the length of the song under `id` for an answer that waits up to `wait`: nothing
    /// for an unregistered id or a known length, and nothing asked for a pinned song while the
    /// shim names no lengths; for a song with no video, the pick flight (a play's own pick
    /// running is joined); for a video with no length, that video's facts. Every flight takes a
    /// start of the warmer's minute and obeys an open breaker, else it is a want; `wait` zero
    /// (the setting off) is a want and no wait. A shared flight is abandoned only when its last
    /// waiter leaves.
    pub async fn settle_now(&self, id: &str, wait: Duration) {
        self.check_epoch();
        let Some(raw) = self.registry.row_facts_raw(id).filter(|raw| raw.registered) else {
            return;
        };
        if extra_media_ref(&raw) {
            return;
        }
        if raw.seconds.is_some() {
            return;
        }
        if raw.video.is_some() && !self.source.features().has("seconds") {
            return;
        }
        if wait.is_zero() || self.per_minute() == 0 || self.source.rate_limited_for().is_some() {
            self.want(&raw.id, true);
            return;
        }
        let deadline = tokio::time::Instant::now() + wait;
        let mut may_join = true;
        loop {
            let (flight, joined) = match raw.video.clone() {
                None => match self.pick_flight(&raw.id, may_join) {
                    Some(found) => found,
                    None => return,
                },
                Some(video) => match self.facts_flight(&raw, &video) {
                    Some(flight) => (flight, false),
                    None => return,
                },
            };
            flight.waiters.fetch_add(1, Ordering::SeqCst);
            let mut end = flight.end.clone();
            let landed = tokio::time::timeout_at(deadline, async {
                loop {
                    if let Some(landed) = end.borrow().clone() {
                        return Some(landed);
                    }
                    #[allow(
                        clippy::disallowed_methods,
                        reason = "a network fetch's or encoder's progress, never a root's result"
                    )]
                    if end.changed().await.is_err() {
                        return None;
                    }
                }
            })
            .await;
            let last = flight.waiters.fetch_sub(1, Ordering::SeqCst) == 1;
            match landed {
                // A joined play's pick that could not answer: settle picks for itself.
                Ok(Some(FlightEnd::Busy)) if joined => may_join = false,
                Ok(_) => return,
                Err(_) => {
                    if last {
                        flight.abandon.cancel();
                    }
                    return;
                }
            }
        }
    }

    /// The pick flight of the song registered under `id`, and whether it is a play's pick that
    /// was joined: a play's own pick running (when `may_join`), else settle's own, else a new one
    /// on the shim's urgent tier behind settle's gate. None when it became a want.
    fn pick_flight(&self, id: &str, may_join: bool) -> Option<(Flight, bool)> {
        if may_join && let Some(end) = self.flights.joining(id) {
            #[cfg(test)]
            self.joins.fetch_add(1, Ordering::SeqCst);
            return Some((Flight::new(end, 0), true));
        }
        let key = format!("pick\n{id}");
        if let Some(running) = self
            .settles
            .lock()
            .get(&key)
            .filter(|flight| flight.end.borrow().is_none())
            .cloned()
        {
            #[cfg(test)]
            self.joins.fetch_add(1, Ordering::SeqCst);
            return Some((running, false));
        }
        if self.memo_has(id, None, Fact::Pick) {
            return None;
        }
        let Some(me) = self.me.upgrade() else {
            self.want(id, true);
            return None;
        };
        if self.breaker_open() {
            self.want(id, true);
            return None;
        }
        let (flight, guard) = {
            let mut settles = self.settles.lock();
            if let Some(running) = settles
                .get(&key)
                .filter(|flight| flight.end.borrow().is_none())
                .cloned()
            {
                #[cfg(test)]
                self.joins.fetch_add(1, Ordering::SeqCst);
                return Some((running, false));
            }
            #[allow(
                clippy::disallowed_methods,
                reason = "a network fetch's or encoder's progress, never a root's result"
            )]
            let (sender, end) = watch::channel(None);
            let generation = self.next_settle_gen.fetch_add(1, Ordering::SeqCst);
            let flight = Flight::new(end, generation);
            settles.insert(key.clone(), flight.clone());
            let guard = SettleGuard {
                warmer: Arc::clone(&me),
                key,
                generation,
                sender: Some(sender),
            };
            (flight, guard)
        };
        let (id, abandon) = (id.to_string(), flight.abandon.clone());
        tokio::spawn(async move {
            let guard = guard;
            let permit = tokio::select! {
                permit = Arc::clone(&me.settle_gate).acquire_owned() => permit.ok(),
                () = abandon.cancelled() => None,
            };
            let end = match permit {
                None => {
                    // Its last waiter left before it got the gate: a want, paced as every want is.
                    me.want(&id, true);
                    FlightEnd::Busy
                }
                // A start of the warmer's minute is taken once the flight holds the gate: none left
                // makes it a want, paced as every want is.
                Some(_permit) if !me.take_start() => {
                    me.want(&id, true);
                    FlightEnd::Busy
                }
                Some(_permit) => match me.registry.peek_song(&id) {
                    Some(routing) => {
                        let pick = me.source.pick(&id, &routing, Lane::Urgent).await;
                        if matches!(pick, VideoPick::None) {
                            me.remember_miss(&id, None, Fact::Pick);
                            me.loudness.lock().waiting_pins.shift_remove(&id);
                        }
                        FlightEnd::of(&pick)
                    }
                    None => FlightEnd::Answered,
                },
            };
            if matches!(end, FlightEnd::Picked(_)) {
                me.pin_landed(&id);
                // A pick whose run named no length leaves the length to the queue.
                if me
                    .registry
                    .row_facts_raw(&id)
                    .is_some_and(|raw| raw.seconds.is_none())
                {
                    me.want_facts(
                        &id,
                        FactsWanted {
                            size: false,
                            seconds: true,
                            loudness: false,
                        },
                        false,
                    );
                }
            }
            guard.land(end);
        });
        Some((flight, false))
    }

    /// The facts flight of `video`, the video the song's next play starts on: on the background
    /// lane with a start of the warmer's minute and one of its lookup slots, else a want.
    fn facts_flight(&self, raw: &RoutingFacts, video: &str) -> Option<Flight> {
        if self.memo_has(&raw.id, Some(video), Fact::Seconds) {
            return None;
        }
        let key = format!("facts\n{}\n{video}", raw.id);
        if let Some(running) = self
            .settles
            .lock()
            .get(&key)
            .filter(|flight| flight.end.borrow().is_none())
            .cloned()
        {
            #[cfg(test)]
            self.joins.fetch_add(1, Ordering::SeqCst);
            return Some(running);
        }
        let Some(me) = self.me.upgrade() else {
            self.want(&raw.id, false);
            return None;
        };
        if self.breaker_open() {
            self.want(&raw.id, false);
            return None;
        }
        let Ok(permit) = Arc::clone(&self.gate).try_acquire_owned() else {
            self.want(&raw.id, false);
            return None;
        };
        let (flight, guard) = {
            let mut settles = self.settles.lock();
            if let Some(running) = settles
                .get(&key)
                .filter(|flight| flight.end.borrow().is_none())
                .cloned()
            {
                drop(permit);
                #[cfg(test)]
                self.joins.fetch_add(1, Ordering::SeqCst);
                return Some(running);
            }
            #[allow(
                clippy::disallowed_methods,
                reason = "a network fetch's or encoder's progress, never a root's result"
            )]
            let (sender, end) = watch::channel(None);
            let generation = self.next_settle_gen.fetch_add(1, Ordering::SeqCst);
            let flight = Flight::new(end, generation);
            settles.insert(key.clone(), flight.clone());
            let guard = SettleGuard {
                warmer: Arc::clone(&me),
                key,
                generation,
                sender: Some(sender),
            };
            (flight, guard)
        };
        let raw = raw.clone();
        tokio::spawn(async move {
            let guard = guard;
            // It holds a lookup slot: a start of the warmer's minute now, else a want.
            let outcome = if me.take_start() {
                me.facts_of(&raw).await
            } else {
                me.want(&raw.id, false);
                Outcome::Transient
            };
            drop(permit);
            guard.land(match outcome {
                Outcome::Transient => FlightEnd::Busy,
                _ => FlightEnd::Answered,
            });
        });
        Some(flight)
    }

    // ---- Loudness ahead ----------------------------------------------------------------------

    /// Asks the loudness of the songs `ids` for the player under `player` (hashed into the caller
    /// key) as `class`: each id's next video; an id with no video yet is wanted with its search
    /// allowed, and the caller's ask is sent again once its pin lands.
    pub fn ask_loudness_for(&self, player: &str, class: LoudnessClass, ids: &[String]) {
        // A new shim or yt-dlp version first ends the failed marks, so they are asked again.
        self.check_epoch();
        if player.is_empty() {
            return;
        }
        let caller = loudness_caller(player);
        self.loudness
            .lock()
            .by_ids
            .insert((caller.clone(), class), ids.to_vec());
        self.ask_ids(&caller, class, ids);
    }

    fn ask_ids(&self, caller: &str, class: LoudnessClass, ids: &[String]) {
        let mut pairs = Vec::new();
        for id in ids {
            let Some(raw) = self.registry.row_facts_raw(id).filter(|raw| raw.registered) else {
                continue;
            };
            match raw.video {
                // SoundCloud and Bandcamp refs have no loudness endpoint.
                Some(video) if is_extra_video(&video) => {}
                // Known, or failed for this shim and yt-dlp: nothing to ask.
                Some(_) if matches!(raw.facts.loudness, LoudnessState::Known | LoudnessState::Failed) => {}
                Some(video) => pairs.push((raw.id, video)),
                None => {
                    self.want(&raw.id, true);
                    self.loudness
                        .lock()
                        .wait_for_pin(raw.id, (caller.to_string(), class));
                }
            }
        }
        self.ask_loudness(caller, class, &pairs);
    }

    /// The song under `id` was just pinned (the registry's pin hook, or a pick of this warmer):
    /// every ask that waited for it goes again.
    fn pin_landed(&self, id: &str) {
        let waiting: Vec<(AskKey, Vec<String>)> = {
            let mut asks = self.loudness.lock();
            let keys = asks.waiting_pins.shift_remove(id).unwrap_or_default();
            keys.into_iter()
                .filter_map(|key| asks.by_ids.get(&key).cloned().map(|ids| (key, ids)))
                .collect()
        };
        for ((caller, class), ids) in waiting {
            self.ask_ids(&caller, class, &ids);
        }
    }

    /// Asks the shim to measure the loudness of `videos` (song id, video) for `caller` as
    /// `class`: a next ask replaces the caller's earlier next ask (at most [`NEXT_ASKS`]), a play
    /// or list ask joins the caller's earlier one of its class. Sent at once while the shim
    /// measures loudness, [`NEXT_ASKS`] videos to a set; kept and sent once it says it does (or
    /// after the completions feed reconnects).
    pub fn ask_loudness(&self, caller: &str, class: LoudnessClass, videos: &[(String, String)]) {
        if caller.is_empty() {
            return;
        }
        let videos: Vec<(String, String)> = videos
            .iter()
            .filter(|(id, video)| !id.is_empty() && !video.is_empty())
            .take(if class == LoudnessClass::Next {
                NEXT_ASKS
            } else {
                MERGED_MAX
            })
            .cloned()
            .collect();
        {
            let mut asks = self.loudness.lock();
            for (id, video) in &videos {
                Self::interest_in(&mut asks, video, id);
            }
            asks.keep((caller.to_string(), class), videos);
        }
        self.sends_wake.notify_one();
    }

    /// Notes that the song under `id` plays `video`, so a measurement of it reaches the song;
    /// `wake` when the shim measures it now (a play it streams), which wakes an idle feed.
    pub fn note_interest(&self, video: &str, id: &str, wake: bool) {
        if video.is_empty() || id.is_empty() {
            return;
        }
        Self::interest_in(&mut self.loudness.lock(), video, id);
        if wake {
            self.feed_wake.notify_one();
        }
    }

    fn interest_in(asks: &mut LoudnessAsks, video: &str, id: &str) {
        let ids = asks.interest.entry(video.to_string()).or_default();
        if !ids.iter().any(|known| known == id) {
            ids.push(id.to_string());
        }
        while asks.interest.len() > INTEREST_MAX {
            asks.interest.shift_remove_index(0);
        }
    }

    /// The songs a measurement of `video` reaches: its askers, and every song pinned to it.
    fn ids_for_video(&self, video: &str) -> Vec<String> {
        let mut ids = self
            .loudness
            .lock()
            .interest
            .get(video)
            .cloned()
            .unwrap_or_default();
        for id in self.registry.ids_pinned_to(video) {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        ids
    }

    fn apply_loudness(&self, video: &str, measured: Loudness) {
        let facts = StreamFacts {
            track_gain: Some(measured.track_gain),
            track_peak: measured.track_peak,
            loudness: LoudnessState::Known,
            ..Default::default()
        };
        for id in self.ids_for_video(video) {
            self.registry.remember_stream(&id, video, &facts);
        }
    }

    fn apply_set_answer(&self, answer: &LoudnessSetAnswer) {
        for (video, measured) in &answer.known {
            self.apply_loudness(video, *measured);
        }
        for video in &answer.failed {
            self.apply_completion(video, CompletionState::Failed);
        }
        let queued = StreamFacts {
            loudness: LoudnessState::Queued,
            ..Default::default()
        };
        for video in &answer.queued {
            for id in self.ids_for_video(video) {
                self.registry.remember_stream(&id, video, &queued);
            }
        }
        if !answer.queued.is_empty() {
            self.feed_wake.notify_one();
        }
    }

    /// Marks every ask kept as not sent yet, oldest first.
    fn resend_all(&self) {
        {
            let mut asks = self.loudness.lock();
            let keys: IndexSet<AskKey> = asks.asks.keys().cloned().collect();
            asks.unsent = keys;
        }
        self.sends_wake.notify_one();
    }

    /// Whether the song under `id` already knows `video`'s loudness, or the shim failed it.
    fn loudness_settled(&self, id: &str, video: &str) -> bool {
        self.registry.row_facts_raw(id).is_some_and(|raw| {
            raw.video.as_deref() == Some(video)
                && matches!(raw.facts.loudness, LoudnessState::Known | LoudnessState::Failed)
        })
    }

    /// Sends the asks not sent yet, oldest first, while the shim measures loudness: the videos
    /// whose loudness became known or failed meanwhile are dropped first, and the rest go
    /// [`NEXT_ASKS`] to a set (an emptied next ask goes as an empty set, which drops the caller's
    /// next asks in the shim). True when the shim could not be reached (or was busy) and asks wait
    /// for its next answer.
    async fn send_asks(&self) -> bool {
        if !self.source.features().has("loudness") {
            return false;
        }
        loop {
            let (key, asked) = {
                let mut asks = self.loudness.lock();
                let Some(key) = asks.unsent.shift_remove_index(0) else {
                    return false;
                };
                let asked = asks.asks.get(&key).cloned().unwrap_or_default();
                (key, asked)
            };
            // Read with no ask locked: the registry is never asked under the warmer's locks.
            let settled: Vec<String> = asked
                .iter()
                .filter(|(id, video)| self.loudness_settled(id, video))
                .map(|(_, video)| video.clone())
                .collect();
            let videos: Vec<String> = {
                let mut asks = self.loudness.lock();
                let Some(kept) = asks.asks.get_mut(&key) else {
                    continue;
                };
                kept.retain(|(_, video)| !settled.contains(video));
                kept.iter().map(|(_, video)| video.clone()).collect()
            };
            let (caller, class) = key;
            let sets: Vec<&[String]> = if videos.is_empty() {
                vec![&videos[..]]
            } else {
                videos.chunks(NEXT_ASKS).collect()
            };
            for set in sets {
                match self.source.loudness_set(&caller, class, set).await {
                    Ok(answer) => self.apply_set_answer(&answer),
                    Err(Failure::Refused) => {
                        // The shim refused this ask (a 4xx): it is dropped, never sent again, and
                        // no pin sends it again either.
                        let mut asks = self.loudness.lock();
                        asks.asks.shift_remove(&(caller.clone(), class));
                        asks.by_ids.remove(&(caller.clone(), class));
                        if !asks.refusal_logged {
                            asks.refusal_logged = true;
                            warn!("The shim refused a loudness ask; asks it refuses are dropped");
                        }
                        break;
                    }
                    Err(_) => {
                        let mut asks = self.loudness.lock();
                        asks.unsent.shift_insert(0, (caller, class));
                        return true;
                    }
                }
            }
        }
    }

    fn apply_completion(&self, video: &str, state: CompletionState) {
        let dropped = matches!(state, CompletionState::Dropped);
        match state {
            CompletionState::Known(measured) => self.apply_loudness(video, measured),
            CompletionState::Failed => {
                let failed = StreamFacts {
                    loudness: LoudnessState::Failed,
                    ..Default::default()
                };
                for id in self.ids_for_video(video) {
                    self.registry.remember_stream(&id, video, &failed);
                    self.remember_miss(&id, Some(video), Fact::Loudness);
                }
            }
            CompletionState::Dropped => {
                for id in self.ids_for_video(video) {
                    self.registry.clear_queued_loudness(&id, video);
                }
            }
        }
        let mut asks = self.loudness.lock();
        asks.interest.shift_remove(video);
        // A next ask whose video completed is done with that video; a video the shim dropped
        // leaves every ask, of every class, that named it.
        for ((_, class), asked) in asks.asks.iter_mut() {
            if dropped || *class == LoudnessClass::Next {
                asked.retain(|(_, known)| known != video);
            }
        }
        asks.asks
            .retain(|(_, class), asked| !asked.is_empty() || (*class != LoudnessClass::Next && !dropped));
    }

    /// The completions feed: one held `/loudness/done` request at a time, the next sent as soon as
    /// one answers; with nothing queued or measured in the shim it waits for `feed_wake` (a set
    /// answer that queued something, a play the shim measures as it streams) or the stop token. A
    /// new shim run (or `restarted`) starts again from the run's first completion, clears every
    /// queued mark and every asker no kept ask names (the new run holds nothing asked before), and
    /// re-sends the asks kept; a second one in a row first waits for another of the shim's
    /// answers. A `lost` answer applies what it carries, goes on from its last number and
    /// re-sends; a transport error or a 503 waits for another of the shim's answers, then
    /// re-sends. Also sends the asks as they come. Until shutdown. 7.4 registers it as
    /// `move |token| warmer.clone().run_loudness_feed(token)`.
    pub async fn run_loudness_feed(self: Arc<Self>, token: CancellationToken) -> anyhow::Result<()> {
        let sender = {
            let (warmer, token) = (Arc::clone(&self), token.clone());
            tokio::spawn(async move {
                loop {
                    let blocked = warmer.send_asks().await;
                    if blocked {
                        tokio::select! {
                            () = token.cancelled() => return,
                            () = warmer.source.next_answer() => {}
                        }
                    } else {
                        #[allow(
                            clippy::disallowed_methods,
                            reason = "a network fetch's or encoder's progress, never a root's result"
                        )]
                        {
                            tokio::select! {
                                () = token.cancelled() => return,
                                () = warmer.sends_wake.notified() => {}
                                () = warmer.source.next_answer() => {}
                            }
                        }
                    }
                }
            })
        };
        let mut boot: Option<String> = None;
        let mut after: u64 = 0;
        // New runs answered in a row: a second waits for another of the shim's answers first.
        let mut new_runs = 0u32;
        let outcome = loop {
            if !self.source.features().has("loudness") {
                tokio::select! {
                    () = token.cancelled() => break Ok(()),
                    () = self.source.next_answer() => continue,
                }
            }
            let answer = tokio::select! {
                () = token.cancelled() => break Ok(()),
                answer = self.source.loudness_done(boot.as_deref(), after) => answer,
            };
            match answer {
                Ok(done) => {
                    if done.restarted || boot.as_deref() != Some(done.boot.as_str()) {
                        // Octo's own start knows no run before: nothing it marked is queued yet.
                        if boot.is_some() {
                            self.registry.clear_all_queued_loudness();
                            self.loudness.lock().keep_asked_interest();
                        }
                        boot = Some(done.boot.clone());
                        after = 0;
                        new_runs += 1;
                        if new_runs >= 2 {
                            #[allow(
                                clippy::disallowed_methods,
                                reason = "a network fetch's or encoder's progress, never a root's result"
                            )]
                            {
                                tokio::select! {
                                    () = token.cancelled() => break Ok(()),
                                    () = self.source.next_answer() => {}
                                    () = self.feed_wake.notified() => {}
                                }
                            }
                        }
                        self.resend_all();
                        continue;
                    }
                    new_runs = 0;
                    if done.lost {
                        for entry in &done.done {
                            self.apply_completion(&entry.video, entry.state);
                        }
                        after = done.seq;
                        self.resend_all();
                        continue;
                    }
                    let idle = done.done.is_empty() && done.pending == 0;
                    for entry in done.done {
                        if entry.seq > after {
                            self.apply_completion(&entry.video, entry.state);
                            after = entry.seq;
                        }
                    }
                    after = after.max(done.seq);
                    if idle {
                        #[allow(
                            clippy::disallowed_methods,
                            reason = "a network fetch's or encoder's progress, never a root's result"
                        )]
                        {
                            tokio::select! {
                                () = token.cancelled() => break Ok(()),
                                () = self.feed_wake.notified() => {}
                            }
                        }
                    }
                }
                Err(_) => {
                    #[allow(
                        clippy::disallowed_methods,
                        reason = "a network fetch's or encoder's progress, never a root's result"
                    )]
                    {
                        tokio::select! {
                            () = token.cancelled() => break Ok(()),
                            () = self.source.next_answer() => {}
                            () = self.feed_wake.notified() => {}
                        }
                    }
                    self.resend_all();
                }
            }
        };
        sender.abort();
        outcome
    }
}

/// The registry the response builder reads through.
impl IdRegistry for StreamSizeWarmer {
    fn register(&self, routing: SoulseekRouting) -> String {
        self.registry.register(routing)
    }

    /// What the next play serves this answer's caller: the registry's snapshot of the song (taken
    /// and let go first) and what its rows still lack, then the one file the stream path would
    /// take for this caller and its family scope, then the serve rules, then the tempo of what
    /// that branch serves. No routing lock is taken past the snapshot: a copy fetched ahead is
    /// matched to the snapshot's next video.
    fn row_facts(&self, song_id: &str) -> RowFacts {
        self.check_epoch();
        let context = serve_context::current();
        guard_context(context.is_some(), "row_facts");
        let Some(raw) = self.registry.row_facts_raw(song_id) else {
            return RowFacts::default();
        };
        let wanted = self.wanted_of(&raw);
        let Some(context) = context else {
            return served_row_facts(&raw, wanted, &Held::None, None, None);
        };
        let next_video = if raw.registered {
            raw.video.as_deref()
        } else {
            None
        };
        let inputs = context.inputs(next_video);
        debug_assert!(!inputs.check_disk, "row_facts never stats disk");
        let (provider, external) = context.held.parse_song_id(song_id);
        // `ServeContext::inputs` sets `check_disk: false`, so `held_file_for` performs zero disk
        // stats and reads mappings without waiting while the initial load is running or failed.
        let held = context.held.held_file_for(&inputs, &provider, &external);
        let branch = serve_branch(&held, Some(&inputs), raw.not_provable);
        let judged = match branch {
            ServeBranch::Video | ServeBranch::StandIn => {
                context
                    .held
                    .judged_copy(&provider, &external, raw.video.as_deref())
            }
            ServeBranch::Held | ServeBranch::Lossless => None,
        };
        let next = next_play(&held, branch, judged.as_deref());
        let bpm = context.held.bpm(&raw.id, &provider, &external, next);
        served_row_facts(&raw, wanted, &held, Some(&inputs), bpm)
    }

    /// Within an answer, noted for when it is done; outside one (nothing says how long the list
    /// is), queued with no search.
    fn facts_wanted(&self, song_id: &str, wanted: FactsWanted) {
        StreamSizeWarmer::facts_wanted(self, song_id, wanted);
    }

    fn outside_listed(&self, _song_id: &str) {
        let _ = LISTING.try_with(|listing| listing.borrow_mut().rows += 1);
    }

    fn serve_shape(&self) -> ServeShape {
        let context = serve_context::current();
        guard_context(context.is_some(), "serve_shape");
        context.map_or(ServeShape::Full, |context| context.song_shape())
    }

    fn album_shape(&self) -> ServeShape {
        let context = serve_context::current();
        guard_context(context.is_some(), "album_shape");
        context.map_or(ServeShape::Full, |context| context.album_shape())
    }
}

/// What the test build's guard says when it stops a test; the pipeline's panic layer lets a panic
/// carrying it through in test builds.
#[cfg(test)]
pub(crate) const NO_SERVE_CONTEXT: &str = "was read inside an answer that has no serve context";

/// In test builds: a row read inside an answer that has no serve context stops the test, so no
/// handler lists songs on a path the serve context leaves out.
#[cfg(test)]
fn guard_context(present: bool, what: &str) {
    if !present && LISTING.try_with(|_| ()).is_ok() {
        panic!("{what} {NO_SERVE_CONTEXT}");
    }
}

#[cfg(not(test))]
fn guard_context(_present: bool, _what: &str) {}

/// Middleware: each request's answer is one listing (see [`StreamSizeWarmer::listing`]).
pub async fn listing_scope(
    State(warmer): State<Arc<StreamSizeWarmer>>,
    request: Request,
    next: Next,
) -> Response {
    warmer.listing(next.run(request)).await
}

#[cfg(test)]
#[path = "stream_size_warmer_tests.rs"]
mod tests;
