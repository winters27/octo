use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use indexmap::IndexMap;
use octo_core::last_fm::SimilarTrack;
use octo_core::last_fm::last_fm_radio_recommendation_service::IgnoreCaseKeys;
use octo_core::models::domain::Song;
use octo_core::radio::radio_provider::{LAST_FM, SOUNDS_ALIKE};
use octo_core::radio::{RadioAnswer, RadioMatch, RadioSeed};
use octo_core::settings::{
    AppSettings, LastFmSettings, RadioSourceSettings, SettingsStore, SubsonicSettings,
};
use serde_json::json;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use super::SongRadioService;
use crate::controllers::subsonic::route_tests::TestMetadata;
use crate::services::last_fm::LastFmRadioTrackResolver;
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
