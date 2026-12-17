//! The download path with the family pool: a member's download lands in the pool and is
//! linked for them, a song already on disk for the family is never fetched again, the shared
//! library takes a pool copy over, a real FLAC is the only FLAC, and with Family off nothing
//! about a download changes.

use std::path::Path;
use std::sync::Arc;

use octo_core::models::domain::Song;
use tokio_util::sync::CancellationToken;

use super::test_support::TestBackend;
use super::*;
use crate::services::common::test_fakes::FakeMetadata;
use crate::services::family::family_pool_store::PoolFile;
use crate::services::family::test_support::World;
use crate::services::i_download_service::IDownloadService;

pub(super) struct Family {
    pub(super) world: World,
    pub(super) service: Arc<BaseDownloadService>,
    pub(super) backend: Arc<TestBackend>,
    pub(super) metadata: Arc<FakeMetadata>,
}

pub(super) fn song(id: &str) -> Song {
    Song {
        title: format!("Song {id}"),
        artist: "Artist".into(),
        album: "Album".into(),
        external_provider: Some("test".into()),
        external_id: Some(id.into()),
        ..Default::default()
    }
}

fn family(world: World) -> Family {
    let songs = ["1", "2", "3", "4"].map(|id| (id, song(id)));
    family_with(world, &songs, DownloadServices::default())
}

/// The download service over `world`'s pool, with a catalog of `songs` and these services.
pub(super) fn family_with(world: World, songs: &[(&str, Song)], mut services: DownloadServices) -> Family {
    let metadata = FakeMetadata::default();
    for (id, song) in songs {
        metadata
            .songs
            .lock()
            .insert(("test".to_string(), id.to_string()), song.clone());
    }
    let metadata = Arc::new(metadata);
    let core = DownloadCore {
        settings: world.settings.clone(),
        local_library: world.library.clone(),
        metadata: metadata.clone(),
        navidrome_identity: NavidromeIdentityService::new(world.settings.clone(), reqwest::Client::new()),
        history: Arc::new(DownloadHistoryService::new(world.dir.path().join("history.json"))),
        notifications: Arc::new(NotificationService::new(Vec::new(), world.settings.clone(), None)),
    };
    let backend = Arc::new(TestBackend::default());
    services
        .family
        .get_or_insert_with(|| world.pool.clone() as Arc<dyn FamilyPlacement>);
    let service = BaseDownloadService::new(core, services, Arc::clone(&backend) as Arc<dyn DownloadBackend>);
    Family {
        world,
        service,
        backend,
        metadata,
    }
}

/// [`family_with`] song 1 alone, downloading two at a time when `parallel`, and the album
/// "album-1" listing it.
pub(super) fn family_of_one_album(parallel: bool) -> Family {
    let world = World::new(None);
    let concurrency = Arc::new(DownloadConcurrency::new(world.settings.clone()));
    if parallel {
        let mut settings = world.settings.current().as_ref().clone();
        settings.soulseek.parallel_downloads = 2;
        world.settings.set(settings);
        concurrency.prove();
    }
    let family = family_with(
        world,
        &[("1", song("1"))],
        DownloadServices {
            concurrency: parallel.then_some(concurrency),
            ..Default::default()
        },
    );
    family
        .metadata
        .albums
        .lock()
        .insert(("test".to_string(), "album-1".to_string()), one_song_album());
    family
}

impl Family {
    /// The transfer lands `bytes` as a file with this extension, marked as made from lossy
    /// audio when `transcoded`.
    pub(super) fn lands(&self, extension: &'static str, transcoded: bool) {
        let incoming = self.world.dir.path().join("incoming");
        self.backend.land(move |song, track_id| {
            std::fs::create_dir_all(&incoming).expect("made");
            let landed = incoming.join(format!(
                "{track_id}-{}.{extension}",
                uuid::Uuid::new_v4().simple()
            ));
            let bytes = if extension == "flac" {
                crate::services::test_support::flac()
            } else {
                crate::services::test_support::mp3()
            };
            std::fs::write(&landed, bytes).expect("written");
            if transcoded {
                song.transcoded_from = Some("MP3 320".into());
            }
            landed.to_string_lossy().into_owned()
        });
    }

    /// Each transfer lands the next of these extensions as a real file of that kind, the last one
    /// from then on.
    fn lands_each(&self, extensions: &'static [&'static str]) {
        let incoming = self.world.dir.path().join("incoming");
        let turn = std::sync::atomic::AtomicUsize::new(0);
        self.backend.land(move |_, track_id| {
            let next = turn.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let extension = extensions[next.min(extensions.len() - 1)];
            std::fs::create_dir_all(&incoming).expect("made");
            let landed = incoming.join(format!(
                "{track_id}-{}.{extension}",
                uuid::Uuid::new_v4().simple()
            ));
            let bytes = if extension == "flac" {
                crate::services::test_support::flac()
            } else {
                crate::services::test_support::mp3()
            };
            std::fs::write(&landed, bytes).expect("written");
            landed.to_string_lossy().into_owned()
        });
    }

    pub(super) async fn get(&self, id: &str, place: AcquisitionPlace) -> anyhow::Result<String> {
        self.get_until(id, place, &CancellationToken::new()).await
    }

    /// [`Self::get`] until `token` is canceled.
    pub(super) async fn get_until(
        &self,
        id: &str,
        place: AcquisitionPlace,
        token: &CancellationToken,
    ) -> anyhow::Result<String> {
        self.service
            .execute_acquisition_to(
                "test",
                id,
                false,
                true,
                None,
                token,
                Some(vec!["alex".into()]),
                false,
                None,
                place,
            )
            .await
    }

    /// The status of song 1's download record, if it has one.
    pub(super) fn record_of_1(&self) -> Option<DownloadStatus> {
        self.service.active_download("ext-test-1").map(|info| info.status)
    }
}

/// Song 1 as the album "album-1" lists it, and the album.
pub(super) fn one_song_album() -> Album {
    Album {
        id: "album-1".into(),
        title: "Album".into(),
        artist: "Artist".into(),
        songs: vec![song("1")],
        ..Default::default()
    }
}

/// A walk of "album-1" for the shared library, stopped by `stop`.
pub(super) async fn walk_shared(service: &BaseDownloadService, stop: &CancellationToken) -> bool {
    service
        .download_album_with_source(
            "test",
            "album-1",
            DownloadSource::YouTube,
            false,
            stop,
            Some(vec!["owner".into()]),
        )
        .await
        .expect("the walk runs")
}

/// A file with this extension somewhere in the shared music folder, outside the pool.
pub(super) fn in_music(family: &Family, extension: &str) -> bool {
    fn any(dir: &Path, extension: &str, pool: &Path) -> bool {
        std::fs::read_dir(dir).is_ok_and(|entries| {
            entries.flatten().any(|entry| {
                let path = entry.path();
                if path.starts_with(pool) {
                    return false;
                }
                if path.is_dir() {
                    any(&path, extension, pool)
                } else {
                    path.extension().is_some_and(|known| known == extension)
                }
            })
        })
    }
    any(
        Path::new(&family.world.music()),
        extension,
        Path::new(&family.world.pool.pool_root_path()),
    )
}

pub(super) fn for_members(members: &[&str]) -> AcquisitionPlace {
    AcquisitionPlace {
        pool_members: Some(members.iter().map(|m| m.to_string()).collect()),
        flac_only: false,
        ..Default::default()
    }
}

#[tokio::test]
async fn member_heart_downloads_to_pool_and_links() {
    let family = family(World::new(None));
    family.lands("mp3", false);
    let path = family.get("1", for_members(&["alex"])).await.expect("landed");
    let pool = family.world.pool.pool_root_path();
    assert!(path.starts_with(&format!("{pool}/")), "{path}");
    assert!(Path::new(&path).is_file());
    let link = family.world.pool.link_path(&path, "alex").expect("a link path");
    assert!(
        std::fs::symlink_metadata(&link)
            .expect("linked")
            .file_type()
            .is_symlink()
    );
    let record = family.world.pool.store().get(&path).expect("recorded");
    assert_eq!(record.refs, ["alex"]);
    assert_eq!(record.outside_ids, ["test:1"]);
    assert_eq!(record.title, "Song 1");
    assert_eq!(
        family.world.library.targeted(),
        [3],
        "only Alex's library is scanned"
    );
    assert_eq!(family.world.library.full_scans(), 0, "the pool is no library");
    // Nothing went to the shared music folder.
    assert!(
        std::fs::read_dir(family.world.music())
            .expect("there")
            .next()
            .is_none()
    );
}

#[tokio::test]
async fn owner_download_unchanged_while_family_is_off() {
    let family = family(World::with_family(None, false));
    family.lands("mp3", false);
    // Even asked for members, Family off places it in the shared library as always.
    let path = family.get("1", for_members(&["alex"])).await.expect("landed");
    assert!(path.starts_with(&format!("{}/", family.world.music())), "{path}");
    assert!(family.world.pool.store().list().is_empty());
    assert!(family.world.library.targeted().is_empty());
    assert!(
        crate::services::family::test_support::eventually(|| family.world.library.full_scans() == 1).await
    );
}

#[tokio::test]
async fn owner_heart_unchanged_with_family_on() {
    let family = family(World::new(None));
    family.lands("mp3", false);
    let path = family
        .get("1", AcquisitionPlace::default())
        .await
        .expect("landed");
    assert!(path.starts_with(&format!("{}/", family.world.music())), "{path}");
    assert!(family.world.pool.store().list().is_empty());
}

#[tokio::test]
async fn a_song_the_family_has_is_never_downloaded_again() {
    let family = family(World::new(None));
    let pooled = family.world.pool_file("Artist/Album/Song 2.mp3", 10);
    family.world.pool.record(PoolFile {
        path: pooled.clone(),
        size: 10,
        format: "mp3".into(),
        outside_ids: vec!["test:other".into()],
        isrc: None,
        title: "Song 2".into(),
        artist: "Artist".into(),
        album: "Album".into(),
        refs: vec!["sam".into()],
        transcoded_from: None,
        copied_for: Vec::new(),
    });
    family.lands("mp3", false);
    let path = family.get("2", for_members(&["alex"])).await.expect("found");
    assert_eq!(path, pooled);
    assert_eq!(family.backend.transfers(), 0);

    // The shared library asking for it takes the pool file over: still one file.
    let shared = family.get("2", AcquisitionPlace::default()).await.expect("moved");
    assert!(
        shared.starts_with(&format!("{}/", family.world.music())),
        "{shared}"
    );
    assert!(!Path::new(&pooled).exists());
    assert_eq!(family.backend.transfers(), 0);
    assert!(!Path::new(&format!("{}/sam/Artist", family.world.members())).exists());
}

#[tokio::test]
async fn flac_request_rejects_mp3_and_fake_flac() {
    let family = family(World::new(None));
    let flac_only = AcquisitionPlace {
        pool_members: Some(vec!["alex".into()]),
        flac_only: true,
        ..Default::default()
    };
    family.lands("mp3", false);
    let mp3 = family.get("3", flac_only.clone()).await.expect_err("refused");
    assert_eq!(mp3.to_string(), NO_REAL_FLAC);

    family.lands("flac", true);
    let fake = family.get("3", flac_only.clone()).await.expect_err("refused");
    assert_eq!(fake.to_string(), NO_REAL_FLAC);
    assert!(family.world.pool.store().list().is_empty(), "nothing was kept");
    let incoming = family.world.dir.path().join("incoming");
    assert_eq!(
        std::fs::read_dir(&incoming).expect("there").count(),
        0,
        "both were thrown away"
    );

    family.lands("flac", false);
    let real = family.get("3", flac_only).await.expect("a real FLAC");
    assert!(real.ends_with(".flac"), "{real}");
    assert!(real.starts_with(&family.world.pool.pool_root_path()));
}

#[tokio::test]
async fn a_flac_request_is_never_met_by_a_pool_flac_made_from_mp3() {
    let family = family(World::new(None));
    family.lands("flac", true);
    let fake = family.get("4", for_members(&["sam"])).await.expect("landed");
    let record = family.world.pool.store().get(&fake).expect("recorded");
    assert_eq!(record.transcoded_from.as_deref(), Some("MP3 320"));
    assert!(!record.is_real_flac());

    family.lands("flac", false);
    let real = family
        .get(
            "4",
            AcquisitionPlace {
                pool_members: Some(vec!["alex".into()]),
                flac_only: true,
                ..Default::default()
            },
        )
        .await
        .expect("a real FLAC");
    assert_eq!(
        family.backend.transfers(),
        2,
        "the FLAC made from an MP3 was not taken as a real one"
    );
    assert_ne!(real, fake);
    let better = family.world.pool.store().get(&real).expect("recorded");
    assert!(better.is_real_flac());
    assert_eq!(
        better.refs,
        ["alex", "sam"],
        "the real FLAC replaced it for Sam too"
    );
    assert!(!Path::new(&fake).exists());
}

#[tokio::test]
async fn a_flac_for_a_song_the_pool_has_as_mp3_replaces_it_for_everyone() {
    let family = family(World::new(None));
    family.lands("mp3", false);
    let mp3 = family.get("1", for_members(&["sam"])).await.expect("landed");
    let sam_mp3 = family.world.pool.link_path(&mp3, "sam").expect("a link");
    assert!(Path::new(&sam_mp3).exists());

    family.lands("flac", false);
    let flac = family
        .get(
            "1",
            AcquisitionPlace {
                pool_members: Some(vec!["alex".into()]),
                flac_only: true,
                ..Default::default()
            },
        )
        .await
        .expect("a real FLAC");
    assert_eq!(family.backend.transfers(), 2, "the MP3 was not taken as the FLAC");
    assert!(!Path::new(&mp3).exists(), "the MP3 went to the trash");
    let record = family.world.pool.store().get(&flac).expect("recorded");
    assert_eq!(record.refs, ["alex", "sam"]);
    assert!(!Path::new(&sam_mp3).exists());
    let sam_flac = family.world.pool.link_path(&flac, "sam").expect("a link");
    assert!(
        std::fs::symlink_metadata(&sam_flac).is_ok(),
        "Sam has the FLAC now"
    );
}

/// Family was on, a member downloaded a song into the pool, and Family was turned off with the
/// member's data left. The owner hearting the same song gets it in the shared library: the pool
/// copy moves there, still one file, and the pool is never the owner's copy.
#[tokio::test]
async fn family_off_owner_heart_of_a_pooled_song_reaches_the_shared_library() {
    let family = family(World::new(None));
    family.lands("mp3", false);
    let pooled = family.get("1", for_members(&["alex"])).await.expect("landed");
    assert!(pooled.starts_with(&format!("{}/", family.world.pool.pool_root_path())));
    let mut off = family.world.settings.current().as_ref().clone();
    off.family.enabled = false;
    family.world.settings.set(off);
    let path = family
        .get("1", AcquisitionPlace::default())
        .await
        .expect("answered");
    assert!(
        path.starts_with(&format!("{}/", family.world.music())),
        "the owner's heart was answered with {path}"
    );
    assert!(Path::new(&path).is_file());
    assert!(!Path::new(&pooled).exists(), "one file: it moved");
    assert!(family.world.pool.store().get(&pooled).is_none());
}

// ---- A download's record is its own ------------------------------------------------------------

/// A walk for the shared library after a member's download of one of its songs finished moves the
/// member's copy there (still theirs by its link), or fetches the song again when no record says
/// where that copy is.
#[tokio::test]
async fn a_shared_walk_after_a_members_download_gets_the_song_too() {
    for recorded in [true, false] {
        let family = family_of_one_album(false);
        family.lands("mp3", false);
        let pooled = family.get("1", for_members(&["alex"])).await.expect("landed");
        if !recorded {
            family.world.library.mappings.lock().clear();
        }

        assert!(
            walk_shared(&family.service, &CancellationToken::new()).await,
            "recorded: {recorded}"
        );

        assert!(in_music(&family, "mp3"), "recorded: {recorded}");
        if recorded {
            assert!(!Path::new(&pooled).exists(), "one file: it moved");
            assert_eq!(family.backend.transfers(), 1);
        }
    }
}

/// A download that panics ends its record, so the next request of the song runs instead of
/// waiting for it for good.
#[tokio::test]
async fn a_panic_inside_a_download_ends_its_record_and_the_next_request_of_the_song_runs() {
    let family = Arc::new(family(World::new(None)));
    family.backend.land(|_, _| panic!("the transfer broke"));
    let panicking = family.clone();
    let panicked = tokio::spawn(async move { panicking.get("1", AcquisitionPlace::default()).await }).await;
    assert!(panicked.expect_err("it panicked").is_panic());

    assert_eq!(family.record_of_1(), Some(DownloadStatus::Failed));

    family.lands("mp3", false);
    let path = family
        .get("1", AcquisitionPlace::default())
        .await
        .expect("the next request runs");
    assert!(Path::new(&path).is_file());
    assert_eq!(family.backend.transfers(), 2);
}

/// A download whose future is dropped mid-transfer (its task aborted) ends its record the same
/// way.
#[tokio::test]
async fn a_dropped_download_ends_its_record_and_the_next_request_of_the_song_runs() {
    let family = Arc::new(family(World::new(None)));
    family.lands("mp3", false);
    let mut held = family.backend.hold_next();
    let dropping = family.clone();
    let running = tokio::spawn(async move { dropping.get("1", AcquisitionPlace::default()).await });
    held.reached().await;
    running.abort();
    assert!(running.await.expect_err("dropped").is_cancelled());

    assert_eq!(family.record_of_1(), Some(DownloadStatus::Failed));

    let path = family
        .get("1", AcquisitionPlace::default())
        .await
        .expect("the next request runs");
    assert!(Path::new(&path).is_file());
    assert_eq!(family.backend.transfers(), 2);
}

/// A member's download whose pool target is closed parks without touching the shared download's
/// `InProgress` or `Completed` record, and finishes once the pool recovers.
#[tokio::test]
async fn one_downloads_error_never_marks_another_downloads_record() {
    use crate::services::gate::Target;
    use crate::services::gate::test_kit::TestGate;

    let world = World::new(None);
    let tg = TestGate::new(world.dir.path(), Path::new(&world.pool.pool_root_path()));
    let concurrency = Arc::new(DownloadConcurrency::new(world.settings.clone()));
    let mut settings = world.settings.current().as_ref().clone();
    settings.soulseek.parallel_downloads = 2;
    world.settings.set(settings);
    concurrency.prove();

    let family = Arc::new(family_with(
        world,
        &[("1", song("1"))],
        DownloadServices {
            concurrency: Some(concurrency),
            gate_parts: Some(tg.parts()),
            ..Default::default()
        },
    ));
    family.lands("mp3", false);

    let mut held = family.backend.hold_next();
    let running = Arc::clone(&family);
    let shared = tokio::spawn(async move { running.get("1", AcquisitionPlace::default()).await });
    held.reached().await;

    tg.checker.set_wait(Target::Pool, "Pool offline.", false);

    let refused = family
        .get("1", for_members(&["alex"]))
        .await
        .expect_err("closed on Pool");
    let closed = refused
        .downcast_ref::<DownloadGateClosed>()
        .expect("typed gate closed");
    assert_eq!(closed.target, Target::Pool);
    assert_eq!(
        family.record_of_1(),
        Some(DownloadStatus::InProgress),
        "the running download's record stays untouched"
    );

    held.go();
    let path = shared.await.expect("no panic").expect("landed");
    let refused_again = family
        .get("1", for_members(&["alex"]))
        .await
        .expect_err("still closed on Pool");
    assert!(refused_again.downcast_ref::<DownloadGateClosed>().is_some());
    let record = family.service.active_download("ext-test-1").expect("kept");
    assert_eq!(record.status, DownloadStatus::Completed, "the finished one");
    assert_eq!(record.local_path.as_deref(), Some(path.as_str()));

    // Once the pool returns, the member's download succeeds cleanly.
    tg.checker.set_pass(Target::Pool);
    let landed = family
        .get("1", for_members(&["alex"]))
        .await
        .expect("placed after pool recovers");
    assert!(Path::new(&landed).is_file());
}

// ---- A download with a sound check belongs to one person ----------------------------------------

/// The worker draining `queue` over this family's download service, settling members' downloads in
/// the pool, until the token is canceled.
pub(super) fn worker_over_queue(
    family: &Family,
    queue: Arc<crate::services::common::TrackAcquisitionQueue>,
) -> CancellationToken {
    use crate::services::common::AcquisitionWorker;
    use crate::services::family::FamilyPlacement;
    use crate::services::notifications::NotificationService;
    use crate::services::soulseek::ExternalIdRegistry;

    let worker = Arc::new(
        AcquisitionWorker::new(
            Arc::clone(&queue),
            Arc::clone(&family.service) as Arc<dyn IDownloadService>,
            Arc::new(ExternalIdRegistry::in_memory()),
            Arc::new(NotificationService::new(
                Vec::new(),
                family.world.settings.clone(),
                None,
            )),
            None,
            family.world.settings.clone(),
        )
        .with_base_download(Arc::clone(&family.service))
        .with_family(family.world.pool.clone() as Arc<dyn FamilyPlacement>),
    );
    let stopping = CancellationToken::new();
    tokio::spawn(worker.run(stopping.clone()));
    stopping
}

/// `user`'s heart of song "1", gated by their own gate, into their own library.
fn member_heart(
    queue: &crate::services::common::TrackAcquisitionQueue,
    user: &str,
) -> crate::services::common::Completion {
    use octo_core::fingerprint::heart_gate::{ExpectedSeconds, HeardReading, HeartGate};
    queue.enqueue_as(
        Some(AcquisitionOrigin::Heart),
        vec![HeartGate {
            user: user.into(),
            origin: AcquisitionOrigin::Heart,
            r: None,
            heard: None,
            heard_seconds: None,
            expected_seconds: ExpectedSeconds::NotComputed,
            legacy_heard_seconds: None,
            keyless_clip: octo_core::fingerprint::keyless::KeylessClip::NotAsked,
            reading: HeardReading::NotHeard,
        }],
        &crate::services::common::AcquisitionTarget::Member(user.into()),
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

/// Two members' hearts for one song are two requests: the second waits behind the first, and when
/// it runs its own gate judges the file that landed for the first. Passed, that file is credited
/// to the second member and linked into their own library, with nothing downloaded again.
#[tokio::test]
async fn a_second_members_heart_takes_the_first_ones_file_its_own_gate_passes_with_nothing_downloaded() {
    let family = family(World::new(None));
    family.lands("mp3", false);
    *family.backend.landed_verdict.lock() = Some(true);
    // Both are queued before the worker runs, so the second waits behind the first.
    let queue = Arc::new(crate::services::common::TrackAcquisitionQueue::new());
    let alex = member_heart(&queue, "alex");
    let sam = member_heart(&queue, "sam");
    let stopping = worker_over_queue(&family, queue);
    let alexs = alex
        .wait_unlocked(crate::services::gate::test_kit::leaked_unlocked())
        .await
        .expect("landed for alex");
    let sams = sam
        .wait_unlocked(crate::services::gate::test_kit::leaked_unlocked())
        .await
        .expect("credited to sam");
    assert_eq!(sams, alexs, "one file");
    assert_eq!(family.backend.transfers(), 1, "nothing downloaded again");
    assert_eq!(
        *family.backend.judged.lock(),
        std::slice::from_ref(&alexs),
        "sam's own gate judged it"
    );
    assert!(sam.ledger().accepted("sam"));
    for user in ["alex", "sam"] {
        let link = family.world.pool.link_path(&alexs, user).expect("a link path");
        assert!(std::fs::symlink_metadata(&link).is_ok(), "{user} has it");
    }
    stopping.cancel();
}

/// The same, with the second member's own gate refusing the first one's file: it downloads its own,
/// and the first one's file is never linked for them.
#[tokio::test]
async fn a_second_members_heart_whose_gate_refuses_the_first_ones_file_downloads_its_own() {
    let family = family(World::new(None));
    family.lands("mp3", false);
    *family.backend.landed_verdict.lock() = Some(false);
    let queue = Arc::new(crate::services::common::TrackAcquisitionQueue::new());
    let alex = member_heart(&queue, "alex");
    let sam = member_heart(&queue, "sam");
    let stopping = worker_over_queue(&family, queue);
    let alexs = alex
        .wait_unlocked(crate::services::gate::test_kit::leaked_unlocked())
        .await
        .expect("landed for alex");
    let sams = sam
        .wait_unlocked(crate::services::gate::test_kit::leaked_unlocked())
        .await
        .expect("sam's own");
    assert_eq!(family.backend.transfers(), 2, "sam's own download");
    assert_eq!(*family.backend.judged.lock(), std::slice::from_ref(&alexs));
    assert_ne!(sams, alexs);
    assert!(Path::new(&sams).is_file());
    let sam_link = family.world.pool.link_path(&alexs, "sam").expect("a link path");
    assert!(
        std::fs::symlink_metadata(&sam_link).is_err()
            || std::fs::canonicalize(&sam_link).ok() != std::fs::canonicalize(&alexs).ok(),
        "alex's file is not sam's"
    );
    stopping.cancel();
}

/// The second member's own download betters the first one's file (a FLAC of the version they heard,
/// against the first one's proven MP3): it is theirs alone, so the first member keeps their MP3,
/// linked and on disk, and each file is recorded for its own member only.
#[tokio::test]
async fn a_second_members_own_better_copy_never_replaces_the_first_ones_proven_file() {
    let family = family(World::new(None));
    family.lands_each(&["mp3", "flac"]);
    *family.backend.landed_verdict.lock() = Some(false);
    let queue = Arc::new(crate::services::common::TrackAcquisitionQueue::new());
    let alex = member_heart(&queue, "alex");
    let sam = member_heart(&queue, "sam");
    let stopping = worker_over_queue(&family, queue);
    let alexs = alex
        .wait_unlocked(crate::services::gate::test_kit::leaked_unlocked())
        .await
        .expect("landed for alex");
    let sams = sam
        .wait_unlocked(crate::services::gate::test_kit::leaked_unlocked())
        .await
        .expect("sam's own");
    assert!(alexs.ends_with(".mp3"), "{alexs}");
    assert!(sams.ends_with(".flac"), "{sams}");
    assert_eq!(family.backend.transfers(), 2, "sam's own download");
    assert!(Path::new(&alexs).is_file(), "alex's MP3 stays on disk");
    let alex_link = family.world.pool.link_path(&alexs, "alex").expect("a link path");
    assert_eq!(
        std::fs::read(&alex_link).expect("alex's link is there"),
        std::fs::read(&alexs).expect("alex's MP3"),
        "alex's link still opens alex's MP3"
    );
    let refs = |path: &str| family.world.pool.store().get(path).expect("recorded").refs;
    assert_eq!(refs(&alexs), ["alex"]);
    assert_eq!(refs(&sams), ["sam"]);
    stopping.cancel();
}

/// Another member's file of the song is in the pool from an earlier request of their own. A member's
/// gated heart judges it first, as a file that landed for someone else: refused, the heart downloads
/// its own and that file is never linked for them; passed, it is linked for them, with nothing
/// downloaded.
#[tokio::test]
async fn a_gated_heart_judges_another_members_pool_file_before_taking_it() {
    for passes in [false, true] {
        let family = family(World::new(None));
        let pooled = family.world.pool_file("Artist/Album/Song 1 (studio).mp3", 10);
        family.world.pool.record(PoolFile {
            path: pooled.clone(),
            size: 10,
            format: "mp3".into(),
            outside_ids: vec!["test:1".into()],
            isrc: None,
            title: "Song 1".into(),
            artist: "Artist".into(),
            album: "Album".into(),
            refs: vec!["sam".into()],
            transcoded_from: None,
            copied_for: Vec::new(),
        });
        family.lands("mp3", false);
        *family.backend.landed_verdict.lock() = Some(passes);
        let queue = Arc::new(crate::services::common::TrackAcquisitionQueue::new());
        let alex = member_heart(&queue, "alex");
        let stopping = worker_over_queue(&family, queue);
        let alexs = alex
            .wait_unlocked(crate::services::gate::test_kit::leaked_unlocked())
            .await
            .expect("alex's heart lands");
        assert_eq!(
            *family.backend.judged.lock(),
            std::slice::from_ref(&pooled),
            "alex's own gate judged sam's file (passes: {passes})"
        );
        let alex_link = family.world.pool.link_path(&pooled, "alex").expect("a link path");
        let refs = family.world.pool.store().get(&pooled).expect("recorded").refs;
        if passes {
            assert_eq!(family.backend.transfers(), 0, "nothing downloaded");
            assert_eq!(alexs, pooled);
            assert!(std::fs::symlink_metadata(&alex_link).is_ok(), "alex has it");
            assert!(refs.iter().any(|user| user == "alex"), "{refs:?}");
            assert!(alex.ledger().accepted("alex"));
        } else {
            assert_eq!(family.backend.transfers(), 1, "alex's own download");
            assert_ne!(alexs, pooled);
            assert!(
                std::fs::symlink_metadata(&alex_link).is_err(),
                "sam's file is never alex's"
            );
            assert_eq!(refs, ["sam"]);
        }
        stopping.cancel();
    }
}

/// `user`'s Wait for lossless play of song "1", into their own library: a play with no gate yet,
/// whose download builds its gate inside.
fn lossless_play(
    queue: &crate::services::common::TrackAcquisitionQueue,
    user: &str,
) -> crate::services::common::Completion {
    queue.enqueue_as(
        Some(AcquisitionOrigin::Play),
        Vec::new(),
        &crate::services::common::AcquisitionTarget::Member(user.into()),
        false,
        "test",
        "1",
        false,
        false,
        true,
        None,
        true,
        Some(user),
        false,
        None,
    )
}

/// Two members' Wait for lossless plays of one song are two requests, the second waiting behind the
/// first: its own check judges the first one's file, and refused, it downloads its own, and the
/// first one's file is never linked for the second member.
#[tokio::test]
async fn two_members_lossless_plays_of_one_song_are_each_judged_for_their_own_person() {
    let family = family(World::new(None));
    family.lands("mp3", false);
    *family.backend.landed_verdict.lock() = Some(false);
    let queue = Arc::new(crate::services::common::TrackAcquisitionQueue::new());
    let alex = lossless_play(&queue, "alex");
    let sam = lossless_play(&queue, "sam");
    assert_eq!(
        queue.waiting_behind("test", "1"),
        1,
        "sam's play waits as its own"
    );
    let stopping = worker_over_queue(&family, queue);
    let alexs = alex
        .wait_unlocked(crate::services::gate::test_kit::leaked_unlocked())
        .await
        .expect("landed for alex");
    let sams = sam
        .wait_unlocked(crate::services::gate::test_kit::leaked_unlocked())
        .await
        .expect("sam's own");
    assert_eq!(family.backend.transfers(), 2, "sam's own download");
    assert_eq!(*family.backend.judged.lock(), std::slice::from_ref(&alexs));
    assert_ne!(sams, alexs);
    let sam_link = family.world.pool.link_path(&alexs, "sam").expect("a link path");
    assert!(
        std::fs::symlink_metadata(&sam_link).is_err(),
        "alex's file is never linked for sam"
    );
    assert_eq!(
        family.world.pool.store().get(&alexs).expect("recorded").refs,
        ["alex"]
    );
    stopping.cancel();
}

#[tokio::test]
async fn a_member_download_waits_while_the_pool_folder_has_no_marker() {
    use crate::services::common::{AcquisitionTarget, TrackAcquisitionQueue};
    use crate::services::gate::test_kit::TestGate;
    use crate::services::gate::{GateCancel, Target};

    let world = World::new(None);
    let tg = TestGate::new(world.dir.path(), Path::new(&world.pool.pool_root_path()));
    tg.checker.set_wait(Target::Pool, "Pool folder offline.", false);

    let family = family_with(
        world,
        &[("1", song("1"))],
        DownloadServices {
            gate_parts: Some(tg.parts()),
            ..Default::default()
        },
    );
    family.lands("mp3", false);

    let queue = Arc::new(
        TrackAcquisitionQueue::new()
            .with_settings(Arc::clone(&family.world.settings))
            .with_gate_parts(tg.parts()),
    );
    let stopping = worker_over_queue(&family, Arc::clone(&queue));

    let completion = queue.enqueue_as(
        Some(AcquisitionOrigin::Heart),
        Vec::new(),
        &AcquisitionTarget::Member("alex".into()),
        false,
        "test",
        "1",
        true,
        false,
        true,
        None,
        true,
        Some("alex"),
        false,
        None,
    );

    // Wait until the worker parks the request on Target::Pool.
    let mut unlocked = tg.mint_unlocked();
    let parked_sig = completion.parked_signal();
    let (_u, beside) = unlocked.beside();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        parked_sig.wait_for_beside(&beside, |p| *p == Some(Target::Pool)),
    )
    .await
    .expect("parked in time")
    .expect("signal live");
    assert!(
        family.world.pool.store().list().is_empty(),
        "nothing placed while parked"
    );
    assert_eq!(
        family.backend.transfers(),
        0,
        "zero transfers started while Pool closed"
    );

    // Pool returns: trigger check and observe the parked download wake and place in the pool.
    tg.checker.set_pass(Target::Pool);
    let _ = tg
        .gate
        .check_now(&mut unlocked, Target::Pool, &GateCancel::none())
        .await;
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        completion.wait_unlocked(&mut unlocked),
    )
    .await
    .expect("placed in time");
    assert!(
        outcome.is_ok(),
        "member download completed after pool recovery: {outcome:?}"
    );
    assert_eq!(
        family.world.pool.store().list().len(),
        1,
        "placed once pool returned"
    );

    stopping.cancel();
}

// ---- a walk's held track ---------------------------------------------------------------------

/// A walk of a hearted album whose track's download answers that it waits in the hold path files
/// that track as the person's hold before the walk returns.
#[tokio::test]
async fn a_walk_whose_track_is_held_files_its_hold_before_it_returns() {
    use crate::services::common::album_gates::{AlbumGate, AlbumGateTrack};
    use octo_core::fingerprint::heart_gate::{AcquisitionOrigin, WaitingFor};

    let gates = Arc::new(AlbumGates::new());
    let filed = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let filing = Arc::clone(&filed);
    gates.on_held(Arc::new(move |provider, album, user, origin| {
        filing
            .lock()
            .push((provider.to_string(), album.to_string(), user.to_string(), origin));
    }));
    let family = family_with(
        World::new(None),
        &[("1", song("1"))],
        DownloadServices {
            album_gates: Some(Arc::clone(&gates)),
            ..Default::default()
        },
    );
    family
        .metadata
        .albums
        .lock()
        .insert(("test".to_string(), "album-1".to_string()), one_song_album());
    let gate = AlbumGate {
        user: "owner".into(),
        origin: AcquisitionOrigin::AlbumHeart,
        tracks: vec![AlbumGateTrack {
            catalog_track_id: "1".into(),
            title: "Song 1".into(),
            artist: "Artist".into(),
            ..Default::default()
        }],
    };
    let _hold = gates.register("test", "album-1", gate, Vec::new());
    *family.backend.answers_held.lock() = Some(AcquisitionHeld {
        waiting_for: WaitingFor::AcoustId,
        line: "Waiting for AcoustID".into(),
        files: Vec::new(),
        lidarr: Vec::new(),
        users: Vec::new(),
        origins: Vec::new(),
        hold_refusals: 0,
        mornye_refused: false,
    });

    walk_shared(&family.service, &CancellationToken::new()).await;

    assert_eq!(
        *filed.lock(),
        [(
            "test".to_string(),
            "album-1".to_string(),
            "owner".to_string(),
            AcquisitionOrigin::AlbumHeart
        )],
        "filed while the walk ran"
    );
    assert_eq!(family.backend.transfers(), 1);
}

// ---- a new disc beside a loose album --------------------------------------------------------

/// A world filing every kind by `{Artist}/{Album}/Disc {Disc}/{Track:00} - {Title}`.
fn disc_world() -> World {
    let world = World::new(None);
    let mut settings = world.settings.current().as_ref().clone();
    settings.subsonic.folder_structure = octo_core::settings::FolderStructure::Custom;
    settings.subsonic.folder_template = "{Artist}/{Album}/Disc {Disc}/{Track:00} - {Title}".into();
    world.settings.set(settings);
    world
}

/// An MP3 at `path`, tagged as the first track of `disc` of Pink Floyd's The Wall, of two.
fn wall_track(path: &str, title: &str, disc: u32) {
    std::fs::create_dir_all(Path::new(path).parent().expect("a folder")).expect("folders");
    std::fs::write(path, crate::services::test_support::mp3()).expect("written");
    let mut file = octo_media::tags::TagFile::open(Path::new(path)).expect("opens");
    file.set_title(Some(title));
    file.set_performers(&["Pink Floyd".to_string()]);
    file.set_album(Some("The Wall"));
    file.set_track(1);
    file.set_disc(disc);
    file.set_disc_count(2);
    file.save_fixture().expect("saved");
}

/// A member's download of disc 2 of an album whose disc 1 lies loose in the pool lands loose
/// beside it, so the pool album keeps one folder.
#[tokio::test]
async fn a_member_download_of_a_new_disc_lands_loose_beside_the_pools_album() {
    let world = disc_world();
    let pool = world.pool.pool_root_path();
    wall_track(
        &format!("{pool}/Pink Floyd/The Wall/01 - In the Flesh.mp3"),
        "In the Flesh",
        1,
    );
    let hey_you = Song {
        title: "Hey You".into(),
        artist: "Pink Floyd".into(),
        album: "The Wall".into(),
        track: Some(1),
        disc_number: Some(2),
        total_discs: Some(2),
        external_provider: Some("test".into()),
        external_id: Some("5".into()),
        ..Default::default()
    };
    let family = family_with(world, &[("5", hey_you)], DownloadServices::default());
    family.lands("mp3", false);

    let path = family.get("5", for_members(&["alex"])).await.expect("landed");

    assert_eq!(path, format!("{pool}/Pink Floyd/The Wall/01 - Hey You.mp3"));
    assert!(Path::new(&format!("{pool}/Pink Floyd/The Wall/01 - In the Flesh.mp3")).is_file());
    assert!(
        !Path::new(&format!("{pool}/Pink Floyd/The Wall/Disc 2")).exists(),
        "no disc folder"
    );
}

#[tokio::test]
async fn personal_replacement_never_writes_family_pool_json_and_scans_personal_library() {
    use octo_media::tags::KeptIdentity;

    use crate::services::family::family_pool_store::FamilyPoolStore;
    use crate::services::family::pool::{FamilyPool, PoolParts, PoolTiming};
    use crate::services::library::{EditScope, ReplacementHandoff};

    let world = World::new(None);
    let pool_json = world.dir.path().join("family-pool.json");
    let pool_store = Arc::new(FamilyPoolStore::new(Some(&pool_json)));
    let shared_music = world.music();
    let disk_pool = FamilyPool::with_timing(
        PoolParts {
            settings: world.settings.clone(),
            store: Arc::clone(&pool_store),
            family: world.family.clone(),
            index: world.index.clone(),
            library: world.library.clone(),
            playlists: world.playlists.clone(),
            stars: world.stars.clone(),
            shared_root: Box::new(move || shared_music.clone()),
        },
        PoolTiming {
            poll: std::time::Duration::from_millis(20),
            max_wait: std::time::Duration::from_millis(600),
        },
    );
    disk_pool.mark_pool_root().expect("pool marker");

    let alex_root = format!("{}/alex", world.members());
    let original_path = format!("{alex_root}/Artist/Album/01 - Song 1.flac");
    std::fs::create_dir_all(Path::new(&original_path).parent().expect("parent")).expect("mkdir");
    std::fs::write(&original_path, crate::services::test_support::flac()).expect("write original");

    let family = family_with(
        world,
        &[("1", song("1"))],
        DownloadServices {
            family: Some(disk_pool.clone() as Arc<dyn FamilyPlacement>),
            ..Default::default()
        },
    );
    family.lands("flac", false);

    let orig_for_admit = original_path.clone();
    let handoff = Arc::new(
        ReplacementHandoff::new(
            original_path.clone(),
            KeptIdentity {
                title: "Song 1".into(),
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
            Arc::new(move |_| {
                let path = orig_for_admit.clone();
                Box::pin(async move {
                    let _ = std::fs::remove_file(&path);
                    None
                })
            }),
            None,
        )
        .with_edit_scope(EditScope::PersonalOnly {
            user: "alex".into(),
            library_id: 3,
            root: alex_root.clone(),
        }),
    );

    let landed = family
        .service
        .execute_acquisition_to(
            "test",
            "1",
            false,
            true,
            None,
            &CancellationToken::new(),
            Some(vec!["alex".into()]),
            false,
            Some(Arc::clone(&handoff)),
            for_members(&["alex"]),
        )
        .await
        .expect("personal replacement landed");

    assert_eq!(landed, original_path);
    assert!(Path::new(&landed).is_file());
    assert!(
        pool_store.list().is_empty(),
        "personal replacement must never write into FamilyPoolStore"
    );
    assert!(
        FamilyPoolStore::new(Some(&pool_json)).list().is_empty(),
        "personal replacement must never write into family-pool.json"
    );
    assert!(
        crate::services::family::test_support::eventually(|| family.world.library.targeted() == [3]).await,
        "personal replacement must trigger personal library scan"
    );
    assert_eq!(
        family.world.library.full_scans(),
        0,
        "personal replacement must not trigger shared full library scan"
    );
}
