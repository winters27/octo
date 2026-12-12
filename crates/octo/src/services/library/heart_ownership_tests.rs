//! A heart on a song Octo found outside the library downloads it, then favorites it for whoever
//! hearted it. A heart on a song that is already in the library is a favorite and nothing else:
//! it never downloads, never waits behind other downloads or a Soulseek outage, and never sends
//! Lidarr for a whole album. An owned MP3 is also queued for Better quality.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use indexmap::IndexMap;
use octo_core::common::Clock;
use octo_core::models::domain::{Album, Song};
use octo_core::settings::{
    AppSettings, DownloadSource, HeartDownloadSource, HeartDownloadStep, LibraryAction,
    LibraryActionDefinition, LibraryActionSettings, SettingsStore, SoulseekSettings, SubsonicSettings,
};
use octo_subsonic::SubsonicCredential;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::services::common::AcquisitionTarget;
use crate::services::common::album_heart_store::AlbumHeartStore;
use crate::services::common::base_download_service::{PERSON_OWNED, PersonOwned};
use crate::services::common::heart_acquisition_coordinator::HeldStart;
use crate::services::common::test_fakes::{FakeDownloads, FakeLidarr, FakeMetadata, OfflineLink, until};
use crate::services::common::{
    AcquisitionState, AcquisitionTracker, HeartAcquisitionCoordinator, HeartCoordinatorExtras, StarOnArrival,
    TrackAcquisitionQueue,
};
use crate::services::library::library_ownership::Candidate;
use crate::services::local::test_support::FakeLocalLibrary;
use crate::services::manage::wanted::{Asked, HereAnswer, PERSON_WAIT, PersonSearch};
use crate::services::manage::wanted_hearts::{
    AlbumAnswer, HeartSettle, ask_album, person_album, settle_held,
};
use crate::services::soulseek::ISoulseekLink;

type Calls = Arc<Mutex<Vec<(String, IndexMap<String, String>)>>>;

struct Fixture {
    root: tempfile::TempDir,
    queue: Arc<TrackAcquisitionQueue>,
    downloads: Arc<FakeDownloads>,
    lidarr: Arc<FakeLidarr>,
    metadata: Arc<FakeMetadata>,
    tracker: Arc<AcquisitionTracker>,
    stars: Arc<StarOnArrival>,
    upgrades: Arc<UpgradeQueue>,
    calls: Calls,
    library: Arc<Mutex<Vec<Candidate>>>,
    /// Set before `coordinator`: album hearts ask as their person through it.
    person: Mutex<Option<Arc<dyn PersonAlbums>>>,
    /// The `HeartOwnership` the last `coordinator` built.
    hearts: Mutex<Option<Arc<HeartOwnership>>>,
    /// The person's songs each album walk ran with (`PERSON_OWNED`), one entry per walk.
    walked_with: Arc<Mutex<Vec<Option<PersonOwned>>>>,
}

fn song(title: &str, id: &str, seconds: i32) -> Song {
    Song {
        title: title.into(),
        artist: "Massive Attack".into(),
        album: "Mezzanine".into(),
        duration: Some(seconds),
        external_provider: Some("deezer".into()),
        external_id: Some(id.into()),
        ..Default::default()
    }
}

fn owned(id: &str, title: &str, suffix: &str, bit_rate: i32) -> Candidate {
    Candidate {
        id: id.into(),
        artist: "Massive Attack".into(),
        title: title.into(),
        album: Some("Mezzanine".into()),
        duration: Some(if title == "Angel" { 380 } else { 330 }),
        suffix: suffix.into(),
        bit_rate,
        isrcs: Vec::new(),
        musicbrainz_id: None,
    }
}

fn upgrades_on() -> LibraryActionSettings {
    LibraryActionSettings {
        enabled: true,
        dry_run: false,
        allowed_users: vec!["alice".into()],
        actions: vec![LibraryActionDefinition {
            action: LibraryAction::BetterQuality,
            enabled: true,
            ..Default::default()
        }],
        ..Default::default()
    }
}

fn alice() -> SubsonicCredential {
    let pairs: Vec<(String, String)> = vec![
        ("u".into(), "alice".into()),
        ("t".into(), "token-alice".into()),
        ("s".into(), "salt-alice".into()),
        ("c".into(), "Symfonium".into()),
    ];
    SubsonicCredential::from(pairs.iter().map(|(k, v)| (k, v))).expect("a sign-in")
}

impl Fixture {
    fn new() -> Fixture {
        let tracker = Arc::new(AcquisitionTracker::new(None, Clock::system()));
        tracker.configure_watch(|watch| {
            watch.visibility_poll = Duration::from_millis(10);
            watch.library_lookup = Some(Arc::new(|_, title: String, _| {
                async move { Ok(Some(format!("nd-{}", title.to_lowercase()))) }.boxed()
            }));
        });
        let stars = StarOnArrival::new(
            tracker.clone(),
            None,
            Arc::new(SettingsStore::for_tests(AppSettings::default())),
            Clock::system(),
        );
        let calls: Calls = Arc::default();
        let recorded = calls.clone();
        stars.configure(|seams| {
            seams.call = Some(Arc::new(move |endpoint: String, parameters: IndexMap<String, String>| {
                recorded.lock().push((endpoint.clone(), parameters.clone()));
                let body = if endpoint == "rest/getSong" {
                    format!(
                        r#"{{"subsonic-response":{{"status":"ok","song":{{"id":"{}","albumId":"al-1"}}}}}}"#,
                        parameters["id"]
                    )
                } else {
                    r#"{"subsonic-response":{"status":"ok"}}"#.to_string()
                };
                async move { Ok(body.into_bytes()) }.boxed()
            }));
        });
        let metadata = Arc::new(FakeMetadata::default());
        metadata.songs.lock().insert(
            ("deezer".into(), "teardrop".into()),
            song("Teardrop", "teardrop", 330),
        );
        metadata.albums.lock().insert(
            ("deezer".into(), "mezzanine".into()),
            Album {
                title: "Mezzanine".into(),
                artist: "Massive Attack".into(),
                songs: vec![song("Angel", "angel", 380), song("Teardrop", "teardrop", 330)],
                ..Default::default()
            },
        );
        // The fake's answer runs inside the walk's future, where the chain's `PERSON_OWNED` is set.
        let walked_with: Arc<Mutex<Vec<Option<PersonOwned>>>> = Arc::default();
        let seen = Arc::clone(&walked_with);
        Fixture {
            root: tempfile::tempdir().expect("temp dir"),
            queue: Arc::new(TrackAcquisitionQueue::new()),
            downloads: Arc::new(FakeDownloads::albums(move |_, _| {
                seen.lock().push(PERSON_OWNED.try_with(Arc::clone).ok());
                Ok(true)
            })),
            lidarr: Arc::new(FakeLidarr::default().tracks(|_, _, _| Ok(true))),
            metadata,
            tracker,
            stars,
            upgrades: Arc::new(UpgradeQueue::new()),
            calls,
            library: Arc::default(),
            person: Mutex::new(None),
            hearts: Mutex::new(None),
            walked_with,
        }
    }

    fn own(&self, library: Vec<Candidate>) {
        *self.library.lock() = library;
    }

    fn coordinator(
        &self,
        chain: &[HeartDownloadSource],
        skip_owned: bool,
        soulseek: Option<Arc<dyn ISoulseekLink>>,
        actions: Option<LibraryActionSettings>,
    ) -> Arc<HeartAcquisitionCoordinator> {
        let settings = Arc::new(SettingsStore::for_tests(AppSettings {
            subsonic: SubsonicSettings {
                skip_owned_songs: skip_owned,
                heart_download_sources: chain
                    .iter()
                    .map(|source| HeartDownloadStep {
                        source: *source,
                        song_enabled: Some(true),
                        album_enabled: Some(true),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            },
            soulseek: SoulseekSettings {
                base_url: Some("http://slskd:5030".into()),
                username: Some("u".into()),
                password: Some("p".into()),
                ..Default::default()
            },
            library_actions: actions.unwrap_or_default(),
            ..Default::default()
        }));
        let ownership = Arc::new(LibraryOwnership::new(
            settings.clone(),
            None,
            Arc::new(FakeLocalLibrary::default()),
        ));
        let library = self.library.clone();
        ownership.set_search(Arc::new(move |_| {
            let candidates = library.lock().clone();
            async move { Ok(Some(candidates)) }.boxed()
        }));
        let dir = self.root.path().to_path_buf();
        ownership.set_resolve(Arc::new(move |id| {
            let path = dir.join(format!("{id}.file"));
            async move {
                std::fs::write(&path, [1])?;
                Ok(Some(path.to_string_lossy().into_owned()))
            }
            .boxed()
        }));
        let hearts = Arc::new(HeartOwnership::new(
            ownership,
            self.metadata.clone(),
            settings.clone(),
            Some(self.upgrades.clone()),
            Some(Arc::new(UpgradeSources::new(settings.clone(), None))),
        ));
        if let Some(person) = self.person.lock().clone() {
            hearts.set_person_albums(person);
        }
        *self.hearts.lock() = Some(hearts.clone());
        HeartAcquisitionCoordinator::new(
            settings,
            self.queue.clone(),
            self.downloads.clone(),
            self.lidarr.clone(),
            HeartCoordinatorExtras {
                tracker: Some(self.tracker.clone()),
                soulseek,
                owned: Some(hearts),
                stars: Some(self.stars.clone()),
                ..Default::default()
            },
        )
    }

    fn soulseek_only(&self) -> Arc<HeartAcquisitionCoordinator> {
        self.coordinator(&[HeartDownloadSource::Soulseek], true, None, None)
    }

    /// What the star endpoint does before it hands a song heart to the coordinator.
    fn heart(&self, octo_app: bool) {
        self.tracker.begin(
            "deezer",
            "teardrop",
            Some("teardrop"),
            Some("alice"),
            Some("Massive Attack"),
            Some("Teardrop"),
            Some("Mezzanine"),
        );
        if !octo_app {
            self.stars
                .hold_song("deezer", "teardrop", &alice(), Some("alice"));
        }
    }

    fn stars_sent(&self) -> Vec<IndexMap<String, String>> {
        self.calls
            .lock()
            .iter()
            .filter(|(endpoint, _)| endpoint == "rest/star")
            .map(|(_, parameters)| parameters.clone())
            .collect()
    }

    fn row(&self) -> crate::services::common::AcquisitionSnapshot {
        self.tracker
            .all()
            .into_iter()
            .find(|row| row.external_id == "teardrop")
            .expect("the row")
    }

    async fn acquire_track(&self, coordinator: &Arc<HeartAcquisitionCoordinator>) {
        tokio::time::timeout(
            Duration::from_secs(5),
            coordinator.acquire_track("deezer", "teardrop", Some("alice"), None),
        )
        .await
        .expect("in time")
        .expect("ran");
    }
}

#[tokio::test]
async fn a_heart_on_a_song_you_have_favorites_your_copy_and_downloads_nothing() {
    let f = Fixture::new();
    f.own(vec![owned("nd-9", "Teardrop", "flac", 1000)]);
    f.heart(false);

    f.acquire_track(&f.soulseek_only()).await;

    until(|| f.stars_sent().len() == 1).await;
    let star = &f.stars_sent()[0];
    assert_eq!(star["id"], "nd-9");
    assert_eq!(star["u"], "alice");
    assert!(f.queue.is_idle());
    assert!(f.upgrades.snapshot().is_empty());
}

#[tokio::test]
async fn a_heart_on_an_mp3_you_have_favorites_it_and_queues_better_quality() {
    let f = Fixture::new();
    f.own(vec![owned("nd-9", "Teardrop", "mp3", 320)]);
    f.heart(false);

    f.acquire_track(&f.coordinator(&[HeartDownloadSource::Soulseek], true, None, Some(upgrades_on())))
        .await;

    until(|| f.stars_sent().len() == 1).await;
    assert_eq!(f.stars_sent()[0]["id"], "nd-9");
    assert!(f.queue.is_idle());
    let jobs = f.upgrades.snapshot();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].navidrome_id, "nd-9");
    assert_eq!(jobs[0].origin, "heart");
}

async fn take_download(f: &Fixture) -> Arc<crate::services::common::AcquisitionRequest> {
    tokio::time::timeout(Duration::from_secs(5), f.queue.dequeue(&CancellationToken::new()))
        .await
        .expect("in time")
        .expect("a download")
}

#[tokio::test]
async fn a_heart_on_a_song_you_do_not_have_downloads_it() {
    let f = Arc::new(Fixture::new());
    f.heart(false);

    let coordinator = f.soulseek_only();
    let running = coordinator.clone();
    let chain = tokio::spawn(async move {
        running
            .acquire_track("deezer", "teardrop", Some("alice"), None)
            .await
    });
    let download = take_download(&f).await;

    assert_eq!(download.external_id, "teardrop");
    assert!(download.is_star);
    assert!(f.stars_sent().is_empty());
    f.queue.release(&download);
    download
        .completion
        .try_set_result(f.root.path().join("teardrop.flac").to_string_lossy());
    tokio::time::timeout(Duration::from_secs(5), chain)
        .await
        .expect("in time")
        .expect("joined")
        .expect("ran");
}

/// The heart was the download: it is not a favorite when the song lands, unless
/// StarDownloadsForRequester asks for that (off by default).
#[tokio::test]
async fn a_heart_on_a_song_you_do_not_have_is_not_a_favorite_when_it_lands() {
    let f = Arc::new(Fixture::new());
    f.heart(false);

    let coordinator = f.soulseek_only();
    let running = coordinator.clone();
    let chain = tokio::spawn(async move {
        running
            .acquire_track("deezer", "teardrop", Some("alice"), None)
            .await
    });
    let download = take_download(&f).await;
    // What the download does once the file is placed.
    let placed = f.root.path().join("teardrop.flac").to_string_lossy().into_owned();
    f.tracker.imported(
        "deezer",
        "teardrop",
        Some("Massive Attack"),
        Some("Teardrop"),
        Some(&placed),
    );
    f.queue.release(&download);
    download.completion.try_set_result(placed);
    tokio::time::timeout(Duration::from_secs(5), chain)
        .await
        .expect("in time")
        .expect("joined")
        .expect("ran");

    until(|| f.row().state == AcquisitionState::Done).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(f.stars_sent().is_empty());
    assert_eq!(f.stars.held(), 0);
}

#[tokio::test]
async fn a_heart_on_a_song_you_have_never_waits_for_soulseek() {
    let f = Fixture::new();
    f.own(vec![owned("nd-9", "Teardrop", "flac", 1000)]);
    f.heart(false);

    // slskd is offline and a Soulseek heart would wait up to six hours.
    f.acquire_track(&f.coordinator(
        &[HeartDownloadSource::Soulseek],
        true,
        Some(Arc::new(OfflineLink)),
        None,
    ))
    .await;

    until(|| f.stars_sent().len() == 1).await;
    assert!(f.queue.is_idle());
}

#[tokio::test]
async fn a_heart_on_a_song_you_have_never_sends_lidarr_for_the_album() {
    let f = Fixture::new();
    f.own(vec![owned("nd-9", "Teardrop", "flac", 1000)]);
    f.heart(false);

    f.acquire_track(&f.coordinator(
        &[HeartDownloadSource::Lidarr, HeartDownloadSource::Soulseek],
        true,
        None,
        None,
    ))
    .await;

    until(|| f.stars_sent().len() == 1).await;
    assert!(f.lidarr.track_calls.lock().is_empty());
}

#[tokio::test]
async fn from_octos_own_apps_a_song_you_have_is_left_as_it_is() {
    // Their heart means Add, and the song is already added: no favorite, no download.
    let f = Fixture::new();
    f.own(vec![owned("nd-9", "Teardrop", "flac", 1000)]);
    f.heart(true);

    f.acquire_track(&f.soulseek_only()).await;

    assert!(f.queue.is_idle());
    assert!(f.stars_sent().is_empty());
    until(|| f.row().state == AcquisitionState::Done).await;
    assert_eq!(f.row().library_id.as_deref(), Some("nd-9"));
}

#[tokio::test]
async fn with_the_check_off_every_heart_downloads() {
    let f = Arc::new(Fixture::new());
    f.own(vec![owned("nd-9", "Teardrop", "flac", 1000)]);
    f.heart(false);

    let coordinator = f.coordinator(&[HeartDownloadSource::Soulseek], false, None, None);
    tokio::spawn(async move {
        let _ = coordinator
            .acquire_track("deezer", "teardrop", Some("alice"), None)
            .await;
    });
    let download = take_download(&f).await;

    assert_eq!(download.external_id, "teardrop");
    f.queue.release(&download);
    download
        .completion
        .try_set_result(f.root.path().join("teardrop.flac").to_string_lossy());
}

#[tokio::test]
async fn an_album_you_have_whole_is_favorited_and_nothing_downloads() {
    let f = Fixture::new();
    f.own(vec![
        owned("nd-1", "Angel", "flac", 1000),
        owned("nd-3", "Teardrop", "flac", 1000),
    ]);
    f.tracker.begin_album("deezer", "mezzanine", Some("alice"));
    f.stars.hold_album("deezer", "mezzanine", &alice(), Some("alice"));

    tokio::time::timeout(
        Duration::from_secs(5),
        f.soulseek_only()
            .acquire_album("deezer", "mezzanine", Some("alice"), None),
    )
    .await
    .expect("in time")
    .expect("ran");

    until(|| f.stars_sent().iter().any(|call| call.contains_key("albumId"))).await;
    let album_star = f
        .stars_sent()
        .into_iter()
        .find(|call| call.contains_key("albumId"))
        .expect("an album star");
    assert_eq!(album_star["albumId"], "al-1");
    assert!(f.downloads.album_calls.lock().is_empty());
}

#[tokio::test]
async fn an_album_you_have_partly_goes_to_fetch_the_rest() {
    let f = Fixture::new();
    f.own(vec![owned("nd-3", "Teardrop", "flac", 1000)]);

    tokio::time::timeout(
        Duration::from_secs(5),
        f.soulseek_only()
            .acquire_album("deezer", "mezzanine", Some("alice"), None),
    )
    .await
    .expect("in time")
    .expect("ran");

    let calls = f.downloads.album_calls.lock().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        (calls[0].0.as_str(), calls[0].1.as_str()),
        ("deezer", "mezzanine")
    );
    assert_eq!(calls[0].2, DownloadSource::Soulseek);
}

/// Runs when a chain takes an answer, as a call that lands mid-check would.
type OnTake = Box<dyn Fn(&FakePerson) + Send + Sync>;

/// The person's own sign-in as a test sets it.
#[derive(Default)]
struct FakePerson {
    only_they_can_say: bool,
    answers: Mutex<HashMap<(String, String, String), PersonAlbum>>,
    held: Mutex<Vec<(String, String, String, bool)>>,
    on_take: Mutex<Option<OnTake>>,
}

#[async_trait::async_trait]
impl PersonAlbums for FakePerson {
    async fn only_the_person_can_say(&self) -> bool {
        self.only_they_can_say
    }

    fn note(&self, user: &str, provider: &str, album_id: &str, answer: PersonAlbum) {
        self.answers
            .lock()
            .insert((user.into(), provider.into(), album_id.into()), answer);
    }

    fn take(&self, user: &str, provider: &str, album_id: &str) -> Option<PersonAlbum> {
        if let Some(hook) = self.on_take.lock().as_ref() {
            hook(self);
        }
        self.answers
            .lock()
            .remove(&(user.into(), provider.into(), album_id.into()))
    }

    fn hold(&self, user: &str, provider: &str, album_id: &str, saved: bool) {
        self.held
            .lock()
            .push((user.into(), provider.into(), album_id.into(), saved));
    }

    fn held_of(&self, user: &str) -> Vec<(String, String, bool)> {
        self.held
            .lock()
            .iter()
            .filter(|(u, ..)| u == user)
            .map(|(_, p, a, saved)| (p.clone(), a.clone(), *saved))
            .collect()
    }

    fn release(&self, user: &str, provider: &str, album_id: &str) {
        self.held
            .lock()
            .retain(|(u, p, a, _)| !(u == user && p == provider && a == album_id));
    }
}

impl Fixture {
    fn asking(&self, only_they_can_say: bool) -> Arc<FakePerson> {
        let person = Arc::new(FakePerson {
            only_they_can_say,
            ..Default::default()
        });
        *self.person.lock() = Some(person.clone());
        person
    }

    fn built(&self) -> Arc<HeartOwnership> {
        self.hearts.lock().clone().expect("a coordinator was built")
    }
}

/// Navidrome as alice's own sign-in answers it, every call counted by its endpoint: `holds` is her
/// copy of an album (its title and song titles), None when her folders lack it.
#[derive(Default)]
struct AlicesNavidrome {
    holds: Option<(String, Vec<String>)>,
    refuses: bool,
    hangs: bool,
    calls: Mutex<Vec<String>>,
}

impl AlicesNavidrome {
    fn holding(title: &str, songs: &[&str]) -> AlicesNavidrome {
        AlicesNavidrome {
            holds: Some((title.into(), songs.iter().map(|song| song.to_string()).collect())),
            ..Default::default()
        }
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().clone()
    }
}

#[async_trait::async_trait]
impl PersonSearch for AlicesNavidrome {
    fn user(&self) -> &str {
        "alice"
    }

    async fn album_here(&self, _artist: &str, _title: &str, _year: i32) -> HereAnswer {
        HereAnswer::Unknown
    }

    async fn ask(&self, endpoint: &str, _query: &[(&str, String)]) -> Asked {
        self.calls.lock().push(endpoint.to_string());
        if self.hangs {
            return std::future::pending().await;
        }
        if self.refuses {
            return Asked::Refused;
        }
        let (albums, songs): (Vec<Value>, Vec<Value>) = match &self.holds {
            Some((title, songs)) => (
                vec![json!({"id": "nd-album", "name": title, "artist": "Massive Attack", "songCount": songs.len()})],
                songs
                    .iter()
                    .enumerate()
                    .map(|(n, song)| json!({"id": format!("nd-{n}"), "title": song, "suffix": "flac", "bitRate": 1000}))
                    .collect(),
            ),
            None => (Vec::new(), Vec::new()),
        };
        Asked::Answer(if endpoint == "search3" {
            json!({"subsonic-response": {"status": "ok", "searchResult3": {"album": albums}}})
        } else {
            json!({"subsonic-response": {"status": "ok", "album": {"id": "nd-album", "song": songs}}})
        })
    }
}

/// Alice's own answer for "Mezzanine", noted for the heart's chain.
async fn note_alices_answer(f: &Fixture, person: &FakePerson, navidrome: &AlicesNavidrome) {
    match ask_album(&f.built(), navidrome, "deezer", "mezzanine").await {
        AlbumAnswer::Answer(answer) => person.note("alice", "deezer", "mezzanine", answer),
        _ => panic!("Navidrome answered as alice"),
    }
}

async fn album_heart(coordinator: &Arc<HeartAcquisitionCoordinator>) {
    tokio::time::timeout(
        Duration::from_secs(5),
        coordinator.acquire_album("deezer", "mezzanine", Some("alice"), None),
    )
    .await
    .expect("in time")
    .expect("ran");
}

fn both() -> Vec<Candidate> {
    vec![
        owned("nd-1", "Angel", "flac", 1000),
        owned("nd-3", "Teardrop", "flac", 1000),
    ]
}

#[tokio::test]
async fn a_fully_owned_album_downloads_nothing_after_two_calls_as_the_person() {
    let f = Fixture::new();
    let person = f.asking(true);
    f.tracker.begin_album("deezer", "mezzanine", Some("alice"));
    f.stars.hold_album("deezer", "mezzanine", &alice(), Some("alice"));
    let coordinator = f.soulseek_only();
    let navidrome = AlicesNavidrome::holding("Mezzanine", &["Teardrop", "Angel"]);
    note_alices_answer(&f, &person, &navidrome).await;

    album_heart(&coordinator).await;

    until(|| f.stars_sent().iter().any(|call| call.contains_key("albumId"))).await;
    assert!(
        f.downloads.album_calls.lock().is_empty(),
        "the scan account saw nothing, alice's own sign-in saw it all"
    );
    assert_eq!(
        navidrome.calls(),
        vec!["search3".to_string(), "getAlbum".to_string()],
        "exactly two calls"
    );
    assert!(person.held.lock().is_empty());
}

#[tokio::test]
async fn an_owned_thirty_song_album_is_whole_with_one_search() {
    let f = Fixture::new();
    let titles: Vec<String> = (1..=30).map(|n| format!("Part {n}")).collect();
    f.metadata.albums.lock().insert(
        ("deezer".into(), "thirty".into()),
        Album {
            title: "Thirty".into(),
            artist: "Massive Attack".into(),
            songs: titles
                .iter()
                .map(|title| song(title, &title.to_lowercase(), 200))
                .collect(),
            ..Default::default()
        },
    );
    let _coordinator = f.soulseek_only();
    // Listed in another order: songs are matched by title, never by place.
    let listed: Vec<&str> = titles.iter().rev().map(String::as_str).collect();
    let navidrome = AlicesNavidrome::holding("Thirty", &listed);
    let answer = ask_album(&f.built(), &navidrome, "deezer", "thirty").await;
    assert!(matches!(answer, AlbumAnswer::Answer(PersonAlbum::Whole(_, songs)) if songs.len() == 30));
    assert_eq!(
        navidrome.calls(),
        vec!["search3".to_string(), "getAlbum".to_string()],
        "one search3, never one per song"
    );
}

struct ListedNavidrome {
    listed: Vec<Value>,
    songs: HashMap<String, Vec<String>>,
    asked: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl PersonSearch for ListedNavidrome {
    fn user(&self) -> &str {
        "alice"
    }

    async fn album_here(&self, _artist: &str, _title: &str, _year: i32) -> HereAnswer {
        HereAnswer::Unknown
    }

    async fn ask(&self, endpoint: &str, query: &[(&str, String)]) -> Asked {
        let id = query
            .iter()
            .find(|(key, _)| *key == "id")
            .map(|(_, value)| value.clone());
        self.asked.lock().push(match &id {
            Some(id) => format!("{endpoint} {id}"),
            None => endpoint.to_string(),
        });
        let Some(id) = id else {
            return Asked::Answer(
                json!({"subsonic-response": {"status": "ok", "searchResult3": {"album": self.listed.clone()}}}),
            );
        };
        let songs: Vec<Value> = self
            .songs
            .get(&id)
            .into_iter()
            .flatten()
            .enumerate()
            .map(|(n, title)| json!({"id": format!("{id}-{n}"), "title": title, "suffix": "flac", "bitRate": 1000}))
            .collect();
        Asked::Answer(json!({"subsonic-response": {"status": "ok", "album": {"id": id, "song": songs}}}))
    }
}

#[tokio::test]
async fn the_album_heart_opens_the_listed_album_by_its_artist_not_the_first() {
    let f = Fixture::new();
    let titles: Vec<String> = (1..=30).map(|n| format!("Part {n}")).collect();
    f.metadata.albums.lock().insert(
        ("deezer".into(), "thirty".into()),
        Album {
            title: "Thirty".into(),
            artist: "Massive Attack".into(),
            songs: titles
                .iter()
                .map(|title| song(title, &title.to_lowercase(), 200))
                .collect(),
            ..Default::default()
        },
    );
    let _coordinator = f.soulseek_only();
    let navidrome = ListedNavidrome {
        listed: vec![
            json!({"id": "nd-tribute", "name": "Thirty", "artist": "A Tribute Band", "songCount": 2}),
            json!({"id": "nd-album", "name": "Thirty", "artist": "Massive Attack", "songCount": 30}),
        ],
        songs: HashMap::from([
            (
                "nd-tribute".to_string(),
                vec!["Part 1".to_string(), "Part 2".to_string()],
            ),
            ("nd-album".to_string(), titles.clone()),
        ]),
        asked: Mutex::new(Vec::new()),
    };

    let answer = ask_album(&f.built(), &navidrome, "deezer", "thirty").await;

    assert_eq!(
        navidrome.asked.lock().clone(),
        vec!["search3".to_string(), "getAlbum nd-album".to_string()],
        "the album by the hearted artist is the one opened"
    );
    assert!(matches!(answer, AlbumAnswer::Answer(PersonAlbum::Whole(_, songs)) if songs.len() == 30));
}

#[tokio::test]
async fn a_partly_owned_album_goes_to_the_album_chain() {
    let f = Fixture::new();
    let person = f.asking(true);
    let coordinator = f.soulseek_only();
    let navidrome = AlicesNavidrome::holding("Mezzanine", &["Teardrop"]);
    note_alices_answer(&f, &person, &navidrome).await;

    album_heart(&coordinator).await;

    assert_eq!(f.downloads.album_calls.lock().len(), 1, "the download starts");
    assert_eq!(navidrome.calls().len(), 2);
    // The walk runs with alice's Teardrop, so it fetches only Angel.
    let walked = f.walked_with.lock().clone();
    assert_eq!(walked.len(), 1);
    let theirs = walked[0].clone().expect("the person's songs go with the walk");
    assert_eq!(
        *theirs,
        HashMap::from([("teardrop".to_string(), "nd-0".to_string())])
    );
}

#[tokio::test]
async fn an_album_the_person_lacks_walks_with_an_empty_set_and_the_scan_path_with_none() {
    // Alice has none of it: the walk runs with her empty set, so the scan account's view of
    // another person's folder skips nothing.
    let f = Fixture::new();
    f.own(both());
    let person = f.asking(true);
    let coordinator = f.soulseek_only();
    note_alices_answer(&f, &person, &AlicesNavidrome::default()).await;
    album_heart(&coordinator).await;
    let walked = f.walked_with.lock().clone();
    assert_eq!(walked.len(), 1);
    assert!(walked[0].as_ref().is_some_and(|theirs| theirs.is_empty()));

    // With the scan account's view (one folder), the walk runs without the person's set, as today.
    let f = Fixture::new();
    let coordinator = f.soulseek_only();
    album_heart(&coordinator).await;
    let walked = f.walked_with.lock().clone();
    assert_eq!(walked.len(), 1);
    assert!(walked[0].is_none());
}

#[tokio::test]
async fn an_album_only_in_another_persons_folder_downloads_after_one_call() {
    let f = Fixture::new();
    f.own(both()); // in another person's folder: the scan account sees it, alice does not
    let person = f.asking(true);
    let coordinator = f.soulseek_only();
    let navidrome = AlicesNavidrome::default();
    note_alices_answer(&f, &person, &navidrome).await;

    album_heart(&coordinator).await;

    assert_eq!(f.downloads.album_calls.lock().len(), 1, "the download starts");
    assert_eq!(
        navidrome.calls(),
        vec!["search3".to_string()],
        "no match, no getAlbum"
    );
}

#[test]
fn a_catalog_album_without_songs_counts_navidromes_song_count() {
    let album = |count: i32| Album {
        title: "Mezzanine".into(),
        artist: "Massive Attack".into(),
        song_count: Some(count),
        ..Default::default()
    };
    let listed = vec![
        json!({"id": "nd-1", "title": "Angel", "suffix": "mp3", "bitRate": 320}),
        json!({"id": "nd-3", "title": "Teardrop", "suffix": "flac", "bitRate": 1000}),
    ];
    let whole = person_album(album(2), &listed, Some(2));
    assert!(matches!(&whole, PersonAlbum::Whole(_, songs) if songs.len() == 2 && songs[1].1.lossless));
    assert!(
        matches!(person_album(album(11), &listed, Some(2)), PersonAlbum::Missing),
        "fewer than the catalog's count"
    );
    assert!(
        matches!(person_album(album(2), &listed, None), PersonAlbum::Missing),
        "no count to go by"
    );
}

#[tokio::test(start_paused = true)]
async fn a_person_call_that_hangs_gives_no_answer_within_person_wait() {
    let f = Fixture::new();
    let _coordinator = f.soulseek_only();
    let hangs = AlicesNavidrome {
        hangs: true,
        ..Default::default()
    };
    let started = tokio::time::Instant::now();
    assert!(matches!(
        ask_album(&f.built(), &hangs, "deezer", "mezzanine").await,
        AlbumAnswer::NoAnswer
    ));
    let waited = started.elapsed();
    assert!(
        waited >= PERSON_WAIT && waited < PERSON_WAIT * 2,
        "one wait, then no answer: {waited:?}"
    );
    let refuses = AlicesNavidrome {
        refuses: true,
        ..Default::default()
    };
    assert!(matches!(
        ask_album(&f.built(), &refuses, "deezer", "mezzanine").await,
        AlbumAnswer::Refused
    ));
}

#[tokio::test]
async fn a_heart_with_no_answer_is_held_and_nothing_downloads() {
    let f = Fixture::new();
    f.own(both());
    let person = f.asking(true);
    let coordinator = f.soulseek_only();

    album_heart(&coordinator).await;

    assert!(
        f.downloads.album_calls.lock().is_empty(),
        "never downloaded blind"
    );
    assert!(
        f.stars_sent().is_empty(),
        "nor taken as owned from the scan account's view"
    );
    assert_eq!(
        *person.held.lock(),
        vec![(
            "alice".to_string(),
            "deezer".to_string(),
            "mezzanine".to_string(),
            false
        )]
    );
}

#[tokio::test]
async fn a_held_heart_is_settled_by_the_persons_next_call() {
    let f = Fixture::new();
    let person = f.asking(true);
    f.stars.hold_album("deezer", "mezzanine", &alice(), Some("alice"));
    let coordinator = f.soulseek_only();
    album_heart(&coordinator).await;
    assert_eq!(person.held_of("alice").len(), 1);

    let navidrome = AlicesNavidrome::holding("Mezzanine", &["Angel", "Teardrop"]);
    let settled = settle_held(&f.built(), &coordinator, person.as_ref(), &navidrome, "alice").await;

    assert_eq!(
        settled,
        HeartSettle {
            started: 1,
            refused: false
        }
    );
    assert!(person.held_of("alice").is_empty());
    until(|| f.stars_sent().iter().any(|call| call.contains_key("albumId"))).await;
    assert!(f.downloads.album_calls.lock().is_empty());
}

#[tokio::test]
async fn a_call_landing_mid_check_still_ends_with_the_heart_started() {
    let f = Fixture::new();
    let person = f.asking(true);
    f.stars.hold_album("deezer", "mezzanine", &alice(), Some("alice"));
    let coordinator = f.soulseek_only();
    coordinator.use_album_hearts(Arc::new(AlbumHeartStore::new(None)));
    let seen: Arc<Mutex<Vec<(HeldStart, usize)>>> = Arc::default();
    let (weak, record) = (Arc::downgrade(&coordinator), seen.clone());
    *person.on_take.lock() = Some(Box::new(move |person: &FakePerson| {
        if let Some(coordinator) = weak.upgrade() {
            let start = coordinator.start_held_album("alice", "deezer", "mezzanine", true);
            record.lock().push((start, person.held_of("alice").len()));
        }
    }));

    coordinator.queue_album("deezer", "mezzanine", Some("alice"));
    until(|| person.held_of("alice").len() == 1).await;

    assert_eq!(
        *seen.lock(),
        vec![(HeldStart::NotYet, 0)],
        "mid-check the heart is neither started nor held, so no answer is lost"
    );
    *person.on_take.lock() = None;
    let navidrome = AlicesNavidrome::holding("Mezzanine", &["Angel", "Teardrop"]);
    let settled = settle_held(&f.built(), &coordinator, person.as_ref(), &navidrome, "alice").await;
    assert_eq!(
        settled.started, 1,
        "held only once parked, so the next call starts it"
    );
    until(|| f.stars_sent().iter().any(|call| call.contains_key("albumId"))).await;
    until(|| !coordinator.has_album_heart("deezer", "mezzanine")).await;
    assert!(f.downloads.album_calls.lock().is_empty());
}

#[tokio::test]
async fn a_wanted_download_the_person_lacks_starts_and_is_never_held() {
    let f = Fixture::new();
    let person = f.asking(true);
    let coordinator = f.soulseek_only();

    coordinator.queue_missing_album_for("deezer", "mezzanine", "alice", AcquisitionTarget::Shared);

    until(|| f.downloads.album_calls.lock().len() == 1).await;
    assert!(
        person.held.lock().is_empty(),
        "Wanted already asked; the chain does not wait on alice"
    );
}

#[tokio::test(start_paused = true)]
async fn a_held_heart_with_no_answer_moves_to_the_back_and_ends_the_settle() {
    let f = Fixture::new();
    let person = f.asking(true);
    let coordinator = f.soulseek_only();
    person.hold("alice", "deezer", "mezzanine", false);
    person.hold("alice", "deezer", "teardrop-single", false);
    let hangs = AlicesNavidrome {
        hangs: true,
        ..Default::default()
    };

    let settled = settle_held(&f.built(), &coordinator, person.as_ref(), &hangs, "alice").await;

    assert_eq!(
        settled,
        HeartSettle::default(),
        "a timeout is not a refusal: the turn is kept"
    );
    assert_eq!(
        hangs.calls(),
        vec!["search3".to_string()],
        "the settle ends at the first heart with no answer"
    );
    let order: Vec<String> = person
        .held_of("alice")
        .into_iter()
        .map(|(_, album, _)| album)
        .collect();
    assert_eq!(
        order,
        vec!["teardrop-single".to_string(), "mezzanine".to_string()]
    );
}

#[tokio::test]
async fn a_refused_sign_in_ends_the_heart_settle_as_it_stands() {
    let f = Fixture::new();
    let person = f.asking(true);
    let coordinator = f.soulseek_only();
    person.hold("alice", "deezer", "mezzanine", false);
    let refuses = AlicesNavidrome {
        refuses: true,
        ..Default::default()
    };

    let settled = settle_held(&f.built(), &coordinator, person.as_ref(), &refuses, "alice").await;

    assert_eq!(
        settled,
        HeartSettle {
            started: 0,
            refused: true
        }
    );
    assert_eq!(person.held_of("alice").len(), 1);
}

#[tokio::test]
async fn with_one_folder_an_album_heart_checks_as_today() {
    let f = Fixture::new();
    f.own(both());
    let person = f.asking(false);
    f.tracker.begin_album("deezer", "mezzanine", Some("alice"));
    f.stars.hold_album("deezer", "mezzanine", &alice(), Some("alice"));

    album_heart(&f.soulseek_only()).await;

    until(|| f.stars_sent().iter().any(|call| call.contains_key("albumId"))).await;
    assert!(f.downloads.album_calls.lock().is_empty());
    assert!(person.held.lock().is_empty(), "the library's own check stood");
}

#[tokio::test]
async fn under_stream_only_an_owned_mp3_is_not_queued_for_better_quality() {
    use crate::services::library::{LibraryOwnership, OwnedCopy, UpgradeSources};
    use crate::services::outside_music::set_outside_music;
    use octo_core::settings::OutsideMusic;

    let f = Fixture::new();
    let settings = Arc::new(SettingsStore::for_tests(AppSettings {
        soulseek: SoulseekSettings {
            base_url: Some("http://slskd:5030".into()),
            username: Some("u".into()),
            password: Some("p".into()),
            ..Default::default()
        },
        library_actions: upgrades_on(),
        ..Default::default()
    }));
    let hearts = HeartOwnership::new(
        Arc::new(LibraryOwnership::new(
            settings.clone(),
            None,
            Arc::new(FakeLocalLibrary::default()),
        )),
        f.metadata.clone(),
        settings.clone(),
        Some(f.upgrades.clone()),
        Some(Arc::new(UpgradeSources::new(settings.clone(), None))),
    );
    let owned = OwnedCopy {
        navidrome_id: Some("nd-9".into()),
        absolute_path: "/music/Massive Attack/Mezzanine/03 - Teardrop.mp3".into(),
        suffix: "mp3".into(),
        bit_rate: 320,
        lossless: false,
    };
    let teardrop = song("Teardrop", "teardrop", 330);
    set_outside_music(&settings, OutsideMusic::StreamOnly);

    assert!(!hearts.queue_upgrade_if_wanted(&owned, &teardrop, Some("alice")));
    assert!(f.upgrades.snapshot().is_empty());

    set_outside_music(&settings, OutsideMusic::StreamAndSave);
    assert!(hearts.queue_upgrade_if_wanted(&owned, &teardrop, Some("alice")));
    assert_eq!(f.upgrades.snapshot().len(), 1);
}
