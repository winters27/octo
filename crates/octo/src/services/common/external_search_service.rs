//! The external search: outside songs and albums for a query.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use octo_core::common::dotnet::{self, ordinal_ignore_case_key};
use octo_core::common::{SongIdentity, SupersedableBuildCoordinator, skipped_takes};
use octo_core::fingerprint::name_check::fold_every_form;
use octo_core::last_fm::SimilarTrack;
use octo_core::last_fm::last_fm_search_cleanup::LastFmSearchCleanup;
use octo_core::last_fm::last_fm_search_ranking::LastFmSearchRanking;
use octo_core::models::domain::{Album, Artist, Song};
use octo_core::settings::{SettingsStore, SubsonicSettings};
use octo_core::soulseek::catalog_length::CatalogSource;
use octo_core::soulseek::{RoutingKind, SoulseekRouting};
use parking_lot::Mutex;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info};

use crate::services::discovery_sources::{
    BANDCAMP_LABEL, DiscoveryAlbumRow, DiscoveryArtistRow, DiscoveryRow, DiscoverySourcesClient,
    SOUNDCLOUD_LABEL, YOUTUBE_MUSIC_LABEL, same_discovery_track,
};
use crate::services::i_music_metadata_service::{CatalogHit, IMusicMetadataService};
use crate::services::last_fm::LastFmService;
use crate::services::soulseek::ExternalIdRegistry;
use crate::services::soulseek::soulseek_metadata_service::{
    SoulseekMetadataService, discovery_placeholder_album_id, register_discovery_album,
    register_discovery_artist, register_discovery_row,
};
use crate::services::you_tube::you_tube_music_client::{YouTubeMusicClient, YtmRow, song_and_routing};

/// Rows built per query, regardless of how many the caller wants.
///
/// It has to be a constant rather than the caller's target, or single-flight is
/// unsound: a client asking for 8 rows could win the race and hand 8 rows to a caller
/// that asked for 150. 60 is the number because that is where enrichment stops
/// (BackgroundEnrichLimit), so rows past it would ship as bare placeholders carrying a
/// fallback duration, and because the Navidrome-native search path already caps here.
pub const BUILD_SIZE: i32 = 60;

// track.search returns at most 50 rows, so padding whenever the list was short of
// BuildSize made the second, sequential Last.fm call on every search.
const THIN_SEARCH_THRESHOLD: usize = 20;

/// Deadline for one build. Last.fm has no configured HTTP timeout of its own, so
/// without this a single hung call would pin the query for every joined caller.
const BUILD_TIMEOUT: Duration = Duration::from_secs(10);

/// The longest album ownership waits for a song build's row lookups before reading its own.
const ROWS_WAIT: Duration = Duration::from_secs(10);

/// Deadline for one album build. Deezer's own client timeout already bounds
/// the call inside it; this is the ceiling on the whole build.
const ALBUM_BUILD_TIMEOUT: Duration = Duration::from_secs(10);

/// Builds the external (discovery) half of a search, once per query.
///
/// Every caller for the same query joins one execution and receives the same list. That
/// is not an optimization, it is what keeps the search3 fix from re-creating issue #8.
/// Clients routinely fire several search calls for one typed query, and registry ids are
/// deterministic, so those calls resolve to the *same* SoulseekRouting objects and would
/// each run the enrichment pipeline over them concurrently: three writers to a shared
/// int? duration, and three times the Deezer fan-out against a budget that is already the
/// tightest thing in the system.
///
/// The returned list is FROZEN (an `Arc` nobody can write through). Callers slice it and
/// serialize it, concurrently, without copying. Both Subsonic serializers and the native one
/// only read, and the star/download paths rebuild a Song from the registry rather than from a
/// search result. Any future "top up the enrichment because this caller wanted more rows"
/// belongs inside the build, not after it.
pub struct ExternalSearchService {
    // Amperfy (and most Subsonic clients' type-ahead) fires one search3 call per
    // keystroke, uncancelled. Plain SingleFlight only collapses two callers asking for
    // the SAME query; it does nothing for the sequence "cage", "cage t", "cage the",
    // where each keystroke is a distinct key racing the same rate-limited lane as the
    // query the user actually meant. SupersedableBuildCoordinator adds prefix-based
    // cancellation on top of that collapsing.
    song_builds: SupersedableBuildCoordinator<(Arc<Vec<Song>>, SongSource)>,
    /// The albums of a build, and whether Apple's catalog gave them while Deezer was quiet (such
    /// albums answer that search only and are never kept).
    album_builds: SupersedableBuildCoordinator<(Arc<Vec<Album>>, bool)>,
    metadata: Arc<dyn IMusicMetadataService>,
    last_fm: Option<Arc<LastFmService>>,
    /// Optional: how long a build waits for lengths, read at every build.
    settings: Option<Arc<SettingsStore>>,
    /// YouTube Music's search, through the shim's `/ytm` endpoints: the one client the radio
    /// shares, so discovery and radio spend one shim.
    you_tube_music: Arc<YouTubeMusicClient>,
    /// SoundCloud and Bandcamp search through the shim's `/sc` and `/bc` endpoints.
    discovery: Arc<DiscoverySourcesClient>,
    /// The registry discovery rows are minted into: their ids are `make_short_id` of the routing
    /// they arrive with, so the row plays, opens and stars like any outside song.
    id_registry: Arc<ExternalIdRegistry>,
    /// The last finished builds, by query.
    recent_songs: Arc<RecentResults<Song>>,
    recent_albums: RecentResults<Album>,
    /// Last.fm answers that came too late for their search, for the next one.
    last_fm_answers: Arc<RecentResults<SimilarTrack>>,
    row_signals: RowSignals,
}

impl ExternalSearchService {
    pub const BUILD_SIZE: i32 = BUILD_SIZE;

    pub fn new(
        metadata: Arc<dyn IMusicMetadataService>,
        last_fm: Option<Arc<LastFmService>>,
        settings: Option<Arc<SettingsStore>>,
        you_tube_music: Arc<YouTubeMusicClient>,
        discovery: Arc<DiscoverySourcesClient>,
        id_registry: Arc<ExternalIdRegistry>,
    ) -> Self {
        ExternalSearchService {
            song_builds: SupersedableBuildCoordinator::new(),
            album_builds: SupersedableBuildCoordinator::new(),
            metadata,
            last_fm,
            settings,
            you_tube_music,
            discovery,
            id_registry,
            recent_songs: Arc::new(RecentResults::new(RECENT_RESULTS_TTL, RECENT_RESULTS_MAX)),
            recent_albums: RecentResults::new(RECENT_RESULTS_TTL, RECENT_RESULTS_MAX),
            last_fm_answers: Arc::new(RecentResults::new(RECENT_RESULTS_TTL, RECENT_RESULTS_MAX)),
            row_signals: RowSignals::default(),
        }
    }

    /// Up to [`BUILD_SIZE`] enriched external songs for this query. Callers take
    /// the prefix they need; the list is shared and must not be mutated. While Skip covers,
    /// karaoke and instrumentals is on, cover, karaoke and instrumental takes are left out; the build itself
    /// keeps them, so switching the setting changes the next answer at once.
    pub async fn get(&self, query: &str) -> Arc<Vec<Song>> {
        let key = self.query_key(query);
        let songs = self.songs(query, &key).await;
        // However the songs were had, nothing more of this query's rows will be looked up.
        self.row_signals.done(&key);
        if self.skips_covers_and_instrumentals()
            && songs.iter().any(|song| skipped_takes::hides_song(song, true))
        {
            return Arc::new(skipped_takes::listed_songs(songs.as_ref().clone(), true));
        }
        songs
    }

    /// Skip covers and instrumentals, as it is set now.
    fn skips_covers_and_instrumentals(&self) -> bool {
        self.settings
            .as_ref()
            .is_some_and(|settings| settings.current().soulseek.skip_covers_and_instrumentals)
    }

    fn deep_search_on(&self) -> bool {
        self.settings
            .as_ref()
            .is_some_and(|settings| settings.current().subsonic.deep_search_on())
    }

    fn query_key(&self, query: &str) -> String {
        let key = recent_key(query);
        if self.deep_search_on() {
            format!("on|{key}")
        } else {
            format!("off|{key}")
        }
    }

    /// Resolves once the song build for `query` has looked its rows up on Deezer (at once
    /// when there is nothing to wait for, and after [`ROWS_WAIT`] at the latest). Taken before
    /// [`Self::get`] is called for the query, so the build cannot finish unseen.
    pub fn rows_looked_up(&self, query: &str) -> impl Future<Output = ()> + Send + 'static {
        let key = self.query_key(query);
        let mut done = self.row_signals.subscribe(&key);
        async move {
            #[allow(
                clippy::disallowed_methods,
                reason = "a network fetch's or encoder's progress, never a root's result"
            )]
            let _ = tokio::time::timeout(ROWS_WAIT, done.wait_for(|done| *done)).await;
        }
    }

    async fn songs(&self, query: &str, key: &str) -> Arc<Vec<Song>> {
        if dotnet::is_blank(query) {
            return Arc::new(Vec::new());
        }
        // Only the key, not the radio switch. Discovery in the search bar is a different
        // feature from radio, and gating it on EnableRadio made turning radio off empty
        // the search results too. Without a key, or with one Last.fm refuses, the catalog's rows
        // are Deezer's own song search. The YouTube half needs no key: without one the build
        // answers from YouTube Music beside Deezer's rows; with one, the catalogs keep their
        // priority and YouTube Music supplements them.
        let last_fm = self.last_fm.clone().filter(|l| l.key_usable_for("track.search"));

        let key = key.to_string();
        if let Some(cached) = self.recent_songs.get(&key, Instant::now()) {
            // A copy: the cached list is shared and frozen like any build's. Rows whose video
            // was found after the build answered carry its length now.
            let mut songs = cached.as_ref().clone();
            self.metadata.refresh_outside_songs(&mut songs);
            debug!(
                "external search '{query}' answered from the last {} rows",
                songs.len()
            );
            return Arc::new(songs);
        }

        let metadata = self.metadata.clone();
        let subsonic = self
            .settings
            .as_ref()
            .map_or_else(SubsonicSettings::default, |s| s.current().subsonic.clone());
        let wait = subsonic.effective_search_duration_wait();
        let last_fm_wait = subsonic.effective_search_last_fm_wait();
        let deep_search = subsonic.deep_search_on();
        let build_key = if deep_search {
            format!("on|{}", query.trim())
        } else {
            format!("off|{}", query.trim())
        };
        let query_text = query.to_string();
        let you_tube = YouTubeSources {
            music: Arc::clone(&self.you_tube_music),
            registry: Arc::clone(&self.id_registry),
        };
        let extra = ExtraSources {
            discovery: Arc::clone(&self.discovery),
            registry: Arc::clone(&self.id_registry),
        };
        let shared = BuildShared {
            key: key.clone(),
            last_fm_answers: Arc::clone(&self.last_fm_answers),
            recent_songs: Arc::clone(&self.recent_songs),
        };
        let rows_done = RowsDone {
            signals: self.row_signals.clone(),
            key: key.clone(),
        };
        let (songs, source) = self
            .song_builds
            .run(
                &build_key,
                move |token: CancellationToken| async move {
                    tokio::select! {
                        (built, source) = build(query_text, last_fm, metadata, wait, last_fm_wait, you_tube, extra, deep_search, shared, rows_done) => Ok((Arc::new(built), source)),
                        () = token.cancelled() => Err(anyhow::anyhow!("The operation was canceled.")),
                    }
                },
                // The waits for Last.fm and for lengths are on top of the deadline, so long
                // ones never time the whole build out.
                BUILD_TIMEOUT + wait + last_fm_wait,
                (Arc::new(Vec::new()), SongSource::Nothing),
                // Discovery is an addition to search, never a precondition for it. The
                // steps inside the build are individually best-effort, but the deadline is
                // not, and a timeout must not take local results down with it.
                |q: &str, e: &anyhow::Error| debug!("external search '{q}' failed: {e}"),
            )
            .await;
        // A failed, timed-out or superseded build answers an empty list, which is not kept. A
        // build from Deezer's rows gives way to Last.fm's answer once that is in.
        if !songs.is_empty() {
            self.recent_songs.put(key.clone(), songs.clone(), Instant::now());
            if source == SongSource::Deezer && self.last_fm_answers.get(&key, Instant::now()).is_some() {
                self.recent_songs.remove(&key);
            }
        }
        songs
    }

    /// Up to `limit` external albums for this query, via the same prefix-supersession as
    /// [`ExternalSearchService::get`]. Needs no Last.fm key: Deezer's album catalog is keyless.
    /// While Skip covers and instrumentals is on, an album named as covers, karaoke or instrumentals is left out.
    pub async fn get_albums(&self, query: &str, limit: i32) -> Arc<Vec<Album>> {
        self.albums_result(query, limit, None).await
    }

    /// [`Self::get_albums`] for a search page with a deadline: discovery cards past it are left
    /// out, so the catalog rows still answer in time.
    pub(crate) async fn get_albums_until(
        &self,
        query: &str,
        limit: i32,
        deadline: tokio::time::Instant,
    ) -> Arc<Vec<Album>> {
        self.albums_result(query, limit, Some(deadline)).await
    }

    async fn albums_result(
        &self,
        query: &str,
        limit: i32,
        deadline: Option<tokio::time::Instant>,
    ) -> Arc<Vec<Album>> {
        let albums = self.albums(query, limit, deadline).await;
        if self.skips_covers_and_instrumentals()
            && albums.iter().any(|album| skipped_takes::hides_album(album, true))
        {
            return Arc::new(skipped_takes::listed_albums(albums.as_ref().clone(), true));
        }
        albums
    }

    async fn albums(
        &self,
        query: &str,
        limit: i32,
        deadline: Option<tokio::time::Instant>,
    ) -> Arc<Vec<Album>> {
        if dotnet::is_blank(query) || limit <= 0 {
            return Arc::new(Vec::new());
        }
        let deep = self.deep_search_on();
        let key = format!("{}|{limit}|deep={deep}", recent_key(query));
        if let Some(cached) = self.recent_albums.get(&key, Instant::now()) {
            return cached;
        }
        let discovery_task = deep.then(|| {
            let discovery = Arc::clone(&self.discovery);
            let q = query.to_string();
            tokio::spawn(async move { discovery_album_rows_for(&discovery, &q).await })
        });
        let metadata = self.metadata.clone();
        let query_text = query.to_string();
        let (catalog, from_apple) = self
            .album_builds
            .run(
                query,
                move |token: CancellationToken| async move {
                    tokio::select! {
                        built = metadata.search_album_rows_raced(&query_text, limit) => {
                            Ok((Arc::new(built.rows), built.from_apple))
                        }
                        () = token.cancelled() => Err(anyhow::anyhow!("The operation was canceled.")),
                    }
                },
                ALBUM_BUILD_TIMEOUT,
                (Arc::new(Vec::new()), false),
                |q: &str, e: &anyhow::Error| debug!("external album search '{q}' failed: {e}"),
            )
            .await;
        let mut discovery_cut = false;
        let discovery = match (discovery_task, deadline) {
            (Some(mut task), Some(deadline)) => match tokio::time::timeout_at(deadline, &mut task).await {
                Ok(Ok(rows)) => rows,
                Ok(Err(error)) => {
                    debug!("discovery album search failed: {error}");
                    Vec::new()
                }
                Err(_) => {
                    task.abort();
                    discovery_cut = true;
                    debug!("discovery album search missed the search's wait");
                    Vec::new()
                }
            },
            (Some(task), None) => task.await.unwrap_or_default(),
            (None, _) => Vec::new(),
        };
        let albums = Arc::new(compose_albums(
            &self.id_registry,
            catalog.as_ref().clone(),
            discovery,
            limit,
        ));
        // Rows Apple's catalog gave while Deezer was quiet answer this search only: the next
        // search asks Deezer again. A cut discovery wait is not kept either, so the next search
        // can still show the cards.
        if !albums.is_empty() && !from_apple && !discovery_cut {
            self.recent_albums.put(key, albums.clone(), Instant::now());
        }
        albums
    }

    /// Up to `limit` external albums for native album search: the catalog stays Deezer-only and
    /// discovery album cards are added when Deep Search is on.
    pub async fn get_albums_native(&self, query: &str, limit: i32) -> Arc<Vec<Album>> {
        if dotnet::is_blank(query) || limit <= 0 {
            return Arc::new(Vec::new());
        }
        let deep = self.deep_search_on();
        let discovery_task = deep.then(|| {
            let discovery = Arc::clone(&self.discovery);
            let q = query.to_string();
            tokio::spawn(async move { discovery_album_rows_for(&discovery, &q).await })
        });
        let catalog = self.metadata.search_albums(query, limit).await;
        let discovery = match discovery_task {
            Some(task) => task.await.unwrap_or_default(),
            None => Vec::new(),
        };
        let albums = Arc::new(compose_albums(&self.id_registry, catalog, discovery, limit));
        if self.skips_covers_and_instrumentals()
            && albums.iter().any(|album| skipped_takes::hides_album(album, true))
        {
            return Arc::new(skipped_takes::listed_albums(albums.as_ref().clone(), true));
        }
        albums
    }

    /// Up to `limit` external artists for this query. Catalog artists stay in order and
    /// discovery artist cards are appended with reserved places when Deep Search is on.
    pub async fn get_artists(&self, query: &str, limit: i32) -> Arc<Vec<Artist>> {
        self.artists(query, limit, None).await
    }

    /// [`Self::get_artists`] for a search page with a deadline: discovery cards past it are left
    /// out, so the catalog artists still answer in time.
    pub(crate) async fn get_artists_until(
        &self,
        query: &str,
        limit: i32,
        deadline: tokio::time::Instant,
    ) -> Arc<Vec<Artist>> {
        self.artists(query, limit, Some(deadline)).await
    }

    /// Discovery artist cards alone for a library artist with no picture, without repeating the
    /// catalog search its page already made. Past `deadline` no cards answer and the lookup is
    /// dropped.
    pub(crate) async fn discovery_artists_until(
        &self,
        query: &str,
        limit: i32,
        deadline: tokio::time::Instant,
    ) -> Vec<Artist> {
        if !self.deep_search_on() || dotnet::is_blank(query) || limit <= 0 {
            return Vec::new();
        }
        let discovery = Arc::clone(&self.discovery);
        let q = query.to_string();
        let mut task = tokio::spawn(async move { discovery_artist_rows_for(&discovery, &q).await });
        let rows = match tokio::time::timeout_at(deadline, &mut task).await {
            Ok(Ok(rows)) => rows,
            Ok(Err(error)) => {
                debug!("discovery artist search failed: {error}");
                Vec::new()
            }
            Err(_) => {
                task.abort();
                debug!("discovery artist search missed the wait");
                Vec::new()
            }
        };
        compose_artists(&self.id_registry, Vec::new(), rows, limit)
    }

    async fn artists(
        &self,
        query: &str,
        limit: i32,
        deadline: Option<tokio::time::Instant>,
    ) -> Arc<Vec<Artist>> {
        if dotnet::is_blank(query) || limit <= 0 {
            return Arc::new(Vec::new());
        }
        let deep = self.deep_search_on();
        let metadata = Arc::clone(&self.metadata);
        let catalog_query = query.to_string();
        let catalog_task =
            tokio::spawn(async move { metadata.search_artists_raced(&catalog_query, limit).await });
        let discovery_task = deep.then(|| {
            let discovery = Arc::clone(&self.discovery);
            let q = query.to_string();
            tokio::spawn(async move { discovery_artist_rows_for(&discovery, &q).await })
        });
        let catalog = catalog_task.await.unwrap_or_default();
        let discovery = match (discovery_task, deadline) {
            (Some(mut task), Some(deadline)) => match tokio::time::timeout_at(deadline, &mut task).await {
                Ok(Ok(rows)) => rows,
                Ok(Err(error)) => {
                    debug!("discovery artist search failed: {error}");
                    Vec::new()
                }
                Err(_) => {
                    task.abort();
                    debug!("discovery artist search missed the search's wait");
                    Vec::new()
                }
            },
            (Some(task), None) => task.await.unwrap_or_default(),
            (None, _) => Vec::new(),
        };
        Arc::new(compose_artists(&self.id_registry, catalog, discovery, limit))
    }
}

const DISCOVERY_CARDS_PER_SOURCE: i32 = 3;

async fn discovery_album_rows_for(
    discovery: &Arc<DiscoverySourcesClient>,
    query: &str,
) -> Vec<DiscoveryAlbumRow> {
    let (bandcamp, you_tube, soundcloud) = tokio::join!(
        extra_source(
            "Bandcamp albums",
            discovery.search_bandcamp_albums(query, DISCOVERY_CARDS_PER_SOURCE)
        ),
        extra_source(
            "YouTube Music albums",
            discovery.search_youtube_music_albums(query, DISCOVERY_CARDS_PER_SOURCE)
        ),
        extra_source(
            "SoundCloud albums",
            discovery.search_soundcloud_albums(query, DISCOVERY_CARDS_PER_SOURCE)
        ),
    );
    let mut seen = HashSet::new();
    let mut rows = Vec::new();
    for row in bandcamp
        .into_iter()
        .take(DISCOVERY_CARDS_PER_SOURCE as usize)
        .chain(you_tube.into_iter().take(DISCOVERY_CARDS_PER_SOURCE as usize))
        .chain(soundcloud.into_iter().take(DISCOVERY_CARDS_PER_SOURCE as usize))
    {
        if seen.insert(row.album_ref.clone()) {
            rows.push(row);
        }
    }
    let mut exact = Vec::new();
    let mut rest = Vec::new();
    for row in rows {
        if names_query(query, &row.artists, &row.title) {
            exact.push(row);
        } else {
            rest.push(row);
        }
    }
    exact.extend(rest);
    exact
}

async fn discovery_artist_rows_for(
    discovery: &Arc<DiscoverySourcesClient>,
    query: &str,
) -> Vec<DiscoveryArtistRow> {
    let (bandcamp, you_tube, soundcloud) = tokio::join!(
        extra_source(
            "Bandcamp artists",
            discovery.search_bandcamp_artists(query, DISCOVERY_CARDS_PER_SOURCE)
        ),
        extra_source(
            "YouTube Music artists",
            discovery.search_youtube_music_artists(query, DISCOVERY_CARDS_PER_SOURCE)
        ),
        extra_source(
            "SoundCloud artists",
            discovery.search_soundcloud_artists(query, DISCOVERY_CARDS_PER_SOURCE)
        ),
    );
    let mut seen = HashSet::new();
    let mut rows = Vec::new();
    for row in bandcamp
        .into_iter()
        .take(DISCOVERY_CARDS_PER_SOURCE as usize)
        .chain(you_tube.into_iter().take(DISCOVERY_CARDS_PER_SOURCE as usize))
        .chain(soundcloud.into_iter().take(DISCOVERY_CARDS_PER_SOURCE as usize))
    {
        if seen.insert(row.artist_ref.clone()) {
            rows.push(row);
        }
    }
    let query_key = SongIdentity::key(query);
    let matches_query = |row: &DiscoveryArtistRow| {
        let name_key = SongIdentity::key(&row.name);
        name_key.len() >= 2 && (query_key.contains(&name_key) || name_key.contains(&query_key))
    };
    let (mut exact, rest): (Vec<_>, Vec<_>) = rows.into_iter().partition(matches_query);
    exact.extend(rest);
    exact
}

fn discovery_album_model(registry: &ExternalIdRegistry, row: DiscoveryAlbumRow) -> Option<Album> {
    let artist = row.artists.join(", ");
    if artist.trim().is_empty() || row.title.trim().is_empty() {
        return None;
    }
    let id = register_discovery_album(
        registry,
        row.source,
        Some(&artist),
        row.artist_ref.as_deref(),
        &row.title,
        &row.album_ref,
        row.cover_art_url.as_deref(),
    );
    let artist_id = register_discovery_artist(registry, row.source, &artist, row.artist_ref.as_deref(), None);
    Some(Album {
        id: id.clone(),
        title: row.title,
        artist,
        artist_id: Some(artist_id),
        year: row.year,
        song_count: row.track_count,
        cover_art_url: row.cover_art_url,
        release_types: row.release_type.into_iter().collect(),
        is_local: false,
        external_provider: Some(SoulseekMetadataService::PROVIDER_NAME.to_string()),
        external_id: Some(id),
        ..Default::default()
    })
}

fn discovery_artist_model(registry: &ExternalIdRegistry, row: DiscoveryArtistRow) -> Option<Artist> {
    if row.name.trim().is_empty() {
        return None;
    }
    let id = register_discovery_artist(
        registry,
        row.source,
        &row.name,
        Some(&row.artist_ref),
        row.image_url.as_deref(),
    );
    Some(Artist {
        id: id.clone(),
        name: row.name,
        image_url: row.image_url,
        album_count: None,
        is_local: false,
        external_provider: Some(SoulseekMetadataService::PROVIDER_NAME.to_string()),
        external_id: Some(id),
    })
}

fn compose_albums(
    registry: &ExternalIdRegistry,
    catalog: Vec<Album>,
    discovery: Vec<DiscoveryAlbumRow>,
    limit: i32,
) -> Vec<Album> {
    let mut seen: HashSet<(String, String)> = catalog
        .iter()
        .map(|album| (SongIdentity::key(&album.artist), SongIdentity::key(&album.title)))
        .collect();
    let mut discovered = Vec::new();
    for row in discovery {
        if discovered.len() as i32 >= limit {
            break;
        }
        let artist = row.artists.join(", ");
        let key = (SongIdentity::key(&artist), SongIdentity::key(&row.title));
        if key.0.is_empty() || key.1.is_empty() || !seen.insert(key) {
            continue;
        }
        if let Some(album) = discovery_album_model(registry, row) {
            discovered.push(album);
        }
    }
    let catalog_keep = (limit - discovered.len() as i32).max(0) as usize;
    let mut albums: Vec<Album> = catalog.into_iter().take(catalog_keep).collect();
    albums.extend(discovered);
    albums
}

fn compose_artists(
    registry: &ExternalIdRegistry,
    catalog: Vec<Artist>,
    discovery: Vec<DiscoveryArtistRow>,
    limit: i32,
) -> Vec<Artist> {
    let mut seen: HashSet<String> = catalog
        .iter()
        .map(|artist| SongIdentity::key(&artist.name))
        .filter(|key| !key.is_empty())
        .collect();
    let mut discovered = Vec::new();
    for row in discovery {
        if discovered.len() as i32 >= limit {
            break;
        }
        let key = SongIdentity::key(&row.name);
        if key.is_empty() || !seen.insert(key) {
            continue;
        }
        if let Some(artist) = discovery_artist_model(registry, row) {
            discovered.push(artist);
        }
    }
    let catalog_keep = (limit - discovered.len() as i32).max(0) as usize;
    let mut artists: Vec<Artist> = catalog.into_iter().take(catalog_keep).collect();
    artists.extend(discovered);
    artists
}

/// How long a finished build answers the same query again.
pub const RECENT_RESULTS_TTL: Duration = Duration::from_secs(10 * 60);

/// How many queries' builds are kept; past it the oldest go first.
pub const RECENT_RESULTS_MAX: usize = 256;

/// The key a query's build is kept under: trimmed and lowercase, so "Adele " and "adele" share
/// one.
pub fn recent_key(query: &str) -> String {
    query.trim().to_lowercase()
}

/// The builds of the last queries, each kept for [`RECENT_RESULTS_TTL`], at most
/// [`RECENT_RESULTS_MAX`] of them. Typing the same words again, paging a result, or a client
/// asking twice then answers at once instead of asking Last.fm, Deezer and YouTube again.
pub struct RecentResults<T> {
    entries: Mutex<RecentEntries<T>>,
    ttl: Duration,
    max: usize,
}

struct RecentEntries<T> {
    by_key: HashMap<String, (Instant, Arc<Vec<T>>)>,
    /// Keys oldest first, each once.
    order: VecDeque<String>,
}

impl<T> RecentResults<T> {
    pub fn new(ttl: Duration, max: usize) -> Self {
        RecentResults {
            entries: Mutex::new(RecentEntries {
                by_key: HashMap::new(),
                order: VecDeque::new(),
            }),
            ttl,
            max,
        }
    }

    /// The build kept for `key`, unless it is older than the time to live at `now`.
    pub fn get(&self, key: &str, now: Instant) -> Option<Arc<Vec<T>>> {
        let mut entries = self.entries.lock();
        let (kept_at, value) = entries.by_key.get(key)?;
        if now.saturating_duration_since(*kept_at) < self.ttl {
            return Some(value.clone());
        }
        entries.by_key.remove(key);
        entries.order.retain(|k| k != key);
        None
    }

    /// Forgets what is kept for `key`.
    pub fn remove(&self, key: &str) {
        let mut entries = self.entries.lock();
        if entries.by_key.remove(key).is_some() {
            entries.order.retain(|k| k != key);
        }
    }

    /// Keeps `value` for `key` from `now`, replacing an older build of it; past the limit the
    /// oldest query goes.
    pub fn put(&self, key: String, value: Arc<Vec<T>>, now: Instant) {
        let mut entries = self.entries.lock();
        if entries.by_key.insert(key.clone(), (now, value)).is_some() {
            entries.order.retain(|k| *k != key);
        }
        entries.order.push_back(key);
        while entries.order.len() > self.max {
            if let Some(oldest) = entries.order.pop_front() {
                entries.by_key.remove(&oldest);
            }
        }
    }
}

/// Where a build's song rows came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SongSource {
    /// Nothing was built (a failed or superseded build).
    Nothing,
    /// Last.fm's track.search, answered in time.
    LastFm,
    /// Last.fm's answer to an earlier search of the same words, which came too late for it.
    LastFmKept,
    /// Deezer's own track search: Last.fm did not answer in time.
    Deezer,
    /// Last.fm, waited for after all: it did not answer in time and Deezer had nothing.
    LastFmLate,
    /// Deezer's own track search: no Last.fm key is set, or Last.fm refuses it.
    DeezerWithoutLastFm,
    /// Deezer's own track search: Last.fm answered in time with no songs (or failed).
    DeezerAfterLastFmEmpty,
}

impl SongSource {
    fn describe(self) -> &'static str {
        match self {
            SongSource::Nothing => "nothing",
            SongSource::LastFm => "Last.fm",
            SongSource::LastFmKept => "Last.fm (kept from an earlier search)",
            SongSource::Deezer => "Deezer's track search (Last.fm did not answer in time)",
            SongSource::LastFmLate => "Last.fm (late; Deezer's track search had nothing)",
            SongSource::DeezerWithoutLastFm => "Deezer's track search (no Last.fm key that works)",
            SongSource::DeezerAfterLastFmEmpty => "Deezer's track search (Last.fm found nothing)",
        }
    }
}

/// What a build shares with the service: Last.fm answers kept for the next search, the
/// finished builds, and who waits for its row lookups.
struct BuildShared {
    key: String,
    last_fm_answers: Arc<RecentResults<SimilarTrack>>,
    recent_songs: Arc<RecentResults<Song>>,
}

/// Fans out to Last.fm, then fills in the metadata a client needs to render and play
/// the rows. Order:
///   1. track.search hits for the query as typed, the best match for its words first and the
///      most listened first among equal matches (see `LastFmSearchRanking`)
///   2. canonical artist's top tracks (in case (1) was thin: common for
///      single-word artist queries)
///
/// When Last.fm has not answered within `last_fm_wait`, the rows are Deezer's own track search
/// for the query instead, the best match for its words first and in Deezer's order among equal
/// matches (see [`ordered_hits`]), and Last.fm's answer is kept for the next search of the same
/// words. Without a working Last.fm key, or when Last.fm finds nothing, the rows are Deezer's
/// track search too, ordered the same way.
///
/// Deduped by `SongIdentity::match_key`, so the same track cannot appear twice however its
/// artist and title are written.
#[allow(clippy::too_many_arguments)]
async fn build(
    query: String,
    last_fm: Option<Arc<LastFmService>>,
    metadata: Arc<dyn IMusicMetadataService>,
    duration_wait: Duration,
    last_fm_wait: Duration,
    you_tube: YouTubeSources,
    extra: ExtraSources,
    deep_search: bool,
    shared: BuildShared,
    rows_done: RowsDone,
) -> (Vec<Song>, SongSource) {
    let started = Instant::now();
    // While another catalog answers the catalog's searches, one song search for the query (the
    // one `song_rows` asks when Last.fm is late, so the two share it) fills the rows' album and
    // explicit word before each row looks itself up.
    let catalog_rows = metadata.catalog_searches_stand_in().then(|| {
        let (metadata, query) = (Arc::clone(&metadata), query.clone());
        tokio::spawn(async move {
            let _ = catalog_search(&metadata, &query).await;
        })
    });
    let ((mut collected, source), (querys_own_rows, rest_rows), (extra_own_rows, extra_rest_rows)) =
        if deep_search {
            tokio::join!(
                song_rows(&query, last_fm.as_ref(), &metadata, last_fm_wait, &shared),
                you_tube_songs(&query, &you_tube),
                extra_songs(&query, &extra),
            )
        } else {
            let songs = song_rows(&query, last_fm.as_ref(), &metadata, last_fm_wait, &shared).await;
            (songs, (Vec::new(), Vec::new()), (Vec::new(), Vec::new()))
        };
    let searched = started.elapsed();

    // The YouTube half: rows registered with its video and its length at once, deduped
    // version-aware, in two blocks — the query's own rows and the rest. A catalog row the
    // SONGS catalog's row covers is left out rather than minted: that row is the richer
    // duplicate of the same recording (the video is pinned and the length is the video's
    // own) and the songs catalog folds its own duplicates. A video row covers nothing: a
    // video and a song are two different rows that never merge, and the catalog row keeps its
    // own place beside them. SoundCloud and Bandcamp rows keep their own place too.
    if !(querys_own_rows.is_empty() && rest_rows.is_empty()) {
        collected.retain(|(artist, title, _)| {
            querys_own_rows
                .iter()
                .chain(rest_rows.iter())
                .all(|row| !row.covers(artist, title))
        });
    }

    // The first of the query's own YouTube rows leads (the upload the query means, else its
    // song), then every SoundCloud and Bandcamp row, the query's own ahead of the rest, so the
    // small capped extra sources cannot be cut by the catalog or by a page-one slice filled with
    // YouTube rows. The remaining YouTube own rows, the catalog then the other YouTube rows
    // follow. YouTube's own rows keep their PR #201 order among themselves.
    let mut songs = Vec::with_capacity(
        querys_own_rows.len()
            + extra_own_rows.len()
            + extra_rest_rows.len()
            + collected.len()
            + rest_rows.len(),
    );
    let mut you_tube_own = querys_own_rows.into_iter();
    if let Some(first) = you_tube_own.next() {
        songs.push(first.song);
    }
    for row in extra_own_rows {
        songs.push(row.song);
    }
    for row in extra_rest_rows {
        songs.push(row.song);
    }
    for row in you_tube_own {
        songs.push(row.song);
    }
    for (artist, title, seconds) in &collected {
        // A row from the catalog's own track search is that track: its length is the catalog's.
        let catalog = seconds.map(|seconds| (seconds, CatalogSource::Deezer));
        if let Some(mut hit) = metadata
            .search_songs_by_artist_title(artist, title, 1, None, catalog)
            .await
            .into_iter()
            .next()
        {
            hit.album_id = Some(discovery_placeholder_album_id(&hit.id));
            songs.push(hit);
        }
    }
    for row in rest_rows {
        songs.push(row.song);
    }
    songs.truncate(BUILD_SIZE as usize);
    let placed = started.elapsed();
    info!("External search '{query}' -> {} placeholder songs", songs.len());

    // Album/art/year from Deezer (fast), then the ACCURATE duration for the top of the
    // list from the real YouTube video (so the scrub bar matches the audio and the
    // client advances correctly), waited for at most `duration_wait`. Rows not resolved by
    // then go out with Deezer's length and are resolved in the background. Bounded + cached.
    // The video lookups start now, so they run while Deezer answers; the pick still waits
    // for Deezer's length.
    metadata.prefetch_top_videos(&songs);
    if let Some(catalog_rows) = catalog_rows {
        let _ = catalog_rows.await;
    }
    metadata.enrich_search_rows(&mut songs).await;
    let enriched = started.elapsed();
    // Album ownership reads tracklists from the same Deezer budget; they start now.
    rows_done.mark();
    let before: Vec<Option<i32>> = songs.iter().map(|song| song.duration).collect();
    let durations = if duration_wait.is_zero() {
        None
    } else {
        Some(
            metadata
                .resolve_top_durations_within(&mut songs, duration_wait)
                .await,
        )
    };
    let lengthened = started.elapsed();
    info!(
        "External search '{query}' built in {} ms from {}: songs {} ms, rows {} ms, Deezer {} ms, YouTube lengths {} ms ({} rows changed{})",
        lengthened.as_millis(),
        source.describe(),
        searched.as_millis(),
        (placed - searched).as_millis(),
        (enriched - placed).as_millis(),
        (lengthened - enriched).as_millis(),
        songs
            .iter()
            .zip(&before)
            .filter(|(song, before)| song.duration != **before)
            .count(),
        match &durations {
            Some(Some(_)) => ", the rest in the background",
            Some(None) => "",
            None => ", all in the background",
        }
    );

    // Fire-and-forget: pre-resolve YouTube videoIds for the top hits so the first
    // /rest/stream click doesn't pay the cold yt-dlp double-call cost (ytsearch1: + -g,
    // 6-16s combined). Arpeggi cancels at ~10s and falls back to a local song; without
    // this, external playback is unreachable from that client. 12 is about what fits on
    // the first page of search results.
    //
    // It runs LAST on purpose. It used to run before enrichment, where it wrote a videoId chosen
    // with no duration hint while the top durations pass was choosing a different one using the
    // Deezer duration: so for the top rows the two raced and the loser could leave a song
    // advertising the length of a video that would not be the one played.
    //
    // The background work gets its own copy of the list: the songs this build returns stay
    // frozen, and in background mode the durations pass writes only the routing. The prewarm
    // waits for the rows the durations pass is still resolving.
    let background = songs.clone();
    let prewarm = metadata.clone();
    match durations {
        None => {
            tokio::spawn(resolve_durations_then_prewarm(prewarm, background));
        }
        Some(still_running) => {
            tokio::spawn(async move {
                if let Some(pass) = still_running {
                    let _ = pass.await;
                }
                prewarm.prewarm_you_tube_ids(&background, 12).await;
            });
        }
    }

    // Same reasoning, for cover art: a client renders the first screen of results a
    // moment after this returns, and without a prewarm each row's getCoverArt call
    // pays for the Deezer/iTunes/Last.fm chain itself, one row at a time. 24 covers
    // more than a screenful so scrolling a little still finds a warm cache.
    let covers = songs.clone();
    tokio::spawn(async move { metadata.prewarm_cover_art(&covers, 24).await });

    (songs, source)
}

/// The artist and title of each row, deduped, at most [`BUILD_SIZE`]: Last.fm's, or Deezer's
/// when Last.fm is late, has no working key or finds nothing (see [`build`]).
/// The YouTube half joins whatever these rows are in [`build`]: when no catalog answers,
/// it is the build's songs alone.
async fn song_rows(
    query: &str,
    last_fm: Option<&Arc<LastFmService>>,
    metadata: &Arc<dyn IMusicMetadataService>,
    last_fm_wait: Duration,
    shared: &BuildShared,
) -> (Vec<(String, String, Option<i32>)>, SongSource) {
    let Some(last_fm) = last_fm else {
        return (
            catalog_rows(query, metadata).await,
            SongSource::DeezerWithoutLastFm,
        );
    };
    if let Some(kept) = shared.last_fm_answers.get(&shared.key, Instant::now()) {
        return (last_fm_rows(query, &kept, last_fm).await, SongSource::LastFmKept);
    }
    let asking = Arc::clone(last_fm);
    let asked = query.to_string();
    let mut answer = tokio::spawn(async move { asking.search_tracks(&asked, 50.min(BUILD_SIZE * 2)).await });
    let in_time = if last_fm_wait.is_zero() {
        Some((&mut answer).await)
    } else {
        tokio::time::timeout(last_fm_wait, &mut answer).await.ok()
    };
    if let Some(tracks) = in_time {
        let rows = last_fm_rows(query, &tracks.unwrap_or_default(), last_fm).await;
        if rows.is_empty() {
            // Last.fm found nothing, or failed (a refused key fails fast): Deezer may still
            // know the song.
            return (
                catalog_rows(query, metadata).await,
                SongSource::DeezerAfterLastFmEmpty,
            );
        }
        return (rows, SongSource::LastFm);
    }

    match catalog_search(metadata, query).await {
        Some(rows) if !rows.is_empty() => {
            // Last.fm's answer, when it comes, is the next search's, and the build kept from
            // this one gives way to it.
            let key = shared.key.clone();
            let answers = Arc::clone(&shared.last_fm_answers);
            let recent = Arc::clone(&shared.recent_songs);
            tokio::spawn(async move {
                if let Ok(tracks) = answer.await
                    && !tracks.is_empty()
                {
                    answers.put(key.clone(), Arc::new(tracks), Instant::now());
                    recent.remove(&key);
                }
            });
            (
                deduped(
                    ordered_hits(query, rows)
                        .into_iter()
                        .map(|hit| (hit.artist, hit.title, hit.seconds)),
                ),
                SongSource::Deezer,
            )
        }
        _ => (
            last_fm_rows(query, &answer.await.unwrap_or_default(), last_fm).await,
            SongSource::LastFmLate,
        ),
    }
}

/// Rows from the catalog's own track search (Deezer's, or Apple's standing in): the best match
/// for the query first, and the catalog's own order among equal matches.
async fn catalog_rows(
    query: &str,
    metadata: &Arc<dyn IMusicMetadataService>,
) -> Vec<(String, String, Option<i32>)> {
    catalog_search(metadata, query)
        .await
        .map(|rows| {
            deduped(
                ordered_hits(query, rows)
                    .into_iter()
                    .map(|hit| (hit.artist, hit.title, hit.seconds)),
            )
        })
        .unwrap_or_default()
}

/// The catalog's hits with the best match for `query` first, before they are deduped, so the
/// row kept of a song is the better placed one (see [`LastFmSearchRanking::order_catalog_rows`]).
fn ordered_hits(query: &str, hits: Vec<CatalogHit>) -> Vec<CatalogHit> {
    LastFmSearchRanking::order_catalog_rows(query, hits, |hit| (hit.artist.as_str(), hit.title.as_str()))
}

/// Rows from Last.fm's track.search answer: names put right, most listened first, padded with
/// the artist's top tracks when thin.
async fn last_fm_rows(
    query: &str,
    answer: &[SimilarTrack],
    last_fm: &LastFmService,
) -> Vec<(String, String, Option<i32>)> {
    // Last.fm's search carries rows from mislabelled scrobbles; put their names right first,
    // or they reach the results, the player and each listener's Last.fm as they are. Then
    // songs titled what was typed first, then songs by the artist typed, then the songs that
    // hold the most of the query's words, each most listened first: track.search orders by
    // fuzzy relevance, which puts a side project's song ahead of the hit everybody means.
    // Repeated versions of a song are one row, and rows in another script than the query go
    // last (see LastFmSearchRanking).
    let tracks = LastFmSearchRanking::rank(query, LastFmSearchCleanup::clean(answer));
    // Last.fm's search names no catalog length of the track.
    let mut collected = deduped(tracks.iter().map(|t| (t.artist.clone(), t.title.clone(), None)));

    if collected.len() < THIN_SEARCH_THRESHOLD {
        // Use the first track-search hit's artist as the canonical anchor
        // for top-tracks padding. Falls back to the raw query string when
        // track.search came back empty.
        let anchor = tracks.first().map_or(query, |t| t.artist.as_str());
        let top_tracks = last_fm.search_artist_top_tracks(anchor, BUILD_SIZE * 2).await;
        collected = deduped(
            collected.into_iter().chain(
                top_tracks
                    .iter()
                    .map(|t| (t.artist.clone(), t.title.clone(), None)),
            ),
        );
    }
    collected
}

/// Artist, title and catalog length rows, each song once by `SongIdentity::match_key`, at most
/// [`BUILD_SIZE`].
fn deduped(rows: impl Iterator<Item = (String, String, Option<i32>)>) -> Vec<(String, String, Option<i32>)> {
    // HashSet<string>(OrdinalIgnoreCase) over the match keys.
    let mut seen = HashSet::new();
    let mut collected = Vec::new();
    for (artist, title, seconds) in rows {
        if collected.len() >= BUILD_SIZE as usize {
            break;
        }
        let key = SongIdentity::match_key(&fold_every_form(&artist), &fold_every_form(&title));
        if seen.insert(ordinal_ignore_case_key(&key)) {
            collected.push((artist, title, seconds));
        }
    }
    collected
}

// ---- The YouTube half ----------------------------------------------------------------------

/// The YouTube half's dependencies, into the build.
#[derive(Clone)]
struct YouTubeSources {
    music: Arc<YouTubeMusicClient>,
    registry: Arc<ExternalIdRegistry>,
}

/// The SoundCloud and Bandcamp half's dependencies, into the build.
#[derive(Clone)]
struct ExtraSources {
    discovery: Arc<DiscoverySourcesClient>,
    registry: Arc<ExternalIdRegistry>,
}

/// A SoundCloud or Bandcamp discovery row, registered and ready to place.
struct ExtraSong {
    song: Song,
    matched: bool,
}

/// The extra discovery half: SoundCloud then Bandcamp, each capped at 5 rows, split into the
/// query's own rows and the rest. A source that could not answer contributes no rows.
const EXTRA_SOURCE_WAIT: Duration = Duration::from_secs(3);

/// How long the YouTube Music half of a search may hold the answer before its rows are left out.
const YOUTUBE_SEARCH_WAIT: Duration = Duration::from_millis(2500);

/// How long the catalog's own song search may hold a build before its rows are left out, so a
/// slow catalog cannot push the YouTube Music and discovery rows past the search's wait.
const CATALOG_SEARCH_WAIT: Duration = Duration::from_millis(2500);

async fn catalog_search(metadata: &Arc<dyn IMusicMetadataService>, query: &str) -> Option<Vec<CatalogHit>> {
    match tokio::time::timeout(
        CATALOG_SEARCH_WAIT,
        metadata.search_catalog_tracks(query, BUILD_SIZE),
    )
    .await
    {
        Ok(rows) => rows,
        Err(_) => {
            debug!(
                "catalog track search for '{query}' missed its {} ms wait",
                CATALOG_SEARCH_WAIT.as_millis()
            );
            None
        }
    }
}

async fn extra_source<T>(
    label: &'static str,
    search: impl Future<Output = anyhow::Result<Option<Vec<T>>>>,
) -> Vec<T> {
    match tokio::time::timeout(EXTRA_SOURCE_WAIT, search).await {
        Ok(Ok(Some(rows))) => rows,
        Ok(Ok(None)) => {
            debug!("discovery source {label} answered nothing");
            Vec::new()
        }
        Ok(Err(e)) => {
            debug!("discovery source {label} failed: {e}");
            Vec::new()
        }
        Err(_) => {
            debug!(
                "discovery source {label} missed its {}s wait",
                EXTRA_SOURCE_WAIT.as_secs()
            );
            Vec::new()
        }
    }
}

async fn extra_songs(query: &str, sources: &ExtraSources) -> (Vec<ExtraSong>, Vec<ExtraSong>) {
    let (soundcloud, bandcamp) = tokio::join!(
        extra_source(SOUNDCLOUD_LABEL, sources.discovery.search_soundcloud(query, 5)),
        extra_source(BANDCAMP_LABEL, sources.discovery.search_bandcamp(query, 5)),
    );
    let mut seen_refs = HashSet::new();
    let mut unique: Vec<DiscoveryRow> = Vec::new();
    for row in soundcloud.into_iter().chain(bandcamp) {
        if !seen_refs.insert(row.media_ref.clone()) {
            continue;
        }
        if unique.iter().any(|known| same_discovery_track(known, &row)) {
            continue;
        }
        unique.push(row);
    }
    let mut rows = Vec::new();
    for row in unique {
        if let Some(song) = extra_song(&sources.registry, query, row) {
            rows.push(song);
        }
    }
    rows.into_iter().partition(|row| row.matched)
}

fn extra_song(registry: &ExternalIdRegistry, query: &str, row: DiscoveryRow) -> Option<ExtraSong> {
    let DiscoveryRow {
        source,
        media_ref,
        album_ref,
        title,
        artists,
        album,
        duration_seconds,
        track_number: _,
        artwork_url,
        artist_ref,
    } = row;
    let artist = artists.join(", ");
    if artist.trim().is_empty()
        || title.trim().is_empty()
        || media_ref.trim().is_empty()
        || artists.is_empty()
    {
        return None;
    }
    let matched = names_query(query, &artists, &title);
    let display_album = album
        .clone()
        .filter(|album| !dotnet::is_blank(album))
        .unwrap_or_else(|| title.clone());
    let album_id = album_ref.as_deref().map(|album_link| {
        register_discovery_album(
            registry,
            source,
            Some(&artist),
            artist_ref.as_deref(),
            &display_album,
            album_link,
            artwork_url.as_deref(),
        )
    });
    let artist_name = if artist_ref
        .as_deref()
        .is_some_and(crate::services::discovery_sources::is_extra_artist_ref)
    {
        artist.as_str()
    } else {
        artists.first().map(String::as_str).unwrap_or(artist.as_str())
    };
    let artist_id = register_discovery_artist(registry, source, artist_name, artist_ref.as_deref(), None);
    let routing = SoulseekRouting {
        kind: RoutingKind::Song,
        stream_ref: Some(media_ref),
        album_stream_ref: album_ref,
        album_external_id: album_id.clone(),
        discovery_source: Some(source.to_string()),
        artwork_url: artwork_url.clone(),
        artist_ref,
        artist: Some(artist.clone()),
        artists,
        title: Some(title.clone()),
        album,
        duration: duration_seconds,
        video_pick: SoulseekRouting::VIDEO_NAMED,
        ..Default::default()
    };
    let song = Song {
        artist,
        artist_id: Some(artist_id),
        title: title.clone(),
        album: display_album,
        duration: duration_seconds,
        cover_art_url: artwork_url.clone(),
        cover_art_url_large: artwork_url,
        is_local: false,
        ..Default::default()
    };
    let mut registered = register_discovery_row(registry, song, routing);
    registered.suggested_by = Some(source.to_string());
    registered.album_id = Some(album_id.unwrap_or_else(|| discovery_placeholder_album_id(&registered.id)));
    Some(ExtraSong {
        song: registered,
        matched,
    })
}

/// Which of YouTube Music's two catalogs a row came from. A video and a song are two different
/// things that never merge into one row, and the choice between them belongs to the user, not
/// to the algorithm. So the merge rules and the answer's order both read this: only the songs
/// catalog folds its own duplicates, and among the query's own rows the videos filter's come
/// first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowOrigin {
    /// YouTube Music's `songs` catalog: a release.
    Songs,
    /// YouTube Music's `videos` catalog: an upload.
    Videos,
}

impl RowOrigin {
    /// What the clients show on the row (`octoSuggestedBy`, the badge the radio answers made
    /// a convention): the user sees what a row is — a YouTube Music song or a YouTube Music
    /// video — and chooses between the two.
    fn label(self) -> &'static str {
        match self {
            RowOrigin::Songs => "YouTube Music (song)",
            RowOrigin::Videos => "YouTube Music (video)",
        }
    }
}

/// A YouTube Music row: the registered song, the video it was minted with, the catalog it came
/// from, and whether it is the query's own row (a row the query's words name — see
/// [`you_tube_songs`]). The song itself has no field for the catalog (the source label rides
/// `suggested_by`, which nothing stores).
struct YouTubeSong {
    song: Song,
    you_tube_id: Option<String>,
    origin: RowOrigin,
    /// Whether the row is the query's own: such rows lead the answer, ahead of the catalogs'
    /// rows, so the BUILD_SIZE cut — which the catalog half alone can fill on a keyed install
    /// — cannot drop them. The dedup keeps the winner's flag: rows arrive with the query's own
    /// first, so a fold always merges a later row into an earlier one.
    matched: bool,
}

/// The YouTube half of a search: YouTube Music's `songs` and `videos` filters asked at once,
/// the rows that match the query first with the videos filter's rows ahead of the songs
/// catalog's (the upload the query means is the answer, ahead of the release of the same
/// recording). Every row is registered with its video and its length at once, carries its
/// catalog's label, and the version-aware dedup folds only what it may: the songs catalog's
/// own duplicates. A shim that cannot answer — 502 `ytm_failed`, 503 busy, unreachable — leaves
/// no rows: the search still answers from its other sources (degradation, not panic).
///
/// The rows come back as the query's own and the rest: the query's own lead the answer, ahead
/// of the catalogs' rows, so no catalog bulk can push them past the BUILD_SIZE cut (a keyed
/// install's catalog fills the cut on its own, and rows appended behind it answered nothing).
async fn you_tube_songs(query: &str, sources: &YouTubeSources) -> (Vec<YouTubeSong>, Vec<YouTubeSong>) {
    // Both filters at once: the songs catalog answers releases, the videos one uploads, and
    // the song asked for can sit in either (measured: K3KHA - Lost in Sound is only in
    // videos). A filter the shim could not answer is no rows from it, never a failure.
    let (songs, videos) = tokio::join!(
        tokio::time::timeout(YOUTUBE_SEARCH_WAIT, sources.music.search(query, "songs")),
        tokio::time::timeout(YOUTUBE_SEARCH_WAIT, sources.music.search(query, "videos")),
    );
    let rows_of =
        |answer: Result<anyhow::Result<Option<Vec<YtmRow>>>, tokio::time::error::Elapsed>| match answer {
            Ok(Ok(Some(rows))) => rows,
            Ok(Ok(None)) => {
                debug!("YouTube Music search answered nothing");
                Vec::new()
            }
            Ok(Err(e)) => {
                debug!("YouTube Music search failed: {e}");
                Vec::new()
            }
            Err(_) => {
                debug!(
                    "YouTube Music search missed its {} ms wait",
                    YOUTUBE_SEARCH_WAIT.as_millis()
                );
                Vec::new()
            }
        };
    let (exact, rest) = split_ytm_rows(query, rows_of(songs), rows_of(videos));
    // The query's own rows are the exact rows: the rows before `rest` begins.
    let querys_own = exact.len();
    let rows = exact.into_iter().chain(rest);
    let registered = rows
        .enumerate()
        .map(|(index, (row, origin))| {
            let (song, mut routing) = song_and_routing(&row);
            routing.discovery_source = Some(origin.label().to_string());
            let you_tube_id = routing.you_tube_id.clone();
            let mut song = register_discovery_row(&sources.registry, song, routing);
            if let Some(artist_ref) = row.artist_ref.as_deref() {
                song.artist_id = Some(register_discovery_artist(
                    &sources.registry,
                    YOUTUBE_MUSIC_LABEL,
                    &row.artists.join(", "),
                    Some(artist_ref),
                    None,
                ));
            }
            song.suggested_by = Some(origin.label().to_string());
            if dotnet::is_blank(&song.album) {
                song.album = song.title.clone();
            }
            song.album_id = Some(discovery_placeholder_album_id(&song.id));
            YouTubeSong {
                song,
                you_tube_id,
                origin,
                matched: index < querys_own,
            }
        })
        .collect();
    dedupe_you_tube_songs(registered)
        .into_iter()
        .partition(|row| row.matched)
}

/// Splits the two catalogs' answers into the rows that are the query's own song and the rest.
/// Among the query's own rows the videos filter's come first, the songs catalog's after them:
/// a video and a song of the same recording are two different rows, and the upload the query
/// means is the answer ahead of the release of it. The rest keep the index-by-index interleave:
/// songs[i] before videos[i], row by row.
fn split_ytm_rows(
    query: &str,
    songs: Vec<YtmRow>,
    videos: Vec<YtmRow>,
) -> (Vec<(YtmRow, RowOrigin)>, Vec<(YtmRow, RowOrigin)>) {
    let mut exact_videos = Vec::new();
    let mut exact_songs = Vec::new();
    let mut rest = Vec::new();
    for i in 0..songs.len().max(videos.len()) {
        for (rows, origin) in [(&songs, RowOrigin::Songs), (&videos, RowOrigin::Videos)] {
            let Some(row) = rows.get(i) else {
                continue;
            };
            if !row_matches_query(query, row) {
                rest.push((row.clone(), origin));
            } else if origin == RowOrigin::Videos {
                exact_videos.push((row.clone(), origin));
            } else {
                exact_songs.push((row.clone(), origin));
            }
        }
    }
    (exact_videos.into_iter().chain(exact_songs).collect(), rest)
}

/// Whether a row is the query's own song: the query's key names one of the row's artists and
/// the row's title.
fn row_matches_query(query: &str, row: &YtmRow) -> bool {
    names_query(query, &row.artists, &row.title)
}

fn names_query(query: &str, artists: &[String], title: &str) -> bool {
    let query_key = SongIdentity::key(query);
    let artist_hit = artists.iter().any(|artist| artist_in_query(&query_key, artist));
    if !artist_hit {
        return false;
    }
    let artist = artists.first().map(String::as_str);
    let parsed = SongIdentity::parse_title(title, artist);
    let title_hit = |key: &str| key.len() >= 2 && query_key.contains(key);
    title_hit(&parsed.key) || title_hit(&parsed.loose_key) || title_hit(&SongIdentity::key(title))
}

fn artist_in_query(query_key: &str, artist: &str) -> bool {
    let matches = |part: &str| {
        let key = SongIdentity::key(part);
        key.len() >= 2 && query_key.contains(&key)
    };
    if matches(artist) {
        return true;
    }
    let parsed = SongIdentity::parse_artists(artist);
    parsed
        .names
        .iter()
        .chain(parsed.featured.iter())
        .chain(parsed.pieces.iter())
        .any(|part| matches(part))
        || matches(&parsed.display)
}

/// How far apart two rows' lengths may be and still be one recording in the songs catalog's
/// own dedup.
const SAME_RECORDING_WITHIN_SECONDS: i32 = 8;

impl YouTubeSong {
    /// Whether this row is the songs catalog's own row of the catalog row `artist - title`:
    /// a song row covers its catalog twin (the richer duplicate of the same recording — the
    /// video is pinned and the length is the video's own), while a video row covers nothing: a
    /// video and a song never merge, so the catalog row keeps its own place beside them.
    /// Versions keep their own rows (`match_key` is versioned).
    fn covers(&self, artist: &str, title: &str) -> bool {
        self.origin == RowOrigin::Songs
            && SongIdentity::match_key(&self.song.artist, &self.song.title)
                .eq_ignore_ascii_case(&SongIdentity::match_key(artist, title))
    }
}

/// Whether two YouTube Music rows are one recording: the very same upload (the same
/// `videoId`), or — inside the songs catalog alone — a shared ISRC, the same MusicBrainz
/// recording, or the same versioned `match_key` with lengths within
/// [`SAME_RECORDING_WITHIN_SECONDS`] when both are known. Everything else stays apart: a
/// YouTube Music video and a YouTube Music song are two different rows, whatever the same
/// recording's length in each says. Versions stay apart in every catalog: an Extended Mix, a
/// Live take or a radio edit is its own row.
fn same_recording(kept: &YouTubeSong, item: &YouTubeSong) -> bool {
    // The same upload seen from both filters is one row: literally the same video.
    if let (Some(a), Some(b)) = (kept.you_tube_id.as_deref(), item.you_tube_id.as_deref())
        && !a.is_empty()
        && a == b
    {
        return true;
    }
    // Only the songs catalog folds its own duplicates; every other pair is two rows.
    if kept.origin != RowOrigin::Songs || item.origin != RowOrigin::Songs {
        return false;
    }
    // A shared ISRC, or the same MusicBrainz recording.
    if SongIdentity::shares_isrc(kept.song.isrc.as_deref(), item.song.isrc.as_deref()) {
        return true;
    }
    if let (Some(a), Some(b)) = (
        kept.song.music_brainz_recording_id.as_deref(),
        item.song.music_brainz_recording_id.as_deref(),
    ) && !a.is_empty()
        && a.eq_ignore_ascii_case(b)
    {
        return true;
    }
    // The same versioned key, with lengths close enough when both are known.
    let kept_key = SongIdentity::match_key(&kept.song.artist, &kept.song.title);
    let item_key = SongIdentity::match_key(&item.song.artist, &item.song.title);
    if !kept_key.eq_ignore_ascii_case(&item_key) {
        return false;
    }
    match (kept.song.duration, item.song.duration) {
        (Some(a), Some(b)) => (a - b).abs() <= SAME_RECORDING_WITHIN_SECONDS,
        _ => true,
    }
}

/// Folds the duplicate rows: the first of a set of duplicates wins, keeps its video, its
/// length and its catalog's label (a video a row was minted with is never replaced), and
/// takes what it lacks — the ISRC, the MusicBrainz recording, a blank album — from the rows
/// folded into it.
fn dedupe_you_tube_songs(rows: Vec<YouTubeSong>) -> Vec<YouTubeSong> {
    let mut kept: Vec<YouTubeSong> = Vec::new();
    for row in rows {
        match kept.iter_mut().find(|existing| same_recording(existing, &row)) {
            Some(existing) => {
                if existing.you_tube_id.is_none() {
                    existing.you_tube_id = row.you_tube_id;
                }
                if existing.song.duration.is_none() {
                    existing.song.duration = row.song.duration;
                }
                if existing.song.album.is_empty() {
                    existing.song.album = row.song.album.clone();
                }
                if existing.song.isrc.is_none() {
                    existing.song.isrc = row.song.isrc.clone();
                }
                if existing.song.music_brainz_recording_id.is_none() {
                    existing.song.music_brainz_recording_id = row.song.music_brainz_recording_id.clone();
                }
            }
            None => kept.push(row),
        }
    }
    kept
}

/// Who waits for each query's row lookups: album ownership reads its tracklists from the same
/// Deezer budget, so it starts once the song build's rows are looked up.
#[derive(Clone, Default)]
pub struct RowSignals(Arc<Mutex<HashMap<String, watch::Sender<bool>>>>);

impl RowSignals {
    #[allow(
        clippy::disallowed_types,
        clippy::disallowed_methods,
        reason = "a settings or lookup broadcast"
    )]
    fn subscribe(&self, key: &str) -> watch::Receiver<bool> {
        self.0
            .lock()
            .entry(key.to_string())
            .or_insert_with(|| watch::channel(false).0)
            .subscribe()
    }

    fn done(&self, key: &str) {
        if let Some(sender) = self.0.lock().remove(key) {
            sender.send_replace(true);
        }
    }
}

/// Says a build's rows are looked up, when told or, at the latest, when the build ends.
struct RowsDone {
    signals: RowSignals,
    key: String,
}

impl RowsDone {
    fn mark(&self) {
        self.signals.done(&self.key);
    }
}

impl Drop for RowsDone {
    fn drop(&mut self) {
        self.mark();
    }
}

/// The durations pass search did not wait for, then the videoId prewarm, in that order
/// for the reason given in `build`. It runs in background mode, so the songs this
/// build returned stay frozen.
async fn resolve_durations_then_prewarm(metadata: Arc<dyn IMusicMetadataService>, mut songs: Vec<Song>) {
    metadata.resolve_top_durations(&mut songs, true).await;
    metadata.prewarm_you_tube_ids(&songs, 12).await;
}

#[cfg(test)]
#[path = "external_search_service_tests.rs"]
mod tests;
