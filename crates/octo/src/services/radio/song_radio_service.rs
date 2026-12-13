//! Radio from one song, album or artist (getSimilarSongs): every source asked at once, their
//! answers blended, resolved local first, and each song marked with the source it came from.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use indexmap::IndexMap;
use octo_core::common::{SongIdentity, skipped_takes};
use octo_core::last_fm::last_fm_radio_placement::{self, Spacing};
use octo_core::last_fm::last_fm_radio_recommendation_service::{
    IgnoreCaseKeys, Randomizer, default_randomizer,
};
use octo_core::last_fm::last_fm_radio_seed_normalizer as seed_normalizer;
use octo_core::last_fm::last_fm_radio_spacing;
use octo_core::models::domain::Song;
use octo_core::radio::radio_blend::{self, RadioPick};
use octo_core::radio::radio_provider::{self, LIBRARY, OPEN_MUSIC_GRAPH, SOUNDS_ALIKE};
use octo_core::radio::{RadioAnswer, RadioMatch, RadioSeed};
use octo_core::settings::{ExplicitFilter, SettingsStore};
use parking_lot::Mutex;
use serde_json::Value;
use tokio::sync::Semaphore;
use tokio::task::{AbortHandle, JoinSet};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info};

use super::library_radio::{LibraryAsk, LibraryRadio, MAX_RADIO_SONGS};
use super::radio_outcome_store::RadioOutcomeStore;
use super::radio_source::IRadioSource;
use super::radio_source_set::{RadioAsk, RadioSourceSet};
use crate::services::family::{FamilyStore, kid_filter};
use crate::services::last_fm::LastFmRadioTrackResolver;
use crate::services::sonic::SonicStore;

/// Picks resolved beyond the count asked for, so the sound check has some to drop.
pub const PICK_HEADROOM: f64 = 1.5;

/// Soft wall-clock budget for batched discovery resolution so high-ownership libraries return
/// promptly with partial supply instead of timing out.
pub const DISCOVERY_RESOLVE_BUDGET: Duration = Duration::from_millis(4_500);

/// Number of picks resolved concurrently in each discovery batch.
const DISCOVERY_BATCH_SIZE: usize = 12;

/// A two-part radio ([`SongRadioService::start`]) hands over up to 10 songs first: enough to play
/// on while the sources over the network answer, few enough to resolve at once.
pub const HEAD_SONGS: i32 = 10;

/// How long the rest of a two-part radio is kept for its follow-up. Its listener may ask for it
/// again until then (an app retrying after a dropped connection); past it, or pushed out by
/// [`FOLLOW_UPS_KEPT_AT_MOST`] newer ones, it is dropped and its work stopped.
pub const FOLLOW_UP_KEPT: Duration = Duration::from_secs(120);

/// Added to the longest a rest can take ([`SongRadioService::follow_up_wait`]) before a
/// follow-up stops waiting for it.
pub const FOLLOW_UP_MARGIN: Duration = Duration::from_secs(5);

/// The two-part radios kept at once; past it the oldest is dropped and its work stopped.
pub const FOLLOW_UPS_KEPT_AT_MOST: usize = 64;

/// The rests being made at once, for every listener together. While that many are, a radio comes
/// whole, with no follow-up, as it does for an app that takes it in one part.
pub const FOLLOW_UPS_MADE_AT_ONCE: usize = 16;

/// The rests being made at once for one listener: a few devices on one account, and never every
/// slot there is. Past it their oldest is dropped and its work stopped.
pub const FOLLOW_UPS_MADE_PER_LISTENER: usize = 4;

/// The memory the kept rests may hold together ([`rest_bytes`]); past it the oldest finished ones
/// are dropped. A rest still being made is never dropped for it and counts as one part in
/// [`FOLLOW_UPS_MADE_AT_ONCE`] of it: 2 MB, about what its answers, lookups and songs come to
/// before it settles. So the worst case, all sixteen being made beside a full store of finished
/// ones, is 64 MB, and the finished ones make room for them: 32 MB counted in all.
pub const FOLLOW_UP_BYTES_AT_MOST: usize = 32 * 1024 * 1024;

/// How often [`SongRadioService::run_sweeper`] lets go of what nobody came back for.
pub const SWEEP_EVERY: Duration = Duration::from_secs(60);

/// Library lookups started at once while the slower sources answer, as many as the resolution
/// itself runs.
const LOOK_AHEAD_AT_ONCE: usize = 10;

/// What a follow-up finds: the rest of the radio; no radio under that token for this listener
/// (never started, past [`FOLLOW_UP_KEPT`], pushed out, or another listener's); or a rest not
/// ready within [`SongRadioService::follow_up_wait`].
#[derive(Debug)]
pub enum FollowUpAnswer {
    Rest(Vec<Song>),
    Gone,
    Late,
}

/// One radio asked for, owned, so its second part can be made after the first went out.
#[derive(Clone)]
pub struct SourceAsk {
    pub seed: RadioSeed,
    pub count: i32,
    pub listener: Option<String>,
    pub auth: IndexMap<String, String>,
    pub bans: IgnoreCaseKeys,
    pub resolver: LastFmRadioTrackResolver,
    pub client_order: bool,
    pub discovery_target: Option<i32>,
}

/// The rest of a two-part radio, for the listener it was started for, and the task making it.
/// Dropping it (expired or pushed out) stops the task; a follow-up waiting on it makes the rest
/// itself, and drops that work when it stops waiting.
struct FollowUp {
    listener: Option<String>,
    made: Instant,
    rest: Shared<BoxFuture<'static, Vec<Song>>>,
    /// What the finished rest holds; [`UNFINISHED`] while it is being made.
    bytes: Arc<AtomicUsize>,
    maker: AbortHandle,
}

const UNFINISHED: usize = usize::MAX;

impl FollowUp {
    fn finished_bytes(&self) -> Option<usize> {
        Some(self.bytes.load(Ordering::Relaxed)).filter(|bytes| *bytes != UNFINISHED)
    }
}

impl Drop for FollowUp {
    fn drop(&mut self) {
        self.maker.abort();
    }
}

/// How many songs each source is asked for: a few more than the radio holds, since filler and
/// the listener's one-star songs are left out, and more for a radio mostly of outside songs.
fn ask_count(count: i32, discovery_target: Option<i32>) -> i32 {
    match discovery_target {
        Some(pct) if pct >= 50 => 150,
        _ => (count + 10).min(100),
    }
}

/// How many of the blend's first picks are looked up ahead: every pick a radio with no
/// discovery share resolves, and for one with a share about as many as it resolves before its
/// quotas are met.
fn look_ahead_count(count: i32, discovery_target: Option<i32>) -> usize {
    let resolved = (f64::from(count.max(0)) * PICK_HEADROOM).ceil() as usize;
    match discovery_target {
        None => resolved,
        Some(_) => resolved.max(count.max(0) as usize + DISCOVERY_BATCH_SIZE),
    }
}

fn not_sounds_alike(source: &dyn IRadioSource) -> bool {
    source.provider() != SOUNDS_ALIKE
}

/// The rests kept no longer than `kept_for`.
fn drop_expired(follow_ups: &mut HashMap<String, FollowUp>, kept_for: Duration) {
    follow_ups.retain(|_, kept| kept.made.elapsed() < kept_for);
}

/// Drops the oldest of the rests `among` names; false when it names none.
fn drop_oldest(follow_ups: &mut HashMap<String, FollowUp>, among: impl Fn(&FollowUp) -> bool) -> bool {
    let oldest = follow_ups
        .iter()
        .filter(|(_, kept)| among(kept))
        .min_by_key(|(_, kept)| kept.made)
        .map(|(token, _)| token.clone());
    oldest.is_some_and(|oldest| follow_ups.remove(&oldest).is_some())
}

/// Leaves room for one more of the listener's rests being made
/// ([`FOLLOW_UPS_MADE_PER_LISTENER`]), their oldest dropped first.
fn make_room_for(follow_ups: &mut HashMap<String, FollowUp>, listener: Option<&str>) {
    let being_made =
        |kept: &FollowUp| kept.finished_bytes().is_none() && kept.listener.as_deref() == listener;
    while follow_ups.values().filter(|kept| being_made(kept)).count() >= FOLLOW_UPS_MADE_PER_LISTENER {
        drop_oldest(follow_ups, being_made);
    }
}

/// The oldest finished rests out until all that are kept count for at most `bytes_at_most`, one
/// still being made for a fixed part of it ([`FOLLOW_UP_BYTES_AT_MOST`]). The newest always
/// stays, and so does every rest still being made: dropping one frees nothing it has finished,
/// and its listener is waiting for it.
fn drop_past_bytes(follow_ups: &mut HashMap<String, FollowUp>, bytes_at_most: usize) {
    let unfinished = bytes_at_most / FOLLOW_UPS_MADE_AT_ONCE;
    let Some(newest) = follow_ups.values().map(|kept| kept.made).max() else {
        return;
    };
    loop {
        let held: usize = follow_ups
            .values()
            .map(|kept| kept.finished_bytes().unwrap_or(unfinished))
            .sum();
        if held <= bytes_at_most {
            return;
        }
        if !drop_oldest(follow_ups, |kept| {
            kept.finished_bytes().is_some() && kept.made < newest
        }) {
            return;
        }
    }
}

/// The memory a finished rest holds: its songs, their texts and the library rows they carry.
fn rest_bytes(rest: &Vec<Song>) -> usize {
    rest.capacity() * size_of::<Song>() + rest.iter().map(song_heap_bytes).sum::<usize>()
}

fn song_heap_bytes(song: &Song) -> usize {
    let named = [&song.id, &song.title, &song.artist, &song.album];
    let optional = [
        &song.artist_id,
        &song.album_id,
        &song.genre,
        &song.suffix,
        &song.cover_art_url,
        &song.cover_art_url_large,
        &song.isrc,
        &song.release_date,
        &song.album_artist,
        &song.external_provider,
        &song.external_id,
        &song.music_brainz_recording_id,
        &song.primary_artist,
        &song.suggested_by,
    ];
    let lists = [&song.isrcs, &song.artists, &song.credited_artists];
    let texts: usize = named
        .into_iter()
        .chain(optional.into_iter().flatten())
        .chain(lists.into_iter().flatten())
        .map(String::capacity)
        .sum();
    let lists: usize = lists
        .into_iter()
        .map(|list| list.capacity() * size_of::<String>())
        .sum();
    let row = song.library_row.as_deref().map_or(0, |row| {
        2 * size_of::<usize>() + size_of::<Value>() + value_heap_bytes(row)
    });
    texts + lists + row
}

/// What a JSON value holds beyond itself. An object is an insertion-ordered map: a table of
/// positions seven eighths full at most, with room for as many fields as the table takes.
fn value_heap_bytes(value: &Value) -> usize {
    match value {
        Value::String(text) => text.capacity(),
        Value::Array(items) => {
            items.capacity() * size_of::<Value>() + items.iter().map(value_heap_bytes).sum::<usize>()
        }
        Value::Object(fields) if !fields.is_empty() => {
            let table = (fields.len() * 8).div_ceil(7).next_power_of_two();
            let field = size_of::<u64>() + size_of::<String>() + size_of::<Value>();
            table * 7 / 8 * field
                + table * (size_of::<usize>() + 1)
                + fields
                    .iter()
                    .map(|(name, value)| name.capacity() + value_heap_bytes(value))
                    .sum::<usize>()
        }
        _ => 0,
    }
}

/// What follows a head already sent: [`not_in_head`], spaced by artist from the head's last song
/// on, so the same artist never plays on both sides of the seam.
fn after_head(head: &[Song], full: Vec<Song>, count: i32) -> Vec<Song> {
    last_fm_radio_spacing::spread(
        &not_in_head(head, full, count),
        |song: &Song| Some(song.artist.clone()),
        head.last().map(|song| song.artist.as_str()),
    )
}

/// The full radio with the head already sent left out (the same library song, or the same
/// recording by artist and title), at most `count` songs in all with the head.
fn not_in_head(head: &[Song], full: Vec<Song>, count: i32) -> Vec<Song> {
    let ids: HashSet<&str> = head.iter().map(|song| song.id.as_str()).collect();
    let keys: HashSet<String> = head
        .iter()
        .map(|song| SongIdentity::recording_key(&song.artist, &song.title))
        .collect();
    let room = (count.max(0) as usize).saturating_sub(head.len());
    full.into_iter()
        .filter(|song| {
            !ids.contains(song.id.as_str())
                && !keys.contains(&SongIdentity::recording_key(&song.artist, &song.title))
        })
        .take(room)
        .collect()
}

/// The songs a radio holds already and its seed, so none plays twice: neither the same song nor
/// another copy of it, by artist and title ([`SongIdentity::recording_key`]).
struct Played {
    ids: HashSet<String>,
    keys: HashSet<String>,
}

impl Played {
    fn after(seed: &RadioSeed) -> Self {
        let mut played = Played {
            ids: HashSet::new(),
            keys: HashSet::new(),
        };
        played
            .ids
            .extend(seed.library_song.as_ref().map(|song| song.id.clone()));
        played.keys.extend(Self::key(&seed.artist, &seed.title));
        played
    }

    /// Whether `song` is new to the radio, which then holds it.
    fn take(&mut self, song: &Song) -> bool {
        let key = Self::key(&song.artist, &song.title);
        if self.ids.contains(&song.id) || key.as_ref().is_some_and(|key| self.keys.contains(key)) {
            return false;
        }
        self.ids.insert(song.id.clone());
        self.keys.extend(key);
        true
    }

    fn key(artist: &str, title: &str) -> Option<String> {
        (!title.trim().is_empty()).then(|| SongIdentity::recording_key(artist, title))
    }
}

/// Library radio picks drawn beyond the count asked for, for the ones a kid profile, a hidden
/// take or a one-star ban leaves out.
const LIBRARY_RADIO_SLACK: usize = 10;

/// The fewest songs Octo's own library radio answers with; under it the blended radio answers.
const LIBRARY_RADIO_FEWEST: usize = 5;

/// Song radio: the parts shared across requests, with each request's resolver handed to
/// [`SongRadioService::build`].
pub struct SongRadioService {
    sources: Arc<RadioSourceSet>,
    /// The Last.fm, radio source and Subsonic settings.
    settings: Arc<SettingsStore>,
    sonic: Option<Arc<SonicStore>>,
    outcomes: Option<Arc<RadioOutcomeStore>>,
    /// Source of the placement's draw. Tests replace it with a seeded one so a radio repeats
    /// exactly.
    randomizer: Mutex<Randomizer>,
    /// Soft time budget for discovery-targeted resolution; tests tighten it to exercise cap paths.
    resolve_budget: Mutex<Duration>,
    /// The family, whose kid profiles get clean radio.
    family: Option<Arc<FamilyStore>>,
    follow_up_bytes_at_most: Mutex<usize>,
    /// The rest of each two-part radio, by its follow-up token: at most
    /// [`FOLLOW_UPS_KEPT_AT_MOST`], none older than `follow_up_kept`.
    follow_ups: Mutex<HashMap<String, FollowUp>>,
    /// A slot for each rest being made ([`FOLLOW_UPS_MADE_AT_ONCE`]); the rest itself holds it.
    making: Arc<Semaphore>,
    follow_up_kept: Mutex<Duration>,
    /// Octo's own radio over each listener's library, for radio with outside music off.
    library: Option<Arc<LibraryRadio>>,
}

impl SongRadioService {
    pub fn new(
        sources: Arc<RadioSourceSet>,
        settings: Arc<SettingsStore>,
        sonic: Option<Arc<SonicStore>>,
        outcomes: Option<Arc<RadioOutcomeStore>>,
    ) -> Self {
        SongRadioService {
            sources,
            settings,
            sonic,
            outcomes,
            randomizer: Mutex::new(default_randomizer()),
            resolve_budget: Mutex::new(DISCOVERY_RESOLVE_BUDGET),
            follow_up_bytes_at_most: Mutex::new(FOLLOW_UP_BYTES_AT_MOST),
            family: None,
            follow_ups: Mutex::new(HashMap::new()),
            making: Arc::new(Semaphore::new(FOLLOW_UPS_MADE_AT_ONCE)),
            follow_up_kept: Mutex::new(FOLLOW_UP_KEPT),
            library: None,
        }
    }

    /// The draw placement uses from now on, as the station service's `set_randomizer`.
    pub fn set_randomizer(&self, randomizer: Randomizer) {
        *self.randomizer.lock() = randomizer;
    }

    /// Overrides the discovery resolution soft budget, for tests.
    pub fn set_resolve_budget(&self, budget: Duration) {
        *self.resolve_budget.lock() = budget;
    }

    /// The service with the family, so a kid profile's radio is clean.
    pub fn with_family(mut self, family: Arc<FamilyStore>) -> Self {
        self.family = Some(family);
        self
    }

    /// The service with Octo's own radio, which answers radio with outside music off.
    pub fn with_library_radio(mut self, library: Arc<LibraryRadio>) -> Self {
        self.library = Some(library);
        self
    }

    pub fn library_radio(&self) -> Option<&Arc<LibraryRadio>> {
        self.library.as_ref()
    }

    pub fn sources(&self) -> &Arc<RadioSourceSet> {
        &self.sources
    }

    pub fn enabled(&self) -> bool {
        self.settings.current().last_fm.enable_radio && !self.sources.available().is_empty()
    }

    /// `listener`: who the radio is for, named the way scrobbles name them (RequestIdentity), so
    /// what they play teaches their own weights; None for nobody. `client_order`: the caller
    /// mixes the radio itself (Octo's apps send `octoMix=client`) and wants the order of fit, so
    /// outside songs are not placed. `discovery_target`: optional 0..100 outside-song share target
    /// (`octoDiscovery` / `octoOutsideOnly`), honored independently of `client_order`.
    #[allow(clippy::too_many_arguments)]
    pub async fn build(
        &self,
        seed: &RadioSeed,
        count: i32,
        listener: Option<&str>,
        auth: &IndexMap<String, String>,
        bans: &IgnoreCaseKeys,
        resolver: &LastFmRadioTrackResolver,
        client_order: bool,
        discovery_target: Option<i32>,
    ) -> Vec<Song> {
        let asked = SourceAsk {
            seed: seed.clone(),
            count,
            listener: listener.map(str::to_string),
            auth: auth.clone(),
            bans: bans.clone(),
            resolver: resolver.remembering(),
            client_order,
            discovery_target,
        };
        if let Some(songs) = self.library_radio_songs(&asked).await {
            return songs;
        }
        let songs = self.whole(self.start_asking(&asked), &asked).await;
        self.served(listener, &songs);
        songs
    }

    /// The whole radio: every answer read as it arrives with the lookups started ahead, then
    /// the blend of them all.
    async fn whole(&self, mut ask: RadioAsk, asked: &SourceAsk) -> Vec<Song> {
        let _lookups = self.look_ahead(&mut ask, asked).await;
        let answers = ask.all().await;
        self.finish(asked, asked.count, true, answers).await
    }

    /// The radio as it was made before answers were read as they arrive: every source waited
    /// for, then every pick looked up. The radio bench's baseline.
    #[cfg(test)]
    pub(crate) async fn build_waiting_for_all(&self, asked: &SourceAsk) -> Vec<Song> {
        let SourceAsk {
            seed,
            count,
            auth,
            discovery_target,
            ..
        } = asked;
        let count = *count;
        let clamped = discovery_target.map(|pct| pct.clamp(0, 100));
        let source_filter: Option<&(dyn Fn(&dyn IRadioSource) -> bool + Sync)> = if clamped == Some(100) {
            Some(&not_sounds_alike)
        } else {
            None
        };
        let lookup = RadioSeed {
            artist: seed_normalizer::artist(&seed.artist),
            title: seed_normalizer::title(&seed.title),
            ..seed.clone()
        };
        let answers = self
            .sources
            .ask_all(&lookup, ask_count(count, clamped), auth, source_filter)
            .await;
        let songs = self.finish(asked, count, true, answers).await;
        self.served(asked.listener.as_deref(), &songs);
        songs
    }

    /// The radio answered at a soft deadline with the sources that have answered by then (the
    /// others dropped), never widened to genre songs: the bench's measure of answering early.
    #[cfg(test)]
    pub(crate) async fn build_by_deadline(&self, asked: &SourceAsk, deadline: Duration) -> Vec<Song> {
        let asked = SourceAsk {
            resolver: asked.resolver.remembering(),
            ..asked.clone()
        };
        let mut ask = self.start_asking(&asked);
        let _lookups = tokio::time::timeout(deadline, self.look_ahead(&mut ask, &asked)).await;
        let answers = ask.answers();
        self.finish(&asked, asked.count, false, answers).await
    }

    /// [`Self::build`] for a caller that takes its radio in two parts (Octo's apps, with
    /// `octoProgressive`). When the sources that answer from this server's own data already
    /// know the seed well, their first [`HEAD_SONGS`] songs come back at once with a follow-up
    /// token, while the sources over the network keep answering; [`Self::follow_up`] then hands
    /// over the rest of the radio as [`Self::build`] would have made it, the head left out. When
    /// they do not, or [`FOLLOW_UPS_MADE_AT_ONCE`] rests are being made already, the whole radio
    /// comes back as [`Self::build`] makes it, with no token.
    pub async fn start(self: &Arc<Self>, asked: SourceAsk) -> (Vec<Song>, Option<String>) {
        let asked = SourceAsk {
            resolver: asked.resolver.remembering(),
            ..asked
        };
        if let Some(songs) = self.library_radio_songs(&asked).await {
            return (songs, None);
        }
        let mut ask = self.start_asking(&asked);
        while !ask.local_done() {
            if ask.next().await.is_none() {
                break;
            }
        }
        let local = ask.answers();
        let knows_seed = asked.seed.is_artist() || !radio_blend::library_led(&local, asked.count);
        let leads = asked.count > HEAD_SONGS && knows_seed;
        let slot = leads
            .then(|| Arc::clone(&self.making).try_acquire_owned().ok())
            .flatten();
        let head = if slot.is_some() {
            self.finish(&asked, HEAD_SONGS.min(asked.count), false, local)
                .await
        } else {
            Vec::new()
        };
        let Some(slot) = slot.filter(|_| !head.is_empty()) else {
            let songs = self.whole(ask, &asked).await;
            self.served(asked.listener.as_deref(), &songs);
            return (songs, None);
        };
        self.served(asked.listener.as_deref(), &head);
        info!(
            "Radio for '{} - {}': {} songs from this server's own sources first, the rest to follow",
            asked.seed.artist,
            asked.seed.title,
            head.len()
        );
        let token = uuid::Uuid::new_v4().simple().to_string();
        let listener = asked.listener.clone();
        let service = Arc::clone(self);
        let sent = head.clone();
        let bytes = Arc::new(AtomicUsize::new(UNFINISHED));
        let finished = Arc::clone(&bytes);
        let rest: BoxFuture<'static, Vec<Song>> = Box::pin(async move {
            let _slot = slot;
            let full = service.whole(ask, &asked).await;
            let rest = after_head(&sent, full, asked.count);
            service.served(asked.listener.as_deref(), &rest);
            finished.store(rest_bytes(&rest), Ordering::Relaxed);
            let bytes_at_most = *service.follow_up_bytes_at_most.lock();
            drop_past_bytes(&mut service.follow_ups.lock(), bytes_at_most);
            rest
        });
        let rest = rest.shared();
        let maker = tokio::spawn(rest.clone()).abort_handle();
        let kept_for = *self.follow_up_kept.lock();
        let bytes_at_most = *self.follow_up_bytes_at_most.lock();
        let mut follow_ups = self.follow_ups.lock();
        drop_expired(&mut follow_ups, kept_for);
        make_room_for(&mut follow_ups, listener.as_deref());
        while follow_ups.len() >= FOLLOW_UPS_KEPT_AT_MOST {
            drop_oldest(&mut follow_ups, |_| true);
        }
        follow_ups.insert(
            token.clone(),
            FollowUp {
                listener,
                made: Instant::now(),
                rest,
                bytes,
                maker,
            },
        );
        drop_past_bytes(&mut follow_ups, bytes_at_most);
        (head, Some(token))
    }

    /// The memory the finished rests kept now hold, as [`FOLLOW_UP_BYTES_AT_MOST`] counts it.
    pub fn follow_up_bytes(&self) -> usize {
        self.follow_ups
            .lock()
            .values()
            .filter_map(FollowUp::finished_bytes)
            .sum()
    }

    /// Every `every` until `stopping`, lets go of the rests past [`FOLLOW_UP_KEPT`] and sweeps the
    /// listeners' library indexes ([`LibraryRadio::sweep`]), so a server nobody asks for radio
    /// keeps neither.
    pub async fn run_sweeper(
        self: Arc<Self>,
        every: Duration,
        stopping: CancellationToken,
    ) -> anyhow::Result<()> {
        let mut ticks = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
        loop {
            tokio::select! {
                () = stopping.cancelled() => return Ok(()),
                _ = ticks.tick() => self.sweep(chrono::Utc::now()),
            }
        }
    }

    fn sweep(&self, now: chrono::DateTime<chrono::Utc>) {
        let kept_for = *self.follow_up_kept.lock();
        drop_expired(&mut self.follow_ups.lock(), kept_for);
        if let Some(library) = &self.library {
            library.sweep(now);
        }
    }

    /// The memory the kept rests may hold ([`FOLLOW_UP_BYTES_AT_MOST`]), for tests.
    pub fn set_follow_up_bytes_at_most(&self, bytes: usize) {
        *self.follow_up_bytes_at_most.lock() = bytes;
    }

    /// How many two-part radios are kept for their follow-up now.
    pub fn follow_ups_kept(&self) -> usize {
        self.follow_ups.lock().len()
    }

    /// How many rests are being made now ([`FOLLOW_UPS_MADE_AT_ONCE`]).
    #[cfg(test)]
    pub(crate) fn follow_ups_being_made(&self) -> usize {
        FOLLOW_UPS_MADE_AT_ONCE - self.making.available_permits()
    }

    /// How long the rest of a two-part radio is kept ([`FOLLOW_UP_KEPT`]), for tests.
    pub fn set_follow_up_kept(&self, kept: Duration) {
        *self.follow_up_kept.lock() = kept;
    }

    /// The longest a follow-up waits for its rest: the sources' answers and the genre songs a
    /// radio short of outside songs asks for after them (each within the source timeout), the
    /// resolution budget, and [`FOLLOW_UP_MARGIN`].
    pub fn follow_up_wait(&self) -> Duration {
        self.sources.source_timeout() * 2 + *self.resolve_budget.lock() + FOLLOW_UP_MARGIN
    }

    /// The rest of the radio [`Self::start`] began under `token`, once its sources have all
    /// answered, for the listener it was started for, as often as they ask until it is dropped.
    pub async fn follow_up(&self, token: &str, listener: Option<&str>) -> FollowUpAnswer {
        let kept_for = *self.follow_up_kept.lock();
        let rest = {
            let mut follow_ups = self.follow_ups.lock();
            drop_expired(&mut follow_ups, kept_for);
            match follow_ups.get(token) {
                Some(kept) if kept.listener.as_deref() == listener => kept.rest.clone(),
                _ => return FollowUpAnswer::Gone,
            }
        };
        match tokio::time::timeout(self.follow_up_wait(), rest).await {
            Ok(songs) => FollowUpAnswer::Rest(songs),
            Err(_) => FollowUpAnswer::Late,
        }
    }

    fn start_asking(&self, asked: &SourceAsk) -> RadioAsk {
        let SourceAsk {
            seed,
            count,
            auth,
            discovery_target,
            ..
        } = asked;
        let count = *count;
        let discovery_target = discovery_target.map(|pct| pct.clamp(0, 100));
        let source_filter: Option<&(dyn Fn(&dyn IRadioSource) -> bool + Sync)> =
            if discovery_target == Some(100) {
                Some(&not_sounds_alike)
            } else {
                None
            };
        // Strip collab/feature decoration so the catalogs find the canonical artist.
        let lookup = RadioSeed {
            artist: seed_normalizer::artist(&seed.artist),
            title: seed_normalizer::title(&seed.title),
            ..seed.clone()
        };
        // A few more than asked for: filler and the listener's one-star songs are left out.
        self.sources
            .start_asking(&lookup, ask_count(count, discovery_target), auth, source_filter)
    }

    /// Reads the answers as they arrive, and while a source is still on its way starts the
    /// library lookups the blend of the answers so far would make (the ones already in first),
    /// so they are done or under way when the last source answers: at most [`look_ahead_count`]
    /// for the whole radio. Once the last source has answered, no new lookup starts (the final
    /// resolution asks for what it needs, in its own order); the ones under way finish for it,
    /// until the set handed back is dropped.
    async fn look_ahead(&self, ask: &mut RadioAsk, asked: &SourceAsk) -> JoinSet<()> {
        let SourceAsk {
            seed,
            count,
            listener,
            auth,
            bans,
            resolver,
            discovery_target,
            ..
        } = asked;
        let count = *count;
        let listener = listener.as_deref();
        let mut lookups = JoinSet::new();
        let gate = Arc::new(Semaphore::new(LOOK_AHEAD_AT_ONCE));
        let mut started: HashSet<(String, String)> = HashSet::new();
        let discovery_target = discovery_target.map(|pct| pct.clamp(0, 100));
        let looked = look_ahead_count(count, discovery_target);
        let seed_key = seed_normalizer::track_key(&seed.artist, &seed.title);
        let seed_id = seed.library_song.as_ref().map(|song| song.id.as_str());
        loop {
            if ask.network_pending() && started.len() < looked {
                let answers: Vec<RadioAnswer> = ask
                    .answers()
                    .into_iter()
                    .map(|answer| radio_blend::without_filler_or_bans(answer, bans))
                    .collect();
                let weights = self.sources.weights(listener, false);
                let picks = radio_blend::blend(&answers, &weights, looked, &seed_key, seed_id, count);
                for pick in picks {
                    if started.len() >= looked {
                        break;
                    }
                    let (None, Some(track)) = (&pick.library_song, &pick.track) else {
                        continue;
                    };
                    let asked = (track.artist.clone(), track.title.clone());
                    if !started.insert(asked.clone()) {
                        continue;
                    }
                    let resolver = resolver.clone();
                    let auth = auth.clone();
                    let gate = Arc::clone(&gate);
                    lookups.spawn(async move {
                        let Ok(_permit) = gate.acquire_owned().await else {
                            return;
                        };
                        resolver
                            .try_find_local_match_checked(&asked.0, &asked.1, &auth)
                            .await;
                    });
                }
            }
            if ask.next().await.is_none() {
                break;
            }
        }
        gate.close();
        lookups
    }

    /// The radio from the sources' answers: the library's own neighbors and tag answers when no
    /// catalog knows the seed, the blend, each pick resolved local first, and the order.
    /// `widen`: a radio short of outside songs may ask the sources for its genre's songs too (a
    /// two-part radio's first part never does, so it never waits on the network).
    async fn finish(
        &self,
        asked: &SourceAsk,
        count: i32,
        widen: bool,
        mut answers: Vec<RadioAnswer>,
    ) -> Vec<Song> {
        let SourceAsk {
            seed,
            listener,
            auth,
            bans,
            resolver,
            client_order,
            discovery_target,
            ..
        } = asked;
        let listener = listener.as_deref();
        let client_order = *client_order;
        let discovery_target = discovery_target.map(|pct| pct.clamp(0, 100));
        let target_count = count.max(0) as usize;
        let ask_count = ask_count(count, discovery_target);

        // When no catalog has songs like this very song, the seed's own tags know its style
        // better than a guess from its artist's name, which for a YouTube upload is only the
        // channel's (#78).
        let library_led =
            seed.library_song.is_some() && !seed.is_artist() && radio_blend::library_led(&answers, count);
        let mut ran_tag_all = false;
        if library_led && let Some(library_song) = &seed.library_song {
            if discovery_target != Some(100) {
                answers.push(RadioAnswer::new(
                    LIBRARY,
                    RadioMatch::Song,
                    Vec::new(),
                    resolver.library_neighbours(library_song, count, auth).await,
                ));
            }
            if let Some(genre) = radio_blend::primary_genre(library_song.genre.as_deref()) {
                ran_tag_all = true;
                answers.extend(self.sources.tag_all(&genre, ask_count).await);
            }
        }

        // Cap purely local sources before blending when a discovery target is active so they cannot
        // crowd outside candidates out of the blended pool.
        if let Some(pct) = discovery_target {
            if pct == 100 {
                for answer in &mut answers {
                    answer.library_songs.clear();
                }
            } else {
                let outside_target = ((target_count as f64) * f64::from(pct) / 100.0).ceil() as usize;
                let local_cap = target_count.saturating_sub(outside_target);
                for answer in &mut answers {
                    if answer.provider == SOUNDS_ALIKE {
                        answer.library_songs.truncate(local_cap.max(20));
                    } else if answer.provider == LIBRARY {
                        answer.library_songs.truncate(local_cap);
                    }
                }
            }
        }

        let answers: Vec<RadioAnswer> = answers
            .into_iter()
            .map(|answer| radio_blend::without_filler_or_bans(answer, bans))
            .collect();
        let weights = self.sources.weights(listener, library_led);
        let blend_cap = match discovery_target {
            Some(100) => (f64::from(count) * 4.0).ceil().clamp(200.0, 300.0) as usize,
            Some(pct) if pct >= 50 => (f64::from(count) * 2.5).ceil().clamp(150.0, 250.0) as usize,
            _ => (f64::from(count) * PICK_HEADROOM).ceil() as usize,
        };
        let seed_key = seed_normalizer::track_key(&seed.artist, &seed.title);
        let seed_id = seed.library_song.as_ref().map(|song| song.id.as_str());
        let picks = radio_blend::blend(&answers, &weights, blend_cap, &seed_key, seed_id, count);
        info!(
            "Radio for '{} - {}' (discovery={:?}): {}; weights {}; {} picked{}",
            seed.artist,
            seed.title,
            discovery_target,
            answers
                .iter()
                .map(|answer| format!("{} {} {}", answer.provider, answer.r#match, answer.count()))
                .collect::<Vec<_>>()
                .join(", "),
            weights
                .iter()
                .map(|(provider, weight)| format!("{provider} {weight:.2}"))
                .collect::<Vec<_>>()
                .join(", "),
            picks.len(),
            if library_led { ", led by the library" } else { "" }
        );

        let allowed = self.allowed_for(listener);

        let mut played = Played::after(seed);
        let mut budget_capped = false;
        let mut quota_reached = false;
        let mut tag_expanded = false;

        let songs: Vec<Song> = match discovery_target {
            None => {
                // Default legacy path: resolve all picks in parallel, local first.
                let gate = Semaphore::new(10);
                let resolved: Vec<Option<Song>> = futures::future::join_all(picks.iter().map(|pick| {
                    let gate = &gate;
                    async move {
                        let _permit = gate.acquire().await.expect("the gate is never closed");
                        resolve(pick, auth, resolver, ResolveMode::PreferLocal).await
                    }
                }))
                .await;

                let mut scored: Vec<(Song, f64)> = picks
                    .iter()
                    .zip(resolved)
                    .filter_map(|(pick, song)| song.map(|song| (song, pick.score)))
                    .filter(|(song, _)| allowed(song) && played.take(song))
                    .collect();
                self.apply_sonic_ranking(seed, &mut scored);
                scored
                    .into_iter()
                    .map(|(song, _)| song)
                    .take(target_count)
                    .collect()
            }
            Some(0) => {
                let budget = *self.resolve_budget.lock();
                let started = Instant::now();
                let headroom_target = (f64::from(count) * PICK_HEADROOM).ceil() as usize;
                let mut local_candidates: Vec<(Song, f64)> = Vec::new();
                for chunk in picks.chunks(DISCOVERY_BATCH_SIZE) {
                    if local_candidates.len() >= headroom_target {
                        quota_reached = true;
                        break;
                    }
                    let Some(remaining) = budget.checked_sub(started.elapsed()) else {
                        budget_capped = true;
                        break;
                    };
                    let batch = resolve_batch(chunk, auth, resolver, ResolveMode::LocalOnly, remaining).await;
                    for (pick, song) in chunk.iter().zip(batch) {
                        let Some(song) = song else { continue };
                        if !song.is_local || !allowed(&song) || !played.take(&song) {
                            continue;
                        }
                        local_candidates.push((song, pick.score));
                    }
                }
                self.apply_sonic_ranking(seed, &mut local_candidates);
                local_candidates
                    .into_iter()
                    .map(|(song, _)| song)
                    .take(target_count)
                    .collect()
            }
            Some(100) => {
                let budget = *self.resolve_budget.lock();
                let started = Instant::now();
                let mut outside_candidates: Vec<(Song, f64)> = Vec::new();
                for chunk in picks.chunks(DISCOVERY_BATCH_SIZE) {
                    if outside_candidates.len() >= target_count {
                        quota_reached = true;
                        break;
                    }
                    let Some(remaining) = budget.checked_sub(started.elapsed()) else {
                        budget_capped = true;
                        break;
                    };
                    let batch =
                        resolve_batch(chunk, auth, resolver, ResolveMode::OutsideOnly, remaining).await;
                    for (pick, song) in chunk.iter().zip(batch) {
                        let Some(song) = song else { continue };
                        if song.is_local || !allowed(&song) || !played.take(&song) {
                            continue;
                        }
                        outside_candidates.push((song, pick.score));
                    }
                }
                if outside_candidates.len() < target_count
                    && widen
                    && !ran_tag_all
                    && budget.checked_sub(started.elapsed()).is_some()
                    && let Some(genre) = seed
                        .library_song
                        .as_ref()
                        .and_then(|song| radio_blend::primary_genre(song.genre.as_deref()))
                {
                    tag_expanded = true;
                    let mut tag_answers: Vec<RadioAnswer> = self
                        .sources
                        .tag_all(&genre, ask_count)
                        .await
                        .into_iter()
                        .map(|mut answer| {
                            answer.library_songs.clear();
                            radio_blend::without_filler_or_bans(answer, bans)
                        })
                        .collect();
                    tag_answers.retain(|answer| !answer.tracks.is_empty());
                    let tag_picks =
                        radio_blend::blend(&tag_answers, &weights, blend_cap, &seed_key, seed_id, count);
                    for chunk in tag_picks.chunks(DISCOVERY_BATCH_SIZE) {
                        if outside_candidates.len() >= target_count {
                            quota_reached = true;
                            break;
                        }
                        let Some(remaining) = budget.checked_sub(started.elapsed()) else {
                            budget_capped = true;
                            break;
                        };
                        let batch =
                            resolve_batch(chunk, auth, resolver, ResolveMode::OutsideOnly, remaining).await;
                        for (pick, song) in chunk.iter().zip(batch) {
                            let Some(song) = song else { continue };
                            if song.is_local || !allowed(&song) || !played.take(&song) {
                                continue;
                            }
                            outside_candidates.push((song, pick.score));
                        }
                    }
                }
                outside_candidates
                    .into_iter()
                    .map(|(song, _)| song)
                    .take(target_count)
                    .collect()
            }
            Some(pct) => {
                let budget = *self.resolve_budget.lock();
                let started = Instant::now();
                let outside_target = ((target_count as f64) * f64::from(pct) / 100.0).ceil() as usize;
                let mut outside_candidates: Vec<(Song, f64)> = Vec::new();
                let mut local_candidates: Vec<(Song, f64)> = Vec::new();

                for chunk in picks.chunks(DISCOVERY_BATCH_SIZE) {
                    if outside_candidates.len() >= outside_target
                        && (outside_candidates.len() + local_candidates.len()) >= target_count
                    {
                        quota_reached = true;
                        break;
                    }
                    let Some(remaining) = budget.checked_sub(started.elapsed()) else {
                        budget_capped = true;
                        break;
                    };
                    let batch =
                        resolve_batch(chunk, auth, resolver, ResolveMode::PreferLocal, remaining).await;
                    for (pick, song) in chunk.iter().zip(batch) {
                        let Some(song) = song else { continue };
                        if !allowed(&song) || !played.take(&song) {
                            continue;
                        }
                        if song.is_local {
                            local_candidates.push((song, pick.score));
                        } else {
                            outside_candidates.push((song, pick.score));
                        }
                    }
                }

                if pct >= 50
                    && outside_candidates.len() < outside_target
                    && widen
                    && !ran_tag_all
                    && budget.checked_sub(started.elapsed()).is_some()
                    && let Some(genre) = seed
                        .library_song
                        .as_ref()
                        .and_then(|song| radio_blend::primary_genre(song.genre.as_deref()))
                {
                    tag_expanded = true;
                    let mut tag_answers: Vec<RadioAnswer> = self
                        .sources
                        .tag_all(&genre, ask_count)
                        .await
                        .into_iter()
                        .map(|mut answer| {
                            answer.library_songs.clear();
                            radio_blend::without_filler_or_bans(answer, bans)
                        })
                        .collect();
                    tag_answers.retain(|answer| !answer.tracks.is_empty());
                    let tag_picks =
                        radio_blend::blend(&tag_answers, &weights, blend_cap, &seed_key, seed_id, count);
                    for chunk in tag_picks.chunks(DISCOVERY_BATCH_SIZE) {
                        if outside_candidates.len() >= outside_target {
                            quota_reached = true;
                            break;
                        }
                        let Some(remaining) = budget.checked_sub(started.elapsed()) else {
                            budget_capped = true;
                            break;
                        };
                        let batch =
                            resolve_batch(chunk, auth, resolver, ResolveMode::OutsideOnly, remaining).await;
                        for (pick, song) in chunk.iter().zip(batch) {
                            let Some(song) = song else { continue };
                            if song.is_local || !allowed(&song) || !played.take(&song) {
                                continue;
                            }
                            outside_candidates.push((song, pick.score));
                        }
                    }
                }

                self.apply_sonic_ranking(seed, &mut local_candidates);
                let outside_take = outside_candidates
                    .len()
                    .min(outside_target.max(target_count.saturating_sub(local_candidates.len())));
                let local_take = local_candidates
                    .len()
                    .min(target_count.saturating_sub(outside_take));
                let mut combined: Vec<(Song, f64)> = Vec::with_capacity(outside_take + local_take);
                combined.extend(outside_candidates.into_iter().take(outside_take));
                combined.extend(local_candidates.into_iter().take(local_take));
                combined.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
                combined.into_iter().map(|(song, _)| song).collect()
            }
        };

        if discovery_target.is_some() {
            let local_resolved = songs.iter().filter(|song| song.is_local).count();
            let outside_resolved = songs.len() - local_resolved;
            info!(
                "Radio discovery for '{} - {}': target={:?}, local={local_resolved}, outside={outside_resolved}, tag_expanded={tag_expanded}, budget_capped={budget_capped}, quota_reached={quota_reached}",
                seed.artist, seed.title, discovery_target
            );
        }

        // A library-led radio keeps its order: its neighbors often share the seed's artist (one
        // uploader for a whole playlist), and spacing by artist would push every one of them
        // back. Pure outside-only radio (100%) has no library neighbors, so keep artist spacing.
        if library_led && discovery_target != Some(100) {
            info!("Radio for '{} - {}': led by the library", seed.artist, seed.title);
            songs
        } else if client_order {
            // Octo's own apps mix the radio themselves and ask for the order of fit
            // (octoMix=client).
            info!("Radio for '{} - {}': client order", seed.artist, seed.title);
            last_fm_radio_spacing::spread(
                &songs,
                |song: &Song| Some(song.artist.clone()),
                Some(&seed.artist),
            )
        } else {
            // For every other app this order is the radio, so outside songs are placed at random
            // at the radio's own mix: the share of its songs from outside the library, not the
            // Discovery balance, which is Your Radio's (last_fm_radio_placement). Artists are
            // spaced as spread spaces them, with no title gap.
            let outside = songs.iter().filter(|song| !song.is_local).count();
            let share = if songs.is_empty() {
                0.0
            } else {
                outside as f64 / songs.len() as f64
            };
            info!(
                "Radio for '{} - {}': placed at share {share:.2}",
                seed.artist, seed.title
            );
            let randomizer = self.randomizer.lock().clone();
            let mut random = randomizer();
            last_fm_radio_placement::place(
                &songs,
                |song: &Song| !song.is_local,
                |song: &Song| Some(song.artist.clone()),
                Some(&seed.artist),
                Spacing::artists(last_fm_radio_spacing::GAP),
                share,
                &mut *random,
            )
        }
    }

    /// What radio learns from: these songs went out to `listener`, each for its source.
    fn served(&self, listener: Option<&str>, songs: &[Song]) {
        if let Some(outcomes) = &self.outcomes {
            outcomes.served(
                listener,
                songs.iter().map(|song| {
                    (
                        song.id.as_str(),
                        radio_provider::from_display_name(song.suggested_by.as_deref()),
                    )
                }),
                None,
                true,
            );
        }
    }

    /// Whether a song may play on `listener`'s radio: clean for a kid profile, and no cover or
    /// instrumental take when the admin hides them.
    fn allowed_for(&self, listener: Option<&str>) -> impl Fn(&Song) -> bool + use<> {
        let settings = self.settings.current();
        let filter = kid_filter::explicit_filter_for(&settings, self.family.as_deref(), listener);
        let skip_covers_and_instrumentals = settings.soulseek.skip_covers_and_instrumentals;
        move |song: &Song| {
            let explicit_ok = match filter {
                ExplicitFilter::CleanOnly => octo_core::models::domain::explicit_status::clean_only_allows(
                    song.explicit_content_lyrics,
                ),
                ExplicitFilter::ExplicitOnly => song.explicit_content_lyrics != Some(3),
                ExplicitFilter::All => true,
            };
            explicit_ok && !skipped_takes::hides_song(song, skip_covers_and_instrumentals)
        }
    }

    /// Radio with outside music off (Discovery 0), from Octo's own walk over the listener's
    /// library index, in play order, for [`Self::build`] and [`Self::start`] alike. None, so the
    /// blended radio answers, for any other Discovery share, when there is no listener, no graph,
    /// Octo's smart radio is off or weighs nothing, the listener's first index is not built
    /// within [`super::library_radio::FIRST_BUILD_WAIT`] (its build carries on, or starts now when
    /// another listener's was in its way), another graph was mounted since that index, no pick has
    /// a graph link, or fewer than [`LIBRARY_RADIO_FEWEST`] songs (or the count asked) are found
    /// and read within the resolution budget. A short answer past that is honest: the library
    /// holds no more songs of the seed's kind, and none are made up to fill it. A seed song the
    /// index does not hold yet starts a build once the index is old enough
    /// ([`LibraryRadio::needs_rebuild`]); an outside seed the library holds by artist and title is
    /// that library song.
    async fn library_radio_songs(&self, asked: &SourceAsk) -> Option<Vec<Song>> {
        let SourceAsk {
            seed,
            count,
            listener,
            auth,
            bans,
            resolver,
            discovery_target,
            ..
        } = asked;
        let count = *count;
        if discovery_target.map(|pct| pct.clamp(0, 100)) != Some(0) {
            return None;
        }
        let library = self.library.as_ref()?;
        let listener = listener.as_deref()?;
        if count <= 0
            || !self
                .sources
                .available()
                .iter()
                .any(|source| source.provider() == OPEN_MUSIC_GRAPH)
        {
            return None;
        }
        library.graph()?;
        let until = tokio::time::Instant::now() + *self.resolve_budget.lock();
        let now = chrono::Utc::now();
        let library_seed = seed.library_song.as_ref().map(|song| song.id.as_str());
        if library.needs_rebuild(listener, library_seed, now) {
            library.rebuild(listener, resolver.proxy(), auth);
        }
        let Some(index) = library.index_soon(listener).await else {
            library.rebuild(listener, resolver.proxy(), auth);
            return None;
        };
        let graph = library.graph_of(&index)?;
        let seed_id = library_seed.or_else(|| {
            (!seed.title.is_empty())
                .then(|| index.find(&seed.artist, &seed.title))
                .flatten()
        });
        let started = Instant::now();
        let exclude = HashSet::new();
        let ask = LibraryAsk {
            seed_song: seed_id,
            seed_title: &seed.title,
            seed_recording_mbid: seed
                .library_song
                .as_ref()
                .and_then(|song| song.music_brainz_recording_id.as_deref()),
            seed_artist: &seed.artist,
            count: (count as usize + LIBRARY_RADIO_SLACK).min(MAX_RADIO_SONGS),
            most_per_artist: 0,
            explicit: kid_filter::explicit_filter_for(
                &self.settings.current(),
                self.family.as_deref(),
                Some(listener),
            ),
            exclude: &exclude,
            now,
        };
        let randomizer = self.randomizer.lock().clone();
        let mut random = randomizer();
        let picks = index.radio(Some(&graph), &ask, &mut *random);
        let walked = started.elapsed();
        if !picks.iter().any(|pick| pick.why.is_graph_link()) {
            info!(
                "Library radio for '{} - {}': the smart radio links nothing in the library to it",
                seed.artist, seed.title
            );
            return None;
        }
        let gate = Semaphore::new(10);
        let read: Vec<Option<Song>> = futures::future::join_all(picks.iter().map(|pick| {
            let gate = &gate;
            async move {
                tokio::time::timeout_at(until, async {
                    let _permit = gate.acquire().await.expect("the gate is never closed");
                    resolver.read_library_song(&pick.id, auth).await
                })
                .await
                .ok()
                .flatten()
            }
        }))
        .await;
        let allowed = self.allowed_for(Some(listener));
        let mut played = Played::after(seed);
        let name = radio_provider::display_name(Some(OPEN_MUSIC_GRAPH)).map(str::to_string);
        let mut why: IndexMap<&'static str, usize> = IndexMap::new();
        let songs: Vec<Song> = picks
            .iter()
            .zip(read)
            .filter_map(|(pick, song)| song.map(|song| (pick, song)))
            .filter(|(_, song)| {
                allowed(song)
                    && !bans.contains(&seed_normalizer::track_key(&song.artist, &song.title))
                    && played.take(song)
            })
            .take(count as usize)
            .map(|(pick, mut song)| {
                *why.entry(pick.why.name()).or_insert(0) += 1;
                debug!(
                    "Library radio pick '{} - {}': {}",
                    song.artist,
                    song.title,
                    pick.why.name()
                );
                song.suggested_by = name.clone();
                song
            })
            .collect();
        info!(
            "Library radio for '{} - {}': {} of {count} in {} us, from {}",
            seed.artist,
            seed.title,
            songs.len(),
            walked.as_micros(),
            why.iter()
                .map(|(why, n)| format!("{why} {n}"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        if songs.len() < (count as usize).min(LIBRARY_RADIO_FEWEST) {
            return None;
        }
        if let Some(outcomes) = &self.outcomes {
            outcomes.served(
                Some(listener),
                songs
                    .iter()
                    .map(|song| (song.id.as_str(), Some(OPEN_MUSIC_GRAPH))),
                None,
                true,
            );
        }
        Some(songs)
    }

    /// Sound check: a library pick that sounds far from the seed slips down, one that sounds
    /// close moves up. Only songs Octo has analyzed have a sound, so outside songs keep their score.
    fn apply_sonic_ranking(&self, seed: &RadioSeed, scored: &mut [(Song, f64)]) {
        if let Some(sonic) = &self.sonic
            && self.settings.current().radio_sources.sounds_alike
            && let Some(seed_song) = seed.library_song.as_ref().filter(|song| !song.id.is_empty())
        {
            let fit = sonic.fit_factors(
                &seed_song.id,
                scored
                    .iter()
                    .filter(|(song, _)| song.is_local)
                    .map(|(song, _)| song.id.as_str()),
            );
            if !fit.is_empty() {
                for (song, score) in scored.iter_mut() {
                    *score *= fit.get(&song.id).copied().unwrap_or(1.0);
                }
                // A stable sort, highest score first.
                scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
            }
        }
    }
}

#[derive(Clone, Copy)]
enum ResolveMode {
    PreferLocal,
    LocalOnly,
    OutsideOnly,
}

async fn resolve_batch(
    chunk: &[RadioPick],
    auth: &IndexMap<String, String>,
    resolver: &LastFmRadioTrackResolver,
    mode: ResolveMode,
    remaining: Duration,
) -> Vec<Option<Song>> {
    let gate = Semaphore::new(10);
    futures::future::join_all(chunk.iter().map(|pick| {
        let gate = &gate;
        async move {
            let _permit = gate.acquire().await.expect("the gate is never closed");
            tokio::time::timeout(remaining, resolve(pick, auth, resolver, mode))
                .await
                .ok()
                .flatten()
        }
    }))
    .await
}

/// One pick as a song the listener can play, marked with its source.
async fn resolve(
    pick: &RadioPick,
    auth: &IndexMap<String, String>,
    resolver: &LastFmRadioTrackResolver,
    mode: ResolveMode,
) -> Option<Song> {
    let song = match (mode, &pick.library_song, &pick.track) {
        (ResolveMode::OutsideOnly, Some(_), _) => None,
        (_, Some(library), _) if pick.needs_reading => resolver.read_library_song(&library.id, auth).await,
        (_, Some(library), _) => Some(library.clone()),
        (ResolveMode::LocalOnly, None, Some(track)) => {
            resolver
                .resolve_local_only(&track.artist, &track.title, auth)
                .await
        }
        (ResolveMode::OutsideOnly, None, Some(track)) => {
            resolver
                .resolve_outside_only(
                    &track.artist,
                    &track.artists,
                    &track.title,
                    track.duration,
                    track.catalog_seconds.zip(track.catalog_from),
                    auth,
                    track
                        .you_tube_id
                        .as_deref()
                        .map(|video| (video, track.you_tube_seconds)),
                )
                .await
        }
        (ResolveMode::PreferLocal, None, Some(track)) => {
            resolver
                .resolve(
                    &track.artist,
                    &track.artists,
                    &track.title,
                    track.duration,
                    track.catalog_seconds.zip(track.catalog_from),
                    auth,
                    track
                        .you_tube_id
                        .as_deref()
                        .map(|video| (video, track.you_tube_seconds)),
                )
                .await
        }
        (_, None, None) => {
            debug!("radio resolve failed for a {} pick", pick.provider);
            None
        }
    };
    song.map(|mut song| {
        song.suggested_by = radio_provider::display_name(Some(&pick.provider)).map(str::to_string);
        song
    })
}

#[cfg(test)]
#[path = "song_radio_service_tests.rs"]
mod tests;
