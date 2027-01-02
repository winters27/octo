//! The external search. Last.fm is a wiremock server answering by the `method` query
//! parameter; the metadata service is a hand-written fake.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]

use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use octo_core::radio::radio_provider;
use octo_core::settings::{AppSettings, LastFmSettings, SubsonicSettings};
use octo_core::soulseek::SoulseekRouting;
use octo_subsonic::subsonic_response_builder::{source_genre_for, source_genre_labels};
use tokio::sync::watch;
use wiremock::matchers::{any, path, query_param};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use super::*;
use crate::services::common::test_fakes::FakeMetadata;
use crate::services::discovery_sources::{
    BANDCAMP_LABEL, DiscoverySourcesClient, EXTRA_DISCOVERY_LABELS, SOUNDCLOUD_LABEL,
};
use crate::services::soulseek::ExternalIdRegistry;
use crate::services::you_tube::you_tube_music_client::YouTubeMusicClient;

/// `ExternalSearchService::new` with YouTube Music pointed at an address that refuses at
/// once, so the tests of the catalog half stay about the catalogs.
fn no_you_tube_search(
    metadata: Arc<FakeMetadata>,
    last_fm: Option<Arc<LastFmService>>,
    settings: Option<Arc<SettingsStore>>,
) -> ExternalSearchService {
    let refused = format!("http://{}", crate::services::test_support::refused_address());
    ExternalSearchService::new(
        metadata,
        last_fm,
        settings,
        Arc::new(YouTubeMusicClient::with_shim_url(Some(&refused))),
        Arc::new(DiscoverySourcesClient::with_shim_url(Some(&refused))),
        Arc::new(ExternalIdRegistry::in_memory()),
    )
}

/// A Last.fm whose track.search answers `hits` rows ("Song 1".. by "Artist") and whose
/// artist.gettoptracks answers none.
async fn last_fm(hits: usize) -> (Arc<LastFmService>, MockServer) {
    let server = MockServer::builder().start().await;
    Mock::given(any())
        .respond_with(move |request: &Request| {
            let url = request.url.to_string();
            let tracks: Vec<String> = (1..=hits)
                .map(|i| format!(r#"{{"name":"Song {i}","artist":"Artist"}}"#))
                .collect();
            let body = if url.contains("method=track.search") {
                format!(
                    r#"{{"results":{{"trackmatches":{{"track":[{}]}}}}}}"#,
                    tracks.join(",")
                )
            } else {
                r#"{"toptracks":{"track":[]}}"#.to_string()
            };
            ResponseTemplate::new(200).set_body_string(body)
        })
        .mount(&server)
        .await;
    let settings = Arc::new(SettingsStore::for_tests(AppSettings {
        last_fm: LastFmSettings {
            api_key: "key".into(),
            ..Default::default()
        },
        ..Default::default()
    }));
    let service = Arc::new(LastFmService::with_base_url(
        settings,
        &format!("{}/", server.uri()),
    ));
    (service, server)
}

/// `OneHitLastFm`: every call answers one track.search row, Artist - Song.
async fn one_hit_last_fm() -> (Arc<LastFmService>, MockServer) {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(
            ResponseTemplate::new(200).set_body_string(
                r#"{"results":{"trackmatches":{"track":[{"name":"Song","artist":"Artist"}]}}}"#,
            ),
        )
        .mount(&server)
        .await;
    let settings = Arc::new(SettingsStore::for_tests(AppSettings {
        last_fm: LastFmSettings {
            api_key: "key".into(),
            ..Default::default()
        },
        ..Default::default()
    }));
    (
        Arc::new(LastFmService::with_base_url(
            settings,
            &format!("{}/", server.uri()),
        )),
        server,
    )
}

fn waiting(wait_for_search_durations: bool) -> Option<Arc<SettingsStore>> {
    Some(Arc::new(SettingsStore::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            wait_for_search_durations,
            enable_deep_search: true,
            ..Default::default()
        },
        ..Default::default()
    })))
}

fn waiting_ms(search_duration_wait_ms: i32) -> Option<Arc<SettingsStore>> {
    Some(Arc::new(SettingsStore::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            search_duration_wait_ms,
            enable_deep_search: true,
            ..Default::default()
        },
        ..Default::default()
    })))
}

/// How many track.search calls Last.fm has had.
async fn track_searches(server: &MockServer) -> usize {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.url.to_string().contains("method=track.search"))
        .count()
}

fn one_song_metadata() -> Arc<FakeMetadata> {
    let metadata = Arc::new(FakeMetadata::default());
    metadata.hits.lock().insert(
        ("Artist".into(), "Song".into()),
        Song {
            artist: "Artist".into(),
            title: "Song".into(),
            ..Default::default()
        },
    );
    metadata
}

/// A gate the durations pass waits on, and the background flag it was called with.
struct DurationsGate {
    open: watch::Sender<bool>,
    started: watch::Receiver<Option<bool>>,
}

fn gate_durations(metadata: &FakeMetadata) -> DurationsGate {
    let (open, opened) = watch::channel(false);
    let (started_tx, started) = watch::channel(None);
    let started_tx = Arc::new(started_tx);
    *metadata.durations.lock() = Some(Arc::new(move |background| {
        started_tx.send_replace(Some(background));
        let mut opened = opened.clone();
        async move {
            let _ = opened.wait_for(|open| *open).await;
        }
        .boxed()
    }));
    DurationsGate { open, started }
}

#[tokio::test]
async fn pads_with_top_tracks_only_when_track_search_is_thin() {
    for (search_hits, expected_top_track_calls) in [(50, 0), (5, 1)] {
        let (last_fm, server) = last_fm(search_hits).await;
        let search = no_you_tube_search(Arc::new(FakeMetadata::default()), Some(last_fm), None);

        search.get("artist").await;

        let top_track_calls = server
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|r| r.url.to_string().contains("method=artist.gettoptracks"))
            .count();
        assert_eq!(top_track_calls, expected_top_track_calls, "{search_hits} hits");
    }
}

#[tokio::test]
async fn search_waits_for_you_tube_durations_only_when_configured() {
    for wait_for_durations in [true, false] {
        let metadata = one_song_metadata();
        let mut gate = gate_durations(&metadata);
        let (last_fm, _server) = one_hit_last_fm().await;
        let search = Arc::new(no_you_tube_search(
            metadata.clone(),
            Some(last_fm),
            waiting(wait_for_durations),
        ));

        let running = search.clone();
        let mut result = tokio::spawn(async move { running.get("song").await });
        let background = tokio::time::timeout(Duration::from_secs(5), gate.started.wait_for(Option::is_some))
            .await
            .expect("the durations pass started")
            .expect("open")
            .expect("a flag");

        // The durations pass is still running, so only a search that does not wait can be done.
        assert_eq!(background, !wait_for_durations);
        if wait_for_durations {
            assert!(!result.is_finished());
        } else {
            let songs = tokio::time::timeout(Duration::from_secs(5), &mut result)
                .await
                .expect("in time")
                .expect("joined");
            assert_eq!(songs.len(), 1);
        }
        gate.open.send_replace(true);
        if wait_for_durations {
            let songs = tokio::time::timeout(Duration::from_secs(5), result)
                .await
                .expect("in time")
                .expect("joined");
            assert_eq!(songs.len(), 1);
        }
    }
}

#[tokio::test]
async fn background_durations_run_before_the_video_prewarm() {
    let metadata = one_song_metadata();
    let mut gate = gate_durations(&metadata);
    let (prewarmed_tx, mut prewarmed) = watch::channel(false);
    let prewarmed_tx = Arc::new(prewarmed_tx);
    *metadata.prewarmed.lock() = Some(Arc::new(move || {
        prewarmed_tx.send_replace(true);
    }));
    let (last_fm, _server) = one_hit_last_fm().await;
    let search = no_you_tube_search(metadata.clone(), Some(last_fm), waiting(false));

    tokio::time::timeout(Duration::from_secs(5), search.get("song"))
        .await
        .expect("in time");
    tokio::time::timeout(Duration::from_secs(5), gate.started.wait_for(Option::is_some))
        .await
        .expect("the durations pass started")
        .expect("open");
    assert!(!*prewarmed.borrow());

    gate.open.send_replace(true);
    tokio::time::timeout(Duration::from_secs(5), prewarmed.wait_for(|done| *done))
        .await
        .expect("prewarmed")
        .expect("open");
}

/// track.search answers in fuzzy-relevance order; the rows are built most listened first, the
/// live take of a song is folded into the song, and the row in another script comes last.
#[tokio::test]
async fn search_rows_are_built_most_listened_first() {
    let rows = [
        ("Skyfall", "Adele", 1_430_000),
        ("Rolling in the Deep", "Adele", 2_680_000),
        ("Rolling in the Deep (Live)", "Adele", 9_000),
        ("Привет", "Адель", 5_000_000),
        ("Someone Like You", "Adele", 2_200_000),
    ];
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(move |request: &Request| {
            let tracks: Vec<String> = rows
                .iter()
                .map(|(name, artist, listeners)| {
                    format!(r#"{{"name":"{name}","artist":"{artist}","listeners":"{listeners}"}}"#)
                })
                .collect();
            let body = if request.url.to_string().contains("method=track.search") {
                format!(
                    r#"{{"results":{{"trackmatches":{{"track":[{}]}}}}}}"#,
                    tracks.join(",")
                )
            } else {
                r#"{"toptracks":{"track":[]}}"#.to_string()
            };
            ResponseTemplate::new(200).set_body_string(body)
        })
        .mount(&server)
        .await;
    let settings = Arc::new(SettingsStore::for_tests(AppSettings {
        last_fm: LastFmSettings {
            api_key: "key".into(),
            ..Default::default()
        },
        ..Default::default()
    }));
    let last_fm = Arc::new(LastFmService::with_base_url(
        settings,
        &format!("{}/", server.uri()),
    ));
    let metadata = Arc::new(FakeMetadata::default());
    for (title, artist, _) in rows {
        metadata.hits.lock().insert(
            (artist.into(), title.into()),
            Song {
                artist: artist.into(),
                title: title.into(),
                ..Default::default()
            },
        );
    }
    let search = no_you_tube_search(metadata, Some(last_fm), waiting(false));

    let songs = search.get("adele").await;

    let titles: Vec<&str> = songs.iter().map(|song| song.title.as_str()).collect();
    assert_eq!(
        titles,
        ["Rolling in the Deep", "Someone Like You", "Skyfall", "Привет"]
    );
}
// ---- empty inputs and limits -------------------------------------------------------------

/// A search waits for the lengths at most its budget, then answers with what it has.
#[tokio::test]
async fn a_search_answers_when_its_wait_for_lengths_runs_out() {
    let metadata = one_song_metadata();
    let mut gate = gate_durations(&metadata);
    let (last_fm, _server) = one_hit_last_fm().await;
    let search = no_you_tube_search(metadata.clone(), Some(last_fm), waiting_ms(200));

    let started = std::time::Instant::now();
    let songs = tokio::time::timeout(Duration::from_secs(5), search.get("song"))
        .await
        .expect("answered while the lengths are still being looked up");

    assert_eq!(songs.len(), 1);
    assert!(started.elapsed() >= Duration::from_millis(200));
    assert_eq!(*gate.started.borrow_and_update(), Some(false));
    gate.open.send_replace(true);
}

/// A wait of 0 is the background mode: the search does not wait at all.
#[tokio::test]
async fn a_wait_of_zero_never_waits() {
    let metadata = one_song_metadata();
    let mut gate = gate_durations(&metadata);
    let (last_fm, _server) = one_hit_last_fm().await;
    let search = no_you_tube_search(metadata.clone(), Some(last_fm), waiting_ms(0));

    let songs = tokio::time::timeout(Duration::from_secs(5), search.get("song"))
        .await
        .expect("answered");
    assert_eq!(songs.len(), 1);
    let background = tokio::time::timeout(Duration::from_secs(5), gate.started.wait_for(Option::is_some))
        .await
        .expect("the durations pass started")
        .expect("open")
        .expect("a flag");
    assert!(background);
    gate.open.send_replace(true);
}

/// The same words again, in any case and spacing, answer from the last build: Last.fm is not
/// asked again, the rows take the lengths found since, and the kept list itself is unchanged.
#[tokio::test]
async fn a_repeated_query_answers_from_the_last_build_with_lengths_found_since() {
    let metadata = one_song_metadata();
    let (last_fm, server) = one_hit_last_fm().await;
    let search = no_you_tube_search(metadata.clone(), Some(last_fm), waiting(false));

    let first = search.get("song").await;
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].duration, None);
    metadata.lengths_now.lock().insert("Song".into(), 245);

    let again = search.get("  SONG ").await;

    assert_eq!(track_searches(&server).await, 1);
    assert_eq!(again.len(), 1);
    assert_eq!(again[0].duration, Some(245));
    assert_eq!(first[0].duration, None);
    assert_eq!(search.get("song").await[0].duration, Some(245));
    // Another query is built.
    search.get("song two").await;
    assert_eq!(track_searches(&server).await, 2);
}

/// A build with no rows (Last.fm found nothing, or it failed) is not kept.
#[tokio::test]
async fn a_build_with_no_rows_is_built_again() {
    let (last_fm, server) = last_fm(0).await;
    let search = no_you_tube_search(Arc::new(FakeMetadata::default()), Some(last_fm), waiting(false));

    assert!(search.get("nothing").await.is_empty());
    assert!(search.get("nothing").await.is_empty());

    assert_eq!(track_searches(&server).await, 2);
}

#[tokio::test]
async fn album_searches_are_kept_by_query_and_limit() {
    let metadata = Arc::new(FakeMetadata::default());
    metadata.album_hits.lock().push(Album {
        title: "Album".into(),
        ..Default::default()
    });
    let search = no_you_tube_search(metadata.clone(), None, None);

    assert_eq!(search.get_albums("Album", 5).await.len(), 1);
    assert_eq!(search.get_albums(" album", 5).await.len(), 1);
    assert_eq!(*metadata.album_searches.lock(), 1);
    search.get_albums("album", 10).await;
    assert_eq!(*metadata.album_searches.lock(), 2);

    let empty = Arc::new(FakeMetadata::default());
    let search = no_you_tube_search(empty.clone(), None, None);
    search.get_albums("none", 5).await;
    search.get_albums("none", 5).await;
    assert_eq!(*empty.album_searches.lock(), 2);
}

#[test]
fn kept_results_expire_after_their_time_and_the_oldest_go_past_the_limit() {
    let kept: RecentResults<i32> = RecentResults::new(Duration::from_secs(600), 2);
    let start = Instant::now();
    kept.put(recent_key(" A "), Arc::new(vec![1]), start);
    assert_eq!(
        kept.get("a", start + Duration::from_secs(599)).as_deref(),
        Some(&vec![1])
    );
    assert!(kept.get("a", start + Duration::from_secs(600)).is_none());
    // Gone once expired.
    assert!(kept.get("a", start).is_none());

    kept.put("a".into(), Arc::new(vec![1]), start);
    kept.put("b".into(), Arc::new(vec![2]), start);
    kept.put("a".into(), Arc::new(vec![10]), start);
    kept.put("c".into(), Arc::new(vec![3]), start);
    // "b" was the oldest once "a" was kept again.
    assert!(kept.get("b", start).is_none());
    assert_eq!(kept.get("a", start).as_deref(), Some(&vec![10]));
    assert_eq!(kept.get("c", start).as_deref(), Some(&vec![3]));
    assert_eq!(RECENT_RESULTS_TTL, Duration::from_secs(600));
    assert_eq!(RECENT_RESULTS_MAX, 256);
}

/// A blank query is no discovery, nor is no Last.fm key with a catalog that finds nothing; a
/// blank album query or limit is none.
#[tokio::test]
async fn nothing_to_search_with_is_no_results() {
    let metadata = one_song_metadata();
    let search = no_you_tube_search(metadata.clone(), None, None);
    assert!(search.get("song").await.is_empty());
    let (last_fm, _server) = one_hit_last_fm().await;
    let search = no_you_tube_search(metadata, Some(last_fm), None);
    assert!(search.get("   ").await.is_empty());
    assert!(search.get_albums("", 5).await.is_empty());
    assert!(search.get_albums("song", 0).await.is_empty());
}

/// A Last.fm whose track.search answers one row, Artist - Song, after `delay`.
async fn slow_last_fm(delay: Duration) -> (Arc<LastFmService>, MockServer) {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(
                    r#"{"results":{"trackmatches":{"track":[{"name":"Song","artist":"Artist"}]}}}"#,
                )
                .set_delay(delay),
        )
        .mount(&server)
        .await;
    let settings = Arc::new(SettingsStore::for_tests(AppSettings {
        last_fm: LastFmSettings {
            api_key: "key".into(),
            ..Default::default()
        },
        ..Default::default()
    }));
    (
        Arc::new(LastFmService::with_base_url(
            settings,
            &format!("{}/", server.uri()),
        )),
        server,
    )
}

fn last_fm_wait(ms: i32) -> Option<Arc<SettingsStore>> {
    Some(Arc::new(SettingsStore::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            wait_for_search_durations: false,
            search_last_fm_wait_ms: ms,
            ..Default::default()
        },
        ..Default::default()
    })))
}

fn catalog_metadata() -> Arc<FakeMetadata> {
    let metadata = one_song_metadata();
    metadata.hits.lock().insert(
        ("Deezer Artist".into(), "Deezer Song".into()),
        Song {
            artist: "Deezer Artist".into(),
            title: "Deezer Song".into(),
            ..Default::default()
        },
    );
    *metadata.catalog_tracks.lock() = Some(vec![
        ("Deezer Artist".into(), "Deezer Song".into()),
        ("deezer artist".into(), "DEEZER SONG".into()),
    ]);
    metadata
}

/// Last.fm late: the rows are the catalog's own track search, deduped, without waiting for
/// Last.fm. Its answer is kept, and the next search of the words uses it without asking again.
#[tokio::test]
async fn a_late_last_fm_gives_way_to_the_catalog_track_search_and_is_kept_for_next_time() {
    let metadata = catalog_metadata();
    let (last_fm, server) = slow_last_fm(Duration::from_millis(800)).await;
    let search = no_you_tube_search(metadata, Some(last_fm), last_fm_wait(150));

    let started = std::time::Instant::now();
    let first = search.get("song").await;
    assert!(
        started.elapsed() < Duration::from_millis(700),
        "{:?}",
        started.elapsed()
    );
    let titles: Vec<&str> = first.iter().map(|song| song.title.as_str()).collect();
    assert_eq!(titles, ["Deezer Song"]);

    // Once Last.fm has answered, the kept build gives way and the next search uses its answer.
    tokio::time::sleep(Duration::from_millis(1000)).await;
    let next = search.get("song").await;
    let titles: Vec<&str> = next.iter().map(|song| song.title.as_str()).collect();
    assert_eq!(titles, ["Song"]);
    assert_eq!(track_searches(&server).await, 1);
}

/// Last.fm late and the catalog with nothing: Last.fm is waited for after all.
#[tokio::test]
async fn a_late_last_fm_is_waited_for_when_the_catalog_has_nothing() {
    let metadata = one_song_metadata();
    let (last_fm, _server) = slow_last_fm(Duration::from_millis(400)).await;
    let search = no_you_tube_search(metadata, Some(last_fm), last_fm_wait(100));

    let songs = search.get("song").await;

    assert_eq!(songs.len(), 1);
    assert_eq!(songs[0].title, "Song");
}

/// A wait of 0 waits for Last.fm however long it takes.
#[tokio::test]
async fn a_last_fm_wait_of_zero_never_uses_the_catalog_search() {
    let metadata = catalog_metadata();
    let (last_fm, _server) = slow_last_fm(Duration::from_millis(300)).await;
    let search = no_you_tube_search(metadata, Some(last_fm), last_fm_wait(0));

    let songs = search.get("song").await;

    assert_eq!(songs[0].title, "Song");
}

/// Without a Last.fm key the rows are the catalog's own track search, deduped.
#[tokio::test]
async fn no_last_fm_key_searches_the_catalog() {
    let search = no_you_tube_search(catalog_metadata(), None, None);

    let titles: Vec<String> = search
        .get("song")
        .await
        .iter()
        .map(|song| song.title.clone())
        .collect();

    assert_eq!(titles, ["Deezer Song"]);
}

/// Last.fm answering in time with nothing: the catalog's track search may still know it.
#[tokio::test]
async fn last_fm_finding_nothing_searches_the_catalog() {
    let (last_fm, server) = last_fm(0).await;
    let search = no_you_tube_search(catalog_metadata(), Some(last_fm), waiting(false));

    let titles: Vec<String> = search
        .get("song")
        .await
        .iter()
        .map(|song| song.title.clone())
        .collect();

    assert_eq!(titles, ["Deezer Song"]);
    assert_eq!(track_searches(&server).await, 1);
}

/// A Last.fm that refuses the key (invalid, suspended, no Pro) answers 403 with error 10.
async fn refusing_last_fm() -> (Arc<LastFmService>, MockServer) {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(403).set_body_string(
            r#"{"error":10,"message":"Invalid API key - You must be granted a valid key by last.fm"}"#,
        ))
        .mount(&server)
        .await;
    let settings = Arc::new(SettingsStore::for_tests(AppSettings {
        last_fm: LastFmSettings {
            api_key: "key".into(),
            ..Default::default()
        },
        ..Default::default()
    }));
    (
        Arc::new(LastFmService::with_base_url(
            settings,
            &format!("{}/", server.uri()),
        )),
        server,
    )
}

/// A refused key: the first search learns it and answers from the catalog; the next searches
/// go straight to the catalog without asking Last.fm.
#[tokio::test]
async fn a_refused_key_searches_the_catalog_and_last_fm_is_not_asked_again() {
    let (last_fm, server) = refusing_last_fm().await;
    let search = no_you_tube_search(catalog_metadata(), Some(Arc::clone(&last_fm)), waiting(false));

    let first: Vec<String> = search
        .get("song")
        .await
        .iter()
        .map(|song| song.title.clone())
        .collect();
    assert_eq!(first, ["Deezer Song"]);
    assert!(last_fm.key().refused());
    assert!(!last_fm.key_usable_for("track.search"));

    let next: Vec<String> = search
        .get("other song")
        .await
        .iter()
        .map(|song| song.title.clone())
        .collect();
    assert_eq!(next, ["Deezer Song"]);
    assert_eq!(track_searches(&server).await, 1);
}

/// Album ownership is let go once the song build has looked its rows up, while the build
/// still waits for lengths; with the songs kept from before, at once.
#[tokio::test]
async fn row_lookups_are_done_before_the_wait_for_lengths_and_at_once_from_the_kept_build() {
    let metadata = one_song_metadata();
    let gate = gate_durations(&metadata);
    let (last_fm, _server) = one_hit_last_fm().await;
    let search = Arc::new(no_you_tube_search(metadata, Some(last_fm), waiting_ms(5000)));

    let looked_up = search.rows_looked_up("song");
    let running = search.clone();
    let build = tokio::spawn(async move { running.get("song").await });
    tokio::time::timeout(Duration::from_secs(3), looked_up)
        .await
        .expect("let go while the lengths are still awaited");
    assert!(!build.is_finished());
    gate.open.send_replace(true);
    build.await.expect("built");

    let again = search.rows_looked_up("song");
    search.get("song").await;
    tokio::time::timeout(Duration::from_millis(200), again)
        .await
        .expect("at once from the kept build");
}

// ---- the catalog's rows are ordered by how well they match the query ---------------------

/// What a person types to find one song: its title, then its artist.
const AFTER_THE_STORM: &str = "after the storm kali uchis";

/// The artists of the rows the catalog answers, once ordered for [`AFTER_THE_STORM`]: the song by
/// the artist typed first, then the rows that tie keep the catalog's order.
const AFTER_THE_STORM_ARTISTS: [&str; 4] = ["Kali Uchis", "Mumford & Sons", "Bethel Music", "Aaron Smith"];

/// A catalog whose track search lists the "After the Storm" songs the better-known first, with a
/// row for each so the build keeps them all.
fn after_the_storm_catalog() -> Arc<FakeMetadata> {
    let rows = [
        ("Mumford & Sons", "After the Storm"),
        ("Bethel Music", "After the Storm"),
        (
            "Kali Uchis",
            "After The Storm (feat. Tyler, The Creator & Bootsy Collins)",
        ),
        ("Aaron Smith", "After the Storm"),
    ];
    let metadata = Arc::new(FakeMetadata::default());
    for (artist, title) in rows {
        metadata.hits.lock().insert(
            (artist.into(), title.into()),
            Song {
                artist: artist.into(),
                title: title.into(),
                ..Default::default()
            },
        );
    }
    *metadata.catalog_tracks.lock() = Some(
        rows.iter()
            .map(|(artist, title)| (artist.to_string(), title.to_string()))
            .collect(),
    );
    metadata
}

fn artists_of(songs: &[Song]) -> Vec<&str> {
    songs.iter().map(|song| song.artist.as_str()).collect()
}

/// Without a Last.fm key the catalog's rows are the answer: the song by the artist typed goes
/// first, not the better-known songs that only share its title.
#[tokio::test]
async fn without_a_last_fm_key_the_catalog_rows_put_the_named_artists_song_first() {
    let search = no_you_tube_search(after_the_storm_catalog(), None, None);

    let songs = search.get(AFTER_THE_STORM).await;

    assert_eq!(artists_of(&songs), AFTER_THE_STORM_ARTISTS);
}

/// Last.fm answering in time with nothing: the catalog's rows are ordered the same way.
#[tokio::test]
async fn when_last_fm_finds_nothing_the_catalog_rows_put_the_named_artists_song_first() {
    let (last_fm, server) = last_fm(0).await;
    let search = no_you_tube_search(after_the_storm_catalog(), Some(last_fm), waiting(false));

    let songs = search.get(AFTER_THE_STORM).await;

    assert_eq!(artists_of(&songs), AFTER_THE_STORM_ARTISTS);
    assert_eq!(track_searches(&server).await, 1);
}

/// Last.fm late: the catalog's rows are the answer for this search, ordered the same way.
#[tokio::test]
async fn when_last_fm_is_late_the_catalog_rows_put_the_named_artists_song_first() {
    let (last_fm, _server) = slow_last_fm(Duration::from_millis(800)).await;
    let search = no_you_tube_search(after_the_storm_catalog(), Some(last_fm), last_fm_wait(150));

    let songs = search.get(AFTER_THE_STORM).await;

    assert_eq!(artists_of(&songs), AFTER_THE_STORM_ARTISTS);
}

#[tokio::test]
async fn dedupe_folds_traditional_and_simplified_chinese_titles() {
    let metadata = Arc::new(FakeMetadata::default());
    for (artist, title) in [("Mayday", "派對動物"), ("Mayday", "派对动物")] {
        metadata.hits.lock().insert(
            (artist.into(), title.into()),
            Song {
                artist: artist.into(),
                title: title.into(),
                ..Default::default()
            },
        );
    }
    *metadata.catalog_tracks.lock() = Some(vec![
        ("Mayday".into(), "派對動物".into()),
        ("Mayday".into(), "派对动物".into()),
    ]);
    let search = no_you_tube_search(metadata, None, None);

    let songs = search.get("Mayday 派对动物").await;

    assert_eq!(songs.len(), 1);
    assert_eq!(songs[0].title, "派對動物");
}

// ---- The YouTube half: interleave, dedup, and no Last.fm key -------------------------------

/// A row of a `/ytm/search` answer.
fn ytm_row(id: &str, title: &str, artist: &str, seconds: Option<i32>) -> YtmRow {
    YtmRow {
        video_id: id.into(),
        title: title.into(),
        artists: vec![artist.into()],
        album: None,
        duration_seconds: seconds,
        video_type: None,
        artwork_url: None,
        artist_ref: None,
    }
}

/// The query's own rows lead the answer, the video ahead of the song: for K3KHA - Lost in
/// Sound the videos filter has the upload the query means while the songs catalog answers the
/// release of the same recording (and other artists' tracks of the same name) — a video and a
/// song are two different rows, so the video leads and the song follows it.
#[test]
fn the_querys_own_rows_lead_and_the_video_precedes_the_song() {
    let songs = vec![
        ytm_row("jenks111111", "Lost In The Sound", "Jenks (UK)", Some(360)),
        ytm_row("keyeff22222", "Lost in the Sound", "Key Eff", Some(312)),
        ytm_row("rwqD5PrajEA", "Lost in Sound", "K3KHA", Some(619)),
    ];
    let videos = vec![
        ytm_row("vBvDiLKTDWA", "Lost in Sound", "K3KHA", Some(619)),
        ytm_row(
            "R-JnkBpJuNs",
            "K3KHA – Deep Minimal Techno Set 2025",
            "K3KHA",
            Some(3403),
        ),
    ];

    let (exact, rest) = split_ytm_rows("K3KHA - Lost in Sound", songs, videos);

    let exact_ids: Vec<&str> = exact.iter().map(|(row, _)| row.video_id.as_str()).collect();
    // The upload the query means is the answer, ahead of the release of the same recording.
    assert_eq!(exact_ids, ["vBvDiLKTDWA", "rwqD5PrajEA"], "{exact_ids:?}");
    let rest_ids: Vec<&str> = rest.iter().map(|(row, _)| row.video_id.as_str()).collect();
    // The rest keep the interleaved order: songs[i] before videos[i], row by row.
    assert_eq!(
        rest_ids,
        ["jenks111111", "keyeff22222", "R-JnkBpJuNs"],
        "{rest_ids:?}"
    );
}

/// One YouTube Music row of the dedup: the song as registered, the video it was minted with,
/// and the catalog it came from.
fn you_tube_row(
    artist: &str,
    title: &str,
    duration: Option<i32>,
    isrc: Option<&str>,
    music_brainz: Option<&str>,
    you_tube_id: Option<&str>,
    origin: RowOrigin,
) -> YouTubeSong {
    let mut song = Song {
        artist: artist.into(),
        title: title.into(),
        duration,
        isrc: isrc.map(str::to_string),
        music_brainz_recording_id: music_brainz.map(str::to_string),
        ..Default::default()
    };
    song.suggested_by = Some(origin.label().to_string());
    YouTubeSong {
        song,
        you_tube_id: you_tube_id.map(str::to_string),
        origin,
        matched: false,
    }
}

/// The version-aware dedup folds only what it may: the video and the song of the same recording
/// stay two rows — one YouTube Music upload and one release, the user's choice, not the
/// algorithm's — while the very same video seen from both filters folds into one enriched row
/// and the songs catalog folds its own duplicates (a shared ISRC, the same key with a close
/// length). The winner keeps its video, its length and its catalog's label, taking only what it
/// lacks. Six versions stay six rows.
#[test]
fn the_dedup_folds_only_what_it_may_and_keeps_versions_apart() {
    let rows = vec![
        // The videos filter's hit: the upload the query means, without its MusicBrainz
        // recording yet.
        you_tube_row(
            "K3KHA",
            "Lost in Sound",
            Some(619),
            Some("USK3K2600001"),
            None,
            Some("vBvDiLKTDWA"),
            RowOrigin::Videos,
        ),
        // The songs catalog's release of the same recording: its own row. A video and a song
        // never merge, whatever the shared ISRC and the equal length say.
        you_tube_row(
            "K3KHA",
            "Lost in Sound",
            Some(619),
            Some("USK3K2600001"),
            None,
            Some("rwqD5PrajEA"),
            RowOrigin::Songs,
        ),
        // The same upload answered by the songs filter too (the two catalogs overlap): folds
        // into the video row (the same upload) and fills the recording it lacked.
        you_tube_row(
            "K3KHA",
            "Lost in Sound",
            Some(619),
            None,
            Some("mb-rec-k3kha-orig"),
            Some("vBvDiLKTDWA"),
            RowOrigin::Songs,
        ),
        // The songs catalog's own duplicate by ISRC: folds into the song row.
        you_tube_row(
            "K3KHA",
            "Lost in Sound",
            Some(619),
            Some("USK3K2600001"),
            None,
            Some("atvRelVid007"),
            RowOrigin::Songs,
        ),
        // The songs catalog's own duplicate by key and a close length: folds too, and the
        // song row keeps the length it arrived with.
        you_tube_row(
            "K3KHA",
            "Lost in Sound",
            Some(621),
            None,
            None,
            Some("atvRelVid008"),
            RowOrigin::Songs,
        ),
        // Versions: each keeps its own row.
        you_tube_row(
            "K3KHA",
            "Lost in Sound (Extended Mix)",
            Some(480),
            None,
            None,
            Some("extMixVid01"),
            RowOrigin::Songs,
        ),
        you_tube_row(
            "K3KHA",
            "Lost in Sound (Radio Edit)",
            Some(215),
            None,
            None,
            Some("radEditVid2"),
            RowOrigin::Songs,
        ),
        you_tube_row(
            "K3KHA",
            "Lost in Sound (Live)",
            Some(510),
            None,
            None,
            Some("liveVerVid3"),
            RowOrigin::Videos,
        ),
        you_tube_row(
            "K3KHA",
            "Lost in Sound (Club Remix)",
            Some(390),
            None,
            None,
            Some("remixVerVd4"),
            RowOrigin::Songs,
        ),
        you_tube_row(
            "K3KHA",
            "Deep Minimal Techno Set 2025",
            Some(3403),
            None,
            None,
            Some("R-JnkBpJuNs"),
            RowOrigin::Videos,
        ),
    ];

    let deduped = dedupe_you_tube_songs(rows);

    let ids: Vec<&str> = deduped
        .iter()
        .map(|r| r.you_tube_id.as_deref().unwrap_or(""))
        .collect();
    assert_eq!(
        deduped.len(),
        7,
        "{:?}",
        deduped.iter().map(|r| r.song.title.clone()).collect::<Vec<_>>()
    );
    // The video and the song of the same recording are two rows, the video first, each with
    // its catalog's label and its own video.
    assert_eq!(ids[0], "vBvDiLKTDWA", "{ids:?}");
    assert_eq!(
        deduped[0].song.suggested_by.as_deref(),
        Some("YouTube Music (video)")
    );
    assert_eq!(deduped[0].song.duration, Some(619));
    // The copy of the same upload folded in and filled the recording it lacked.
    assert_eq!(
        deduped[0].song.music_brainz_recording_id.as_deref(),
        Some("mb-rec-k3kha-orig")
    );
    assert_eq!(ids[1], "rwqD5PrajEA", "{ids:?}");
    assert_eq!(
        deduped[1].song.suggested_by.as_deref(),
        Some("YouTube Music (song)")
    );
    assert_eq!(deduped[1].song.duration, Some(619));
    // The versions stay apart, each with its catalog's label.
    assert_eq!(
        ids[2..],
        [
            "extMixVid01",
            "radEditVid2",
            "liveVerVid3",
            "remixVerVd4",
            "R-JnkBpJuNs"
        ],
        "{ids:?}"
    );
    assert_eq!(
        deduped[2].song.suggested_by.as_deref(),
        Some("YouTube Music (song)")
    );
    assert_eq!(
        deduped[6].song.suggested_by.as_deref(),
        Some("YouTube Music (video)")
    );
}

/// The rows the videos filter answers, as the shim writes them (K3KHA - Lost in Sound).
const K3KHA_VIDEOS: &str = r#"{"tracks":[
    {"videoId":"vBvDiLKTDWA","title":"Lost in Sound","artists":["K3KHA"],"durationSeconds":619},
    {"videoId":"R-JnkBpJuNs","title":"K3KHA – Deep Minimal Techno Set 2025","artists":["K3KHA"],"durationSeconds":3403}
]}"#;

/// Without a Last.fm key the search still answers, from YouTube Music alone: the video hit
/// the query means is registered with its video and its length under the id its routing
/// hashes to, and the songs catalog's release of the same recording answers as its own row
/// beside it — a video and a song never merge, and each row carries its catalog's label.
#[tokio::test]
async fn a_search_without_a_last_fm_key_answers_video_and_song_as_two_rows() {
    let shim = MockServer::start().await;
    Mock::given(path("/ytm/search"))
        .and(query_param("filter", "songs"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"tracks":[
                {"videoId":"rwqD5PrajEA","title":"Lost in Sound","artists":["K3KHA"],"durationSeconds":619,"album":"Weightless Orbit","videoType":"MUSIC_VIDEO_TYPE_ATV"},
                {"videoId":"jenks111111","title":"Lost In The Sound","artists":["Jenks (UK)"],"durationSeconds":360},
                {"videoId":"keyeff22222","title":"Lost in the Sound","artists":["Key Eff"],"durationSeconds":312}
            ]}"#,
        ))
        .mount(&shim)
        .await;
    Mock::given(path("/ytm/search"))
        .and(query_param("filter", "videos"))
        .respond_with(ResponseTemplate::new(200).set_body_string(K3KHA_VIDEOS))
        .mount(&shim)
        .await;
    let search = ExternalSearchService::new(
        Arc::new(FakeMetadata::default()),
        None,
        waiting(false),
        Arc::new(YouTubeMusicClient::with_shim_url(Some(&shim.uri()))),
        Arc::new(DiscoverySourcesClient::with_shim_url(Some(&shim.uri()))),
        Arc::new(ExternalIdRegistry::in_memory()),
    );

    let songs = search.get("K3KHA - Lost in Sound").await;

    assert_eq!(
        songs.len(),
        5,
        "{:?}",
        songs.iter().map(|s| (&s.artist, &s.title)).collect::<Vec<_>>()
    );
    // The video first, the song after it — two rows of one recording, the user's choice.
    assert_eq!(songs[0].title, "Lost in Sound");
    assert_eq!(songs[0].duration, Some(619));
    assert_eq!(songs[0].suggested_by.as_deref(), Some("YouTube Music (video)"));
    assert_eq!(songs[1].title, "Lost in Sound");
    assert_eq!(songs[1].album, "Weightless Orbit");
    assert_eq!(songs[1].duration, Some(619));
    assert_eq!(songs[1].suggested_by.as_deref(), Some("YouTube Music (song)"));
    // The unrelated rows keep the interleaved order behind the query's own.
    let rest: Vec<&str> = songs[2..].iter().map(|s| s.title.as_str()).collect();
    assert_eq!(
        rest,
        [
            "Lost In The Sound",
            "K3KHA – Deep Minimal Techno Set 2025",
            "Lost in the Sound"
        ]
    );
    // Both rows are registered with their own video and their own length, and each id is the
    // hash of that routing.
    for (row, video) in [&songs[0], &songs[1]].iter().zip(["vBvDiLKTDWA", "rwqD5PrajEA"]) {
        let routing = search.id_registry.lookup(&row.id).expect("registered").snapshot();
        assert_eq!(routing.you_tube_id.as_deref(), Some(video));
        assert_eq!(routing.duration, Some(619));
        assert_eq!(ExternalIdRegistry::make_short_id(&routing), row.id);
    }
}

/// A catalog pair covered only by a video row keeps its place in the answer: the videos filter
/// has the upload of the query's own recording while the songs catalog answers nothing of it,
/// and the catalog's own row of that recording stays beside the video row — a video row covers
/// no catalog twin, so nothing is removed.
#[tokio::test]
async fn a_catalog_pair_covered_only_by_a_video_row_keeps_its_place_in_the_answer() {
    let (last_fm, _server) = last_fm_with_catalog_pair().await;
    let shim = MockServer::start().await;
    Mock::given(path("/ytm/search"))
        .and(query_param("filter", "songs"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"tracks":[
                {"videoId":"jenks111111","title":"Lost In The Sound","artists":["Jenks (UK)"],"durationSeconds":360}
            ]}"#,
        ))
        .mount(&shim)
        .await;
    Mock::given(path("/ytm/search"))
        .and(query_param("filter", "videos"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"tracks":[
                {"videoId":"vBvDiLKTDWA","title":"Lost in Sound","artists":["K3KHA"],"durationSeconds":619},
                {"videoId":"R-JnkBpJuNs","title":"K3KHA – Deep Minimal Techno Set 2025","artists":["K3KHA"],"durationSeconds":3403}
            ]}"#,
        ))
        .mount(&shim)
        .await;
    let metadata = Arc::new(FakeMetadata::default());
    metadata.hits.lock().insert(
        ("K3KHA".into(), "Lost in Sound".into()),
        Song {
            artist: "K3KHA".into(),
            title: "Lost in Sound".into(),
            album: String::new(),
            is_local: false,
            ..Default::default()
        },
    );
    let search = ExternalSearchService::new(
        metadata,
        Some(last_fm),
        waiting(false),
        Arc::new(YouTubeMusicClient::with_shim_url(Some(&shim.uri()))),
        Arc::new(DiscoverySourcesClient::with_shim_url(Some(&shim.uri()))),
        Arc::new(ExternalIdRegistry::in_memory()),
    );

    let songs = search.get("K3KHA - Lost in Sound").await;

    // The catalog pair's own row and the video row, side by side: the answer keeps both, and
    // the unrelated rows behind them.
    assert_eq!(
        songs.len(),
        4,
        "{:?}",
        songs
            .iter()
            .map(|s| (&s.title, &s.suggested_by))
            .collect::<Vec<_>>()
    );
    let lost: Vec<&Song> = songs.iter().filter(|s| s.title == "Lost in Sound").collect();
    assert_eq!(
        lost.len(),
        2,
        "{:?}",
        songs.iter().map(|s| &s.title).collect::<Vec<_>>()
    );
    // The catalog row: the pair's own row, minted a placeholder with no length of its own —
    // and no label (the label is the YouTube half's alone).
    let catalog = lost
        .iter()
        .find(|s| s.suggested_by.is_none())
        .expect("the catalog row carries no label");
    assert_eq!(catalog.duration, None);
    // The video row beside it: its own upload and length, the videos filter's label.
    let video = lost
        .iter()
        .find(|s| s.suggested_by.as_deref() == Some("YouTube Music (video)"))
        .expect("the video row is labeled");
    assert_eq!(video.duration, Some(619));
    let video_routing = search
        .id_registry
        .lookup(&video.id)
        .expect("registered")
        .snapshot();
    assert_eq!(video_routing.you_tube_id.as_deref(), Some("vBvDiLKTDWA"));
    assert_eq!(video_routing.duration, Some(619));
}

/// Last.fm answering one track.search row — the catalog pair of the query's own recording —
/// and no top tracks.
async fn last_fm_with_catalog_pair() -> (Arc<LastFmService>, MockServer) {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(move |request: &Request| {
            let body = if request.url.to_string().contains("method=track.search") {
                r#"{"results":{"trackmatches":{"track":[{"name":"Lost in Sound","artist":"K3KHA"}]}}}"#
                    .to_string()
            } else {
                r#"{"toptracks":{"track":[]}}"#.to_string()
            };
            ResponseTemplate::new(200).set_body_string(body)
        })
        .mount(&server)
        .await;
    let settings = Arc::new(SettingsStore::for_tests(AppSettings {
        last_fm: LastFmSettings {
            api_key: "key".into(),
            ..Default::default()
        },
        ..Default::default()
    }));
    (
        Arc::new(LastFmService::with_base_url(
            settings,
            &format!("{}/", server.uri()),
        )),
        server,
    )
}

/// A shim that cannot answer leaves the catalogs' answer standing (the degradation edge): a
/// busy YouTube Music (503 `{"error":"busy"}`) is no rows, never a failure — the answer is the
/// catalog's alone, with no label on it and no video minted.
#[tokio::test]
async fn a_shim_that_cannot_answer_leaves_the_catalogs_answer_standing() {
    let (last_fm, _server) = one_hit_last_fm().await;
    let shim = MockServer::start().await;
    Mock::given(path("/ytm/search"))
        .respond_with(ResponseTemplate::new(503).set_body_string(r#"{"error":"busy"}"#))
        .mount(&shim)
        .await;
    let search = ExternalSearchService::new(
        one_song_metadata(),
        Some(last_fm),
        waiting(false),
        Arc::new(YouTubeMusicClient::with_shim_url(Some(&shim.uri()))),
        Arc::new(DiscoverySourcesClient::with_shim_url(Some(&shim.uri()))),
        Arc::new(ExternalIdRegistry::in_memory()),
    );

    let songs = search.get("song").await;

    // The catalog's row answers; the YouTube half contributed nothing to label.
    assert_eq!(
        songs.len(),
        1,
        "{:?}",
        songs.iter().map(|s| &s.title).collect::<Vec<_>>()
    );
    assert_eq!(songs[0].title, "Song");
    assert_eq!(songs[0].suggested_by, None);
    assert!(
        songs.iter().all(|s| s.suggested_by.is_none()),
        "no row carries a label: {:?}",
        songs.iter().map(|s| &s.suggested_by).collect::<Vec<_>>()
    );
}

/// The rows a search folds keep what they lack from the row folded in: a songs-catalog
/// duplicate that arrives with the album fills the winner's blank one, and nothing the winner
/// already had is replaced.
#[test]
fn the_dedup_fills_a_blank_album_from_the_row_it_folds() {
    let blank = you_tube_row(
        "K3KHA",
        "Lost in Sound",
        Some(619),
        Some("USK3K2600001"),
        None,
        Some("vidNoAlbum1"),
        RowOrigin::Songs,
    );
    let with_album = YouTubeSong {
        song: Song {
            artist: "K3KHA".into(),
            title: "Lost in Sound".into(),
            album: "Weightless Orbit".into(),
            duration: Some(621),
            ..Default::default()
        },
        you_tube_id: Some("atvRelVid009".into()),
        origin: RowOrigin::Songs,
        matched: false,
    };

    let deduped = dedupe_you_tube_songs(vec![blank, with_album]);

    assert_eq!(deduped.len(), 1);
    assert_eq!(deduped[0].song.album, "Weightless Orbit");
    // What the winner already had stays its own.
    assert_eq!(deduped[0].you_tube_id.as_deref(), Some("vidNoAlbum1"));
    assert_eq!(deduped[0].song.duration, Some(619));
}

/// The discovery labels never read as a radio provider's name: the radio paths that read a
/// row's `suggested_by` back (`from_display_name`) must not mistake a YouTube Music song or
/// a YouTube Music video for the radio's "YouTube Music" source.
#[test]
fn the_discovery_labels_are_not_radio_provider_names() {
    for label in [
        RowOrigin::Songs.label(),
        RowOrigin::Videos.label(),
        SOUNDCLOUD_LABEL,
        BANDCAMP_LABEL,
    ] {
        assert!(
            radio_provider::from_display_name(Some(label)).is_none(),
            "'{label}' must not name a radio provider"
        );
    }
    // And the radio's own YouTube Music name is none of the discovery labels, so the two
    // vocabularies stay apart in both directions.
    let radio_names = [
        "Last.fm",
        "YouTube Music",
        "ListenBrainz",
        "Sounds alike",
        "Your library",
    ];
    for label in [
        RowOrigin::Songs.label(),
        RowOrigin::Videos.label(),
        SOUNDCLOUD_LABEL,
        BANDCAMP_LABEL,
    ] {
        assert!(
            !radio_names.contains(&label),
            "'{label}' collides with a radio name"
        );
    }
}

/// The discovery labels and the genre badges they double as are one vocabulary, bound from both
/// sides: every label the producer (`RowOrigin::label()`) can mint maps to a badge in the
/// Subsonic builder, and the builder's table holds no label the producer cannot mint. Without
/// this bond a renamed label — even with the producer's own literal assertions updated — leaves
/// that row's badge silently gone and every suite green.
#[test]
fn the_discovery_labels_and_the_genre_badges_are_one_vocabulary() {
    let produced = [
        RowOrigin::Songs.label(),
        RowOrigin::Videos.label(),
        EXTRA_DISCOVERY_LABELS[0],
        EXTRA_DISCOVERY_LABELS[1],
    ];
    // Two catalogs, two distinct labels: a shared one would fold two rows into one badge.
    for (index, label) in produced.iter().enumerate() {
        assert!(
            !produced[..index].contains(label),
            "two discovery origins share the label '{label}'"
        );
    }
    // Every minted label carries a badge: one the mapping does not know loses its badge without
    // any signal.
    for label in produced {
        assert!(
            source_genre_for(label).is_some(),
            "the discovery label '{label}' maps to no genre badge"
        );
    }
    // And the mapping knows no label the producer cannot mint, so the two sets are one (the
    // radio's names are a different vocabulary, deliberately outside both — see the test above).
    let mut mapped: Vec<&str> = source_genre_labels().collect();
    let mut minted: Vec<&str> = produced.into();
    mapped.sort_unstable();
    minted.sort_unstable();
    assert_eq!(
        mapped, minted,
        "the genre-badge table and the discovery labels are different sets"
    );
}

/// A keyed Last.fm answering the shape a niche query gets from a real install: track.search is
/// thin, so the artist's top tracks pad the catalog up to BUILD_SIZE pairs.
async fn padding_last_fm() -> (Arc<LastFmService>, MockServer) {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(move |request: &Request| {
            let body = if request.url.to_string().contains("method=track.search") {
                let tracks: Vec<String> = (1..=5)
                    .map(|i| format!(r#"{{"name":"Track {i}","artist":"Artist"}}"#))
                    .collect();
                format!(
                    r#"{{"results":{{"trackmatches":{{"track":[{}]}}}}}}"#,
                    tracks.join(",")
                )
            } else {
                let fillers: Vec<String> = (1..=80)
                    .map(|i| format!(r#"{{"name":"Filler {i}","artist":"Artist"}}"#))
                    .collect();
                format!(r#"{{"toptracks":{{"track":[{}]}}}}"#, fillers.join(","))
            };
            ResponseTemplate::new(200).set_body_string(body)
        })
        .mount(&server)
        .await;
    let settings = Arc::new(SettingsStore::for_tests(AppSettings {
        last_fm: LastFmSettings {
            api_key: "key".into(),
            ..Default::default()
        },
        ..Default::default()
    }));
    (
        Arc::new(LastFmService::with_base_url(
            settings,
            &format!("{}/", server.uri()),
        )),
        server,
    )
}

/// A keyed install's catalog fills the build on its own: a thin track.search padded with the
/// artist's top tracks is BUILD_SIZE pairs, and every one of them mints. Rows appended BEHIND
/// that catalog were what the BUILD_SIZE cut dropped — "60 placeholder songs ... from
/// Last.fm" in the log, the shim answering, and no YouTube row in the answer. The query's own
/// YouTube rows lead the answer, so no catalog bulk can push them past the cut, and the
/// catalog's placeholders fill the rest of the build behind them.
#[tokio::test]
async fn a_keyed_catalog_that_fills_the_build_alone_still_answers_the_you_tube_half() {
    let (last_fm, _server) = padding_last_fm().await;
    let shim = MockServer::start().await;
    Mock::given(path("/ytm/search"))
        .and(query_param("filter", "songs"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"tracks":[
                {"videoId":"rwqD5PrajEA","title":"Lost in Sound","artists":["K3KHA"],"durationSeconds":619,"album":"Weightless Orbit"}
            ]}"#,
        ))
        .mount(&shim)
        .await;
    Mock::given(path("/ytm/search"))
        .and(query_param("filter", "videos"))
        .respond_with(ResponseTemplate::new(200).set_body_string(K3KHA_VIDEOS))
        .mount(&shim)
        .await;
    let metadata = Arc::new(FakeMetadata::default());
    {
        let mut hits = metadata.hits.lock();
        for i in 1..=5 {
            hits.insert(
                ("Artist".into(), format!("Track {i}")),
                Song {
                    artist: "Artist".into(),
                    title: format!("Track {i}"),
                    ..Default::default()
                },
            );
        }
        for i in 1..=80 {
            hits.insert(
                ("Artist".into(), format!("Filler {i}")),
                Song {
                    artist: "Artist".into(),
                    title: format!("Filler {i}"),
                    ..Default::default()
                },
            );
        }
    }
    let search = ExternalSearchService::new(
        metadata,
        Some(last_fm),
        waiting(false),
        Arc::new(YouTubeMusicClient::with_shim_url(Some(&shim.uri()))),
        Arc::new(DiscoverySourcesClient::with_shim_url(Some(&shim.uri()))),
        Arc::new(ExternalIdRegistry::in_memory()),
    );

    let songs = search.get("K3KHA - Lost in Sound").await;

    let labels = || {
        songs
            .iter()
            .map(|s| s.suggested_by.clone().unwrap_or_default())
            .collect::<Vec<_>>()
    };
    // The build stays capped at BUILD_SIZE.
    assert_eq!(songs.len(), BUILD_SIZE as usize, "{} labeled rows", songs.len());
    // The query's own recording answers first, both of its rows (the upload the query means
    // ahead of the release of the same recording), each with its catalog's label and its own
    // length — placeholders pushed neither out nor ahead.
    assert_eq!(
        songs[0].suggested_by.as_deref(),
        Some("YouTube Music (video)"),
        "{}",
        songs[0].title
    );
    assert_eq!(songs[0].duration, Some(619));
    assert_eq!(
        songs[1].suggested_by.as_deref(),
        Some("YouTube Music (song)"),
        "{}",
        songs[1].title
    );
    assert_eq!(songs[1].album, "Weightless Orbit");
    assert_eq!(songs[1].duration, Some(619));
    // Both rows are registered with their own video, and each id is the hash of that routing.
    for (row, video) in [&songs[0], &songs[1]].iter().zip(["vBvDiLKTDWA", "rwqD5PrajEA"]) {
        let routing = search.id_registry.lookup(&row.id).expect("registered").snapshot();
        assert_eq!(routing.you_tube_id.as_deref(), Some(video));
        assert_eq!(ExternalIdRegistry::make_short_id(&routing), row.id);
    }
    // The catalog's placeholders fill the rest of the build behind the query's own rows.
    assert!(
        songs[2..].iter().all(|s| s.suggested_by.is_none()),
        "the rows behind the query's own are the catalog's: {:?}",
        labels()
    );
    assert_eq!(
        songs.iter().filter(|s| s.suggested_by.is_none()).count(),
        BUILD_SIZE as usize - 2
    );
}

/// SoundCloud and Bandcamp rows join the query's own rows after the YouTube Music pair and
/// before the catalog, and their rest rows close behind the YouTube rest rows. Each row is
/// registered with its shim media ref, album ref and source.
#[tokio::test]
async fn extra_sources_answer_in_order_with_labels_and_stream_refs() {
    let shim = MockServer::start().await;
    Mock::given(path("/ytm/search"))
        .and(query_param("filter", "songs"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"tracks":[
                {"videoId":"ytSong00001","title":"Free Speech","artists":["Linguistics"],"durationSeconds":195},
                {"videoId":"ytRestS0001","title":"Other Song","artists":["Nobody"],"durationSeconds":100}
            ]}"#,
        ))
        .mount(&shim)
        .await;
    Mock::given(path("/ytm/search"))
        .and(query_param("filter", "videos"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"tracks":[
                {"videoId":"ytVideo0001","title":"Free Speech","artists":["Linguistics"],"durationSeconds":194},
                {"videoId":"ytRestV0001","title":"Other Video","artists":["Nobody"],"durationSeconds":101}
            ]}"#,
        ))
        .mount(&shim)
        .await;
    Mock::given(path("/sc/search"))
        .and(query_param("q", "Linguistics Free Speech"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"tracks":[
                {"mediaRef":"sc:100","title":"Free Speech","artists":["Linguistics"],"album":null,"durationSeconds":195},
                {"mediaRef":"sc:200","title":"KMAC Higher","artists":["KMAC"],"durationSeconds":150}
            ]}"#,
        ))
        .mount(&shim)
        .await;
    Mock::given(path("/bc/search"))
        .and(query_param("q", "Linguistics Free Speech"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"tracks":[
                {"mediaRef":"bc:t:abc","albumRef":"bc:a:def","title":"Free Speech","artists":["Linguistics"],
                 "album":"Free Speech EP","durationSeconds":195},
                {"mediaRef":"bc:t:xyz","albumRef":"bc:a:uvw","title":"Bandcamp Other","artists":["Other"],
                 "album":"Other Album","durationSeconds":100}
            ]}"#,
        ))
        .mount(&shim)
        .await;

    let metadata = Arc::new(FakeMetadata::default());
    *metadata.catalog_tracks.lock() = Some(vec![("Catalog Artist".into(), "Catalog Song".into())]);
    metadata.hits.lock().insert(
        ("Catalog Artist".into(), "Catalog Song".into()),
        Song {
            artist: "Catalog Artist".into(),
            title: "Catalog Song".into(),
            ..Default::default()
        },
    );
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let search = ExternalSearchService::new(
        metadata,
        None,
        waiting(false),
        Arc::new(YouTubeMusicClient::with_shim_url(Some(&shim.uri()))),
        Arc::new(DiscoverySourcesClient::with_shim_url(Some(&shim.uri()))),
        registry.clone(),
    );

    let songs = search.get("Linguistics Free Speech").await;

    let rows: Vec<(&str, Option<&str>)> = songs
        .iter()
        .map(|s| (s.title.as_str(), s.suggested_by.as_deref()))
        .collect();
    assert_eq!(
        rows,
        vec![
            ("Free Speech", Some("YouTube Music (video)")),
            ("Free Speech", Some("SoundCloud")),
            ("Free Speech", Some("Bandcamp")),
            ("KMAC Higher", Some("SoundCloud")),
            ("Bandcamp Other", Some("Bandcamp")),
            ("Free Speech", Some("YouTube Music (song)")),
            ("Catalog Song", None),
            ("Other Song", Some("YouTube Music (song)")),
            ("Other Video", Some("YouTube Music (video)")),
        ]
    );

    assert_ne!(songs[1].id, songs[2].id, "each source ref has its own id");
    let sc = registry.lookup(&songs[1].id).expect("registered").snapshot();
    assert_eq!(sc.stream_ref.as_deref(), Some("sc:100"));
    assert_eq!(sc.pinned_stream(), Some("sc:100"));
    assert_eq!(sc.discovery_source.as_deref(), Some("SoundCloud"));
    assert_eq!(sc.video_pick, SoulseekRouting::VIDEO_NAMED);
    assert_eq!(
        songs[1].album_id.as_deref(),
        Some(format!("{}-al", songs[1].id).as_str()),
        "a SoundCloud row has a consistent placeholder album id"
    );
    assert_eq!(songs[1].album, "Free Speech");

    let bc = registry.lookup(&songs[2].id).expect("registered").snapshot();
    assert_eq!(bc.stream_ref.as_deref(), Some("bc:t:abc"));
    assert_eq!(bc.album_stream_ref.as_deref(), Some("bc:a:def"));
    assert_eq!(bc.discovery_source.as_deref(), Some("Bandcamp"));
    assert_eq!(bc.album.as_deref(), Some("Free Speech EP"));
    assert_eq!(bc.duration, Some(195));
    assert!(songs[2].album_id.is_some());

    let yt = registry.lookup(&songs[0].id).expect("registered").snapshot();
    assert_eq!(yt.discovery_source.as_deref(), Some("YouTube Music (video)"));
    assert_eq!(yt.stream_ref, None);
}

/// A collaborative artist on a Bandcamp row still names the query, and two pages of one release
/// come back as one row.
#[tokio::test]
async fn extra_rows_match_collaborative_artists_and_drop_duplicate_pages() {
    let shim = MockServer::start().await;
    Mock::given(path("/ytm/search"))
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"tracks":[]}"#))
        .mount(&shim)
        .await;
    Mock::given(path("/sc/search"))
        .and(query_param("q", "Linguistics Free Speech"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"tracks":[
                {"mediaRef":"sc:300","title":"Free Speech (Official Audio)",
                 "artists":["Linguistics"],"durationSeconds":195}
            ]}"#,
        ))
        .mount(&shim)
        .await;
    Mock::given(path("/bc/search"))
        .and(query_param("q", "Linguistics Free Speech"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"tracks":[
                {"mediaRef":"bc:t:three","albumRef":"bc:a:three","title":"Linguistics",
                 "artists":["Linguistics & Charlie P"],"album":"Free Speech EP","durationSeconds":193}
            ]}"#,
        ))
        .mount(&shim)
        .await;
    Mock::given(path("/bc/search"))
        .and(query_param("q", "Def Letter Dusted"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"tracks":[
                {"mediaRef":"bc:t:one","albumRef":"bc:a:one","title":"Dusted",
                 "artists":["Def Letter"],"album":"Social Introduction","durationSeconds":234},
                {"mediaRef":"bc:t:two","albumRef":"bc:a:two","title":"Dusted",
                 "artists":["Def Letter"],"album":"Social Introduction","durationSeconds":234}
            ]}"#,
        ))
        .mount(&shim)
        .await;

    let search = ExternalSearchService::new(
        Arc::new(FakeMetadata::default()),
        None,
        waiting(false),
        Arc::new(YouTubeMusicClient::with_shim_url(Some(&shim.uri()))),
        Arc::new(DiscoverySourcesClient::with_shim_url(Some(&shim.uri()))),
        Arc::new(ExternalIdRegistry::in_memory()),
    );

    let rows = search.get("Linguistics Free Speech").await;
    assert_eq!(
        rows.iter()
            .map(|song| (song.title.as_str(), song.suggested_by.as_deref()))
            .collect::<Vec<_>>(),
        vec![
            ("Free Speech (Official Audio)", Some("SoundCloud")),
            ("Linguistics", Some("Bandcamp")),
        ],
        "{rows:?}"
    );

    let rows = search.get("Def Letter Dusted").await;
    assert_eq!(
        rows.iter()
            .map(|song| (song.title.as_str(), song.suggested_by.as_deref()))
            .collect::<Vec<_>>(),
        vec![("Dusted", Some("Bandcamp"))],
        "{rows:?}"
    );
}

#[tokio::test]
async fn a_failed_extra_source_leaves_the_other_extra_rows_standing() {
    let shim = MockServer::start().await;
    Mock::given(path("/ytm/search"))
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"tracks":[]}"#))
        .mount(&shim)
        .await;
    Mock::given(path("/sc/search"))
        .respond_with(ResponseTemplate::new(503).set_body_string(r#"{"error":"busy"}"#))
        .mount(&shim)
        .await;
    Mock::given(path("/bc/search"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"tracks":[
                {"mediaRef":"bc:t:tully","albumRef":"bc:a:splitting","title":"Tully",
                 "artists":["Tree"],"album":"Splitting Branches","durationSeconds":138}
            ]}"#,
        ))
        .mount(&shim)
        .await;

    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let search = ExternalSearchService::new(
        Arc::new(FakeMetadata::default()),
        None,
        waiting(false),
        Arc::new(YouTubeMusicClient::with_shim_url(Some(&shim.uri()))),
        Arc::new(DiscoverySourcesClient::with_shim_url(Some(&shim.uri()))),
        registry.clone(),
    );

    let songs = search.get("Tree Tully").await;

    assert_eq!(songs.len(), 1);
    assert_eq!(songs[0].title, "Tully");
    assert_eq!(songs[0].artist, "Tree");
    assert_eq!(songs[0].suggested_by.as_deref(), Some("Bandcamp"));
    let routing = registry.lookup(&songs[0].id).expect("registered").snapshot();
    assert_eq!(routing.stream_ref.as_deref(), Some("bc:t:tully"));
}

#[tokio::test]
async fn a_slow_extra_source_leaves_the_fast_source_and_catalog_rows_standing() {
    let (last_fm, _last_fm_server) = one_hit_last_fm().await;
    let shim = MockServer::start().await;
    Mock::given(path("/ytm/search"))
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"tracks":[]}"#))
        .mount(&shim)
        .await;
    Mock::given(path("/sc/search"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"tracks":[
                {"mediaRef":"sc:200","title":"Song","artists":["Artist"],"durationSeconds":150}
            ]}"#,
        ))
        .mount(&shim)
        .await;
    Mock::given(path("/bc/search"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(5))
                .set_body_string(r#"{"tracks":[]}"#),
        )
        .mount(&shim)
        .await;
    let search = ExternalSearchService::new(
        one_song_metadata(),
        Some(last_fm),
        waiting(false),
        Arc::new(YouTubeMusicClient::with_shim_url(Some(&shim.uri()))),
        Arc::new(DiscoverySourcesClient::with_shim_url(Some(&shim.uri()))),
        Arc::new(ExternalIdRegistry::in_memory()),
    );

    let started = std::time::Instant::now();
    let songs = search.get("Artist Song").await;
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(4),
        "a slow Bandcamp search held the build for {elapsed:?}"
    );
    let labels: Vec<(String, Option<&str>)> = songs
        .iter()
        .map(|song| (song.title.clone(), song.suggested_by.as_deref()))
        .collect();
    assert_eq!(
        labels,
        vec![
            ("Song".to_string(), Some("SoundCloud")),
            ("Song".to_string(), None),
        ]
    );
}

#[tokio::test]
async fn both_failed_extra_sources_leave_the_catalog_answer_unchanged() {
    let shim = MockServer::start().await;
    Mock::given(path("/ytm/search"))
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"tracks":[]}"#))
        .mount(&shim)
        .await;
    Mock::given(path("/sc/search"))
        .respond_with(ResponseTemplate::new(502).set_body_string(r#"{"error":"sc_failed"}"#))
        .mount(&shim)
        .await;
    Mock::given(path("/bc/search"))
        .respond_with(ResponseTemplate::new(502).set_body_string(r#"{"error":"bc_failed"}"#))
        .mount(&shim)
        .await;

    let metadata = Arc::new(FakeMetadata::default());
    *metadata.catalog_tracks.lock() = Some(vec![("Catalog Artist".into(), "Catalog Song".into())]);
    metadata.hits.lock().insert(
        ("Catalog Artist".into(), "Catalog Song".into()),
        Song {
            artist: "Catalog Artist".into(),
            title: "Catalog Song".into(),
            ..Default::default()
        },
    );
    let search = ExternalSearchService::new(
        metadata,
        None,
        waiting(false),
        Arc::new(YouTubeMusicClient::with_shim_url(Some(&shim.uri()))),
        Arc::new(DiscoverySourcesClient::with_shim_url(Some(&shim.uri()))),
        Arc::new(ExternalIdRegistry::in_memory()),
    );

    let songs = search.get("Tree Tully").await;

    assert_eq!(songs.len(), 1);
    assert_eq!(songs[0].title, "Catalog Song");
    assert_eq!(songs[0].suggested_by, None);
}

fn card_service(metadata: Arc<FakeMetadata>, shim_uri: &str, deep: bool) -> ExternalSearchService {
    let settings = Arc::new(SettingsStore::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            enable_deep_search: deep,
            ..Default::default()
        },
        ..Default::default()
    }));
    ExternalSearchService::new(
        metadata,
        None,
        Some(settings),
        Arc::new(YouTubeMusicClient::with_shim_url(Some(shim_uri))),
        Arc::new(DiscoverySourcesClient::with_shim_url(Some(shim_uri))),
        Arc::new(ExternalIdRegistry::in_memory()),
    )
}

fn catalog_album(title: &str, artist: &str) -> Album {
    Album {
        id: format!("catalog-{title}"),
        title: title.into(),
        artist: artist.into(),
        ..Default::default()
    }
}

fn catalog_artist(name: &str) -> Artist {
    Artist {
        id: format!("catalog-{name}"),
        name: name.into(),
        ..Default::default()
    }
}

#[tokio::test]
async fn deep_search_off_makes_no_discovery_calls_and_returns_only_catalog_cards() {
    let shim = MockServer::start().await;
    let metadata = Arc::new(FakeMetadata::default());
    *metadata.album_hits.lock() = vec![catalog_album("Catalog Album", "Catalog Artist")];
    *metadata.artist_hits.lock() = vec![catalog_artist("Catalog Artist")];
    let search = card_service(metadata, &shim.uri(), false);

    let songs = search.get("Def Letter").await;
    let albums = search.get_albums("Def Letter", 5).await;
    let native = search.get_albums_native("Def Letter", 5).await;
    let artists = search.get_artists("Def Letter", 5).await;

    assert!(songs.is_empty());
    assert_eq!(albums.len(), 1);
    assert_eq!(albums[0].title, "Catalog Album");
    assert_eq!(native.len(), 1);
    assert_eq!(artists.len(), 1);
    assert_eq!(artists[0].name, "Catalog Artist");
    assert!(
        shim.received_requests().await.unwrap_or_default().is_empty(),
        "Deep Search off must not call the shim"
    );
}

#[tokio::test]
async fn deep_search_on_merges_album_and_artist_cards_with_caps_and_dedupe() {
    let shim = MockServer::start().await;
    Mock::given(path("/bc/search"))
        .and(query_param("kind", "albums"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"albums":[
                {"albumRef":"bc:a:one","title":"Social Introduction","artists":["Def Letter"],
                 "artistRef":"bc:b:def","coverArtUrl":"https://f4.bcbits.com/img/a.jpg"},
                {"albumRef":"bc:a:two","title":"Second","artists":["Def Letter"],
                 "artistRef":"bc:b:def"}
            ]}"#,
        ))
        .mount(&shim)
        .await;
    Mock::given(path("/ytm/search"))
        .and(query_param("filter", "albums"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"albums":[{"albumRef":"ytm:album:M1","title":"Ytm Album","artists":["Def Letter"],
                "artistRef":"ytm:artist:U1","coverArtUrl":"https://i/ytm"}]}"#,
        ))
        .mount(&shim)
        .await;
    Mock::given(path("/sc/search"))
        .and(query_param("kind", "albums"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"albums":[{"albumRef":"sc:p:9","title":"SC Set","artists":["Def Letter"],
                "artistRef":"sc:u:9","coverArtUrl":"https://i/sc","trackCount":4}]}"#,
        ))
        .mount(&shim)
        .await;
    Mock::given(path("/bc/search"))
        .and(query_param("kind", "artists"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"artists":[{"artistRef":"bc:b:def","name":"Def Letter",
                "imageUrl":"https://f4.bcbits.com/img/b.jpg"}]}"#,
        ))
        .mount(&shim)
        .await;
    Mock::given(path("/ytm/search"))
        .and(query_param("filter", "artists"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"artists":[{"artistRef":"ytm:artist:U1","name":"Ytm Artist","imageUrl":"https://i/a"}]}"#,
        ))
        .mount(&shim)
        .await;
    Mock::given(path("/sc/search"))
        .and(query_param("kind", "artists"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"artists":[{"artistRef":"sc:u:9","name":"SC Artist","imageUrl":"https://i/sca"}]}"#,
        ))
        .mount(&shim)
        .await;
    let metadata = Arc::new(FakeMetadata::default());
    *metadata.album_hits.lock() = vec![
        catalog_album("Social Introduction", "Def Letter"),
        catalog_album("Catalog Two", "Def Letter"),
    ];
    *metadata.artist_hits.lock() = vec![catalog_artist("Def Letter"), catalog_artist("Catalog Artist")];
    let search = card_service(metadata, &shim.uri(), true);

    let albums = search.get_albums("Def Letter", 5).await;
    let titles: Vec<&str> = albums.iter().map(|a| a.title.as_str()).collect();
    assert_eq!(
        titles,
        vec![
            "Social Introduction",
            "Catalog Two",
            "Second",
            "Ytm Album",
            "SC Set"
        ],
        "catalog first, discovery after with catalog duplicate dropped"
    );
    assert_eq!(albums[2].id.len(), 22);
    assert_eq!(albums[4].song_count, Some(4));

    let native = search.get_albums_native("Def Letter", 5).await;
    assert_eq!(
        native.iter().map(|a| a.title.as_str()).collect::<Vec<_>>(),
        titles,
        "native album search adds the same discovery cards beside the catalog rows"
    );

    let limited = search.get_albums("Def Letter", 3).await;
    assert_eq!(
        limited.iter().map(|a| a.title.as_str()).collect::<Vec<_>>(),
        vec!["Second", "Ytm Album", "SC Set"],
        "discovery cards reserve the whole limit and catalog rows trim from the tail"
    );

    let artists = search.get_artists("Def Letter", 4).await;
    assert_eq!(
        artists.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(),
        vec!["Def Letter", "Catalog Artist", "Ytm Artist", "SC Artist"]
    );
    assert_eq!(artists[3].image_url.as_deref(), Some("https://i/sca"));
    assert_eq!(
        artists[3].external_provider.as_deref(),
        Some(SoulseekMetadataService::PROVIDER_NAME)
    );
}

#[tokio::test]
async fn discovery_card_failure_keeps_catalog_cards_and_native_album_search_keeps_catalog_off_when_deep_is_off()
 {
    let shim = MockServer::start().await;
    Mock::given(path("/bc/search"))
        .respond_with(ResponseTemplate::new(502).set_body_string(r#"{"error":"bc_failed"}"#))
        .mount(&shim)
        .await;
    Mock::given(path("/ytm/search"))
        .respond_with(ResponseTemplate::new(502).set_body_string(r#"{"error":"ytm_failed"}"#))
        .mount(&shim)
        .await;
    Mock::given(path("/sc/search"))
        .respond_with(ResponseTemplate::new(502).set_body_string(r#"{"error":"sc_failed"}"#))
        .mount(&shim)
        .await;
    let metadata = Arc::new(FakeMetadata::default());
    *metadata.album_hits.lock() = vec![catalog_album("Catalog Album", "Catalog Artist")];
    let search = card_service(metadata.clone(), &shim.uri(), true);
    let albums = search.get_albums("x", 5).await;
    assert_eq!(albums.len(), 1);
    assert_eq!(albums[0].title, "Catalog Album");

    let native = search.get_albums_native("x", 5).await;
    assert_eq!(native.len(), 1);
    assert_eq!(native[0].title, "Catalog Album");
    assert_eq!(
        *metadata.album_searches.lock(),
        2,
        "get_albums and native album search each asked the catalog once"
    );

    let off_metadata = Arc::new(FakeMetadata::default());
    *off_metadata.album_hits.lock() = vec![catalog_album("Only Catalog", "Catalog Artist")];
    let off = card_service(off_metadata, &shim.uri(), false);
    let native_off = off.get_albums_native("x", 5).await;
    assert_eq!(native_off.len(), 1);
    assert_eq!(native_off[0].title, "Only Catalog");
}

#[tokio::test]
async fn discovery_cards_are_capped_per_source_and_exact_matches_lead_in_source_order() {
    let shim = MockServer::start().await;
    let query = "Def Letter Bc Exact Ytm Exact Sc Exact Bc Artist Ytm Artist Sc Artist";
    Mock::given(path("/bc/search"))
        .and(query_param("kind", "albums"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"albums":[
                {"albumRef":"bc:a:other","title":"Bc Other","artists":["Def Letter"]},
                {"albumRef":"bc:a:exact","title":"Bc Exact","artists":["Def Letter"]},
                {"albumRef":"bc:a:two","title":"Bc Two","artists":["Def Letter"]},
                {"albumRef":"bc:a:dropped","title":"Bc Dropped","artists":["Def Letter"]}
            ]}"#,
        ))
        .mount(&shim)
        .await;
    Mock::given(path("/ytm/search"))
        .and(query_param("filter", "albums"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"albums":[
                {"albumRef":"ytm:album:other","title":"Ytm Other","artists":["Def Letter"]},
                {"albumRef":"ytm:album:exact","title":"Ytm Exact","artists":["Def Letter"]}
            ]}"#,
        ))
        .mount(&shim)
        .await;
    Mock::given(path("/sc/search"))
        .and(query_param("kind", "albums"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"albums":[
                {"albumRef":"sc:p:1","title":"Sc Other","artists":["Def Letter"]},
                {"albumRef":"sc:p:2","title":"Sc Exact","artists":["Def Letter"]}
            ]}"#,
        ))
        .mount(&shim)
        .await;
    Mock::given(path("/bc/search"))
        .and(query_param("kind", "artists"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"artists":[
                {"artistRef":"bc:b:other","name":"Bc Other"},
                {"artistRef":"bc:b:artist","name":"Bc Artist"},
                {"artistRef":"bc:b:two","name":"Bc Two"},
                {"artistRef":"bc:b:dropped","name":"Bc Dropped"}
            ]}"#,
        ))
        .mount(&shim)
        .await;
    Mock::given(path("/ytm/search"))
        .and(query_param("filter", "artists"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"artists":[
                {"artistRef":"ytm:artist:other","name":"Ytm Other"},
                {"artistRef":"ytm:artist:artist","name":"Ytm Artist"}
            ]}"#,
        ))
        .mount(&shim)
        .await;
    Mock::given(path("/sc/search"))
        .and(query_param("kind", "artists"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"artists":[
                {"artistRef":"sc:u:1","name":"Sc Other"},
                {"artistRef":"sc:u:2","name":"Sc Artist"}
            ]}"#,
        ))
        .mount(&shim)
        .await;
    let metadata = Arc::new(FakeMetadata::default());
    let search = card_service(metadata, &shim.uri(), true);

    let albums = search.get_albums(query, 20).await;
    assert_eq!(
        albums.iter().map(|a| a.title.as_str()).collect::<Vec<_>>(),
        vec![
            "Bc Exact",
            "Ytm Exact",
            "Sc Exact",
            "Bc Other",
            "Bc Two",
            "Ytm Other",
            "Sc Other"
        ],
        "exact matches first, source order Bandcamp, YouTube Music, SoundCloud, three per source"
    );

    let artists = search.get_artists(query, 20).await;
    assert_eq!(
        artists.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(),
        vec![
            "Bc Artist",
            "Ytm Artist",
            "Sc Artist",
            "Bc Other",
            "Bc Two",
            "Ytm Other",
            "Sc Other"
        ]
    );
}

#[tokio::test]
async fn discovery_past_the_page_deadline_keeps_catalog_cards_and_does_not_cache_the_cut() {
    let shim = MockServer::start().await;
    Mock::given(path("/bc/search"))
        .and(query_param("kind", "albums"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(
                    r#"{"albums":[{"albumRef":"bc:a:card","title":"BC Card","artists":["Def Letter"]}]}"#,
                )
                .set_delay(Duration::from_millis(400)),
        )
        .mount(&shim)
        .await;
    Mock::given(path("/bc/search"))
        .and(query_param("kind", "artists"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(r#"{"artists":[{"artistRef":"bc:b:card","name":"BC Artist"}]}"#)
                .set_delay(Duration::from_millis(400)),
        )
        .mount(&shim)
        .await;
    let metadata = Arc::new(FakeMetadata::default());
    *metadata.album_hits.lock() = vec![catalog_album("Catalog Album", "Catalog Artist")];
    *metadata.artist_hits.lock() = vec![catalog_artist("Catalog Artist")];
    let search = card_service(metadata, &shim.uri(), true);

    let deadline = tokio::time::Instant::now() + Duration::from_millis(30);
    let albums = search.get_albums_until("Def Letter", 5, deadline).await;
    assert_eq!(
        albums.iter().map(|a| a.title.as_str()).collect::<Vec<_>>(),
        vec!["Catalog Album"],
        "a discovery wait past the page deadline still returns the catalog album"
    );
    let deadline = tokio::time::Instant::now() + Duration::from_millis(30);
    let artists = search.get_artists_until("Def Letter", 5, deadline).await;
    assert_eq!(
        artists.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(),
        vec!["Catalog Artist"],
        "a discovery wait past the page deadline still returns the catalog artist"
    );

    let albums = search.get_albums("Def Letter", 5).await;
    assert_eq!(
        albums.iter().map(|a| a.title.as_str()).collect::<Vec<_>>(),
        vec!["Catalog Album", "BC Card"],
        "the cut answer was not cached, so the next search has its discovery card"
    );
    let artists = search.get_artists("Def Letter", 5).await;
    assert_eq!(
        artists.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(),
        vec!["Catalog Artist", "BC Artist"]
    );
}

#[tokio::test]
async fn deep_on_and_deep_off_song_caches_never_collide_on_an_off_prefix_query() {
    let shim = MockServer::start().await;
    Mock::given(path("/sc/search"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"tracks":[{"mediaRef":"sc:700","title":"Found","artists":["Seeker"],
                "durationSeconds":120}]}"#,
        ))
        .mount(&shim)
        .await;
    let settings = Arc::new(SettingsStore::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            wait_for_search_durations: false,
            enable_deep_search: true,
            ..Default::default()
        },
        ..Default::default()
    }));
    let search = ExternalSearchService::new(
        Arc::new(FakeMetadata::default()),
        None,
        Some(Arc::clone(&settings)),
        Arc::new(YouTubeMusicClient::with_shim_url(Some(&shim.uri()))),
        Arc::new(DiscoverySourcesClient::with_shim_url(Some(&shim.uri()))),
        Arc::new(ExternalIdRegistry::in_memory()),
    );

    let on = search.get("off|foo").await;
    assert_eq!(on.len(), 1);
    assert_eq!(on[0].suggested_by.as_deref(), Some(SOUNDCLOUD_LABEL));

    let mut off = (*settings.current()).clone();
    off.subsonic.enable_deep_search = false;
    settings.set(off);
    let requests_before = shim.received_requests().await.unwrap_or_default().len();
    let off_songs = search.get("foo").await;
    assert!(
        off_songs.is_empty(),
        "the deep-off query never reads the deep-on rows cached under the colliding key"
    );
    assert_eq!(
        shim.received_requests().await.unwrap_or_default().len(),
        requests_before,
        "deep off makes no discovery request"
    );
}

#[test]
fn extra_sources_carry_their_genre_badges() {
    assert_eq!(source_genre_for(SOUNDCLOUD_LABEL), Some("SoundCloud"));
    assert_eq!(source_genre_for(BANDCAMP_LABEL), Some("Bandcamp"));
    let mapped: Vec<&str> = source_genre_labels().collect();
    assert!(mapped.contains(&SOUNDCLOUD_LABEL));
    assert!(mapped.contains(&BANDCAMP_LABEL));
}
