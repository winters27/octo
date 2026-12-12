//! Hearts and plays for family members: whose library a song counts as already in, where a
//! member's chain sends the file, and which plays keep a copy.

use std::sync::Arc;
use std::time::Duration;

use chrono::TimeZone;
use futures::FutureExt;
use octo_core::family::abilities::Preset;
use octo_core::models::domain::{Album, Song};
use octo_core::settings::{HeartDownloadSource, HeartDownloadStep};
use serde_json::json;

use super::*;
use crate::services::common::album_heart_store::{AlbumHeart, AlbumHeartStore};
use crate::services::common::test_fakes::{FakeDownloads, FakeLidarr, FakeMetadata, until};
use crate::services::common::{AcquisitionPlace, AcquisitionRequest};
use crate::services::family::library_index::ScopeResolver;
use crate::services::family::test_support::{
    World, eventually, member, navidrome_with_songs, song_row, write_file,
};
use crate::services::family::{LibraryWriteGate, PersonalLibrary};
use crate::services::library::LibraryOwnership;
use crate::services::library::library_ownership::{Candidate, search_from};
use crate::services::soulseek::soulseek_link::SoulseekServerReading;

fn step(source: HeartDownloadSource) -> HeartDownloadStep {
    HeartDownloadStep {
        source,
        song_enabled: Some(true),
        album_enabled: Some(true),
        ..Default::default()
    }
}

/// The world's settings with these heart sources, download on play, and the owned check on.
fn configure(world: &World, sources: &[HeartDownloadSource], download_on_play: bool) {
    let mut settings = world.settings.current().as_ref().clone();
    settings.subsonic.heart_download_sources = sources.iter().map(|s| step(*s)).collect();
    settings.subsonic.download_on_play = download_on_play;
    settings.subsonic.skip_owned_songs = true;
    world.settings.set(settings);
}

struct Chain {
    world: World,
    metadata: Arc<FakeMetadata>,
    queue: Arc<TrackAcquisitionQueue>,
    lidarr: Arc<FakeLidarr>,
    coordinator: Arc<HeartAcquisitionCoordinator>,
    downloads: Arc<FakeDownloads>,
}

/// A coordinator over the world. The library holds "Song 1" by Artist only in Alex's own
/// library (the file `<members>/alex/Artist/Album/1.flac`).
fn chain(world: World) -> Chain {
    chain_tracked(world, None)
}

/// [`chain`] with the downloads tracker the coordinator closes its rows on.
fn chain_tracked(world: World, tracker: Option<Arc<AcquisitionTracker>>) -> Chain {
    let metadata = Arc::new(FakeMetadata::default());
    metadata.songs.lock().insert(
        ("test".into(), "1".into()),
        Song {
            title: "Song 1".into(),
            artist: "Artist".into(),
            album: "Album".into(),
            duration: Some(200),
            ..Default::default()
        },
    );
    let alex_copy = format!("{}/alex/Artist/Album/1.flac", world.members());
    write_file(&alex_copy, 10);
    let ownership = LibraryOwnership::new(world.settings.clone(), None, world.library.clone());
    ownership.set_search(search_from(Some(vec![Candidate {
        id: "alex-1".into(),
        artist: "Artist".into(),
        title: "Song 1".into(),
        album: Some("Album".into()),
        duration: Some(200),
        suffix: "flac".into(),
        bit_rate: 900,
        isrcs: Vec::new(),
        musicbrainz_id: None,
    }])));
    ownership.set_resolve(Arc::new(move |_| {
        let path = alex_copy.clone();
        async move { Ok(Some(path)) }.boxed()
    }));
    ownership.set_scope(ScopeResolver::new(
        world.settings.clone(),
        world.family.clone(),
        world.index.clone(),
    ));
    let owned = Arc::new(HeartOwnership::new(
        Arc::new(ownership),
        metadata.clone(),
        world.settings.clone(),
        None,
        None,
    ));
    let queue = Arc::new(TrackAcquisitionQueue::new());
    let lidarr = Arc::new(FakeLidarr::default().tracks(|_, _, _| Ok(true)));
    let downloads = Arc::new(FakeDownloads::default());
    let coordinator = HeartAcquisitionCoordinator::new(
        world.settings.clone(),
        queue.clone(),
        downloads.clone(),
        lidarr.clone(),
        HeartCoordinatorExtras {
            owned: Some(owned),
            tracker,
            ..Default::default()
        },
    );
    let personal = Arc::new(PersonalLibrary::new(
        world.settings.clone(),
        world.family.clone(),
        world.index.clone(),
        world.pool.clone(),
    ));
    coordinator.use_family(FamilyHooks {
        gate: Arc::new(LibraryWriteGate::new(
            world.settings.clone(),
            world.family.clone(),
            personal,
        )),
        pool: world.pool.clone(),
        metadata: metadata.clone(),
    });
    Chain {
        world,
        metadata,
        queue,
        lidarr,
        coordinator,
        downloads,
    }
}

/// The next queued request, or `None` within 300 ms.
async fn next_queued(queue: &TrackAcquisitionQueue) -> Option<Arc<AcquisitionRequest>> {
    tokio::time::timeout(
        Duration::from_millis(300),
        queue.dequeue(&CancellationToken::new()),
    )
    .await
    .ok()
    .flatten()
}

#[tokio::test]
async fn owner_heart_downloads_even_if_a_member_owns_it() {
    let world = World::new(None);
    configure(&world, &[HeartDownloadSource::YouTube], false);
    let chain = chain(world);
    let coordinator = chain.coordinator.clone();
    let running = tokio::spawn(async move {
        coordinator
            .acquire_track_outcome(
                "test",
                "1",
                Some("winters"),
                None,
                &AcquisitionTarget::Shared,
                AcquisitionOrigin::Heart,
            )
            .await
    });
    let request = next_queued(&chain.queue)
        .await
        .expect("queued: Alex's copy is not the library's");
    assert_eq!(
        request.place(),
        AcquisitionPlace {
            origin: Some(AcquisitionOrigin::Heart),
            ..Default::default()
        },
        "into the shared library"
    );
    request.completion.try_set_result("/music/Artist/Album/1.flac");
    let outcome = running.await.expect("joins").expect("ran");
    assert_eq!(outcome, TrackOutcome::Landed("/music/Artist/Album/1.flac".into()));
}

#[tokio::test]
async fn a_member_heart_counts_their_own_copy_and_never_anothers() {
    let world = World::new(None);
    configure(&world, &[HeartDownloadSource::YouTube], false);
    let chain = chain(world);
    let alex = chain
        .coordinator
        .acquire_track_outcome(
            "test",
            "1",
            Some("alex"),
            None,
            &AcquisitionTarget::Member("alex".into()),
            AcquisitionOrigin::Heart,
        )
        .await
        .expect("ran");
    assert_eq!(alex, TrackOutcome::AlreadyThere);
    assert!(next_queued(&chain.queue).await.is_none());

    // Sam cannot see Alex's library: their heart downloads, into the pool, for them.
    let coordinator = chain.coordinator.clone();
    tokio::spawn(async move {
        coordinator
            .acquire_track_outcome(
                "test",
                "1",
                Some("sam"),
                None,
                &AcquisitionTarget::Member("sam".into()),
                AcquisitionOrigin::Heart,
            )
            .await
    });
    let request = next_queued(&chain.queue).await.expect("queued");
    assert_eq!(request.pool_destination(), Some(vec!["sam".to_string()]));
}

/// Alex's heart of a song finds his own copy, and the row is closed on it as the app wires it: a
/// want closes on a library only when its person sees it. Sam, who sees the shared library 2
/// only, has a want of the song open, and it stays open.
#[tokio::test]
async fn a_row_closed_on_an_owned_copy_lands_only_the_wants_that_see_it() {
    let world = World::new(None);
    configure(&world, &[HeartDownloadSource::YouTube], false);
    let mut sam = member("sam", Preset::Listener, 4);
    sam.shared_libraries = crate::services::family::SharedLibraries::Ids(vec![2]);
    world.family.upsert_member(sam);
    let navidrome = navidrome_with_songs(json!([song_row(
        "alex-1",
        3,
        &format!("{}/alex", world.members()),
        "Artist/Album/1.flac",
        10
    )]))
    .await;
    world.point_at(&navidrome.uri());
    world.index.refresh().await.expect("read");
    let tracker = Arc::new(AcquisitionTracker::new(None, octo_core::common::Clock::system()));
    tracker.use_visibility(crate::services::common::member_visibility(world.pool.clone()));
    let chain = chain_tracked(world, Some(tracker.clone()));
    for user in ["alex", "sam"] {
        tracker.begin(
            "test",
            "1",
            Some("1"),
            Some(user),
            Some("Artist"),
            Some("Song 1"),
            None,
        );
    }

    let outcome = chain
        .coordinator
        .acquire_track_outcome(
            "test",
            "1",
            Some("alex"),
            None,
            &AcquisitionTarget::Member("alex".into()),
            AcquisitionOrigin::Heart,
        )
        .await
        .expect("ran");
    assert_eq!(outcome, TrackOutcome::AlreadyThere);

    until(|| tracker.open_wants("test", "1") == ["sam"]).await;
    assert_ne!(tracker.state_of("test", "1"), Some(AcquisitionState::Done));
}

#[tokio::test]
async fn member_chain_skips_lidarr() {
    let world = World::new(None);
    configure(
        &world,
        &[HeartDownloadSource::Lidarr, HeartDownloadSource::YouTube],
        false,
    );
    let chain = chain(world);
    let coordinator = chain.coordinator.clone();
    tokio::spawn(async move {
        coordinator
            .acquire_track_outcome(
                "test",
                "2",
                Some("sam"),
                None,
                &AcquisitionTarget::Member("sam".into()),
                AcquisitionOrigin::Heart,
            )
            .await
    });
    let request = next_queued(&chain.queue).await.expect("queued");
    assert_eq!(request.source_override, Some(DownloadSource::YouTube));
    assert_eq!(chain.lidarr.calls(), 0, "Lidarr fills the shared library only");

    // The owner's chain still starts with Lidarr.
    chain
        .coordinator
        .acquire_track_outcome(
            "test",
            "3",
            Some("winters"),
            None,
            &AcquisitionTarget::Shared,
            AcquisitionOrigin::Heart,
        )
        .await
        .expect("ran");
    assert_eq!(chain.lidarr.calls(), 1);
}

#[tokio::test]
async fn plays_keep_a_copy_only_for_those_who_add_at_once() {
    let world = World::new(None);
    configure(&world, &[HeartDownloadSource::YouTube], true);
    let chain = chain(world);

    chain
        .coordinator
        .queue_play("test", "9", Some("sam"), None, Some("sam"));
    assert!(
        next_queued(&chain.queue).await.is_none(),
        "a listener's play keeps no copy"
    );

    chain
        .coordinator
        .queue_play("test", "9", Some("alex"), None, Some("alex"));
    let alex = next_queued(&chain.queue).await.expect("queued");
    assert_eq!(alex.pool_destination(), Some(vec!["alex".to_string()]));

    chain
        .coordinator
        .queue_play("test", "8", Some("winters"), None, Some("winters"));
    let owner = next_queued(&chain.queue).await.expect("queued");
    assert_eq!(
        owner.place(),
        AcquisitionPlace {
            origin: Some(AcquisitionOrigin::Play),
            ..Default::default()
        }
    );
}

#[tokio::test]
async fn import_songs_go_where_the_member_may_add_them() {
    let world = World::new(None);
    configure(&world, &[HeartDownloadSource::YouTube], false);
    let mut pat = member("pat", Preset::Listener, 6);
    pat.edits.insert("AddToLibrary".into(), json!("SaveOnly"));
    world.family.upsert_member(pat);
    let mut full = member("max", Preset::Member, 7);
    full.edits.insert("StorageLimitGb".into(), json!(1));
    world.family.upsert_member(full);
    world
        .index
        .note_placed(7, &format!("{}/max/A/B/c.flac", world.members()), 2_000_000_000);
    let chain = chain(world);
    let coordinator = &chain.coordinator;
    assert_eq!(
        coordinator.import_target("winters"),
        Ok(AcquisitionTarget::Shared)
    );
    assert_eq!(
        coordinator.import_target("alex"),
        Ok(AcquisitionTarget::Member("alex".into()))
    );
    assert_eq!(
        coordinator.import_target("sam"),
        Ok(AcquisitionTarget::Member("sam".into()))
    );
    assert_eq!(
        coordinator.import_target("pat"),
        Err(crate::services::family::library_write_gate::SAVE_ONLY_MESSAGE.to_string())
    );
    assert_eq!(
        coordinator.import_target("max"),
        Err("Your library is full (2.0 of 1 GB)".to_string())
    );
    drop(chain.world);
}

#[tokio::test]
async fn family_off_plays_and_hearts_as_always() {
    let world = World::with_family(None, false);
    // Nobody has a library of their own: Family was never used here.
    world.family.remove_member("alex");
    world.family.remove_member("sam");
    configure(&world, &[HeartDownloadSource::YouTube], true);
    let chain = chain(world);
    chain
        .coordinator
        .queue_play("test", "9", Some("sam"), None, Some("sam"));
    let request = next_queued(&chain.queue).await.expect("queued");
    assert_eq!(
        request.place(),
        AcquisitionPlace {
            origin: Some(AcquisitionOrigin::Play),
            ..Default::default()
        }
    );
    // The file under the members folder is just the library's.
    let owner = chain
        .coordinator
        .acquire_track_outcome(
            "test",
            "1",
            Some("winters"),
            None,
            &AcquisitionTarget::Shared,
            AcquisitionOrigin::Heart,
        )
        .await
        .expect("ran");
    assert_eq!(owner, TrackOutcome::AlreadyThere);
}

#[tokio::test]
async fn family_turned_off_never_counts_a_members_own_copy_as_the_librarys() {
    let world = World::with_family(None, false);
    configure(&world, &[HeartDownloadSource::YouTube], true);
    let chain = chain(world);
    let coordinator = chain.coordinator.clone();
    let owner = tokio::spawn(async move {
        coordinator
            .acquire_track_outcome(
                "test",
                "1",
                Some("winters"),
                None,
                &AcquisitionTarget::Shared,
                AcquisitionOrigin::Heart,
            )
            .await
    });
    // Alex's library is still there, so the shared library does not have the song: it is fetched.
    let request = next_queued(&chain.queue).await.expect("queued");
    assert_eq!(request.external_id, "1");
    assert_eq!(
        request.place(),
        AcquisitionPlace {
            origin: Some(AcquisitionOrigin::Heart),
            ..Default::default()
        }
    );
    owner.abort();
}

/// A member who hearts one song of an album gets the whole album into their own library, but
/// only the song they hearted is starred for them. A heart on the album stars every song.
#[tokio::test]
async fn a_members_song_heart_brings_its_album_without_starring_its_songs() {
    let world = World::new(None);
    configure(&world, &[HeartDownloadSource::YouTube], false);
    let members = world.members();
    let alex = format!("{members}/alex");
    let navidrome = navidrome_with_songs(json!([
        song_row("alex-2", 3, &alex, "Artist/Album/2.flac", 10),
        song_row("alex-3", 3, &alex, "Artist/Album/3.flac", 10),
    ]))
    .await;
    world.point_at(&navidrome.uri());
    world.index.refresh().await.expect("read");
    let chain = chain(world);
    let song = |id: &str| Song {
        title: format!("Song {id}"),
        artist: "Artist".into(),
        album: "Album".into(),
        external_provider: Some("test".into()),
        external_id: Some(id.into()),
        ..Default::default()
    };
    chain.metadata.albums.lock().insert(
        ("test".into(), "album-1".into()),
        Album {
            id: "album-1".into(),
            title: "Album".into(),
            artist: "Artist".into(),
            songs: vec![song("2"), song("3")],
            ..Default::default()
        },
    );
    let land = |expected: &'static str| {
        let queue = chain.queue.clone();
        let path = format!("{alex}/Artist/Album/{expected}.flac");
        async move {
            let request = next_queued(&queue).await.expect("queued");
            assert_eq!(request.external_id, expected);
            assert_eq!(request.pool_destination(), Some(vec!["alex".to_string()]));
            queue.release(&request);
            request.completion.try_set_result(path);
        }
    };

    chain.coordinator.queue_tracks_then_album_for(
        &[("test".to_string(), "9".to_string())],
        "test",
        "album-1",
        Some("alex"),
        Some("alex"),
        AcquisitionTarget::Member("alex".into()),
    );
    // The hearted song first, then the album's songs one by one.
    land("9").await;
    land("2").await;
    land("3").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        chain.world.stars.asked.lock().is_empty(),
        "the album's songs are not starred for a song heart"
    );

    chain.coordinator.queue_album_for(
        "test",
        "album-1",
        Some("alex"),
        AcquisitionTarget::Member("alex".into()),
    );
    land("2").await;
    land("3").await;
    let stars = chain.world.stars.clone();
    assert!(
        eventually(|| {
            let asked = stars.asked.lock();
            asked.contains(&("alex".into(), "alex-2".into()))
                && asked.contains(&("alex".into(), "alex-3".into()))
        })
        .await,
        "an album heart stars every song"
    );
}

/// A member who takes their heart of an album back while its first song is fetched keeps that song
/// and gets no other.
#[tokio::test]
async fn a_members_album_taken_back_fetches_no_song_after_the_one_running() {
    let world = World::new(None);
    configure(&world, &[HeartDownloadSource::YouTube], false);
    let alex = format!("{}/alex", world.members());
    let chain = chain(world);
    let song = |id: &str| Song {
        title: format!("Song {id}"),
        artist: "Artist".into(),
        album: "Album".into(),
        external_provider: Some("test".into()),
        external_id: Some(id.into()),
        ..Default::default()
    };
    chain.metadata.albums.lock().insert(
        ("test".into(), "album-1".into()),
        Album {
            id: "album-1".into(),
            title: "Album".into(),
            artist: "Artist".into(),
            songs: vec![song("2"), song("3")],
            ..Default::default()
        },
    );
    let coordinator = chain.coordinator.clone();
    let walk = tokio::spawn(async move {
        coordinator
            .acquire_album_for_member(
                "test",
                "album-1",
                Some("alex"),
                "alex",
                false,
                AcquisitionOrigin::AlbumHeart,
            )
            .await
    });
    let stop = CancellationToken::new();
    let (queue, coordinator, token) = (chain.queue.clone(), chain.coordinator.clone(), stop.clone());
    let fetched = tokio::spawn(async move {
        let mut ids = Vec::new();
        while let Some(request) = queue.dequeue(&token).await {
            ids.push(request.external_id.clone());
            coordinator.leave_album_holds("test", "album-1", "Alex");
            queue.release(&request);
            request
                .completion
                .try_set_result(format!("{alex}/Artist/Album/{}.flac", request.external_id));
        }
        ids
    });

    let landed = tokio::time::timeout(Duration::from_secs(20), walk)
        .await
        .expect("the album's chain ends")
        .expect("no panic");
    stop.cancel();

    assert_eq!(fetched.await.expect("no panic"), ["2"]);
    assert_eq!(landed.len(), 1, "{landed:?}");
}

/// Gates that are ready, and pass a file that landed with nobody judging it for them.
struct PassingLanded;

#[async_trait]
impl HeartGates for PassingLanded {
    async fn build(&self, _: &str, _: &str, holder: &Holder, origin: AcquisitionOrigin) -> GateStart {
        GateStart::Ready(HeartGate {
            user: holder.user.clone(),
            origin,
            r: None,
            heard: None,
            heard_seconds: None,
            expected_seconds: octo_core::fingerprint::heart_gate::ExpectedSeconds::NotComputed,
            legacy_heard_seconds: None,
            keyless_clip: octo_core::fingerprint::keyless::KeylessClip::NotAsked,
            reading: HeardReading::NotHeard,
        })
    }

    async fn judge_landed(&self, _: &str, _: LabelSource, _: &str, gates: &[HeartGate]) -> Vec<GateVerdict> {
        gates
            .iter()
            .map(|_| GateVerdict::Accept {
                by: Acceptance::Sound,
                tags: octo_core::fingerprint::heart_gate::TagClaim::AsHeard,
            })
            .collect()
    }
}

/// A member's heart whose file landed with nobody judging it for them has it judged by their own
/// gate, and a pass links it into their own library, as the worker links a member whose gate
/// passed it: their row's Done means the file is theirs.
#[tokio::test]
async fn a_members_late_judged_landed_file_is_linked_into_their_own_library() {
    let world = World::new(None);
    configure(&world, &[HeartDownloadSource::YouTube], false);
    let chain = chain(world);
    let coordinator = HeartAcquisitionCoordinator::new(
        chain.world.settings.clone(),
        chain.queue.clone(),
        Arc::new(FakeDownloads::default()),
        chain.lidarr.clone(),
        HeartCoordinatorExtras {
            gates: Some(Arc::new(PassingLanded)),
            ..Default::default()
        },
    );
    coordinator.use_family(chain.coordinator.family.get().expect("family").clone());
    let pooled = chain.world.pool_file("Artist/Album/Song 1.flac", 10);
    chain
        .world
        .pool
        .record(crate::services::family::family_pool_store::PoolFile {
            path: pooled.clone(),
            size: 10,
            format: "flac".into(),
            outside_ids: vec!["test:1".into()],
            isrc: None,
            title: "Song 1".into(),
            artist: "Artist".into(),
            album: "Album".into(),
            refs: vec!["alex".into()],
            transcoded_from: None,
            copied_for: Vec::new(),
        });
    let queue = chain.queue.clone();
    let landed = pooled.clone();
    tokio::spawn(async move {
        // The file lands with nothing judged for sam, and nobody links it for her.
        let request = next_queued(&queue).await.expect("queued");
        queue.release(&request);
        request.completion.try_set_result(landed);
    });

    let outcome = coordinator
        .acquire_track_outcome(
            "test",
            "1",
            Some("sam"),
            None,
            &AcquisitionTarget::Member("sam".into()),
            AcquisitionOrigin::Heart,
        )
        .await
        .expect("ran");

    assert_eq!(outcome, TrackOutcome::Landed(pooled.clone()));
    let link = chain.world.pool.link_path(&pooled, "sam").expect("a link path");
    assert!(
        std::fs::symlink_metadata(&link).is_ok(),
        "sam's own library has the file: {link}"
    );
}

#[tokio::test]
async fn music_that_goes_to_shared_lands_there_and_an_approved_song_never_waits_on_lidarr() {
    let world = World::new(None);
    configure(
        &world,
        &[HeartDownloadSource::Lidarr, HeartDownloadSource::YouTube],
        true,
    );
    for (name, preset, library) in [("ben", Preset::Member, 8), ("ria", Preset::Listener, 9)] {
        let mut shared = member(name, preset, library);
        shared.edits.insert("MusicGoesTo".into(), json!("Shared"));
        world.family.upsert_member(shared);
    }
    let chain = chain(world);
    let coordinator = chain.coordinator.clone();
    assert_eq!(coordinator.request_target("ben"), AcquisitionTarget::Shared);
    assert_eq!(coordinator.request_target("ria"), AcquisitionTarget::Shared);
    assert_eq!(
        coordinator.request_target("alex"),
        AcquisitionTarget::Member("alex".into())
    );
    assert_eq!(coordinator.import_target("ben"), Ok(AcquisitionTarget::Shared));
    assert_eq!(coordinator.import_target("ria"), Ok(AcquisitionTarget::Shared));
    assert_eq!(
        coordinator.import_target("alex"),
        Ok(AcquisitionTarget::Member("alex".into()))
    );

    // An approved song waits for its file, which Lidarr never hands back.
    let waiting = coordinator.clone();
    let asked = tokio::spawn(async move {
        waiting
            .acquire_track_waiting(
                "test",
                "7",
                Some("ria"),
                None,
                &AcquisitionTarget::Shared,
                AcquisitionOrigin::Request,
            )
            .await
    });
    let request = next_queued(&chain.queue).await.expect("queued");
    assert_eq!(
        request.source_override,
        Some(octo_core::settings::DownloadSource::YouTube)
    );
    assert_eq!(request.pool_destination(), None, "the shared library");
    assert_eq!(chain.lidarr.calls(), 0);
    asked.abort();

    // Ben's play keeps its copy in the shared library.
    coordinator.queue_play("test", "6", Some("ben"), None, Some("ben"));
    let played = next_queued(&chain.queue).await.expect("queued");
    assert_eq!(played.pool_destination(), None);
}

#[tokio::test]
async fn a_dropped_album_run_lets_go_of_its_listing() {
    let world = World::new(None);
    configure(&world, &[HeartDownloadSource::YouTube], false);
    let chain = chain(world);
    let song = |id: &str| Song {
        title: format!("Song {id}"),
        artist: "Artist".into(),
        album: "Album".into(),
        external_provider: Some("test".into()),
        external_id: Some(id.into()),
        ..Default::default()
    };
    chain.metadata.albums.lock().insert(
        ("test".into(), "album-1".into()),
        Album {
            id: "album-1".into(),
            title: "Album".into(),
            artist: "Artist".into(),
            songs: vec![song("2"), song("3")],
            ..Default::default()
        },
    );
    let coordinator = chain.coordinator.clone();
    let run = tokio::spawn(async move {
        coordinator
            .acquire_album_for_member(
                "test",
                "album-1",
                Some("alex"),
                "alex",
                false,
                AcquisitionOrigin::AlbumHeart,
            )
            .await
    });
    // The first song's chain waits on its request, which nothing finishes.
    let first = next_queued(&chain.queue).await.expect("queued");
    assert_eq!(first.external_id, "2");
    assert_eq!(*chain.downloads.listings.lock(), ["hold 1 album-1"]);

    run.abort();
    assert!(run.await.expect_err("aborted").is_cancelled());

    assert_eq!(
        *chain.downloads.listings.lock(),
        ["hold 1 album-1", "let go 1"],
        "the dropped run let go of its listing"
    );
}

// ---- Held and resumed hearts: whose library each person's music goes to ----------------------

/// A verdict that passes a file.
fn passes() -> GateVerdict {
    GateVerdict::Accept {
        by: Acceptance::Sound,
        tags: octo_core::fingerprint::heart_gate::TagClaim::AsHeard,
    }
}

/// Gates that are ready for everyone and pass every file, a held album track's or a landed one.
struct PassingAll;

#[async_trait]
impl HeartGates for PassingAll {
    async fn build(&self, provider: &str, id: &str, holder: &Holder, origin: AcquisitionOrigin) -> GateStart {
        PassingLanded.build(provider, id, holder, origin).await
    }

    async fn judge_held(&self, _: &str, _: LabelSource, _: &str, gates: &[HeartGate]) -> Vec<GateVerdict> {
        gates.iter().map(|_| passes()).collect()
    }

    async fn judge_landed(&self, _: &str, _: LabelSource, _: &str, gates: &[HeartGate]) -> Vec<GateVerdict> {
        gates.iter().map(|_| passes()).collect()
    }
}

/// [`chain`]'s coordinator with holds, rows and gates of its own.
struct Held {
    chain: Chain,
    coordinator: Arc<HeartAcquisitionCoordinator>,
    holds: Arc<SoulseekHoldStore>,
    tracker: Arc<AcquisitionTracker>,
}

fn held_chain(world: World) -> Held {
    held_chain_with(
        world,
        Arc::new(SoulseekHoldStore::new(None::<std::path::PathBuf>)),
        None,
    )
}

/// [`held_chain`] over `holds` and, when given, a Soulseek link.
fn held_chain_with(
    world: World,
    holds: Arc<SoulseekHoldStore>,
    soulseek: Option<Arc<dyn ISoulseekLink>>,
) -> Held {
    let chain = chain(world);
    let tracker = Arc::new(AcquisitionTracker::new(None, octo_core::common::Clock::system()));
    let coordinator = HeartAcquisitionCoordinator::new(
        chain.world.settings.clone(),
        chain.queue.clone(),
        chain.downloads.clone(),
        chain.lidarr.clone(),
        HeartCoordinatorExtras {
            tracker: Some(tracker.clone()),
            holds: Some(holds.clone()),
            gates: Some(Arc::new(PassingAll)),
            soulseek,
            ..Default::default()
        },
    );
    coordinator.use_family(chain.coordinator.family.get().expect("family").clone());
    Held {
        chain,
        coordinator,
        holds,
        tracker,
    }
}

/// Max, a member whose own library is full, and Pat, who only saves songs.
fn full_and_save_only(world: &World) {
    let mut full = member("max", Preset::Member, 7);
    full.edits.insert("StorageLimitGb".into(), json!(1));
    world.family.upsert_member(full);
    world
        .index
        .note_placed(7, &format!("{}/max/A/B/c.flac", world.members()), 2_000_000_000);
    let mut pat = member("pat", Preset::Listener, 6);
    pat.edits.insert("AddToLibrary".into(), json!("SaveOnly"));
    world.family.upsert_member(pat);
}

/// The line of a hold place Pat's music waits in.
const PAT_WAITS: &str = "Octo is waiting until adding songs is turned on for this account";

/// A hold of `kind` for `id`, waiting for `waiting` (None: a Soulseek outage), with `users` in it.
fn hold_of(kind: HeldKind, id: &str, waiting: Option<WaitingFor>, users: &[&str]) -> HeldAcquisition {
    HeldAcquisition {
        kind,
        provider: "test".into(),
        external_id: id.into(),
        requested_by: users.first().map(|user| user.to_string()),
        held_since_utc: Utc::now(),
        origin: Some(match kind {
            HeldKind::Track => AcquisitionOrigin::Heart,
            HeldKind::Album => AcquisitionOrigin::AlbumHeart,
        }),
        waiting_for: waiting,
        holders: users
            .iter()
            .map(|user| Holder {
                user: user.to_string(),
                ..Default::default()
            })
            .collect(),
        line: waiting.map(|waiting| format!("Waiting for {}", waiting.name())),
        ..Default::default()
    }
}

/// The album `id` of the songs `songs`, as the catalog lists it.
fn list_album(metadata: &FakeMetadata, id: &str, songs: &[&str]) {
    metadata.albums.lock().insert(
        ("test".into(), id.into()),
        Album {
            id: id.into(),
            title: format!("Album {id}"),
            artist: "Artist".into(),
            songs: songs
                .iter()
                .map(|song| Song {
                    title: format!("Song {song}"),
                    artist: "Artist".into(),
                    album: format!("Album {id}"),
                    external_provider: Some("test".into()),
                    external_id: Some(song.to_string()),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        },
    );
}

/// The next request the queue hands out, let go of its place so the next of its song runs.
async fn handed_out(queue: &TrackAcquisitionQueue) -> Arc<AcquisitionRequest> {
    let request = tokio::time::timeout(Duration::from_secs(10), queue.dequeue(&CancellationToken::new()))
        .await
        .expect("a request is queued")
        .expect("a request");
    queue.release(&request);
    request
}

/// Lands `request` at `path`, every gate on it passing the file.
fn land(request: &AcquisitionRequest, path: &str) {
    for gate in request.gates() {
        request.completion.ledger().record(
            &gate.user,
            gate.origin,
            crate::services::common::GateOutcome::Accepted,
        );
    }
    request.completion.try_set_result(path);
}

/// A member whose own library is full gets the music they waited for in their own library, at
/// every place a held or resumed heart of theirs runs again: a song or an album held for a
/// Soulseek outage when Octo restarted, a song's hold run as one, run per person, a hearted
/// album's own hold, and a held album track whose file lands.
#[tokio::test]
async fn a_full_members_held_music_lands_in_their_own_library_wherever_it_runs_again() {
    let world = World::new(None);
    configure(&world, &[HeartDownloadSource::YouTube], false);
    full_and_save_only(&world);
    let held = held_chain(world);
    list_album(&held.chain.metadata, "al-1", &["a1", "a2"]);
    list_album(&held.chain.metadata, "al-2", &["b1", "b2"]);
    let max = Some(vec!["max".to_string()]);
    let queue = &held.chain.queue;

    held.coordinator
        .resume_track(hold_of(HeldKind::Track, "s1", None, &["max"]), Vec::new());
    assert_eq!(
        handed_out(queue).await.pool_destination(),
        max,
        "an outage's song"
    );

    held.coordinator
        .resume_album(hold_of(HeldKind::Album, "al-2", None, &["max"]));
    let request = handed_out(queue).await;
    assert_eq!(request.external_id, "b1");
    assert_eq!(request.pool_destination(), max, "an outage's album");

    let song = held.holds.hold(hold_of(
        HeldKind::Track,
        "s2",
        Some(WaitingFor::MusicBrainz),
        &["max"],
    ));
    held.coordinator.resume_held(&song.key());
    assert_eq!(handed_out(queue).await.pool_destination(), max, "a song's hold");

    let shared = held.holds.hold(hold_of(
        HeldKind::Track,
        "s3",
        Some(WaitingFor::MusicBrainz),
        &["max", "winters"],
    ));
    held.coordinator.resume_held(&shared.key());
    let mut places = vec![
        handed_out(queue).await.pool_destination(),
        handed_out(queue).await.pool_destination(),
    ];
    places.sort();
    assert_eq!(places, [None, max.clone()], "a song's hold run per person");

    let album = held.holds.hold(hold_of(
        HeldKind::Album,
        "al-1",
        Some(WaitingFor::MusicBrainz),
        &["max"],
    ));
    held.coordinator.resume_held(&album.key());
    let request = handed_out(queue).await;
    assert_eq!(request.external_id, "a1");
    assert_eq!(request.pool_destination(), max, "a hearted album's own hold");

    let file = format!("{}/held/t1.flac", held.chain.world.music());
    write_file(&file, 10);
    let mut track = hold_of(HeldKind::Track, "t1", Some(WaitingFor::NotYetProven), &["max"]);
    track.origin = Some(AcquisitionOrigin::AlbumHeart);
    track.held_files = vec![file.clone()];
    track.album_track = Some(HeldAlbumTrack {
        album_key: "test:al-9".into(),
        song_ids: vec!["t1".into()],
        artist: "Artist".into(),
        title: "Song t1".into(),
        duration_seconds: Some(200),
        r: HeardRecording::default(),
    });
    let track = held.holds.hold(track);
    held.coordinator.resume_held(&track.key());
    let request = handed_out(queue).await;
    assert_eq!(request.place().held_files, [file]);
    assert_eq!(request.pool_destination(), max, "a held album track's file");
}

/// A resumed hold with someone whose music goes to the shared library and a member in it sends
/// each one's music to their own library, and a member who must ask first gets theirs in their own
/// library too.
#[tokio::test]
async fn a_resumed_outage_hold_sends_each_person_to_their_own_library() {
    let world = World::new(None);
    configure(&world, &[HeartDownloadSource::YouTube], false);
    let held = held_chain(world);
    let queue = &held.chain.queue;

    held.coordinator.resume_track(
        hold_of(HeldKind::Track, "s4", None, &["winters", "alex"]),
        Vec::new(),
    );
    let mut places = vec![
        handed_out(queue).await.pool_destination(),
        handed_out(queue).await.pool_destination(),
    ];
    places.sort();
    assert_eq!(places, [None, Some(vec!["alex".to_string()])]);

    held.coordinator
        .resume_track(hold_of(HeldKind::Track, "s5", None, &["sam"]), Vec::new());
    assert_eq!(
        handed_out(queue).await.pool_destination(),
        Some(vec!["sam".to_string()]),
        "a member who must ask first"
    );
}

/// A hold whose person it is requested by has left it runs for the next person left in it, into
/// their library.
#[tokio::test]
async fn a_hold_whose_requester_left_runs_for_the_next_person_in_it() {
    let world = World::new(None);
    configure(&world, &[HeartDownloadSource::YouTube], false);
    let held = held_chain(world);
    let mut record = hold_of(HeldKind::Track, "s6", Some(WaitingFor::MusicBrainz), &["alex"]);
    record.requested_by = Some("gone".into());
    let record = held.holds.hold(record);
    assert_eq!(record.requested_by.as_deref(), Some("gone"));

    held.coordinator.resume_held(&record.key());
    let request = handed_out(&held.chain.queue).await;
    assert_eq!(request.pool_destination(), Some(vec!["alex".to_string()]));
    assert_eq!(request.requested_by(), ["alex"]);
}

/// A family request or an import waiting out a Soulseek outage waits in memory: it files no hold,
/// since each starts again after a restart by its own way. A heart files one.
#[tokio::test]
async fn a_request_or_an_import_waiting_out_a_soulseek_outage_files_no_hold() {
    for origin in [
        AcquisitionOrigin::Request,
        AcquisitionOrigin::Import,
        AcquisitionOrigin::Heart,
    ] {
        let world = World::new(None);
        configure(&world, &[HeartDownloadSource::Soulseek], false);
        let holds = Arc::new(SoulseekHoldStore::new(None::<std::path::PathBuf>));
        let tracker = Arc::new(AcquisitionTracker::new(None, octo_core::common::Clock::system()));
        let coordinator = HeartAcquisitionCoordinator::new(
            world.settings.clone(),
            Arc::new(TrackAcquisitionQueue::new()),
            Arc::new(FakeDownloads::default()),
            Arc::new(FakeLidarr::default()),
            HeartCoordinatorExtras {
                tracker: Some(tracker.clone()),
                holds: Some(holds.clone()),
                soulseek: Some(Arc::new(crate::services::common::test_fakes::OfflineLink)),
                ..Default::default()
            },
        );
        tracker.begin("test", "7", None, Some("alex"), None, None, None);
        let running = coordinator.clone();
        let chain = tokio::spawn(async move {
            running
                .acquire_track_outcome(
                    "test",
                    "7",
                    Some("alex"),
                    None,
                    &AcquisitionTarget::Member("alex".into()),
                    origin,
                )
                .await
        });
        crate::services::common::test_fakes::until(|| {
            tracker
                .note_of("test", "7")
                .is_some_and(|note| note.starts_with("Waiting for Soulseek to come back"))
        })
        .await;
        assert_eq!(
            holds.snapshot().len(),
            usize::from(origin == AcquisitionOrigin::Heart),
            "{origin:?}"
        );
        chain.abort();
    }
}

/// A hearted album's hold with someone whose music may be fetched and someone who only saves
/// songs: the first one's chain runs and they leave the hold; the other runs nothing and stays,
/// the row saying what Octo waits until, the hold still saved.
#[tokio::test]
async fn a_held_album_runs_for_the_allowed_and_keeps_the_place_of_one_who_only_saves() {
    let world = World::new(None);
    configure(&world, &[HeartDownloadSource::YouTube], false);
    full_and_save_only(&world);
    let held = held_chain(world);
    let album = held.holds.hold(hold_of(
        HeldKind::Album,
        "al-3",
        Some(WaitingFor::MusicBrainz),
        &["winters", "pat"],
    ));

    held.coordinator.resume_held(&album.key());
    crate::services::common::test_fakes::until(|| held.coordinator.resuming.lock().is_empty()).await;

    let walked: Vec<Option<Vec<String>>> = held
        .chain
        .downloads
        .album_calls
        .lock()
        .iter()
        .map(|call| call.4.clone())
        .collect();
    assert_eq!(
        walked,
        [Some(vec!["winters".to_string()])],
        "only the owner's chain ran"
    );
    let still = held.holds.get(&album.key()).expect("the hold is still saved");
    let left: Vec<&str> = still.holders.iter().map(|holder| holder.user.as_str()).collect();
    assert_eq!(left, ["pat"]);
    assert_eq!(
        still.line, album.line,
        "the line is the row's, not saved on the hold"
    );
    assert_eq!(held.tracker.note_of("test", "al-3").as_deref(), Some(PAT_WAITS));
    assert!(held.tracker.is_held("test", "al-3"));
}

/// A song's hold with someone whose music may be fetched and someone who only saves songs: one
/// pass lands the first one's file and they leave; the other keeps their place, with the line, and
/// the hold does not run again on its own.
#[tokio::test]
async fn a_refused_holder_keeps_their_place_after_one_pass_and_nothing_runs_again() {
    let world = World::new(None);
    configure(&world, &[HeartDownloadSource::YouTube], false);
    full_and_save_only(&world);
    let held = held_chain(world);
    let song = held.holds.hold(hold_of(
        HeldKind::Track,
        "s8",
        Some(WaitingFor::MusicBrainz),
        &["winters", "pat"],
    ));

    held.coordinator.resume_held(&song.key());
    let request = handed_out(&held.chain.queue).await;
    let gated: Vec<String> = request.gates().into_iter().map(|gate| gate.user).collect();
    assert_eq!(gated, ["winters"]);
    land(&request, "/music/Artist/Album/s8.flac");
    crate::services::common::test_fakes::until(|| held.coordinator.resuming.lock().is_empty()).await;

    let still = held.holds.get(&song.key()).expect("pat stays held");
    let left: Vec<&str> = still.holders.iter().map(|holder| holder.user.as_str()).collect();
    assert_eq!(left, ["pat"]);
    assert_eq!(
        still.line, song.line,
        "the line is the row's, not saved on the hold"
    );
    assert_eq!(held.tracker.note_of("test", "s8").as_deref(), Some(PAT_WAITS));
    assert!(held.coordinator.again.lock().is_empty(), "no run is owed");
}

/// A held album track left with only someone who only saves songs, its file gone: one pass keeps
/// their place, with the line, and does not run the hold again.
#[tokio::test]
async fn a_held_album_track_left_to_one_who_only_saves_is_not_run_again() {
    let (held, track) = an_album_track_left_to_pat_resumed().await;

    let still = held.holds.get(&track.key()).expect("pat stays held");
    let left: Vec<&str> = still.holders.iter().map(|holder| holder.user.as_str()).collect();
    assert_eq!(left, ["pat"]);
    assert!(still.album_track.is_some(), "still the album's held track");
    assert_eq!(
        still.line, track.line,
        "the line is the row's, not saved on the hold"
    );
    assert_eq!(held.tracker.note_of("test", "t2").as_deref(), Some(PAT_WAITS));
    assert!(held.coordinator.again.lock().is_empty(), "no run is owed");
}

/// The same held album track's row logs what Octo waits until once: nothing runs the hold a
/// second time to say it again.
#[tokio::test]
async fn a_held_album_track_left_to_one_who_only_saves_logs_its_wait_once() {
    let (held, _track) = an_album_track_left_to_pat_resumed().await;

    let row = held.tracker.detail("test:t2", None).expect("the row");
    let said: Vec<String> = row
        .events
        .unwrap_or_default()
        .into_iter()
        .map(|event| event.text)
        .filter(|text| text.starts_with("Octo is waiting until"))
        .collect();
    assert_eq!(said.len(), 1, "the row logs the wait line once: {said:?}");
}

/// A held album track whose file is gone, left with only Pat, who only saves songs, resumed once.
async fn an_album_track_left_to_pat_resumed() -> (Held, HeldAcquisition) {
    let world = World::new(None);
    configure(&world, &[HeartDownloadSource::YouTube], false);
    full_and_save_only(&world);
    let held = held_chain(world);
    let mut track = hold_of(HeldKind::Track, "t2", Some(WaitingFor::NotYetProven), &["pat"]);
    track.origin = Some(AcquisitionOrigin::AlbumHeart);
    // A held file stamped by the store while it is there, then gone: it reads gone, not untold.
    let gone = std::path::Path::new(&held.chain.world.music())
        .join(".octo-incoming/held/Track_test_t2/0123456789abcdef0123456789abcdef-gone.flac");
    std::fs::create_dir_all(gone.parent().expect("its folder")).expect("the held folder");
    std::fs::write(&gone, b"").expect("the held file");
    let gone = gone.to_string_lossy().into_owned();
    track.held_files = vec![gone.clone()];
    track.album_track = Some(HeldAlbumTrack {
        album_key: "test:al-8".into(),
        song_ids: vec!["t2".into()],
        artist: "Artist".into(),
        title: "Song t2".into(),
        duration_seconds: Some(200),
        r: HeardRecording::default(),
    });
    let track = held.holds.hold(track);
    held.holds.stamps_done().await;
    held.holds.stamp_now();
    std::fs::remove_file(&gone).expect("the held file goes");

    held.coordinator.resume_held(&track.key());
    crate::services::common::test_fakes::until(|| held.coordinator.resuming.lock().is_empty()).await;
    (held, track)
}

// ---- Where each kind of person's music goes, and a change to a member -------------------------

/// Where a person's held or resumed heart goes: the shared library with Family off, for the owner,
/// someone outside the family and a member whose music goes there; a member's own library when
/// they add at once, must ask first or their library is full; refused, saying what Octo waits
/// until, for a member who only saves songs.
#[tokio::test]
async fn each_kind_of_person_has_their_held_music_go_where_it_belongs() {
    let world = World::new(None);
    full_and_save_only(&world);
    let mut ben = member("ben", Preset::Member, 8);
    ben.edits.insert("MusicGoesTo".into(), json!("Shared"));
    world.family.upsert_member(ben);
    let chain = chain(world);
    let coordinator = &chain.coordinator;
    let library = |target: AcquisitionTarget| HeartTarget::Library(target);
    let own = |user: &str| library(AcquisitionTarget::Member(user.into()));
    assert_eq!(
        coordinator.target_for("winters"),
        library(AcquisitionTarget::Shared)
    );
    assert_eq!(coordinator.target_for("gone"), library(AcquisitionTarget::Shared));
    assert_eq!(coordinator.target_for("ben"), library(AcquisitionTarget::Shared));
    assert_eq!(coordinator.target_for("alex"), own("alex"));
    assert_eq!(coordinator.target_for("sam"), own("sam"), "must ask first");
    assert_eq!(coordinator.target_for("max"), own("max"), "library full");
    assert_eq!(
        coordinator.target_for("pat"),
        HeartTarget::Refused("adding songs is turned on for this account".into())
    );

    let off = chain_off();
    assert_eq!(
        off.target_for("pat"),
        library(AcquisitionTarget::Shared),
        "Family off"
    );
}

/// A coordinator over a world with Family off.
fn chain_off() -> Arc<HeartAcquisitionCoordinator> {
    let world = World::with_family(None, false);
    full_and_save_only(&world);
    chain(world).coordinator
}

/// A Soulseek outage's hold resumed after a restart with someone who only saves songs in it runs
/// nothing for them: their place stays, and the row lists them, saying what Octo waits until. Once
/// they may add songs, a change to them starts their chain, into their own library.
#[tokio::test]
async fn a_refused_place_in_an_outage_hold_shows_and_a_change_to_the_member_starts_it() {
    let world = World::new(None);
    configure(&world, &[HeartDownloadSource::YouTube], false);
    full_and_save_only(&world);
    let held = held_chain(world);
    let outage = held.holds.hold(hold_of(HeldKind::Track, "s9", None, &["pat"]));

    held.coordinator.resume_track(outage.clone(), Vec::new());

    let still = held.holds.get(&outage.key()).expect("pat's place stays");
    assert_eq!(still.holders.len(), 1);
    assert_eq!(held.tracker.note_of("test", "s9").as_deref(), Some(PAT_WAITS));
    let theirs: Vec<String> = held
        .tracker
        .for_user("pat")
        .into_iter()
        .map(|row| row.key)
        .collect();
    assert_eq!(theirs, ["test:s9"], "the row is theirs, to see and remove");

    held.chain
        .world
        .family
        .upsert_member(member("pat", Preset::Member, 6));
    held.coordinator.member_changed("pat");
    let request = handed_out(&held.chain.queue).await;
    assert_eq!(request.external_id, "s9");
    assert_eq!(request.pool_destination(), Some(vec!["pat".to_string()]));
    land(&request, "/members/pat/Artist/Album/s9.flac");
    crate::services::common::test_fakes::until(|| held.holds.get(&outage.key()).is_none()).await;
}

/// Alex's two hearts of albums waited for MusicBrainz, one saved to star what it brings and one
/// saved not to (a heart that came with a hearted song, whose songs are not starred for him); both
/// resume into his own library, and only the first one's songs are starred, as the saved hearts say.
#[tokio::test]
async fn a_members_album_resumed_from_its_hold_stars_what_its_saved_heart_says() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let store = Arc::new(AlbumHeartStore::new(Some(dir.path().join("album-hearts.json"))));
    let mut starred = AlbumHeart::new("alex", "test", "album-1");
    starred.star = true;
    let mut plain = AlbumHeart::new("alex", "test", "album-2");
    plain.star = false;
    store.add(starred);
    store.add(plain);
    let world = World::new(None);
    configure(&world, &[HeartDownloadSource::YouTube], false);
    let alex = format!("{}/alex", world.members());
    let navidrome = navidrome_with_songs(json!([
        song_row("alex-2", 3, &alex, "Artist/Album/2.flac", 10),
        song_row("alex-3", 3, &alex, "Artist/Album/3.flac", 10),
        song_row("alex-4", 3, &alex, "Artist/Album/4.flac", 10),
        song_row("alex-5", 3, &alex, "Artist/Album/5.flac", 10),
    ]))
    .await;
    world.point_at(&navidrome.uri());
    world.index.refresh().await.expect("read");
    let held = held_chain(world);
    held.coordinator.use_album_hearts(store);
    list_album(&held.chain.metadata, "album-1", &["2", "3"]);
    list_album(&held.chain.metadata, "album-2", &["4", "5"]);
    // The plain heart's album resumes first, so its songs land before the starred one's.
    for album in ["album-2", "album-1"] {
        let hold = held.holds.hold(hold_of(
            HeldKind::Album,
            album,
            Some(WaitingFor::MusicBrainz),
            &["alex"],
        ));
        held.coordinator.resume_held(&hold.key());
        for turn in 0..2 {
            let request = handed_out(&held.chain.queue).await;
            if turn == 0 {
                let rows: Vec<String> = held
                    .tracker
                    .for_user("alex")
                    .into_iter()
                    .map(|row| row.key)
                    .collect();
                let songs = if album == "album-1" {
                    ["2", "3"]
                } else {
                    ["4", "5"]
                };
                assert!(
                    songs.iter().all(|song| rows.contains(&format!("test:{song}"))),
                    "the woken heart's songs have rows that are his: {rows:?}"
                );
            }
            assert_eq!(request.pool_destination(), Some(vec!["alex".to_string()]));
            land(
                &request,
                &format!("{alex}/Artist/Album/{}.flac", request.external_id),
            );
        }
    }

    let stars = held.chain.world.stars.clone();
    assert!(
        eventually(|| {
            let asked = stars.asked.lock();
            asked.contains(&("alex".into(), "alex-2".into()))
                && asked.contains(&("alex".into(), "alex-3".into()))
        })
        .await,
        "a resumed album heart saved to star stars every song"
    );
    let asked = stars.asked.lock().clone();
    assert!(
        !asked.iter().any(|(_, id)| id == "alex-4" || id == "alex-5"),
        "a heart saved not to star stars nothing: {asked:?}"
    );
}

/// Alex's held track belongs to an album heart of his that is not saved any more (the saved heart he
/// has is of another album): nothing else runs the track, so its hold runs it now into his library.
#[tokio::test]
async fn a_held_track_of_an_album_heart_runs_when_the_saved_heart_is_of_another_album() {
    let store = Arc::new(AlbumHeartStore::new(None::<std::path::PathBuf>));
    store.add(AlbumHeart::new("alex", "test", "album-2"));
    let world = World::new(None);
    configure(&world, &[HeartDownloadSource::YouTube], false);
    let held = held_chain(world);
    held.coordinator.use_album_hearts(store);
    let mut record = hold_of(HeldKind::Track, "s1", None, &["alex"]);
    record.origin = Some(AcquisitionOrigin::AlbumHeart);
    record.holders[0].context = Some(octo_core::fingerprint::heart_gate::AlbumContext {
        catalog_album_id: "album-1".into(),
        ..Default::default()
    });

    held.coordinator.resume_track(record, Vec::new());

    let request = handed_out(&held.chain.queue).await;
    assert_eq!(request.external_id, "s1");
    assert_eq!(request.pool_destination(), Some(vec!["alex".to_string()]));
}

/// The same, when the hold names its album by its held track (no holder carries the album): the
/// saved heart he has is of another album, so the track is not run by it and its hold runs it.
#[tokio::test]
async fn a_track_held_for_an_album_heart_runs_when_the_saved_heart_is_of_another_album() {
    let store = Arc::new(AlbumHeartStore::new(None::<std::path::PathBuf>));
    store.add(AlbumHeart::new("alex", "test", "album-2"));
    let world = World::new(None);
    configure(&world, &[HeartDownloadSource::YouTube], false);
    let held = held_chain(world);
    held.coordinator.use_album_hearts(store);
    let mut record = hold_of(HeldKind::Track, "s1", None, &["alex"]);
    record.origin = Some(AcquisitionOrigin::AlbumHeart);
    record.album_track = Some(HeldAlbumTrack {
        album_key: "test:album-1".into(),
        ..Default::default()
    });

    held.coordinator.resume_track(record, Vec::new());

    let request = handed_out(&held.chain.queue).await;
    assert_eq!(request.external_id, "s1");
    assert_eq!(request.pool_destination(), Some(vec!["alex".to_string()]));
}

/// slskd is offline; the link's clock is the test's, and every deadline a wait is given is kept.
struct OutageLink {
    now: DateTime<Utc>,
    deadlines: Mutex<Vec<DateTime<Utc>>>,
}

#[async_trait::async_trait]
impl ISoulseekLink for OutageLink {
    async fn read(&self, _fresh: bool) -> Option<SoulseekServerReading> {
        Some(SoulseekServerReading::new(
            SoulseekLinkState::NotLoggedIn,
            Some("Disconnecting".into()),
            None,
            None,
        ))
    }

    fn hold_limit(&self) -> TimeDelta {
        TimeDelta::hours(6)
    }

    fn utc_now(&self) -> DateTime<Utc> {
        self.now
    }

    async fn wait_for_login(&self, deadline_utc: DateTime<Utc>) -> bool {
        self.deadlines.lock().push(deadline_utc);
        std::future::pending::<()>().await;
        false
    }
}

/// An album waits out a Soulseek outage that began at noon, for a member (song by song into their
/// library) and for the owner (the album's own chain). Octo restarts at one: the chain starts again
/// from the saved heart and its wait still ends at six, not at seven.
#[tokio::test]
async fn an_album_waiting_out_an_outage_keeps_its_deadline_across_a_restart() {
    for (person, phase) in [("alex", StartPhase::Members), ("brandon", StartPhase::Owners)] {
        let dir = tempfile::tempdir().expect("a temp dir");
        let hearts = dir.path().join("album-hearts.json");
        let held_file = dir.path().join("soulseek-holds.json");
        let noon = Utc.with_ymd_and_hms(2026, 11, 30, 12, 0, 0).unwrap();
        let process = |now: DateTime<Utc>| {
            let world = World::new(None);
            configure(&world, &[HeartDownloadSource::Soulseek], false);
            let link = Arc::new(OutageLink {
                now,
                deadlines: Mutex::new(Vec::new()),
            });
            let soulseek: Arc<dyn ISoulseekLink> = link.clone();
            let held = held_chain_with(
                world,
                Arc::new(SoulseekHoldStore::new(Some(held_file.clone()))),
                Some(soulseek),
            );
            held.coordinator
                .use_album_hearts(Arc::new(AlbumHeartStore::new(Some(hearts.clone()))));
            list_album(&held.chain.metadata, "album-1", &["2", "3"]);
            (held, link)
        };

        let (before, first) = process(noon);
        if person == "alex" {
            before.coordinator.queue_album_for(
                "test",
                "album-1",
                Some(person),
                AcquisitionTarget::Member(person.into()),
            );
        } else {
            before.coordinator.queue_album("test", "album-1", Some(person));
        }
        until(|| first.deadlines.lock().len() == 1).await;
        assert_eq!(first.deadlines.lock()[0], noon + TimeDelta::hours(6), "{person}");

        let (after, second) = process(noon + TimeDelta::hours(1));
        after.coordinator.start_album_hearts(phase);
        until(|| second.deadlines.lock().len() == 1).await;
        assert_eq!(
            second.deadlines.lock()[0],
            noon + TimeDelta::hours(6),
            "{person}: the wait keeps the outage's first deadline"
        );
    }
}

/// Alex's album heart was saved before the restart. The owners' start leaves it for later; the
/// members' start (after the pool is pinned and probed) runs it, once, even when asked twice.
#[tokio::test]
async fn a_members_saved_album_heart_starts_once_in_the_members_phase() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("album-hearts.json");
    AlbumHeartStore::new(Some(path.clone())).add(AlbumHeart::new("alex", "test", "album-1"));
    let world = World::new(None);
    configure(&world, &[HeartDownloadSource::YouTube], false);
    let alex = format!("{}/alex", world.members());
    let chain = chain(world);
    chain
        .coordinator
        .use_album_hearts(Arc::new(AlbumHeartStore::new(Some(path))));
    list_album(&chain.metadata, "album-1", &["2", "3"]);

    chain.coordinator.start_album_hearts(StartPhase::Owners);
    assert!(
        !chain.coordinator.album_runs_now("test", "album-1"),
        "the owners' start leaves a member's heart for the members' phase"
    );
    chain.coordinator.start_album_hearts(StartPhase::Members);
    assert!(chain.coordinator.album_runs_now("test", "album-1"));
    chain.coordinator.start_album_hearts(StartPhase::Members);
    for expected in ["2", "3"] {
        let request = handed_out(&chain.queue).await;
        assert_eq!(request.external_id, expected);
        land(&request, &format!("{alex}/Artist/Album/{expected}.flac"));
    }
    let listings = &chain.downloads.listings;
    until(|| listings.lock().iter().any(|line| line.starts_with("finish "))).await;

    let started = listings
        .lock()
        .iter()
        .filter(|line| line.starts_with("hold "))
        .count();
    assert_eq!(started, 1, "{:?}", listings.lock());
}

/// An album the catalog can no longer look up is not an album every source ran: the member's
/// heart of it stays on disk.
#[tokio::test]
async fn a_member_album_that_cannot_be_looked_up_keeps_the_heart_on_disk() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("album-hearts.json");
    let world = World::new(None);
    configure(&world, &[HeartDownloadSource::YouTube], false);
    let held = held_chain(world);
    held.coordinator
        .use_album_hearts(Arc::new(AlbumHeartStore::new(Some(path.clone()))));

    held.coordinator.queue_album_for(
        "test",
        "gone",
        Some("alex"),
        AcquisitionTarget::Member("alex".into()),
    );
    until(|| !held.coordinator.album_runs_now("test", "gone")).await;

    let hearts = AlbumHeartStore::new(Some(path)).records();
    assert_eq!(hearts.len(), 1, "{hearts:?}");
    assert_eq!(hearts[0].user, "alex");
}

/// An album Lidarr took on is followed by Lidarr, on its own saved entry, not walked: the chain has
/// nothing left to fetch, so no heart stays on disk for a restart to start again.
#[tokio::test]
async fn an_album_lidarr_took_on_leaves_no_heart_on_disk() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("album-hearts.json");
    let world = World::new(None);
    configure(&world, &[HeartDownloadSource::Lidarr], false);
    let chain = chain(world);
    chain.lidarr.answer_albums(|_, _, _| Ok(true));
    chain
        .coordinator
        .use_album_hearts(Arc::new(AlbumHeartStore::new(Some(path.clone()))));
    list_album(&chain.metadata, "album-1", &["2", "3"]);

    chain.coordinator.queue_album("test", "album-1", Some("brandon"));
    until(|| !chain.coordinator.album_runs_now("test", "album-1")).await;

    assert_eq!(chain.lidarr.album_calls.lock().len(), 1);
    let hearts = AlbumHeartStore::new(Some(path)).records();
    assert!(hearts.is_empty(), "{hearts:?}");
}

/// A hearted song Lidarr took on brings its album, so the album walk is left out and the saved
/// heart of the album ends with the song's chain.
#[tokio::test]
async fn a_hearted_song_lidarr_took_on_leaves_no_album_heart_on_disk() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("album-hearts.json");
    let world = World::new(None);
    configure(&world, &[HeartDownloadSource::Lidarr], false);
    let chain = chain(world);
    chain
        .coordinator
        .use_album_hearts(Arc::new(AlbumHeartStore::new(Some(path.clone()))));
    list_album(&chain.metadata, "album-1", &["2", "3"]);
    chain.metadata.songs.lock().insert(
        ("test".into(), "9".into()),
        Song {
            title: "Song 9".into(),
            artist: "Artist".into(),
            album: "Album".into(),
            ..Default::default()
        },
    );

    chain.coordinator.queue_tracks_then_album_for(
        &[("test".to_string(), "9".to_string())],
        "test",
        "album-1",
        Some("brandon"),
        Some("brandon"),
        AcquisitionTarget::Shared,
    );
    until(|| chain.lidarr.track_calls.lock().len() == 1).await;
    until(|| AlbumHeartStore::new(Some(path.clone())).records().is_empty()).await;

    assert!(
        chain.lidarr.album_calls.lock().is_empty(),
        "the album is not walked as well"
    );
}

/// Lidarr still follows Brandon's album when Octo restarts, and his album heart is saved: the
/// start runs his chain anyway, which joins the follow, and with Lidarr the last source it parks
/// the heart again until the follow ends.
#[tokio::test]
async fn a_saved_album_heart_of_an_album_lidarr_follows_starts_and_parks_again() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("album-hearts.json");
    AlbumHeartStore::new(Some(path.clone())).add(AlbumHeart::new("brandon", "test", "album-1"));
    let world = World::new(None);
    configure(&world, &[HeartDownloadSource::Lidarr], false);
    let chain = chain(world);
    chain.lidarr.follows.lock().insert("test:album-1".into());
    chain.lidarr.answer_albums(|_, _, _| Ok(false));
    chain
        .coordinator
        .use_album_hearts(Arc::new(AlbumHeartStore::new(Some(path.clone()))));
    list_album(&chain.metadata, "album-1", &["2", "3"]);

    chain.coordinator.start_album_hearts(StartPhase::Owners);
    until(|| !chain.coordinator.album_runs_now("test", "album-1")).await;

    assert_eq!(
        chain.lidarr.album_calls.lock().len(),
        1,
        "the chain joined the follow"
    );
    let hearts = AlbumHeartStore::new(Some(path)).records();
    assert_eq!(hearts.len(), 1, "parked until the follow ends: {hearts:?}");
    chain.lidarr.follows.lock().clear();
    chain.coordinator.lidarr_follow_ended("test", "album-1");
    assert!(
        chain
            .coordinator
            .hearts()
            .expect("saved hearts")
            .records()
            .is_empty(),
        "the follow's end ends the parked heart"
    );
}

/// Alex's album heart is saved when Octo restarts. The start lists the album for him again, so the
/// songs its chain walks have rows that are his: the tracker holds nothing after a restart.
#[tokio::test]
async fn a_restarted_album_hearts_songs_have_rows_for_its_person() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("album-hearts.json");
    AlbumHeartStore::new(Some(path.clone())).add(AlbumHeart::new("alex", "test", "album-1"));
    let world = World::new(None);
    configure(&world, &[HeartDownloadSource::YouTube], false);
    let held = held_chain(world);
    held.coordinator
        .use_album_hearts(Arc::new(AlbumHeartStore::new(Some(path))));
    list_album(&held.chain.metadata, "album-1", &["2", "3"]);

    held.coordinator.start_album_hearts(StartPhase::Members);
    let first = handed_out(&held.chain.queue).await;

    let rows: Vec<String> = held
        .tracker
        .for_user("alex")
        .into_iter()
        .map(|row| row.key)
        .collect();
    assert!(
        rows.contains(&"test:2".to_string()) && rows.contains(&"test:3".to_string()),
        "{rows:?}"
    );
    land(
        &first,
        &format!("{}/alex/Artist/Album/2.flac", held.chain.world.members()),
    );
}

/// A song an album heart waited on in a Soulseek outage is run by the heart's own start: the
/// resumer leaves the person's place in its hold, and the start's chain leaves it when it reaches
/// the song, so the song is fetched once, from the outage's first start.
#[tokio::test]
async fn a_song_an_album_heart_waited_on_is_run_by_the_hearts_start_alone() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("album-hearts.json");
    AlbumHeartStore::new(Some(path.clone())).add(AlbumHeart::new("alex", "test", "album-1"));
    let world = World::new(None);
    configure(&world, &[HeartDownloadSource::YouTube], false);
    let held = held_chain(world);
    held.coordinator
        .use_album_hearts(Arc::new(AlbumHeartStore::new(Some(path))));
    list_album(&held.chain.metadata, "album-1", &["2", "3"]);
    let mut outage = hold_of(HeldKind::Track, "2", None, &["alex"]);
    outage.origin = Some(AcquisitionOrigin::AlbumHeart);
    let outage = held.holds.hold(outage);

    held.coordinator.resume_track(outage.clone(), Vec::new());
    assert!(
        next_queued(&held.chain.queue).await.is_none(),
        "the resumer runs nothing for the heart's person"
    );
    assert!(
        held.holds.get(&outage.key()).is_some(),
        "their place stays for the start"
    );

    held.coordinator.start_album_hearts(StartPhase::Members);
    let request = handed_out(&held.chain.queue).await;
    assert_eq!(request.external_id, "2");
    assert!(
        next_queued(&held.chain.queue).await.is_none(),
        "song 2 is queued once"
    );
    until(|| held.holds.get(&outage.key()).is_none()).await;
}
