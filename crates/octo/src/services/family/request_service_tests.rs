//! Requests from making to done: met without a download where they can be, waiting for an
//! approver where they must, fetched into the family pool, and done only once the library
//! index finds the song in the member's own library.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use octo_core::family::abilities::{Preset, RequestQuality};
use octo_core::family::request::{RequestKind, RequestOutcome, RequestState};
use octo_core::models::domain::{Album, Song};
use parking_lot::Mutex;
use serde_json::json;
use wiremock::MockServer;

use super::*;
use crate::services::family::personal_library::PersonalLibrary;
use crate::services::family::pool::FamilyPlacement;
use crate::services::family::request_store::RequestStore;
use crate::services::family::test_support::{
    World, eventually, member, navidrome_with_songs, song_row, write_file,
};
use crate::services::library::OwnedCopy;

/// Outside songs are `ext-test-song-<n>`, albums `ext-test-album-<n>`; each song's title is
/// "Song <n>" by "Artist".
#[derive(Default)]
struct Catalog {
    shared: Mutex<HashSet<String>>,
    lossy_shared: Mutex<HashSet<String>>,
    /// How long a song lookup takes.
    delay: Mutex<Duration>,
}

#[async_trait]
impl RequestCatalog for Catalog {
    fn outside(&self, id: &str) -> Option<OutsideTarget> {
        if let Some(n) = id.strip_prefix("ext-test-song-") {
            return Some(OutsideTarget {
                kind: RequestKind::Song,
                provider: "test".into(),
                external_id: n.into(),
            });
        }
        id.strip_prefix("ext-test-album-").map(|_| OutsideTarget {
            kind: RequestKind::Album,
            provider: "test".into(),
            external_id: id.into(),
        })
    }

    async fn song(&self, _: &str, external_id: &str) -> Option<Song> {
        let delay = *self.delay.lock();
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        Some(Song {
            title: format!("Song {external_id}"),
            artist: "Artist".into(),
            album: "Album".into(),
            external_provider: Some("test".into()),
            external_id: Some(external_id.into()),
            ..Default::default()
        })
    }

    async fn album(&self, _: &str, external_id: &str) -> Option<Album> {
        Some(Album {
            title: format!("Album {external_id}"),
            artist: "Artist".into(),
            songs: vec![self.song("test", "a1").await?, self.song("test", "a2").await?],
            ..Default::default()
        })
    }

    async fn shared_copy(&self, song: &Song) -> Option<OwnedCopy> {
        let lossless = self.shared.lock().contains(&song.title);
        let lossy = self.lossy_shared.lock().contains(&song.title);
        (lossless || lossy).then(|| OwnedCopy {
            navidrome_id: Some(format!("shared-{}", song.title)),
            absolute_path: format!("/music/{}.flac", song.title),
            suffix: if lossless { "flac" } else { "mp3" }.into(),
            bit_rate: if lossless { 900 } else { 320 },
            lossless,
        })
    }
}

/// Downloads that land at once in the family pool, like the worker would place them.
struct Fetcher {
    pool: Arc<FamilyPool>,
    in_flight: Mutex<HashSet<String>>,
    no_flac: Mutex<bool>,
    /// Every download fails because Mornye's check is paused.
    mornye_waits: Mutex<bool>,
    asked: Mutex<Vec<(String, String, RequestQuality)>>,
    upgrades: Mutex<Vec<(String, String)>>,
    imports: Mutex<Vec<(String, String)>>,
    /// When set, songs land in this shared folder instead, as when someone wanted them shared.
    lands_shared: Mutex<Option<String>>,
    /// How long a song takes to land.
    delay: Mutex<Duration>,
}

impl Fetcher {
    fn new(pool: Arc<FamilyPool>) -> Self {
        Fetcher {
            pool,
            in_flight: Mutex::new(HashSet::new()),
            no_flac: Mutex::new(false),
            mornye_waits: Mutex::new(false),
            asked: Mutex::new(Vec::new()),
            upgrades: Mutex::new(Vec::new()),
            imports: Mutex::new(Vec::new()),
            lands_shared: Mutex::new(None),
            delay: Mutex::new(Duration::ZERO),
        }
    }
}

#[async_trait]
impl RequestFetcher for Fetcher {
    fn in_flight(&self, provider: &str, external_id: &str) -> bool {
        self.in_flight
            .lock()
            .contains(&format!("{provider}:{external_id}"))
    }

    async fn song(
        &self,
        user: &str,
        provider: &str,
        external_id: &str,
        quality: RequestQuality,
        song: Option<&Song>,
    ) -> Fetched {
        self.asked
            .lock()
            .push((user.to_string(), external_id.to_string(), quality));
        let delay = *self.delay.lock();
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        if quality == RequestQuality::Flac && *self.no_flac.lock() {
            return Fetched::Failed("No Soulseek FLAC found".into());
        }
        if *self.mornye_waits.lock() {
            let pause = octo_core::spotiflac::check::CheckPause {
                until_utc: chrono::Utc::now() + chrono::Duration::minutes(15),
                labels: vec!["Example".into()],
                holding: Vec::new(),
                url: String::new(),
            };
            let error =
                crate::services::spotiflac::MornyeWaiting::new(pause, false, chrono::Utc::now()).into_error();
            return fetched_failure(&error);
        }
        let extension = if quality == RequestQuality::Mp3 {
            "mp3"
        } else {
            "flac"
        };
        if let Some(shared) = self.lands_shared.lock().clone() {
            let path = format!("{shared}/Artist/Album/{external_id}.{extension}");
            if !std::path::Path::new(&path).exists() {
                write_file(&path, 1_000);
            }
            return Fetched::Landed(path);
        }
        let path = format!(
            "{}/Artist/Album/{external_id}.{extension}",
            self.pool.pool_root_path()
        );
        write_file(&path, 1_000);
        self.pool
            .placed(
                &path,
                song.expect("a song"),
                provider,
                external_id,
                &[user.to_string()],
                false,
            )
            .await;
        Fetched::Landed(path)
    }

    async fn album(&self, user: &str, provider: &str, _: &str) -> Vec<String> {
        let mut landed = Vec::new();
        for n in ["a1", "a2"] {
            let song = Song {
                title: format!("Song {n}"),
                artist: "Artist".into(),
                ..Default::default()
            };
            if let Fetched::Landed(path) = self
                .song(user, provider, n, RequestQuality::Best, Some(&song))
                .await
            {
                landed.push(path);
            }
        }
        landed
    }

    fn upgrade(&self, owner: &str, navidrome_id: &str, _: &RequestFacts) -> bool {
        self.upgrades
            .lock()
            .push((owner.to_string(), navidrome_id.to_string()));
        true
    }

    fn upgrade_result(&self, navidrome_id: &str) -> Option<Result<(), String>> {
        self.upgrades
            .lock()
            .iter()
            .any(|(_, id)| id == navidrome_id)
            .then_some(Ok(()))
    }

    async fn import(&self, user: &str, list_id: &str) -> Result<(), FailureKind> {
        self.imports.lock().push((user.to_string(), list_id.to_string()));
        Ok(())
    }
}

struct Setup {
    world: World,
    catalog: Arc<Catalog>,
    fetcher: Arc<Fetcher>,
    service: Arc<RequestService>,
    events: tokio::sync::broadcast::Receiver<FamilyEvent>,
}

fn setup(world: World) -> Setup {
    world.family.upsert_member(member("kim", Preset::Kid, 5));
    let catalog = Arc::new(Catalog::default());
    let fetcher = Arc::new(Fetcher::new(world.pool.clone()));
    let events = Arc::new(FamilyEvents::new());
    let receiver = events.subscribe();
    let personal = Arc::new(PersonalLibrary::new(
        world.settings.clone(),
        world.family.clone(),
        world.index.clone(),
        world.pool.clone(),
    ));
    let service = RequestService::with_timing(
        RequestParts {
            settings: world.settings.clone(),
            family: world.family.clone(),
            requests: Arc::new(RequestStore::in_memory()),
            personal,
            catalog: catalog.clone(),
            fetcher: fetcher.clone(),
            stars: world.stars.clone(),
            events,
            playlists: world.playlists.clone(),
        },
        RequestTiming {
            poll: Duration::from_millis(10),
            upgrade_wait: Duration::from_millis(500),
        },
    );
    Setup {
        world,
        catalog,
        fetcher,
        service,
        events: receiver,
    }
}

/// A Navidrome whose index knows `songs` in Alex's (3) or Sam's (4) library, by path inside it.
async fn navidrome_knowing(world: &World, songs: &[(&str, i64, &str)]) -> MockServer {
    let members = world.members();
    let rows: Vec<_> = songs
        .iter()
        .map(|(id, library, relative)| {
            let user = if *library == 3 { "alex" } else { "sam" };
            song_row(id, *library, &format!("{members}/{user}"), relative, 1_000)
        })
        .collect();
    navidrome_with_songs(json!(rows)).await
}

fn state_of(setup: &Setup, id: &str) -> RequestState {
    setup.service.get(id).expect("kept").state
}

#[tokio::test]
async fn already_shared_is_done_at_once() {
    let setup = setup(World::new(None));
    setup.catalog.shared.lock().insert("Song 1".into());
    let made = setup
        .service
        .create("sam", "ext-test-song-1", RequestQuality::Best, None)
        .await
        .expect("made");
    assert_eq!(made.state, RequestState::Done);
    assert_eq!(made.outcome, Some(RequestOutcome::AlreadyShared));
    assert_eq!(made.library_song_id.as_deref(), Some("shared-Song 1"));
    assert_eq!(setup.service.quota_used("sam"), 0, "no download, no slot");
    assert!(setup.fetcher.asked.lock().is_empty());
    assert!(
        setup
            .world
            .stars
            .asked
            .lock()
            .contains(&("sam".into(), "shared-Song 1".into()))
    );
}

#[tokio::test]
async fn a_song_another_member_has_is_added_at_once() {
    let mut setup = setup(World::new(None));
    let pooled = setup.world.pool_file("Artist/Album/7.flac", 10);
    let song = setup.catalog.song("test", "7").await.expect("a song");
    setup
        .world
        .pool
        .placed(&pooled, &song, "test", "7", &["sam".to_string()], false)
        .await;

    let made = setup
        .service
        .create("alex", "ext-test-song-7", RequestQuality::Best, None)
        .await
        .expect("made");
    assert_eq!(made.state, RequestState::Done);
    assert_eq!(made.outcome, Some(RequestOutcome::AddedFromFamily));
    let link = format!("{}/alex/Artist/Album/7.flac", setup.world.members());
    assert!(std::fs::symlink_metadata(&link).is_ok());
    assert!(setup.fetcher.asked.lock().is_empty(), "no download");
    assert_eq!(setup.service.quota_used("alex"), 0);
    assert!(matches!(setup.events.try_recv(), Ok(FamilyEvent::RequestDone(_))));

    // A kid's request for the same song still waits: approval is about what they hear.
    let kid = setup
        .service
        .create("kim", "ext-test-song-7", RequestQuality::Mp3, None)
        .await
        .expect("made");
    assert_eq!(kid.state, RequestState::Pending);
}

#[tokio::test]
async fn auto_approve_enqueues_at_once() {
    let world = World::new(None);
    let navidrome = navidrome_knowing(&world, &[("alex-2", 3, "Artist/Album/2.flac")]).await;
    world.point_at(&navidrome.uri());
    let setup = setup(world);
    let made = setup
        .service
        .create("alex", "ext-test-song-2", RequestQuality::Best, None)
        .await
        .expect("made");
    assert_eq!(made.state, RequestState::Approved);
    assert!(
        eventually(|| state_of(&setup, &made.id) == RequestState::Done).await,
        "{:?}",
        setup.service.get(&made.id)
    );
    let done = setup.service.get(&made.id).expect("kept");
    assert_eq!(done.outcome, Some(RequestOutcome::Downloaded));
    assert_eq!(done.library_song_id.as_deref(), Some("alex-2"));
    assert_eq!(
        setup.fetcher.asked.lock()[0],
        ("alex".into(), "2".into(), RequestQuality::Best)
    );
    assert_eq!(setup.service.quota_used("alex"), 1);
}

#[tokio::test]
async fn done_only_after_index_sees_it() {
    let world = World::new(None);
    // Navidrome has not scanned the song yet.
    let navidrome = navidrome_knowing(&world, &[]).await;
    world.point_at(&navidrome.uri());
    let setup = setup(world);
    let made = setup
        .service
        .create("alex", "ext-test-song-3", RequestQuality::Best, None)
        .await
        .expect("made");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        state_of(&setup, &made.id),
        RequestState::Approved,
        "not done before it shows"
    );

    // The scan finds it.
    let rows = json!([song_row(
        "alex-3",
        3,
        &format!("{}/alex", setup.world.members()),
        "Artist/Album/3.flac",
        1_000
    )]);
    let found = navidrome_with_songs(rows).await;
    setup.world.point_at(&found.uri());
    assert!(eventually(|| state_of(&setup, &made.id) == RequestState::Done).await);
    assert_eq!(
        setup
            .service
            .get(&made.id)
            .expect("kept")
            .library_song_id
            .as_deref(),
        Some("alex-3")
    );
    assert!(setup.world.pool.links_seen());
}

#[tokio::test]
async fn a_song_that_never_shows_fails_after_its_own_copy_was_tried() {
    let world = World::new(None);
    let navidrome = navidrome_knowing(&world, &[]).await;
    world.point_at(&navidrome.uri());
    let setup = setup(world);
    let made = setup
        .service
        .create("alex", "ext-test-song-4", RequestQuality::Best, None)
        .await
        .expect("made");
    let failed = eventually(|| state_of(&setup, &made.id) == RequestState::Failed).await;
    assert!(failed, "{:?}", setup.service.get(&made.id));
    let request = setup.service.get(&made.id).expect("kept");
    assert_eq!(
        request
            .failure
            .as_ref()
            .map(|failure| failure.english())
            .as_deref(),
        Some("The song did not show up in your library.")
    );
    assert_eq!(
        request
            .failure
            .as_ref()
            .map(|failure| failure.render(octo_core::i18n::Lang::Ru))
            .as_deref(),
        Some("Трек так и не появился в вашей медиатеке.")
    );
    // This one link became a copy; nobody else's links change for a scan that was only slow.
    let link = format!("{}/alex/Artist/Album/4.flac", setup.world.members());
    assert!(
        !std::fs::symlink_metadata(&link)
            .expect("there")
            .file_type()
            .is_symlink()
    );
    assert_eq!(setup.world.pool.mode(), LinkMode::Symlink);
}

#[tokio::test]
async fn a_copy_navidrome_shows_where_it_never_showed_the_link_is_done() {
    let world = World::new(None);
    // Navidrome lists the song at Alex's place, but only once it is a real file there.
    let members = world.members();
    let rows = json!([song_row(
        "alex-30",
        3,
        &format!("{members}/alex"),
        "Artist/Album/30.flac",
        1_000
    )]);
    let shows_files = navidrome_with_songs(rows).await;
    let shows_nothing = navidrome_knowing(&world, &[]).await;
    world.point_at(&shows_nothing.uri());
    let setup = setup(world);
    let link = format!("{members}/alex/Artist/Album/30.flac");
    let watcher = {
        let (settings, link) = (setup.world.settings.clone(), link.clone());
        let url = shows_files.uri();
        tokio::spawn(async move {
            loop {
                let is_file = std::fs::symlink_metadata(&link).is_ok_and(|m| m.file_type().is_file());
                if is_file {
                    let mut now = settings.current().as_ref().clone();
                    now.subsonic.url = Some(url);
                    settings.set(now);
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
    };
    let made = setup
        .service
        .create("alex", "ext-test-song-30", RequestQuality::Best, None)
        .await
        .expect("made");
    assert!(eventually(|| state_of(&setup, &made.id) == RequestState::Done).await);
    watcher.await.expect("joins");
    assert_eq!(setup.world.pool.store().link_state().unshown, 1);
    assert_eq!(
        setup.world.pool.mode(),
        LinkMode::Symlink,
        "once is not enough to give up on links"
    );
}

#[tokio::test]
async fn a_link_missed_while_navidrome_is_still_scanning_never_counts_toward_copies() {
    let world = World::new(None);
    let members = world.members();
    let rows = json!([song_row(
        "alex-32",
        3,
        &format!("{members}/alex"),
        "Artist/Album/32.flac",
        1_000
    )]);
    let shows_files = navidrome_with_songs(rows).await;
    let shows_nothing = navidrome_knowing(&world, &[]).await;
    world.point_at(&shows_nothing.uri());
    // Navidrome is still scanning when Octo gives up waiting for the link.
    world
        .library
        .scanning
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let setup = setup(world);
    let link = format!("{members}/alex/Artist/Album/32.flac");
    let watcher = {
        let (settings, link) = (setup.world.settings.clone(), link.clone());
        let url = shows_files.uri();
        tokio::spawn(async move {
            loop {
                let is_file = std::fs::symlink_metadata(&link).is_ok_and(|m| m.file_type().is_file());
                if is_file {
                    let mut now = settings.current().as_ref().clone();
                    now.subsonic.url = Some(url);
                    settings.set(now);
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
    };
    let made = setup
        .service
        .create("alex", "ext-test-song-32", RequestQuality::Best, None)
        .await
        .expect("made");
    assert!(eventually(|| state_of(&setup, &made.id) == RequestState::Done).await);
    watcher.await.expect("joins");
    assert_eq!(
        setup.world.pool.store().link_state().unshown,
        0,
        "a scan still running proves nothing about links"
    );
    assert_eq!(setup.world.pool.mode(), LinkMode::Symlink);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn asks_for_different_songs_at_once_never_pass_the_weekly_limit() {
    let world = World::new(None);
    let mut limited = member("alex", Preset::Member, 3);
    limited.edits.insert("WeeklyRequestLimit".into(), json!(3));
    limited.edits.insert("AutoApprove".into(), json!(true));
    world.family.upsert_member(limited);
    let setup = setup(world);
    *setup.catalog.delay.lock() = Duration::from_millis(50);
    let asks: Vec<_> = (0..8)
        .map(|n| {
            let service = setup.service.clone();
            tokio::spawn(async move {
                service
                    .create("alex", &format!("ext-test-song-7{n}"), RequestQuality::Best, None)
                    .await
            })
        })
        .collect();
    let mut made = 0;
    for ask in asks {
        match ask.await.expect("joins") {
            Ok(_) => made += 1,
            Err(e) => assert!(
                e.to_string().contains("all 3 of your requests"),
                "{}",
                e.to_string()
            ),
        }
    }
    assert_eq!(made, 3, "three slots a week");
    assert_eq!(setup.service.quota_used("alex"), 3);
}

#[tokio::test]
async fn a_member_who_leaves_while_their_download_is_on_its_way_leaves_nothing_behind() {
    let world = World::new(None);
    let navidrome = navidrome_knowing(&world, &[]).await;
    world.point_at(&navidrome.uri());
    let setup = setup(world);
    *setup.fetcher.delay.lock() = Duration::from_millis(300);
    let made = setup
        .service
        .create("alex", "ext-test-song-60", RequestQuality::Best, None)
        .await
        .expect("made");
    assert_eq!(made.state, RequestState::Approved);
    tokio::time::sleep(Duration::from_millis(50)).await;
    // Alex leaves the family as removing a member does it: gone, then their requests closed.
    setup.world.family.remove_member("alex");
    assert_eq!(setup.service.close_member("alex").await, 1);
    assert_eq!(state_of(&setup, &made.id), RequestState::Cancelled);
    let pooled = format!("{}/Artist/Album/60.flac", setup.world.pool.pool_root_path());
    let trash = format!("{}/.octo-trash", setup.world.members());
    let trashed = || walk(&trash).iter().any(|path| path.ends_with("/60.flac"));
    assert!(
        eventually(trashed).await,
        "the download that landed went to the trash"
    );
    assert!(!std::path::Path::new(&pooled).exists());
    let store = setup.world.pool.store().clone();
    assert!(
        eventually(|| store.list().is_empty()).await,
        "nothing in the pool for nobody"
    );
    assert_eq!(state_of(&setup, &made.id), RequestState::Cancelled);
    assert_eq!(
        setup.service.resume_approved(),
        0,
        "a restart starts nothing again"
    );
}

/// Every file under `root`.
fn walk(root: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut stack = vec![std::path::PathBuf::from(root)];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                found.push(path.to_string_lossy().into_owned());
            }
        }
    }
    found
}

#[tokio::test]
async fn approved_requests_resume_after_a_restart() {
    let world = World::new(None);
    let navidrome = navidrome_knowing(&world, &[("alex-31", 3, "Artist/Album/31.flac")]).await;
    world.point_at(&navidrome.uri());
    let setup = setup(world);
    // Approved before the restart; nothing runs it now.
    let mut left = setup.service.new_request(
        &setup.world.family.member("alex").expect("alex"),
        RequestKind::Song,
        "ext-test-song-31",
        RequestQuality::Best,
        RequestFacts::default(),
    );
    left.state = RequestState::Approved;
    let left = setup.service.store().create(left, chrono::Utc::now());
    assert_eq!(setup.service.resume_approved(), 1);
    assert!(eventually(|| state_of(&setup, &left.id) == RequestState::Done).await);
    assert_eq!(setup.service.resume_approved(), 0, "once per start");
    // Asking for the same song again is a new ask now, not stuck behind the old one.
    assert_eq!(setup.fetcher.asked.lock().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_approvers_at_once_start_a_request_once() {
    let world = World::new(None);
    let navidrome = navidrome_knowing(&world, &[]).await;
    world.point_at(&navidrome.uri());
    let mut co = member("cy", Preset::CoAdmin, 7);
    co.edits.insert("ApproveRequests".into(), json!(true));
    world.family.upsert_member(co);
    let mut unlimited = member("sam", Preset::Listener, 4);
    unlimited.edits.insert("WeeklyRequestLimit".into(), json!(0));
    world.family.upsert_member(unlimited);
    let mut setup = setup(world);
    for n in 0..20 {
        let made = setup
            .service
            .create("sam", &format!("ext-test-song-4{n}0"), RequestQuality::Best, None)
            .await
            .expect("made");
        assert_eq!(made.state, RequestState::Pending);
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let approvers: Vec<_> = ["winters", "cy"]
            .into_iter()
            .map(|by| {
                let (service, barrier, id) = (setup.service.clone(), barrier.clone(), made.id.clone());
                tokio::task::spawn_blocking(move || {
                    barrier.wait();
                    service.approve(&id, by, None)
                })
            })
            .collect();
        let mut approved = 0;
        for approver in approvers {
            match approver.await.expect("joins") {
                Ok(_) => approved += 1,
                Err(e) => assert_eq!(e.to_string(), "This request was already decided."),
            }
        }
        assert_eq!(approved, 1, "exactly one approver decides");
    }
    let mut decided = 0;
    while let Ok(event) = setup.events.try_recv() {
        if matches!(event, FamilyEvent::RequestDecided(_)) {
            decided += 1;
        }
    }
    assert_eq!(decided, 20, "each approval is told once");
}

#[tokio::test]
async fn the_same_ask_twice_at_once_makes_one_request() {
    let mut setup = setup(World::new(None));
    *setup.catalog.delay.lock() = Duration::from_millis(50);
    let (first, second) = tokio::join!(
        setup
            .service
            .create("sam", "ext-test-song-32", RequestQuality::Best, None),
        setup
            .service
            .create("sam", "ext-test-song-32", RequestQuality::Best, None),
    );
    let (first, second) = (first.expect("made"), second.expect("made"));
    assert_eq!(first.id, second.id);
    assert_eq!(setup.service.requests_of("sam").len(), 1);
    let mut created = 0;
    while let Ok(event) = setup.events.try_recv() {
        if matches!(event, FamilyEvent::RequestCreated(_)) {
            created += 1;
        }
    }
    assert_eq!(created, 1, "the approvers hear of it once");
}

#[tokio::test]
async fn a_failed_flac_asked_again_as_mp3_takes_its_slot_and_its_approval() {
    let world = World::new(None);
    let navidrome = navidrome_knowing(&world, &[("sam-33", 4, "Artist/Album/33.mp3")]).await;
    world.point_at(&navidrome.uri());
    let setup = setup(world);
    *setup.fetcher.no_flac.lock() = true;
    let made = setup
        .service
        .create("sam", "ext-test-song-33", RequestQuality::Flac, None)
        .await
        .expect("made");
    assert_eq!(made.state, RequestState::Pending, "a listener's request waits");
    setup
        .service
        .approve(&made.id, "winters", None)
        .expect("approved");
    assert!(eventually(|| state_of(&setup, &made.id) == RequestState::Failed).await);

    let again = setup
        .service
        .retry_as_mp3(&made.id, "sam")
        .await
        .expect("asked again");
    assert_eq!(
        again.state,
        RequestState::Approved,
        "no second wait for an approver"
    );
    assert_eq!(setup.service.quota_used("sam"), 1, "one slot, as the FLAC held");
    assert!(eventually(|| state_of(&setup, &again.id) == RequestState::Done).await);
}

#[tokio::test]
async fn a_failed_flac_asked_again_waits_when_its_slot_was_taken() {
    let world = World::new(None);
    let mut small = member("sam", Preset::Listener, 4);
    small.edits.insert("WeeklyRequestLimit".into(), json!(1));
    world.family.upsert_member(small);
    let setup = setup(world);
    *setup.fetcher.no_flac.lock() = true;
    let made = setup
        .service
        .create("sam", "ext-test-song-34", RequestQuality::Flac, None)
        .await
        .expect("made");
    setup
        .service
        .approve(&made.id, "winters", None)
        .expect("approved");
    assert!(eventually(|| state_of(&setup, &made.id) == RequestState::Failed).await);
    // The freed slot went to another ask meanwhile.
    setup
        .service
        .create("sam", "ext-test-song-35", RequestQuality::Best, None)
        .await
        .expect("made");
    let refused = setup
        .service
        .retry_as_mp3(&made.id, "sam")
        .await
        .expect_err("no slot left");
    assert_eq!(
        refused.to_string(),
        "You have used all 1 of your requests this week."
    );
}

#[tokio::test]
async fn a_member_never_reads_a_path_inside_the_server() {
    let setup = setup(World::new(None));
    let pooled = setup.world.pool_file("Artist/Album/36.flac", 10);
    let song = setup.catalog.song("test", "36").await.expect("a song");
    setup
        .world
        .pool
        .placed(&pooled, &song, "test", "36", &["sam".to_string()], false)
        .await;
    // Alex's own folder cannot be made: a file is in the way.
    std::fs::write(format!("{}/alex", setup.world.members()), b"in the way").expect("a file");
    let refused = setup
        .service
        .create("alex", "ext-test-song-36", RequestQuality::Best, None)
        .await
        .expect_err("could not be linked");
    assert!(!refused.to_string().contains('/'), "{}", refused.to_string());
    assert!(!refused.to_string().contains(".pool"), "{}", refused.to_string());
}

#[tokio::test]
async fn a_song_shared_where_the_member_cannot_look_is_not_theirs_already() {
    let world = World::new(None);
    let navidrome = navidrome_with_songs(json!([song_row(
        "shared-Song 37",
        1,
        &world.music(),
        "Artist/Album/37.flac",
        1_000
    )]))
    .await;
    world.point_at(&navidrome.uri());
    world.index.refresh().await.expect("read");
    let mut sam = member("sam", Preset::Listener, 4);
    sam.shared_libraries = crate::services::family::SharedLibraries::Ids(vec![2]);
    world.family.upsert_member(sam);
    let setup = setup(world);
    setup.catalog.shared.lock().insert("Song 37".into());

    let sams = setup
        .service
        .create("sam", "ext-test-song-37", RequestQuality::Best, None)
        .await
        .expect("made");
    assert_eq!(sams.state, RequestState::Pending, "Sam cannot see that library");
    assert_eq!(sams.outcome, None);
    let alexs = setup
        .service
        .create("alex", "ext-test-song-37", RequestQuality::Best, None)
        .await
        .expect("made");
    assert_eq!(alexs.outcome, Some(RequestOutcome::AlreadyShared));
}

#[tokio::test]
async fn a_flac_request_mornyes_check_kept_says_so_instead_of_no_real_flac() {
    let world = World::new(None);
    let navidrome = navidrome_knowing(&world, &[]).await;
    world.point_at(&navidrome.uri());
    let setup = setup(world);
    *setup.fetcher.mornye_waits.lock() = true;
    let made = setup
        .service
        .create("alex", "ext-test-song-6", RequestQuality::Flac, None)
        .await
        .expect("made");
    assert!(eventually(|| state_of(&setup, &made.id) == RequestState::Failed).await);
    assert_eq!(
        setup
            .service
            .get(&made.id)
            .expect("kept")
            .failure
            .as_ref()
            .map(|failure| failure.english())
            .as_deref(),
        Some("Mornye could not pass its check for Example, so Octo did not ask it for this song.")
    );
}

#[test]
fn a_failed_download_reads_as_mornyes_check_only_when_it_was() {
    let pause = octo_core::spotiflac::check::CheckPause {
        until_utc: chrono::Utc::now(),
        labels: vec!["Example".into()],
        holding: Vec::new(),
        url: String::new(),
    };
    let wait = crate::services::spotiflac::MornyeWaiting::new(pause, true, chrono::Utc::now());
    let shown = wait.shown.clone();
    assert!(matches!(fetched_failure(&wait.into_error()), Fetched::MornyeCheck(words) if words == shown));
    assert!(matches!(
        fetched_failure(&anyhow::anyhow!("No Soulseek FLAC found")),
        Fetched::Failed(words) if words == "No Soulseek FLAC found"
    ));
}

#[tokio::test]
async fn flac_request_that_finds_no_real_flac_fails_and_can_be_asked_again_as_mp3() {
    let world = World::new(None);
    let navidrome = navidrome_knowing(&world, &[("alex-5", 3, "Artist/Album/5.mp3")]).await;
    world.point_at(&navidrome.uri());
    let setup = setup(world);
    *setup.fetcher.no_flac.lock() = true;
    let made = setup
        .service
        .create("alex", "ext-test-song-5", RequestQuality::Flac, None)
        .await
        .expect("made");
    assert!(eventually(|| state_of(&setup, &made.id) == RequestState::Failed).await);
    assert_eq!(
        setup
            .service
            .get(&made.id)
            .expect("kept")
            .failure
            .as_ref()
            .map(|failure| failure.english())
            .as_deref(),
        Some("No real FLAC copy found")
    );
    assert_eq!(setup.service.quota_used("alex"), 0, "a failure frees its slot");

    let again = setup
        .service
        .retry_as_mp3(&made.id, "alex")
        .await
        .expect("asked again");
    assert_eq!(again.quality, RequestQuality::Mp3);
    assert!(eventually(|| state_of(&setup, &again.id) == RequestState::Done).await);
    assert!(setup.service.retry_as_mp3(&again.id, "alex").await.is_err());
}

#[tokio::test]
async fn a_flac_ask_for_a_lossy_shared_song_asks_for_a_better_copy() {
    let setup = setup(World::new(None));
    setup.catalog.lossy_shared.lock().insert("Song 6".into());
    let made = setup
        .service
        .create("sam", "ext-test-song-6", RequestQuality::Flac, None)
        .await
        .expect("made");
    assert_eq!(made.kind, RequestKind::Upgrade);
    assert_eq!(made.target, "shared-Song 6");
    assert_eq!(made.state, RequestState::Pending);
    setup
        .service
        .approve(&made.id, "winters", None)
        .expect("approved");
    assert!(eventually(|| state_of(&setup, &made.id) == RequestState::Done).await);
    assert_eq!(
        setup.fetcher.upgrades.lock().as_slice(),
        [("winters".to_string(), "shared-Song 6".to_string())],
        "the better copy is asked for as the owner"
    );
}

#[tokio::test]
async fn listener_requests_wait_and_decline_frees_quota() {
    let mut setup = setup(World::new(None));
    let made = setup
        .service
        .create("sam", "ext-test-song-8", RequestQuality::Best, None)
        .await
        .expect("made");
    assert_eq!(made.state, RequestState::Pending);
    assert!(matches!(
        setup.events.try_recv(),
        Ok(FamilyEvent::RequestCreated(_))
    ));
    assert_eq!(setup.service.quota_used("sam"), 1);
    // Asking again answers the same request.
    let again = setup
        .service
        .create("sam", "ext-test-song-8", RequestQuality::Best, None)
        .await
        .expect("made");
    assert_eq!(again.id, made.id);

    assert!(
        setup.service.approve(&made.id, "sam", None).is_err(),
        "not an approver"
    );
    let declined = setup
        .service
        .decline(&made.id, "winters", Some("Not this one"))
        .expect("declined");
    assert_eq!(declined.state, RequestState::Declined);
    assert_eq!(declined.note, "Not this one");
    assert!(matches!(
        setup.events.try_recv(),
        Ok(FamilyEvent::RequestDecided(_))
    ));
    assert_eq!(setup.service.quota_used("sam"), 0);
    assert!(setup.fetcher.asked.lock().is_empty());

    let other = setup
        .service
        .create("sam", "ext-test-song-9", RequestQuality::Best, None)
        .await
        .expect("made");
    assert!(setup.service.cancel(&other.id, "alex").is_err(), "only their own");
    assert_eq!(
        setup.service.cancel(&other.id, "sam").expect("canceled").state,
        RequestState::Cancelled
    );
}

#[tokio::test]
async fn approver_can_override_limit() {
    let world = World::new(None);
    let navidrome = navidrome_knowing(&world, &[("alex-10", 3, "Artist/Album/10.flac")]).await;
    world.point_at(&navidrome.uri());
    let mut small = member("alex", Preset::Member, 3);
    small.edits.insert("StorageLimitGb".into(), json!(1));
    world.family.upsert_member(small);
    world.index.note_placed(
        3,
        &format!("{}/alex/Big/Album/x.flac", world.members()),
        2_000_000_000,
    );
    let setup = setup(world);

    let made = setup
        .service
        .create("alex", "ext-test-song-10", RequestQuality::Best, None)
        .await
        .expect("made");
    assert_eq!(made.state, RequestState::Pending, "a full library waits");
    assert_eq!(made.note, "Your library is full (2.0 of 1 GB)");
    let approved = setup
        .service
        .approve(&made.id, "winters", None)
        .expect("approved");
    assert_eq!(approved.decided_by.as_deref(), Some("winters"));
    assert!(eventually(|| state_of(&setup, &made.id) == RequestState::Done).await);
}

#[tokio::test]
async fn album_request_is_one_request() {
    let world = World::new(None);
    let navidrome = navidrome_knowing(
        &world,
        &[
            ("alex-a1", 3, "Artist/Album/a1.flac"),
            ("alex-a2", 3, "Artist/Album/a2.flac"),
        ],
    )
    .await;
    world.point_at(&navidrome.uri());
    let setup = setup(world);
    let made = setup
        .service
        .create("alex", "ext-test-album-1", RequestQuality::Best, None)
        .await
        .expect("made");
    assert_eq!(made.kind, RequestKind::Album);
    assert_eq!(setup.service.requests_of("alex").len(), 1);
    assert!(eventually(|| state_of(&setup, &made.id) == RequestState::Done).await);
    assert_eq!(setup.fetcher.asked.lock().len(), 2, "both songs");
}

#[tokio::test]
async fn joining_a_download_in_flight_adds_from_family() {
    let world = World::new(None);
    let navidrome = navidrome_knowing(&world, &[("alex-11", 3, "Artist/Album/11.flac")]).await;
    world.point_at(&navidrome.uri());
    let setup = setup(world);
    setup.fetcher.in_flight.lock().insert("test:11".into());
    let made = setup
        .service
        .create("alex", "ext-test-song-11", RequestQuality::Best, None)
        .await
        .expect("made");
    assert_eq!(made.state, RequestState::Approved);
    assert!(eventually(|| state_of(&setup, &made.id) == RequestState::Done).await);
    assert_eq!(
        setup.service.get(&made.id).expect("kept").outcome,
        Some(RequestOutcome::AddedFromFamily)
    );
    assert_eq!(setup.service.quota_used("alex"), 0);
}

#[tokio::test]
async fn import_lists_are_one_request_handed_to_the_trickle() {
    let setup = setup(World::new(None));
    let facts = RequestFacts {
        title: "Road trip".into(),
        ..Default::default()
    };
    let made = setup
        .service
        .create_import("sam", "list-1", facts.clone())
        .expect("made");
    assert_eq!(
        (made.kind, made.state),
        (RequestKind::Import, RequestState::Pending)
    );
    assert_eq!(made.title, "Road trip");
    assert_eq!(
        setup
            .service
            .create_import("sam", "list-1", facts)
            .expect("same")
            .id,
        made.id
    );
    setup
        .service
        .approve(&made.id, "winters", None)
        .expect("approved");
    assert!(eventually(|| state_of(&setup, &made.id) == RequestState::Done).await);
    assert_eq!(
        setup.fetcher.imports.lock().as_slice(),
        [("sam".to_string(), "list-1".to_string())]
    );
}

#[tokio::test]
async fn refusals_say_why() {
    let setup = setup(World::new(None));
    let kid_flac = setup
        .service
        .create("kim", "ext-test-song-12", RequestQuality::Flac, None)
        .await
        .expect_err("refused");
    assert_eq!(kid_flac.code, 50);
    assert_eq!(
        kid_flac.to_string(),
        "This account can ask for YouTube copies at most."
    );

    let mut save_only = member("pat", Preset::Listener, 6);
    save_only.edits.insert("AddToLibrary".into(), json!("SaveOnly"));
    setup.world.family.upsert_member(save_only);
    let pat = setup
        .service
        .create("pat", "ext-test-song-12", RequestQuality::Best, None)
        .await
        .expect_err("refused");
    assert_eq!(pat.to_string(), NO_REQUESTS_MESSAGE);

    let owner = setup
        .service
        .create("winters", "ext-test-song-12", RequestQuality::Best, None)
        .await
        .expect_err("refused");
    assert_eq!(owner.code, 50);
    let unknown = setup
        .service
        .create("sam", "not-a-song", RequestQuality::Best, None)
        .await
        .expect_err("refused");
    assert_eq!(unknown.code, 70);

    for n in 0..10 {
        setup
            .service
            .create("sam", &format!("ext-test-song-1{n}0"), RequestQuality::Best, None)
            .await
            .expect("made");
    }
    let past_limit = setup
        .service
        .create("sam", "ext-test-song-999", RequestQuality::Best, None)
        .await
        .expect_err("refused");
    assert_eq!(
        past_limit.to_string(),
        "You have used all 10 of your requests this week."
    );
}

#[tokio::test]
async fn family_off_takes_no_requests() {
    let setup = setup(World::with_family(None, false));
    let refused = setup
        .service
        .create("sam", "ext-test-song-1", RequestQuality::Best, None)
        .await
        .expect_err("refused");
    assert_eq!(refused.code, 50);
}

/// A Navidrome whose index knows shared song `n` in the shared library (1) and each listed
/// member's own copy of it (name and library).
async fn navidrome_with_shared(world: &World, n: &str, owners: &[(&str, i64)]) -> MockServer {
    let relative = format!("Artist/Album/{n}.flac");
    let mut rows = vec![song_row(
        &format!("shared-{n}"),
        1,
        &world.music(),
        &relative,
        1_000,
    )];
    for (user, library) in owners {
        rows.push(song_row(
            &format!("{user}-{n}"),
            *library,
            &format!("{}/{user}", world.members()),
            &relative,
            1_000,
        ));
    }
    navidrome_with_songs(json!(rows)).await
}

/// Makes `name` a member who sees shared library 2 only, not the shared library (1).
fn sees_library_two_only(world: &World, name: &str, preset: Preset, library: i64) {
    let mut only_two = member(name, preset, library);
    only_two.shared_libraries = crate::services::family::SharedLibraries::Ids(vec![2]);
    world.family.upsert_member(only_two);
}

/// Where a link or file ends up once every link is followed.
fn resolved(path: &str) -> std::path::PathBuf {
    std::fs::canonicalize(path).expect("resolves")
}

#[tokio::test]
async fn a_member_who_cannot_see_the_shared_library_gets_a_pool_copy_when_the_owners_download_lands() {
    let world = World::new(None);
    let shared_only = navidrome_with_shared(&world, "40", &[]).await;
    world.point_at(&shared_only.uri());
    world.index.refresh().await.expect("read");
    sees_library_two_only(&world, "alex", Preset::Member, 3);
    let setup = setup(world);
    *setup.fetcher.lands_shared.lock() = Some(setup.world.music());
    setup.fetcher.in_flight.lock().insert("test:40".into());

    let made = setup
        .service
        .create("alex", "ext-test-song-40", RequestQuality::Best, None)
        .await
        .expect("made");
    assert_eq!(made.state, RequestState::Approved, "joins the download in flight");
    let link = format!("{}/alex/Artist/Album/40.flac", setup.world.members());
    let pooled = format!("{}/Artist/Album/40.flac", setup.world.pool.pool_root_path());
    let shared = format!("{}/Artist/Album/40.flac", setup.world.music());
    // The link is made before the pool records it as Alex's, so the wait is for the record.
    assert!(
        eventually(|| {
            std::fs::symlink_metadata(&link).is_ok()
                && setup
                    .world
                    .pool
                    .store()
                    .get(&pooled)
                    .is_some_and(|file| file.refs.iter().any(|name| name == "alex"))
        })
        .await,
        "Alex gets the song in their own library, recorded as theirs"
    );
    assert!(std::path::Path::new(&pooled).is_file(), "the pool holds a copy");
    assert!(std::path::Path::new(&shared).is_file(), "the shared file stays");
    assert_eq!(resolved(&link), resolved(&pooled));
    let file = setup.world.pool.store().get(&pooled).expect("recorded");
    assert_eq!(file.refs, vec!["alex".to_string()]);
    assert!(file.outside_ids.contains(&key_of("test", "40")));
    assert_eq!(file.title, "Song 40");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        state_of(&setup, &made.id),
        RequestState::Approved,
        "not done before it shows in Alex's own library"
    );

    let shown = navidrome_with_shared(&setup.world, "40", &[("alex", 3)]).await;
    setup.world.point_at(&shown.uri());
    assert!(
        eventually(|| state_of(&setup, &made.id) == RequestState::Done).await,
        "{:?}",
        setup.service.get(&made.id)
    );
    let done = setup.service.get(&made.id).expect("kept");
    assert_eq!(done.outcome, Some(RequestOutcome::AddedFromFamily));
    assert_eq!(done.library_song_id.as_deref(), Some("alex-40"));
}

#[tokio::test]
async fn a_member_who_sees_the_shared_library_is_done_without_a_copy() {
    let world = World::new(None);
    let navidrome = navidrome_with_shared(&world, "41", &[]).await;
    world.point_at(&navidrome.uri());
    world.index.refresh().await.expect("read");
    let setup = setup(world);
    *setup.fetcher.lands_shared.lock() = Some(setup.world.music());
    setup.fetcher.in_flight.lock().insert("test:41".into());

    let made = setup
        .service
        .create("alex", "ext-test-song-41", RequestQuality::Best, None)
        .await
        .expect("made");
    assert!(
        eventually(|| state_of(&setup, &made.id) == RequestState::Done).await,
        "{:?}",
        setup.service.get(&made.id)
    );
    let done = setup.service.get(&made.id).expect("kept");
    assert_eq!(done.outcome, Some(RequestOutcome::AlreadyShared));
    assert_eq!(done.library_song_id.as_deref(), Some("shared-41"));
    let link = format!("{}/alex/Artist/Album/41.flac", setup.world.members());
    assert!(std::fs::symlink_metadata(&link).is_err(), "no link of their own");
    assert!(setup.world.pool.store().list().is_empty(), "nothing in the pool");
    let pooled = format!("{}/Artist/Album/41.flac", setup.world.pool.pool_root_path());
    assert!(!std::path::Path::new(&pooled).exists());
}

#[tokio::test]
async fn two_such_members_share_one_pool_copy() {
    let world = World::new(None);
    let navidrome = navidrome_with_shared(&world, "42", &[("alex", 3), ("sam", 4)]).await;
    world.point_at(&navidrome.uri());
    world.index.refresh().await.expect("read");
    sees_library_two_only(&world, "alex", Preset::Member, 3);
    sees_library_two_only(&world, "sam", Preset::Listener, 4);
    let setup = setup(world);
    *setup.fetcher.lands_shared.lock() = Some(setup.world.music());
    write_file(&format!("{}/Artist/Album/42.flac", setup.world.music()), 1_000);
    setup.fetcher.in_flight.lock().insert("test:42".into());

    let alexs = setup
        .service
        .create("alex", "ext-test-song-42", RequestQuality::Best, None)
        .await
        .expect("made");
    let sams = setup
        .service
        .create("sam", "ext-test-song-42", RequestQuality::Best, None)
        .await
        .expect("made");
    for made in [&alexs, &sams] {
        assert!(
            eventually(|| state_of(&setup, &made.id) == RequestState::Done).await,
            "{:?}",
            setup.service.get(&made.id)
        );
        let done = setup.service.get(&made.id).expect("kept");
        assert_eq!(done.outcome, Some(RequestOutcome::AddedFromFamily));
    }
    assert_eq!(
        setup
            .service
            .get(&alexs.id)
            .expect("kept")
            .library_song_id
            .as_deref(),
        Some("alex-42")
    );
    assert_eq!(
        setup
            .service
            .get(&sams.id)
            .expect("kept")
            .library_song_id
            .as_deref(),
        Some("sam-42")
    );

    let files = setup.world.pool.store().list();
    assert_eq!(files.len(), 1, "one pool file: {files:?}");
    let mut refs = files[0].refs.clone();
    refs.sort();
    assert_eq!(refs, vec!["alex".to_string(), "sam".to_string()]);
    let pooled = format!("{}/Artist/Album/42.flac", setup.world.pool.pool_root_path());
    assert_eq!(files[0].path, pooled);
    let members = setup.world.members();
    assert_eq!(
        resolved(&format!("{members}/alex/Artist/Album/42.flac")),
        resolved(&pooled)
    );
    assert_eq!(
        resolved(&format!("{members}/sam/Artist/Album/42.flac")),
        resolved(&pooled)
    );
}

// ---- Racing decisions, the weekly limit and members who leave, on many threads ---------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn approve_decline_and_cancel_at_once_settle_on_one_decision() {
    let world = World::new(None);
    let navidrome = navidrome_knowing(&world, &[]).await;
    world.point_at(&navidrome.uri());
    let mut co = member("cy", Preset::CoAdmin, 7);
    co.edits.insert("ApproveRequests".into(), json!(true));
    world.family.upsert_member(co);
    let mut unlimited = member("sam", Preset::Listener, 4);
    unlimited.edits.insert("WeeklyRequestLimit".into(), json!(0));
    world.family.upsert_member(unlimited);
    let mut setup = setup(world);
    let (mut approved, mut declined) = (0, 0);
    for n in 0..30 {
        let made = setup
            .service
            .create("sam", &format!("ext-test-song-5{n}0"), RequestQuality::Best, None)
            .await
            .expect("made");
        assert_eq!(made.state, RequestState::Pending);
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let racers: Vec<_> = (0..3)
            .map(|racer| {
                let (service, barrier, id) = (setup.service.clone(), barrier.clone(), made.id.clone());
                tokio::task::spawn_blocking(move || {
                    barrier.wait();
                    let won = match racer {
                        0 => service.approve(&id, "winters", None).is_ok(),
                        1 => service.decline(&id, "cy", Some("No")).is_ok(),
                        _ => service.cancel(&id, "sam").is_ok(),
                    };
                    won.then_some(racer)
                })
            })
            .collect();
        let mut winners = Vec::new();
        for racer in racers {
            winners.extend(racer.await.expect("joins"));
        }
        assert_eq!(winners.len(), 1, "round {n}: exactly one decision: {winners:?}");
        let state = state_of(&setup, &made.id);
        match winners[0] {
            0 => {
                approved += 1;
                assert!(
                    matches!(
                        state,
                        RequestState::Approved | RequestState::Done | RequestState::Failed
                    ),
                    "round {n}: {state:?}"
                );
            }
            1 => {
                declined += 1;
                assert_eq!(state, RequestState::Declined, "round {n}");
            }
            _ => assert_eq!(state, RequestState::Cancelled, "round {n}"),
        }
    }
    let fetched = setup.fetcher.clone();
    assert!(
        eventually(|| fetched.asked.lock().len() == approved).await,
        "each approved request is fetched once: {} fetches for {approved}",
        fetched.asked.lock().len()
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(setup.fetcher.asked.lock().len(), approved, "and only those");
    let mut decided = 0;
    while let Ok(event) = setup.events.try_recv() {
        if matches!(event, FamilyEvent::RequestDecided(_)) {
            decided += 1;
        }
    }
    assert_eq!(decided, approved + declined, "each decision is told once");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn asks_from_two_members_at_once_never_pass_either_weekly_limit() {
    for round in 0..5 {
        let world = World::new(None);
        let mut alex = member("alex", Preset::Member, 3);
        alex.edits.insert("WeeklyRequestLimit".into(), json!(3));
        alex.edits.insert("AutoApprove".into(), json!(true));
        world.family.upsert_member(alex);
        let mut sam = member("sam", Preset::Listener, 4);
        sam.edits.insert("WeeklyRequestLimit".into(), json!(2));
        world.family.upsert_member(sam);
        let setup = setup(world);
        *setup.catalog.delay.lock() = Duration::from_millis(5);
        let asks: Vec<_> = (0..24)
            .map(|n| {
                let service = setup.service.clone();
                let user = if n % 2 == 0 { "alex" } else { "sam" };
                // Every third ask repeats an earlier one, which answers the same request.
                let song = if n % 3 == 0 { n / 3 } else { n };
                tokio::spawn(async move {
                    let made = service
                        .create(
                            user,
                            &format!("ext-test-song-8{song}"),
                            RequestQuality::Best,
                            None,
                        )
                        .await;
                    (user, made)
                })
            })
            .collect();
        let mut made: HashSet<(String, String)> = HashSet::new();
        for ask in asks {
            let (user, outcome) = ask.await.expect("joins");
            match outcome {
                // A repeat that arrives after the first ask's song is in the member's library
                // is answered from that copy, which uses no slot; count only what does.
                Ok(request) if request.counts_toward_quota(chrono::Utc::now()) => {
                    made.insert((user.to_string(), request.id));
                }
                Ok(_) => {}
                Err(e) => assert!(e.to_string().contains("of your requests"), "round {round}: {e}"),
            }
        }
        let of = |user: &str| made.iter().filter(|(who, _)| who == user).count();
        assert_eq!(of("alex"), 3, "round {round}: three slots a week");
        assert_eq!(of("sam"), 2, "round {round}: two slots a week");
        assert_eq!(setup.service.quota_used("alex"), 3, "round {round}");
        assert_eq!(setup.service.quota_used("sam"), 2, "round {round}");
    }
}

/// What is left of `user` in the family pool: records naming them, songs in their folder, and
/// pool files nobody has.
fn left_of(world: &World, user: &str) -> Vec<String> {
    let audio = |path: &String| path.ends_with(".flac") || path.ends_with(".mp3");
    let mut found: Vec<String> = world
        .pool
        .store()
        .list()
        .into_iter()
        .filter(|file| file.refs.is_empty() || file.refs.iter().any(|r| r.eq_ignore_ascii_case(user)))
        .map(|file| format!("{} is recorded for {:?}", file.path, file.refs))
        .collect();
    found.extend(
        walk(&format!("{}/{user}", world.members()))
            .into_iter()
            .filter(audio)
            .map(|path| format!("{path} is in their folder")),
    );
    found.extend(
        walk(&world.pool.pool_root_path())
            .into_iter()
            .filter(audio)
            .map(|path| format!("{path} is in the pool")),
    );
    found
}

/// Removes `user` from the family the way removing a member does it: their files are let go
/// of, Navidrome is asked to delete their library and account (`navidrome` long), they are
/// taken out of the family, and their requests are closed.
async fn remove_as_the_family_page_does(setup: &Setup, user: &str, navidrome: Duration) {
    setup
        .world
        .pool
        .release_member(user, crate::services::family::pool::FilesChoice::Delete)
        .await
        .expect("released");
    tokio::time::sleep(navidrome).await;
    setup.world.family.remove_member(user);
    setup.service.close_member(user).await;
}

/// Waits until no request is being fetched: each one holds the service from its start until it has
/// let go of what it landed, so after this nothing more can land.
async fn every_request_ended(setup: &Setup) -> bool {
    eventually(|| Arc::strong_count(&setup.service) == 1).await
}

#[tokio::test]
async fn a_download_that_lands_while_its_member_is_being_removed_is_let_go_of() {
    let world = World::waiting(Duration::from_secs(600));
    let navidrome = navidrome_knowing(&world, &[]).await;
    world.point_at(&navidrome.uri());
    let setup = setup(world);
    *setup.fetcher.delay.lock() = Duration::from_millis(150);
    let made = setup
        .service
        .create("alex", "ext-test-song-61", RequestQuality::Best, None)
        .await
        .expect("made");
    assert_eq!(made.state, RequestState::Approved);
    // The download lands while Navidrome is asked to delete their library and account.
    remove_as_the_family_page_does(&setup, "alex", Duration::from_millis(400)).await;
    assert!(every_request_ended(&setup).await, "the request still runs");
    let world = &setup.world;
    assert!(left_of(world, "alex").is_empty(), "{:#?}", left_of(world, "alex"));
    assert_eq!(state_of(&setup, &made.id), RequestState::Cancelled);
}

/// Navidrome never showed the link, so Octo put a real copy in its place before the member left:
/// the copy goes to the trash with everything else of theirs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_removed_members_copy_of_a_link_never_shown_goes_to_the_trash() {
    let world = World::waiting(Duration::from_millis(1));
    let navidrome = navidrome_knowing(&world, &[]).await;
    world.point_at(&navidrome.uri());
    let setup = setup(world);
    setup
        .service
        .create("alex", "ext-test-song-62", RequestQuality::Best, None)
        .await
        .expect("made");
    assert!(every_request_ended(&setup).await, "the request still runs");
    let world = &setup.world;
    let is_copy = |path: &String| std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file());
    let copies: Vec<String> = walk(&format!("{}/alex", world.members()))
        .into_iter()
        .filter(is_copy)
        .collect();
    assert_eq!(
        copies.len(),
        1,
        "a real copy stands where the link was: {copies:?}"
    );

    remove_as_the_family_page_does(&setup, "alex", Duration::ZERO).await;
    assert!(left_of(world, "alex").is_empty(), "{:#?}", left_of(world, "alex"));
    let name = copies[0].rsplit('/').next().expect("a name");
    assert!(
        walk(&format!("{}/.octo-trash", world.members()))
            .iter()
            .any(|path| path.contains("/alex/") && path.ends_with(name)),
        "the copy can be put back"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_removed_members_late_downloads_are_let_go_of_whenever_they_land() {
    late_downloads_are_let_go_of(Duration::from_secs(600)).await;
}

/// The same with every link given up on at once, so copies take the links' places while the member
/// is being removed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_removed_members_late_downloads_are_let_go_of_while_copies_take_their_links_places() {
    late_downloads_are_let_go_of(Duration::from_millis(1)).await;
}

/// Asks for three songs, removes their member at sixteen different moments of the downloads, and
/// checks that nothing of theirs is left. `max_wait` is how long a link may stay unshown.
async fn late_downloads_are_let_go_of(max_wait: Duration) {
    for round in 0..16u64 {
        let world = World::waiting(max_wait);
        let navidrome = navidrome_knowing(&world, &[]).await;
        world.point_at(&navidrome.uri());
        let setup = setup(world);
        *setup.fetcher.delay.lock() = Duration::from_millis(round * 7 % 60);
        let mut asked = Vec::new();
        for n in 0..3 {
            let made = setup
                .service
                .create(
                    "alex",
                    &format!("ext-test-song-9{round}{n}"),
                    RequestQuality::Best,
                    None,
                )
                .await
                .expect("made");
            asked.push(made.id);
        }
        tokio::time::sleep(Duration::from_millis(round * 13 % 50)).await;
        remove_as_the_family_page_does(&setup, "alex", Duration::from_millis(round * 11 % 80)).await;
        assert!(
            every_request_ended(&setup).await,
            "round {round}: a request still runs"
        );
        let world = &setup.world;
        assert!(
            left_of(world, "alex").is_empty(),
            "round {round}: {:#?}",
            left_of(world, "alex")
        );
        for id in &asked {
            let state = state_of(&setup, id);
            assert!(
                matches!(
                    state,
                    RequestState::Cancelled | RequestState::Done | RequestState::Failed
                ),
                "round {round}: {state:?}"
            );
        }
    }
}

/// Makes `name` a member whose music goes to the shared library.
fn music_to_shared(world: &World, name: &str, preset: Preset, library: i64) {
    let mut shared = member(name, preset, library);
    shared.edits.insert("MusicGoesTo".into(), json!("Shared"));
    world.family.upsert_member(shared);
}

#[tokio::test]
async fn an_approved_song_of_a_member_whose_music_goes_to_shared_lands_in_the_shared_library() {
    let world = World::new(None);
    let navidrome = navidrome_with_shared(&world, "43", &[]).await;
    world.point_at(&navidrome.uri());
    world.index.refresh().await.expect("read");
    music_to_shared(&world, "alex", Preset::Member, 3);
    let setup = setup(world);
    // The fetcher is handed the shared library as the target; it lands the song there.
    *setup.fetcher.lands_shared.lock() = Some(setup.world.music());

    let made = setup
        .service
        .create("alex", "ext-test-song-43", RequestQuality::Best, None)
        .await
        .expect("made");
    assert_eq!(made.state, RequestState::Approved);
    assert!(
        eventually(|| state_of(&setup, &made.id) == RequestState::Done).await,
        "{:?}",
        setup.service.get(&made.id)
    );
    let done = setup.service.get(&made.id).expect("kept");
    assert_eq!(done.outcome, Some(RequestOutcome::AlreadyShared));
    assert_eq!(done.library_song_id.as_deref(), Some("shared-43"));
    let link = format!("{}/alex/Artist/Album/43.flac", setup.world.members());
    assert!(
        std::fs::symlink_metadata(&link).is_err(),
        "nothing in Alex's own library"
    );
    assert!(setup.world.pool.store().list().is_empty(), "nothing in the pool");
}

#[tokio::test]
async fn a_member_whose_music_goes_to_shared_takes_the_familys_copy_there_as_one_file() {
    let world = World::new(None);
    let navidrome = navidrome_with_shared(&world, "7", &[]).await;
    world.point_at(&navidrome.uri());
    world.index.refresh().await.expect("read");
    music_to_shared(&world, "alex", Preset::Member, 3);
    let setup = setup(world);
    // Sam already has the song, in the pool and linked into Sam's own library.
    let pooled = setup.world.pool_file("Artist/Album/7.flac", 10);
    let song = setup.catalog.song("test", "7").await.expect("a song");
    setup
        .world
        .pool
        .placed(&pooled, &song, "test", "7", &["sam".to_string()], false)
        .await;
    setup.world.pool.link(&pooled, "sam").await.expect("linked");

    let made = setup
        .service
        .create("alex", "ext-test-song-7", RequestQuality::Best, None)
        .await
        .expect("made");
    assert_eq!(
        made.state,
        RequestState::Approved,
        "the move runs, then it is done"
    );
    assert!(
        eventually(|| state_of(&setup, &made.id) == RequestState::Done).await,
        "{:?}",
        setup.service.get(&made.id)
    );
    let done = setup.service.get(&made.id).expect("kept");
    assert_eq!(done.outcome, Some(RequestOutcome::AddedFromFamily));
    assert_eq!(done.library_song_id.as_deref(), Some("shared-7"));
    assert!(setup.fetcher.asked.lock().is_empty(), "never downloaded again");
    assert_eq!(setup.service.quota_used("alex"), 0, "no download, no slot");

    // One file: the pool's moved into the shared library, Sam's link gone with it.
    let shared = format!("{}/Artist/Album/7.flac", setup.world.music());
    assert_eq!(std::fs::read(&shared).expect("moved there").len(), 10);
    assert!(!std::path::Path::new(&pooled).exists());
    assert!(setup.world.pool.store().list().is_empty());
    let sams = format!("{}/sam/Artist/Album/7.flac", setup.world.members());
    assert!(std::fs::symlink_metadata(&sams).is_err());
    let alexs = format!("{}/alex/Artist/Album/7.flac", setup.world.members());
    assert!(std::fs::symlink_metadata(&alexs).is_err());
}

#[tokio::test]
async fn song_request_waiting_for_pool_lets_go_when_member_removed() {
    use crate::services::gate::gated_fs::Target;
    use crate::services::gate::test_kit::TestGate;

    let world = World::new(None);
    let tg = TestGate::new(world.music(), world.members());
    world.pool.set_gate_parts(tg.parts());
    // Close the pool gate so linking after download lands parks holding nothing.
    tg.checker.set_wait(Target::Pool, "pool offline", false);

    let setup = setup(world);
    let made = setup
        .service
        .create("alex", "ext-test-song-42", RequestQuality::Best, None)
        .await
        .expect("made");
    assert_eq!(made.state, RequestState::Approved);
    assert!(
        eventually(|| !setup.fetcher.asked.lock().is_empty()).await,
        "download ran"
    );

    // Member leaves while the request is waiting for the pool gate to open.
    setup.world.family.remove_member("alex");
    setup.service.close_member("alex").await;

    // Reopen the pool gate: the waiting request wakes, sees withdrawal, and lets go of the file.
    tg.checker.set_pass(Target::Pool);
    let pooled = format!("{}/Artist/Album/42.flac", setup.world.pool.pool_root_path());
    assert!(
        eventually(|| !std::path::Path::new(&pooled).exists()).await,
        "withdrawn request must let go of landed pool file once pool reopens"
    );
    let link = format!("{}/alex/Artist/Album/42.flac", setup.world.members());
    assert!(std::fs::symlink_metadata(&link).is_err());
    assert!(setup.world.pool.store().get(&pooled).is_none());
}

#[tokio::test]
async fn request_promote_waits_holding_nothing_and_stops_when_withdrawn() {
    use crate::services::gate::gated_fs::Target;
    use crate::services::gate::test_kit::TestGate;

    let world = World::new(None);
    let tg = TestGate::new(world.music(), world.members());
    world.pool.set_gate_parts(tg.parts());
    music_to_shared(&world, "alex", Preset::Member, 3);
    let setup = setup(world);

    let pooled = setup.world.pool_file("Artist/Album/88.flac", 12);
    let song = setup.catalog.song("test", "88").await.expect("a song");
    setup
        .world
        .pool
        .placed(&pooled, &song, "test", "88", &["sam".to_string()], false)
        .await;

    // Close MusicRoot so the promote request parks holding no pool claim or naming lock.
    tg.checker.set_wait(Target::MusicRoot, "music offline", false);
    let made = setup
        .service
        .create("alex", "ext-test-song-88", RequestQuality::Best, None)
        .await
        .expect("made");
    assert_eq!(made.state, RequestState::Approved);
    assert!(
        eventually(|| tg.checker.checks_for(Target::MusicRoot) > 0).await,
        "promote checked MusicRoot and parked"
    );

    // Pool claim and naming lock must be free while waiting.
    let u = tg.mint_unlocked();
    let lref = crate::services::gate::locks::LocksRef::from_unlocked(&u);
    assert!(lref.try_pool_claim(&[&pooled]).is_some());
    assert!(lref.try_naming_lock().is_some());

    // Member leaves while parked: request stops without moving the file when MusicRoot reopens.
    setup.world.family.remove_member("alex");
    setup.service.close_member("alex").await;
    tg.checker.set_pass(Target::MusicRoot);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        std::path::Path::new(&pooled).is_file(),
        "withdrawn promote must not move the pool file"
    );
    assert_eq!(state_of(&setup, &made.id), RequestState::Cancelled);
}

#[tokio::test]
async fn upgrade_request_deadline_extends_across_music_root_outage() {
    use crate::services::gate::check::GateCancel;
    use crate::services::gate::gated_fs::Target;
    use crate::services::gate::test_kit::TestGate;

    struct DelayedUpgradeFetcher {
        ready: Mutex<Option<Result<(), String>>>,
    }

    #[async_trait]
    impl RequestFetcher for DelayedUpgradeFetcher {
        fn in_flight(&self, _: &str, _: &str) -> bool {
            false
        }
        async fn song(&self, _: &str, _: &str, _: &str, _: RequestQuality, _: Option<&Song>) -> Fetched {
            Fetched::Failed("unused".into())
        }
        async fn album(&self, _: &str, _: &str, _: &str) -> Vec<String> {
            Vec::new()
        }
        fn upgrade(&self, _: &str, _: &str, _: &RequestFacts) -> bool {
            true
        }
        fn upgrade_result(&self, _: &str) -> Option<Result<(), String>> {
            self.ready.lock().clone()
        }
        async fn import(&self, _: &str, _: &str) -> Result<(), FailureKind> {
            Err(FailureKind::ImportsOff)
        }
    }

    let world = World::new(None);
    let tg = TestGate::new(world.music(), world.members());
    world.pool.set_gate_parts(tg.parts());
    tg.checker.set_wait(Target::MusicRoot, "music offline", false);
    let mut u_seed = tg.mint_unlocked();
    let _ = tg
        .gate
        .check_now(&mut u_seed, Target::MusicRoot, &GateCancel::none())
        .await;

    let fetcher = Arc::new(DelayedUpgradeFetcher {
        ready: Mutex::new(None),
    });
    let service = RequestService::with_timing(
        RequestParts {
            settings: world.settings.clone(),
            family: world.family.clone(),
            requests: Arc::new(RequestStore::in_memory()),
            personal: Arc::new(PersonalLibrary::new(
                world.settings.clone(),
                world.family.clone(),
                world.index.clone(),
                world.pool.clone(),
            )),
            catalog: Arc::new(Catalog::default()),
            fetcher: Arc::clone(&fetcher) as Arc<dyn RequestFetcher>,
            stars: world.stars.clone(),
            events: Arc::new(FamilyEvents::new()),
            playlists: world.playlists.clone(),
        },
        RequestTiming {
            poll: Duration::from_millis(10),
            upgrade_wait: Duration::from_millis(40),
        },
    );

    let made = service
        .create(
            "alex",
            "shared-song-9",
            RequestQuality::Flac,
            Some(RequestKind::Upgrade),
        )
        .await
        .expect("upgrade request created");
    assert_eq!(made.state, RequestState::Approved);

    // Wait longer than base upgrade_wait while MusicRoot is closed: must NOT time out.
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        service.get(&made.id).expect("kept").state,
        RequestState::Approved,
        "upgrade_wait must extend across MusicRoot outage"
    );

    // Mark upgrade complete and reopen MusicRoot: request finishes as Done.
    *fetcher.ready.lock() = Some(Ok(()));
    tg.checker.set_pass(Target::MusicRoot);
    let mut u_open = tg.mint_unlocked();
    let _ = tg
        .gate
        .check_now(&mut u_open, Target::MusicRoot, &GateCancel::none())
        .await;
    assert!(
        eventually(|| service.get(&made.id).expect("kept").state == RequestState::Done).await,
        "upgrade request should complete as Done once MusicRoot reopens"
    );
}

#[tokio::test]
async fn under_stream_only_requests_are_refused_and_a_waiting_one_stays_waiting() {
    use crate::services::outside_music::{STREAM_ONLY_SAVES, set_outside_music};
    use octo_core::settings::OutsideMusic;

    let setup = setup(World::new(None));
    let waiting = setup
        .service
        .create("sam", "ext-test-song-8", RequestQuality::Best, None)
        .await
        .expect("made");
    assert_eq!(waiting.state, RequestState::Pending);
    set_outside_music(&setup.world.settings, OutsideMusic::StreamOnly);

    let refused = setup
        .service
        .create("sam", "ext-test-song-9", RequestQuality::Best, None)
        .await
        .expect_err("refused");
    assert_eq!(
        (refused.code, refused.to_string().as_str()),
        (50, STREAM_ONLY_SAVES)
    );
    let import = setup
        .service
        .create_import("sam", "list-1", RequestFacts::default())
        .expect_err("refused");
    assert_eq!(
        (import.code, import.to_string().as_str()),
        (50, STREAM_ONLY_SAVES)
    );
    let approve = setup
        .service
        .approve(&waiting.id, "winters", None)
        .expect_err("refused");
    assert_eq!(
        (approve.code, approve.to_string().as_str()),
        (50, STREAM_ONLY_SAVES)
    );
    assert_eq!(state_of(&setup, &waiting.id), RequestState::Pending);
    assert!(setup.fetcher.asked.lock().is_empty());
    assert_eq!(
        setup.service.requests_of("sam").len(),
        1,
        "only the one made before"
    );

    set_outside_music(&setup.world.settings, OutsideMusic::StreamAndSave);
    let approved = setup
        .service
        .approve(&waiting.id, "winters", None)
        .expect("approved");
    assert_eq!(approved.state, RequestState::Approved);
}
