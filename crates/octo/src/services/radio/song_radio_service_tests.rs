use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use indexmap::IndexMap;
use octo_core::last_fm::SimilarTrack;
use octo_core::last_fm::last_fm_radio_recommendation_service::IgnoreCaseKeys;
use octo_core::last_fm::last_fm_radio_recommendation_service::seeded_randomizer;
use octo_core::models::domain::Song;
use octo_core::radio::radio_provider::{
    self, LAST_FM, LISTEN_BRAINZ, OPEN_MUSIC_GRAPH, SOUNDS_ALIKE, YOU_TUBE_MUSIC,
};
use octo_core::radio::{RadioAnswer, RadioMatch, RadioSeed};
use octo_core::settings::{
    AppSettings, LastFmSettings, RadioSourceSettings, SettingsStore, SubsonicSettings,
};
use serde_json::json;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use super::{
    FOLLOW_UPS_KEPT_AT_MOST, FollowUpAnswer, HEAD_SONGS, SongRadioService, SourceAsk, after_head,
    look_ahead_count,
};
use crate::controllers::subsonic::route_tests::TestMetadata;
use crate::services::last_fm::LastFmRadioTrackResolver;
use crate::services::last_fm::last_fm_radio_track_resolver::LocalLookup;
use crate::services::radio::radio_source::IRadioSource;
use crate::services::radio::radio_source_set::RadioSourceSet;
use crate::services::soulseek::ExternalIdRegistry;
use crate::services::subsonic::SubsonicProxyService;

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
async fn two_part_radios_kept_for_a_follow_up_are_capped_and_the_dropped_ones_stop() {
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

    let mut tokens = Vec::new();
    for _ in 0..FOLLOW_UPS_KEPT_AT_MOST + 20 {
        let (head, token) = service.start(asked_for(plain_seed(), &resolver, 30)).await;
        assert!(!head.is_empty());
        tokens.push(token.expect("a follow-up token"));
    }

    assert_eq!(service.follow_ups_kept(), FOLLOW_UPS_KEPT_AT_MOST);
    settle(&waiting, FOLLOW_UPS_KEPT_AT_MOST).await;
    assert!(
        matches!(
            service.follow_up(&tokens[0], Some("alice")).await,
            FollowUpAnswer::Gone
        ),
        "the oldest went first"
    );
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
