//! A hearted album left to Lidarr is added, monitored and searched for once, stays Lidarr's, and is
//! followed until it is in the library and a favorite, over restarts, outages and missed webhooks.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use octo_core::common::Clock;
use octo_core::models::domain::{Album, Song};
use octo_core::settings::{AppSettings, LidarrSettings, OutsideMusic, SettingsStore, SubsonicSettings};
use serde_json::json;
use tempfile::TempDir;
use wiremock::MockServer;

use super::*;
use crate::services::common::acquisition_tracker::AcquisitionSnapshot;
use crate::services::common::test_fakes::{FakeMetadata, until};
use crate::services::common::{AcquisitionTracker, MusicFolder};
use crate::services::lidarr::fake_lidarr::{ALBUM_ID, CatalogAlbum, CommandMode, FakeLidarr, Grab};
use crate::services::lidarr::{
    ILidarrHeartAcquisitionService, LidarrClient, LidarrHeartAcquisitionService, LidarrHeartExtras,
};
use crate::services::local::test_support::FakeLocalLibrary;
use crate::services::metadata::{DeezerMetadataService, DeezerRateLimitHandler, DeezerRateLimiter};
use crate::services::notifications::NotificationService;

const ALBUM: &str = "mezzanine";

#[derive(Default)]
struct Stars {
    wanted: Mutex<HashSet<String>>,
    held: Mutex<HashSet<String>>,
    hidden: AtomicBool,
    given: Mutex<Vec<(String, String, bool)>>,
}

impl Stars {
    fn of(user: &str) -> Arc<Stars> {
        let stars = Stars::default();
        stars.wanted.lock().insert(user.into());
        stars.held.lock().insert(user.into());
        Arc::new(stars)
    }

    fn given(&self) -> Vec<(String, String, bool)> {
        self.given.lock().clone()
    }
}

#[async_trait]
impl KeptFavorites for Stars {
    fn wanted(&self, _: KeptKind, _: &str, _: &str, user: &str) -> bool {
        self.wanted.lock().contains(user)
    }

    fn keep(&self, _: KeptKind, _: &str, _: &str, _: &str) {}

    async fn library_song(&self, file: &KeptFile) -> Option<String> {
        (!self.hidden.load(Ordering::SeqCst)).then(|| format!("lib:{}", file.title))
    }

    async fn give(
        &self,
        heart: &KeptAlbum,
        user: &str,
        library_song: &str,
        sign_in: Option<&SubsonicCredential>,
    ) -> Option<bool> {
        if sign_in.is_none() && !self.held.lock().contains(user) {
            return None;
        }
        self.given.lock().push((
            user.to_string(),
            library_song.to_string(),
            heart.kind == KeptKind::Album,
        ));
        Some(true)
    }
}

struct Kit {
    folder: TempDir,
    lidarr: FakeLidarr,
    server: MockServer,
    tracker: Arc<AcquisitionTracker>,
    stars: Arc<Stars>,
    library: Arc<FakeLocalLibrary>,
    now: Arc<Mutex<DateTime<Utc>>>,
    settings: Arc<SettingsStore>,
}

impl Kit {
    async fn start() -> Kit {
        let folder = tempfile::tempdir().expect("a folder");
        let music = folder.path().join("music");
        std::fs::create_dir_all(&music).expect("the music folder");
        let (lidarr, server) = FakeLidarr::start(&music).await;
        let settings = Arc::new(SettingsStore::for_tests(AppSettings {
            lidarr: LidarrSettings {
                base_url: Some(server.uri()),
                api_key: Some("k".into()),
                root_folder_path: Some("/data/music".into()),
                quality_profile_id: 1,
                metadata_profile_id: 1,
                keeps_albums: true,
                ..Default::default()
            },
            subsonic: SubsonicSettings {
                outside_music: OutsideMusic::StreamAndSave,
                ..Default::default()
            },
            ..Default::default()
        }));
        settings.set_raw("Library:DownloadPath", Some(&music.to_string_lossy()));
        Kit {
            folder,
            lidarr,
            server,
            tracker: Arc::new(AcquisitionTracker::new(None, Clock::system())),
            stars: Stars::of("alice"),
            library: Arc::new(FakeLocalLibrary::default()),
            now: Arc::new(Mutex::new(Utc::now())),
            settings,
        }
    }

    fn later(&self, by: TimeDelta) {
        *self.now.lock() += by;
    }

    fn kept(&self) -> Arc<LidarrKeptAlbums> {
        let now = self.now.clone();
        Arc::new(LidarrKeptAlbums::with_clock(
            Some(self.folder.path().join("lidarr-albums.json")),
            Clock::new(move || *now.lock()),
        ))
    }

    fn saved(&self) -> Vec<KeptAlbum> {
        self.kept().all()
    }

    fn service(&self) -> LidarrHeartAcquisitionService {
        let song = |title: &str, track: i32| Song {
            title: title.into(),
            artist: "Massive Attack".into(),
            album: "Mezzanine".into(),
            track: Some(track),
            external_provider: Some("soulseek".into()),
            external_id: Some(title.to_lowercase()),
            ..Default::default()
        };
        let metadata = FakeMetadata::default();
        metadata
            .songs
            .lock()
            .insert(("soulseek".into(), "teardrop".into()), song("Teardrop", 1));
        metadata.albums.lock().insert(
            ("soulseek".into(), ALBUM.into()),
            Album {
                title: "Mezzanine".into(),
                artist: "Massive Attack".into(),
                songs: vec![song("Angel", 1), song("Teardrop", 3)],
                ..Default::default()
            },
        );
        let client = Arc::new(LidarrClient::new(self.settings.clone()));
        let deezer = Arc::new(DeezerMetadataService::with_base_url(
            Arc::new(DeezerRateLimitHandler::new(Arc::new(DeezerRateLimiter::new()))),
            self.settings.clone(),
            "http://127.0.0.1:1",
        ));
        let service = LidarrHeartAcquisitionService::with_music_folder(
            client,
            Arc::new(metadata),
            deezer,
            self.settings.clone(),
            MusicFolder::new(&self.settings),
            Arc::new(NotificationService::new(Vec::new(), self.settings.clone(), None)),
            LidarrHeartExtras {
                tracker: Some(self.tracker.clone()),
                kept: Some(self.kept()),
                favorites: Some(self.stars.clone()),
                library: Some(self.library.clone()),
                ..Default::default()
            },
        );
        service.set_poll_override(Some(Duration::from_millis(15)));
        service
    }

    async fn heart(&self, service: &LidarrHeartAcquisitionService) -> bool {
        self.tracker.begin_album("soulseek", ALBUM, Some("alice"));
        service
            .hand_over_album(
                "soulseek",
                ALBUM,
                Some("alice"),
                AcquisitionOrigin::AlbumHeart,
                true,
            )
            .await
    }

    fn row(&self, id: &str) -> Option<AcquisitionSnapshot> {
        self.tracker.detail(&format!("soulseek:{id}"), Some("alice"))
    }

    fn says(&self, id: &str, line: &str) -> bool {
        self.row(id).is_some_and(|row| {
            row.note.as_deref() == Some(line) || row.error.as_deref().is_some_and(|e| e.contains(line))
        })
    }

    fn ended(&self, id: &str, state: AcquisitionState, line: &str) -> bool {
        self.row(id).is_some_and(|row| row.state == state) && self.says(id, line)
    }

    fn deletions(&self) -> usize {
        self.lidarr
            .changes()
            .iter()
            .filter(|request| request.method == "DELETE")
            .count()
    }
}

fn sign_in() -> SubsonicCredential {
    let parameters: HashMap<String, String> = [
        ("u", "alice"),
        ("t", "t"),
        ("s", "s"),
        ("c", "Feishin"),
        ("v", "1.16.1"),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_string(), value.to_string()))
    .collect();
    SubsonicCredential::from(&parameters).expect("a sign-in")
}

/// Lidarr has neither the artist nor the album: both are added, only the album is monitored, one
/// search runs, and what it brings stays where Lidarr put it and becomes the person's favorite.
#[tokio::test]
async fn an_album_lidarr_lacks_is_added_searched_once_and_left_to_it() {
    let kit = Kit::start().await;
    kit.lidarr
        .on_search(&[(1, "Angel", "FLAC"), (3, "Teardrop", "FLAC")]);
    let service = kit.service();

    assert!(kit.heart(&service).await);
    until(|| kit.ended(ALBUM, AcquisitionState::Done, lines::WHOLE)).await;
    until(|| kit.saved().is_empty()).await;

    let added = kit
        .lidarr
        .changes()
        .into_iter()
        .find(|request| request.method == "POST" && request.path.starts_with("/api/v1/album"))
        .and_then(|request| request.body)
        .expect("the album was added");
    assert_eq!(added["artist"]["monitored"], json!(false));
    assert_eq!(
        added["artist"]["addOptions"]["searchForMissingAlbums"],
        json!(false)
    );
    assert_eq!(added["addOptions"]["addType"], json!("manual"));
    assert_eq!(kit.lidarr.monitor_changes(), [true]);
    assert_eq!(kit.lidarr.searches(), 1);
    assert_eq!(kit.deletions(), 0);
    assert_eq!(kit.stars.given(), [("alice".into(), "lib:Angel".into(), true)]);
    assert!(kit.library.scans() > 0);
}

/// Lidarr's first look at a new artist ends by switching every album of theirs off, so the album is
/// monitored and searched for only after that look, and stays monitored.
#[tokio::test]
async fn a_new_artists_album_is_monitored_after_lidarrs_first_look() {
    let kit = Kit::start().await;
    kit.lidarr.set_command_mode(CommandMode::Held);
    let service = kit.service();
    assert!(kit.heart(&service).await);
    until(|| kit.says(ALBUM, lines::NO_TRACKS)).await;
    for _ in 0..4 {
        kit.lidarr.step();
        let seen = kit.lidarr.requests().len();
        until(|| kit.lidarr.requests().len() > seen + 12).await;
    }
    kit.lidarr.set_command_mode(CommandMode::Instant);
    until(|| kit.lidarr.searches() == 1).await;
    let client = LidarrClient::new(kit.settings.clone());
    let album = client.album_by_foreign_id(ALBUM_ID).await.expect("answered");
    assert!(album.expect("there").monitored);
    assert_eq!(kit.lidarr.monitor_changes(), [true]);
    until(|| kit.says(ALBUM, lines::NOTHING_YET)).await;
}

/// The artist has music in Lidarr and part of the album: the old way leaves it alone, this way the
/// rest is fetched.
#[tokio::test]
async fn an_unmonitored_album_lidarr_has_part_of_is_completed() {
    let kit = Kit::start().await;
    kit.lidarr.add_album(false);
    kit.lidarr.import(1, "Angel", "MP3-320");
    kit.lidarr.on_search(&[(3, "Teardrop", "FLAC")]);
    let service = kit.service();

    assert!(kit.heart(&service).await);
    until(|| kit.ended(ALBUM, AcquisitionState::Done, lines::WHOLE)).await;

    assert_eq!(kit.lidarr.monitor_changes(), [true]);
    assert_eq!(kit.lidarr.searches(), 1);
    assert_eq!(kit.deletions(), 0);
}

#[tokio::test]
async fn an_album_lidarr_has_whole_is_done_without_a_search() {
    let kit = Kit::start().await;
    kit.lidarr.add_album(false);
    kit.lidarr.import(1, "Angel", "FLAC");
    kit.lidarr.import(3, "Teardrop", "FLAC");
    let service = kit.service();

    assert!(kit.heart(&service).await);
    until(|| kit.ended(ALBUM, AcquisitionState::Done, lines::HAD_ALBUM)).await;
    until(|| !kit.stars.given().is_empty()).await;

    assert_eq!(kit.lidarr.searches(), 0);
    assert!(kit.lidarr.monitor_changes().is_empty());
}

/// Lidarr already downloads the album for the person: nothing is searched again, the row moves with
/// the download, and the import ends it.
#[tokio::test]
async fn a_download_lidarr_already_runs_is_joined() {
    let kit = Kit::start().await;
    kit.lidarr.add_album(true);
    kit.lidarr.user_grab(
        7,
        Grab::of("DL", &[(1, "Angel", "FLAC"), (3, "Teardrop", "FLAC")]),
        "Rss",
    );
    kit.lidarr.refresh();
    kit.lidarr.progress("DL", 75_000_000);
    kit.lidarr.refresh();
    let service = kit.service();

    assert!(kit.heart(&service).await);
    until(|| {
        kit.row(ALBUM).is_some_and(|row| {
            row.state == AcquisitionState::Downloading && row.progress.is_some_and(|done| done > 0.7)
        })
    })
    .await;
    kit.lidarr.complete("DL");
    kit.lidarr.refresh();
    until(|| kit.ended(ALBUM, AcquisitionState::Done, lines::WHOLE)).await;
    assert_eq!(kit.lidarr.searches(), 0);
}

#[tokio::test]
async fn an_import_lidarr_cannot_finish_asks_for_the_person() {
    let kit = Kit::start().await;
    kit.lidarr.plan_grab(
        7,
        Grab::of("DL", &[(1, "Angel", "FLAC"), (3, "Teardrop", "FLAC")]),
    );
    let service = kit.service();
    assert!(kit.heart(&service).await);
    until(|| kit.lidarr.searches() == 1).await;
    kit.lidarr.block_import("DL", "importBlocked");
    kit.lidarr.refresh();
    until(|| kit.says(ALBUM, lines::NEEDS_YOU)).await;
}

/// Lidarr finds nothing: the row says so, no other source is tried, and Octo asks again a day later,
/// then weekly.
#[tokio::test]
async fn an_album_lidarr_finds_nothing_for_is_asked_again_each_day_then_each_week() {
    let kit = Kit::start().await;
    let service = kit.service();
    assert!(kit.heart(&service).await);
    until(|| kit.says(ALBUM, lines::NOTHING_YET)).await;
    assert_eq!(kit.lidarr.searches(), 1);

    for searches in 2..=8 {
        kit.later(TimeDelta::hours(25));
        until(|| kit.lidarr.searches() == searches).await;
    }
    kit.later(TimeDelta::hours(25));
    let looks = kit.lidarr.requests().len();
    until(|| kit.lidarr.requests().len() > looks + 20).await;
    assert_eq!(kit.lidarr.searches(), 8, "daily for a week only");
    kit.later(TimeDelta::days(7));
    until(|| kit.lidarr.searches() == 9).await;

    kit.lidarr.import(1, "Angel", "FLAC");
    kit.lidarr.import(3, "Teardrop", "FLAC");
    until(|| kit.ended(ALBUM, AcquisitionState::Done, lines::WHOLE)).await;
}

#[tokio::test]
async fn a_lidarr_with_no_indexer_says_so() {
    let kit = Kit::start().await;
    kit.lidarr.set_health(json!([{
        "source": "IndexerSearchCheck", "type": "warning", "message": "",
        "wikiUrl": "https://wiki.servarr.com/lidarr/system#no-indexers-available-with-automatic-search-enabled-lidarr-will-not-provide-any-automatic-search-results",
    }]));
    let service = kit.service();
    assert!(kit.heart(&service).await);
    until(|| kit.says(ALBUM, lines::NO_INDEXER)).await;
}

/// Only an album Lidarr does not know goes on to the next source; with none left the row says why.
#[tokio::test]
async fn an_album_lidarr_does_not_know_goes_to_the_next_source() {
    let kit = Kit::start().await;
    kit.lidarr.set_knows_album(false);
    let service = kit.service();

    assert!(
        !service
            .hand_over_album(
                "soulseek",
                ALBUM,
                Some("alice"),
                AcquisitionOrigin::AlbumHeart,
                false
            )
            .await
    );
    assert!(kit.row(ALBUM).is_none());
    assert!(!kit.heart(&service).await);
    assert!(kit.ended(ALBUM, AcquisitionState::Failed, lines::UNKNOWN));
    assert!(kit.saved().is_empty());
}

/// Lidarr is down when the album is hearted: the heart is kept, the row says why it waits, and it
/// goes on by itself once Lidarr is back, the music coming once.
#[tokio::test]
async fn a_heart_made_while_lidarr_is_down_waits_for_it() {
    let kit = Kit::start().await;
    kit.lidarr.set_down(true);
    kit.lidarr
        .on_search(&[(1, "Angel", "FLAC"), (3, "Teardrop", "FLAC")]);
    let service = kit.service();
    assert!(kit.heart(&service).await);
    until(|| kit.says(ALBUM, lines::NOT_ANSWERING)).await;
    assert_eq!(kit.saved().len(), 1);

    kit.lidarr.set_down(false);
    until(|| kit.ended(ALBUM, AcquisitionState::Done, lines::WHOLE)).await;
    assert_eq!(kit.lidarr.searches(), 1);
}

/// Once Lidarr is back and turns out not to know the album, the heart runs again for its sources.
#[tokio::test]
async fn a_waiting_heart_lidarr_turns_out_not_to_know_goes_back() {
    let kit = Kit::start().await;
    kit.lidarr.set_down(true);
    kit.lidarr.set_knows_album(false);
    let service = kit.service();
    let back = Arc::new(Mutex::new(Vec::new()));
    let told = back.clone();
    service.on_kept_back(Arc::new(move |heart: &KeptAlbum| {
        told.lock().push((heart.external_id.clone(), heart.users()));
    }));
    assert!(kit.heart(&service).await);
    kit.lidarr.set_down(false);
    until(|| !back.lock().is_empty()).await;
    assert_eq!(*back.lock(), [(ALBUM.to_string(), vec!["alice".to_string()])]);
    assert!(kit.saved().is_empty());
    assert!(kit.row(ALBUM).is_none());
}

/// Octo restarts while Lidarr downloads, and no webhook ever comes: the heart goes on from its
/// file, nothing is searched twice, and the favorite is given with the person's next call.
#[tokio::test]
async fn a_restart_in_the_middle_searches_once_and_still_favorites() {
    let kit = Kit::start().await;
    let service = kit.service();
    assert!(kit.heart(&service).await);
    until(|| kit.says(ALBUM, lines::NOTHING_YET)).await;
    service.stop_following();
    drop(service);

    kit.stars.held.lock().clear();
    kit.lidarr.restart();
    kit.lidarr.import(1, "Angel", "FLAC");
    kit.lidarr.import(3, "Teardrop", "FLAC");
    let again = kit.service();
    again.resume_after_restart();
    until(|| kit.saved().iter().any(|heart| heart.library_song.is_some())).await;

    assert_eq!(kit.lidarr.searches(), 1);
    assert!(kit.stars.given().is_empty());
    assert!(!again.owes_favorite("bob"));
    assert!(again.owes_favorite("alice"));
    assert!(!again.owes_favorite("alice"), "one try a minute");
    again.give_favorites("alice", &sign_in()).await;
    assert_eq!(kit.stars.given(), [("alice".into(), "lib:Angel".into(), true)]);
    assert!(kit.saved().is_empty());
}

/// Two hearts of the same album search once.
#[tokio::test]
async fn a_second_heart_joins_the_first() {
    let kit = Kit::start().await;
    let service = kit.service();
    assert!(kit.heart(&service).await);
    until(|| kit.says(ALBUM, lines::NOTHING_YET)).await;
    assert!(
        service
            .hand_over_album(
                "soulseek",
                ALBUM,
                Some("bob"),
                AcquisitionOrigin::AlbumHeart,
                true
            )
            .await
    );
    let people = kit.saved()[0].users();
    assert_eq!(people, ["alice", "bob"]);
    assert!(
        kit.row(ALBUM)
            .is_some_and(|row| row.state != AcquisitionState::Done)
    );
    assert_eq!(kit.lidarr.searches(), 1);
}

/// A heart taken back while Lidarr still looks: the album stays in Lidarr, the monitoring Octo
/// turned on goes off, nothing is deleted, and what a person still hears of it is nothing.
#[tokio::test]
async fn an_unheart_while_lidarr_looks_turns_the_album_off_and_deletes_nothing() {
    let kit = Kit::start().await;
    let service = kit.service();
    assert!(kit.heart(&service).await);
    until(|| kit.says(ALBUM, lines::NOTHING_YET)).await;
    assert!(service.follows_heart("soulseek", ALBUM));
    assert!(service.keeps_heart_of("soulseek", ALBUM, "Alice"));

    service.unhearted("soulseek", ALBUM, "alice");
    until(|| kit.saved().is_empty()).await;
    assert_eq!(kit.lidarr.monitor_changes(), [true, false]);
    assert_eq!(kit.deletions(), 0);
    assert!(kit.row(ALBUM).is_none());
    assert!(!service.follows_heart("soulseek", ALBUM));
}

/// Lidarr already downloads it: the heart goes, Lidarr keeps what it took, and no favorite is made.
#[tokio::test]
async fn an_unheart_while_lidarr_downloads_leaves_the_download_to_lidarr() {
    let kit = Kit::start().await;
    kit.lidarr.plan_grab(
        7,
        Grab::of("DL", &[(1, "Angel", "FLAC"), (3, "Teardrop", "FLAC")]),
    );
    let service = kit.service();
    assert!(kit.heart(&service).await);
    until(|| kit.lidarr.searches() == 1).await;
    kit.lidarr.refresh();
    until(|| kit.says(ALBUM, lines::DOWNLOADING)).await;

    service.unhearted("soulseek", ALBUM, "alice");
    until(|| kit.saved().is_empty()).await;
    kit.lidarr.complete("DL");
    kit.lidarr.refresh();
    assert_eq!(kit.lidarr.monitor_changes(), [true]);
    assert_eq!(kit.deletions(), 0);
    assert!(kit.stars.given().is_empty());
}

/// A song on an album Lidarr already gets comes with it: one search, and the song's own row ends
/// with the song.
#[tokio::test]
async fn a_song_on_a_handed_album_joins_it() {
    let kit = Kit::start().await;
    let service = kit.service();
    assert!(!service.joins_kept_album("soulseek", "teardrop", Some("alice"), AcquisitionOrigin::Heart));
    assert!(kit.heart(&service).await);
    until(|| kit.says(ALBUM, lines::NOTHING_YET)).await;

    kit.tracker.begin(
        "soulseek",
        "teardrop",
        None,
        Some("alice"),
        Some("Massive Attack"),
        Some("Teardrop"),
        None,
    );
    assert!(service.joins_kept_album("soulseek", "teardrop", Some("alice"), AcquisitionOrigin::Heart));
    assert!(service.joins_kept_album("soulseek", "teardrop", None, AcquisitionOrigin::Play));
    assert!(!service.joins_kept_album(
        "soulseek",
        "teardrop",
        Some("alice"),
        AcquisitionOrigin::Replacement
    ));
    assert!(service.holds_want("soulseek", "teardrop", "alice"));
    kit.lidarr.import(3, "Teardrop", "FLAC");
    until(|| {
        kit.row("teardrop")
            .is_some_and(|row| row.state == AcquisitionState::Done)
    })
    .await;
    until(|| {
        kit.stars
            .given()
            .contains(&("alice".into(), "lib:Teardrop".into(), false))
    })
    .await;
    assert_eq!(kit.lidarr.searches(), 1);
}

/// A hearted song through Lidarr's song step hands over its album, and only the song is the heart.
#[tokio::test]
async fn a_hearted_song_hands_over_its_album() {
    let kit = Kit::start().await;
    kit.lidarr.on_search(&[(3, "Teardrop", "FLAC")]);
    let service = kit.service();
    assert!(
        service
            .hand_over_song(
                "soulseek",
                "teardrop",
                Some("alice"),
                AcquisitionOrigin::Heart,
                true
            )
            .await
    );
    until(|| {
        kit.row("teardrop")
            .is_some_and(|row| row.state == AcquisitionState::Done)
    })
    .await;
    until(|| kit.saved().is_empty()).await;
    assert_eq!(
        kit.stars.given(),
        [("alice".into(), "lib:Teardrop".into(), false)]
    );
}

/// Lidarr stops with part of the album: the row says how much came, once.
#[tokio::test]
async fn an_album_lidarr_brings_part_of_says_how_much() {
    let kit = Kit::start().await;
    kit.lidarr.on_search(&[(1, "Angel", "FLAC")]);
    let service = kit.service();
    assert!(kit.heart(&service).await);
    until(|| kit.ended(ALBUM, AcquisitionState::Done, "Lidarr brought 1 of 2 songs.")).await;
}

#[tokio::test]
async fn an_album_switched_off_in_lidarr_ends_the_heart_with_the_reason() {
    let kit = Kit::start().await;
    let service = kit.service();
    assert!(kit.heart(&service).await);
    until(|| kit.says(ALBUM, lines::NOTHING_YET)).await;
    let client = LidarrClient::new(kit.settings.clone());
    client.set_album_monitored(7, false).await.expect("switched off");
    until(|| kit.ended(ALBUM, AcquisitionState::Failed, lines::SWITCHED_OFF)).await;
    assert!(kit.saved().is_empty());
}

#[tokio::test]
async fn an_album_removed_from_lidarr_ends_the_heart_with_the_reason() {
    let kit = Kit::start().await;
    let service = kit.service();
    assert!(kit.heart(&service).await);
    until(|| kit.says(ALBUM, lines::NOTHING_YET)).await;
    let client = LidarrClient::new(kit.settings.clone());
    client.delete_album(7).await.expect("removed");
    until(|| kit.ended(ALBUM, AcquisitionState::Failed, lines::REMOVED)).await;
}

/// The mode switched off with a heart under way: nothing new is handed over, and the one under way
/// is brought to its end.
#[tokio::test]
async fn a_heart_under_way_finishes_after_the_mode_is_switched_off() {
    let kit = Kit::start().await;
    let service = kit.service();
    assert!(service.keeps_albums());
    assert!(kit.heart(&service).await);
    until(|| kit.says(ALBUM, lines::NOTHING_YET)).await;

    let mut off = (*kit.settings.current()).clone();
    off.lidarr.keeps_albums = false;
    kit.settings.set(off);
    assert!(!service.keeps_albums());
    assert!(service.joins_kept_album("soulseek", "angel", Some("bob"), AcquisitionOrigin::Heart));
    kit.lidarr.import(1, "Angel", "FLAC");
    kit.lidarr.import(3, "Teardrop", "FLAC");
    until(|| kit.ended(ALBUM, AcquisitionState::Done, lines::WHOLE)).await;
}

/// Another Lidarr takes the old one's place: the album is asked of the new one.
#[tokio::test]
async fn a_heart_under_way_is_asked_of_the_lidarr_octo_uses_now() {
    let kit = Kit::start().await;
    let service = kit.service();
    assert!(kit.heart(&service).await);
    until(|| kit.says(ALBUM, lines::NOTHING_YET)).await;

    let other = kit.folder.path().join("other");
    std::fs::create_dir_all(&other).expect("a folder");
    let (new, server) = FakeLidarr::start(&other).await;
    new.catalog_album(CatalogAlbum::new("rg-x", "X", "ma", 90, &[(91, "X", 1)]));
    new.user_album("rg-x", false);
    let mut moved = (*kit.settings.current()).clone();
    moved.lidarr.base_url = Some(server.uri());
    kit.settings.set(moved);
    until(|| new.searches() == 1).await;
    assert_eq!(kit.lidarr.searches(), 1);
    assert!(kit.server.uri() != server.uri());
    assert!(kit.saved()[0].foreign_album_id.as_deref() == Some(ALBUM_ID));
}

#[test]
fn a_heart_that_could_not_be_saved_is_as_it_was() {
    let folder = tempfile::tempdir().expect("a folder");
    let path = folder.path().join("lidarr-albums.json");
    let kept = LidarrKeptAlbums::new(Some(path.clone()));
    let heart = KeptAlbum {
        provider: "soulseek".into(),
        external_id: "x".into(),
        ..Default::default()
    };
    kept.hand_over(heart.clone()).expect("saved");
    std::fs::remove_file(&path).expect("gone");
    std::fs::create_dir(&path).expect("a folder in its place");
    assert!(kept.change(&heart.key(), |heart| heart.searches = 5).is_err());
    assert_eq!(kept.get(&heart.key()).expect("kept").searches, 0);
    let other = KeptAlbum {
        external_id: "y".into(),
        ..heart
    };
    assert!(kept.hand_over(other).is_err());
    assert_eq!(kept.all().len(), 1);
}

#[tokio::test]
async fn a_quiet_play_that_lidarr_does_not_know_stops_without_calling_back() {
    use std::sync::atomic::AtomicUsize;

    let kit = Kit::start().await;
    kit.lidarr.set_knows_album(false);
    let service = kit.service();
    let backed = Arc::new(AtomicUsize::new(0));
    let backed_hook = backed.clone();
    service.on_kept_back(Arc::new(move |_| {
        backed_hook.fetch_add(1, Ordering::SeqCst);
    }));

    // Hand over while Lidarr doesn't answer -> keeps it on disk as quiet=true; then Lidarr
    // comes back empty (Found::Unknown) and must drop quietly without invoking on_kept_back.
    kit.lidarr.set_down(true);
    assert!(
        service
            .hand_over_album("soulseek", ALBUM, None, AcquisitionOrigin::Play, true)
            .await
    );
    assert_eq!(kit.saved().len(), 1);
    assert!(kit.saved()[0].quiet);
    kit.lidarr.set_down(false);

    until(|| kit.saved().is_empty()).await;
    assert_eq!(backed.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn missing_root_folder_or_profiles_surfaces_setup_note_not_unreachable() {
    let kit = Kit::start().await;
    let mut missing = (*kit.settings.current()).clone();
    missing.lidarr.root_folder_path = None;
    kit.settings.set(missing);
    let service = kit.service();
    assert!(kit.heart(&service).await);

    until(|| kit.says(ALBUM, lines::NO_ROOT_OR_PROFILES)).await;
    assert!(!kit.says(ALBUM, lines::NOT_ANSWERING));
}

#[tokio::test]
async fn landed_favorite_unmatched_in_library_surfaces_and_clears_stuck_diagnostic() {
    let kit = Kit::start().await;
    kit.stars.hidden.store(true, Ordering::SeqCst);
    kit.lidarr
        .on_search(&[(1, "Angel", "FLAC"), (3, "Teardrop", "FLAC")]);
    let service = kit.service();
    assert!(kit.heart(&service).await);

    until(|| kit.ended(ALBUM, AcquisitionState::Done, lines::WHOLE)).await;
    until(|| !service.stuck_favorites().is_empty()).await;
    let stuck = service.stuck_favorites();
    assert_eq!(stuck.len(), 1);
    assert_eq!(stuck[0].artist, "Massive Attack");
    assert_eq!(stuck[0].title, "Mezzanine");

    kit.stars.hidden.store(false, Ordering::SeqCst);
    until(|| service.stuck_favorites().is_empty()).await;
    assert!(
        kit.stars
            .given()
            .contains(&("alice".into(), "lib:Angel".into(), true))
    );
}
