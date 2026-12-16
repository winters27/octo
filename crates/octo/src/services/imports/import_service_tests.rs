//! Importing end to end, with Spotify's embed pages and Navidrome stood in for: links, files and
//! pasted lists, lists an earlier Spotify sign-in saved, have and missing, the trickle queue, the
//! playlist, and a fetched song finding its place.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use octo_core::settings::AppSettings;
use wiremock::matchers::path;
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::super::import_matcher::{IsrcRecording, IsrcRecordings};
use super::super::import_playlists::PlaylistNavidrome;
use super::super::spotify_link_reader::tests::embed_page;
use super::super::test_support::{FakeNavidrome, row};
use super::super::trickle_queue::tests::moving_clock;
use super::super::trickle_worker::{OwnedSong, TrickleSeams};
use super::*;
use crate::services::library::quality_upgrade_worker::LibrarySongRow;

const THEIRS: &str = "37i9dQZF1DXcBWIGoYBM5M";

#[tokio::test]
async fn streaming_is_private_and_never_queues_downloads_or_writes_a_navidrome_playlist() {
    let rig = rig().await;
    let overview = rig.saved_from_spotify().await;
    let id = &Rig::list(&overview, "Road trip").id;
    assert!(!rig.service.set_streaming("bob", id, true).ok);
    assert!(rig.service.set_streaming("alice", id, true).ok);
    let list = rig.service.streaming_lists("ALICE").remove(0);
    let virtual_id = super::super::import_streaming::playlist_id(&list);
    assert_eq!(list.tracks.len(), 2);
    assert!(rig.service.streaming_list("bob", &virtual_id).is_none());
    assert!(rig.service.streaming_lists("").is_empty());
    rig.service.loop_once().await.unwrap();
    assert!(rig.queue.snapshot(None).is_empty());
    assert!(rig.navidrome.calls().is_empty());
    assert!(rig.calls().await.is_empty());

    // The old choices still do their own work, only when explicitly selected.
    assert!(rig.service.set_playlist("alice", id, true).await.ok);
    assert_eq!(rig.navidrome.playlist("pl1"), ["nd-halo"]);
    assert!(rig.service.set_get_missing("alice", id, true).ok);
    assert_eq!(rig.queue.snapshot(Some("alice")).len(), 1);
    assert!(rig.service.set_streaming("alice", id, false).ok);
    let saved = rig.store.get("alice", id).unwrap();
    assert!(saved.keep_playlist && saved.get_missing);
    assert!(rig.service.streaming_list("alice", &virtual_id).is_none());
}

#[tokio::test]
async fn a_streaming_list_that_gets_missing_songs_still_follows_its_link() {
    let rig = rig().await;
    let added = rig
        .service
        .add_link("alice", &format!("https://open.spotify.com/playlist/{THEIRS}"))
        .await
        .unwrap();
    let id = added.list_id.unwrap();
    assert!(rig.service.set_streaming("alice", &id, true).ok);
    rig.store.update("alice", &id, |list| {
        list.keep_playlist = true;
        list.get_missing = true;
    });
    let calls = rig.calls().await;
    *rig.now.lock() += TimeDelta::days(7);
    rig.service.loop_once().await.unwrap();
    assert!(
        rig.calls().await.len() > calls.len(),
        "a list that keeps a playlist or gets missing songs reads its link again, streaming or not"
    );
}

#[tokio::test]
async fn a_list_that_only_streams_never_reads_its_link_again() {
    let rig = rig().await;
    let added = rig
        .service
        .add_link("alice", &format!("https://open.spotify.com/playlist/{THEIRS}"))
        .await
        .unwrap();
    let id = added.list_id.unwrap();
    assert!(rig.service.set_streaming("alice", &id, true).ok);
    rig.store.update("alice", &id, |list| {
        list.keep_playlist = false;
        list.get_missing = false;
    });
    let calls = rig.calls().await;
    *rig.now.lock() += TimeDelta::days(7);
    rig.service.loop_once().await.unwrap();
    assert_eq!(
        rig.calls().await,
        calls,
        "a streaming-only list stays the snapshot it was"
    );
    assert!(rig.queue.snapshot(None).is_empty());
}

const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/rust-migration/fixtures/state/imports.json"
);

struct Rig {
    server: MockServer,
    now: Arc<Mutex<DateTime<Utc>>>,
    store: Arc<ImportStore>,
    queue: Arc<TrickleQueue>,
    trickle: Arc<TrickleWorker>,
    service: Arc<ImportService>,
    library: Arc<Mutex<Vec<LibrarySongRow>>>,
    navidrome: Arc<FakeNavidrome>,
}

async fn rig() -> Rig {
    rig_over(Arc::new(ImportStore::default())).await
}

async fn rig_over(store: Arc<ImportStore>) -> Rig {
    rig_with(store, None).await
}

async fn rig_with(store: Arc<ImportStore>, ask: Option<IsrcRecordings>) -> Rig {
    rig_with_file(store, ask, None).await
}

async fn rig_with_file(
    store: Arc<ImportStore>,
    ask: Option<IsrcRecordings>,
    isrc_file: Option<std::path::PathBuf>,
) -> Rig {
    let server = MockServer::builder().start().await;
    Mock::given(path(format!("/embed/playlist/{THEIRS}")))
        .respond_with(ResponseTemplate::new(200).set_body_raw(embed_page(3, "Today's hits"), "text/html"))
        .mount(&server)
        .await;

    let (now, clock) = moving_clock();
    let settings = Arc::new(SettingsStore::for_tests(AppSettings::default()));
    let queue = Arc::new(TrickleQueue::default());
    let trickle = TrickleWorker::new(queue.clone(), settings.clone(), TrickleSeams::default());
    let library = Arc::new(Mutex::new(vec![
        row(
            "nd-teardrop",
            "Massive Attack",
            "Teardrop",
            Some(331),
            Some("Mezzanine"),
            "flac",
            900,
        ),
        row("nd-halo", "Beyonce", "Halo", Some(261), None, "mp3", 320),
    ]));
    let pages = library.clone();
    let matcher = ImportMatcher::with_pages(Arc::new(move |start, count| {
        let page: Vec<LibrarySongRow> = pages
            .lock()
            .iter()
            .skip(start as usize)
            .take(count as usize)
            .cloned()
            .collect();
        let n = page.len();
        Box::pin(async move { Some((page, n)) })
    }));
    let matcher = match ask {
        Some(ask) => matcher.with_isrc_recordings(ask),
        None => matcher,
    };
    let matcher = Arc::new(matcher.with_isrc_file(isrc_file));
    let navidrome = Arc::new(FakeNavidrome::default());
    *navidrome.admin.lock() = "alice".into();
    let service = ImportService::new(ImportParts {
        store: store.clone(),
        likes: ImportLikes::new(None),
        queue: queue.clone(),
        trickle: trickle.clone(),
        matcher,
        playlists: ImportPlaylists::new(navidrome.clone() as Arc<dyn PlaylistNavidrome>),
        links: Arc::new(SpotifyLinkReader::with_base(
            SpotifyLinkReader::client(),
            &server.uri(),
        )),
        youtube_links: Some(Arc::new(crate::services::imports::YouTubeLinkReader::with_base(
            crate::services::imports::YouTubeLinkReader::client(),
            &server.uri(),
        ))),
        settings,
        tracker: None,
    });
    service.set_clock(clock);
    Rig {
        server,
        now,
        store,
        queue,
        trickle,
        service,
        library,
        navidrome,
    }
}

fn song(key: &str, title: &str, artist: &str, seconds: i32) -> ImportTrack {
    ImportTrack {
        key: key.into(),
        title: title.into(),
        artist: artist.into(),
        album: Some("Mezzanine".into()),
        seconds: Some(seconds),
        ..Default::default()
    }
}

impl Rig {
    /// Alice's Liked Songs and her Road trip playlist, as an earlier Spotify sign-in saved them,
    /// matched against the library.
    async fn saved_from_spotify(&self) -> ImportOverview {
        let angel = song("spotify:liked00000000000000002", "Angel", "Massive Attack", 379);
        self.store.save(ImportList {
            id: "spotify-liked".into(),
            owner: "alice".into(),
            name: "Liked Songs".into(),
            source: import_sources::SPOTIFY_LIKED.into(),
            total: 2,
            tracks: vec![
                song(
                    "spotify:liked00000000000000001",
                    "Teardrop",
                    "Massive Attack",
                    330,
                ),
                angel.clone(),
            ],
            ..Default::default()
        });
        let mut halo = song("spotify:road00000000000000001", "Halo", "Beyoncé", 261);
        halo.album = None;
        self.store.save(ImportList {
            id: "spotify-mine0000000000000000001".into(),
            owner: "alice".into(),
            name: "Road trip".into(),
            source: import_sources::SPOTIFY_PLAYLIST.into(),
            source_ref: Some("mine0000000000000000001".into()),
            snapshot_id: Some("s1".into()),
            total: 2,
            tracks: vec![halo, angel],
            ..Default::default()
        });
        self.service.match_and_follow("alice").await;
        self.service.overview("alice")
    }

    async fn calls(&self) -> Vec<String> {
        self.server
            .received_requests()
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|r| format!("{} {}", r.method, r.url.path()))
            .collect()
    }

    fn list<'a>(overview: &'a ImportOverview, name: &str) -> &'a ListSummary {
        overview.lists.iter().find(|l| l.name == name).expect("the list")
    }
}

#[tokio::test]
async fn lists_saved_from_a_spotify_account_stay_matched_and_are_never_read_again() {
    let rig = rig().await;
    let overview = rig.saved_from_spotify().await;
    let liked = Rig::list(&overview, "Liked Songs");
    assert_eq!((liked.total, liked.have, liked.missing), (2, 1, 1));
    assert!(!liked.can_refresh);
    assert_eq!(liked.partial.as_deref(), Some(ACCOUNT_LIST_NOTE));
    let road = Rig::list(&overview, "Road trip");
    assert_eq!((road.have, road.missing), (1, 1));
    assert!(!road.can_refresh);

    let json = serde_json::to_value(&overview).expect("json");
    assert!(json.get("spotify").is_none(), "{json}");
    assert!(json.get("reading").is_none(), "{json}");

    // Read again: matched against the library, nothing asked of Spotify.
    let id = liked.id.clone();
    let again = rig.service.refresh("alice", &id).await.expect("answered");
    assert!(again.ok, "{}", again.message);
    assert_eq!(again.message, "Matched against your library again.");

    // Kept and stale, the loop still leaves them as they are.
    rig.service.set_get_missing("alice", &id, true);
    rig.service.set_playlist("alice", &id, true).await;
    *rig.now.lock() += TimeDelta::days(2);
    rig.service.loop_once().await.expect("a pass");
    let calls = rig.calls().await;
    assert!(calls.is_empty(), "{calls:?}");
    let kept = rig.store.get("alice", &id).expect("kept");
    assert_eq!(kept.source, import_sources::SPOTIFY_LIKED);
    assert_eq!(kept.tracks.len(), 2);
}

#[tokio::test]
async fn a_saved_file_with_a_spotify_accounts_list_loads_and_keeps_it() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("imports.json");
    std::fs::copy(FIXTURE, &path).expect("copies the fixture");
    let rig = rig_over(Arc::new(ImportStore::new(Some(path.clone())))).await;
    let overview = rig.service.overview("brandon");
    let liked = overview
        .lists
        .iter()
        .find(|l| l.source == import_sources::SPOTIFY_LIKED)
        .expect("the saved Liked Songs");
    assert!(liked.keep_playlist && liked.get_missing);
    assert!(!liked.can_refresh);
    assert_eq!(liked.partial.as_deref(), Some(ACCOUNT_LIST_NOTE));

    // It can be removed like any list.
    let removed = rig.service.remove("brandon", &liked.id);
    assert!(removed.ok, "{}", removed.message);
    assert!(
        !ImportStore::new(Some(path))
            .lists_of("brandon")
            .iter()
            .any(|l| l.source == import_sources::SPOTIFY_LIKED)
    );
}

#[tokio::test]
async fn fetching_a_list_queues_its_missing_songs_and_stopping_takes_them_back() {
    let rig = rig().await;
    let overview = rig.saved_from_spotify().await;
    let liked = overview
        .lists
        .iter()
        .find(|l| l.source == import_sources::SPOTIFY_LIKED)
        .expect("liked")
        .id
        .clone();
    let road = Rig::list(&overview, "Road trip").id.clone();

    assert_eq!(rig.service.set_get_missing("alice", &liked, true).count, 1);
    // Angel is the only song Road trip misses, and Liked Songs already queued it.
    assert_eq!(rig.service.set_get_missing("alice", &road, true).count, 0);
    assert_eq!(rig.queue.snapshot(Some("alice")).len(), 1);
    let detail = rig.service.detail("alice", &road).expect("detail");
    let angel = detail.tracks.iter().find(|t| t.title == "Angel").expect("angel");
    assert_eq!(angel.state, import_track_states::QUEUED);

    // Angel is still wanted by Road trip, so stopping Liked Songs leaves it queued.
    assert_eq!(rig.service.set_get_missing("alice", &liked, false).count, 0);
    assert_eq!(rig.service.set_get_missing("alice", &road, false).count, 1);
    assert!(rig.queue.snapshot(Some("alice")).is_empty());
}

#[tokio::test]
async fn a_playlist_is_kept_and_a_fetched_song_takes_its_place() {
    let rig = rig().await;
    let overview = rig.saved_from_spotify().await;
    let road = Rig::list(&overview, "Road trip").id.clone();
    let made = rig.service.set_playlist("alice", &road, true).await;
    assert!(made.ok, "{}", made.message);
    assert_eq!(rig.navidrome.playlist("pl1"), ["nd-halo"]);
    let overview = rig.service.overview("alice");
    assert_eq!(
        overview
            .lists
            .iter()
            .find(|l| l.id == road)
            .and_then(|l| l.playlist_id.clone())
            .as_deref(),
        Some("pl1")
    );

    // The trickle brings Angel; the next pass matches it and puts it in its place.
    rig.service.set_get_missing("alice", &road, true);
    rig.library.lock().push(row(
        "nd-angel",
        "Massive Attack",
        "Angel",
        Some(379),
        Some("Mezzanine"),
        "flac",
        900,
    ));
    rig.trickle.configure(|seams| {
        seams.owned = Arc::new(|_| Box::pin(async { Ok(Some(OwnedSong(Some("nd-angel".into())))) }));
        seams.people_downloading = Arc::new(|| false);
        seams.soulseek_out = Arc::new(|| Box::pin(async { false }));
    });
    rig.trickle.tick().await;
    rig.trickle.drain().await;
    rig.service.loop_once().await.expect("a pass");

    assert_eq!(rig.navidrome.playlist("pl1"), ["nd-halo", "nd-angel"]);
    let overview = rig.service.overview("alice");
    let list = overview.lists.iter().find(|l| l.id == road).expect("road");
    assert_eq!((list.have, list.missing), (2, 0));
}

#[tokio::test]
async fn a_list_comes_from_a_link_or_a_file() {
    let rig = rig().await;
    let link = rig
        .service
        .add_link("bob", &format!("https://open.spotify.com/playlist/{THEIRS}?si=x"))
        .await
        .expect("answered");
    assert!(link.ok, "{}", link.message);
    assert_eq!(link.count, 3);

    let csv =
        "Track Name,Artist Name(s),Track Duration (ms)\nTeardrop,Massive Attack,330000\nNope,Nobody,1000\n";
    let file = rig.service.add_file("bob", "Gym.csv", csv.as_bytes()).await;
    assert!(file.ok, "{}", file.message);
    let overview = rig.service.overview("bob");
    let gym = Rig::list(&overview, "Gym");
    assert_eq!((gym.have, gym.missing), (1, 1));
    assert!(!gym.can_refresh);
    assert!(rig.service.overview("alice").lists.is_empty());

    let bad = rig.service.add_file("bob", "x.csv", b"a,b\n1,2\n").await;
    assert!(!bad.ok);
}

#[tokio::test]
async fn one_person_keeps_at_most_500_lists_and_a_file_of_the_same_name_still_replaces_its_list() {
    let rig = rig().await;
    for i in 0..ImportService::MAX_LISTS {
        rig.store.save(ImportList {
            id: format!("file-{i}"),
            owner: "bob".into(),
            name: format!("List {i}"),
            source: import_sources::FILE.into(),
            ..Default::default()
        });
    }
    let csv = "Track Name,Artist Name(s)\nTeardrop,Massive Attack\n";
    let refused = rig.service.add_file("bob", "Gym.csv", csv.as_bytes()).await;
    assert!(!refused.ok);
    assert_eq!(
        refused.message,
        "That would make more than 500 lists, the most Octo keeps for one person. Remove some first."
    );
    assert!(rig.service.add_file("alice", "Gym.csv", csv.as_bytes()).await.ok);
}

// ---- "Keep as playlist" after a failure -------------------------------------------------------

/// A playlist Navidrome would not take is tried again with a growing wait, not every pass, and
/// never leaves another empty playlist behind.
#[tokio::test]
async fn a_playlist_navidrome_would_not_take_waits_longer_each_time() {
    let rig = rig().await;
    let csv = "Track Name,Artist Name(s)\nTeardrop,Massive Attack\n";
    let added = rig.service.add_file("alice", "Gym.csv", csv.as_bytes()).await;
    let id = added.list_id.expect("an id");
    *rig.navidrome.fail_add.lock() = true;

    let refused = rig.service.set_playlist("alice", &id, true).await;
    assert!(!refused.ok);
    assert!(rig.navidrome.playlists.lock().is_empty(), "nothing left behind");
    assert_eq!(rig.store.get("alice", &id).and_then(|l| l.playlist_id), None);
    let creates = || {
        rig.navidrome
            .calls()
            .iter()
            .filter(|c| c.starts_with("create"))
            .count()
    };
    assert_eq!(creates(), 1);

    // Passes inside the first minute try nothing.
    for _ in 0..3 {
        *rig.now.lock() += TimeDelta::seconds(15);
        rig.service.loop_once().await.expect("a pass");
    }
    assert_eq!(creates(), 1);
    // After it, one try; then two minutes before the next.
    *rig.now.lock() += TimeDelta::seconds(30);
    rig.service.loop_once().await.expect("a pass");
    assert_eq!(creates(), 2);
    *rig.now.lock() += TimeDelta::seconds(90);
    rig.service.loop_once().await.expect("a pass");
    assert_eq!(creates(), 2);
    *rig.now.lock() += TimeDelta::seconds(31);
    rig.service.loop_once().await.expect("a pass");
    assert_eq!(creates(), 3);
    assert!(rig.navidrome.playlists.lock().is_empty());

    // Once Navidrome takes it, the playlist is made and the waits are over.
    *rig.navidrome.fail_add.lock() = false;
    let made = rig.service.set_playlist("alice", &id, true).await;
    assert!(made.ok, "{}", made.message);
    assert_eq!(rig.navidrome.playlists.lock().len(), 1);
}

#[tokio::test]
async fn a_listeners_list_is_one_request_until_an_approver_says_yes() {
    use crate::services::family::test_support::{World, member};
    use crate::services::imports::ImportFamily;
    use octo_core::family::abilities::Preset;
    use octo_core::family::request::{RequestKind, RequestState};

    let rig = rig().await;
    let overview = rig.saved_from_spotify().await;
    let road = Rig::list(&overview, "Road trip").id.clone();
    let world = World::new(None);
    world.family.upsert_member(member("alice", Preset::Listener, 6));
    let (requests, _fetcher) = world.list_requests();
    rig.service.use_family(ImportFamily {
        gate: world.gate(),
        requests: Arc::downgrade(&requests),
    });

    let asked = rig.service.set_get_missing("alice", &road, true);
    assert!(asked.ok, "{}", asked.message);
    assert!(asked.message.starts_with("Asked for a copy"), "{}", asked.message);
    assert!(
        rig.queue.snapshot(Some("alice")).is_empty(),
        "nothing fetched yet"
    );
    let made = requests.requests_of("alice");
    assert_eq!(made.len(), 1);
    assert_eq!(
        (made[0].kind, made[0].state),
        (RequestKind::Import, RequestState::Pending)
    );
    assert_eq!(made[0].title, "Road trip");
    // Choosing songs of the list asks the same request again.
    rig.service.get_songs("alice", &road, &["any".to_string()]);
    assert_eq!(requests.requests_of("alice").len(), 1);

    // Approved: the list fetches like anyone's.
    let approved = rig.service.approve_family_list("alice", &road);
    assert!(approved.ok, "{}", approved.message);
    assert_eq!(rig.queue.snapshot(Some("alice")).len(), 1);
}

#[tokio::test]
async fn an_account_that_only_saves_cannot_fetch_a_list() {
    use crate::services::family::test_support::{World, member};
    use crate::services::imports::ImportFamily;
    use octo_core::family::abilities::Preset;

    let rig = rig().await;
    let overview = rig.saved_from_spotify().await;
    let road = Rig::list(&overview, "Road trip").id.clone();
    let world = World::new(None);
    let mut alice = member("alice", Preset::Listener, 6);
    alice
        .edits
        .insert("AddToLibrary".into(), serde_json::json!("SaveOnly"));
    world.family.upsert_member(alice);
    let (requests, _fetcher) = world.list_requests();
    rig.service.use_family(ImportFamily {
        gate: world.gate(),
        requests: Arc::downgrade(&requests),
    });
    let refused = rig.service.set_get_missing("alice", &road, true);
    assert!(!refused.ok);
    assert_eq!(
        refused.message,
        crate::services::family::library_write_gate::SAVE_ONLY_MESSAGE
    );
    assert!(requests.requests_of("alice").is_empty());
    assert!(rig.queue.snapshot(Some("alice")).is_empty());
}

#[tokio::test]
async fn members_who_add_at_once_fetch_lists_as_always() {
    use crate::services::family::test_support::{World, member};
    use crate::services::imports::ImportFamily;
    use octo_core::family::abilities::Preset;

    let rig = rig().await;
    let overview = rig.saved_from_spotify().await;
    let road = Rig::list(&overview, "Road trip").id.clone();
    let world = World::new(None);
    world.family.upsert_member(member("alice", Preset::Member, 6));
    let (requests, _fetcher) = world.list_requests();
    rig.service.use_family(ImportFamily {
        gate: world.gate(),
        requests: Arc::downgrade(&requests),
    });
    assert_eq!(rig.service.set_get_missing("alice", &road, true).count, 1);
    assert!(requests.requests_of("alice").is_empty());
}

#[tokio::test]
async fn a_plain_list_is_read_whichever_way_round_names_the_library() {
    let rig = rig().await;
    // Written Title - Artist: read that way, both songs are in the library.
    let backward = "Teardrop - Massive Attack\nHalo - Beyonce\nNope - Nobody\n";
    let file = rig
        .service
        .add_file("bob", "Backward.txt", backward.as_bytes())
        .await;
    assert!(file.ok, "{}", file.message);
    let detail = rig
        .service
        .detail("bob", file.list_id.as_deref().unwrap_or_default())
        .expect("the list");
    assert_eq!(detail.list.name, "Backward");
    assert_eq!((detail.list.have, detail.list.missing), (2, 1));
    assert_eq!(detail.tracks[0].artist, "Massive Attack");
    assert_eq!(detail.tracks[0].title, "Teardrop");

    // Written Artist - Title: kept that way round.
    let forward = rig
        .service
        .add_text(
            "bob",
            Some("Forward"),
            "Massive Attack - Teardrop\nBeyonce - Halo\n",
        )
        .await;
    assert!(forward.ok, "{}", forward.message);
    let detail = rig
        .service
        .detail("bob", forward.list_id.as_deref().unwrap_or_default())
        .expect("the list");
    assert_eq!((detail.list.have, detail.list.missing), (2, 0));
    assert_eq!(detail.tracks[1].artist, "Beyonce");
}

#[tokio::test]
async fn pasted_text_is_a_list_of_its_own_name_and_says_what_it_needs() {
    let rig = rig().await;
    let pasted = rig.service.add_text("bob", None, "1. Beyonce - Halo\n").await;
    assert!(pasted.ok, "{}", pasted.message);
    assert_eq!(pasted.message, "Added Pasted list, 1 songs.");
    assert_eq!(Rig::list(&rig.service.overview("bob"), "Pasted list").have, 1);
    // The same name again replaces it.
    let again = rig
        .service
        .add_text("bob", Some("  "), "Massive Attack - Teardrop\nBeyonce - Halo\n")
        .await;
    assert!(again.ok, "{}", again.message);
    assert_eq!(rig.service.overview("bob").lists.len(), 1);

    let empty = rig
        .service
        .add_text("bob", Some("Nothing"), "\n# only a note\n")
        .await;
    assert!(!empty.ok);
    assert_eq!(empty.message, crate::services::imports::text_list::NO_SONGS);
}

#[tokio::test]
async fn the_overview_says_who_approves_only_when_a_member_waits_for_approval() {
    use crate::services::family::test_support::{World, member};
    use crate::services::imports::ImportFamily;
    use octo_core::family::abilities::Preset;

    let rig = rig().await;
    let world = World::new(None);
    world.family.upsert_member(member("alice", Preset::Listener, 6));
    world.family.upsert_member(member("bob", Preset::Member, 7));
    let mut quick = member("cara", Preset::Listener, 8);
    quick.edits.insert("AutoApprove".into(), serde_json::json!(true));
    world.family.upsert_member(quick);
    let (requests, _fetcher) = world.list_requests();
    rig.service.use_family(ImportFamily {
        gate: world.gate(),
        requests: Arc::downgrade(&requests),
    });

    let alice = serde_json::to_value(rig.service.overview("alice")).expect("json");
    assert_eq!(
        alice["approval"],
        serde_json::json!({"needed": true, "by": "winters"})
    );
    for (user, why) in [
        ("bob", "adds songs at once"),
        ("cara", "requests approved at once"),
        ("winters", "the owner"),
        ("stranger", "outside the family"),
    ] {
        let view = serde_json::to_value(rig.service.overview(user)).expect("json");
        assert!(view.get("approval").is_none(), "{user} ({why}): {view}");
    }

    // With Family off, nobody waits.
    let mut off = (*world.settings.current()).clone();
    off.family.enabled = false;
    world.settings.set(off);
    let alice = serde_json::to_value(rig.service.overview("alice")).expect("json");
    assert!(alice.get("approval").is_none(), "{alice}");
}

/// How many songs of one person the queue holds.
fn queued_count(rig: &Rig, owner: &str) -> usize {
    rig.queue.snapshot(Some(owner)).len()
}

/// A rig whose library holds Portishead's "Roads" only under a number, tagged with its
/// recording: only the ISRC's recordings can find it.
async fn coded_rig(answer: Option<Vec<IsrcRecording>>, asked: Arc<AtomicUsize>) -> Rig {
    let ask: IsrcRecordings = Arc::new(move |_isrc: String| {
        asked.fetch_add(1, Ordering::SeqCst);
        let answer = answer.clone();
        Box::pin(async move { answer })
    });
    let rig = rig_with(Arc::new(ImportStore::default()), Some(ask)).await;
    let mut tagged = row(
        "nd-roads",
        "Portishead",
        "Track 05",
        Some(305),
        Some("Dummy"),
        "flac",
        900,
    );
    tagged.recording_id = Some("rec-roads".into());
    rig.library.lock().push(tagged);
    rig
}

fn coded_list(rig: &Rig, owner: &str, isrc: &str) -> String {
    let mut roads = song("k-roads", "Roads", "Portishead", 305);
    roads.isrc = Some(isrc.into());
    rig.store
        .save(ImportList {
            id: format!("{owner}-coded"),
            owner: owner.into(),
            tracks: vec![roads],
            ..Default::default()
        })
        .id
}

#[tokio::test]
async fn a_learning_round_finds_a_copy_only_the_isrc_names_and_matches_again() {
    let asked = Arc::new(AtomicUsize::new(0));
    let rig = coded_rig(
        Some(vec![IsrcRecording {
            id: "rec-roads".into(),
            title: "Roads".into(),
            seconds: Some(305),
        }]),
        asked.clone(),
    )
    .await;
    let id = coded_list(&rig, "alice", "GBAAA9400010");
    rig.service.match_and_follow("alice").await;
    assert_eq!(asked.load(Ordering::SeqCst), 0, "a match never asks");
    rig.service.learn_once().await;
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    assert_eq!(*rig.service.rematch.lock(), ["alice"]);
    rig.service.match_and_follow("alice").await;
    let list = rig.store.get("alice", &id).expect("the list");
    assert_eq!(list.tracks[0].library_id.as_deref(), Some("nd-roads"));
}

#[tokio::test]
async fn an_answer_naming_no_library_file_matches_nobody_again() {
    let asked = Arc::new(AtomicUsize::new(0));
    let rig = coded_rig(
        Some(vec![IsrcRecording {
            id: "rec-elsewhere".into(),
            title: "Roads".into(),
            seconds: Some(305),
        }]),
        asked.clone(),
    )
    .await;
    coded_list(&rig, "alice", "GBAAA9400010");
    rig.service.match_and_follow("alice").await;
    rig.service.learn_once().await;
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    assert!(rig.service.rematch.lock().is_empty());
}

#[tokio::test]
async fn a_busy_music_database_matches_nobody_again_and_is_asked_next_round() {
    let asked = Arc::new(AtomicUsize::new(0));
    let rig = coded_rig(None, asked.clone()).await;
    coded_list(&rig, "alice", "GBAAA9400010");
    rig.service.match_and_follow("alice").await;
    rig.service.learn_once().await;
    rig.service.learn_once().await;
    assert_eq!(asked.load(Ordering::SeqCst), 2);
    assert!(rig.service.rematch.lock().is_empty());
}

#[tokio::test]
async fn everyone_waiting_is_asked_in_one_round() {
    let asked = Arc::new(AtomicUsize::new(0));
    let rig = coded_rig(Some(Vec::new()), asked.clone()).await;
    coded_list(&rig, "alice", "GBAAA9400010");
    coded_list(&rig, "bob", "GBAAA9400011");
    rig.service.match_and_follow("alice").await;
    rig.service.match_and_follow("bob").await;
    rig.service.learn_once().await;
    assert_eq!(asked.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn learning_never_holds_up_the_loop() {
    let ask: IsrcRecordings =
        Arc::new(|_isrc: String| Box::pin(futures::future::pending::<Option<Vec<IsrcRecording>>>()));
    let rig = rig_with(Arc::new(ImportStore::default()), Some(ask)).await;
    coded_list(&rig, "alice", "GBAAA9400010");
    rig.service.match_and_follow("alice").await;
    let pass = tokio::time::timeout(std::time::Duration::from_secs(1), rig.service.loop_once()).await;
    assert!(
        matches!(pass, Ok(Ok(()))),
        "the pass finished while the music database said nothing"
    );
}

#[tokio::test]
async fn the_loop_runs_one_learning_round_at_a_time() {
    let asked = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(tokio::sync::Notify::new());
    let (counted, held) = (asked.clone(), gate.clone());
    let ask: IsrcRecordings = Arc::new(move |_isrc: String| {
        counted.fetch_add(1, Ordering::SeqCst);
        let held = held.clone();
        Box::pin(async move {
            held.notified().await;
            Some(Vec::new())
        })
    });
    let rig = rig_with(Arc::new(ImportStore::default()), Some(ask)).await;
    coded_list(&rig, "alice", "GBAAA9400010");
    rig.service.match_and_follow("alice").await;
    rig.service.loop_once().await.expect("a pass");
    rig.service.loop_once().await.expect("a pass");
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(asked.load(Ordering::SeqCst), 1, "one round at a time");
    gate.notify_waiters();
    rig.service.drain_learner().await;
    assert_eq!(asked.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn learning_picks_up_after_a_restart() {
    let asked = Arc::new(AtomicUsize::new(0));
    let rig = coded_rig(Some(Vec::new()), asked.clone()).await;
    coded_list(&rig, "alice", "GBAAA9400010");
    // No match since the start: the first pass finds the waiting list by itself.
    rig.service.loop_once().await.expect("a pass");
    rig.service.drain_learner().await;
    assert_eq!(asked.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn removing_a_list_forgets_its_isrc_answers() {
    let asked = Arc::new(AtomicUsize::new(0));
    let rig = coded_rig(
        Some(vec![IsrcRecording {
            id: "rec-roads".into(),
            title: "Roads".into(),
            seconds: Some(305),
        }]),
        asked.clone(),
    )
    .await;
    let id = coded_list(&rig, "alice", "GBAAA9400010");
    rig.service.match_and_follow("alice").await;
    rig.service.learn_once().await;
    assert!(rig.service.matcher().knows_isrc_for_tests("GBAAA9400010"));
    rig.service.remove("alice", &id);
    assert!(
        !rig.service.matcher().knows_isrc_for_tests("GBAAA9400010"),
        "its answer is gone"
    );
}

#[tokio::test]
async fn a_round_that_stops_halfway_keeps_everyone_waiting() {
    let ask: IsrcRecordings = Arc::new(|isrc: String| {
        Box::pin(async move {
            if isrc == "GBAAA9400011" {
                futures::future::pending::<()>().await;
            }
            Some(Vec::new())
        })
    });
    let rig = rig_with(Arc::new(ImportStore::default()), Some(ask)).await;
    coded_list(&rig, "alice", "GBAAA9400010");
    coded_list(&rig, "bob", "GBAAA9400011");
    rig.service.match_and_follow("alice").await;
    rig.service.match_and_follow("bob").await;
    let service = Arc::clone(&rig.service);
    let round = tokio::spawn(async move { service.learn_once().await });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    round.abort();
    let waiting = rig.service.learning.lock().clone();
    assert!(waiting.iter().any(|u| u == "bob"), "{waiting:?}");
}

#[tokio::test]
async fn getting_the_missing_songs_never_waits_for_the_music_database() {
    let asked = Arc::new(AtomicUsize::new(0));
    let rig = coded_rig(None, asked.clone()).await;
    let id = coded_list(&rig, "alice", "GBAAA9400010");
    rig.service.match_and_follow("alice").await;
    rig.service.set_get_missing("alice", &id, true);
    assert_eq!(queued_count(&rig, "alice"), 1);
    assert_eq!(asked.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn an_isrc_that_never_gets_an_answer_keeps_nobody_else_waiting() {
    let asked: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen = asked.clone();
    let ask: IsrcRecordings = Arc::new(move |isrc: String| {
        seen.lock().push(isrc.clone());
        Box::pin(async move { (isrc != "GBAAA9400010").then(Vec::new) })
    });
    let rig = rig_with(Arc::new(ImportStore::default()), Some(ask)).await;
    coded_list(&rig, "alice", "GBAAA9400010");
    coded_list(&rig, "bob", "GBAAA9400011");
    rig.service.match_and_follow("alice").await;
    rig.service.match_and_follow("bob").await;
    rig.service.learn_once().await;
    assert_eq!(
        *asked.lock(),
        ["GBAAA9400010"],
        "the round stops at the first question with no answer"
    );
    rig.service.learn_once().await;
    assert_eq!(
        asked.lock().get(1).map(String::as_str),
        Some("GBAAA9400011"),
        "bob goes first in the next round"
    );
}

#[tokio::test]
async fn a_song_held_for_musicbrainz_puts_its_owner_in_the_next_learning_round() {
    let rig = rig().await;
    rig.trickle.configure(|seams| {
        seams.held = Arc::new(|jobs| {
            let places: std::collections::HashSet<usize> = (0..jobs.len()).collect();
            Box::pin(async move { places })
        });
    });
    rig.queue
        .add("carol", &[song("k-roads", "Roads", "Portishead", 305)]);
    rig.trickle.tick().await;
    rig.trickle.drain().await;
    assert_eq!(*rig.service.learning.lock(), ["carol"]);
}

#[tokio::test]
async fn a_waiting_song_whose_isrc_no_list_holds_is_still_asked_about_and_its_answer_kept() {
    let asked = Arc::new(AtomicUsize::new(0));
    let rig = coded_rig(
        Some(vec![IsrcRecording {
            id: "rec-roads".into(),
            title: "Roads".into(),
            seconds: Some(305),
        }]),
        asked.clone(),
    )
    .await;
    let mut roads = song("k-roads", "Roads", "Portishead", 305);
    roads.isrc = Some("GBAAA9400010".into());
    rig.queue.add("alice", &[roads]);
    rig.service.learn_later("alice");
    rig.service.learn_once().await;
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    assert!(
        rig.service.matcher().knows_isrc_for_tests("GBAAA9400010"),
        "kept while the song waits"
    );
}

#[tokio::test]
async fn adding_a_link_or_a_list_forgets_answers_no_list_holds() {
    let asked = Arc::new(AtomicUsize::new(0));
    let rig = coded_rig(
        Some(vec![IsrcRecording {
            id: "rec-roads".into(),
            title: "Roads".into(),
            seconds: Some(305),
        }]),
        asked,
    )
    .await;
    let id = coded_list(&rig, "alice", "GBAAA9400010");
    rig.service.match_and_follow("alice").await;
    rig.service.learn_once().await;
    assert!(rig.service.matcher().knows_isrc_for_tests("GBAAA9400010"));
    rig.store.remove("alice", &id);
    rig.service
        .add_link("alice", &format!("https://open.spotify.com/playlist/{THEIRS}"))
        .await
        .expect("the link");
    assert!(
        !rig.service.matcher().knows_isrc_for_tests("GBAAA9400010"),
        "adding a link forgets it"
    );

    let id = coded_list(&rig, "alice", "GBAAA9400010");
    rig.service.match_and_follow("alice").await;
    rig.service.learn_once().await;
    assert!(rig.service.matcher().knows_isrc_for_tests("GBAAA9400010"));
    rig.store.remove("alice", &id);
    assert!(
        rig.service
            .add_text("alice", Some("Notes"), "Massive Attack - Teardrop")
            .await
            .ok
    );
    assert!(
        !rig.service.matcher().knows_isrc_for_tests("GBAAA9400010"),
        "saving a list forgets it"
    );
}

#[tokio::test]
async fn removing_a_list_takes_its_answers_out_of_the_answers_file() {
    let dir = tempfile::tempdir().expect("a folder");
    let file = dir.path().join("imports-isrc.json");
    let ask: IsrcRecordings = Arc::new(|_isrc: String| {
        Box::pin(async {
            Some(vec![IsrcRecording {
                id: "rec-roads".into(),
                title: "Roads".into(),
                seconds: Some(305),
            }])
        })
    });
    let rig = rig_with_file(Arc::new(ImportStore::default()), Some(ask), Some(file.clone())).await;
    let id = coded_list(&rig, "alice", "GBAAA9400010");
    rig.service.match_and_follow("alice").await;
    rig.service.learn_once().await;
    let kept = std::fs::read_to_string(&file).expect("the answers file");
    assert!(kept.contains("GBAAA9400010"), "{kept}");
    rig.service.remove("alice", &id);
    let kept = std::fs::read_to_string(&file).expect("the answers file");
    assert!(!kept.contains("GBAAA9400010"), "{kept}");
}

#[tokio::test]
async fn a_loop_pass_forgets_an_answer_nothing_holds_any_more() {
    let asked = Arc::new(AtomicUsize::new(0));
    let rig = coded_rig(
        Some(vec![IsrcRecording {
            id: "rec-roads".into(),
            title: "Roads".into(),
            seconds: Some(305),
        }]),
        asked,
    )
    .await;
    let mut roads = song("k-roads", "Roads", "Portishead", 305);
    roads.isrc = Some("GBAAA9400010".into());
    rig.queue.add("alice", &[roads]);
    rig.service.learn_later("alice");
    rig.service.learn_once().await;
    assert!(rig.service.matcher().knows_isrc_for_tests("GBAAA9400010"));
    rig.queue.update("alice", "k-roads", |job| {
        job.state = import_track_states::DONE.to_string()
    });
    assert!(rig.service.learning.lock().is_empty(), "no learning round runs");
    rig.service.loop_once().await.expect("a pass");
    assert!(
        !rig.service.matcher().knows_isrc_for_tests("GBAAA9400010"),
        "the pass forgot it"
    );
}

#[tokio::test]
async fn an_answer_learned_while_the_forget_looks_is_kept() {
    let asked = Arc::new(AtomicUsize::new(0));
    let rig = coded_rig(Some(Vec::new()), asked).await;
    let (store, matcher) = (rig.store.clone(), Arc::clone(rig.service.matcher()));
    // Between the look at what is held and the forget, a list holding the ISRC is saved and
    // the ISRC answered.
    *rig.service.after_held_look.lock() = Some(Box::new(move || {
        let mut roads = song("k-roads", "Roads", "Portishead", 305);
        roads.isrc = Some("GBAAA9400010".into());
        store.save(ImportList {
            id: "alice-coded".into(),
            owner: "alice".into(),
            tracks: vec![roads],
            ..Default::default()
        });
        matcher.answer_for_tests(
            "GBAAA9400010",
            vec![IsrcRecording {
                id: "rec-roads".into(),
                title: "Roads".into(),
                seconds: Some(305),
            }],
        );
    }));
    rig.service.forget_unheld_answers();
    assert!(
        rig.service.matcher().knows_isrc_for_tests("GBAAA9400010"),
        "the answer learned meanwhile stays"
    );
}

#[tokio::test]
async fn the_trickle_names_its_state_in_words() {
    let rig = rig().await;
    let view = serde_json::to_value(rig.service.overview("alice")).expect("json");
    assert_eq!(view["trickle"]["state"], "idle");
    assert_eq!(view["trickle"]["label"], "Nothing to fetch");
}

#[tokio::test]
async fn under_stream_only_getting_missing_songs_is_refused_and_streaming_still_works() {
    use crate::services::outside_music::{STREAM_ONLY_SAVES, set_outside_music};
    use octo_core::settings::OutsideMusic;

    let rig = rig().await;
    let overview = rig.saved_from_spotify().await;
    let road = Rig::list(&overview, "Road trip").id.clone();
    set_outside_music(&rig.service.settings, OutsideMusic::StreamOnly);

    let asked = rig.service.set_get_missing("alice", &road, true);
    assert!(!asked.ok);
    assert_eq!(asked.message, STREAM_ONLY_SAVES);
    let missing: Vec<String> = rig
        .store
        .get("alice", &road)
        .expect("the list")
        .tracks
        .iter()
        .filter(|track| track.library_id.is_none())
        .map(|track| track.key.clone())
        .collect();
    assert!(!missing.is_empty());
    let chosen = rig.service.get_songs("alice", &road, &missing);
    assert!(!chosen.ok);
    assert_eq!(chosen.message, STREAM_ONLY_SAVES);
    for answer in [
        rig.service.retry("alice", None),
        rig.service.pause("alice", false),
    ] {
        assert!(!answer.ok);
        assert_eq!(answer.message, STREAM_ONLY_SAVES);
    }
    assert!(rig.service.pause("alice", true).ok, "pausing is always fine");
    assert!(rig.queue.snapshot(None).is_empty());
    assert!(
        rig.service.set_streaming("alice", &road, true).ok,
        "streaming keeps working"
    );

    set_outside_music(&rig.service.settings, OutsideMusic::StreamAndSave);
    assert!(rig.service.set_get_missing("alice", &road, true).ok);
    assert_eq!(rig.queue.snapshot(Some("alice")).len(), 1);
}

#[tokio::test]
async fn a_migration_queues_no_missing_tracks_while_songs_found_online_are_not_saved() {
    use crate::services::outside_music::{OUTSIDE_OFF, STREAM_ONLY_SAVES, set_outside_music};
    use octo_core::settings::OutsideMusic;

    let rig = rig().await;
    let tracks = [ImportTrack {
        key: "migration:teardrop".into(),
        title: "Teardrop".into(),
        artist: "Massive Attack".into(),
        album: Some("Mezzanine".into()),
        ..Default::default()
    }];
    for (mode, words) in [
        (OutsideMusic::Off, OUTSIDE_OFF),
        (OutsideMusic::StreamOnly, STREAM_ONLY_SAVES),
    ] {
        set_outside_music(&rig.service.settings, mode);
        let refused = rig
            .service
            .enqueue_migration_tracks("alice", &tracks)
            .expect_err("refused while songs found online are not saved");
        assert_eq!(refused.words(), words, "{mode:?}");
        assert!(rig.queue.snapshot(None).is_empty(), "{mode:?}");
    }

    set_outside_music(&rig.service.settings, OutsideMusic::StreamAndSave);
    assert_eq!(rig.service.enqueue_migration_tracks("alice", &tracks), Ok(1));
    assert_eq!(rig.queue.snapshot(Some("alice")).len(), 1);
}

#[tokio::test]
async fn under_off_a_list_cannot_become_a_streaming_playlist() {
    use crate::services::outside_music::{OUTSIDE_OFF, set_outside_music};
    use octo_core::settings::OutsideMusic;

    let rig = rig().await;
    let overview = rig.saved_from_spotify().await;
    let road = Rig::list(&overview, "Road trip").id.clone();
    set_outside_music(&rig.service.settings, OutsideMusic::Off);

    let answer = rig.service.set_streaming("alice", &road, true);
    assert!(!answer.ok);
    assert_eq!(answer.message, OUTSIDE_OFF);
    assert!(
        rig.service.set_streaming("alice", &road, false).ok,
        "turning it off is fine"
    );
}

#[tokio::test]
async fn a_streaming_snapshot_with_auto_refresh_updates_without_downloading_and_refuses_non_links() {
    let rig = rig().await;
    let added = rig
        .service
        .add_link("alice", &format!("https://open.spotify.com/playlist/{THEIRS}"))
        .await
        .unwrap();
    let id = added.list_id.unwrap();
    assert!(rig.service.set_streaming("alice", &id, true).ok);
    let enabled = rig.service.set_auto_refresh("alice", &id, true);
    assert!(enabled.ok, "{}", enabled.message);
    assert!(rig.store.get("alice", &id).unwrap().auto_refresh);

    let file = rig
        .service
        .add_text("alice", Some("Manual"), "Massive Attack - Teardrop")
        .await;
    let file_id = file.list_id.unwrap();
    assert!(!rig.service.set_auto_refresh("alice", &file_id, true).ok);

    let calls = rig.calls().await;
    *rig.now.lock() += TimeDelta::days(7);
    rig.service.loop_once().await.unwrap();
    assert!(
        rig.calls().await.len() > calls.len(),
        "an opted-in streaming snapshot reads its link again on schedule"
    );
    let updated = rig.store.get("alice", &id).unwrap();
    assert!(updated.auto_refresh, "re-reading keeps the auto-refresh choice");
    assert!(updated.stream_without_downloading);
    assert!(!updated.keep_playlist);
    assert!(!updated.get_missing);
    assert!(rig.queue.snapshot(None).is_empty());
}

#[tokio::test]
async fn youtube_playlist_link_imports_pins_videos_and_refreshes_on_schedule() {
    let rig = rig().await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/playlist"))
        .and(wiremock::matchers::query_param("id", "PLytdemo12345"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "PLytdemo12345",
                "title": "Trap Mix",
                "by": "Fan Channel",
                "skipped": 0,
                "total": 2,
                "capped": false,
                "entries": [
                    {
                        "video_id": "dQw4w9WgXcQ",
                        "title": "JAEGER \u{2013} Overdue",
                        "channel": "Trap Nation",
                        "duration": 203
                    },
                    {
                        "video_id": "abcDEF12345",
                        "title": "Yesterday - Remastered 2009",
                        "channel": "The Beatles - Topic",
                        "duration": 125
                    }
                ]
            })),
        )
        .mount(&rig.server)
        .await;

    let added = rig
        .service
        .add_link("alice", "https://music.youtube.com/playlist?list=PLytdemo12345")
        .await
        .unwrap();
    assert!(added.ok, "{}", added.message);
    let id = added.list_id.unwrap();
    assert_eq!(id, "link-youtube-PLytdemo12345");
    assert_eq!(added.count, 2);

    let saved = rig.store.get("alice", &id).unwrap();
    assert_eq!(saved.source, import_sources::LINK);
    assert_eq!(
        saved.source_ref.as_deref(),
        Some("https://music.youtube.com/playlist?list=PLytdemo12345")
    );
    assert_eq!(saved.tracks[0].video_id.as_deref(), Some("dQw4w9WgXcQ"));
    assert_eq!(saved.tracks[0].seconds, Some(203));
    assert!(saved.tracks[0].video_length_only);
    assert_eq!(saved.tracks[0].artist, "JAEGER");
    assert_eq!(saved.tracks[0].title, "Overdue");
    assert_eq!(saved.tracks[1].artist, "The Beatles");
    assert_eq!(saved.tracks[1].title, "Yesterday - Remastered 2009");
    assert!(!saved.tracks[1].video_length_only);

    // Non-Topic upload keeps duration as listed stream_seconds only; Topic track keeps catalog duration.
    assert!(rig.service.set_streaming("alice", &id, true).ok);
    assert!(rig.service.set_auto_refresh("alice", &id, true).ok);
    let fan_routing = crate::services::imports::import_streaming::preview_routing(&saved.tracks[0]);
    assert_eq!(fan_routing.you_tube_id.as_deref(), Some("dQw4w9WgXcQ"));
    assert_eq!(
        fan_routing.video_pick,
        octo_core::soulseek::SoulseekRouting::VIDEO_IMPORTED
    );
    assert_eq!(fan_routing.duration, None);
    assert_eq!(fan_routing.stream_seconds, Some(203));
    let topic_routing = crate::services::imports::import_streaming::preview_routing(&saved.tracks[1]);
    assert_eq!(topic_routing.duration, Some(125));
    let short_id = crate::services::soulseek::ExternalIdRegistry::make_short_id(&fan_routing);
    assert_eq!(rig.service.preview_routing(&short_id), Some(fan_routing));

    let read_before = saved.read_utc;
    *rig.now.lock() += TimeDelta::days(7);
    rig.service.loop_once().await.unwrap();
    let refreshed = rig.store.get("alice", &id).unwrap();
    assert!(
        refreshed.read_utc > read_before,
        "scheduled refresh moves read_utc forward"
    );
    let bg_hits = rig
        .server
        .received_requests()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|req| req.url.path() == "/playlist" && req.url.query().is_some_and(|q| q.contains("bg=1")))
        .count();
    assert_eq!(bg_hits, 1, "scheduled refresh hits /playlist with bg=1");
}

#[tokio::test]
async fn unreachable_shim_during_refresh_advances_read_utc_without_blocking_other_lists() {
    let rig = rig().await;
    let closed = format!("http://{}", crate::services::test_support::refused_address());
    let (now, clock) = moving_clock();
    let down_service = ImportService::new(ImportParts {
        store: rig.store.clone(),
        likes: ImportLikes::new(None),
        queue: rig.queue.clone(),
        trickle: rig.trickle.clone(),
        matcher: rig.service.matcher().clone(),
        playlists: ImportPlaylists::new(rig.navidrome.clone() as Arc<dyn PlaylistNavidrome>),
        links: Arc::new(SpotifyLinkReader::with_base(
            SpotifyLinkReader::client(),
            &rig.server.uri(),
        )),
        youtube_links: Some(Arc::new(crate::services::imports::YouTubeLinkReader::with_base(
            crate::services::imports::YouTubeLinkReader::client(),
            &closed,
        ))),
        settings: Arc::new(SettingsStore::for_tests(AppSettings::default())),
        tracker: None,
    });
    down_service.set_clock(clock);

    let stale = *now.lock() - TimeDelta::days(2);
    rig.store.save(ImportList {
        id: "link-youtube-PLdown123".into(),
        owner: "alice".into(),
        name: "YT Down".into(),
        source: import_sources::LINK.into(),
        source_ref: Some("https://www.youtube.com/playlist?list=PLdown123".into()),
        read_utc: stale,
        auto_refresh: true,
        ..Default::default()
    });
    let sp = down_service
        .add_link("alice", &format!("https://open.spotify.com/playlist/{THEIRS}"))
        .await
        .unwrap();
    let sp_id = sp.list_id.unwrap();
    assert!(down_service.set_auto_refresh("alice", &sp_id, true).ok);
    rig.store.update("alice", &sp_id, |l| l.read_utc = stale);

    // Refresh pass succeeds despite the unreachable shim, moves the YouTube list's read_utc
    // forward, and still refreshes the Spotify list behind it.
    down_service.loop_once().await.unwrap();
    assert!(rig.store.get("alice", "link-youtube-PLdown123").unwrap().read_utc > stale);
    assert!(rig.store.get("alice", &sp_id).unwrap().read_utc > stale);
}

#[tokio::test]
async fn a_whole_list_is_never_cut_back_when_spotify_later_shows_only_part_of_it() {
    use super::super::spotify_link_reader::tests::embed_page_with_token;
    let rig = rig().await;
    let uris: Vec<_> = (1..=100)
        .map(|i| serde_json::json!({ "uri": format!("spotify:track:{i:022}") }))
        .collect();
    let mut owned = uris.clone();
    owned.extend((1..=40).map(
        |i| serde_json::json!({ "uri": format!("spotify:local:Own+Artist+{i}:Own+Album:Own+Song+{i}:200") }),
    ));
    Mock::given(path(format!("/embed/playlist/{THEIRS}")))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(embed_page_with_token(100, "Road trip"), "text/html"),
        )
        .with_priority(1)
        .mount(&rig.server)
        .await;
    Mock::given(path(format!("/playlist/v2/playlist/{THEIRS}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "length": owned.len(), "contents": { "items": owned }
        })))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&rig.server)
        .await;

    let added = rig
        .service
        .add_link("alice", &format!("https://open.spotify.com/playlist/{THEIRS}"))
        .await
        .unwrap();
    assert_eq!(added.message, "Added Road trip, 140 songs.");
    let id = added.list_id.unwrap();
    let whole = rig.store.get("alice", &id).unwrap();
    assert_eq!((whole.tracks.len(), whole.partial.as_deref()), (140, None));

    assert!(rig.service.set_auto_refresh("alice", &id, true).ok);
    *rig.now.lock() += TimeDelta::days(1);
    rig.service.loop_once().await.unwrap();

    let after = rig.store.get("alice", &id).unwrap();
    assert_eq!(after.tracks, whole.tracks);
    assert!(after.read_utc > whole.read_utc);
    assert!(
        after
            .partial
            .as_deref()
            .is_some_and(|note| note.contains("only 100 songs") && note.contains("kept the 140")),
        "{:?}",
        after.partial
    );
}

#[tokio::test]
async fn refresh_failure_surfaces_no_playable_and_unsupported_notes_in_partial() {
    use wiremock::matchers::{method, query_param};
    let rig = rig().await;
    let (now, clock) = moving_clock();
    let yt_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/playlist"))
        .and(query_param("id", "PLempty123456"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "PLempty123456",
            "title": "Empty List",
            "entries": [],
            "skipped": 2,
            "total": 2,
            "capped": false
        })))
        .mount(&yt_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/playlist"))
        .and(query_param("id", "PLunsup123456"))
        .respond_with(ResponseTemplate::new(404).set_body_string("Not Found"))
        .mount(&yt_server)
        .await;

    let service = ImportService::new(ImportParts {
        store: rig.store.clone(),
        likes: ImportLikes::new(None),
        queue: rig.queue.clone(),
        trickle: rig.trickle.clone(),
        matcher: rig.service.matcher().clone(),
        playlists: ImportPlaylists::new(rig.navidrome.clone() as Arc<dyn PlaylistNavidrome>),
        links: Arc::new(SpotifyLinkReader::with_base(
            SpotifyLinkReader::client(),
            &rig.server.uri(),
        )),
        youtube_links: Some(Arc::new(crate::services::imports::YouTubeLinkReader::with_base(
            crate::services::imports::YouTubeLinkReader::client(),
            &yt_server.uri(),
        ))),
        settings: Arc::new(SettingsStore::for_tests(AppSettings::default())),
        tracker: None,
    });
    service.set_clock(clock);

    let stale = *now.lock() - TimeDelta::days(2);
    rig.store.save(ImportList {
        id: "link-youtube-PLempty123456".into(),
        owner: "alice".into(),
        name: "Empty List".into(),
        source: import_sources::LINK.into(),
        source_ref: Some("https://www.youtube.com/playlist?list=PLempty123456".into()),
        read_utc: stale,
        auto_refresh: true,
        ..Default::default()
    });
    rig.store.save(ImportList {
        id: "link-youtube-PLunsup123456".into(),
        owner: "alice".into(),
        name: "Mix List".into(),
        source: import_sources::LINK.into(),
        source_ref: Some("https://www.youtube.com/playlist?list=PLunsup123456".into()),
        read_utc: stale,
        auto_refresh: true,
        ..Default::default()
    });

    service.loop_once().await.unwrap();

    let empty = rig.store.get("alice", "link-youtube-PLempty123456").unwrap();
    assert!(
        empty
            .partial
            .as_deref()
            .is_some_and(|n| n.contains("no playable")),
        "expected 'no playable' refresh note in partial, got {:?}",
        empty.partial
    );
    let unsup = rig.store.get("alice", "link-youtube-PLunsup123456").unwrap();
    assert!(
        unsup
            .partial
            .as_deref()
            .is_some_and(|n| n.contains("does not support")),
        "expected 'does not support' refresh note in partial, got {:?}",
        unsup.partial
    );
}

/// Liked songs become favorites as the library gets them, in whatever way it got them, and a
/// playlist that only shares the name on someone's page is nobody's likes.
#[tokio::test]
async fn liked_songs_become_favorites_as_the_library_gets_them() {
    use super::super::test_support::FakeLikeKeeper;
    let rig = rig().await;
    let keeper = Arc::new(FakeLikeKeeper::default());
    rig.service.likes().use_keeper(keeper.clone());
    let pass = async || {
        rig.service.loop_once().await.unwrap();
        rig.service.drain_liker().await;
    };
    let csv = "Title,Artist,Duration\nTeardrop,Massive Attack,331\nAngel,Massive Attack,379\n";
    let added = rig
        .service
        .add_file("bob", "Liked Songs (1).csv", csv.as_bytes())
        .await;
    assert_eq!(
        added.message,
        "Added Liked Songs (1), 2 songs. The 1 in your library goes into your favorites now, and the rest join them once they arrive."
    );
    pass().await;
    assert_eq!(keeper.ids_given(), ["nd-teardrop"]);
    assert!(rig.queue.snapshot(None).is_empty(), "a like asks for no download");

    rig.library.lock().push(row(
        "nd-angel",
        "Massive Attack",
        "Angel",
        Some(379),
        Some("Mezzanine"),
        "flac",
        900,
    ));
    pass().await;
    assert_eq!(
        keeper.ids_given().len(),
        1,
        "the library is not read again at every pass"
    );
    *rig.now.lock() += TimeDelta::days(1);
    rig.service.matcher().forget();
    pass().await;
    assert_eq!(keeper.ids_given(), ["nd-teardrop", "nd-angel"]);
    assert!(keeper.given.lock().iter().all(|(user, _)| user == "bob"));

    let link = format!("https://open.spotify.com/playlist/{THEIRS}");
    let added = rig.service.add_link("carol", &link).await.unwrap();
    rig.store.update("carol", &added.list_id.unwrap(), |list| {
        list.name = "Liked Songs".into()
    });
    pass().await;
    assert!(keeper.given.lock().iter().all(|(user, _)| user == "bob"));
}

/// Someone Octo cannot sign in as is told when their likes go in.
#[tokio::test]
async fn likes_that_wait_for_a_sign_in_say_so() {
    use super::super::test_support::FakeLikeKeeper;
    let rig = rig().await;
    let keeper = Arc::new(FakeLikeKeeper::default());
    keeper.signed_out.lock().insert("bob".into());
    rig.service.likes().use_keeper(keeper.clone());
    let text = "Massive Attack - Teardrop\nBeyonce - Halo\n";
    let added = rig.service.add_text("bob", Some("Liked Songs"), text).await;
    assert_eq!(
        added.message,
        "Added Liked Songs, 2 songs. They go into your favorites the next time bob opens a music app connected to Octo."
    );
    rig.service.loop_once().await.unwrap();
    rig.service.drain_liker().await;
    assert!(rig.service.likes().wants_sign_in("bob"));
    assert!(keeper.ids_given().is_empty());
}

/// Fails without the change: a deleted account only lost its likes, so its lists, queued
/// songs, pause and the import caches stayed, and the trickle went on fetching for it.
#[tokio::test]
async fn forgetting_a_person_leaves_nothing_of_theirs_and_fetches_nothing_more() {
    let rig = rig().await;
    rig.service.hold_everything_of("alice");
    rig.service.hold_everything_of("bob");
    assert_eq!(
        rig.service.held_of("alice"),
        [
            "lists",
            "queue",
            "paused",
            "likes",
            "songs",
            "rematch",
            "learning",
            "dirty_playlists",
            "playlist_retries"
        ]
    );
    rig.queue
        .add("carol", [song("carol-1", "Teardrop", "Massive Attack", 330)].iter());

    rig.service.forget_person("ALICE").await;
    rig.service.forget_person("carol").await;

    assert_eq!(rig.service.held_of("alice"), Vec::<&str>::new());
    assert_eq!(rig.service.held_of("bob").len(), 9, "Bob keeps all of his");
    assert!(rig.queue.snapshot(Some("carol")).is_empty());
    assert!(
        !rig.trickle.tick().await,
        "Bob is paused and nothing of Alice's or Carol's is left to start"
    );
}

/// Fails without the change: nothing counted the songs of a person's lists that cannot play
/// yet, each once, by what the server lets them do.
#[tokio::test]
async fn songs_waiting_counts_each_song_that_cannot_play_yet_once() {
    use octo_core::settings::OutsideMusic;

    let rig = rig().await;
    let missing = |key: &str| ImportTrack {
        key: key.into(),
        title: format!("Song {key}"),
        artist: "Artist".into(),
        ..Default::default()
    };
    let have = |key: &str| ImportTrack {
        library_id: Some(format!("nd-{key}")),
        ..missing(key)
    };
    let list = |owner: &str, id: &str, tracks: Vec<ImportTrack>, streaming: bool| ImportList {
        id: id.into(),
        owner: owner.into(),
        name: id.into(),
        source: import_sources::FILE.into(),
        tracks,
        stream_without_downloading: streaming,
        ..Default::default()
    };
    rig.store
        .save(list("alice", "file-a", vec![missing("k1"), missing("k2"), have("k3")], false));
    rig.store
        .save(list("alice", "file-b", vec![missing("k1"), missing("k4")], false));
    rig.store
        .save(list("alice", "file-c", vec![missing("k4"), missing("k5")], true));
    rig.store.save(list("bob", "file-d", vec![missing("k6")], false));

    assert_eq!(rig.service.list_count("ALICE"), 3);
    assert_eq!(
        rig.service.songs_waiting("alice"),
        2,
        "k1 once and k2; k3 is here, k4 and k5 play from the web"
    );
    rig.queue.add("alice", [missing("k2")].iter());
    assert_eq!(rig.service.songs_waiting("alice"), 1, "k2 is being kept");

    let mut settings = (*rig.service.settings.current()).clone();
    settings.imports.songs_per_hour = 0;
    rig.service.settings.set(settings.clone());
    assert_eq!(rig.service.songs_waiting("alice"), 2, "nothing is kept at 0 an hour");
    settings.imports.songs_per_hour = 20;
    settings.subsonic.outside_music = OutsideMusic::StreamOnly;
    rig.service.settings.set(settings.clone());
    assert_eq!(
        rig.service.songs_waiting("alice"),
        2,
        "no copies are kept while the server only streams"
    );
    settings.subsonic.outside_music = OutsideMusic::Off;
    rig.service.settings.set(settings);
    assert_eq!(
        rig.service.songs_waiting("alice"),
        0,
        "nothing can be done while outside music is off"
    );
    assert_eq!(rig.service.songs_waiting("nobody"), 0);
}

/// Fails without the change: a song queued for an account that only saves counted as on its
/// way, though the trickle never keeps it for them.
#[tokio::test]
async fn songs_queued_for_an_account_that_only_saves_still_wait() {
    use crate::services::family::test_support::{World, member};
    use crate::services::imports::ImportFamily;
    use octo_core::family::abilities::Preset;

    let rig = rig().await;
    let angel = song("k1", "Angel", "Massive Attack", 379);
    rig.store.save(ImportList {
        id: "file-a".into(),
        owner: "alice".into(),
        name: "A".into(),
        source: import_sources::FILE.into(),
        tracks: vec![angel.clone()],
        ..Default::default()
    });
    rig.queue.add("alice", [angel].iter());
    assert_eq!(rig.service.songs_waiting("alice"), 0);

    let world = World::new(None);
    let mut alice = member("alice", Preset::Listener, 6);
    alice
        .edits
        .insert("AddToLibrary".into(), serde_json::json!("SaveOnly"));
    world.family.upsert_member(alice);
    let (requests, _fetcher) = world.list_requests();
    rig.service.use_family(ImportFamily {
        gate: world.gate(),
        requests: Arc::downgrade(&requests),
    });
    assert_eq!(rig.service.songs_waiting("alice"), 1);
}
