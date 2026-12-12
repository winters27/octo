//! The worker with the family pool: a member's request is placed in the pool, everyone who
//! joined while it ran gets a link, and a request nobody in the family made goes as always.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use octo_core::fingerprint::heart_gate::{AcquisitionOrigin, ExpectedSeconds, HeardReading, HeartGate};
use octo_core::models::domain::Song;
use octo_core::models::download::DownloadInfo;
use octo_core::settings::DownloadSource;
use parking_lot::Mutex;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::services::common::acquisition_tracker::{AcquisitionEnd, AcquisitionState, WantOutcome};
use crate::services::common::{AcquisitionPlace, AcquisitionTarget, member_visibility};
use crate::services::family::SharedLibraries;
use crate::services::family::test_support::{World, member, navidrome_with_songs, song_row, write_file};
use crate::services::i_download_service::{AudioStream, DirectStreamInfo};
use crate::services::library::ReplacementHandoff;
use futures::FutureExt;
use octo_core::common::Clock;
use octo_core::family::abilities::Preset;
use wiremock::MockServer;

/// Downloads that wait for a release, then land a file in the pool (for a place with members)
/// or in the shared folder, remembering which way they were asked.
struct PlacingDownloads {
    pool_root: String,
    shared_root: String,
    places: Mutex<Vec<Option<AcquisitionPlace>>>,
    release: watch::Receiver<bool>,
    /// An album walk that takes the next pool file into the shared library for the owner after
    /// it is placed, before the download is handed back to the worker.
    walk: Mutex<Option<Arc<dyn FamilyPlacement>>>,
    /// The tracker the download tells where its file is, as the base download service does.
    tracked: Option<Tracked>,
}

/// What a download that tells the tracker needs: the tracker, the pool that links a file for the
/// members it is placed for, and whether the download waits for the tracker's watch to end first.
struct Tracked {
    tracker: Arc<AcquisitionTracker>,
    pool: Arc<dyn FamilyPlacement>,
    wait_for_watch: bool,
}

impl PlacingDownloads {
    /// Tells the tracker the file is in the library folder: the file itself in the shared library,
    /// else the first member's link (as the pool answers it).
    async fn tell_imported(&self, provider: &str, external_id: &str, shown: &str) {
        let Some(tracked) = &self.tracked else {
            return;
        };
        tracked
            .tracker
            .imported(provider, external_id, Some("Artist"), Some("Song"), Some(shown));
        if tracked.wait_for_watch {
            crate::services::common::test_fakes::until(|| {
                tracked.tracker.state_of(provider, external_id) != Some(AcquisitionState::Importing)
            })
            .await;
        }
    }
}

#[async_trait]
impl IDownloadService for PlacingDownloads {
    async fn download_song(&self, _: &str, _: &str, _: &CancellationToken) -> anyhow::Result<String> {
        anyhow::bail!("not set up")
    }

    async fn download_and_stream(
        &self,
        _: &str,
        _: &str,
        _: &CancellationToken,
    ) -> anyhow::Result<AudioStream> {
        anyhow::bail!("not set up")
    }

    fn download_remaining_album_tracks_in_background(&self, _: &str, _: &str, _: &str) {}

    async fn execute_acquisition(
        &self,
        provider: &str,
        external_id: &str,
        _: bool,
        _: bool,
        _: Option<DownloadSource>,
        _: &CancellationToken,
        _: Option<Vec<String>>,
        _: bool,
        _: Option<Arc<ReplacementHandoff>>,
    ) -> anyhow::Result<String> {
        self.places.lock().push(None);
        let mut release = self.release.clone();
        let _ = release.wait_for(|released| *released).await;
        let path = format!("{}/Artist/Album/1.flac", self.shared_root);
        write_file(&path, 10);
        self.tell_imported(provider, external_id, &path).await;
        Ok(path)
    }

    async fn execute_acquisition_to(
        &self,
        provider: &str,
        external_id: &str,
        _: bool,
        _: bool,
        _: Option<DownloadSource>,
        _: &CancellationToken,
        _: Option<Vec<String>>,
        _: bool,
        replacement: Option<Arc<ReplacementHandoff>>,
        place: AcquisitionPlace,
    ) -> anyhow::Result<String> {
        let members = place.pool_members.clone().unwrap_or_default();
        self.places.lock().push(Some(place));
        let mut release = self.release.clone();
        let _ = release.wait_for(|released| *released).await;
        if let Some(handoff) = replacement {
            let path = handoff.original_path.clone();
            write_file(&path, 10);
            handoff.set_revealed_path(&path);
            return Ok(path);
        }
        let path = format!("{}/Artist/Album/{external_id}.flac", self.pool_root);
        write_file(&path, 10);
        if let Some(tracked) = &self.tracked {
            // The file is linked for the members the request names now, and the first link is
            // what the tracker is told, before any walk takes the file.
            let first = tracked
                .pool
                .placed(&path, &Song::default(), provider, external_id, &members, false)
                .await
                .unwrap_or_else(|| path.clone());
            self.tell_imported(provider, external_id, &first).await;
        }
        let walk = self.walk.lock().take();
        if let Some(pool) = walk {
            if self.tracked.is_none() {
                pool.placed(&path, &Song::default(), provider, external_id, &members, false)
                    .await;
            }
            pool.for_owner(&path).await.expect("the walk took the pool file");
        }
        Ok(path)
    }

    async fn download_album_with_source(
        &self,
        _: &str,
        _: &str,
        _: DownloadSource,
        _: bool,
        _: &CancellationToken,
        _: Option<Vec<String>>,
    ) -> anyhow::Result<bool> {
        Ok(false)
    }

    fn get_download_status(&self, _: &str) -> Option<DownloadInfo> {
        None
    }

    async fn get_local_path_if_exists(&self, _: &str, _: &str) -> Option<String> {
        None
    }

    async fn is_available(&self) -> bool {
        true
    }

    async fn get_direct_stream(
        &self,
        _: &str,
        _: &str,
        _: Option<&str>,
        _: Option<&crate::services::i_download_service::StreamPlay>,
        _: &CancellationToken,
    ) -> anyhow::Result<Option<DirectStreamInfo>> {
        Ok(None)
    }
}

struct Rig {
    world: World,
    queue: Arc<TrackAcquisitionQueue>,
    downloads: Arc<PlacingDownloads>,
    release: watch::Sender<bool>,
    stopping: CancellationToken,
    tracker: Arc<AcquisitionTracker>,
}

fn rig() -> Rig {
    build(None)
}

/// A rig whose downloads tell the tracker where their file is, as the base download service does,
/// and whose worker tells it what the pool settled. `wait_for_watch`: a download returns only
/// once the tracker's watch of its file has ended.
fn tracked_rig(wait_for_watch: bool) -> Rig {
    build(Some(wait_for_watch))
}

fn build(tracked: Option<bool>) -> Rig {
    let world = World::new(None);
    let queue = Arc::new(TrackAcquisitionQueue::new());
    let (release, released) = watch::channel(false);
    let tracker = Arc::new(AcquisitionTracker::new(None, Clock::system()));
    tracker.configure_watch(|watch| watch.visibility_poll = std::time::Duration::from_millis(10));
    let downloads = Arc::new(PlacingDownloads {
        pool_root: world.pool.pool_root_path(),
        shared_root: world.music(),
        places: Mutex::new(Vec::new()),
        release: released,
        walk: Mutex::new(None),
        tracked: tracked.map(|wait_for_watch| Tracked {
            tracker: tracker.clone(),
            pool: world.pool.clone(),
            wait_for_watch,
        }),
    });
    let mut worker = AcquisitionWorker::new(
        Arc::clone(&queue),
        Arc::clone(&downloads) as Arc<dyn IDownloadService>,
        Arc::new(ExternalIdRegistry::in_memory()),
        Arc::new(NotificationService::new(Vec::new(), world.settings.clone(), None)),
        None,
        world.settings.clone(),
    )
    .with_family(world.pool.clone());
    if tracked.is_some() {
        worker = worker.with_tracker(tracker.clone());
    }
    let stopping = CancellationToken::new();
    tokio::spawn(Arc::new(worker).run(stopping.clone()));
    Rig {
        world,
        queue,
        downloads,
        release,
        stopping,
        tracker,
    }
}

fn for_member(rig: &Rig, user: &str) -> crate::services::common::Completion {
    rig.queue.enqueue_for(
        &AcquisitionTarget::Member(user.into()),
        false,
        "test",
        "1",
        true,
        false,
        true,
        None,
        true,
        Some(user),
        false,
        None,
    )
}

#[tokio::test]
async fn a_member_who_joins_while_it_runs_gets_a_link_too() {
    let rig = rig();
    let alex = for_member(&rig, "alex");
    crate::services::common::test_fakes::until(|| !rig.downloads.places.lock().is_empty()).await;
    let sam = for_member(&rig, "sam");
    rig.release.send(true).expect("released");
    let path = alex
        .wait_unlocked(crate::services::gate::test_kit::leaked_unlocked())
        .await
        .expect("landed");
    assert_eq!(
        sam.wait_unlocked(crate::services::gate::test_kit::leaked_unlocked())
            .await
            .expect("landed"),
        path,
        "one download"
    );
    assert_eq!(
        rig.downloads.places.lock().as_slice(),
        [Some(AcquisitionPlace {
            pool_members: Some(vec!["alex".into()]),
            flac_only: false,
            ..Default::default()
        })]
    );
    for user in ["alex", "sam"] {
        let link = rig.world.pool.link_path(&path, user).expect("a link path");
        assert!(std::fs::symlink_metadata(&link).is_ok(), "{user} has it");
    }
    rig.stopping.cancel();
}

#[tokio::test]
async fn a_request_nobody_in_the_family_made_goes_as_always() {
    let rig = rig();
    rig.release.send(true).expect("released");
    let path = rig
        .queue
        .enqueue(
            "test",
            "2",
            true,
            false,
            true,
            None,
            true,
            Some("winters"),
            false,
            None,
        )
        .wait_unlocked(crate::services::gate::test_kit::leaked_unlocked())
        .await
        .expect("landed");
    assert_eq!(path, format!("{}/Artist/Album/1.flac", rig.world.music()));
    assert_eq!(rig.downloads.places.lock().as_slice(), [None]);
    assert!(rig.world.pool.store().list().is_empty());
    rig.stopping.cancel();
}

/// The owner's heart for the song the members ask for, into the shared library.
fn for_owner(rig: &Rig) -> crate::services::common::Completion {
    rig.queue.enqueue_for(
        &AcquisitionTarget::Shared,
        false,
        "test",
        "1",
        true,
        false,
        true,
        None,
        true,
        Some("winters"),
        false,
        None,
    )
}

/// Makes `name` a member who sees shared library 2 only, not the one the download lands in.
fn sees_library_two_only(rig: &Rig, name: &str, preset: Preset, library: i64) {
    let mut only_two = member(name, preset, library);
    only_two.shared_libraries = SharedLibraries::Ids(vec![2]);
    rig.world.family.upsert_member(only_two);
}

/// Where a link or file ends up once every link is followed.
fn resolved(path: &str) -> std::path::PathBuf {
    std::fs::canonicalize(path).expect("resolves")
}

#[tokio::test]
async fn a_member_heart_joining_the_owners_download_gets_a_pool_copy() {
    let rig = rig();
    sees_library_two_only(&rig, "alex", Preset::Member, 3);
    sees_library_two_only(&rig, "sam", Preset::Listener, 4);
    let owner = for_owner(&rig);
    crate::services::common::test_fakes::until(|| !rig.downloads.places.lock().is_empty()).await;
    let alex = for_member(&rig, "alex");
    let sam = for_member(&rig, "sam");
    rig.release.send(true).expect("released");

    let shared = format!("{}/Artist/Album/1.flac", rig.world.music());
    assert_eq!(
        owner
            .wait_unlocked(crate::services::gate::test_kit::leaked_unlocked())
            .await
            .expect("landed"),
        shared,
        "it stays shared"
    );
    assert_eq!(
        alex.wait_unlocked(crate::services::gate::test_kit::leaked_unlocked())
            .await
            .expect("landed"),
        shared
    );
    assert_eq!(
        sam.wait_unlocked(crate::services::gate::test_kit::leaked_unlocked())
            .await
            .expect("landed"),
        shared
    );
    assert_eq!(rig.downloads.places.lock().as_slice(), [None], "one download");
    assert!(std::path::Path::new(&shared).is_file());

    let pooled = format!("{}/Artist/Album/1.flac", rig.world.pool.pool_root_path());
    let files = rig.world.pool.store().list();
    assert_eq!(files.len(), 1, "one pool file: {files:?}");
    assert_eq!(files[0].path, pooled);
    assert!(files[0].outside_ids.contains(&"test:1".to_string()));
    let mut refs = files[0].refs.clone();
    refs.sort();
    assert_eq!(refs, ["alex", "sam"]);
    for user in ["alex", "sam"] {
        let link = format!("{}/{user}/Artist/Album/1.flac", rig.world.members());
        assert_eq!(resolved(&link), resolved(&pooled), "{user} has the pool copy");
    }
    rig.stopping.cancel();
}

#[tokio::test]
async fn a_member_heart_that_sees_the_shared_library_gets_no_copy() {
    let rig = rig();
    let owner = for_owner(&rig);
    crate::services::common::test_fakes::until(|| !rig.downloads.places.lock().is_empty()).await;
    let alex = for_member(&rig, "alex");
    rig.release.send(true).expect("released");

    let shared = format!("{}/Artist/Album/1.flac", rig.world.music());
    assert_eq!(
        owner
            .wait_unlocked(crate::services::gate::test_kit::leaked_unlocked())
            .await
            .expect("landed"),
        shared
    );
    assert_eq!(
        alex.wait_unlocked(crate::services::gate::test_kit::leaked_unlocked())
            .await
            .expect("landed"),
        shared
    );
    assert!(rig.world.pool.store().list().is_empty(), "nothing in the pool");
    let link = format!("{}/alex/Artist/Album/1.flac", rig.world.members());
    assert!(std::fs::symlink_metadata(&link).is_err(), "no copy of their own");
    let pooled = format!("{}/Artist/Album/1.flac", rig.world.pool.pool_root_path());
    assert!(!std::path::Path::new(&pooled).exists());
    rig.stopping.cancel();
}

/// `user`'s heart for the song, gated by their own sound check, so another person's heart waits
/// behind it as its own request.
fn heart_for(rig: &Rig, user: &str) -> crate::services::common::Completion {
    let gate = HeartGate {
        user: user.into(),
        origin: AcquisitionOrigin::Heart,
        r: None,
        heard: None,
        heard_seconds: None,
        expected_seconds: ExpectedSeconds::NotComputed,
        legacy_heard_seconds: None,
        keyless_clip: octo_core::fingerprint::keyless::KeylessClip::NotAsked,
        reading: HeardReading::NotHeard,
    };
    rig.queue.enqueue_as(
        Some(AcquisitionOrigin::Heart),
        vec![gate],
        &AcquisitionTarget::Member(user.into()),
        false,
        "test",
        "1",
        true,
        false,
        true,
        None,
        true,
        Some(user),
        false,
        None,
    )
}

/// An album walk takes a member's download into the shared library for the owner after it is
/// placed and before the worker settles it. The request finishes with the file where it is now,
/// and the next person's request of the song gets that file to judge first.
#[tokio::test]
async fn a_download_a_walk_took_before_it_was_settled_lands_where_the_file_is_now() {
    let rig = rig();
    *rig.downloads.walk.lock() = Some(rig.world.pool.clone());
    let alex = heart_for(&rig, "alex");
    crate::services::common::test_fakes::until(|| !rig.downloads.places.lock().is_empty()).await;
    let _sam = heart_for(&rig, "sam");
    rig.release.send(true).expect("released");

    let shared = format!("{}/Artist/Album/1.flac", rig.world.music());
    crate::services::common::test_fakes::until(|| rig.downloads.places.lock().len() == 2).await;
    let handed = rig.downloads.places.lock()[1]
        .as_ref()
        .map(|place| place.landed.clone())
        .unwrap_or_default();
    assert_eq!(
        handed,
        std::slice::from_ref(&shared),
        "the next request judges the file where it is"
    );
    assert!(handed.iter().all(|path| std::path::Path::new(path).is_file()));

    let landed = alex
        .wait_unlocked(crate::services::gate::test_kit::leaked_unlocked())
        .await
        .expect("landed");
    assert_eq!(landed, shared, "the request finishes where the file is now");
    assert!(std::path::Path::new(&landed).is_file());
    rig.stopping.cancel();
}

/// The same walk, with the tracker told where the download's file was placed: the file the row waits
/// on is gone by the time the worker settles it, and the worker tells the tracker where it is now
/// although nobody in the family asked for it in the shared library.
#[tokio::test]
async fn a_row_waiting_on_a_file_a_walk_took_into_the_shared_library_ends_where_it_is_now() {
    let rig = tracked_rig(false);
    *rig.downloads.walk.lock() = Some(rig.world.pool.clone());
    let (_navidrome, gate) = show_copies(&rig, false).await;
    let heard = landings(&rig);
    open_rows(&rig, &["alex"]);
    let alex = for_member(&rig, "alex");
    rig.release.send(true).expect("released");
    alex.wait_unlocked(crate::services::gate::test_kit::leaked_unlocked())
        .await
        .expect("landed");
    assert!(heard.lock().is_empty(), "Navidrome has shown nothing yet");
    gate.send(true).expect("opened");

    crate::services::common::test_fakes::until(|| !heard.lock().is_empty()).await;
    assert_eq!(
        sorted(&heard),
        [("alex".to_string(), Some("shared-1".to_string()))]
    );
    assert_eq!(rig.tracker.state_of("test", "1"), Some(AcquisitionState::Done));
    rig.stopping.cancel();
}

/// Navidrome shows each copy in the library its folder belongs to: the shared library's song, Alex's
/// and Sam's own. Its answer to the tracker waits while the returned gate is closed. The tracker
/// decides what a person sees as the app does ([`member_visibility`]).
async fn show_copies(rig: &Rig, open: bool) -> (MockServer, watch::Sender<bool>) {
    let relative = "Artist/Album/1.flac";
    let members = rig.world.members();
    let navidrome = navidrome_with_songs(serde_json::json!([
        song_row("shared-1", 1, &rig.world.music(), relative, 10),
        song_row("alex-1", 3, &format!("{members}/alex"), relative, 10),
        song_row("sam-1", 4, &format!("{members}/sam"), relative, 10),
    ]))
    .await;
    rig.world.point_at(&navidrome.uri());
    rig.world.index.refresh().await.expect("read");
    let (gate, gated) = watch::channel(open);
    let (alex_root, sam_root) = (format!("{members}/alex/"), format!("{members}/sam/"));
    rig.tracker.configure_watch(move |watch| {
        watch.library_lookup = Some(Arc::new(move |_: String, _: String, path: String| {
            let id = if path.starts_with(&alex_root) {
                "alex-1"
            } else if path.starts_with(&sam_root) {
                "sam-1"
            } else {
                "shared-1"
            };
            let mut gated = gated.clone();
            async move {
                let _ = gated.wait_for(|open| *open).await;
                // Navidrome lists a file only while it is there.
                Ok(std::path::Path::new(&path).exists().then(|| id.to_string()))
            }
            .boxed()
        }));
    });
    rig.tracker
        .use_visibility(member_visibility(rig.world.pool.clone()));
    (navidrome, gate)
}

/// Every want an end told landed: the person and the library song it landed in, in the order told.
fn landings(rig: &Rig) -> Arc<Mutex<Vec<(String, Option<String>)>>> {
    let heard: Arc<Mutex<Vec<(String, Option<String>)>>> = Arc::default();
    let seen = heard.clone();
    let _ = rig.tracker.subscribe_ended(Arc::new(move |end: &AcquisitionEnd| {
        for want in &end.wants {
            if let WantOutcome::Landed { library_id, .. } = &want.outcome {
                seen.lock().push((want.person.clone(), library_id.clone()));
            }
        }
    }));
    heard
}

/// The people's rows of song 1 are open before anyone asks, as a heart opens them.
fn open_rows(rig: &Rig, people: &[&str]) {
    for user in people {
        rig.tracker.begin(
            "test",
            "1",
            Some("1"),
            Some(user),
            Some("Artist"),
            Some("Song"),
            None,
        );
    }
}

fn sorted(heard: &Arc<Mutex<Vec<(String, Option<String>)>>>) -> Vec<(String, Option<String>)> {
    let mut heard = heard.lock().clone();
    heard.sort();
    heard
}

/// Two members who cannot see the shared library join the owner's download of a song that lands
/// there: it is one download with one landing, and each of the three ends for their own person,
/// the members on their own copy. The download returns only once the watch of its file ended, so
/// the members' wants went back to open at that landing and end by the pool's settle alone.
#[tokio::test]
async fn members_who_cannot_see_the_shared_library_end_with_their_own_copies_of_a_joined_download() {
    let rig = tracked_rig(true);
    sees_library_two_only(&rig, "alex", Preset::Member, 3);
    sees_library_two_only(&rig, "sam", Preset::Listener, 4);
    let _navidrome = show_copies(&rig, true).await;
    let heard = landings(&rig);
    open_rows(&rig, &["winters", "alex", "sam"]);
    let owner = for_owner(&rig);
    crate::services::common::test_fakes::until(|| !rig.downloads.places.lock().is_empty()).await;
    let alex = for_member(&rig, "alex");
    let sam = for_member(&rig, "sam");
    rig.release.send(true).expect("released");
    for request in [owner, alex, sam] {
        request
            .wait_unlocked(crate::services::gate::test_kit::leaked_unlocked())
            .await
            .expect("landed");
    }

    crate::services::common::test_fakes::until(|| heard.lock().len() == 3).await;
    let shared = Some("shared-1".to_string());
    assert_eq!(
        sorted(&heard),
        [
            ("alex".to_string(), shared.clone()),
            ("sam".to_string(), shared.clone()),
            ("winters".to_string(), shared)
        ],
        "each person's want ended once"
    );
    assert_eq!(
        rig.tracker.state_of("test", "1"),
        Some(AcquisitionState::Done),
        "the row ended"
    );
    for user in ["alex", "sam"] {
        let link = format!("{}/{user}/Artist/Album/1.flac", rig.world.members());
        assert!(
            std::fs::symlink_metadata(&link).is_ok(),
            "{user} has a copy of their own"
        );
    }
    rig.stopping.cancel();
}

/// A member who cannot see the shared library has a row open and only the owner asks for the
/// song, which lands in the shared library: nobody made the member a copy, so their want stays open
/// for a fetch of their own and is not told landed on a copy that does not exist.
#[tokio::test]
async fn a_member_who_cannot_see_the_library_a_download_landed_in_keeps_their_want_open() {
    let rig = tracked_rig(true);
    sees_library_two_only(&rig, "alex", Preset::Member, 3);
    let _navidrome = show_copies(&rig, true).await;
    let heard = landings(&rig);
    open_rows(&rig, &["winters", "alex"]);
    let owner = for_owner(&rig);
    rig.release.send(true).expect("released");
    owner
        .wait_unlocked(crate::services::gate::test_kit::leaked_unlocked())
        .await
        .expect("landed");

    crate::services::common::test_fakes::until(|| !heard.lock().is_empty()).await;
    assert_eq!(
        sorted(&heard),
        [("winters".to_string(), Some("shared-1".to_string()))],
        "only the owner's want landed"
    );
    assert_eq!(rig.tracker.open_wants("test", "1"), ["alex"]);
    let link = format!("{}/alex/Artist/Album/1.flac", rig.world.members());
    assert!(std::fs::symlink_metadata(&link).is_err(), "no copy was made");
    rig.stopping.cancel();
}

/// A member joins another member's download of a song after the file was linked for the first:
/// the tracker has already seen the landing in the first member's library, and the second ends
/// once the pool gives them their link.
#[tokio::test]
async fn a_member_who_joins_another_members_pool_download_ends_once_they_have_their_link() {
    let rig = tracked_rig(true);
    sees_library_two_only(&rig, "alex", Preset::Member, 3);
    sees_library_two_only(&rig, "sam", Preset::Listener, 4);
    let _navidrome = show_copies(&rig, true).await;
    let heard = landings(&rig);
    open_rows(&rig, &["alex", "sam"]);
    let alex = for_member(&rig, "alex");
    crate::services::common::test_fakes::until(|| !rig.downloads.places.lock().is_empty()).await;
    let sam = for_member(&rig, "sam");
    rig.release.send(true).expect("released");
    alex.wait_unlocked(crate::services::gate::test_kit::leaked_unlocked())
        .await
        .expect("landed");
    sam.wait_unlocked(crate::services::gate::test_kit::leaked_unlocked())
        .await
        .expect("landed");

    crate::services::common::test_fakes::until(|| heard.lock().len() == 2).await;
    assert_eq!(
        sorted(&heard),
        [
            ("alex".to_string(), Some("alex-1".to_string())),
            ("sam".to_string(), Some("alex-1".to_string()))
        ]
    );
    assert_eq!(rig.tracker.state_of("test", "1"), Some(AcquisitionState::Done));
    rig.stopping.cancel();
}

/// The owner joins a member's download of a song: the file lands in the member's library, which the
/// owner does not see, and the pool then moves it into the shared library for the owner. The owner's
/// want ends there, the member's on the member's own copy.
#[tokio::test]
async fn an_owner_who_joins_a_members_pool_download_ends_in_the_shared_library() {
    let rig = tracked_rig(true);
    let _navidrome = show_copies(&rig, true).await;
    let heard = landings(&rig);
    open_rows(&rig, &["winters", "alex"]);
    let alex = for_member(&rig, "alex");
    crate::services::common::test_fakes::until(|| !rig.downloads.places.lock().is_empty()).await;
    let owner = for_owner(&rig);
    rig.release.send(true).expect("released");
    alex.wait_unlocked(crate::services::gate::test_kit::leaked_unlocked())
        .await
        .expect("landed");
    owner
        .wait_unlocked(crate::services::gate::test_kit::leaked_unlocked())
        .await
        .expect("landed");

    crate::services::common::test_fakes::until(|| heard.lock().len() == 2).await;
    assert_eq!(
        sorted(&heard),
        [
            ("alex".to_string(), Some("alex-1".to_string())),
            ("winters".to_string(), Some("shared-1".to_string()))
        ]
    );
    assert_eq!(rig.tracker.state_of("test", "1"), Some(AcquisitionState::Done));
    rig.stopping.cancel();
}

/// The same, when Navidrome shows the first landing only after the worker settled the download: the
/// member's link is gone with the move, so nothing is looked for there, and both wants end in the
/// shared library, which Alex sees, where the pool moved the file.
#[tokio::test]
async fn an_owner_whose_landing_is_judged_after_the_pool_moved_the_file_still_ends() {
    let rig = tracked_rig(false);
    let (_navidrome, gate) = show_copies(&rig, false).await;
    let heard = landings(&rig);
    open_rows(&rig, &["winters", "alex"]);
    let alex = for_member(&rig, "alex");
    crate::services::common::test_fakes::until(|| !rig.downloads.places.lock().is_empty()).await;
    let owner = for_owner(&rig);
    rig.release.send(true).expect("released");
    alex.wait_unlocked(crate::services::gate::test_kit::leaked_unlocked())
        .await
        .expect("landed");
    owner
        .wait_unlocked(crate::services::gate::test_kit::leaked_unlocked())
        .await
        .expect("landed");
    assert!(heard.lock().is_empty(), "Navidrome has shown nothing yet");
    gate.send(true).expect("opened");

    crate::services::common::test_fakes::until(|| heard.lock().len() == 2).await;
    let shared = Some("shared-1".to_string());
    assert_eq!(
        sorted(&heard),
        [
            ("alex".to_string(), shared.clone()),
            ("winters".to_string(), shared)
        ]
    );
    assert_eq!(rig.tracker.state_of("test", "1"), Some(AcquisitionState::Done));
    rig.stopping.cancel();
}

/// Alex's pool download is joined by the owner and a member who cannot see the shared library
/// (Rae, whose request was open for the same song): the pool moves the file into the shared library
/// and deletes Alex's link, which Rae's want waited on too. It waits on the file where it is now, so
/// when Navidrome shows that file Rae, who sees nothing of it, is open again for a fetch of her own
/// and not held to a link that is gone until the old look gives up.
#[tokio::test]
async fn a_member_who_did_not_join_does_not_wait_on_the_link_of_a_file_the_pool_moved() {
    let rig = tracked_rig(false);
    sees_library_two_only(&rig, "rae", Preset::Member, 5);
    let (_navidrome, gate) = show_copies(&rig, false).await;
    let heard = landings(&rig);
    open_rows(&rig, &["winters", "alex", "rae"]);
    let alex = for_member(&rig, "alex");
    crate::services::common::test_fakes::until(|| !rig.downloads.places.lock().is_empty()).await;
    let owner = for_owner(&rig);
    rig.release.send(true).expect("released");
    alex.wait_unlocked(crate::services::gate::test_kit::leaked_unlocked())
        .await
        .expect("landed");
    owner
        .wait_unlocked(crate::services::gate::test_kit::leaked_unlocked())
        .await
        .expect("landed");
    assert!(heard.lock().is_empty(), "Navidrome has shown nothing yet");
    gate.send(true).expect("opened");

    crate::services::common::test_fakes::until(|| heard.lock().len() == 2).await;
    let shared = Some("shared-1".to_string());
    assert_eq!(
        sorted(&heard),
        [
            ("alex".to_string(), shared.clone()),
            ("winters".to_string(), shared)
        ]
    );
    assert_eq!(
        rig.tracker.open_wants("test", "1"),
        ["rae"],
        "her want is open again for her own copy"
    );
    assert_ne!(rig.tracker.state_of("test", "1"), Some(AcquisitionState::Done));
    rig.stopping.cancel();
}

/// The same download as the owner joining Alex's, with Navidrome showing nothing: the file the pool
/// moved is told on the row once, and asked after once: the look for Alex's link, which is gone, ends
/// when the file is looked for where it is now, and so does its ask for a scan.
#[tokio::test]
async fn a_file_the_pool_moved_is_told_once_and_a_scan_is_asked_for_it_once() {
    let rig = tracked_rig(false);
    let (_navidrome, _closed) = show_copies(&rig, false).await;
    let looked: Arc<Mutex<Vec<String>>> = Arc::default();
    let scans = Arc::new(AtomicUsize::new(0));
    let (gate, gated) = watch::channel(false);
    let (seen, asked) = (looked.clone(), scans.clone());
    rig.tracker.configure_watch(move |watch| {
        watch.rescan_after_attempts = 3;
        watch.rescan = Some(Arc::new(move || {
            asked.fetch_add(1, Ordering::SeqCst);
            async {}.boxed()
        }));
        watch.library_lookup = Some(Arc::new(move |_: String, _: String, path: String| {
            seen.lock().push(path);
            let mut gated = gated.clone();
            async move {
                let _ = gated.wait_for(|open| *open).await;
                Ok(None)
            }
            .boxed()
        }));
    });
    open_rows(&rig, &["winters", "alex"]);
    let alex = for_member(&rig, "alex");
    crate::services::common::test_fakes::until(|| !rig.downloads.places.lock().is_empty()).await;
    let owner = for_owner(&rig);
    rig.release.send(true).expect("released");
    alex.wait_unlocked(crate::services::gate::test_kit::leaked_unlocked())
        .await
        .expect("landed");
    owner
        .wait_unlocked(crate::services::gate::test_kit::leaked_unlocked())
        .await
        .expect("landed");

    let shared_root = format!("{}/", rig.world.music());
    let asked_there = || {
        looked
            .lock()
            .iter()
            .filter(|path| path.starts_with(&shared_root))
            .count()
    };
    crate::services::common::test_fakes::until(|| asked_there() > 0).await;
    gate.send(true).expect("opened");
    crate::services::common::test_fakes::until(|| asked_there() >= 8).await;

    let lines = rig
        .tracker
        .detail("test:1", None)
        .and_then(|row| row.events)
        .unwrap_or_default();
    let folder = lines
        .iter()
        .filter(|line| line.text == "In the library folder")
        .count();
    assert_eq!(folder, 1, "{lines:?}");
    assert_eq!(scans.load(Ordering::SeqCst), 1, "one ask for the one file");
    let looks = looked.lock().len();
    let at_link = looks - asked_there();
    assert!(
        at_link <= 1,
        "nothing keeps looking for the link that is gone: {at_link} looks"
    );
    rig.stopping.cancel();
}

#[tokio::test]
async fn personal_replacement_skips_worker_family_settle_and_never_writes_pool_store() {
    use octo_media::tags::KeptIdentity;

    use crate::services::library::EditScope;

    let rig = rig();
    let alex_root = format!("{}/alex", rig.world.members());
    let personal_file = format!("{alex_root}/Artist/Album/01 - Song.flac");
    let handoff = Arc::new(
        ReplacementHandoff::new(
            personal_file.clone(),
            KeptIdentity {
                title: "Song".into(),
                album: Some("Album".into()),
                album_artist: vec!["Artist".into()],
                album_artists: vec!["Artist".into()],
                album_version: None,
                release_date: None,
                album_id: None,
                release_track_id: None,
                track: 1,
                track_count: 1,
                disc: 1,
                disc_count: 1,
                compilation: false,
            },
            Arc::new(|_| Box::pin(async { None })),
            None,
        )
        .with_edit_scope(EditScope::PersonalOnly {
            user: "alex".into(),
            library_id: 3,
            root: alex_root,
        }),
    );

    let done = rig.queue.enqueue_for(
        &AcquisitionTarget::Member("alex".into()),
        false,
        "test",
        "99",
        true,
        false,
        true,
        None,
        false,
        Some("alex"),
        false,
        Some(handoff),
    );
    rig.release.send(true).expect("released");
    let landed = done
        .wait_unlocked(crate::services::gate::test_kit::leaked_unlocked())
        .await
        .expect("personal replacement finished");

    assert_eq!(landed, personal_file);
    assert!(
        rig.world.pool.store().list().is_empty(),
        "acquisition worker must skip family.settle_unlocked for replacements"
    );
    rig.stopping.cancel();
}
