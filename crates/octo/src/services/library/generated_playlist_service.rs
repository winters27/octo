//! The generated playlists and their state file, `generated-playlists.json`.
//!
//! Genre, decade, year, country and artist mixes built from the listener's own library and
//! served like radio stations: per listener, read-only, under ids that start "og" so they
//! can never be mistaken for a Navidrome playlist. Nothing is written to Navidrome.
//!
//! Year mixes are counted from the same walk of the library as Made for you. Artist mixes are
//! the listener's most played artists, each drawn once a period from the artist's own songs
//! and the library's songs by the artists Last.fm calls similar, and kept on disk as Made for
//! you is.
//!
//! Which mixes exist is decided from counts refreshed every RefreshHours, with hysteresis so a
//! genre sitting at the threshold does not appear and vanish on alternate days. What is in a mix
//! is a seeded draw per listener and period, so it holds still for the period and every client
//! sees the same tracks, then changes. The rules are
//! `octo_core::library::generated_playlist_service`.
//!
//! The Made for you lists (New Releases, Rediscover, Deep Cuts) live here too, on by default and
//! switched apart from the mixes: built in the same refresh, from one walk of the listener's
//! library as they see it, and kept on disk, so opening one never waits on a build. The picking
//! is `octo_core::library::for_you_lists`.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use chrono::{DateTime, Datelike, TimeDelta, Utc};
use indexmap::IndexMap;
use octo_core::common::dotnet_random::DotnetRandom;
use octo_core::common::{SingleFlight, dotnet};
use octo_core::json::dom::Node;
use octo_core::last_fm::last_fm_radio_recommendation_service::ARTIST_RADIO_NEIGHBOURS;
use octo_core::library::for_you_lists;
use octo_core::library::generated_playlist_service::{
    ARTIST_MIX_SLACK, ARTIST_PREFIX, ArtistMix, BLEND_CANDIDATES, COUNTRY_PREFIX, FIRST_DECADE,
    MAX_GENRE_PAGES, POOL_PAGE, StateDocument, UserMixes, YEAR_PREFIX, active_mixes, apply_hysteresis,
    artist_mix_key, artist_mixes_on, blend, count_years, country_mixes_on, describe, dotnet_ticks,
    for_you_on, is_stale, kept_artist_mixes, kinds_of, mixes_on, parse_genres, period_index, playlist_id,
    seed, select, str_of, user_key, year_mixes_on,
};
use octo_core::models::domain::Song;
use octo_core::models::radio::{LastFmRadioStation, LastFmRadioStationKind};
use octo_core::settings::{ExplicitFilter, GeneratedPlaylistSettings, SettingsStore};
use octo_subsonic::subsonic_response_builder::SubsonicResponseBuilder;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

pub use octo_core::library::generated_playlist_service::GeneratedPlaylist;

use super::artist_country::CountryLibrary;
use super::for_you_lists::{CatalogSeed, Entry, NewReleasesBuilder, mint};
use super::liked_songs::{LikedIndex, LikedSongs, Reading};
use crate::services::family::{FamilyStore, kid_filter};
use crate::services::framework::{DotnetDictionary, MemoryCache};
use crate::services::last_fm::{LastFmService, OperationCanceled};
use crate::services::radio::library_radio::{
    IndexRow, LibraryAsk, LibraryIndex, LibraryRadio, MIX_SLOT_WAIT,
};
use crate::services::radio::open_music_graph_store::GraphView;
use crate::services::state_file;
use crate::services::subsonic::SubsonicProxyService;

const FIRST_LIST_WAIT: Duration = Duration::from_millis(1500);
const REFRESH_DEADLINE: Duration = Duration::from_secs(120);
// New Releases asks the catalog for up to NewReleaseArtists artists on its background lane.
const FOR_YOU_REFRESH_DEADLINE: Duration = Duration::from_secs(6 * 60);
/// A library bigger than this is walked this far: 40,000 songs.
pub const MAX_WALK_PAGES: i32 = 80;
const FOR_YOU_PREFIX: &str = "for:";
// Where a stored outside song of New Releases keeps what it is made from; never sent out.
const SEED_FIELD: &str = "octoCatalog";
const RETRY_AFTER_FAILURE: TimeDelta = TimeDelta::minutes(5);
/// How long a listener's hearts and ratings, read once, serve every list they open.
const MARKS_FOR: Duration = Duration::from_secs(60);
/// The most ratings set through Octo remembered per listener.
const RATED_KEPT: usize = 1000;
/// The most mix draws reading Navidrome at once, across every listener.
const DRAWS_AT_ONCE: usize = 3;
/// The kept draws' file, beside the mixes' own.
const DRAWS_FILE: &str = "mix-draws.json";
/// Maximum number of listeners whose last Liked Songs snapshot is cached in memory.
const MAX_LAST_LIKED_USERS: usize = 256;

/// A library song's marks as its listener left them: when it was hearted, and its rating.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Marks {
    pub starred: Option<String>,
    pub rating: Option<i64>,
}

/// A listener's hearted songs, by id.
pub type MarksById = HashMap<String, Marks>;

/// One mix's kept draw: the period it was drawn for and its songs as Navidrome sent them.
#[derive(Clone)]
struct Drawn {
    period_start: DateTime<Utc>,
    period_end: DateTime<Utc>,
    songs: Arc<Vec<Node>>,
}

/// `mix-draws.json`: each listener's kept draws, by user key and mix id.
#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct DrawsDocument {
    users: IndexMap<String, IndexMap<String, SavedDraw>>,
}

/// One kept draw as written: its period and its songs, each as Navidrome's JSON.
#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct SavedDraw {
    period_start_utc: DateTime<Utc>,
    period_end_utc: DateTime<Utc>,
    songs: Vec<String>,
}

/// Told the listener and the mix id of each draw kept, so the list says it changed.
pub type LateDraw = Arc<dyn Fn(&str, &str) + Send + Sync>;
/// Told each time the kept draws were written, so the lists' stamps the draws raised are written
/// with them, once.
pub type DrawsSaved = Arc<dyn Fn() + Send + Sync>;

/// A batch of draws of one listener's mixes (a refresh's, or a listing's new mixes): while it
/// runs their draws are kept without being written one by one, and it writes `mix-draws.json`
/// once when it ends.
struct Drawing<'a> {
    service: &'a GeneratedPlaylistService,
    user: String,
}

impl<'a> Drawing<'a> {
    fn start(service: &'a GeneratedPlaylistService, username: &str) -> Self {
        let user = user_key(username);
        *service.drawing.lock().entry(user.clone()).or_default() += 1;
        Drawing { service, user }
    }
}

impl Drop for Drawing<'_> {
    fn drop(&mut self) {
        {
            let mut drawing = self.service.drawing.lock();
            if let Some(count) = drawing.get_mut(&self.user) {
                *count -= 1;
                if *count == 0 {
                    drawing.remove(&self.user);
                }
            }
        }
        self.service.save_draws();
    }
}

/// Liked Songs as one read of the hearted songs gives it: the row and its songs.
#[derive(Debug, Clone)]
pub struct Liked {
    pub row: GeneratedPlaylist,
    pub songs: Vec<Node>,
}

/// In tests: where every draw waits once it holds its permit and before it reads Navidrome, how
/// many draws are past their permit, and the most there were at once.
#[cfg(test)]
#[allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]
pub(crate) struct DrawGate {
    open: tokio::sync::Semaphore,
    arrived: tokio::sync::Notify,
    ended: tokio::sync::Notify,
    running: std::sync::atomic::AtomicUsize,
    most: std::sync::atomic::AtomicUsize,
}

#[cfg(test)]
#[allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]
impl DrawGate {
    fn new() -> Self {
        DrawGate {
            open: tokio::sync::Semaphore::new(0),
            arrived: tokio::sync::Notify::new(),
            ended: tokio::sync::Notify::new(),
            running: std::sync::atomic::AtomicUsize::new(0),
            most: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    async fn arrive(&self) {
        use std::sync::atomic::Ordering::SeqCst;
        let now = self.running.fetch_add(1, SeqCst) + 1;
        self.most.fetch_max(now, SeqCst);
        self.arrived.notify_one();
        // A permit, given back at once: once the gate is open every draw goes through.
        let _ = self.open.acquire().await;
    }

    fn leave(&self) {
        self.running.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        self.ended.notify_one();
    }

    /// Lets every draw through, from now on.
    pub(crate) fn open(&self) {
        self.open.add_permits(1);
    }

    /// The most draws that were past their permit at once.
    pub(crate) fn most(&self) -> usize {
        self.most.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Waits until `count` draws are past their permit (the caller bounds the wait).
    pub(crate) async fn until_running(&self, count: usize) {
        while self.running.load(std::sync::atomic::Ordering::SeqCst) < count {
            self.arrived.notified().await;
        }
    }

    /// Waits on each draw's end until `done` holds (the caller bounds the wait).
    pub(crate) async fn until(&self, done: impl Fn() -> bool) {
        while !done() {
            self.ended.notified().await;
        }
    }
}

/// The listeners' mixes and when each was last counted, under `_lock`.
#[derive(Default)]
struct Mixes {
    users: IndexMap<String, UserMixes>,
    last_attempt: HashMap<String, DateTime<Utc>>,
}

pub struct GeneratedPlaylistService {
    state_path: Option<PathBuf>,
    /// A background `SubsonicProxyService`, with no request behind it.
    proxy: SubsonicProxyService,
    /// The generated playlist and genre settings, read at use.
    settings: Arc<SettingsStore>,
    refreshes: SingleFlight<String, bool>,
    /// The Discovery blend's candidates, until their station changes.
    drawn: MemoryCache<Arc<Vec<Node>>>,
    /// Each listener's kept draws, by user key and mix id: one per mix, the newest period's.
    /// Never taken while `state` is held.
    draws_kept: Mutex<IndexMap<String, IndexMap<String, Drawn>>>,
    /// `mix-draws.json` (None keeps the draws in memory only).
    draws_path: Option<PathBuf>,
    /// The draws running now, one per listener, mix and period.
    draws: SingleFlight<String, Arc<Vec<Node>>>,
    /// The draws reading Navidrome at once, across every listener.
    draw_permits: tokio::sync::Semaphore,
    /// The mixes whose draw failed (or found no songs) since their listener's last refresh, by
    /// user key and mix id: a listing does not draw them again; the next refresh does.
    draws_failed: Mutex<HashSet<String>>,
    /// The listeners whose draws run as a batch now ([`Drawing`]), with how many batches run.
    drawing: Mutex<HashMap<String, usize>>,
    /// Held while `mix-draws.json` is written, so writes land in the order their snapshots were
    /// taken.
    draws_file: Mutex<()>,
    /// The listener's library as their refresh walked it, while that refresh draws their mixes:
    /// the country mixes are drawn from it instead of walking again.
    walked: Mutex<HashMap<String, Arc<Vec<Node>>>>,
    /// Told of each draw kept.
    late_draw: OnceLock<LateDraw>,
    /// Told each time the kept draws were written.
    draws_saved: OnceLock<DrawsSaved>,
    /// The last read of each listener's hearted songs that succeeded, for Liked Songs.
    last_liked: Mutex<IndexMap<String, Arc<Vec<Node>>>>,
    #[cfg(test)]
    draw_gate: OnceLock<Arc<DrawGate>>,
    /// Each listener's hearts, read from Navidrome at most once a minute.
    marks: MemoryCache<Arc<MarksById>>,
    /// The same read's songs, as Navidrome described them, for Liked Songs.
    starred_songs: MemoryCache<Arc<Vec<Node>>>,
    /// The same songs, ready to be told from a song found online.
    liked_songs: Arc<LikedSongs>,
    /// Ratings set through Octo, per listener, with when: Navidrome lists ratings only on
    /// hearted songs, so these keep the rest of a list current for as long as a read of the
    /// hearts is (a rating changed in another app since is not seen here).
    rated: Mutex<HashMap<String, IndexMap<String, (i64, Instant)>>>,
    state: Mutex<Mixes>,
    /// What New Releases needs, used when it builds the list: None leaves New Releases as it
    /// was.
    for_you: Option<ForYouServices>,
    /// The library walk and artist countries the country mixes share. None: no country mixes.
    countries: Option<Arc<CountryLibrary>>,
    /// Each listener's library song ids from their last walk: their country mixes count only
    /// their own songs.
    listener_songs: Mutex<HashMap<String, Arc<HashSet<String>>>>,
    /// The family, whose kid profiles get clean lists.
    family: Option<Arc<FamilyStore>>,
    /// Last.fm, for the artists like each artist mix's own.
    last_fm: Option<Arc<LastFmService>>,
    /// Octo's own radio, which draws each artist mix from the listener's library and names the
    /// artists like each artist when Last.fm does not. With neither, an artist mix is the
    /// artist's own songs.
    library_radio: Option<Arc<LibraryRadio>>,
}

/// The services New Releases is made with: the catalog walk, and the outside song's JSON.
pub struct ForYouServices {
    pub builder: Arc<NewReleasesBuilder>,
    pub responses: Arc<SubsonicResponseBuilder>,
}

impl GeneratedPlaylistService {
    /// Loads the counts from `state_path` (None or blank keeps them in memory only).
    pub fn new(
        state_path: Option<PathBuf>,
        proxy: SubsonicProxyService,
        settings: Arc<SettingsStore>,
    ) -> Self {
        let state_path = state_path.filter(|path| !dotnet::is_blank(&path.to_string_lossy()));
        let draws_path = state_path.as_ref().map(|path| path.with_file_name(DRAWS_FILE));
        let service = GeneratedPlaylistService {
            state_path,
            proxy,
            settings,
            refreshes: SingleFlight::new(),
            drawn: MemoryCache::new(256),
            draws_kept: Mutex::new(IndexMap::new()),
            draws_path,
            draws: SingleFlight::new(),
            draw_permits: tokio::sync::Semaphore::new(DRAWS_AT_ONCE),
            draws_failed: Mutex::new(HashSet::new()),
            drawing: Mutex::new(HashMap::new()),
            draws_file: Mutex::new(()),
            walked: Mutex::new(HashMap::new()),
            late_draw: OnceLock::new(),
            draws_saved: OnceLock::new(),
            last_liked: Mutex::new(IndexMap::new()),
            #[cfg(test)]
            draw_gate: OnceLock::new(),
            marks: MemoryCache::new(256),
            starred_songs: MemoryCache::new(256),
            liked_songs: Arc::default(),
            rated: Mutex::new(HashMap::new()),
            state: Mutex::new(Mixes::default()),
            for_you: None,
            countries: None,
            listener_songs: Mutex::new(HashMap::new()),
            family: None,
            last_fm: None,
            library_radio: None,
        };
        service.load();
        service.load_draws();
        service
    }

    /// The service with Last.fm, which names the artists like each artist mix's own.
    pub fn with_last_fm(mut self, last_fm: Arc<LastFmService>) -> Self {
        self.last_fm = Some(last_fm);
        self
    }

    /// The service with Octo's own radio, which draws the artist mixes.
    pub fn with_library_radio(mut self, library_radio: Arc<LibraryRadio>) -> Self {
        self.library_radio = Some(library_radio);
        self
    }

    /// The service with what New Releases needs.
    pub fn with_for_you(mut self, for_you: ForYouServices) -> Self {
        self.for_you = Some(for_you);
        self
    }

    /// The service with what the country mixes need.
    pub fn with_countries(mut self, countries: Arc<CountryLibrary>) -> Self {
        self.countries = Some(countries);
        self
    }

    /// Starts a pass over the library's artist countries in the background when the country
    /// mixes are on and one is due.
    fn start_country_pass(self: &Arc<Self>, settings: &GeneratedPlaylistSettings) {
        if !country_mixes_on(settings)
            || !self
                .countries
                .as_ref()
                .is_some_and(|countries| countries.pass_due())
        {
            return;
        }
        let service = Arc::clone(self);
        tokio::spawn(async move { service.country_pass().await });
    }

    /// One pass over the library's artist countries (see [`CountryLibrary::run_pass`]); when it
    /// learned something, every listener's country mixes are counted again from it.
    pub async fn country_pass(self: &Arc<Self>) {
        let Some(countries) = &self.countries else {
            return;
        };
        let settings = self.settings.current().generated_playlists.clone();
        let budget = u32::try_from(settings.effective_country_lookups_per_refresh()).unwrap_or(0);
        if countries.run_pass(budget).await {
            self.recount_countries();
        }
    }

    /// Every listener's country mixes counted again from the last walk and what is known of
    /// its artists, over the songs of their own library, with the same thresholds as before;
    /// nothing else of their mixes changes. A listener whose library has not been walked since
    /// Octo started keeps their counts until their next refresh.
    fn recount_countries(&self) {
        let settings = self.settings.current().generated_playlists.clone();
        let Some(countries) = self.countries.as_ref() else {
            return;
        };
        let Some(walked) = countries.last_walk() else {
            return;
        };
        if !country_mixes_on(&settings) {
            return;
        }
        let listeners = self.listener_songs.lock().clone();
        let codes = settings.country_codes();
        let mut state = self.state.lock();
        for (user, mixes) in state.users.iter_mut().filter(|(user, mixes)| {
            mixes.kinds
                == kinds_of(
                    &settings,
                    self.explicit_filter_now(user),
                    self.skips_covers_and_instrumentals(),
                )
        }) {
            let Some(ids) = listeners.get(user) else {
                continue;
            };
            let counts = walked.counts_among(countries.lookup(), &codes, ids);
            mixes.counts.retain(|key, _| !key.starts_with(COUNTRY_PREFIX));
            mixes.counts.extend(counts.clone());
            let shown = apply_hysteresis(
                &counts,
                &mixes.active,
                settings.effective_create_at(),
                settings.effective_remove_below(),
                settings.effective_max_country_playlists(),
            );
            mixes.active.retain(|key| !key.starts_with(COUNTRY_PREFIX));
            mixes.active.extend(shown);
        }
        self.save_locked(&state);
    }

    /// The listener's own songs whose artists are from `code`: which songs those are comes from
    /// the shared walk, and each song is as the listener's own walk describes it, with their
    /// plays and ratings.
    async fn country_pool(
        &self,
        username: &str,
        code: &str,
        auth: &IndexMap<String, String>,
        cancellation_token: &CancellationToken,
    ) -> anyhow::Result<Vec<Node>> {
        let Some(countries) = &self.countries else {
            return Ok(Vec::new());
        };
        let walked = match countries.last_walk() {
            Some(walked) => walked,
            None => match countries.walk().await {
                Some(walked) => walked,
                None => return Ok(Vec::new()),
            },
        };
        let from = walked.ids_from(countries.lookup(), code);
        if from.is_empty() {
            return Ok(Vec::new());
        }
        // The refresh drawing these mixes walked the library already; any other draw walks it.
        let walked = self.walked.lock().get(&user_key(username)).cloned();
        let mine = match walked {
            Some(songs) => songs,
            None => {
                let Some(mine) = self.walk_library(auth, cancellation_token).await? else {
                    return Ok(Vec::new());
                };
                self.remember_songs(username, &mine);
                Arc::new(mine)
            }
        };
        Ok(mine
            .iter()
            .filter(|song| str_of(song, "id").is_some_and(|id| from.contains(id)))
            .cloned()
            .collect())
    }

    /// The ids of the listener's library as their walk read it, for counting their country
    /// mixes.
    fn remember_songs(&self, username: &str, songs: &[Node]) -> Arc<HashSet<String>> {
        let ids: Arc<HashSet<String>> = Arc::new(
            songs
                .iter()
                .filter_map(|song| str_of(song, "id").map(str::to_string))
                .collect(),
        );
        self.listener_songs
            .lock()
            .insert(user_key(username), Arc::clone(&ids));
        ids
    }

    /// The service with the family, so a kid profile's lists are clean.
    pub fn with_family(mut self, family: Arc<FamilyStore>) -> Self {
        self.family = Some(family);
        self
    }

    /// The explicit filter for one listener's lists, which New Releases' outside songs obey as
    /// search and radio's do: the server's, or clean only for a kid profile. It is part of what
    /// decides the lists, so changing it makes them anew.
    fn explicit_filter_now(&self, username: &str) -> ExplicitFilter {
        kid_filter::explicit_filter_for(&self.settings.current(), self.family.as_deref(), Some(username))
    }

    /// Skip covers and instrumentals, which New Releases' outside songs obey as search and radio's do. Also
    /// part of what decides the lists.
    fn skips_covers_and_instrumentals(&self) -> bool {
        self.settings.current().soulseek.skip_covers_and_instrumentals
    }

    /// The listener's mixes, refreshing the counts behind them when they are stale. The first
    /// list ever waits a moment for them, so mixes show on a listener's first look rather than
    /// their second; later refreshes run behind the answer.
    pub async fn list(
        self: &Arc<Self>,
        username: &str,
        auth: &IndexMap<String, String>,
    ) -> Vec<GeneratedPlaylist> {
        let settings = self.settings.current().generated_playlists.clone();
        if dotnet::is_blank(username) || !(mixes_on(&settings) || settings.any_for_you()) {
            return Vec::new();
        }
        self.start_country_pass(&settings);

        let user = user_key(username);
        let now = Utc::now();
        let explicit_filter = self.explicit_filter_now(username);
        let skip_covers_and_instrumentals = self.skips_covers_and_instrumentals();
        let (known, due) = {
            let mut state = self.state.lock();
            let current = state.users.get(&user);
            let known = current.is_some();
            let due = current.is_none_or(|current| {
                is_stale(
                    current,
                    &settings,
                    explicit_filter,
                    skip_covers_and_instrumentals,
                    now,
                )
            }) && state
                .last_attempt
                .get(&user)
                .is_none_or(|attempted| now - *attempted >= RETRY_AFTER_FAILURE);
            if due {
                state.last_attempt.insert(user.clone(), now);
            }
            (known, due)
        };

        if due {
            let service = Arc::clone(self);
            let name = username.to_string();
            let copy = auth.clone();
            let refresh = self.refreshes.run(
                user,
                move |token| async move { service.refresh(&name, &copy, &token).await },
                if settings.new_releases {
                    FOR_YOU_REFRESH_DEADLINE
                } else {
                    REFRESH_DEADLINE
                },
            );
            let name = username.to_string();
            let logged = tokio::spawn(async move {
                if let Err(error) = refresh.await {
                    debug!("Mix refresh failed for {name}: {error:#}");
                }
            });
            if !known {
                let _ = tokio::time::timeout(FIRST_LIST_WAIT, logged).await;
            }
        }
        let now = Utc::now();
        // A listener with mixes to draw and no draw kept at all (the first listing after the
        // upgrade, or a draws file set aside) waits for those draws a moment, as a first listing
        // waits for its refresh; any other listing draws its new mixes behind the answer.
        let none_kept = !self.has_kept_draws(username);
        let waited = due && !known;
        if let Some(batch) = self.draw_new_mixes(username, auth, &settings, now)
            && none_kept
            && !waited
        {
            let _ = tokio::time::timeout(FIRST_LIST_WAIT, batch).await;
        }
        self.current(username, &settings, Utc::now())
    }

    /// The listener's mixes as of now, without refreshing anything or asking Navidrome.
    pub fn current_lists(&self, username: &str) -> Vec<GeneratedPlaylist> {
        let settings = self.settings.current().generated_playlists.clone();
        if dotnet::is_blank(username) {
            return Vec::new();
        }
        self.current(username, &settings, Utc::now())
    }

    /// A mix by id, for this listener, as of now (listed or not yet drawn). None for anyone else's id.
    pub fn find(&self, username: &str, id: &str) -> Option<GeneratedPlaylist> {
        let settings = self.settings.current().generated_playlists.clone();
        if id.is_empty() || !id.starts_with("og") {
            return None;
        }
        // A listed mix as listed; else a mix the listener has whose draw is not kept yet, so a
        // read of it joins that draw.
        let now = Utc::now();
        self.current(username, &settings, now)
            .into_iter()
            .find(|mix| mix.id == id)
            .or_else(|| {
                self.candidates(username, &settings, now)
                    .into_iter()
                    .find(|mix| mix.id == id)
            })
    }

    /// The listener's mixes as listed: Made for you lists and artist mixes with songs, and every
    /// other mix once a draw of it is kept, with that draw's period (the previous period's while
    /// a new one is pending), so a listing's count and length always come from the same rows.
    fn current(
        &self,
        username: &str,
        settings: &GeneratedPlaylistSettings,
        now_utc: DateTime<Utc>,
    ) -> Vec<GeneratedPlaylist> {
        let kept = self
            .draws_kept
            .lock()
            .get(&user_key(username))
            .cloned()
            .unwrap_or_default();
        self.candidates(username, settings, now_utc)
            .into_iter()
            .filter_map(|mix| {
                if !is_drawn(&mix) {
                    return Some(mix);
                }
                let drawn = kept.get(&mix.id)?;
                Some(GeneratedPlaylist {
                    period_start_utc: drawn.period_start,
                    period_end_utc: drawn.period_end,
                    ..mix
                })
            })
            .collect()
    }

    /// Every mix the listener has now, for this period, drawn or not.
    fn candidates(
        &self,
        username: &str,
        settings: &GeneratedPlaylistSettings,
        now_utc: DateTime<Utc>,
    ) -> Vec<GeneratedPlaylist> {
        let user = user_key(username);
        let hours = settings.effective_refresh_hours();
        let period = period_index(now_utc, hours);
        let start = DateTime::UNIX_EPOCH + TimeDelta::hours(period * i64::from(hours));
        let end = start + TimeDelta::hours(i64::from(hours));

        let state = self.state.lock();
        let Some(mixes) = state.users.get(&user) else {
            return Vec::new();
        };
        // Made for you first, newest to oldest, and only a list with something in it.
        let for_you = for_you_lists::KINDS
            .iter()
            .filter(|kind| {
                for_you_on(settings, kind) && mixes.for_you.get(**kind).is_some_and(|songs| !songs.is_empty())
            })
            .map(|kind| {
                let key = format!("{FOR_YOU_PREFIX}{kind}");
                GeneratedPlaylist {
                    id: playlist_id(username, &key),
                    key,
                    kind: kind.to_string(),
                    label: for_you_lists::name(kind).to_string(),
                    name: for_you_lists::name(kind).to_string(),
                    owner: username.trim().to_string(),
                    pool_size: mixes.for_you.get(*kind).map_or(0, Vec::len) as i32,
                    period_start_utc: start,
                    period_end_utc: end,
                }
            });
        let mixes_shown = mixes_on(settings);
        let list: Vec<GeneratedPlaylist> = for_you.collect();
        // Artist mixes last, in rank order, each named after its artist by the name format.
        let artists = mixes
            .artist_mixes
            .iter()
            .filter(|_| mixes_shown && settings.artists)
            .filter(|(_, mix)| !mix.songs.is_empty())
            .map(|(key, mix)| GeneratedPlaylist {
                id: playlist_id(username, key),
                key: key.clone(),
                kind: "artist".to_string(),
                label: mix.name.clone(),
                name: settings.name(&mix.name),
                owner: username.trim().to_string(),
                pool_size: i32::try_from(mix.songs.len()).unwrap_or(i32::MAX),
                period_start_utc: start,
                period_end_utc: end,
            });
        list.into_iter()
            .chain(
                mixes
                    .active
                    .iter()
                    .filter(|_| mixes_shown)
                    .filter(|key| {
                        (settings.genres && key.starts_with("genre:"))
                            || (settings.decades && key.starts_with("decade:"))
                            || (settings.country_mixes && key.starts_with(COUNTRY_PREFIX))
                            || (settings.years && key.starts_with(YEAR_PREFIX))
                    })
                    .map(|key| {
                        let (kind, label) = describe(key);
                        GeneratedPlaylist {
                            id: playlist_id(username, key),
                            key: key.clone(),
                            name: settings.name(&label),
                            kind,
                            label,
                            owner: username.trim().to_string(),
                            pool_size: mixes.counts.get(key).copied().unwrap_or(0),
                            period_start_utc: start,
                            period_end_utc: end,
                        }
                    }),
            )
            .chain(artists)
            .collect()
    }

    /// The album covers New Releases' own cover is colored from, up to four.
    pub fn for_you_covers(&self, username: &str) -> Vec<String> {
        self.state
            .lock()
            .users
            .get(&user_key(username))
            .map(|state| state.for_you_covers.iter().take(4).cloned().collect())
            .unwrap_or_default()
    }

    /// Count what the listener's library holds per genre and decade, and decide which mixes they
    /// have. Only a complete count replaces the last one: a Navidrome that stops answering half
    /// way must not make every mix vanish. Then every mix is drawn for the period ([`Self::draw_mixes`]).
    async fn refresh(
        self: &Arc<Self>,
        username: &str,
        auth: &IndexMap<String, String>,
        cancellation_token: &CancellationToken,
    ) -> anyhow::Result<bool> {
        let settings = self.settings.current().generated_playlists.clone();
        let mut counts: IndexMap<String, i32> = IndexMap::new();

        if mixes_on(&settings) && settings.genres {
            let Some(genres) = self.count_genres(auth).await else {
                return Ok(false);
            };
            counts.extend(genres);
        }
        if mixes_on(&settings) && settings.decades {
            let last = Utc::now().year() / 10 * 10;
            let mut decade = FIRST_DECADE;
            while decade <= last {
                if cancellation_token.is_cancelled() {
                    return Err(OperationCanceled.into());
                }
                let extra = [
                    ("size", POOL_PAGE.to_string()),
                    ("fromYear", decade.to_string()),
                    ("toYear", (decade + 9).to_string()),
                ];
                let Some(songs) = self
                    .fetch_songs(auth, "rest/getRandomSongs", "randomSongs", &extra)
                    .await
                else {
                    return Ok(false);
                };
                counts.insert(format!("decade:{decade}"), songs.len() as i32);
                decade += 10;
            }
        }
        // One walk of the listener's own library, for Made for you and their country, year and
        // artist mixes.
        let countries_on = country_mixes_on(&settings) && self.countries.is_some();
        let years_on = year_mixes_on(&settings);
        let artists_on = artist_mixes_on(&settings);
        let library_version = self
            .library_radio
            .as_ref()
            .map_or(0, |radio| radio.library_version());
        let library = if settings.any_for_you() || countries_on || years_on || artists_on {
            self.walk_library(auth, cancellation_token).await?
        } else {
            None
        };
        // Years from the same walk. A walk that failed keeps the year counts they had.
        if years_on {
            match library.as_deref() {
                Some(songs) => counts.extend(count_years(songs)),
                None => counts.extend(self.counts_before(username, YEAR_PREFIX)),
            }
        }
        // Countries from the walk every listener shares, as far as their artists are known by
        // now, counted over the listener's own songs: a pass that learns more counts them again.
        // A walk that failed keeps the country counts they had.
        if countries_on {
            let mine = library
                .as_deref()
                .map(|songs| self.remember_songs(username, songs));
            if let Some(countries) = &self.countries
                && let Some(walked) = countries.last_walk()
            {
                match mine {
                    Some(ids) => {
                        counts.extend(walked.counts_among(
                            countries.lookup(),
                            &settings.country_codes(),
                            &ids,
                        ));
                    }
                    None => counts.extend(self.counts_before(username, COUNTRY_PREFIX)),
                }
            }
        }

        let explicit_filter = self.explicit_filter_now(username);
        let skip_covers_and_instrumentals = self.skips_covers_and_instrumentals();
        let before = self.state.lock().users.get(&user_key(username)).cloned();
        // The artist mixes read the walk once into an index, off the async threads, and draw every
        // artist's mix from it.
        let (library, artist_index) = match library {
            Some(songs) if artists_on => {
                let (songs, index) = tokio::task::spawn_blocking(move || {
                    let index = for_you_lists::ArtistIndex::new(&songs);
                    (songs, index)
                })
                .await?;
                (Some(songs), Some(index))
            }
            library => (library, None),
        };
        let artist_mixes = if artists_on {
            let own_radio = match library.as_deref() {
                Some(songs) => {
                    self.own_radio_index(username, songs, auth, library_version, cancellation_token)
                        .await
                }
                None => None,
            };
            self.build_artist_mixes(
                username,
                library.as_deref().zip(artist_index.as_ref()),
                own_radio,
                &settings,
                before.as_ref(),
                cancellation_token,
            )
            .await?
        } else {
            IndexMap::new()
        };
        // The country mixes are drawn from this same walk once the counts are in.
        let walked = if countries_on {
            library.clone().map(Arc::new)
        } else {
            None
        };
        let (for_you, covers) = if settings.any_for_you() {
            self.build_for_you(
                username,
                library,
                &settings,
                explicit_filter,
                skip_covers_and_instrumentals,
                before.as_ref(),
                cancellation_token,
            )
            .await?
        } else {
            (IndexMap::new(), Vec::new())
        };

        {
            let mut state = self.state.lock();
            let user = user_key(username);
            let previous = state
                .users
                .get(&user)
                .map(|old| old.active.clone())
                .unwrap_or_default();
            let active = active_mixes(&counts, &previous, &settings);
            state.users.insert(
                user,
                UserMixes {
                    active,
                    counts: counts.clone(),
                    counts_utc: Utc::now(),
                    kinds: kinds_of(&settings, explicit_filter, skip_covers_and_instrumentals),
                    for_you,
                    for_you_covers: covers,
                    artist_mixes,
                },
            );
            self.save_locked(&state);
        }
        info!(
            "Mixes for {username}: {} from {} genres and decades",
            counts.values().filter(|count| **count > 0).count(),
            counts.len()
        );
        // The pools were rebuilt: each mix is drawn now, for this period, with the listener's
        // own sign-in.
        self.draw_mixes(username, auth, walked).await;
        Ok(true)
    }

    /// The counts the listener's last refresh made for one kind of mix, by its key's prefix.
    fn counts_before(&self, username: &str, prefix: &str) -> Vec<(String, i32)> {
        self.state
            .lock()
            .users
            .get(&user_key(username))
            .map(|before| {
                before
                    .counts
                    .iter()
                    .filter(|(key, _)| key.starts_with(prefix))
                    .map(|(key, count)| (key.clone(), *count))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The listener's artist mixes for this period, from their walk and its
    /// [`for_you_lists::ArtistIndex`] (None when the walk failed, which keeps the artist mixes
    /// they had): their most played artists by [`kept_artist_mixes`], each drawn again by Octo's
    /// own radio over their library (`own_radio`: the artist every fifth song, among the artists
    /// like them), topped up when short by [`for_you_lists::top_up_artist_mix`] (the artist never
    /// past a third, never twice in a row) and, when that is still a handful, filled to
    /// [`for_you_lists::TOP_UP_FEWEST`] with the artist's own songs, none of them rated one star;
    /// or, when the smart radio links nothing in the library to the artist, from the artist's own
    /// songs and the songs of the artists like them.
    async fn build_artist_mixes(
        &self,
        username: &str,
        walk: Option<(&[Node], &for_you_lists::ArtistIndex)>,
        own_radio: Option<(GraphView, Arc<LibraryIndex>)>,
        settings: &GeneratedPlaylistSettings,
        before: Option<&UserMixes>,
        cancellation_token: &CancellationToken,
    ) -> anyhow::Result<IndexMap<String, ArtistMix>> {
        let previous = before
            .map(|before| before.artist_mixes.clone())
            .unwrap_or_default();
        let Some((library, index)) = walk else {
            return Ok(previous);
        };
        let count = usize::try_from(settings.effective_artist_count()).unwrap_or(1);
        let ranked = for_you_lists::top_artists(library, count + ARTIST_MIX_SLACK);
        let keys: Vec<String> = ranked.iter().map(|artist| artist_mix_key(&artist.key)).collect();
        let began: IndexMap<String, DateTime<Utc>> = previous
            .iter()
            .map(|(key, mix)| (key.clone(), mix.since))
            .collect();
        let now = Utc::now();
        let period = period_index(now, settings.effective_refresh_hours());
        let track_count = usize::try_from(settings.effective_track_count()).unwrap_or(0);
        let by_id: HashMap<&str, &Node> = library
            .iter()
            .filter_map(|song| str_of(song, "id").map(|id| (id, song)))
            .collect();
        let no_exclusions = HashSet::new();
        let explicit = self.explicit_filter_now(username);
        let mut mixes: IndexMap<String, ArtistMix> = IndexMap::new();
        for key in kept_artist_mixes(&keys, &began, count, now) {
            if cancellation_token.is_cancelled() {
                return Err(OperationCanceled.into());
            }
            let artist = key.strip_prefix(ARTIST_PREFIX).unwrap_or_default();
            let name = ranked
                .iter()
                .find(|ranked| ranked.key == artist)
                .map(|ranked| ranked.name.clone())
                .or_else(|| previous.get(&key).map(|mix| mix.name.clone()))
                .unwrap_or_default();
            if name.is_empty() {
                continue;
            }
            let picks: Vec<(Node, bool)> = own_radio
                .as_ref()
                .map(|(graph, radio_index)| {
                    let ask = LibraryAsk {
                        seed_song: None,
                        seed_title: "",
                        seed_recording_mbid: None,
                        seed_artist: &name,
                        count: track_count,
                        most_per_artist: usize::try_from(settings.effective_max_per_artist()).unwrap_or(1),
                        explicit,
                        exclude: &no_exclusions,
                        now,
                    };
                    radio_index.radio(
                        Some(graph),
                        &ask,
                        &mut DotnetRandom::new(seed(username, &key, period)),
                    )
                })
                .unwrap_or_default()
                .iter()
                .filter_map(|pick| {
                    by_id
                        .get(pick.id.as_str())
                        .filter(|song| !for_you_lists::one_starred(song))
                        .map(|song| ((*song).clone(), pick.why.is_graph_link()))
                })
                .collect();
            let linked = picks.iter().any(|(_, linked)| *linked);
            let drawn: Vec<Node> = picks.into_iter().map(|(song, _)| song).collect();
            let songs: Vec<Node> = if linked && drawn.len() >= track_count {
                drawn
            } else {
                let similar = self.similar_artists(&name).await;
                let (most, draw_seed) = (settings.effective_max_per_artist(), seed(username, &key, period));
                if linked {
                    let draws = for_you_lists::artist_mix_draws(
                        library,
                        index,
                        artist,
                        &similar,
                        track_count,
                        most,
                        draw_seed,
                    );
                    let topped = for_you_lists::top_up_artist_mix(drawn, &draws, artist, track_count, most);
                    for_you_lists::fill_short_artist_mix(topped, draws.own, artist)
                } else {
                    for_you_lists::artist_mix_in(
                        library,
                        index,
                        artist,
                        &similar,
                        track_count,
                        most,
                        draw_seed,
                    )
                }
            };
            // An artist whose songs have all left the library has no mix.
            if songs.is_empty() {
                continue;
            }
            mixes.insert(
                key.clone(),
                ArtistMix {
                    name,
                    since: began.get(&key).copied().unwrap_or(now),
                    songs: songs.iter().map(|song| song.to_json_string(false)).collect(),
                },
            );
        }
        Ok(mixes)
    }

    /// The artists Last.fm calls like `artist`, by name, else the ones Octo's smart radio links
    /// to it; none when neither knows. Asked for as many as the artist stations ask for, so the
    /// two share Last.fm's answer.
    async fn similar_artists(&self, artist: &str) -> Vec<String> {
        if let Some(last_fm) = self.last_fm.as_ref().filter(|last_fm| last_fm.has_api_key())
            && let Ok(similar) = last_fm.get_similar_artists(artist, ARTIST_RADIO_NEIGHBOURS).await
            && !similar.is_empty()
        {
            return similar.into_iter().map(|similar| similar.name).collect();
        }
        self.library_radio
            .as_ref()
            .map(|radio| {
                radio.similar_artist_names(artist, usize::try_from(ARTIST_RADIO_NEIGHBOURS).unwrap_or(0))
            })
            .unwrap_or_default()
    }

    /// The listener's library index for their artist mixes, with the graph it reads: their radio
    /// index while it is fresh, else one built from this walk (`library`, read with the library
    /// at `version`) when the walk read the whole library (kept for their radio if it fits
    /// without dropping another listener's), else the index they have. A library too big for
    /// this walk gets its radio's own walk started instead, for the next refresh. Waits up to
    /// [`MIX_SLOT_WAIT`] for another listener's build, and not past `cancellation_token`. None
    /// without Octo's own radio, while it is off, with no index, or when another graph was
    /// mounted meanwhile. The index's last use stays as it was: only radio keeps one from going
    /// idle.
    async fn own_radio_index(
        &self,
        username: &str,
        library: &[Node],
        auth: &IndexMap<String, String>,
        version: u64,
        cancellation_token: &CancellationToken,
    ) -> Option<(GraphView, Arc<LibraryIndex>)> {
        let radio = self.library_radio.as_ref()?;
        radio.graph()?;
        let now = Utc::now();
        let fresh = if radio.stale(username, now) {
            None
        } else {
            radio.index_unused(username, now)
        };
        let index = if let Some(index) = fresh {
            index
        } else if walk_finished(library) {
            let rows: Vec<IndexRow> = library.iter().filter_map(IndexRow::of_node).collect();
            radio
                .index_rows(username, rows, version, cancellation_token, MIX_SLOT_WAIT)
                .await
                .or_else(|| radio.index_unused(username, Utc::now()))?
        } else {
            radio.rebuild(username, &self.proxy, auth);
            radio.index_unused(username, now)?
        };
        let graph = radio.graph_of(&index)?;
        Some((graph, index))
    }

    /// An artist mix's songs as stored for this period.
    fn stored_artist_mix(&self, username: &str, key: &str) -> Vec<Node> {
        self.state
            .lock()
            .users
            .get(&user_key(username))
            .and_then(|state| state.artist_mixes.get(key))
            .map(|mix| {
                mix.songs
                    .iter()
                    .filter_map(|song| Node::parse(song).ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Made for you, from one walk of the listener's library as they see it (None when it
    /// failed). A list that could not be made this time (Navidrome or the catalog not answering)
    /// keeps what it had, so a bad day never empties it.
    async fn build_for_you(
        &self,
        username: &str,
        library: Option<Vec<Node>>,
        settings: &GeneratedPlaylistSettings,
        explicit_filter: ExplicitFilter,
        skip_covers_and_instrumentals: bool,
        before: Option<&UserMixes>,
        cancellation_token: &CancellationToken,
    ) -> anyhow::Result<(IndexMap<String, Vec<String>>, Vec<String>)> {
        let mut lists: IndexMap<String, Vec<String>> = IndexMap::new();
        let mut covers = before
            .map(|before| before.for_you_covers.clone())
            .unwrap_or_default();
        let keep_old = |lists: &mut IndexMap<String, Vec<String>>, kind: &str| {
            if let Some(old) = before.and_then(|before| before.for_you.get(kind)) {
                lists.insert(kind.to_string(), old.clone());
            }
        };

        let Some(library) = library else {
            for kind in for_you_lists::KINDS
                .iter()
                .filter(|kind| for_you_on(settings, kind))
            {
                keep_old(&mut lists, kind);
            }
            return Ok((lists, covers));
        };

        let now = Utc::now();
        let period = period_index(now, settings.effective_refresh_hours());
        let rediscover = for_you_lists::rediscover(
            &library,
            now,
            settings.effective_rediscover_months(),
            seed(
                username,
                &format!("{FOR_YOU_PREFIX}{}", for_you_lists::REDISCOVER_KIND),
                period,
            ),
        );
        if settings.rediscover {
            lists.insert(
                for_you_lists::REDISCOVER_KIND.to_string(),
                rediscover.iter().map(|song| song.to_json_string(false)).collect(),
            );
        }
        if settings.deep_cuts {
            let artists: Vec<String> = for_you_lists::top_artists(&library, for_you_lists::DEEP_CUT_ARTISTS)
                .into_iter()
                .map(|artist| artist.key)
                .collect();
            let excluded: std::collections::HashSet<String> = rediscover
                .iter()
                .filter_map(|song| str_of(song, "id").map(str::to_string))
                .collect();
            let deep_cuts = for_you_lists::deep_cuts(
                &library,
                &artists,
                &excluded,
                seed(
                    username,
                    &format!("{FOR_YOU_PREFIX}{}", for_you_lists::DEEP_CUTS_KIND),
                    period,
                ),
            );
            lists.insert(
                for_you_lists::DEEP_CUTS_KIND.to_string(),
                deep_cuts.iter().map(|song| song.to_json_string(false)).collect(),
            );
        }
        // Rediscover and Deep Cuts are ready in moments; New Releases waits on the catalog, a
        // minute or more the first time. Shown at once, a new listener's first lists never wait
        // on it.
        if settings.new_releases {
            self.publish_early(username, &lists);
            match &self.for_you {
                None => keep_old(&mut lists, for_you_lists::NEW_RELEASES_KIND),
                Some(services) => {
                    let built = services
                        .builder
                        .build(
                            &for_you_lists::top_artists(
                                &library,
                                settings.effective_new_release_artists() as usize,
                            ),
                            &library,
                            now.date_naive(),
                            settings.effective_new_release_weeks(),
                            cancellation_token,
                            explicit_filter,
                            skip_covers_and_instrumentals,
                        )
                        .await?;
                    if built.entries.is_empty() && !built.whole {
                        keep_old(&mut lists, for_you_lists::NEW_RELEASES_KIND);
                    } else {
                        lists.insert(
                            for_you_lists::NEW_RELEASES_KIND.to_string(),
                            built
                                .entries
                                .iter()
                                .map(|entry| stored_entry(entry, &services.responses))
                                .collect(),
                        );
                        covers = Vec::new();
                        for cover in built.entries.iter().filter_map(|entry| entry.cover_url.clone()) {
                            if !covers.contains(&cover) {
                                covers.push(cover);
                            }
                            if covers.len() == 4 {
                                break;
                            }
                        }
                    }
                }
            }
        }
        info!(
            "Made for you for {username}: {} from {} library songs",
            lists
                .iter()
                .map(|(kind, songs)| format!("{} {}", for_you_lists::name(kind), songs.len()))
                .collect::<Vec<_>>()
                .join(", "),
            library.len()
        );
        Ok((lists, covers))
    }

    /// Lists shown before the whole build is done, without touching the lists the build is still
    /// reading. A listener with none yet gets a state that is still due, so the build finishes it.
    fn publish_early(&self, username: &str, lists: &IndexMap<String, Vec<String>>) {
        if lists.is_empty() {
            return;
        }
        let mut state = self.state.lock();
        let user = user_key(username);
        match state.users.get_mut(&user) {
            Some(mixes) => {
                for (kind, songs) in lists {
                    mixes.for_you.insert(kind.clone(), songs.clone());
                }
            }
            None => {
                state.users.insert(
                    user,
                    UserMixes {
                        for_you: lists.clone(),
                        ..Default::default()
                    },
                );
            }
        }
    }

    /// Every song of the listener's library as they see it: [`walk_library`].
    async fn walk_library(
        &self,
        auth: &IndexMap<String, String>,
        cancellation_token: &CancellationToken,
    ) -> anyhow::Result<Option<Vec<Node>>> {
        walk_library(&self.proxy, auth, cancellation_token).await
    }

    /// A Made for you list as stored. Each outside song is made again from its seed, with the
    /// same id, so it plays even after a busy day has pushed it out of the outside songs Octo
    /// remembers; the seed itself is never sent out.
    fn stored_for_you(&self, username: &str, kind: &str) -> Vec<Node> {
        let stored: Option<Vec<String>> = self
            .state
            .lock()
            .users
            .get(&user_key(username))
            .and_then(|state| state.for_you.get(kind).cloned());
        let Some(stored) = stored else {
            return Vec::new();
        };
        let mut parsed: Vec<Node> = stored.iter().filter_map(|song| Node::parse(song).ok()).collect();
        for song in &mut parsed {
            let Some(fields) = song.as_object_mut() else {
                continue;
            };
            let Some(node) = fields.shift_remove(SEED_FIELD) else {
                continue;
            };
            if !node.is_object() {
                continue;
            }
            let Ok(seed) = serde_json::from_value::<CatalogSeed>(node.to_value()) else {
                continue;
            };
            if let Some(services) = &self.for_you {
                mint(services.builder.registry(), &seed);
            }
        }
        parsed
    }

    /// Genres by song count. Spellings that differ only in case are one genre, under the
    /// spelling with the most songs; years and the genre blocklist are never a mix of their own.
    async fn count_genres(&self, auth: &IndexMap<String, String>) -> Option<IndexMap<String, i32>> {
        let result = self
            .proxy
            .relay_safe("rest/getGenres", parameters(auth, &[]))
            .await?;
        if result.body.is_empty() {
            return None;
        }
        let root = Node::parse(&String::from_utf8_lossy(&result.body)).ok()?;
        let response = root.get("subsonic-response")?;
        if response.get("status").and_then(Node::as_str) != Some("ok") {
            return None;
        }
        let blocked = self.settings.current().genre.effective_blocklist();
        let rows = match response.get("genres").and_then(|genres| genres.get("genre")) {
            Some(Node::Array(rows)) => Some(rows.as_slice()),
            _ => None,
        };
        Some(parse_genres(rows, &blocked))
    }

    /// The songs of one mix: Made for you lists and artist mixes as stored; any other mix's draw
    /// kept for its period, else the shared draw made now ([`Self::draw`]), the same for every
    /// request in the period. A mix whose draw found no songs has none. A caller that gives up
    /// stops waiting; the draw runs on and is kept.
    pub async fn materialize(
        self: &Arc<Self>,
        username: &str,
        playlist: &GeneratedPlaylist,
        auth: &IndexMap<String, String>,
        cancellation_token: &CancellationToken,
    ) -> anyhow::Result<Vec<Node>> {
        if for_you_lists::is_for_you(&playlist.kind) {
            return Ok(self.shown(self.stored_for_you(username, &playlist.kind)));
        }
        if playlist.key.starts_with(ARTIST_PREFIX) {
            return Ok(self.shown(self.stored_artist_mix(username, &playlist.key)));
        }
        if let Some(kept) = self.kept_draw(username, playlist) {
            return Ok(self.shown(kept.songs.as_ref().clone()));
        }
        let draw = self.draw(username, playlist, auth);
        tokio::select! {
            drawn = draw => drawn
                .map(|songs| self.shown(songs.as_ref().clone()))
                .map_err(|error| anyhow::anyhow!("{error:#}")),
            () = cancellation_token.cancelled() => Err(OperationCanceled.into()),
        }
    }

    /// The draw of `playlist`'s mix for its period, one at a time however many ask for it
    /// (getPlaylist, the mix's cover, the refresh, a listing), each reading Navidrome under one of
    /// [`DRAWS_AT_ONCE`] permits every listener shares. Its deadline, [`REFRESH_DEADLINE`], runs
    /// from when it holds its permit: a draw waiting its turn behind others has used none of it
    /// (the shared flight's own token is not read). A draw that finds one kept meanwhile answers
    /// with it; one that finds no songs keeps nothing.
    fn draw(
        self: &Arc<Self>,
        username: &str,
        playlist: &GeneratedPlaylist,
        auth: &IndexMap<String, String>,
    ) -> impl Future<Output = Result<Arc<Vec<Node>>, Arc<anyhow::Error>>> + Send + 'static {
        let service = Arc::clone(self);
        let (name, mix, copy) = (username.to_string(), playlist.clone(), auth.clone());
        self.draws.run(
            format!("draw|{}", draw_key(username, playlist)),
            move |_flight| async move {
                let _permit = service.draw_permits.acquire().await?;
                let token = CancellationToken::new();
                let deadline = {
                    let token = token.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(REFRESH_DEADLINE).await;
                        token.cancel();
                    })
                };
                #[cfg(test)]
                let gate = service.draw_gate.get().cloned();
                #[cfg(test)]
                if let Some(gate) = &gate {
                    gate.arrive().await;
                }
                let drawn = service.draw_held(&name, &mix, &copy, &token).await;
                deadline.abort();
                #[cfg(test)]
                if let Some(gate) = &gate {
                    gate.leave();
                }
                drawn
            },
            REFRESH_DEADLINE,
        )
    }

    /// One shared draw, holding its permit: the draw kept meanwhile, else a new one, kept when it
    /// holds songs. A draw that errs or finds nothing is marked failed until the next refresh; one
    /// stopped by its deadline is not (it says nothing of the mix).
    async fn draw_held(
        &self,
        username: &str,
        playlist: &GeneratedPlaylist,
        auth: &IndexMap<String, String>,
        cancellation_token: &CancellationToken,
    ) -> anyhow::Result<Arc<Vec<Node>>> {
        if let Some(kept) = self.kept_draw(username, playlist) {
            return Ok(kept.songs);
        }
        let songs = match self.draw_now(username, playlist, auth, cancellation_token).await {
            Ok(songs) => songs,
            Err(error) => {
                if error.downcast_ref::<OperationCanceled>().is_none() {
                    self.mark_failed(username, playlist);
                }
                return Err(error);
            }
        };
        if songs.is_empty() {
            self.mark_failed(username, playlist);
            return Ok(Arc::new(songs));
        }
        Ok(self.keep_draw(username, playlist, songs))
    }

    /// Marks `playlist`'s mix as failed until its listener's next refresh.
    fn mark_failed(&self, username: &str, playlist: &GeneratedPlaylist) {
        self.draws_failed
            .lock()
            .insert(failed_key(&user_key(username), &playlist.id));
    }

    /// One draw of a mix for its period from Navidrome, with the listener's sign-in: its pool,
    /// then the seeded pick.
    async fn draw_now(
        &self,
        username: &str,
        playlist: &GeneratedPlaylist,
        auth: &IndexMap<String, String>,
        cancellation_token: &CancellationToken,
    ) -> anyhow::Result<Vec<Node>> {
        let settings = self.settings.current().generated_playlists.clone();
        let mut pool: Vec<Node> = Vec::new();
        if let Some(code) = playlist.key.strip_prefix(COUNTRY_PREFIX) {
            pool = self
                .country_pool(username, code, auth, cancellation_token)
                .await?;
        } else if playlist.kind == "decade" {
            let decade: i32 = playlist
                .key
                .get("decade:".len()..)
                .unwrap_or_default()
                .parse()
                .map_err(|_| {
                    anyhow::anyhow!("The input string '{}' was not in a correct format.", playlist.key)
                })?;
            let extra = [
                ("size", POOL_PAGE.to_string()),
                ("fromYear", decade.to_string()),
                ("toYear", (decade + 9).to_string()),
            ];
            pool.extend(
                self.fetch_songs(auth, "rest/getRandomSongs", "randomSongs", &extra)
                    .await
                    .unwrap_or_default(),
            );
        } else if let Some(year) = playlist.key.strip_prefix(YEAR_PREFIX) {
            let year: i32 = year.parse().map_err(|_| {
                anyhow::anyhow!("The input string '{}' was not in a correct format.", playlist.key)
            })?;
            let extra = [
                ("size", POOL_PAGE.to_string()),
                ("fromYear", year.to_string()),
                ("toYear", year.to_string()),
            ];
            pool.extend(
                self.fetch_songs(auth, "rest/getRandomSongs", "randomSongs", &extra)
                    .await
                    .unwrap_or_default(),
            );
        } else {
            for page in 0..MAX_GENRE_PAGES {
                if cancellation_token.is_cancelled() {
                    return Err(OperationCanceled.into());
                }
                let extra = [
                    ("genre", playlist.label.clone()),
                    ("count", POOL_PAGE.to_string()),
                    ("offset", (page * POOL_PAGE).to_string()),
                ];
                let Some(songs) = self
                    .fetch_songs(auth, "rest/getSongsByGenre", "songsByGenre", &extra)
                    .await
                else {
                    break;
                };
                let full = songs.len() as i32 >= POOL_PAGE;
                pool.extend(songs);
                if !full {
                    break;
                }
            }
        }

        let period = period_index(playlist.period_start_utc, settings.effective_refresh_hours());
        let drawn = select(
            &pool,
            settings.effective_track_count(),
            settings.effective_max_per_artist(),
            settings.effective_new_share(),
            settings.effective_new_days(),
            Utc::now(),
            seed(username, &playlist.key, period),
        );
        Ok(drawn)
    }

    /// The songs of one mix as kept for its period (or a newer one) if it has been drawn, else
    /// None. Never fetches.
    pub fn drawn(&self, username: &str, playlist: &GeneratedPlaylist) -> Option<Vec<Node>> {
        if for_you_lists::is_for_you(&playlist.kind) {
            return Some(self.shown(self.stored_for_you(username, &playlist.kind)));
        }
        if playlist.key.starts_with(ARTIST_PREFIX) {
            return Some(self.shown(self.stored_artist_mix(username, &playlist.key)));
        }
        self.kept_draw(username, playlist)
            .map(|drawn| self.shown(drawn.songs.as_ref().clone()))
    }

    fn shown(&self, rows: Vec<Node>) -> Vec<Node> {
        if self.settings.current().subsonic.outside_music.shows_outside() {
            return rows;
        }
        rows.into_iter()
            .filter(|row| !matches!(row.get("isExternal"), Some(Node::Bool(true))))
            .collect()
    }

    /// The draw kept for `playlist`'s mix, when it is of the playlist's period or a newer one.
    fn kept_draw(&self, username: &str, playlist: &GeneratedPlaylist) -> Option<Drawn> {
        self.draws_kept
            .lock()
            .get(&user_key(username))?
            .get(&playlist.id)
            .filter(|drawn| drawn.period_start >= playlist.period_start_utc)
            .cloned()
    }

    /// Keeps a draw of `playlist`'s mix for its period, unless one of that period or a newer one
    /// is kept already (the first draw kept for a period stands), and tells the late-draw hook.
    /// Outside a batch ([`Drawing`]) it writes `mix-draws.json` and tells the saved hook; a batch
    /// does both once, when it ends. Answers the draw that stands.
    fn keep_draw(&self, username: &str, playlist: &GeneratedPlaylist, songs: Vec<Node>) -> Arc<Vec<Node>> {
        let songs = Arc::new(songs);
        let user = user_key(username);
        let batched = {
            let mut kept = self.draws_kept.lock();
            let mixes = kept.entry(user.clone()).or_default();
            if let Some(standing) = mixes
                .get(&playlist.id)
                .filter(|drawn| drawn.period_start >= playlist.period_start_utc)
            {
                return Arc::clone(&standing.songs);
            }
            mixes.insert(
                playlist.id.clone(),
                Drawn {
                    period_start: playlist.period_start_utc,
                    period_end: playlist.period_end_utc,
                    songs: Arc::clone(&songs),
                },
            );
            // Read under the kept draws' lock, so a batch that ends now either takes this draw
            // in its write or leaves the write to this one.
            self.drawing.lock().contains_key(&user)
        };
        if let Some(hook) = self.late_draw.get() {
            hook(username, &playlist.id);
        }
        if !batched {
            self.save_draws();
        }
        songs
    }

    /// Draws, for the period now, each of the listener's mixes with no draw of it kept, and
    /// forgets the draws of mixes they no longer have. The pools were just rebuilt, so the
    /// listener's failed marks go first and every mix is drawn again; the country mixes are drawn
    /// from `walked`, the refresh's own walk of the library, when it made one. Each draw is a
    /// shared one ([`Self::draw`]); a draw that fails keeps nothing, and the mix keeps the draw it
    /// had.
    async fn draw_mixes(
        self: &Arc<Self>,
        username: &str,
        auth: &IndexMap<String, String>,
        walked: Option<Arc<Vec<Node>>>,
    ) {
        let settings = self.settings.current().generated_playlists.clone();
        let mixes = self.candidates(username, &settings, Utc::now());
        let ids: Vec<String> = mixes.iter().map(|mix| mix.id.clone()).collect();
        let user = user_key(username);
        // Written once, when this ends.
        let _drawing = Drawing::start(self, username);
        let prefix = failed_key(&user, "");
        self.draws_failed.lock().retain(|key| !key.starts_with(&prefix));
        self.forget_draws_except(username, &ids);
        if let Some(walked) = walked {
            self.walked.lock().insert(user.clone(), walked);
        }
        let draws: Vec<_> = mixes
            .iter()
            .filter(|mix| is_drawn(mix) && self.kept_draw(username, mix).is_none())
            .map(|mix| self.draw(username, mix, auth))
            .collect();
        for drawn in futures::future::join_all(draws).await {
            if let Err(error) = drawn {
                debug!("A mix draw for {username} failed: {error:#}");
            }
        }
        self.walked.lock().remove(&user);
    }

    /// Starts the draws of the listener's mixes that have never had one kept (a mix the country
    /// pass added since the last refresh, or every mix when the draws file was set aside), one
    /// shared draw per mix, except a mix whose draw failed since that refresh: the next refresh
    /// retries it. They run as one batch on one task, which writes the file once; the answer is
    /// that task, for a listing that waits for it. None when there is nothing to draw.
    fn draw_new_mixes(
        self: &Arc<Self>,
        username: &str,
        auth: &IndexMap<String, String>,
        settings: &GeneratedPlaylistSettings,
        now: DateTime<Utc>,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let user = user_key(username);
        let kept: HashSet<String> = self
            .draws_kept
            .lock()
            .get(&user)
            .map(|mixes| mixes.keys().cloned().collect())
            .unwrap_or_default();
        let failed = self.draws_failed.lock().clone();
        let new: Vec<GeneratedPlaylist> = self
            .candidates(username, settings, now)
            .into_iter()
            .filter(|mix| is_drawn(mix) && !kept.contains(&mix.id))
            .filter(|mix| !failed.contains(&failed_key(&user, &mix.id)))
            .collect();
        if new.is_empty() {
            return None;
        }
        let draws: Vec<_> = new.iter().map(|mix| self.draw(username, mix, auth)).collect();
        let service = Arc::clone(self);
        let name = username.to_string();
        Some(tokio::spawn(async move {
            let _drawing = Drawing::start(&service, &name);
            for drawn in futures::future::join_all(draws).await {
                if let Err(error) = drawn {
                    debug!("A mix draw for {name} failed: {error:#}");
                }
            }
        }))
    }

    /// Whether any draw of the listener's is kept.
    fn has_kept_draws(&self, username: &str) -> bool {
        self.draws_kept
            .lock()
            .get(&user_key(username))
            .is_some_and(|mixes| !mixes.is_empty())
    }

    /// Forgets the listener's kept draws of mixes not among `ids` (inside a refresh's drawing,
    /// which writes the file when it ends).
    fn forget_draws_except(&self, username: &str, ids: &[String]) {
        let user = user_key(username);
        if let Some(mixes) = self.draws_kept.lock().get_mut(&user) {
            mixes.retain(|id, _| ids.contains(id));
        }
    }

    /// Tells `hook` of each draw kept. Once only.
    pub fn on_late_draw(&self, hook: LateDraw) {
        let _ = self.late_draw.set(hook);
    }

    /// Tells `hook` each time the kept draws were written (once per batch, or once for a draw
    /// kept outside one). Once only.
    pub fn on_draws_saved(&self, hook: DrawsSaved) {
        let _ = self.draws_saved.set(hook);
    }

    #[cfg(test)]
    pub(crate) fn has_late_draw(&self) -> bool {
        self.late_draw.get().is_some()
    }

    #[cfg(test)]
    pub(crate) fn has_draws_saved(&self) -> bool {
        self.draws_saved.get().is_some()
    }

    /// In tests: every draw from now on waits at the gate this returns (closed until
    /// [`DrawGate::open`]) once it holds its permit, before it reads Navidrome.
    #[cfg(test)]
    pub(crate) fn hold_draws(&self) -> Arc<DrawGate> {
        self.draw_gate.get_or_init(|| Arc::new(DrawGate::new())).clone()
    }

    /// In tests: forgets the listener's kept draw of the mix `id`, as a draws file without it.
    #[cfg(test)]
    pub(crate) fn forget_draw(&self, username: &str, id: &str) {
        if let Some(mixes) = self.draws_kept.lock().get_mut(&user_key(username)) {
            mixes.shift_remove(id);
        }
    }

    /// In tests: moves every kept draw of the listener `periods` periods back, as if they were
    /// drawn that long ago.
    #[cfg(test)]
    pub(crate) fn age_draws(&self, username: &str, periods: i32) {
        let hours = self
            .settings
            .current()
            .generated_playlists
            .effective_refresh_hours();
        let back = TimeDelta::hours(i64::from(hours) * i64::from(periods));
        if let Some(mixes) = self.draws_kept.lock().get_mut(&user_key(username)) {
            for drawn in mixes.values_mut() {
                drawn.period_start -= back;
                drawn.period_end -= back;
            }
        }
    }

    /// Reads `mix-draws.json`, leaving out a draw with no songs (a mix is listed only with
    /// them); a file that cannot be read is set aside as `.corrupt-<ticks>`, and the mixes are
    /// drawn again at the next listing.
    fn load_draws(&self) {
        let Some(path) = self.draws_path.as_ref().filter(|path| path.is_file()) else {
            return;
        };
        let read = state_file::read_all_text(path)
            .map_err(|error| error.to_string())
            .and_then(|text| serde_json::from_str::<DrawsDocument>(&text).map_err(|error| error.to_string()));
        match read {
            Ok(document) => {
                let mut kept = self.draws_kept.lock();
                for (user, mixes) in document.users {
                    let mixes: IndexMap<String, Drawn> = mixes
                        .into_iter()
                        .filter_map(|(id, saved)| {
                            let songs: Vec<Node> = saved
                                .songs
                                .iter()
                                .filter_map(|song| Node::parse(song).ok())
                                .collect();
                            if songs.is_empty() {
                                return None;
                            }
                            Some((
                                id,
                                Drawn {
                                    period_start: saved.period_start_utc,
                                    period_end: saved.period_end_utc,
                                    songs: Arc::new(songs),
                                },
                            ))
                        })
                        .collect();
                    if !mixes.is_empty() {
                        kept.insert(user, mixes);
                    }
                }
            }
            Err(message) => {
                warn!("Mix draws could not be read ({message}); the mixes will be drawn again");
                let mut corrupt = path.as_os_str().to_owned();
                corrupt.push(format!(".corrupt-{}", dotnet_ticks(Utc::now())));
                // Best effort.
                let _ = std::fs::rename(path, PathBuf::from(corrupt));
            }
        }
    }

    /// Writes `mix-draws.json` from a snapshot of the kept draws (the lock is held only to copy
    /// their `Arc`s), one write at a time, then tells the saved hook.
    fn save_draws(&self) {
        if let Some(path) = &self.draws_path {
            let _file = self.draws_file.lock();
            let kept = self.draws_kept.lock().clone();
            let document = DrawsDocument {
                users: kept
                    .iter()
                    .map(|(user, mixes)| {
                        let mixes = mixes
                            .iter()
                            .map(|(id, drawn)| {
                                (
                                    id.clone(),
                                    SavedDraw {
                                        period_start_utc: drawn.period_start,
                                        period_end_utc: drawn.period_end,
                                        songs: drawn
                                            .songs
                                            .iter()
                                            .map(|song| song.to_json_string(false))
                                            .collect(),
                                    },
                                )
                            })
                            .collect();
                        (user.clone(), mixes)
                    })
                    .collect(),
            };
            let written = serde_json::to_string(&document)
                .map_err(std::io::Error::other)
                .and_then(|json| state_file::save_atomic(path, &json));
            if let Err(error) = written {
                warn!("Mix draws could not be written: {error}");
            }
        }
        if let Some(hook) = self.draws_saved.get() {
            hook();
        }
    }

    /// Keep MIX_NEW_SHARE percent of Discovery Radio for library songs new to the listener.
    /// Discovery is otherwise all outside the library, so what someone added and never played was
    /// the one thing it could not surface. The station's songs come back as they were when there
    /// is nothing to put in.
    pub async fn blend_into_discovery(
        &self,
        username: &str,
        station: &LastFmRadioStation,
        songs: Vec<Song>,
        auth: &IndexMap<String, String>,
    ) -> Vec<Song> {
        let settings = self.settings.current().generated_playlists.clone();
        let share = settings.effective_new_share();
        if share == 0 || station.kind != LastFmRadioStationKind::Discovery || songs.is_empty() {
            return songs;
        }
        let wanted = (songs.len() as f64 * f64::from(share) / 100.0).round() as i32;
        if wanted == 0 {
            return songs;
        }

        // Only the candidates are cached, and applied to the station as it is now: a track that
        // became a library song since must not be put back as it was.
        let cache_key = format!(
            "blend|{}|{}|{}",
            user_key(username),
            station.id,
            dotnet_ticks(station.changed_utc)
        );
        let candidates = match self.drawn.get(&cache_key) {
            Some(candidates) => candidates,
            None => {
                let extra = [("size", BLEND_CANDIDATES.to_string())];
                let Some(fetched) = self
                    .fetch_songs(auth, "rest/getRandomSongs", "randomSongs", &extra)
                    .await
                else {
                    return songs;
                };
                let fetched = Arc::new(fetched);
                let now = Utc::now();
                let expires = if station.valid_until_utc > now {
                    station.valid_until_utc
                } else {
                    now + TimeDelta::hours(1)
                };
                self.drawn.set(cache_key, Arc::clone(&fetched), 1, until(expires));
                fetched
            }
        };
        // The candidates were read up to a station's life ago: the listener's hearts and ratings
        // are put on Navidrome's own rows as they are now, as a mix's are, before the blend makes
        // songs of them.
        let mut candidates: Vec<Node> = candidates.as_ref().clone();
        if let Some(marks) = self.marks(username, auth).await {
            self.overlay(username, &mut candidates, &marks);
        }
        match blend(
            &songs,
            &candidates,
            wanted,
            settings.effective_new_days(),
            Utc::now(),
        ) {
            Some(blended) => blended,
            None => songs,
        }
    }

    /// The listener's hearted songs with their marks, read from Navidrome once and kept a
    /// minute. None when Navidrome did not answer, so nothing is changed on its say-so.
    pub async fn marks(&self, username: &str, auth: &IndexMap<String, String>) -> Option<Arc<MarksById>> {
        if dotnet::is_blank(username) {
            return None;
        }
        let key = marks_key(username);
        if let Some(cached) = self.marks.get(&key) {
            return Some(cached);
        }
        Some(self.read_starred(username, auth).await?.0)
    }

    /// One getStarred2 read: the marks by id and the songs, both kept a minute.
    async fn read_starred(
        &self,
        username: &str,
        auth: &IndexMap<String, String>,
    ) -> Option<(Arc<MarksById>, Arc<Vec<Node>>)> {
        // Kept by username, so a caller without one would share what it read with every other.
        if dotnet::is_blank(username) {
            return None;
        }
        let songs = self
            .fetch_songs(auth, "rest/getStarred2", "starred2", &[])
            .await?;
        let marks: MarksById = songs
            .iter()
            .filter_map(|song| {
                let id = song.get("id").and_then(Node::as_str)?;
                Some((
                    id.to_string(),
                    Marks {
                        starred: song.get("starred").and_then(Node::as_str).map(str::to_string),
                        rating: song.get("userRating").and_then(node_i64),
                    },
                ))
            })
            .collect();
        let marks = Arc::new(marks);
        let songs = Arc::new(songs);
        self.marks
            .set(marks_key(username), Arc::clone(&marks), 1, MARKS_FOR);
        self.starred_songs
            .set(marks_key(username), Arc::clone(&songs), 1, MARKS_FOR);
        Some((marks, songs))
    }

    /// Liked Songs' id for this listener.
    pub fn liked_id(&self, username: &str) -> String {
        playlist_id(username, for_you_lists::LIKED_KIND)
    }

    /// Liked Songs for this listener: its row and its songs (newest heart first, then by id, at
    /// most the setting's number) from one read of their hearted songs, so its count and its
    /// length agree; when Navidrome does not answer, the last read that did. None for a caller
    /// without a username, or when no read has succeeded yet.
    pub async fn liked(&self, username: &str, auth: &IndexMap<String, String>) -> Option<Liked> {
        if dotnet::is_blank(username) {
            return None;
        }
        let settings = self.settings.current().generated_playlists.clone();
        let user = user_key(username);
        let max_liked = settings.effective_liked_songs_max() as usize;
        let read = match self.starred_songs.get(&marks_key(username)) {
            Some(songs) => Some(songs),
            None => self.read_starred(username, auth).await.map(|(_, songs)| songs),
        };
        let songs = match read {
            Some(songs) => {
                let mut songs: Vec<Node> = songs.as_ref().clone();
                let text =
                    |song: &Node, key: &str| song.get(key).and_then(Node::as_str).unwrap_or("").to_string();
                songs.sort_by(|a, b| {
                    text(b, "starred")
                        .cmp(&text(a, "starred"))
                        .then_with(|| text(a, "id").cmp(&text(b, "id")))
                });
                songs.truncate(max_liked);
                let cached = Arc::new(songs.clone());
                let mut last = self.last_liked.lock();
                last.shift_remove(&user);
                last.insert(user, cached);
                while last.len() > MAX_LAST_LIKED_USERS {
                    last.shift_remove_index(0);
                }
                songs
            }
            None => {
                let cached = self.last_liked.lock().get(&user).cloned()?;
                let mut songs: Vec<Node> = cached.as_ref().clone();
                songs.truncate(max_liked);
                songs
            }
        };
        // The list changed when its newest heart was given; now only when no heart says when.
        let newest = songs
            .iter()
            .filter_map(|song| song.get("starred").and_then(Node::as_str))
            .filter_map(|starred| DateTime::parse_from_rfc3339(starred).ok())
            .map(|starred| starred.with_timezone(&Utc))
            .max()
            .unwrap_or_else(Utc::now);
        let row = GeneratedPlaylist {
            id: self.liked_id(username),
            key: for_you_lists::LIKED_KIND.to_string(),
            kind: for_you_lists::LIKED_KIND.to_string(),
            label: settings.effective_liked_songs_name(),
            name: settings.effective_liked_songs_name(),
            owner: username.trim().to_string(),
            pool_size: i32::try_from(songs.len()).unwrap_or(i32::MAX),
            period_start_utc: newest,
            period_end_utc: newest,
        };
        Some(Liked { row, songs })
    }

    /// The listener hearted or unhearted something: their hearts are read again next time.
    pub fn forget_marks(&self, username: &str) {
        self.marks.forget(&marks_key(username));
        self.starred_songs.forget(&marks_key(username));
        self.liked_songs.forget(username);
    }

    /// What the listener likes, for telling which songs found online they already like: what is
    /// kept, and the read that brings it up to date when one is needed. Call it only for a
    /// caller who is signed in, or with a sign-in the read itself puts to the proof.
    pub fn likes(
        self: &Arc<Self>,
        username: &str,
        auth: &IndexMap<String, String>,
    ) -> (Option<Arc<LikedIndex>>, Option<Reading>) {
        if dotnet::is_blank(username) {
            return (None, None);
        }
        self.liked_songs.look(username, || {
            let (service, username, auth) = (Arc::clone(self), username.to_string(), auth.clone());
            Box::pin(async move {
                match service.starred_songs.get(&marks_key(&username)) {
                    Some(songs) => Some(songs),
                    None => Some(service.read_starred(&username, &auth).await?.1),
                }
            })
        })
    }

    /// Drops all cached and persisted playlist state for a removed person without affecting anyone else.
    pub fn forget_person(&self, username: &str) {
        if dotnet::is_blank(username) {
            return;
        }
        let user = user_key(username);
        let marks = marks_key(username);
        self.marks.forget(&marks);
        self.starred_songs.forget(&marks);
        self.liked_songs.forget(username);
        self.last_liked.lock().shift_remove(&user);
        self.rated.lock().remove(&user);
        self.listener_songs.lock().remove(&user);
        let prefix = format!("{user}|");
        self.draws_failed.lock().retain(|key| !key.starts_with(&prefix));
        {
            let mut state = self.state.lock();
            let removed = state.users.shift_remove(&user).is_some();
            state.last_attempt.remove(&user);
            if removed {
                self.save_locked(&state);
            }
        }
        let drew = self.draws_kept.lock().shift_remove(&user).is_some();
        if drew {
            self.save_draws();
        }
    }

    /// The listener rated a song through Octo, and Navidrome took it.
    pub fn rated(&self, username: &str, id: &str, rating: i64) {
        if dotnet::is_blank(username) || id.is_empty() {
            return;
        }
        let user = user_key(username);
        {
            let mut rated = self.rated.lock();
            let mine = rated.entry(user).or_default();
            mine.shift_remove(id);
            mine.insert(id.to_string(), (rating, Instant::now()));
            while mine.len() > RATED_KEPT {
                mine.shift_remove_index(0);
            }
        }
        let key = marks_key(username);
        if let Some(cached) = self.marks.get(&key)
            && let Some(marks) = cached.get(id)
        {
            let mut patched = cached.as_ref().clone();
            patched.insert(
                id.to_string(),
                Marks {
                    rating: Some(rating),
                    ..marks.clone()
                },
            );
            self.marks.set(key, Arc::new(patched), 1, MARKS_FOR);
        }
    }

    /// Puts the listener's hearts and ratings as they are now onto library songs drawn
    /// earlier. Outside songs keep their own marks, which Navidrome does not hold. A hearted
    /// song's rating is the one Navidrome read; a rating set through Octo counts for the rest,
    /// for a minute.
    pub fn overlay(&self, username: &str, songs: &mut [Node], marks: &MarksById) {
        let rated: HashMap<String, i64> = self
            .rated
            .lock()
            .get(&user_key(username))
            .map(|mine| {
                mine.iter()
                    .filter(|(_, (_, at))| at.elapsed() < MARKS_FOR)
                    .map(|(id, (rating, _))| (id.clone(), *rating))
                    .collect()
            })
            .unwrap_or_default();
        for song in songs {
            let Some(fields) = song.as_object_mut() else {
                continue;
            };
            if matches!(fields.get("isExternal"), Some(Node::Bool(true))) {
                continue;
            }
            let Some(id) = fields.get("id").and_then(Node::as_str).map(str::to_string) else {
                continue;
            };
            let mark = marks.get(&id);
            match mark.and_then(|m| m.starred.as_deref()) {
                Some(starred) => {
                    fields.insert("starred".into(), Node::String(starred.to_string()));
                }
                None => {
                    fields.shift_remove("starred");
                }
            }
            // Navidrome leaves a hearted song's rating of 0 out, so a heart read without one is 0.
            let rating = match mark {
                Some(mark) => Some(mark.rating.unwrap_or(0)),
                None => rated.get(&id).copied(),
            };
            match rating {
                Some(0) => {
                    fields.shift_remove("userRating");
                }
                Some(rating) => {
                    fields.insert("userRating".into(), Node::Number(rating.to_string()));
                }
                // Navidrome leaves a rating of 0 out, so no rating here is not known to be 0.
                None => {}
            }
        }
    }

    /// The songs of one Subsonic call: [`fetch_songs`].
    async fn fetch_songs(
        &self,
        auth: &IndexMap<String, String>,
        endpoint: &str,
        container: &str,
        extra: &[(&str, String)],
    ) -> Option<Vec<Node>> {
        fetch_songs(&self.proxy, auth, endpoint, container, extra).await
    }

    fn load(&self) {
        let Some(path) = self.state_path.as_ref().filter(|path| path.is_file()) else {
            return;
        };
        let read = state_file::read_all_text(path)
            .map_err(|error| error.to_string())
            .and_then(|text| serde_json::from_str::<StateDocument>(&text).map_err(|error| error.to_string()));
        match read {
            Ok(document) => {
                let Some(users) = document.users else { return };
                let mut state = self.state.lock();
                for (user, mixes) in users {
                    state.users.insert(user, mixes);
                }
            }
            Err(message) => {
                // Only counts: the next list rebuilds them, so a bad file is set aside, not fatal.
                warn!("Mix state could not be read ({message}); it will be rebuilt");
                let mut corrupt = path.as_os_str().to_owned();
                corrupt.push(format!(".corrupt-{}", dotnet_ticks(Utc::now())));
                // Best effort.
                let _ = std::fs::rename(path, PathBuf::from(corrupt));
            }
        }
    }

    fn save_locked(&self, state: &Mixes) {
        let Some(path) = &self.state_path else { return };
        let document = StateDocument {
            users: Some(state.users.clone()),
        };
        if let Err(error) = state_file::save_atomic(path, &octo_core::json::to_string(&document)) {
            warn!("Mix state could not be written: {error}");
        }
    }
}

/// One entry of New Releases as stored: a library song as Navidrome sent it, or an outside song
/// with what it is made from.
fn stored_entry(entry: &Entry, responses: &SubsonicResponseBuilder) -> String {
    if let Some(library) = &entry.library {
        return library.to_json_string(false);
    }
    let Some(outside) = &entry.outside else {
        return Node::object().to_json_string(false);
    };
    let mut song = Node::from_value(&serde_json::Value::Object(
        responses.convert_song_to_json_stored(outside),
    ));
    if let (Some(seed), Some(fields)) = (&entry.seed, song.as_object_mut())
        && let Ok(value) = serde_json::to_value(seed)
    {
        fields.insert(SEED_FIELD.to_string(), Node::from_value(&value));
    }
    song.to_json_string(false)
}

/// Every song of the listener's library as they see it, 500 at a time, up to
/// [`MAX_WALK_PAGES`] pages; None when Navidrome did not answer, even part way: lists made
/// from part of a library would show songs the listener owns as outside ones and miss their
/// plays, so the lists they have stay instead.
pub(crate) async fn walk_library(
    proxy: &SubsonicProxyService,
    auth: &IndexMap<String, String>,
    cancellation_token: &CancellationToken,
) -> anyhow::Result<Option<Vec<Node>>> {
    let mut all: Vec<Node> = Vec::new();
    for page in 0..MAX_WALK_PAGES {
        if cancellation_token.is_cancelled() {
            return Err(OperationCanceled.into());
        }
        let extra = [
            // Navidrome's whole library: an empty phrase, as the duplicate scan walks it.
            ("query", "\"\"".to_string()),
            ("songCount", POOL_PAGE.to_string()),
            ("songOffset", (page * POOL_PAGE).to_string()),
            ("albumCount", "0".to_string()),
            ("artistCount", "0".to_string()),
        ];
        let Some(songs) = fetch_songs(proxy, auth, "rest/search3", "searchResult3", &extra).await else {
            return Ok(None);
        };
        let full = songs.len() as i32 >= POOL_PAGE;
        all.extend(songs);
        if !full {
            return Ok(Some(all));
        }
    }
    info!(
        "Made for you read the first {} songs of a bigger library",
        all.len()
    );
    Ok(Some(all))
}

/// Whether [`walk_library`] read the whole library: it stops short of its last page only when
/// the library ran out.
pub(crate) fn walk_finished(songs: &[Node]) -> bool {
    (songs.len() as i64) < i64::from(MAX_WALK_PAGES) * i64::from(POOL_PAGE)
}

/// The songs of one Subsonic call, or None when it did not answer: an empty list is a real
/// answer and None is not, and only the first may replace what is known.
pub(crate) async fn fetch_songs(
    proxy: &SubsonicProxyService,
    auth: &IndexMap<String, String>,
    endpoint: &str,
    container: &str,
    extra: &[(&str, String)],
) -> Option<Vec<Node>> {
    let extra: Vec<(&str, &str)> = extra.iter().map(|(key, value)| (*key, value.as_str())).collect();
    let Some(result) = proxy.relay_safe(endpoint, parameters(auth, &extra)).await else {
        debug!("Mix lookup {endpoint} failed: no answer");
        return None;
    };
    if result.body.is_empty() {
        return None;
    }
    let root = match Node::parse(&String::from_utf8_lossy(&result.body)) {
        Ok(root) => root,
        Err(error) => {
            debug!("Mix lookup {endpoint} failed: {error}");
            return None;
        }
    };
    let response = root.get("subsonic-response")?;
    if response.get("status").and_then(Node::as_str) != Some("ok") {
        return None;
    }
    Some(
        match response.get(container).and_then(|songs| songs.get("song")) {
            Some(Node::Array(songs)) => songs.iter().filter(|song| song.is_object()).cloned().collect(),
            _ => Vec::new(),
        },
    )
}

fn marks_key(username: &str) -> String {
    format!("marks|{}", user_key(username))
}

/// A whole number, as a JSON number or a string of one.
fn node_i64(node: &Node) -> Option<i64> {
    match node {
        Node::Number(text) | Node::String(text) => text.parse().ok(),
        _ => None,
    }
}

/// A mix whose songs are drawn for each period: not a Made for you list and not an artist mix,
/// which are stored with their songs.
fn is_drawn(playlist: &GeneratedPlaylist) -> bool {
    !for_you_lists::is_for_you(&playlist.kind) && !playlist.key.starts_with(ARTIST_PREFIX)
}

/// A failed mark's key: the listener's user key and the mix id.
fn failed_key(user: &str, id: &str) -> String {
    format!("{user}|{id}")
}

fn draw_key(username: &str, playlist: &GeneratedPlaylist) -> String {
    format!(
        "{}|{}|{}",
        user_key(username),
        playlist.id,
        dotnet_ticks(playlist.period_start_utc)
    )
}

/// An absolute expiry as the time left until it.
fn until(expires: DateTime<Utc>) -> Duration {
    (expires - Utc::now()).to_std().unwrap_or(Duration::ZERO)
}

/// The caller's own parameters, whatever auth they carry (a token, a password or an API key), as
/// the sync catalog does, minus anything that named the playlist being read. In insertion order
/// with a removed key's slot reused by the next key added, which is the order the query is
/// written in.
pub(crate) fn parameters(auth: &IndexMap<String, String>, extra: &[(&str, &str)]) -> Vec<(String, String)> {
    let mut parameters: DotnetDictionary<String> = DotnetDictionary::new();
    for (key, value) in auth {
        parameters.set(key.clone(), value.clone());
    }
    parameters.remove("id");
    parameters.remove("playlistId");
    for (key, value) in extra {
        parameters.set((*key).to_string(), (*value).to_string());
    }
    parameters.set("f".to_string(), "json".to_string());
    parameters
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

#[cfg(test)]
#[path = "generated_playlist_service_tests.rs"]
mod tests;
