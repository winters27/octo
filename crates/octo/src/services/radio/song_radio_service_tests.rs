use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::response::Response;
use bytes::Bytes;
use http::{HeaderMap, Method};
use indexmap::IndexMap;
use octo_core::last_fm::SimilarTrack;
use octo_core::last_fm::last_fm_radio_recommendation_service::IgnoreCaseKeys;
use octo_core::last_fm::last_fm_radio_recommendation_service::{RadioRandom, seeded_randomizer};
use octo_core::models::domain::Song;
use octo_core::radio::radio_provider::{
    self, LAST_FM, LISTEN_BRAINZ, OPEN_MUSIC_GRAPH, SOUNDS_ALIKE, YOU_TUBE_MUSIC,
};
use octo_core::radio::{RadioAnswer, RadioMatch, RadioSeed};
use octo_core::settings::{
    AppSettings, LastFmSettings, RadioSourceSettings, ServerMode, ServerSettings, SettingsStore,
    SubsonicSettings,
};
use serde_json::json;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use super::{
    DISCOVERY_RESOLVE_BUDGET, FOLLOW_UPS_KEPT_AT_MOST, FOLLOW_UPS_MADE_AT_ONCE, FOLLOW_UPS_MADE_PER_LISTENER,
    FollowUpAnswer, HEAD_SONGS, Played, SongRadioService, SourceAsk, after_head, look_ahead_count,
};
use crate::controllers::subsonic::route_tests::TestMetadata;
use crate::services::i_download_service::DirectStreamInfo;
use crate::services::last_fm::LastFmRadioTrackResolver;
use crate::services::last_fm::last_fm_radio_track_resolver::LocalLookup;
use crate::services::radio::library_radio::{
    Builder, INDEX_IDLE, IndexRow, LibraryAsk, LibraryIndex, LibraryRadio, Play,
};
use crate::services::radio::open_music_graph_store::OpenMusicGraphStore;
use crate::services::radio::open_music_graph_store::test_support::{
    TestArtistSpec, TestRecordingSpec, build_test_octograph_v1,
};
use crate::services::radio::radio_source::IRadioSource;
use crate::services::radio::radio_source_set::RadioSourceSet;
use crate::services::soulseek::ExternalIdRegistry;
use crate::services::subsonic::SubsonicProxyService;
use crate::services::subsonic::subsonic_proxy_service::{
    LocalUpstream, RawRelayResult, RelayError, RelayResponse,
};
use octo_core::common::dotnet_random::DotnetRandom;
use octo_core::settings::ExplicitFilter;

struct ScriptedSource {
    provider: &'static str,
    tracks: Vec<SimilarTrack>,
    library_songs: Vec<Song>,
    tag_tracks: Vec<SimilarTrack>,
    asked: Arc<AtomicUsize>,
    tag_asked: Arc<AtomicUsize>,
}

#[async_trait]
impl IRadioSource for ScriptedSource {
    fn provider(&self) -> &'static str {
        self.provider
    }

    fn available(&self) -> bool {
        true
    }

    async fn songs_like(
        &self,
        _seed: &RadioSeed,
        count: i32,
        _auth: &IndexMap<String, String>,
    ) -> anyhow::Result<RadioAnswer> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        tokio::task::yield_now().await;
        let cap = count.max(0) as usize;
        Ok(RadioAnswer::new(
            self.provider,
            RadioMatch::Song,
            self.tracks.iter().take(cap).cloned().collect(),
            self.library_songs.iter().take(cap).cloned().collect(),
        ))
    }

    async fn tag(&self, _tag: &str, count: i32) -> anyhow::Result<RadioAnswer> {
        self.tag_asked.fetch_add(1, Ordering::SeqCst);
        let cap = count.max(0) as usize;
        Ok(RadioAnswer::new(
            self.provider,
            RadioMatch::Genre,
            self.tag_tracks.iter().take(cap).cloned().collect(),
            Vec::new(),
        ))
    }
}

enum NavidromeMode {
    Library(HashMap<String, (String, String)>),
    /// [`NavidromeMode::Library`] that also answers a library walk a page at a time, in id
    /// order, and keeps each walk page's query.
    Walked(
        HashMap<String, (String, String)>,
        Arc<parking_lot::Mutex<Vec<HashMap<String, String>>>>,
    ),
    Owned(HashSet<String>),
    AlwaysFail,
    UnreadableMatch,
    SlowMiss(Duration),
}

struct ScriptedNavidrome {
    mode: NavidromeMode,
}

impl Respond for ScriptedNavidrome {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let query: HashMap<String, String> = request.url.query_pairs().into_owned().collect();
        let search = query.get("query").map(String::as_str).unwrap_or("");
        match &self.mode {
            NavidromeMode::Walked(songs, walks)
                if request.url.path().contains("search3") && search == "\"\"" =>
            {
                walks.lock().push(query.clone());
                let number = |name: &str| {
                    query
                        .get(name)
                        .and_then(|value| value.parse::<usize>().ok())
                        .unwrap_or(0)
                };
                let mut ids: Vec<&String> = songs.keys().collect();
                ids.sort();
                let page: Vec<serde_json::Value> = ids
                    .into_iter()
                    .skip(number("songOffset"))
                    .take(number("songCount"))
                    .map(|id| {
                        let (artist, title) = &songs[id];
                        json!({ "id": id, "artist": artist, "title": title, "album": format!("{artist} Album"), "duration": 200 })
                    })
                    .collect();
                let body = json!({
                    "subsonic-response": { "status": "ok", "version": "1.16.1", "searchResult3": { "song": page } }
                });
                ResponseTemplate::new(200).set_body_raw(body.to_string(), "application/json")
            }
            NavidromeMode::Library(songs) | NavidromeMode::Walked(songs, _) => {
                let id = query.get("id").map(String::as_str).unwrap_or("");
                let body = match songs.get(id).filter(|_| request.url.path().contains("getSong")) {
                    Some((artist, title)) => json!({
                        "subsonic-response": {
                            "status": "ok",
                            "version": "1.16.1",
                            "song": { "id": id, "artist": artist, "title": title, "album": "Album", "duration": 200 }
                        }
                    }),
                    None => json!({
                        "subsonic-response": { "status": "ok", "version": "1.16.1", "searchResult3": {} }
                    }),
                };
                ResponseTemplate::new(200).set_body_raw(body.to_string(), "application/json")
            }
            NavidromeMode::AlwaysFail => ResponseTemplate::new(500),
            NavidromeMode::UnreadableMatch => {
                // Fractional duration fails library_song() so local_copy returns Some(None),
                // which try_find_local_match_checked maps to LocalLookup::Failed.
                let mut parts = search.splitn(2, ' ');
                let artist = parts.next().unwrap_or("Artist");
                let title = parts.next().unwrap_or("Title");
                let body = json!({
                    "subsonic-response": {
                        "status": "ok",
                        "version": "1.16.1",
                        "searchResult3": {
                            "song": [{
                                "id": "bad-row",
                                "artist": artist,
                                "title": title,
                                "duration": 200.5
                            }]
                        }
                    }
                });
                ResponseTemplate::new(200).set_body_raw(body.to_string(), "application/json")
            }
            NavidromeMode::SlowMiss(delay) => {
                let body = json!({
                    "subsonic-response": {
                        "status": "ok",
                        "version": "1.16.1",
                        "searchResult3": {}
                    }
                });
                ResponseTemplate::new(200)
                    .set_delay(*delay)
                    .set_body_raw(body.to_string(), "application/json")
            }
            NavidromeMode::Owned(owned) => {
                let mut songs = Vec::new();
                for key in owned {
                    if let Some((artist, title)) = key.split_once('|')
                        && search.eq_ignore_ascii_case(&format!("{artist} {title}"))
                    {
                        songs.push(json!({
                            "id": format!("lib-{artist}-{title}"),
                            "artist": artist,
                            "title": title,
                            "album": "Owned",
                            "duration": 180
                        }));
                        break;
                    }
                }
                let body = json!({
                    "subsonic-response": {
                        "status": "ok",
                        "version": "1.16.1",
                        "searchResult3": { "song": songs }
                    }
                });
                ResponseTemplate::new(200).set_body_raw(body.to_string(), "application/json")
            }
        }
    }
}

async fn harness(
    mode: NavidromeMode,
    sources: Vec<Arc<dyn IRadioSource>>,
) -> (
    MockServer,
    SongRadioService,
    LastFmRadioTrackResolver,
    Arc<AtomicUsize>,
) {
    let server = MockServer::builder().start().await;
    Mock::given(any())
        .respond_with(ScriptedNavidrome { mode })
        .mount(&server)
        .await;
    let settings = Arc::new(SettingsStore::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            url: Some(server.uri()),
            ..Default::default()
        },
        last_fm: LastFmSettings {
            api_key: "key".into(),
            enable_radio: true,
            ..Default::default()
        },
        radio_sources: RadioSourceSettings {
            sounds_alike: true,
            ..Default::default()
        },
        ..Default::default()
    }));
    let source_set = Arc::new(RadioSourceSet::new(sources, Arc::clone(&settings), None));
    source_set.set_source_timeout(Duration::from_secs(3600));
    let service = SongRadioService::new(source_set, Arc::clone(&settings), None, None);

    let mint_calls = Arc::new(AtomicUsize::new(0));
    let mint_counter = Arc::clone(&mint_calls);
    let metadata = Arc::new(TestMetadata::answering(move |artist, title, _| {
        mint_counter.fetch_add(1, Ordering::SeqCst);
        vec![Song {
            id: format!("ext-{artist}-{title}"),
            artist: artist.into(),
            title: title.into(),
            is_local: false,
            ..Default::default()
        }]
    }));
    let resolver = LastFmRadioTrackResolver::new(
        SubsonicProxyService::new(settings),
        metadata,
        Arc::new(ExternalIdRegistry::in_memory()),
    );
    (server, service, resolver, mint_calls)
}

fn seed_with_genre(genre: &str) -> RadioSeed {
    RadioSeed {
        artist: "Seed Artist".into(),
        title: "Seed Song".into(),
        duration: Some(200),
        library_song: Some(Song {
            id: "seed-1".into(),
            artist: "Seed Artist".into(),
            title: "Seed Song".into(),
            genre: Some(genre.into()),
            is_local: true,
            ..Default::default()
        }),
        you_tube_id: None,
    }
}

fn make_tracks(prefix: &str, range: std::ops::RangeInclusive<usize>) -> Vec<SimilarTrack> {
    range
        .map(|i| {
            SimilarTrack::new(
                format!("{prefix}Artist{i}"),
                format!("{prefix}Title{i}"),
                0.99 - (i as f64) * 0.002,
            )
        })
        .collect()
}

fn owned_keys(prefix: &str, range: std::ops::RangeInclusive<usize>) -> HashSet<String> {
    range
        .map(|i| format!("{prefix}Artist{i}|{prefix}Title{i}"))
        .collect()
}

// Pure Library (octoDiscovery=0) returns local-only songs and never mints externals.
#[tokio::test]
async fn discovery_zero_returns_only_local_songs_and_mints_zero_externals() {
    let catalog: Arc<dyn IRadioSource> = Arc::new(ScriptedSource {
        provider: LAST_FM,
        tracks: make_tracks("Mix", 1..=40),
        library_songs: Vec::new(),
        tag_tracks: Vec::new(),
        asked: Arc::new(AtomicUsize::new(0)),
        tag_asked: Arc::new(AtomicUsize::new(0)),
    });
    let (_server, service, resolver, mint_calls) =
        harness(NavidromeMode::Owned(owned_keys("Mix", 1..=20)), vec![catalog]).await;

    let songs = service
        .build(
            &seed_with_genre("Electronic"),
            20,
            Some("alice"),
            &IndexMap::new(),
            &IgnoreCaseKeys::default(),
            &resolver,
            true,
            Some(0),
        )
        .await;

    assert!(!songs.is_empty());
    assert!(
        songs.iter().all(|song| song.is_local),
        "all songs must be local: {songs:?}"
    );
    assert_eq!(
        mint_calls.load(Ordering::SeqCst),
        0,
        "discovery=0 must never mint externals"
    );
}

// Pure All New (octoDiscovery=100) excludes SoundsAlike, returns zero local songs,
// and expands via tag_all when initial pool is heavily owned.
#[tokio::test]
async fn discovery_hundred_excludes_sounds_alike_and_expands_via_tag_all() {
    let sounds_alike_asked = Arc::new(AtomicUsize::new(0));
    let tag_asked = Arc::new(AtomicUsize::new(0));

    let catalog: Arc<dyn IRadioSource> = Arc::new(ScriptedSource {
        provider: LAST_FM,
        tracks: make_tracks("Init", 1..=150),
        library_songs: Vec::new(),
        tag_tracks: make_tracks("Tag", 1..=60),
        asked: Arc::new(AtomicUsize::new(0)),
        tag_asked: Arc::clone(&tag_asked),
    });
    let sounds_alike: Arc<dyn IRadioSource> = Arc::new(ScriptedSource {
        provider: SOUNDS_ALIKE,
        tracks: Vec::new(),
        library_songs: (1..=50)
            .map(|i| Song {
                id: format!("sa-{i}"),
                artist: format!("SA {i}"),
                title: format!("Local {i}"),
                is_local: true,
                ..Default::default()
            })
            .collect(),
        tag_tracks: Vec::new(),
        asked: Arc::clone(&sounds_alike_asked),
        tag_asked: Arc::new(AtomicUsize::new(0)),
    });
    let (_server, service, resolver, _) = harness(
        NavidromeMode::Owned(owned_keys("Init", 1..=140)),
        vec![catalog, sounds_alike],
    )
    .await;

    let songs = service
        .build(
            &seed_with_genre("Trip-Hop"),
            30,
            Some("alice"),
            &IndexMap::new(),
            &IgnoreCaseKeys::default(),
            &resolver,
            true,
            Some(100),
        )
        .await;

    assert_eq!(
        sounds_alike_asked.load(Ordering::SeqCst),
        0,
        "SoundsAlike must not be asked at 100%"
    );
    assert_eq!(
        tag_asked.load(Ordering::SeqCst),
        1,
        "tag_all should expand once when initial outside pool is short"
    );
    assert_eq!(songs.len(), 30);
    assert!(
        songs.iter().all(|song| !song.is_local),
        "100% must return zero local songs"
    );
}

// High discovery (octoDiscovery=75) hits >= 75% outside supply even when top 73%+ are
// owned and SoundsAlike returns 100 local songs.
#[tokio::test]
async fn discovery_seventy_five_meets_outside_quota_under_heavy_ownership() {
    let catalog: Arc<dyn IRadioSource> = Arc::new(ScriptedSource {
        provider: LAST_FM,
        tracks: make_tracks("Big", 1..=150),
        library_songs: Vec::new(),
        tag_tracks: make_tracks("Extra", 1..=40),
        asked: Arc::new(AtomicUsize::new(0)),
        tag_asked: Arc::new(AtomicUsize::new(0)),
    });
    let sounds_alike: Arc<dyn IRadioSource> = Arc::new(ScriptedSource {
        provider: SOUNDS_ALIKE,
        tracks: Vec::new(),
        library_songs: (1..=100)
            .map(|i| Song {
                id: format!("sa-{i}"),
                artist: format!("SA {i}"),
                title: format!("Local {i}"),
                is_local: true,
                ..Default::default()
            })
            .collect(),
        tag_tracks: Vec::new(),
        asked: Arc::new(AtomicUsize::new(0)),
        tag_asked: Arc::new(AtomicUsize::new(0)),
    });
    let (_server, service, resolver, _) = harness(
        NavidromeMode::Owned(owned_keys("Big", 1..=110)),
        vec![catalog, sounds_alike],
    )
    .await;

    let songs = service
        .build(
            &seed_with_genre("Synthwave"),
            40,
            Some("alice"),
            &IndexMap::new(),
            &IgnoreCaseKeys::default(),
            &resolver,
            true,
            Some(75),
        )
        .await;

    let outside = songs.iter().filter(|song| !song.is_local).count();
    assert_eq!(songs.len(), 40);
    assert!(
        outside >= 30,
        "expected >= 30 outside songs (75% of 40), got {outside}"
    );
}

// LocalLookup fails closed at 100% on both Navidrome HTTP failure and unreadable rows.
#[tokio::test]
async fn discovery_hundred_fails_closed_on_lookup_failure_and_unreadable_row() {
    for mode in [NavidromeMode::AlwaysFail, NavidromeMode::UnreadableMatch] {
        let catalog: Arc<dyn IRadioSource> = Arc::new(ScriptedSource {
            provider: LAST_FM,
            tracks: make_tracks("Fail", 1..=10),
            library_songs: Vec::new(),
            tag_tracks: Vec::new(),
            asked: Arc::new(AtomicUsize::new(0)),
            tag_asked: Arc::new(AtomicUsize::new(0)),
        });
        let (_server, service, resolver, mint_calls) = harness(mode, vec![catalog]).await;

        let songs = service
            .build(
                &seed_with_genre("Ambient"),
                10,
                Some("alice"),
                &IndexMap::new(),
                &IgnoreCaseKeys::default(),
                &resolver,
                true,
                Some(100),
            )
            .await;

        assert!(
            songs.is_empty(),
            "lookup failure must fail closed at 100%: {songs:?}"
        );
        assert_eq!(
            mint_calls.load(Ordering::SeqCst),
            0,
            "must not mint external placeholders on lookup failure"
        );
    }
}

// Injectable soft budget caps slow resolution cleanly without hanging.
#[tokio::test]
async fn discovery_soft_budget_caps_slow_resolution_and_returns_promptly() {
    let catalog: Arc<dyn IRadioSource> = Arc::new(ScriptedSource {
        provider: LAST_FM,
        tracks: make_tracks("Slow", 1..=80),
        library_songs: Vec::new(),
        tag_tracks: Vec::new(),
        asked: Arc::new(AtomicUsize::new(0)),
        tag_asked: Arc::new(AtomicUsize::new(0)),
    });
    let (_server, service, resolver, _) =
        harness(NavidromeMode::SlowMiss(Duration::from_millis(70)), vec![catalog]).await;
    service.set_resolve_budget(Duration::from_millis(120));

    let started = Instant::now();
    let songs = service
        .build(
            &seed_with_genre("Ambient"),
            50,
            Some("alice"),
            &IndexMap::new(),
            &IgnoreCaseKeys::default(),
            &resolver,
            true,
            Some(100),
        )
        .await;
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_millis(900),
        "expected soft budget exit, took {elapsed:?}"
    );
    assert!(
        !songs.is_empty(),
        "first batch should resolve before soft budget expires"
    );
    assert!(
        songs.len() < 50,
        "soft budget should stop before resolving all 50 songs, got {}",
        songs.len()
    );
}

/// A source over the network that answers only once the test lets it through its gate.
struct GatedSource {
    provider: &'static str,
    tracks: Vec<SimilarTrack>,
    gate: Arc<tokio::sync::Semaphore>,
    asked: Arc<AtomicUsize>,
}

#[async_trait]
impl IRadioSource for GatedSource {
    fn provider(&self) -> &'static str {
        self.provider
    }

    fn available(&self) -> bool {
        true
    }

    async fn songs_like(
        &self,
        _seed: &RadioSeed,
        count: i32,
        _auth: &IndexMap<String, String>,
    ) -> anyhow::Result<RadioAnswer> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        self.gate.acquire().await?.forget();
        Ok(RadioAnswer::new(
            self.provider,
            RadioMatch::Song,
            self.tracks.iter().take(count.max(0) as usize).cloned().collect(),
            Vec::new(),
        ))
    }
}

/// A source that answers from this server's own data, as the music graph does.
struct OwnDataSource {
    tracks: Vec<SimilarTrack>,
}

#[async_trait]
impl IRadioSource for OwnDataSource {
    fn provider(&self) -> &'static str {
        OPEN_MUSIC_GRAPH
    }

    fn available(&self) -> bool {
        true
    }

    fn local(&self) -> bool {
        true
    }

    async fn songs_like(
        &self,
        _seed: &RadioSeed,
        count: i32,
        _auth: &IndexMap<String, String>,
    ) -> anyhow::Result<RadioAnswer> {
        Ok(RadioAnswer::new(
            OPEN_MUSIC_GRAPH,
            RadioMatch::Song,
            self.tracks.iter().take(count.max(0) as usize).cloned().collect(),
            Vec::new(),
        ))
    }
}

fn two_part_sources(
    graph: std::ops::RangeInclusive<usize>,
    gate: &Arc<tokio::sync::Semaphore>,
) -> (Vec<Arc<dyn IRadioSource>>, Arc<AtomicUsize>) {
    let asked = Arc::new(AtomicUsize::new(0));
    let sources: Vec<Arc<dyn IRadioSource>> = vec![
        Arc::new(GatedSource {
            provider: LAST_FM,
            tracks: make_tracks("Net", 1..=40),
            gate: Arc::clone(gate),
            asked: Arc::clone(&asked),
        }),
        Arc::new(OwnDataSource {
            tracks: make_tracks("Graph", graph),
        }),
    ];
    (sources, asked)
}

fn asked_for(seed: RadioSeed, resolver: &LastFmRadioTrackResolver, count: i32) -> SourceAsk {
    SourceAsk {
        seed,
        count,
        listener: Some("alice".into()),
        auth: IndexMap::new(),
        bans: IgnoreCaseKeys::default(),
        resolver: resolver.clone(),
        client_order: true,
        discovery_target: None,
    }
}

/// [`asked_for`] by `listener`.
fn asked_by(listener: &str, seed: RadioSeed, resolver: &LastFmRadioTrackResolver) -> SourceAsk {
    SourceAsk {
        listener: Some(listener.into()),
        ..asked_for(seed, resolver, 30)
    }
}

fn plain_seed() -> RadioSeed {
    RadioSeed::new("Seed Artist", "Seed Song", Some(200), None)
}

fn keys(songs: &[Song]) -> Vec<String> {
    songs
        .iter()
        .map(|song| format!("{}|{}", song.artist, song.title))
        .collect()
}

#[tokio::test]
async fn a_two_part_radio_starts_on_its_own_data_and_the_rest_blends_in_every_source() {
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let (sources, asked) = two_part_sources(1..=40, &gate);
    let (_server, service, resolver, _) =
        harness(NavidromeMode::Owned(owned_keys("Graph", 1..=4)), sources).await;
    let service = Arc::new(service);

    let (head, token) = tokio::time::timeout(
        Duration::from_secs(60),
        service.start(asked_for(plain_seed(), &resolver, 30)),
    )
    .await
    .expect("the first part never waits for the gated source");

    let graph = radio_provider::display_name(Some(OPEN_MUSIC_GRAPH));
    let last_fm = radio_provider::display_name(Some(LAST_FM));
    assert_eq!(head.len(), HEAD_SONGS as usize);
    assert!(
        head.iter().all(|song| song.suggested_by.as_deref() == graph),
        "{head:?}"
    );
    assert_eq!(
        asked.load(Ordering::SeqCst),
        1,
        "the slow source was asked at once"
    );
    let token = token.expect("a follow-up token");

    gate.add_permits(1);
    let FollowUpAnswer::Rest(rest) = service.follow_up(&token, Some("alice")).await else {
        panic!("the rest of the radio");
    };
    assert!(
        rest.iter().any(|song| song.suggested_by.as_deref() == last_fm),
        "the slow source's songs blend into the rest: {rest:?}"
    );
    assert_eq!(head.len() + rest.len(), 30);

    let open = Arc::new(tokio::sync::Semaphore::new(1));
    let (sources, _) = two_part_sources(1..=40, &open);
    let (_server, whole, resolver, _) =
        harness(NavidromeMode::Owned(owned_keys("Graph", 1..=4)), sources).await;
    let full = whole
        .build(
            &plain_seed(),
            30,
            Some("alice"),
            &IndexMap::new(),
            &IgnoreCaseKeys::default(),
            &resolver,
            true,
            None,
        )
        .await;
    let sent: HashSet<String> = keys(&head).into_iter().collect();
    assert!(keys(&rest).iter().all(|key| !sent.contains(key)));
    assert_eq!(keys(&rest), keys(&after_head(&head, full, 30)));
}

#[tokio::test]
async fn a_two_part_radio_waits_for_every_source_when_its_own_data_does_not_know_the_song() {
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let (sources, slow_asked) = two_part_sources(1..=3, &gate);
    let (_server, service, resolver, _) = harness(NavidromeMode::Owned(HashSet::new()), sources).await;
    let service = Arc::new(service);

    let started = tokio::spawn({
        let service = Arc::clone(&service);
        let asked = asked_for(seed_with_genre("Electronic"), &resolver, 20);
        async move { service.start(asked).await }
    });
    tokio::time::timeout(Duration::from_secs(60), async {
        while slow_asked.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the slow source is asked");
    gate.add_permits(1);
    let (songs, token) = started.await.expect("the radio ends");

    assert!(token.is_none());
    let last_fm = radio_provider::display_name(Some(LAST_FM));
    assert!(
        songs.iter().any(|song| song.suggested_by.as_deref() == last_fm),
        "{songs:?}"
    );
}

/// The music graph when it knows only the seed's artist: songs of artists like them.
struct ArtistOnlySource {
    tracks: Vec<SimilarTrack>,
}

#[async_trait]
impl IRadioSource for ArtistOnlySource {
    fn provider(&self) -> &'static str {
        OPEN_MUSIC_GRAPH
    }

    fn available(&self) -> bool {
        true
    }

    fn local(&self) -> bool {
        true
    }

    async fn songs_like(
        &self,
        _seed: &RadioSeed,
        count: i32,
        _auth: &IndexMap<String, String>,
    ) -> anyhow::Result<RadioAnswer> {
        Ok(RadioAnswer::new(
            OPEN_MUSIC_GRAPH,
            RadioMatch::ArtistsTrusted,
            self.tracks.iter().take(count.max(0) as usize).cloned().collect(),
            Vec::new(),
        ))
    }
}

#[tokio::test]
async fn a_two_part_radio_from_an_outside_song_waits_for_every_source_when_only_its_artist_is_known() {
    let sources: Vec<Arc<dyn IRadioSource>> = vec![
        scripted(LAST_FM, make_tracks("Net", 1..=40), Vec::new()),
        Arc::new(ArtistOnlySource {
            tracks: make_tracks("Graph", 1..=40),
        }),
    ];
    let (_server, service, resolver, _) = harness(NavidromeMode::Owned(HashSet::new()), sources).await;
    let service = Arc::new(service);

    let (songs, token) = service.start(asked_for(plain_seed(), &resolver, 30)).await;

    assert!(token.is_none(), "the whole radio, nothing to follow");
    let last_fm = radio_provider::display_name(Some(LAST_FM));
    assert!(
        songs
            .iter()
            .take(HEAD_SONGS as usize)
            .all(|song| song.suggested_by.as_deref() == last_fm),
        "the songs like this very song come first: {songs:?}"
    );
}

fn rest_of(answer: FollowUpAnswer) -> Option<Vec<String>> {
    match answer {
        FollowUpAnswer::Rest(songs) => Some(keys(&songs)),
        FollowUpAnswer::Gone | FollowUpAnswer::Late => None,
    }
}

#[tokio::test]
async fn a_follow_up_is_kept_for_its_listener_alone_until_it_is_dropped() {
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let (sources, _) = two_part_sources(1..=40, &gate);
    let (_server, service, resolver, _) = harness(NavidromeMode::Owned(HashSet::new()), sources).await;
    let service = Arc::new(service);
    let (_, token) = service.start(asked_for(plain_seed(), &resolver, 30)).await;
    let token = token.expect("a follow-up token");
    gate.add_permits(1);

    assert!(matches!(
        service.follow_up(&token, Some("bob")).await,
        FollowUpAnswer::Gone
    ));
    assert!(matches!(
        service.follow_up(&token, None).await,
        FollowUpAnswer::Gone
    ));
    assert!(matches!(
        service.follow_up("not-a-token", Some("alice")).await,
        FollowUpAnswer::Gone
    ));
    let first = rest_of(service.follow_up(&token, Some("alice")).await).expect("the rest");
    let again = rest_of(service.follow_up(&token, Some("alice")).await).expect("the rest again");
    assert!(!first.is_empty());
    assert_eq!(first, again);
}

#[tokio::test]
async fn a_follow_up_waits_as_long_as_its_rest_can_take() {
    let (_server, service, _, _) = harness(NavidromeMode::Owned(HashSet::new()), Vec::new()).await;
    service.sources().set_source_timeout(Duration::from_secs(2));
    service.set_resolve_budget(Duration::from_secs(1));
    assert_eq!(service.follow_up_wait(), Duration::from_secs(10));
}

#[tokio::test]
async fn a_rest_not_ready_in_time_is_late_and_can_be_asked_for_again() {
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let (sources, asked) = two_part_sources(1..=40, &gate);
    let (_server, service, resolver, _) = harness(NavidromeMode::Owned(HashSet::new()), sources).await;
    let service = Arc::new(service);
    let (_, token) = service.start(asked_for(plain_seed(), &resolver, 30)).await;
    let token = token.expect("a follow-up token");
    assert_eq!(asked.load(Ordering::SeqCst), 1);

    service.sources().set_source_timeout(Duration::ZERO);
    tokio::time::pause();
    assert!(matches!(
        service.follow_up(&token, Some("alice")).await,
        FollowUpAnswer::Late
    ));
    tokio::time::resume();
    service.sources().set_source_timeout(Duration::from_secs(3600));

    gate.add_permits(1);
    assert!(rest_of(service.follow_up(&token, Some("alice")).await).is_some());
}

#[test]
fn the_rest_never_opens_with_the_artist_the_first_part_closed_on() {
    let song = |artist: &str, title: &str| Song {
        id: format!("{artist}-{title}"),
        artist: artist.into(),
        title: title.into(),
        ..Default::default()
    };
    let head = vec![song("A", "1"), song("B", "2")];
    let full = vec![
        song("A", "1"),
        song("B", "2"),
        song("B", "3"),
        song("C", "4"),
        song("D", "5"),
    ];
    let rest = after_head(&head, full, 5);
    assert_eq!(rest.len(), 3);
    assert_ne!(rest[0].artist, "B", "{rest:?}");
}

/// A song by one artist, its title its id.
fn titled(title: &str) -> Song {
    Song {
        id: title.into(),
        artist: "An Artist".into(),
        title: title.into(),
        ..Default::default()
    }
}

// Titles that share their words but not their recording each play, in one radio and across its
// two parts; a remaster or a featured credit makes no other song.
#[test]
fn a_radio_keeps_remixes_takes_and_movements_apart() {
    for (one, other, apart) in [
        (
            "Bad Romance (Chew Fu Remix)",
            "Bad Romance (Skrillex Remix)",
            true,
        ),
        ("Sonata No. 14 (Adagio)", "Sonata No. 14 (Presto)", true),
        ("1. Allegro", "3. Allegro", true),
        ("Interlude (Alpha)", "Interlude (Beta)", true),
        ("Song (Alternate Take)", "Song", true),
        ("Song (Live)", "Song", true),
        ("Song (Acoustic)", "Song", true),
        ("Song (2011 Remaster)", "Song", false),
        ("Song (feat. Guest)", "Song", false),
    ] {
        let mut played = Played::after(&RadioSeed::new("An Artist", one, None, None));
        assert!(!played.take(&titled(one)), "{one}");
        assert_eq!(played.take(&titled(other)), apart, "{one} / {other}");
        let rest = after_head(&[titled(one)], vec![titled(one), titled(other)], 10);
        assert_eq!(rest.len(), usize::from(apart), "{one} / {other}");
    }
}

/// The search3 queries the library was asked, in order.
async fn searches(server: &MockServer) -> Vec<String> {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|request| request.url.path().contains("search3"))
        .map(|request| {
            request
                .url
                .query_pairs()
                .find(|(name, _)| name == "query")
                .map(|(_, value)| value.into_owned())
                .unwrap_or_default()
        })
        .collect()
}

async fn until_searched(server: &MockServer) {
    tokio::time::timeout(Duration::from_secs(60), async {
        while searches(server).await.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("library lookups start while a source is still on its way");
}

#[tokio::test]
async fn a_radio_looks_its_songs_up_while_a_source_is_on_its_way_and_each_once() {
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let (sources, _) = two_part_sources(1..=40, &gate);
    let (server, service, resolver, _) =
        harness(NavidromeMode::Owned(owned_keys("Graph", 1..=4)), sources).await;
    let service = Arc::new(service);
    let building = tokio::spawn({
        let service = Arc::clone(&service);
        async move {
            service
                .build(
                    &plain_seed(),
                    30,
                    Some("alice"),
                    &IndexMap::new(),
                    &IgnoreCaseKeys::default(),
                    &resolver,
                    true,
                    None,
                )
                .await
        }
    });
    until_searched(&server).await;
    gate.add_permits(1);
    let songs = building.await.expect("the radio ends");

    let last_fm = radio_provider::display_name(Some(LAST_FM));
    assert!(
        songs.iter().any(|song| song.suggested_by.as_deref() == last_fm),
        "the held source answered and blended in: {songs:?}"
    );
    let asked = searches(&server).await;
    let once: HashSet<&String> = asked.iter().collect();
    assert_eq!(once.len(), asked.len(), "each song is looked up once: {asked:?}");
}

#[tokio::test]
async fn a_radio_looks_ahead_no_further_than_it_resolves() {
    let gates: Vec<Arc<tokio::sync::Semaphore>> =
        (0..3).map(|_| Arc::new(tokio::sync::Semaphore::new(0))).collect();
    let asked = Arc::new(AtomicUsize::new(0));
    let mut sources: Vec<Arc<dyn IRadioSource>> = vec![Arc::new(OwnDataSource {
        tracks: make_tracks("Graph", 1..=200),
    })];
    for ((provider, prefix), gate) in [(LAST_FM, "A"), (YOU_TUBE_MUSIC, "B"), (LISTEN_BRAINZ, "C")]
        .into_iter()
        .zip(&gates)
    {
        sources.push(Arc::new(GatedSource {
            provider,
            tracks: make_tracks(prefix, 1..=200),
            gate: Arc::clone(gate),
            asked: Arc::clone(&asked),
        }));
    }
    let (server, service, resolver, _) = harness(NavidromeMode::Owned(HashSet::new()), sources).await;
    let service = Arc::new(service);
    let request = SourceAsk {
        resolver: resolver.remembering(),
        ..asked_for(plain_seed(), &resolver, 100)
    };
    let looking = tokio::spawn({
        let service = Arc::clone(&service);
        async move {
            let mut ask = service.start_asking(&request);
            service.look_ahead(&mut ask, &request).await.len()
        }
    });
    until_searched(&server).await;
    for gate in &gates {
        gate.add_permits(1);
    }
    let started = looking.await.expect("the look-ahead ends");

    assert!(started > 0);
    assert!(
        started <= look_ahead_count(100, None),
        "{started} lookups started ahead for a radio that resolves {}",
        look_ahead_count(100, None)
    );
}

#[tokio::test]
async fn a_library_lookup_that_failed_is_made_again() {
    let (server, _service, resolver, _) = harness(NavidromeMode::AlwaysFail, Vec::new()).await;
    let remembering = resolver.remembering();
    let auth = IndexMap::new();
    for _ in 0..2 {
        assert!(matches!(
            remembering
                .try_find_local_match_checked("MixArtist1", "MixTitle1", &auth)
                .await,
            LocalLookup::Failed
        ));
    }
    assert_eq!(searches(&server).await.len(), 2);
}

/// A source that answers at once with the tracks it was given, and its genre's songs.
fn scripted(
    provider: &'static str,
    tracks: Vec<SimilarTrack>,
    tag_tracks: Vec<SimilarTrack>,
) -> Arc<dyn IRadioSource> {
    Arc::new(ScriptedSource {
        provider,
        tracks,
        library_songs: Vec::new(),
        tag_tracks,
        asked: Arc::new(AtomicUsize::new(0)),
        tag_asked: Arc::new(AtomicUsize::new(0)),
    })
}

#[tokio::test]
async fn a_radio_read_as_its_answers_arrive_is_the_radio_made_after_every_answer() {
    let full = || -> Vec<Arc<dyn IRadioSource>> {
        vec![
            scripted(LAST_FM, make_tracks("Net", 1..=60), make_tracks("Tag", 1..=30)),
            scripted(YOU_TUBE_MUSIC, make_tracks("Tube", 1..=60), Vec::new()),
            Arc::new(OwnDataSource {
                tracks: make_tracks("Graph", 1..=60),
            }),
        ]
    };
    let thin = || -> Vec<Arc<dyn IRadioSource>> {
        vec![
            Arc::new(OwnDataSource {
                tracks: make_tracks("Graph", 1..=3),
            }),
            scripted(LAST_FM, make_tracks("Net", 1..=3), make_tracks("Tag", 1..=30)),
        ]
    };
    let artist_seed = RadioSeed::new("Seed Artist", "", None, None);
    let cases: Vec<(&str, RadioSeed, Option<i32>, Vec<Arc<dyn IRadioSource>>)> = vec![
        ("song, no discovery", plain_seed(), None, full()),
        ("song, discovery 0", plain_seed(), Some(0), full()),
        ("song, discovery 50", plain_seed(), Some(50), full()),
        ("song, discovery 100", plain_seed(), Some(100), full()),
        ("artist", artist_seed, None, full()),
        ("library-led", seed_with_genre("Electronic"), None, thin()),
    ];
    let mut owned = owned_keys("Graph", 1..=12);
    owned.extend(owned_keys("Net", 5..=15));
    owned.extend(owned_keys("Tag", 1..=4));
    for (label, seed, discovery, sources) in cases {
        let (_server, service, resolver, _) = harness(NavidromeMode::Owned(owned.clone()), sources).await;
        service.set_randomizer(seeded_randomizer(7));
        for client_order in [true, false] {
            let now = service
                .build(
                    &seed,
                    30,
                    Some("alice"),
                    &IndexMap::new(),
                    &IgnoreCaseKeys::default(),
                    &resolver,
                    client_order,
                    discovery,
                )
                .await;
            let before = service
                .build_waiting_for_all(&SourceAsk {
                    client_order,
                    discovery_target: discovery,
                    ..asked_for(seed.clone(), &resolver, 30)
                })
                .await;
            assert!(!now.is_empty(), "{label}");
            assert_eq!(keys(&now), keys(&before), "{label}, client order {client_order}");
        }
    }
}

/// A gated source that counts its asks still waiting: an ask whose radio was dropped is dropped
/// with it.
struct CountedGate {
    gate: Arc<tokio::sync::Semaphore>,
    waiting: Arc<AtomicUsize>,
}

struct Waiting(Arc<AtomicUsize>);

impl Drop for Waiting {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[async_trait]
impl IRadioSource for CountedGate {
    fn provider(&self) -> &'static str {
        LAST_FM
    }

    fn available(&self) -> bool {
        true
    }

    async fn songs_like(
        &self,
        _seed: &RadioSeed,
        _count: i32,
        _auth: &IndexMap<String, String>,
    ) -> anyhow::Result<RadioAnswer> {
        self.waiting.fetch_add(1, Ordering::SeqCst);
        let _waiting = Waiting(Arc::clone(&self.waiting));
        self.gate.acquire().await?.forget();
        Ok(RadioAnswer::nothing(LAST_FM))
    }
}

async fn settle(waiting: &AtomicUsize, expected: usize) {
    tokio::time::timeout(Duration::from_secs(60), async {
        while waiting.load(Ordering::SeqCst) != expected {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the dropped radios' asks end");
}

#[tokio::test]
async fn two_part_radios_kept_for_a_follow_up_are_capped_oldest_first() {
    let open = Arc::new(tokio::sync::Semaphore::new(1_000));
    let (sources, _) = two_part_sources(1..=40, &open);
    let (_server, service, resolver, _) =
        harness(NavidromeMode::Owned(owned_keys("Graph", 1..=40)), sources).await;
    let service = Arc::new(service);

    let mut tokens = Vec::new();
    for _ in 0..FOLLOW_UPS_KEPT_AT_MOST + 2 {
        let (head, token) = service.start(asked_for(plain_seed(), &resolver, 30)).await;
        assert!(!head.is_empty());
        let token = token.expect("a follow-up token");
        assert!(rest_of(service.follow_up(&token, Some("alice")).await).is_some());
        tokens.push(token);
    }

    assert_eq!(service.follow_ups_kept(), FOLLOW_UPS_KEPT_AT_MOST);
    for (token, kept) in [(&tokens[1], false), (&tokens[2], true)] {
        let rest = rest_of(service.follow_up(token, Some("alice")).await);
        assert_eq!(rest.is_some(), kept, "the oldest went first");
    }
}

#[tokio::test]
async fn rests_past_the_memory_kept_for_them_are_dropped_oldest_first() {
    let open = Arc::new(tokio::sync::Semaphore::new(10));
    let (sources, _) = two_part_sources(1..=40, &open);
    let (_server, service, resolver, _) =
        harness(NavidromeMode::Owned(owned_keys("Graph", 1..=40)), sources).await;
    let service = Arc::new(service);
    let radio = || async {
        let (_, token) = service.start(asked_for(plain_seed(), &resolver, 30)).await;
        let token = token.expect("a follow-up token");
        let rest = rest_of(service.follow_up(&token, Some("alice")).await).expect("the rest");
        assert!(!rest.is_empty());
        token
    };

    let oldest = radio().await;
    let one = service.follow_up_bytes();
    assert!(
        one > 20 * size_of::<Song>(),
        "a rest of 20 songs holds {one} bytes"
    );
    service.set_follow_up_bytes_at_most(one * 5 / 2);
    let second = radio().await;
    let third = radio().await;

    assert_eq!(service.follow_ups_kept(), 2);
    assert!(service.follow_up_bytes() <= one * 5 / 2);
    assert!(rest_of(service.follow_up(&oldest, Some("alice")).await).is_none());
    assert!(rest_of(service.follow_up(&second, Some("alice")).await).is_some());
    assert!(rest_of(service.follow_up(&third, Some("alice")).await).is_some());

    service.set_follow_up_bytes_at_most(1);
    let alone = radio().await;
    assert_eq!(service.follow_ups_kept(), 1);
    assert!(rest_of(service.follow_up(&alone, Some("alice")).await).is_some());
}

#[tokio::test]
async fn a_two_part_radio_nobody_follows_up_expires_and_stops() {
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let waiting = Arc::new(AtomicUsize::new(0));
    let sources: Vec<Arc<dyn IRadioSource>> = vec![
        Arc::new(CountedGate {
            gate: Arc::clone(&gate),
            waiting: Arc::clone(&waiting),
        }),
        Arc::new(OwnDataSource {
            tracks: make_tracks("Graph", 1..=40),
        }),
    ];
    let (_server, service, resolver, _) = harness(NavidromeMode::Owned(HashSet::new()), sources).await;
    let service = Arc::new(service);
    service.set_follow_up_kept(Duration::ZERO);

    let (_, first) = service.start(asked_for(plain_seed(), &resolver, 30)).await;
    let (_, second) = service.start(asked_for(plain_seed(), &resolver, 30)).await;

    assert_eq!(service.follow_ups_kept(), 1);
    settle(&waiting, 1).await;
    assert!(matches!(
        service.follow_up(&first.expect("a token"), Some("alice")).await,
        FollowUpAnswer::Gone
    ));
    assert_eq!(
        service.follow_ups_kept(),
        0,
        "a follow-up drops the expired ones too"
    );
    settle(&waiting, 0).await;
    assert!(second.is_some());
}

#[tokio::test]
async fn one_radio_looks_each_song_up_in_the_library_once() {
    let (server, _service, resolver, _) =
        harness(NavidromeMode::Owned(owned_keys("Mix", 1..=1)), Vec::new()).await;
    let remembering = resolver.remembering();
    let auth = IndexMap::new();
    let (first, second) = tokio::join!(
        remembering.try_find_local_match_checked("MixArtist1", "MixTitle1", &auth),
        remembering.try_find_local_match_checked("MixArtist1", "MixTitle1", &auth),
    );
    assert!(matches!(first, LocalLookup::Owned(_)) && matches!(second, LocalLookup::Owned(_)));
    let searches = server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|request| request.url.path().contains("search3"))
        .count();
    assert_eq!(searches, 1);

    let forgetting = resolver.clone();
    forgetting
        .try_find_local_match_checked("MixArtist1", "MixTitle1", &auth)
        .await;
    let searches = server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|request| request.url.path().contains("search3"))
        .count();
    assert_eq!(searches, 2, "a resolver that does not remember asks again");
}

fn smart_radio_graph(dir: &std::path::Path) -> Arc<OpenMusicGraphStore> {
    let artists = [
        TestArtistSpec {
            name: "Seed Artist",
            mbid: None,
            era_year: 2018,
            users: 100,
            similar: &[
                ("Near Artist", 60000),
                ("Second Artist", 55000),
                ("Third Artist", 50000),
                ("Fourth Artist", 48000),
                ("Fifth Artist", 46000),
            ],
        },
        TestArtistSpec {
            name: "Near Artist",
            mbid: None,
            era_year: 2018,
            users: 100,
            similar: &[("Seed Artist", 60000)],
        },
        TestArtistSpec {
            name: "Second Artist",
            mbid: None,
            era_year: 2018,
            users: 100,
            similar: &[("Seed Artist", 55000)],
        },
        TestArtistSpec {
            name: "Third Artist",
            mbid: None,
            era_year: 2018,
            users: 100,
            similar: &[("Seed Artist", 50000)],
        },
        TestArtistSpec {
            name: "Fourth Artist",
            mbid: None,
            era_year: 2018,
            users: 100,
            similar: &[("Seed Artist", 48000)],
        },
        TestArtistSpec {
            name: "Fifth Artist",
            mbid: None,
            era_year: 2018,
            users: 100,
            similar: &[("Seed Artist", 46000)],
        },
        TestArtistSpec {
            name: "Other Artist",
            mbid: None,
            era_year: 2018,
            users: 100,
            similar: &[],
        },
    ];
    let recordings = [
        TestRecordingSpec {
            artist: "Seed Artist",
            title: "Seed Song",
            release: "Album",
            mbid: None,
            users: 50,
            similar: &[("Near Artist", "Near 0", 62000)],
        },
        TestRecordingSpec {
            artist: "Near Artist",
            title: "Near 0",
            release: "Album",
            mbid: None,
            users: 50,
            similar: &[],
        },
    ];
    let store = Arc::new(OpenMusicGraphStore::new(dir));
    store
        .install_snapshot_bytes(&build_test_octograph_v1(
            1_796_000_000,
            &artists,
            &recordings,
            &[],
        ))
        .expect("the test graph mounts");
    store
}

fn smart_radio_library() -> (Vec<IndexRow>, HashMap<String, (String, String)>) {
    let mut rows = vec![IndexRow {
        id: "seed-1".into(),
        title: "Seed Song".into(),
        artist: "Seed Artist".into(),
        album: "Seed Album".into(),
        duration: Some(200),
        ..Default::default()
    }];
    for (prefix, artist, count) in [
        ("near", "Near Artist", 6),
        ("second", "Second Artist", 3),
        ("third", "Third Artist", 3),
        ("other", "Other Artist", 6),
    ] {
        for i in 0..count {
            let title = format!("{} {i}", artist.split(' ').next().unwrap_or(""));
            rows.push(IndexRow {
                id: format!("{prefix}-{i}"),
                title,
                artist: artist.into(),
                album: format!("{artist} Album {i}"),
                duration: Some(200),
                ..Default::default()
            });
        }
    }
    let songs = rows
        .iter()
        .map(|row| (row.id.clone(), (row.artist.clone(), row.title.clone())))
        .collect();
    (rows, songs)
}

/// [`smart_radio_library`] with songs by two more artists the graph links to the seed.
fn wider_library() -> (Vec<IndexRow>, HashMap<String, (String, String)>) {
    let (mut rows, mut songs) = smart_radio_library();
    for (prefix, artist) in [("fourth", "Fourth Artist"), ("fifth", "Fifth Artist")] {
        for i in 0..4 {
            let (id, title) = (format!("{prefix}-{i}"), format!("{prefix} {i}"));
            songs.insert(id.clone(), (artist.to_string(), title.clone()));
            rows.push(IndexRow {
                id,
                title,
                artist: artist.into(),
                album: format!("{artist} Album {i}"),
                duration: Some(200),
                ..Default::default()
            });
        }
    }
    (rows, songs)
}

fn graph_source(asked: &Arc<AtomicUsize>) -> Arc<dyn IRadioSource> {
    Arc::new(ScriptedSource {
        provider: OPEN_MUSIC_GRAPH,
        tracks: make_tracks("Graph", 1..=20),
        library_songs: Vec::new(),
        tag_tracks: Vec::new(),
        asked: Arc::clone(asked),
        tag_asked: Arc::new(AtomicUsize::new(0)),
    })
}

fn catalog_source(asked: &Arc<AtomicUsize>) -> Arc<dyn IRadioSource> {
    Arc::new(ScriptedSource {
        provider: LAST_FM,
        tracks: make_tracks("Mix", 1..=5),
        library_songs: Vec::new(),
        tag_tracks: Vec::new(),
        asked: Arc::clone(asked),
        tag_asked: Arc::new(AtomicUsize::new(0)),
    })
}

/// Octo's own radio for alice over `graph`, with her index built from `rows` and `plays`.
fn smart_radio_for_alice(
    service: SongRadioService,
    graph: &Arc<OpenMusicGraphStore>,
    rows: Vec<IndexRow>,
    plays: &[Play],
) -> (SongRadioService, Arc<LibraryRadio>) {
    let library = Arc::new(LibraryRadio::new(
        Arc::clone(graph),
        Arc::clone(&service.settings),
    ));
    let view = graph.view().expect("mounted");
    let links = Arc::new(view.links().expect("the links load"));
    let now = chrono::Utc::now();
    library.install(
        "alice",
        Arc::new(LibraryIndex::build(rows, false, plays, &view, links, 0, now)),
        now,
        Builder::Radio,
    );
    (service.with_library_radio(Arc::clone(&library)), library)
}

async fn radio_for_alice(
    service: &SongRadioService,
    seed: &RadioSeed,
    resolver: &LastFmRadioTrackResolver,
) -> Vec<Song> {
    service
        .build(
            seed,
            10,
            Some("alice"),
            &IndexMap::new(),
            &IgnoreCaseKeys::default(),
            resolver,
            true,
            Some(0),
        )
        .await
}

// Outside music off with the listener's library indexed: Octo's own walk answers, from the songs
// the graph links to the seed, and no source is asked.
#[tokio::test]
async fn outside_off_radio_with_an_indexed_library_is_octos_own_walk() {
    let dir = tempfile::tempdir().unwrap();
    let graph = smart_radio_graph(dir.path());
    let (rows, songs) = smart_radio_library();
    let asked = Arc::new(AtomicUsize::new(0));
    let (_server, service, resolver, mint_calls) =
        harness(NavidromeMode::Library(songs), vec![graph_source(&asked)]).await;
    let (service, _) = smart_radio_for_alice(service, &graph, rows, &[]);

    let songs = radio_for_alice(&service, &seed_with_genre("Electronic"), &resolver).await;

    assert!(songs.len() >= 5, "{songs:?}");
    assert!(
        songs.iter().all(|song| ["near-", "second-", "third-"]
            .iter()
            .any(|linked| song.id.starts_with(linked))),
        "{songs:?}"
    );
    assert!(
        songs
            .iter()
            .all(|song| song.suggested_by.as_deref() == Some("Octo Music Graph"))
    );
    assert_eq!(asked.load(Ordering::SeqCst), 0, "no source is asked");
    assert_eq!(mint_calls.load(Ordering::SeqCst), 0);
}

// The same radio asked for in two parts (Octo's apps): Octo's own walk answers it whole, with no
// follow-up, and no source is asked.
#[tokio::test]
async fn two_part_outside_off_radio_with_an_indexed_library_is_octos_own_walk() {
    let dir = tempfile::tempdir().unwrap();
    let graph = smart_radio_graph(dir.path());
    let (rows, songs) = smart_radio_library();
    let asked = Arc::new(AtomicUsize::new(0));
    let (_server, service, resolver, mint_calls) =
        harness(NavidromeMode::Library(songs), vec![graph_source(&asked)]).await;
    let (service, _) = smart_radio_for_alice(service, &graph, rows, &[]);
    let service = Arc::new(service);

    let (songs, token) = service
        .start(SourceAsk {
            discovery_target: Some(0),
            ..asked_for(seed_with_genre("Electronic"), &resolver, 10)
        })
        .await;

    assert!(token.is_none(), "the whole radio, no follow-up");
    assert!(songs.len() >= 5, "{songs:?}");
    assert!(
        songs.iter().all(|song| ["near-", "second-", "third-"]
            .iter()
            .any(|linked| song.id.starts_with(linked))),
        "{songs:?}"
    );
    assert_eq!(asked.load(Ordering::SeqCst), 0, "no source is asked");
    assert_eq!(mint_calls.load(Ordering::SeqCst), 0);
    assert_eq!(service.follow_ups_kept(), 0);
}

// With no index yet, or Octo's smart radio left out, the blended radio answers as before.
#[tokio::test]
async fn outside_off_radio_without_an_index_or_the_smart_radio_is_the_blend() {
    let dir = tempfile::tempdir().unwrap();
    let graph = smart_radio_graph(dir.path());
    let (rows, songs) = smart_radio_library();
    let asked = Arc::new(AtomicUsize::new(0));
    let (_server, service, resolver, _) =
        harness(NavidromeMode::Library(songs.clone()), vec![graph_source(&asked)]).await;
    let library = Arc::new(LibraryRadio::new(
        Arc::clone(&graph),
        Arc::clone(&service.settings),
    ));
    let _building = library.begin_build().expect("the slot is free");
    let service = service.with_library_radio(Arc::clone(&library));
    radio_for_alice(&service, &seed_with_genre("Electronic"), &resolver).await;
    assert_eq!(asked.load(Ordering::SeqCst), 1, "no index: the sources are asked");

    let catalog_asked = Arc::new(AtomicUsize::new(0));
    let (_server, service, resolver, _) = harness(
        NavidromeMode::Library(songs),
        vec![catalog_source(&catalog_asked)],
    )
    .await;
    let (service, _) = smart_radio_for_alice(service, &graph, rows, &[]);
    radio_for_alice(&service, &seed_with_genre("Electronic"), &resolver).await;
    assert_eq!(
        catalog_asked.load(Ordering::SeqCst),
        1,
        "smart radio left out: the blend answers"
    );
}

// Octo's smart radio switched off, or weighed at nothing, on the dashboard: the blend answers.
#[tokio::test]
async fn outside_off_radio_with_the_smart_radio_switched_off_or_at_nothing_is_the_blend() {
    let dir = tempfile::tempdir().unwrap();
    let graph = smart_radio_graph(dir.path());
    let switches: [fn(&mut RadioSourceSettings); 2] = [
        |sources| sources.open_music_graph_weight = 0.0,
        |sources| sources.open_music_graph = false,
    ];
    for off in switches {
        let (rows, songs) = smart_radio_library();
        let asked = Arc::new(AtomicUsize::new(0));
        let catalog_asked = Arc::new(AtomicUsize::new(0));
        let (_server, service, resolver, _) = harness(
            NavidromeMode::Library(songs),
            vec![graph_source(&asked), catalog_source(&catalog_asked)],
        )
        .await;
        let mut changed = (*service.settings.current()).clone();
        off(&mut changed.radio_sources);
        service.settings.set(changed);
        let (service, _) = smart_radio_for_alice(service, &graph, rows, &[]);
        let songs = radio_for_alice(&service, &seed_with_genre("Electronic"), &resolver).await;
        assert_eq!(catalog_asked.load(Ordering::SeqCst), 1, "the blend answers");
        assert!(
            songs
                .iter()
                .all(|song| song.suggested_by.as_deref() != Some("Octo Music Graph")),
            "{songs:?}"
        );
    }
}

// A seed the smart radio does not know, with only songs played beside it: the smart radio vouches
// for none of them, so the blend answers.
#[tokio::test]
async fn outside_off_radio_with_no_graph_link_is_the_blend() {
    let dir = tempfile::tempdir().unwrap();
    let graph = smart_radio_graph(dir.path());
    let (mut rows, mut songs) = smart_radio_library();
    let mut lone = vec![(
        "lone-1".to_string(),
        "Nobody Known".to_string(),
        "Lone Song".to_string(),
    )];
    lone.extend((0..6).map(|i| (format!("pal-{i}"), format!("Pal {i}"), format!("Pal Song {i}"))));
    for (id, artist, title) in &lone {
        rows.push(IndexRow {
            id: id.clone(),
            title: title.clone(),
            artist: artist.clone(),
            album: format!("{artist} Album"),
            duration: Some(200),
            ..Default::default()
        });
        songs.insert(id.clone(), (artist.clone(), title.clone()));
    }
    let start = chrono::Utc::now() - chrono::TimeDelta::days(20);
    let sittings = [
        ["lone-1", "pal-0", "pal-1", "pal-2"],
        ["lone-1", "pal-3", "pal-4", "pal-5"],
    ];
    let plays: Vec<Play> = (0..4i64)
        .flat_map(|sitting| {
            sittings[sitting as usize % 2]
                .iter()
                .enumerate()
                .map(move |(at, id)| {
                    let at =
                        start + chrono::TimeDelta::days(sitting) + chrono::TimeDelta::minutes(4 * at as i64);
                    (id.to_string(), at)
                })
        })
        .rev()
        .collect();
    let catalog_asked = Arc::new(AtomicUsize::new(0));
    let (_server, service, resolver, _) = harness(
        NavidromeMode::Library(songs),
        vec![graph_source(&Arc::default()), catalog_source(&catalog_asked)],
    )
    .await;
    let (service, library) = smart_radio_for_alice(service, &graph, rows, &plays);
    let seed = RadioSeed {
        artist: "Nobody Known".into(),
        title: "Lone Song".into(),
        duration: Some(200),
        library_song: Some(Song {
            id: "lone-1".into(),
            artist: "Nobody Known".into(),
            title: "Lone Song".into(),
            is_local: true,
            ..Default::default()
        }),
        you_tube_id: None,
    };
    let index = library.index("alice", chrono::Utc::now()).expect("indexed");
    assert_eq!(index.together_size().0, 7, "the seed sat beside six songs twice");

    radio_for_alice(&service, &seed, &resolver).await;
    assert_eq!(catalog_asked.load(Ordering::SeqCst), 1, "the blend answers");
}

// The smart radio links the seed to only one artist's songs, which never play back to back: under
// five songs, so the blend answers.
#[tokio::test]
async fn outside_off_radio_with_under_five_songs_is_the_blend() {
    let dir = tempfile::tempdir().unwrap();
    let graph = smart_radio_graph(dir.path());
    let (mut rows, songs) = smart_radio_library();
    rows.retain(|row| {
        row.id == "seed-1" || row.id == "near-0" || row.id == "near-1" || row.id.starts_with("other-")
    });
    let catalog_asked = Arc::new(AtomicUsize::new(0));
    let (_server, service, resolver, _) = harness(
        NavidromeMode::Library(songs),
        vec![graph_source(&Arc::default()), catalog_source(&catalog_asked)],
    )
    .await;
    let (service, library) = smart_radio_for_alice(service, &graph, rows, &[]);
    let index = library.index("alice", chrono::Utc::now()).expect("indexed");
    let exclude = HashSet::new();
    let picks = index.radio(
        None,
        &LibraryAsk {
            seed_song: Some("seed-1"),
            seed_title: "",
            seed_recording_mbid: None,
            seed_artist: "Seed Artist",
            count: 20,
            most_per_artist: 0,
            explicit: ExplicitFilter::All,
            exclude: &exclude,
            now: chrono::Utc::now(),
        },
        &mut DotnetRandom::new(1),
    );
    assert!((1..5).contains(&picks.len()), "{picks:?}");
    assert!(picks.iter().all(|pick| pick.why.is_graph_link()));

    radio_for_alice(&service, &seed_with_genre("Electronic"), &resolver).await;
    assert_eq!(catalog_asked.load(Ordering::SeqCst), 1, "the blend answers");
}

/// Outside-off radio for alice as Navidrome names her, with the song's own id in the call.
async fn radio_asked_by_alice(
    service: &SongRadioService,
    seed: &RadioSeed,
    resolver: &LastFmRadioTrackResolver,
) -> Vec<Song> {
    let auth: IndexMap<String, String> = [("u", "alice"), ("t", "token"), ("s", "salt"), ("id", "seed-1")]
        .into_iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect();
    service
        .build(
            seed,
            10,
            Some("alice"),
            &auth,
            &IgnoreCaseKeys::default(),
            resolver,
            true,
            Some(0),
        )
        .await
}

/// A service whose library radio has no index for alice yet, over a Navidrome that answers her
/// library walk; `wait`: how long a first radio waits for her first index.
async fn unindexed_alice(
    dir: &std::path::Path,
    wait: Duration,
) -> (
    MockServer,
    SongRadioService,
    LastFmRadioTrackResolver,
    Arc<LibraryRadio>,
    Arc<AtomicUsize>,
    Arc<parking_lot::Mutex<Vec<HashMap<String, String>>>>,
) {
    let graph = smart_radio_graph(dir);
    let (_, songs) = smart_radio_library();
    let walks = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let asked = Arc::new(AtomicUsize::new(0));
    let (server, service, resolver, _) = harness(
        NavidromeMode::Walked(songs, Arc::clone(&walks)),
        vec![graph_source(&asked)],
    )
    .await;
    let library =
        Arc::new(LibraryRadio::new(graph, Arc::clone(&service.settings)).with_first_build_wait(wait));
    let service = service.with_library_radio(Arc::clone(&library));
    (server, service, resolver, library, asked, walks)
}

fn from_octos_own_walk(songs: &[Song]) -> bool {
    songs.len() >= 5
        && songs
            .iter()
            .all(|song| song.suggested_by.as_deref() == Some("Octo Music Graph"))
}

// With no index yet, an outside-off radio starts alice's own library walk, read as her and over
// her whole library; the blend answers this once, and the next radio is Octo's own walk.
#[tokio::test]
async fn outside_off_radio_with_no_index_walks_the_listeners_library_and_the_next_is_octos_own() {
    let dir = tempfile::tempdir().unwrap();
    let (_server, service, resolver, library, asked, walks) =
        unindexed_alice(dir.path(), Duration::ZERO).await;

    radio_asked_by_alice(&service, &seed_with_genre("Electronic"), &resolver).await;
    assert_eq!(asked.load(Ordering::SeqCst), 1, "no index yet: the blend answers");
    tokio::time::timeout(Duration::from_secs(30), async {
        while library.index("alice", chrono::Utc::now()).is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the walk the radio started builds alice's index");
    assert_eq!(library.walks_started(), 1);
    let pages = walks.lock().clone();
    assert!(
        !pages.is_empty()
            && pages
                .iter()
                .all(|page| page.get("u").map(String::as_str) == Some("alice") && !page.contains_key("id")),
        "{pages:?}"
    );

    let songs = radio_asked_by_alice(&service, &seed_with_genre("Electronic"), &resolver).await;
    assert_eq!(asked.load(Ordering::SeqCst), 1, "the next radio asks no source");
    assert!(from_octos_own_walk(&songs), "{songs:?}");
}

// A first radio waits for the walk it started and answers from Octo's own walk.
#[tokio::test]
async fn outside_off_radio_with_no_index_waits_for_its_first_build() {
    let dir = tempfile::tempdir().unwrap();
    let (_server, service, resolver, library, asked, _) =
        unindexed_alice(dir.path(), Duration::from_secs(60)).await;

    let songs = radio_asked_by_alice(&service, &seed_with_genre("Electronic"), &resolver).await;

    assert_eq!(asked.load(Ordering::SeqCst), 0, "no source is asked");
    assert!(from_octos_own_walk(&songs), "{songs:?}");
    assert_eq!(library.walks_started(), 1);
}

// An outside copy of a song alice holds starts her radio from her library song, which the radio
// then never plays back.
#[tokio::test]
async fn outside_off_radio_from_an_outside_copy_of_a_library_song_never_plays_that_song() {
    let dir = tempfile::tempdir().unwrap();
    let graph = smart_radio_graph(dir.path());
    let (rows, songs) = smart_radio_library();
    let (_server, service, resolver, _) =
        harness(NavidromeMode::Library(songs), vec![graph_source(&Arc::default())]).await;
    let (service, _) = smart_radio_for_alice(service, &graph, rows, &[]);

    let songs = radio_for_alice(&service, &plain_seed(), &resolver).await;

    assert!(from_octos_own_walk(&songs), "{songs:?}");
    assert!(songs.iter().all(|song| song.id != "seed-1"), "{songs:?}");
}

// Another listener's build held the one slot while alice's first radio was asked: the blend
// answers her once that build ends, and her own walk starts then.
#[tokio::test]
async fn outside_off_radio_asked_during_another_listeners_build_starts_its_own_walk_after_it() {
    let dir = tempfile::tempdir().unwrap();
    let (_server, service, resolver, library, asked, _) =
        unindexed_alice(dir.path(), Duration::from_secs(60)).await;
    let others_build = library.begin_build().expect("the slot is free");
    let seed = seed_with_genre("Electronic");
    let radio = radio_asked_by_alice(&service, &seed, &resolver);
    tokio::pin!(radio);
    assert!(futures::poll!(&mut radio).is_pending());
    assert_eq!(library.walks_started(), 0, "the slot is taken");

    drop(others_build);
    radio.await;

    assert_eq!(asked.load(Ordering::SeqCst), 1, "the blend answers this once");
    tokio::time::timeout(Duration::from_secs(30), async {
        while library.index("alice", chrono::Utc::now()).is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("her own walk builds her index");
    assert_eq!(library.walks_started(), 1);
}

/// Octo's own library of `songs` by id, whose reads of `hangs` never answer.
struct HangingLibrary {
    songs: HashMap<String, (String, String)>,
    hangs: HashSet<&'static str>,
}

#[async_trait]
impl LocalUpstream for HangingLibrary {
    async fn handle_rest(
        &self,
        _endpoint: &str,
        params: &[(String, String)],
        _headers: &HeaderMap,
        _client_ip: Option<IpAddr>,
    ) -> Result<RelayResponse, RelayError> {
        let id = params
            .iter()
            .find(|(name, _)| name == "id")
            .map(|(_, id)| id.as_str())
            .unwrap_or_default();
        if self.hangs.contains(id) {
            std::future::pending::<()>().await;
        }
        let song = self.songs.get(id).map(|(artist, title)| {
            json!({ "id": id, "artist": artist, "title": title, "album": "Album", "duration": 200 })
        });
        let body = json!({
            "subsonic-response": { "status": "ok", "version": "1.16.1", "song": song }
        });
        Ok(RelayResponse {
            body: body.to_string().into(),
            content_type: Some("application/json".into()),
        })
    }

    async fn handle_dated_image(
        &self,
        _endpoint: &str,
        _params: &[(String, String)],
        _headers: &HeaderMap,
        _client_ip: Option<IpAddr>,
    ) -> Result<Option<Bytes>, RelayError> {
        unreachable!("a radio asks for songs alone")
    }

    async fn handle_raw(
        &self,
        _endpoint: &str,
        _method: &Method,
        _params: &[(String, String)],
        _headers: &HeaderMap,
        _body: Option<&Bytes>,
        _client_ip: Option<IpAddr>,
    ) -> Result<RawRelayResult, RelayError> {
        unreachable!("a radio asks for songs alone")
    }

    async fn handle_stream(
        &self,
        _params: &[(String, String)],
        _headers: &HeaderMap,
        _client_ip: Option<IpAddr>,
        _is_head: bool,
        _is_download: bool,
    ) -> Response {
        unreachable!("a radio asks for songs alone")
    }

    async fn handle_transcode_stream(
        &self,
        _params: &[(String, String)],
        _headers: &HeaderMap,
        _client_ip: Option<IpAddr>,
    ) -> Response {
        unreachable!("a radio asks for songs alone")
    }

    async fn handle_cover_art(
        &self,
        _params: &[(String, String)],
        _headers: &HeaderMap,
        _client_ip: Option<IpAddr>,
    ) -> Option<Response> {
        unreachable!("a radio asks for songs alone")
    }

    async fn open_audio_stream(
        &self,
        _params: &[(String, String)],
        _headers: &HeaderMap,
        _client_ip: Option<IpAddr>,
    ) -> Result<Option<DirectStreamInfo>, RelayError> {
        unreachable!("a radio asks for songs alone")
    }

    async fn handle_events(
        &self,
        _endpoint: &str,
        _params: &[(String, String)],
        _headers: &HeaderMap,
        _client_ip: Option<IpAddr>,
    ) -> Response {
        unreachable!("a radio asks for songs alone")
    }

    async fn handle_native(
        self: Arc<Self>,
        _endpoint: &str,
        _method: &Method,
        _params: &[(String, String)],
        _headers: &HeaderMap,
        _body: Option<&Bytes>,
        _client_ip: Option<IpAddr>,
    ) -> Option<Response> {
        unreachable!("a radio asks for songs alone")
    }
}

// The library stops answering for some of the picks: the radio is the songs it did read, no
// later than the time kept for looking songs up.
#[tokio::test(start_paused = true)]
async fn outside_off_radio_is_the_songs_read_in_time_when_a_read_never_answers() {
    let dir = tempfile::tempdir().unwrap();
    let graph = smart_radio_graph(dir.path());
    let (rows, songs) = wider_library();
    let settings = Arc::new(SettingsStore::for_tests(AppSettings {
        server: ServerSettings {
            mode: ServerMode::Octo,
            ..Default::default()
        },
        ..Default::default()
    }));
    let proxy = SubsonicProxyService::new(Arc::clone(&settings));
    proxy.set_local_upstream(Arc::new(HangingLibrary {
        songs,
        hangs: HashSet::from(["near-0", "second-1"]),
    }));
    let resolver = LastFmRadioTrackResolver::new(
        proxy,
        Arc::new(TestMetadata::default()),
        Arc::new(ExternalIdRegistry::in_memory()),
    );
    let sources = Arc::new(RadioSourceSet::new(
        vec![graph_source(&Arc::default())],
        Arc::clone(&settings),
        None,
    ));
    let service = SongRadioService::new(sources, settings, None, None);
    let (service, _) = smart_radio_for_alice(service, &graph, rows, &[]);
    service.set_randomizer(seeded_randomizer(7));

    let asked = tokio::time::Instant::now();
    let songs = radio_for_alice(&service, &seed_with_genre("Electronic"), &resolver).await;

    assert_eq!(asked.elapsed().as_secs(), DISCOVERY_RESOLVE_BUDGET.as_secs());
    assert!(from_octos_own_walk(&songs), "{songs:?}");
    assert!(
        songs
            .iter()
            .all(|song| song.id != "near-0" && song.id != "second-1"),
        "{songs:?}"
    );
}

/// A library and a catalog that name the Cure one way whatever they were asked, each ask's copy
/// with its own id.
async fn cure_resolver(owned: bool) -> (MockServer, LastFmRadioTrackResolver, Arc<SettingsStore>) {
    let server = MockServer::builder().start().await;
    Mock::given(any())
        .respond_with(move |request: &Request| {
            let query: HashMap<String, String> = request.url.query_pairs().into_owned().collect();
            let search = query.get("query").map(String::as_str).unwrap_or("");
            let title = ["Lullaby", "Seed Song"]
                .into_iter()
                .find(|title| search.ends_with(title))
                .filter(|_| owned);
            let songs: Vec<serde_json::Value> = title
                .map(|title| json!({ "id": format!("lib-{search}"), "artist": "The Cure", "title": title, "duration": 200 }))
                .into_iter()
                .collect();
            let body = json!({
                "subsonic-response": { "status": "ok", "version": "1.16.1", "searchResult3": { "song": songs } }
            });
            ResponseTemplate::new(200).set_body_raw(body.to_string(), "application/json")
        })
        .mount(&server)
        .await;
    let settings = Arc::new(SettingsStore::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            url: Some(server.uri()),
            ..Default::default()
        },
        ..Default::default()
    }));
    let metadata = Arc::new(TestMetadata::answering(|artist, title, _| {
        vec![Song {
            id: format!("ext-{artist}-{title}"),
            artist: if artist.ends_with("Cure") {
                "The Cure"
            } else {
                artist
            }
            .into(),
            title: title.into(),
            ..Default::default()
        }]
    }));
    let resolver = LastFmRadioTrackResolver::new(
        SubsonicProxyService::new(Arc::clone(&settings)),
        metadata,
        Arc::new(ExternalIdRegistry::in_memory()),
    );
    (server, resolver, settings)
}

// Two suggestions written differently can find two copies of one song, or the seed's own other
// copy: whatever share of the radio comes from outside, each song plays once and the seed never.
#[tokio::test]
async fn a_radio_plays_one_copy_of_a_song_and_none_of_its_seed() {
    for (owned, discovery) in [
        (true, None),
        (false, None),
        (true, Some(0)),
        (true, Some(50)),
        (false, Some(50)),
        (false, Some(100)),
    ] {
        let (_server, resolver, settings) = cure_resolver(owned).await;
        let track = |artist: &str, title: &str| SimilarTrack::new(artist.to_string(), title.to_string(), 0.9);
        let mut tracks = vec![
            track("Cure", "Seed Song"),
            track("The Cure", "Lullaby"),
            track("Cure", "Lullaby"),
        ];
        tracks.extend(make_tracks("Mix", 1..=10));
        let source: Arc<dyn IRadioSource> = Arc::new(ScriptedSource {
            provider: LAST_FM,
            tracks,
            library_songs: Vec::new(),
            tag_tracks: Vec::new(),
            asked: Arc::default(),
            tag_asked: Arc::default(),
        });
        let sources = Arc::new(RadioSourceSet::new(vec![source], Arc::clone(&settings), None));
        let service = SongRadioService::new(sources, settings, None, None);
        let songs = service
            .build(
                &RadioSeed::new("The Cure", "Seed Song", Some(200), None),
                10,
                Some("alice"),
                &IndexMap::new(),
                &IgnoreCaseKeys::default(),
                &resolver,
                true,
                discovery,
            )
            .await;
        let cures: Vec<&str> = songs
            .iter()
            .filter(|song| song.artist == "The Cure")
            .map(|song| song.title.as_str())
            .collect();
        assert_eq!(cures, ["Lullaby"], "owned {owned}, {discovery:?}: {songs:?}");
    }
}

// The library renamed a song after it was indexed, so two picks read back as one: it plays once.
#[tokio::test]
async fn outside_off_radio_plays_a_song_once_when_two_picks_read_back_as_it() {
    let dir = tempfile::tempdir().unwrap();
    let graph = smart_radio_graph(dir.path());
    let (rows, mut songs) = wider_library();
    songs.insert("near-1".into(), ("Near Artist".into(), "Near 0".into()));
    songs.insert("second-0".into(), ("Seed Artist".into(), "Seed Song".into()));
    let (_server, service, resolver, _) =
        harness(NavidromeMode::Library(songs), vec![graph_source(&Arc::default())]).await;
    let (service, _) = smart_radio_for_alice(service, &graph, rows, &[]);
    service.set_randomizer(seeded_randomizer(7));

    let songs = radio_for_alice(&service, &seed_with_genre("Electronic"), &resolver).await;

    assert!(from_octos_own_walk(&songs), "{songs:?}");
    let names = keys(&songs);
    assert_eq!(
        names.iter().collect::<HashSet<_>>().len(),
        names.len(),
        "{names:?}"
    );
    assert!(!names.contains(&"Seed Artist|Seed Song".to_string()), "{names:?}");
}

// Another graph is mounted while alice's first radio waits for her index: the radio reads the
// graph her index was built over, so an outside seed finds the artists that graph links to it.
#[tokio::test]
async fn outside_off_radio_reads_the_graph_its_index_was_built_over() {
    let dir = tempfile::tempdir().unwrap();
    let (_server, service, resolver, library, asked, _) =
        unindexed_alice(dir.path(), Duration::from_secs(60)).await;
    let build = library.begin_build().expect("the slot is free");
    let seed = RadioSeed::new("Outside Artist", "Outside Song", Some(200), None);
    let radio = radio_asked_by_alice(&service, &seed, &resolver);
    tokio::pin!(radio);
    assert!(futures::poll!(&mut radio).is_pending());

    let artist = |name, similar| TestArtistSpec {
        name,
        mbid: None,
        era_year: 2018,
        users: 100,
        similar,
    };
    let graph = library.graph_store();
    graph
        .install_snapshot_bytes(&build_test_octograph_v1(
            1_796_000_001,
            &[
                artist("Other Artist", &[]),
                artist("Third Artist", &[]),
                artist("Second Artist", &[]),
                artist("Near Artist", &[]),
                artist(
                    "Outside Artist",
                    &[
                        ("Near Artist", 60000),
                        ("Second Artist", 55000),
                        ("Third Artist", 50000),
                    ],
                ),
            ],
            &[],
            &[],
        ))
        .expect("the newer graph mounts");
    let view = graph.view().expect("mounted");
    let now = chrono::Utc::now();
    let links = Arc::new(view.links().expect("the links load"));
    library.install(
        "alice",
        Arc::new(LibraryIndex::build(
            smart_radio_library().0,
            false,
            &[],
            &view,
            links,
            0,
            now,
        )),
        now,
        Builder::Radio,
    );
    drop(build);

    let songs = radio.await;
    assert_eq!(asked.load(Ordering::SeqCst), 0, "no source is asked");
    assert!(from_octos_own_walk(&songs), "{songs:?}");
}

// With nobody asking for radio, the sweep still lets go of a rest nobody came back for and of an
// index idle for a day.
#[tokio::test]
async fn the_sweeper_lets_expired_rests_and_idle_indexes_go_with_no_radio_asked() {
    let dir = tempfile::tempdir().unwrap();
    let graph = smart_radio_graph(dir.path());
    let waiting = Arc::new(AtomicUsize::new(0));
    let sources: Vec<Arc<dyn IRadioSource>> = vec![
        Arc::new(CountedGate {
            gate: Arc::new(tokio::sync::Semaphore::new(0)),
            waiting: Arc::clone(&waiting),
        }),
        Arc::new(OwnDataSource {
            tracks: make_tracks("Graph", 1..=40),
        }),
    ];
    let (_server, service, resolver, _) = harness(NavidromeMode::Owned(HashSet::new()), sources).await;
    let (service, library) = smart_radio_for_alice(service, &graph, smart_radio_library().0, &[]);
    let view = graph.view().expect("mounted");
    let long_ago = chrono::Utc::now() - INDEX_IDLE - chrono::TimeDelta::hours(1);
    let links = Arc::new(view.links().expect("the links load"));
    library.install(
        "bob",
        Arc::new(LibraryIndex::build(
            smart_radio_library().0,
            false,
            &[],
            &view,
            links,
            0,
            long_ago,
        )),
        long_ago,
        Builder::Radio,
    );
    let service = Arc::new(service);
    service.start(asked_for(plain_seed(), &resolver, 30)).await;
    settle(&waiting, 1).await;
    assert_eq!((service.follow_ups_kept(), library.len()), (1, 2));
    service.set_follow_up_kept(Duration::ZERO);

    let stopping = CancellationToken::new();
    let sweeper = tokio::spawn(Arc::clone(&service).run_sweeper(Duration::from_millis(1), stopping.clone()));
    settle(&waiting, 0).await;
    tokio::time::timeout(Duration::from_secs(60), async {
        while (service.follow_ups_kept(), library.len()) != (0, 1) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("both are let go, and alice's fresh index stays");
    stopping.cancel();
    sweeper.await.unwrap().unwrap();
}

/// Radios started over a gate that lets their rests finish one at a time, oldest first.
async fn gated_radios() -> (
    MockServer,
    Arc<SongRadioService>,
    LastFmRadioTrackResolver,
    Arc<tokio::sync::Semaphore>,
) {
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let (sources, _) = two_part_sources(1..=40, &gate);
    let (server, service, resolver, _) =
        harness(NavidromeMode::Owned(owned_keys("Graph", 1..=40)), sources).await;
    (server, Arc::new(service), resolver, gate)
}

// Rests still being made count for their share of the memory, so finished ones make room for
// them before they are done.
#[tokio::test]
async fn rests_still_being_made_count_toward_the_memory_kept() {
    let (_server, service, resolver, gate) = gated_radios().await;
    let (_, first) = service.start(asked_for(plain_seed(), &resolver, 30)).await;
    let first = first.expect("a follow-up token");
    gate.add_permits(1);
    assert!(rest_of(service.follow_up(&first, Some("alice")).await).is_some());
    let one = service.follow_up_bytes();
    service.set_follow_up_bytes_at_most(one * 5 / 4);

    let room = (one / 4) / (one * 5 / 4 / FOLLOW_UPS_MADE_AT_ONCE);
    for i in 0..room {
        let ask = asked_by(&format!("listener{i}"), plain_seed(), &resolver);
        service.start(ask).await;
    }
    assert_eq!(service.follow_ups_kept(), room + 1, "the finished one still fits");
    for _ in 0..2 {
        service.start(asked_for(plain_seed(), &resolver, 30)).await;
    }
    assert_eq!(service.follow_ups_kept(), room + 2);
    assert_eq!(service.follow_up_bytes(), 0, "the finished one made room");
}

/// Answers at once, but for the seed "Slow", which waits for the gate, and "Broken", which fails.
struct SeedGate {
    gate: Arc<tokio::sync::Semaphore>,
}

#[async_trait]
impl IRadioSource for SeedGate {
    fn provider(&self) -> &'static str {
        LAST_FM
    }

    fn available(&self) -> bool {
        true
    }

    async fn songs_like(
        &self,
        seed: &RadioSeed,
        count: i32,
        _auth: &IndexMap<String, String>,
    ) -> anyhow::Result<RadioAnswer> {
        if ["Slow", "Broken"].contains(&seed.title.as_str()) {
            self.gate.acquire().await?.forget();
        }
        anyhow::ensure!(seed.title != "Broken", "the source is down");
        Ok(RadioAnswer::new(
            LAST_FM,
            RadioMatch::Song,
            make_tracks("Net", 1..=count.max(0) as usize),
            Vec::new(),
        ))
    }
}

/// Radios over [`SeedGate`] and this server's own data, with the gate closed.
async fn seed_gated_radios() -> (
    MockServer,
    Arc<SongRadioService>,
    LastFmRadioTrackResolver,
    Arc<tokio::sync::Semaphore>,
) {
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let sources: Vec<Arc<dyn IRadioSource>> = vec![
        Arc::new(SeedGate {
            gate: Arc::clone(&gate),
        }),
        Arc::new(OwnDataSource {
            tracks: make_tracks("Graph", 1..=40),
        }),
    ];
    let (server, service, resolver, _) = harness(NavidromeMode::Owned(HashSet::new()), sources).await;
    (server, Arc::new(service), resolver, gate)
}

fn seed_named(title: &str) -> RadioSeed {
    RadioSeed::new("Seed Artist", title, Some(200), None)
}

// Over the memory kept, a rest still being made stays, older than the finished ones or not:
// dropping it would free nothing it holds and leave its listener without the rest of their radio.
#[tokio::test]
async fn a_rest_still_being_made_is_never_dropped_for_the_memory_kept() {
    let (_server, service, resolver, gate) = seed_gated_radios().await;
    let (_, slow) = service
        .start(asked_by("slow", seed_named("Slow"), &resolver))
        .await;
    let slow = slow.expect("a follow-up token");
    let mut finished = Vec::new();
    for _ in 0..2 {
        let (_, token) = service.start(asked_for(seed_named("Quick"), &resolver, 30)).await;
        let token = token.expect("a follow-up token");
        assert!(rest_of(service.follow_up(&token, Some("alice")).await).is_some());
        finished.push(token);
        service.set_follow_up_bytes_at_most(service.follow_up_bytes() * 5 / 4);
    }

    assert_eq!(service.follow_ups_kept(), 2, "the older finished one went");
    assert!(rest_of(service.follow_up(&finished[0], Some("alice")).await).is_none());
    gate.add_permits(1);
    assert!(rest_of(service.follow_up(&slow, Some("slow")).await).is_some());
}

/// Waits until `expected` rests are being made.
async fn until_making(service: &SongRadioService, expected: usize) {
    tokio::time::timeout(Duration::from_secs(60), async {
        while service.follow_ups_being_made() != expected {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{} being made, not {expected}", service.follow_ups_being_made()));
}

// With every slot taken, the next radio comes whole and with no token, the same one an app that
// takes its radio in one part gets; once the rests are done, radios come in two parts again.
#[tokio::test]
async fn a_radio_past_the_ones_being_made_comes_whole_with_no_token() {
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let (sources, asked) = two_part_sources(1..=40, &gate);
    let (_server, service, resolver, _) =
        harness(NavidromeMode::Owned(owned_keys("Graph", 1..=40)), sources).await;
    let service = Arc::new(service);
    for i in 0..FOLLOW_UPS_MADE_AT_ONCE {
        let ask = asked_by(&format!("listener{i}"), plain_seed(), &resolver);
        let (head, token) = service.start(ask).await;
        assert_eq!(head.len(), HEAD_SONGS as usize);
        assert!(token.is_some(), "slot {i}");
    }
    assert_eq!(service.follow_ups_being_made(), FOLLOW_UPS_MADE_AT_ONCE);

    let one_more = service.start(asked_by("late", plain_seed(), &resolver));
    tokio::pin!(one_more);
    tokio::time::timeout(Duration::from_secs(60), async {
        while asked.load(Ordering::SeqCst) <= FOLLOW_UPS_MADE_AT_ONCE {
            assert!(futures::poll!(&mut one_more).is_pending());
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the last one asks its sources too");
    assert_eq!(service.follow_ups_kept(), FOLLOW_UPS_MADE_AT_ONCE);
    gate.add_permits(1_000);
    let (songs, token) = one_more.await;

    assert!(token.is_none());
    let one_part = service
        .build(
            &plain_seed(),
            30,
            Some("late"),
            &IndexMap::new(),
            &IgnoreCaseKeys::default(),
            &resolver,
            true,
            None,
        )
        .await;
    assert_eq!(keys(&songs), keys(&one_part));
    assert_eq!(songs.len(), 30);

    until_making(&service, 0).await;
    let (_, token) = service.start(asked_by("late", plain_seed(), &resolver)).await;
    assert!(token.is_some(), "a slot is free again");
}

#[tokio::test]
async fn a_finished_rest_gives_its_slot_back() {
    let (_server, service, resolver, gate) = seed_gated_radios().await;
    let (_, token) = service.start(asked_for(seed_named("Slow"), &resolver, 30)).await;
    assert_eq!(service.follow_ups_being_made(), 1);
    gate.add_permits(1);
    assert!(rest_of(service.follow_up(&token.expect("a token"), Some("alice")).await).is_some());
    assert_eq!(service.follow_ups_kept(), 1, "the rest itself stays");
    until_making(&service, 0).await;
}

#[tokio::test]
async fn a_rest_whose_source_failed_gives_its_slot_back() {
    let (_server, service, resolver, gate) = seed_gated_radios().await;
    let (_, token) = service
        .start(asked_for(seed_named("Broken"), &resolver, 30))
        .await;
    assert!(token.is_some());
    assert_eq!(service.follow_ups_being_made(), 1);
    gate.add_permits(1);
    until_making(&service, 0).await;
}

// The draw panics while the rest is made: its slot comes back though the broken rest is still kept.
#[tokio::test]
async fn a_rest_that_panicked_gives_its_slot_back() {
    let (_server, service, resolver, gate) = seed_gated_radios().await;
    let ask = SourceAsk {
        client_order: false,
        ..asked_for(seed_named("Slow"), &resolver, 30)
    };
    let (_, token) = service.start(ask).await;
    assert!(token.is_some());
    assert_eq!(service.follow_ups_being_made(), 1);
    let panicked = Arc::new(AtomicUsize::new(0));
    let panics = Arc::clone(&panicked);
    service.set_randomizer(Arc::new(move || -> Box<dyn RadioRandom> {
        panics.fetch_add(1, Ordering::SeqCst);
        panic!("the draw broke")
    }));
    gate.add_permits(1);
    until_making(&service, 0).await;
    assert_eq!(panicked.load(Ordering::SeqCst), 1);
    assert_eq!(service.follow_ups_kept(), 1);
}

// Dropped before its work began, or while it waits for a source.
#[tokio::test]
async fn a_dropped_rest_gives_its_slot_back() {
    for turns in [0, 50] {
        let (_server, service, resolver, _gate) = seed_gated_radios().await;
        let (_, token) = service.start(asked_for(seed_named("Slow"), &resolver, 30)).await;
        assert!(token.is_some());
        for _ in 0..turns {
            tokio::task::yield_now().await;
        }
        assert_eq!(service.follow_ups_being_made(), 1);
        service.set_follow_up_kept(Duration::ZERO);
        service.sweep(chrono::Utc::now());
        assert_eq!(service.follow_ups_kept(), 0);
        until_making(&service, 0).await;
    }
}

// One listener starting radio after radio gives up their own older ones, never another's, so the
// slots are never all theirs.
#[tokio::test]
async fn a_listener_starting_radio_after_radio_gives_up_their_oldest_being_made() {
    let (_server, service, resolver, gate) = seed_gated_radios().await;
    let (_, bobs) = service
        .start(asked_by("bob", seed_named("Slow"), &resolver))
        .await;
    let mut alices = Vec::new();
    for _ in 0..FOLLOW_UPS_MADE_AT_ONCE * 2 {
        let (_, token) = service.start(asked_for(seed_named("Slow"), &resolver, 30)).await;
        alices.push(token.expect("a follow-up token"));
        until_making(&service, 1 + alices.len().min(FOLLOW_UPS_MADE_PER_LISTENER)).await;
    }
    assert_eq!(service.follow_ups_kept(), 1 + FOLLOW_UPS_MADE_PER_LISTENER);
    gate.add_permits(1 + FOLLOW_UPS_MADE_PER_LISTENER);
    let given_up = alices.len() - FOLLOW_UPS_MADE_PER_LISTENER;
    for (i, token) in alices.iter().enumerate() {
        let rest = rest_of(service.follow_up(token, Some("alice")).await);
        assert_eq!(rest.is_some(), i >= given_up, "radio {i}");
    }
    let bobs = bobs.expect("a follow-up token");
    assert!(rest_of(service.follow_up(&bobs, Some("bob")).await).is_some());
}
