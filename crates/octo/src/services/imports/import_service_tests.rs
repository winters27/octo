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

/// A kept list's partial note as an English reader reads it.
fn partial_of(list: &ImportList) -> Option<String> {
    list.partial
        .as_ref()
        .map(|partial| partial_words(partial, Lang::En))
}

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
        self.service.overview("alice", Lang::En)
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
    assert_eq!(
        liked.partial.as_deref(),
        Some(
            "Octo does not read Spotify accounts, so this list stays as it was. Export it with TuneMyMusic and import the file to bring it up to date, or remove it."
        )
    );
    let road = Rig::list(&overview, "Road trip");
    assert_eq!((road.have, road.missing), (1, 1));
    assert!(!road.can_refresh);

    let json = serde_json::to_value(&overview).expect("json");
    assert!(json.get("spotify").is_none(), "{json}");
    assert!(json.get("reading").is_none(), "{json}");

    // Read again: matched against the library, nothing asked of Spotify.
    let id = liked.id.clone();
    let again = rig.service.refresh("alice", &id).await.expect("answered");
    assert!(again.ok, "{}", again.message(Lang::En));
    assert_eq!(again.message(Lang::En), "Matched against your library again.");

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
    let overview = rig.service.overview("brandon", Lang::En);
    let liked = overview
        .lists
        .iter()
        .find(|l| l.source == import_sources::SPOTIFY_LIKED)
        .expect("the saved Liked Songs");
    assert!(liked.keep_playlist && liked.get_missing);
    assert!(!liked.can_refresh);
    assert_eq!(liked.partial, Some(account_list_note().render(Lang::En)));

    // It can be removed like any list.
    let removed = rig.service.remove("brandon", &liked.id);
    assert!(removed.ok, "{}", removed.message(Lang::En));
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
    let detail = rig.service.detail("alice", &road, Lang::En).expect("detail");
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
    assert!(made.ok, "{}", made.message(Lang::En));
    assert_eq!(rig.navidrome.playlist("pl1"), ["nd-halo"]);
    let overview = rig.service.overview("alice", Lang::En);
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
    let overview = rig.service.overview("alice", Lang::En);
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
    assert!(link.ok, "{}", link.message(Lang::En));
    assert_eq!(link.count, 3);

    let csv =
        "Track Name,Artist Name(s),Track Duration (ms)\nTeardrop,Massive Attack,330000\nNope,Nobody,1000\n";
    let file = rig
        .service
        .add_file("bob", "Gym.csv", csv.as_bytes(), Lang::En)
        .await;
    assert!(file.ok, "{}", file.message(Lang::En));
    let overview = rig.service.overview("bob", Lang::En);
    let gym = Rig::list(&overview, "Gym");
    assert_eq!((gym.have, gym.missing), (1, 1));
    assert!(!gym.can_refresh);
    assert!(rig.service.overview("alice", Lang::En).lists.is_empty());

    let bad = rig
        .service
        .add_file("bob", "x.csv", b"a,b\n1,2\n", Lang::En)
        .await;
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
    let refused = rig
        .service
        .add_file("bob", "Gym.csv", csv.as_bytes(), Lang::En)
        .await;
    assert!(!refused.ok);
    assert_eq!(
        refused.message(Lang::En),
        "That would make more than 500 lists, the most Octo keeps for one person. Remove some first."
    );
    assert!(
        rig.service
            .add_file("alice", "Gym.csv", csv.as_bytes(), Lang::En)
            .await
            .ok
    );
}

// ---- "Keep as playlist" after a failure -------------------------------------------------------

/// A playlist Navidrome would not take is tried again with a growing wait, not every pass, and
/// never leaves another empty playlist behind.
#[tokio::test]
async fn a_playlist_navidrome_would_not_take_waits_longer_each_time() {
    let rig = rig().await;
    let csv = "Track Name,Artist Name(s)\nTeardrop,Massive Attack\n";
    let added = rig
        .service
        .add_file("alice", "Gym.csv", csv.as_bytes(), Lang::En)
        .await;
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
    assert!(made.ok, "{}", made.message(Lang::En));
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
        languages: world.family.clone(),
    });

    let asked = rig.service.set_get_missing("alice", &road, true);
    assert!(asked.ok, "{}", asked.message(Lang::En));
    assert!(
        asked.message(Lang::En).starts_with("Asked for a copy"),
        "{}",
        asked.message(Lang::En)
    );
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
    assert!(approved.ok, "{}", approved.message(Lang::En));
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
        languages: world.family.clone(),
    });
    let refused = rig.service.set_get_missing("alice", &road, true);
    assert!(!refused.ok);
    assert_eq!(
        refused.message(Lang::En),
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
        languages: world.family.clone(),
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
        .add_file("bob", "Backward.txt", backward.as_bytes(), Lang::En)
        .await;
    assert!(file.ok, "{}", file.message(Lang::En));
    let detail = rig
        .service
        .detail("bob", file.list_id.as_deref().unwrap_or_default(), Lang::En)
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
            Lang::En,
        )
        .await;
    assert!(forward.ok, "{}", forward.message(Lang::En));
    let detail = rig
        .service
        .detail("bob", forward.list_id.as_deref().unwrap_or_default(), Lang::En)
        .expect("the list");
    assert_eq!((detail.list.have, detail.list.missing), (2, 0));
    assert_eq!(detail.tracks[1].artist, "Beyonce");
}

#[tokio::test]
async fn pasted_text_is_a_list_of_its_own_name_and_says_what_it_needs() {
    let rig = rig().await;
    let pasted = rig
        .service
        .add_text("bob", None, "1. Beyonce - Halo\n", Lang::En)
        .await;
    assert!(pasted.ok, "{}", pasted.message(Lang::En));
    assert_eq!(pasted.message(Lang::En), "Added Pasted list, 1 song.");
    assert_eq!(
        Rig::list(&rig.service.overview("bob", Lang::En), "Pasted list").have,
        1
    );
    // The same name again replaces it.
    let again = rig
        .service
        .add_text(
            "bob",
            Some("  "),
            "Massive Attack - Teardrop\nBeyonce - Halo\n",
            Lang::En,
        )
        .await;
    assert!(again.ok, "{}", again.message(Lang::En));
    assert_eq!(rig.service.overview("bob", Lang::En).lists.len(), 1);

    let empty = rig
        .service
        .add_text("bob", Some("Nothing"), "\n# only a note\n", Lang::En)
        .await;
    assert!(!empty.ok);
    assert_eq!(
        empty.message(Lang::En),
        "No songs found. Each line should read Artist - Title."
    );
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
        languages: world.family.clone(),
    });

    let alice = serde_json::to_value(rig.service.overview("alice", Lang::En)).expect("json");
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
        let view = serde_json::to_value(rig.service.overview(user, Lang::En)).expect("json");
        assert!(view.get("approval").is_none(), "{user} ({why}): {view}");
    }

    // With Family off, nobody waits.
    let mut off = (*world.settings.current()).clone();
    off.family.enabled = false;
    world.settings.set(off);
    let alice = serde_json::to_value(rig.service.overview("alice", Lang::En)).expect("json");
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
            .add_text("alice", Some("Notes"), "Massive Attack - Teardrop", Lang::En)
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
    let view = serde_json::to_value(rig.service.overview("alice", Lang::En)).expect("json");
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
    assert_eq!(asked.message(Lang::En), STREAM_ONLY_SAVES);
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
    assert_eq!(chosen.message(Lang::En), STREAM_ONLY_SAVES);
    for answer in [
        rig.service.retry("alice", None),
        rig.service.pause("alice", false),
    ] {
        assert!(!answer.ok);
        assert_eq!(answer.message(Lang::En), STREAM_ONLY_SAVES);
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
    assert_eq!(answer.message(Lang::En), OUTSIDE_OFF);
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
    assert!(enabled.ok, "{}", enabled.message(Lang::En));
    assert!(rig.store.get("alice", &id).unwrap().auto_refresh);

    let file = rig
        .service
        .add_text("alice", Some("Manual"), "Massive Attack - Teardrop", Lang::En)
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
    assert!(added.ok, "{}", added.message(Lang::En));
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
    assert_eq!(
        rig.service.preview_routing(&short_id),
        Some(crate::services::imports::import_streaming::listed_routing(
            &saved.tracks[0]
        ))
    );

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
    assert_eq!(added.message(Lang::En), "Added Road trip, 140 songs.");
    let id = added.list_id.unwrap();
    let whole = rig.store.get("alice", &id).unwrap();
    assert_eq!((whole.tracks.len(), partial_of(&whole)), (140, None));

    assert!(rig.service.set_auto_refresh("alice", &id, true).ok);
    *rig.now.lock() += TimeDelta::days(1);
    rig.service.loop_once().await.unwrap();

    let after = rig.store.get("alice", &id).unwrap();
    assert_eq!(after.tracks, whole.tracks);
    assert!(after.read_utc > whole.read_utc);
    assert!(
        partial_of(&after)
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
        partial_of(&empty).is_some_and(|n| n.contains("no playable")),
        "expected 'no playable' refresh note in partial, got {:?}",
        empty.partial
    );
    assert_eq!(
        empty.partial.as_ref().and_then(PartialFacts::kind),
        Some(&PartialKind::LinkRefused(LinkRefusal::NoPlayableVideos))
    );
    let unsup = rig.store.get("alice", "link-youtube-PLunsup123456").unwrap();
    assert!(
        partial_of(&unsup).is_some_and(|n| n.contains("does not support")),
        "expected 'does not support' refresh note in partial, got {:?}",
        unsup.partial
    );
    assert_eq!(
        unsup.partial.as_ref().and_then(PartialFacts::kind),
        Some(&PartialKind::LinkRefused(LinkRefusal::ShimOutdated))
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
        .add_file("bob", "Liked Songs (1).csv", csv.as_bytes(), Lang::En)
        .await;
    assert_eq!(
        added.message(Lang::En),
        "Added Liked Songs (1), 2 songs. 1 on this server · 1 plays from the web. The 1 in your library goes into your favorites now, and the rest join them once they arrive."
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
    let added = rig
        .service
        .add_text("bob", Some("Liked Songs"), text, Lang::En)
        .await;
    assert_eq!(
        added.message(Lang::En),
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
    rig.queue.add(
        "carol",
        [song("carol-1", "Teardrop", "Massive Attack", 330)].iter(),
    );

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
    rig.store.save(list(
        "alice",
        "file-a",
        vec![missing("k1"), missing("k2"), have("k3")],
        false,
    ));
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
    assert_eq!(
        rig.service.songs_waiting("alice"),
        2,
        "nothing is kept at 0 an hour"
    );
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
        languages: world.family.clone(),
    });
    assert_eq!(rig.service.songs_waiting("alice"), 1);
}

/// A list of `owner`'s that Octo has matched: `have` on this server (as `nd-<key>`), `missing`
/// not.
fn matched_list(owner: &str, id: &str, have: &[&str], missing: &[&str], streaming: bool) -> ImportList {
    let track = |key: &&str, here: bool| ImportTrack {
        key: (*key).to_string(),
        title: format!("Song {key}"),
        artist: "Artist".to_string(),
        library_id: here.then(|| format!("nd-{key}")),
        ..Default::default()
    };
    ImportList {
        id: id.to_string(),
        owner: owner.to_string(),
        name: id.to_string(),
        source: import_sources::FILE.to_string(),
        tracks: have
            .iter()
            .map(|key| track(key, true))
            .chain(missing.iter().map(|key| track(key, false)))
            .collect(),
        stream_without_downloading: streaming,
        matched_utc: Some(Utc::now()),
        ..Default::default()
    }
}

/// Family over the rig, with `alice` a member of `preset` with `edits`, and requests that only
/// record the lists they would fetch.
fn alice_in_family(
    rig: &Rig,
    preset: octo_core::family::abilities::Preset,
    edits: &[(&str, serde_json::Value)],
) -> (
    crate::services::family::test_support::World,
    Arc<RequestService>,
    Arc<crate::services::family::test_support::ListFetcher>,
) {
    let world = crate::services::family::test_support::World::new(None);
    let mut alice = crate::services::family::test_support::member("alice", preset, 6);
    for (key, value) in edits {
        alice.edits.insert((*key).to_string(), value.clone());
    }
    world.family.upsert_member(alice);
    let (requests, fetcher) = world.list_requests();
    rig.service.use_family(crate::services::imports::ImportFamily {
        gate: world.gate(),
        requests: Arc::downgrade(&requests),
        languages: world.family.clone(),
    });
    (world, requests, fetcher)
}

/// Fails without the change: a new list started with streaming off, so its songs not on this
/// server could not be heard until someone found the switch.
#[tokio::test]
async fn new_lists_play_from_the_web_unless_outside_music_is_off() {
    use crate::services::outside_music::set_outside_music;
    use octo_core::settings::OutsideMusic;

    let rig = rig().await;
    let added = rig
        .service
        .add_text(
            "bob",
            Some("Gym"),
            "Massive Attack - Teardrop\nNobody - Nothing\n",
            Lang::En,
        )
        .await;
    let id = added.list_id.clone().expect("an id");
    assert_eq!(added.list_ids, std::slice::from_ref(&id));
    let streams = |id: &str| {
        rig.store
            .get("bob", id)
            .expect("the list")
            .stream_without_downloading
    };
    assert!(streams(&id));
    assert!(rig.service.set_streaming("bob", &id, false).ok);
    rig.service
        .add_text("bob", Some("Gym"), "Massive Attack - Teardrop\n", Lang::En)
        .await;
    assert!(!streams(&id), "a list read again keeps its own choice");
    let link = rig
        .service
        .add_link("bob", &format!("https://open.spotify.com/playlist/{THEIRS}"))
        .await
        .expect("answered");
    let link_id = link.list_id.clone().expect("an id");
    assert_eq!(link.list_ids, std::slice::from_ref(&link_id));
    assert!(streams(&link_id), "a list from a link plays from the web too");

    set_outside_music(&rig.service.settings, OutsideMusic::Off);
    let quiet = rig
        .service
        .add_text("bob", Some("Quiet"), "Nobody - Nothing\n", Lang::En)
        .await;
    assert!(!streams(quiet.list_id.as_deref().expect("an id")));
}

/// Fails without the change: the answer after a file came in named only how many rows it had,
/// not how many songs are here and how many play from the web, each once.
#[tokio::test]
async fn the_sent_answer_counts_each_song_once_by_where_it_plays() {
    use crate::services::outside_music::set_outside_music;
    use octo_core::settings::OutsideMusic;

    let rig = rig().await;
    let csv = "Track Name,Artist Name(s)\nTeardrop,Massive Attack\nNothing,Nobody\nTeardrop,Massive Attack\n";
    let added = rig
        .service
        .add_file("bob", "Road trip.csv", csv.as_bytes(), Lang::En)
        .await;
    assert_eq!(
        added.message(Lang::En),
        "Added Road trip, 3 songs. 1 on this server · 1 plays from the web."
    );
    let here = rig
        .service
        .add_text("bob", Some("Home"), "Massive Attack - Teardrop\n", Lang::En)
        .await;
    assert_eq!(
        here.message(Lang::En),
        "Added Home, 1 song.",
        "nothing more to say when every song is here"
    );

    set_outside_music(&rig.service.settings, OutsideMusic::Off);
    let quiet = rig
        .service
        .add_text(
            "bob",
            Some("Quiet"),
            "Massive Attack - Teardrop\nNobody - Nothing\nSomebody - Something\n",
            Lang::En,
        )
        .await;
    assert_eq!(
        quiet.message(Lang::En),
        "Added Quiet, 3 songs. 1 on this server · 2 not on this server. Songs found online are off on this server."
    );
}

/// Fails without the change: a kid's lists played songs from the web, whose explicit mark
/// nobody can check, and their rows named those songs.
#[tokio::test]
async fn a_kid_never_gets_songs_from_the_web_through_imports() {
    use octo_core::family::abilities::Preset;

    let rig = rig().await;
    let (_world, _requests, _fetcher) = alice_in_family(&rig, Preset::Kid, &[]);
    let added = rig
        .service
        .add_text(
            "alice",
            Some("Gym"),
            "Massive Attack - Teardrop\nNobody - Nothing\n",
            Lang::En,
        )
        .await;
    let id = added.list_id.clone().expect("an id");
    assert_eq!(
        added.message(Lang::En),
        "Added Gym, 2 songs. 1 on this server · 1 not on this server yet."
    );
    let streams = || {
        rig.store
            .get("alice", &id)
            .expect("the list")
            .stream_without_downloading
    };
    assert!(!streams());
    for refused in [
        rig.service.set_streaming("alice", &id, true),
        rig.service.stream_all("alice"),
    ] {
        assert!(!refused.ok);
        assert_eq!(
            refused.message(Lang::En),
            "Songs from the web can’t be checked for clean words, so they don’t play on accounts set to clean songs only."
        );
    }
    assert!(!streams());
    assert!(
        rig.service.set_streaming("alice", &id, false).ok,
        "turning it off is fine"
    );
    assert!(!rig.service.plays_from_web_for("alice"));
    assert!(rig.service.plays_from_web_for("bob"));

    rig.store
        .update("alice", &id, |list| list.stream_without_downloading = true);
    let rows: Vec<Option<String>> = rig
        .service
        .detail("alice", &id, Lang::En)
        .expect("the list")
        .tracks
        .into_iter()
        .map(|row| row.song_id)
        .collect();
    assert_eq!(rows, [Some("nd-teardrop".to_string()), None]);
}

/// Fails without the change: a row of a streaming list named no song, so an app could not start
/// the list's playlist at the row someone pressed.
#[tokio::test]
async fn a_streaming_lists_rows_name_the_song_each_plays_as() {
    let rig = rig().await;
    rig.store
        .save(matched_list("bob", "file-a", &["k1"], &["k2"], true));
    rig.store
        .save(matched_list("bob", "file-b", &["k1"], &["k2"], false));
    let missing = rig.store.get("bob", "file-a").expect("the list").tracks[1].clone();
    let preview =
        ExternalIdRegistry::make_short_id(&super::super::import_streaming::preview_routing(&missing));
    let ids: Vec<Option<String>> = rig
        .service
        .detail("bob", "file-a", Lang::En)
        .expect("the list")
        .tracks
        .into_iter()
        .map(|row| row.song_id)
        .collect();
    assert_eq!(ids, [Some("nd-k1".to_string()), Some(preview)]);
    let other = rig.service.detail("bob", "file-b", Lang::En).expect("the list");
    assert!(other.tracks.iter().all(|row| row.song_id.is_none()));
    let json = serde_json::to_value(&other.tracks[0]).expect("json");
    assert!(json.get("songId").is_none(), "{json}");
}

/// Fails without the change: lists could be turned to play from the web only one at a time,
/// and the answers spoke of snapshots and YouTube.
#[tokio::test]
async fn streaming_every_list_turns_on_each_matched_list_once() {
    use crate::services::outside_music::set_outside_music;
    use octo_core::settings::OutsideMusic;

    let rig = rig().await;
    rig.store.save(matched_list("bob", "file-a", &[], &["k1"], false));
    rig.store
        .save(matched_list("bob", "file-b", &["k0"], &["k2"], false));
    rig.store.save(matched_list("bob", "file-c", &[], &["k3"], true));
    rig.store.save(ImportList {
        matched_utc: None,
        ..matched_list("bob", "file-d", &[], &["k4"], false)
    });
    let streamed = rig.service.stream_all("bob");
    assert!(streamed.ok, "{}", streamed.message(Lang::En));
    assert_eq!(
        streamed.message(Lang::En),
        "Songs from 2 lists that aren't on this server now play from the web. 1 list waits until Octo has checked it against your library."
    );
    assert_eq!(streamed.count, 2);
    assert_eq!(streamed.list_ids, ["file-a", "file-b"]);
    assert!(
        !rig.store
            .get("bob", "file-d")
            .expect("the list")
            .stream_without_downloading,
        "a list nobody has matched yet waits"
    );
    let waits = rig.service.stream_all("bob");
    assert!(!waits.ok, "only a list nobody has matched yet is left");
    assert_eq!(
        waits.message(Lang::En),
        rig.service.matcher().problem().map_or_else(
            || "Octo has not checked your lists against your library yet. Try again in a moment.".to_string(),
            |problem| problem.render(Lang::En)
        )
    );
    rig.store
        .update("bob", "file-d", |list| list.matched_utc = Some(Utc::now()));
    let last = rig.service.stream_all("bob");
    assert_eq!((last.count, last.list_ids), (1, vec!["file-d".to_string()]));
    assert_eq!(
        rig.service.stream_all("bob").message(Lang::En),
        "Every list already plays from the web."
    );
    assert_eq!(
        rig.service
            .set_streaming("bob", "file-a", false)
            .message(Lang::En),
        "Songs not on this server no longer play from this list."
    );
    assert_eq!(
        rig.service.set_streaming("bob", "file-a", true).message(Lang::En),
        "Songs from this list that aren't on this server now play from the web."
    );

    set_outside_music(&rig.service.settings, OutsideMusic::Off);
    let refused = rig.service.stream_all("bob");
    assert!(!refused.ok);
    assert_eq!(
        refused.message(Lang::En),
        crate::services::outside_music::OUTSIDE_OFF
    );
}

/// Fails without the change: keeping every list's songs took one call per list, each queueing
/// and answering on its own, and nothing took them all back at once.
#[tokio::test]
async fn keeping_every_list_queues_once_and_stopping_takes_it_all_back() {
    let rig = rig().await;
    rig.store
        .save(matched_list("bob", "file-a", &["k0"], &["k1", "k2"], true));
    rig.store
        .save(matched_list("bob", "file-b", &[], &["k2", "k3"], false));
    rig.store.save(ImportList {
        matched_utc: None,
        ..matched_list("bob", "file-c", &[], &["k4"], false)
    });
    rig.store.save(ImportList {
        gone: true,
        ..matched_list("bob", "file-d", &[], &["k5"], false)
    });
    rig.store.save(matched_list("bob", "file-e", &["k0"], &[], false));

    let kept = rig.service.set_get_missing_all("bob", true);
    assert!(kept.ok, "{}", kept.message(Lang::En));
    assert_eq!(
        kept.message(Lang::En),
        "Octo will keep 3 songs here, up to 20 an hour. 1 list waits until Octo has checked it against your library."
    );
    assert_eq!(kept.count, 3);
    assert_eq!(kept.list_ids, ["file-a", "file-b"]);
    assert_eq!(kept.eta_hours, Some(1));
    let keeping = |id: &str| rig.store.get("bob", id).expect("the list").get_missing;
    assert!(keeping("file-a") && keeping("file-b"));
    assert!(!keeping("file-c") && !keeping("file-d") && !keeping("file-e"));
    assert_eq!(queued_count(&rig, "bob"), 3);

    let stopped = rig.service.set_get_missing_all("bob", false);
    assert_eq!(
        stopped.message(Lang::En),
        "Stopped. 3 waiting songs were taken back."
    );
    assert_eq!(stopped.count, 3);
    assert!(!keeping("file-a") && !keeping("file-b"));
    assert_eq!(queued_count(&rig, "bob"), 0);

    let fresh = self::rig().await;
    fresh.store.save(ImportList {
        matched_utc: None,
        ..matched_list("bob", "file-x", &[], &["k1"], false)
    });
    assert!(
        !fresh.service.set_get_missing_all("bob", true).ok,
        "nothing is kept on a guess"
    );
    assert_eq!(queued_count(&fresh, "bob"), 0);
}

/// Fails without the change: each list asked on its own, so a member with one request left
/// this week was refused from the second list on, and nothing said when they asked.
#[tokio::test]
async fn one_ask_keeps_every_list_whatever_is_left_of_the_week() {
    use octo_core::family::abilities::Preset;
    use octo_core::family::request::{RequestKind, RequestState};

    let rig = rig().await;
    let (_world, requests, _fetcher) = alice_in_family(
        &rig,
        Preset::Listener,
        &[("WeeklyRequestLimit", serde_json::json!(1))],
    );
    rig.store
        .save(matched_list("alice", "file-a", &[], &["k1", "k2"], true));
    rig.store
        .save(matched_list("alice", "file-b", &[], &["k2", "k3"], true));
    rig.store
        .save(matched_list("alice", "file-c", &[], &["k4"], false));
    assert_eq!(
        rig.service
            .overview("alice", Lang::En)
            .approval
            .and_then(|approval| approval.asked_utc),
        None
    );

    let asked = rig.service.set_get_missing_all("alice", true);
    assert!(asked.ok, "{}", asked.message(Lang::En));
    assert!(
        asked.message(Lang::En).starts_with("Asked for copies"),
        "{}",
        asked.message(Lang::En)
    );
    assert_eq!(asked.list_ids, ["file-a", "file-b", "file-c"]);
    assert_eq!(queued_count(&rig, "alice"), 0, "nothing is kept before a yes");
    let again = rig.service.set_get_missing_all("alice", true);
    assert!(again.ok, "{}", again.message(Lang::En));

    let made = requests.requests_of("alice");
    assert_eq!(made.len(), 1);
    assert_eq!(
        (
            made[0].kind,
            made[0].state,
            made[0].target.as_str(),
            made[0].title.as_str()
        ),
        (
            RequestKind::Import,
            RequestState::Pending,
            ALL_LISTS,
            "4 songs from 3 lists"
        )
    );
    assert_eq!(requests.quota_used("alice"), 1);
    let view = rig.service.overview("alice", Lang::En);
    assert_eq!(
        view.approval.and_then(|approval| approval.asked_utc),
        Some(made[0].created)
    );
    assert_eq!(view.totals.eta_hours_if_all, None, "an approver says yes first");
}

/// Fails without the change: a yes to every list had no meaning, and a list brought in after
/// the yes would have been kept without asking.
#[tokio::test]
async fn approving_every_list_keeps_what_each_misses_and_a_later_list_asks_again() {
    use crate::services::family::test_support::eventually;
    use octo_core::family::abilities::Preset;
    use octo_core::family::request::RequestState;

    let rig = rig().await;
    let (_world, requests, fetcher) = alice_in_family(&rig, Preset::Listener, &[]);
    rig.store
        .save(matched_list("alice", "file-a", &["k0"], &["k1"], true));
    rig.store
        .save(matched_list("alice", "file-b", &[], &["k1", "k2"], false));
    rig.store.save(ImportList {
        matched_utc: None,
        ..matched_list("alice", "file-c", &[], &["k3"], false)
    });
    assert!(rig.service.set_get_missing_all("alice", true).ok);
    let ask = requests.requests_of("alice").remove(0);
    requests.approve(&ask.id, "winters", None).expect("approved");
    assert!(
        eventually(|| requests
            .get(&ask.id)
            .is_some_and(|request| request.state == RequestState::Done))
        .await
    );
    assert_eq!(
        fetcher.imports.lock().as_slice(),
        [("alice".to_string(), ALL_LISTS.to_string())]
    );

    let approved = rig.service.approve_family_list("alice", ALL_LISTS);
    assert!(approved.ok, "{}", approved.message(Lang::En));
    assert_eq!(queued_count(&rig, "alice"), 2, "k1 and k2, each once");
    let yes = |id: &str| rig.store.get("alice", id).expect("the list").family_approved;
    assert!(yes("file-a") && yes("file-b"));
    assert!(
        !yes("file-c"),
        "a list nobody has matched yet is not part of the yes"
    );

    rig.store
        .save(matched_list("alice", "file-d", &[], &["k4"], false));
    let later = rig.service.set_get_missing_all("alice", true);
    assert!(later.ok, "{}", later.message(Lang::En));
    assert!(
        later.message(Lang::En).contains("Asked for copies"),
        "{}",
        later.message(Lang::En)
    );
    assert!(!yes("file-d"));
    assert_eq!(requests.requests_of("alice").len(), 2);
}

/// Fails without the change: nothing told how long keeping takes, and songs over songs an hour
/// would ignore that people take turns.
#[tokio::test]
async fn the_wait_counts_other_peoples_turns_and_none_while_keeping_cannot_move() {
    let rig = rig().await;
    let keys: Vec<String> = (0..10).map(|i| format!("a{i}")).collect();
    let missing: Vec<&str> = keys.iter().map(String::as_str).collect();
    rig.store
        .save(matched_list("alice", "file-a", &[], &missing, false));
    let queued = |owner: &str, songs: usize| -> Vec<ImportTrack> {
        (0..songs)
            .map(|i| song(&format!("{owner}-{i}"), "Song", "Artist", 200))
            .collect()
    };
    rig.queue.add("bob", queued("bob", 30).iter());
    rig.queue.add("carol", queued("carol", 2).iter());
    let totals = || rig.service.overview("alice", Lang::En).totals;
    assert_eq!(
        totals().eta_hours_if_all,
        Some(2),
        "Alice's 10, ten turns of Bob's and Carol's 2, at 20 an hour"
    );
    rig.queue.set_paused("bob", true);
    assert_eq!(totals().eta_hours_if_all, Some(1), "Bob paused his");

    let kept = rig.service.set_get_missing_all("alice", true);
    assert_eq!(kept.eta_hours, Some(1));
    let after = totals();
    assert_eq!(
        (
            after.saving,
            after.waiting,
            after.eta_hours_left,
            after.eta_hours_if_all
        ),
        (10, 0, Some(1), Some(1))
    );

    rig.queue.set_paused("alice", true);
    assert_eq!(totals().eta_hours_left, None, "Alice paused hers");
    rig.queue.set_paused("alice", false);
    let mut settings = (*rig.service.settings.current()).clone();
    settings.imports.songs_per_hour = 0;
    rig.service.settings.set(settings);
    let off = totals();
    assert_eq!((off.eta_hours_if_all, off.eta_hours_left), (None, None));
}

/// Fails without the change: there were no totals, and adding up each list's counts counts a
/// song two lists share twice.
#[tokio::test]
async fn totals_count_each_song_once_across_every_list() {
    let rig = rig().await;
    rig.store
        .save(matched_list("bob", "file-a", &["k1"], &["k2", "k3"], true));
    rig.store
        .save(matched_list("bob", "file-b", &["k1"], &["k2", "k4", "k5"], false));
    rig.queue
        .add("bob", [song("k4", "Song k4", "Artist", 200)].iter());
    let totals = rig.service.overview("bob", Lang::En).totals;
    assert_eq!(
        (
            totals.on_server,
            totals.plays_from_web,
            totals.waiting,
            totals.saving
        ),
        (1, 2, 1, 1),
        "k1 here; k2 and k3 play from the web; k5 waits; k4 is being kept"
    );
    assert_eq!(
        (
            totals.destination.as_str(),
            totals.space_limit_bytes,
            totals.room_for
        ),
        ("shared", 0, None)
    );
    assert_eq!(totals.eta_hours_left, Some(1));
}

/// Fails without the change: nothing said where kept copies go or how many more fit there.
#[tokio::test]
async fn the_overview_says_where_copies_go_and_how_many_more_fit() {
    use octo_core::family::abilities::Preset;

    let rig = rig().await;
    let (world, _requests, _fetcher) = alice_in_family(&rig, Preset::Member, &[]);
    rig.store
        .save(matched_list("alice", "file-a", &[], &["k1"], false));
    let alice = rig.service.overview("alice", Lang::En).totals;
    assert_eq!(alice.destination, "own");
    assert_eq!(
        (alice.space_used_bytes, alice.space_limit_bytes),
        (0, 50_000_000_000)
    );
    assert_eq!(
        alice.room_for,
        Some(5_000),
        "50 GB at 10 MB a song while the space holds none"
    );
    assert_eq!(alice.eta_hours_if_all, Some(1));

    let mut shared = crate::services::family::test_support::member("bob", Preset::Member, 7);
    shared
        .edits
        .insert("MusicGoesTo".into(), serde_json::json!("Shared"));
    world.family.upsert_member(shared);
    let bob = rig.service.overview("bob", Lang::En).totals;
    assert_eq!(
        (bob.destination.as_str(), bob.space_limit_bytes, bob.room_for),
        ("shared", 0, None)
    );
}

/// Fails if the new answer fields were always written: `listIds: []` and `etaHours: null`
/// would join every answer the apps already read.
#[test]
fn answers_keep_their_old_shape_and_add_only_what_they_carry() {
    let done = || ImportActionResult::ok(Words::new(octo_core::key!("imports.matched_again")));
    let plain = done().json(Lang::En);
    assert_eq!(
        plain,
        serde_json::json!({"ok": true, "message": "Matched against your library again.", "url": null, "listId": null, "count": 0})
    );
    let more = done()
        .with_lists(vec!["file-a".to_string()])
        .with_eta(Some(3))
        .json(Lang::En);
    assert_eq!(more["listIds"], serde_json::json!(["file-a"]));
    assert_eq!(more["etaHours"], 3);
}

/// Fails without the change: a song no source had counted as one more to keep, so Keep all
/// never ran out and the card never reached Done, and nothing counted the songs with no copy.
#[tokio::test]
async fn keepable_counts_exactly_what_keeping_every_list_queues() {
    let rig = rig().await;
    let (now, clock) = moving_clock();
    rig.queue.set_clock(clock);
    let tracks = |keys: &[&str]| -> Vec<ImportTrack> {
        keys.iter()
            .map(|key| song(key, &format!("Song {key}"), "Artist", 200))
            .collect()
    };
    let not_found = |key: &str| {
        rig.queue.update("bob", key, |job| {
            job.state = import_track_states::NOT_FOUND.to_string();
        });
    };
    rig.queue.add("bob", tracks(&["k5"]).iter());
    not_found("k5");
    *now.lock() += super::super::trickle_queue::RETRY_NOT_FOUND_AFTER + TimeDelta::days(1);

    rig.store
        .save(matched_list("bob", "file-a", &["k0"], &["k1"], true));
    rig.queue.add("bob", tracks(&["k1"]).iter());
    not_found("k1");
    let one = rig.service.overview("bob", Lang::En).totals;
    assert_eq!(
        (
            one.keepable,
            one.plays_from_web,
            one.no_copy,
            one.eta_hours_if_all
        ),
        (0, 1, 1, None),
        "a song no source had lately still plays from the web, and Keep all has nothing to take"
    );

    rig.store.save(matched_list(
        "bob",
        "file-b",
        &[],
        &["k2", "k3", "k4", "k5", "k6"],
        true,
    ));
    rig.queue.add("bob", tracks(&["k2", "k3", "k6"]).iter());
    assert_eq!(rig.queue.skip("bob", &["k2"]), 1);
    rig.queue.update("bob", "k3", |job| {
        job.state = import_track_states::DONE.to_string();
    });
    rig.store.save(ImportList {
        matched_utc: None,
        ..matched_list("bob", "file-c", &[], &["k7"], false)
    });
    let all = rig.service.overview("bob", Lang::En).totals;
    assert_eq!(
        (
            all.on_server,
            all.plays_from_web,
            all.saving,
            all.keepable,
            all.no_copy
        ),
        (2, 4, 1, 2, 1),
        "k0 and k3 (done, not matched again yet) here; k1, k2 (skipped), k4 and k5 play from the web; k6 is being kept; only k4 and k5 (not found long ago) would be queued, not k7 of a list nobody has matched; k1 has no copy"
    );
    let kept = rig.service.set_get_missing_all("bob", true);
    assert_eq!(kept.count, 2, "{}", kept.message(Lang::En));
    let after = rig.service.overview("bob", Lang::En).totals;
    assert_eq!((after.keepable, after.saving, after.no_copy), (0, 3, 1));
}

/// Fails without the change: a member set to clean songs only had the songs of their streaming
/// lists counted as playing from the web, though none of them plays for them, so nothing said
/// those songs wait.
#[tokio::test]
async fn songs_of_streaming_lists_wait_for_someone_set_to_clean_songs_only() {
    use octo_core::family::abilities::Preset;

    let rig = rig().await;
    let (world, _requests, _fetcher) =
        alice_in_family(&rig, Preset::Listener, &[("CleanOnly", serde_json::json!(true))]);
    rig.store
        .save(matched_list("alice", "file-a", &["k0"], &["k1"], true));
    rig.store
        .save(matched_list("alice", "file-b", &[], &["k2"], false));
    let counts = || {
        let totals = rig.service.overview("alice", Lang::En).totals;
        (
            totals.plays_from_web,
            totals.waiting,
            rig.service.songs_waiting("alice"),
        )
    };
    assert_eq!(
        counts(),
        (0, 2, 2),
        "k1 and k2 wait; nothing plays from the web for her"
    );
    world
        .family
        .upsert_member(crate::services::family::test_support::member(
            "alice",
            Preset::Listener,
            6,
        ));
    assert_eq!(
        counts(),
        (1, 1, 1),
        "with clean songs only off, k1 plays from the web"
    );
}

/// Fails without the change: stopping every list took back every song waiting for the person,
/// the songs a move brought and the ones they picked one by one too, and left their ask for
/// every list waiting for an approver.
#[tokio::test]
async fn stopping_every_list_takes_back_only_what_the_lists_held_and_the_waiting_ask() {
    use octo_core::family::abilities::Preset;
    use octo_core::family::request::RequestState;

    let rig = rig().await;
    let (_world, requests, _fetcher) = alice_in_family(&rig, Preset::Listener, &[]);
    rig.store
        .save(matched_list("bob", "file-a", &[], &["k1", "k2"], false));
    assert_eq!(rig.service.set_get_missing_all("bob", true).count, 2);
    rig.store
        .save(matched_list("bob", "file-b", &[], &["k3", "k4"], false));
    assert_eq!(
        rig.service.get_songs("bob", "file-b", &["k3".to_string()]).count,
        1
    );
    assert_eq!(
        rig.service
            .enqueue_migration_tracks("bob", &[song("m1", "Moved", "Artist", 200)])
            .expect("copies are saved"),
        1
    );

    let stopped = rig.service.set_get_missing_all("bob", false);
    assert_eq!(
        stopped.message(Lang::En),
        "Stopped. 2 waiting songs were taken back."
    );
    let left: HashSet<String> = rig
        .queue
        .snapshot(Some("bob"))
        .into_iter()
        .map(|job| job.key)
        .collect();
    assert_eq!(left, HashSet::from(["k3".to_string(), "m1".to_string()]));

    rig.store
        .save(matched_list("alice", "file-c", &[], &["k5"], false));
    assert!(rig.service.set_get_missing_all("alice", true).ok);
    let withdrawn = rig.service.set_get_missing_all("alice", false);
    assert_eq!(
        withdrawn.message(Lang::En),
        "Stopped keeping copies. Your ask for copies was taken back."
    );
    assert_eq!(requests.requests_of("alice")[0].state, RequestState::Cancelled);
    assert_eq!(
        rig.service
            .overview("alice", Lang::En)
            .approval
            .and_then(|approval| approval.asked_utc),
        None
    );
}

/// Fails without the change: at no songs an hour keeping every list queued songs that never
/// come and said Octo would keep them.
#[tokio::test]
async fn keeping_every_list_at_no_songs_an_hour_says_so_and_queues_nothing() {
    use octo_core::family::abilities::Preset;

    let rig = rig().await;
    let (_world, requests, _fetcher) = alice_in_family(&rig, Preset::Listener, &[]);
    rig.store.save(matched_list("bob", "file-a", &[], &["k1"], true));
    rig.store
        .save(matched_list("alice", "file-b", &[], &["k2"], true));
    let mut settings = (*rig.service.settings.current()).clone();
    settings.imports.songs_per_hour = 0;
    rig.service.settings.set(settings);

    let bob = rig.service.set_get_missing_all("bob", true);
    assert!(!bob.ok);
    assert_eq!(
        bob.message(Lang::En),
        "Keeping copies is off on this server, so songs play from the web only."
    );
    let alice = rig.service.set_get_missing_all("alice", true);
    assert!(!alice.ok);
    assert_eq!(
        alice.message(Lang::En),
        "Keeping copies is off on this server, so songs play from the web only. Ask winters to turn it on."
    );
    assert_eq!(queued_count(&rig, "bob") + queued_count(&rig, "alice"), 0);
    assert!(!rig.store.get("bob", "file-a").expect("the list").get_missing);
    assert!(requests.requests_of("alice").is_empty(), "nothing to ask for");
}

/// Fails without the change: at no songs an hour keeping one list queued songs that never come
/// and asked an approver for them, while keeping every list said keeping is off.
#[tokio::test]
async fn keeping_one_list_at_no_songs_an_hour_answers_like_keeping_every_list() {
    use octo_core::family::abilities::Preset;

    let rig = rig().await;
    let (_world, requests, _fetcher) = alice_in_family(&rig, Preset::Listener, &[]);
    rig.store.save(matched_list("bob", "file-a", &[], &["k1"], true));
    rig.store
        .save(matched_list("alice", "file-b", &[], &["k2"], true));
    let mut settings = (*rig.service.settings.current()).clone();
    settings.imports.songs_per_hour = 0;
    rig.service.settings.set(settings);

    for (user, id) in [("bob", "file-a"), ("alice", "file-b")] {
        let one = rig.service.set_get_missing(user, id, true);
        let all = rig.service.set_get_missing_all(user, true);
        assert!(!one.ok, "{user}: {}", one.message(Lang::En));
        assert_eq!(one.message(Lang::En), all.message(Lang::En), "{user}");
        assert_eq!(queued_count(&rig, user), 0, "{user}");
        assert!(!rig.store.get(user, id).expect("the list").get_missing, "{user}");
    }
    assert_eq!(
        rig.service
            .set_get_missing("bob", "file-a", true)
            .message(Lang::En),
        "Keeping copies is off on this server, so songs play from the web only."
    );
    assert_eq!(
        rig.service
            .set_get_missing("alice", "file-b", true)
            .message(Lang::En),
        "Keeping copies is off on this server, so songs play from the web only. Ask winters to turn it on."
    );
    assert!(requests.requests_of("alice").is_empty(), "nothing to ask for");
}

/// What an import answers, its lists and its trickle read in Russian with no Latin outside
/// names, and the list Octo names itself is named in Russian.
/// Fails without: `import_service.rs`.
#[tokio::test]
async fn answers_and_views_read_in_russian() {
    let rig = rig().await;
    let brands = octo_core::i18n::brands();
    let latin = |text: &str| octo_core::i18n::latin_left(text, &brands);
    let added = rig
        .service
        .add_text(
            "bob",
            None,
            "Massive Attack - Teardrop\nNobody - Nothing\n",
            Lang::Ru,
        )
        .await;
    assert!(added.ok, "{}", added.message(Lang::En));
    let said = added.message(Lang::Ru);
    assert_eq!(latin(&said), None, "{said}");
    let id = added.list_id.clone().expect("an id");
    for answer in [
        rig.service.stream_all("bob"),
        rig.service.set_streaming("bob", &id, false),
        rig.service.set_get_missing("bob", &id, true),
        rig.service.get_songs("bob", &id, &["k".to_string()]),
        rig.service.pause("bob", true),
        rig.service.pause("bob", false),
        rig.service.retry("bob", None),
        rig.service.skip("bob", &[]),
        rig.service.clear_finished("bob"),
        rig.service.set_auto_refresh("bob", &id, true),
        rig.service.set_get_missing_all("bob", false),
        rig.service.set_streaming("bob", "none", true),
    ] {
        let said = answer.message(Lang::Ru);
        assert_eq!(latin(&said), None, "{said}");
        assert_ne!(said, answer.message(Lang::En));
    }
    let overview = rig.service.overview("bob", Lang::Ru);
    let list = overview
        .lists
        .iter()
        .find(|list| list.id == id)
        .expect("the list");
    assert_eq!(latin(&list.name), None, "{}", list.name);
    assert_eq!(latin(&overview.trickle.label), None, "{}", overview.trickle.label);
    let detail = rig.service.detail("bob", &id, Lang::Ru).expect("the list");
    for track in &detail.tracks {
        if let Some(said) = &track.detail {
            assert_eq!(latin(said), None, "{said}");
        }
    }
    let services = serde_json::to_value(rig.service.services(Lang::Ru)).expect("json");
    assert_eq!(services["services"][2]["id"], "yandex-music");
}

/// A link that is refused answers in the reader's language.
/// Fails without: `import_service.rs`.
#[tokio::test]
async fn a_refused_link_answers_in_russian() {
    let rig = rig().await;
    let refused = rig
        .service
        .add_link("bob", "https://example.com/not-a-playlist")
        .await
        .expect("an answer");
    assert!(!refused.ok);
    assert_eq!(
        refused.message(Lang::En),
        "That is not a link to a Spotify or YouTube playlist."
    );
    let said = refused.message(Lang::Ru);
    assert_eq!(
        octo_core::i18n::latin_left(&said, &octo_core::i18n::brands()),
        None,
        "{said}"
    );
}
