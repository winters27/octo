//! Library ownership on the download path (the service through its test backend): a heart, an
//! album walk or a play never adds a second copy of a song already in the library; a lossy copy
//! is upgraded in place instead. And the album walk's notices (its refusal and its summary).

use std::collections::HashMap;
use std::sync::Arc;

use futures::FutureExt;
use octo_core::models::domain::{Album, Song};
use octo_core::settings::{
    AppSettings, DownloadSource, LibraryAction, LibraryActionDefinition, LibraryActionSettings,
    SettingsStore, SubsonicSettings,
};
use octo_core::soulseek::catalog_length::CatalogSource;
use octo_core::soulseek::{RoutingKind, SoulseekRouting};
use tokio_util::sync::CancellationToken;

use super::test_support::{Harness, build};
use super::*;
use crate::services::common::test_fakes::FakeMetadata;
use crate::services::library::library_ownership::{Candidate, ResolveFn, search_from};
use crate::services::local::test_support::FakeLocalLibrary;
use crate::services::soulseek::ExternalIdRegistry;

fn c(id: &str, artist: &str, title: &str, seconds: Option<i32>, suffix: &str, bit_rate: i32) -> Candidate {
    Candidate {
        id: id.into(),
        artist: artist.into(),
        title: title.into(),
        album: None,
        duration: seconds,
        suffix: suffix.into(),
        bit_rate,
        isrcs: Vec::new(),
        musicbrainz_id: None,
    }
}

fn flac(id: &str, artist: &str, title: &str, seconds: i32) -> Candidate {
    c(id, artist, title, Some(seconds), "flac", 900)
}

fn mp3(id: &str, artist: &str, title: &str, seconds: i32, bit_rate: i32) -> Candidate {
    c(id, artist, title, Some(seconds), "mp3", bit_rate)
}

struct Owned {
    harness: Harness,
    queue: Arc<UpgradeQueue>,
    root: tempfile::TempDir,
    /// Each track's registered id, by its place in the album's listing (`t1` to `t4`).
    ids: HashMap<String, String>,
}

impl Owned {
    fn root_file(&self, name: &str) -> String {
        self.root.path().join(name).to_string_lossy().into_owned()
    }

    async fn get(&self, track: &str, upgrade_search: bool) -> String {
        self.harness
            .service
            .execute_acquisition(
                "test",
                &self.ids[track],
                false,
                true,
                None,
                &CancellationToken::new(),
                Some(vec!["alice".into()]),
                upgrade_search,
                None,
            )
            .await
            .expect("acquired")
    }

    async fn album(&self, id: &str) -> bool {
        self.harness
            .service
            .download_album_with_source(
                "test",
                id,
                DownloadSource::Soulseek,
                false,
                &CancellationToken::new(),
                Some(vec!["alice".into()]),
            )
            .await
            .expect("walked")
    }
}

/// Every library id resolves to `<root>/<id>.file`, written on the spot.
fn resolve_to_files(root: &std::path::Path) -> ResolveFn {
    let dir = root.to_path_buf();
    Arc::new(move |id| {
        let path = dir.join(format!("{id}.file"));
        async move {
            std::fs::write(&path, [1])?;
            Ok(Some(path.to_string_lossy().into_owned()))
        }
        .boxed()
    })
}

/// The four songs most walks here take, each `(key, title, seconds)`.
const NWTS: [(&str, &str, i32); 4] = [
    ("t1", "Intro", 90),
    ("t2", "Hold On", 200),
    ("t3", "Started", 180),
    ("t4", "Too Much", 260),
];

/// The same album with a fifth song.
const NWTS_FIVE: [(&str, &str, i32); 5] = [
    ("t1", "Intro", 90),
    ("t2", "Hold On", 200),
    ("t3", "Started", 180),
    ("t4", "Too Much", 260),
    ("t5", "Connect", 295),
];

fn build_owned(library: Vec<Candidate>, source: DownloadSource, better_quality: bool) -> Owned {
    build_owned_with(&NWTS, library, source, better_quality, None, None)
}

/// [`build_owned`] over the tracks given, downloading as many at once as `concurrency` allows
/// (one at a time when `None`), with `local` as the library Octo keeps its download records in.
fn build_owned_with(
    tracks: &[(&str, &str, i32)],
    library: Vec<Candidate>,
    source: DownloadSource,
    better_quality: bool,
    concurrency: Option<Arc<DownloadConcurrency>>,
    local: Option<Arc<FakeLocalLibrary>>,
) -> Owned {
    let root = tempfile::tempdir().expect("a temp dir");
    // Each track minted from the catalog's row of it, which names its length.
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let mut ids = HashMap::new();
    let songs: Vec<Song> = tracks
        .iter()
        .enumerate()
        .map(|(i, (track, title, seconds))| {
            let id = registry.register(SoulseekRouting {
                kind: RoutingKind::Song,
                artist: Some("Drake".into()),
                title: Some(title.to_string()),
                album: Some("NWTS".into()),
                duration: Some(*seconds),
                catalog_seconds: Some(*seconds),
                catalog_seconds_from: Some(CatalogSource::Deezer),
                ..Default::default()
            });
            ids.insert(track.to_string(), id.clone());
            Song {
                external_provider: Some("test".into()),
                external_id: Some(id),
                title: title.to_string(),
                artist: "Drake".into(),
                album: "NWTS".into(),
                duration: Some(*seconds),
                track: Some(i as i32 + 1),
                ..Default::default()
            }
        })
        .collect();
    let metadata = FakeMetadata::default();
    for song in &songs {
        metadata.songs.lock().insert(
            ("test".into(), song.external_id.clone().expect("an id")),
            song.clone(),
        );
    }
    metadata.albums.lock().insert(
        ("test".into(), "album-1".into()),
        Album {
            id: "album-1".into(),
            title: "NWTS".into(),
            artist: "Drake".into(),
            songs,
            ..Default::default()
        },
    );

    let settings = AppSettings {
        subsonic: SubsonicSettings {
            download_source: source,
            ..Default::default()
        },
        library_actions: LibraryActionSettings {
            enabled: true,
            dry_run: false,
            allowed_users: vec!["alice".into()],
            actions: vec![LibraryActionDefinition {
                action: LibraryAction::BetterQuality,
                enabled: better_quality,
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    };
    let ownership = LibraryOwnership::new(
        Arc::new(SettingsStore::for_tests(AppSettings::default())),
        None,
        Arc::new(FakeLocalLibrary::default()),
    );
    ownership.set_search(search_from(Some(library)));
    ownership.set_resolve(resolve_to_files(root.path()));
    let queue = Arc::new(UpgradeQueue::new());
    let services = DownloadServices {
        ownership: Some(Arc::new(ownership)),
        upgrade_queue: Some(Arc::clone(&queue)),
        id_registry: Some(registry),
        concurrency,
        ..Default::default()
    };
    let local = local.map(|local| local as Arc<dyn crate::services::local::ILocalLibraryService>);
    let harness = build(root.path(), settings, local, Some(Arc::new(metadata)), services);
    // The transfer lands an MP3 in the incoming folder.
    let incoming = root.path().join(".octo-incoming");
    harness.backend.land(move |_, track_id| {
        std::fs::create_dir_all(&incoming).expect("made");
        let landed = incoming.join(format!("{track_id}-{}.mp3", uuid::Uuid::new_v4().simple()));
        std::fs::write(&landed, crate::services::test_support::mp3()).expect("written");
        landed.to_string_lossy().into_owned()
    });
    Owned {
        harness,
        queue,
        root,
        ids,
    }
}

#[tokio::test]
async fn an_owned_flac_is_never_downloaded_again() {
    let owned = build_owned(
        vec![flac("nd-2", "Drake", "Hold On", 201)],
        DownloadSource::Soulseek,
        true,
    );

    let path = owned.get("t2", false).await;

    assert_eq!(path, owned.root_file("nd-2.file"));
    assert_eq!(owned.harness.backend.transfers(), 0);
    assert!(owned.queue.snapshot().is_empty());
}

#[tokio::test]
async fn an_owned_mp3_is_kept_and_queued_for_a_higher_quality_copy() {
    let owned = build_owned(
        vec![mp3("nd-2", "Drake", "Hold On", 200, 320)],
        DownloadSource::Soulseek,
        true,
    );

    let path = owned.get("t2", false).await;

    assert_eq!(path, owned.root_file("nd-2.file"));
    assert_eq!(owned.harness.backend.transfers(), 0);
    let jobs = owned.queue.snapshot();
    assert_eq!(jobs.len(), 1);
    assert_eq!(
        (
            jobs[0].navidrome_id.as_str(),
            jobs[0].requested_by.as_str(),
            jobs[0].origin.as_str()
        ),
        ("nd-2", "alice", "heart")
    );
}

#[tokio::test]
async fn with_only_you_tube_an_owned_mp3_is_just_kept() {
    let owned = build_owned(
        vec![mp3("nd-2", "Drake", "Hold On", 200, 320)],
        DownloadSource::YouTube,
        true,
    );

    owned.get("t2", false).await;

    assert_eq!(owned.harness.backend.transfers(), 0);
    assert!(owned.queue.snapshot().is_empty());
}

#[tokio::test]
async fn with_better_quality_off_an_owned_mp3_is_just_kept() {
    let owned = build_owned(
        vec![mp3("nd-2", "Drake", "Hold On", 200, 320)],
        DownloadSource::Soulseek,
        false,
    );

    owned.get("t2", false).await;

    assert_eq!(owned.harness.backend.transfers(), 0);
    assert!(owned.queue.snapshot().is_empty());
}

#[tokio::test]
async fn a_better_quality_search_still_downloads() {
    let owned = build_owned(
        vec![mp3("nd-2", "Drake", "Hold On", 200, 320)],
        DownloadSource::Soulseek,
        true,
    );

    owned.get("t2", true).await;

    assert_eq!(owned.harness.backend.transfers(), 1);
}

/// Lidarr's import of an album heart lands in the library folder, and Navidrome may scan it
/// before the pipeline takes it. That file is the import itself, not a copy the library already
/// had: the download goes on to take it. Taking it for the library's copy left the import
/// unused, so it was deleted as a second copy, and the song was gone.
#[tokio::test]
async fn the_lidarr_import_offered_for_the_song_is_not_a_copy_the_library_had() {
    let owned = build_owned(
        vec![mp3("nd-2", "Drake", "Hold On", 200, 320)],
        DownloadSource::Soulseek,
        false,
    );
    let import = owned.root_file("nd-2.file");
    *owned.harness.backend.offered.lock() = Some((owned.ids["t2"].clone(), import.clone()));

    let path = owned.get("t2", false).await;

    assert_ne!(path, import);
    assert_eq!(owned.harness.backend.transfers(), 1);

    // An import offered at another path leaves the library's own copy as it was.
    let owned_t3 = build_owned(
        vec![mp3("nd-3", "Drake", "Started", 180, 320)],
        DownloadSource::Soulseek,
        false,
    );
    *owned_t3.harness.backend.offered.lock() =
        Some((owned_t3.ids["t3"].clone(), owned_t3.root_file("elsewhere.mp3")));
    assert_eq!(owned_t3.get("t3", false).await, owned_t3.root_file("nd-3.file"));
    assert_eq!(owned_t3.harness.backend.transfers(), 0);
}

/// An earlier download of the song left its record at a path whose file is gone (the album was
/// deleted), and Lidarr's import for a new heart of it lands at that same path. The record names
/// the import, not a download Octo already had: the download goes on to take it.
#[tokio::test]
async fn an_earlier_download_record_at_the_offered_imports_path_is_not_the_song() {
    let local = Arc::new(FakeLocalLibrary::default());
    let owned = build_owned_with(
        &NWTS,
        Vec::new(),
        DownloadSource::Soulseek,
        false,
        None,
        Some(Arc::clone(&local)),
    );
    let import = owned.root_file("01 - Hold On.mp3");
    std::fs::write(&import, [1]).expect("written");
    local.files.lock().push((owned.ids["t2"].clone(), import.clone()));

    // With no import offered, the record's file is the song, as before.
    assert_eq!(owned.get("t2", false).await, import);
    assert_eq!(owned.harness.backend.transfers(), 0);

    *owned.harness.backend.offered.lock() = Some((owned.ids["t2"].clone(), import.clone()));
    let path = owned.get("t2", false).await;

    assert_ne!(path, import);
    assert_eq!(owned.harness.backend.transfers(), 1);
}

/// An owned copy on another album still surfaces when Navidrome has already scanned the higher-
/// quality Lidarr import at the offered path: excluding the import inside the ownership lookup lets
/// the next-best genuine copy win instead of returning nothing.
#[tokio::test]
async fn an_owned_copy_elsewhere_still_counts_when_the_scanned_import_ranks_first() {
    let owned = build_owned(
        vec![
            flac("nd-import", "Drake", "Hold On", 200),
            mp3("nd-compilation", "Drake", "Hold On", 200, 320),
        ],
        DownloadSource::Soulseek,
        false,
    );
    let import = owned.root_file("nd-import.file");
    *owned.harness.backend.offered.lock() = Some((owned.ids["t2"].clone(), import));

    let path = owned.get("t2", false).await;

    assert_eq!(path, owned.root_file("nd-compilation.file"));
    assert_eq!(owned.harness.backend.transfers(), 0);
}

#[tokio::test]
async fn a_song_you_do_not_have_downloads() {
    let owned = build_owned(
        vec![flac("nd-9", "Drake", "Something Else", 200)],
        DownloadSource::Soulseek,
        true,
    );

    owned.get("t2", false).await;

    assert_eq!(owned.harness.backend.transfers(), 1);
}

#[tokio::test]
async fn an_album_walk_fetches_only_what_is_missing() {
    let owned = build_owned(
        vec![
            flac("nd-1", "Drake", "Intro", 90),
            flac("nd-3", "Drake", "Started", 181),
            mp3("nd-4", "Drake", "Too Much", 260, 192),
        ],
        DownloadSource::Soulseek,
        true,
    );

    assert!(owned.album("album-1").await);
    // Only Hold On.
    assert_eq!(owned.harness.backend.transfers(), 1);
    let jobs = owned.queue.snapshot();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].navidrome_id, "nd-4");
}

#[tokio::test]
async fn a_finished_download_record_goes_with_the_next_download_once_its_time_is_up() {
    let owned = build_owned(Vec::new(), DownloadSource::Soulseek, false);
    owned.get("t1", false).await;
    let first = format!("ext-test-{}", owned.ids["t1"]);
    assert!(
        matches!(
            owned
                .harness
                .service
                .active_download(&first)
                .map(|info| info.status),
            Some(DownloadStatus::Completed)
        ),
        "read right after it ended"
    );

    owned.harness.service.set_finished_for(Duration::ZERO);
    owned.get("t2", false).await;

    assert!(
        owned.harness.service.active_download(&first).is_none(),
        "the next download's start let it go"
    );
    assert_eq!(owned.harness.backend.transfers(), 2);
}

#[tokio::test]
async fn an_album_walk_after_a_record_went_takes_the_librarys_copy() {
    let owned = build_owned(
        vec![
            flac("nd-1", "Drake", "Intro", 90),
            flac("nd-3", "Drake", "Started", 181),
            flac("nd-4", "Drake", "Too Much", 260),
        ],
        DownloadSource::Soulseek,
        true,
    );
    assert!(owned.album("album-1").await);
    assert_eq!(owned.harness.backend.transfers(), 1, "only Hold On");
    let hold_on = format!("ext-test-{}", owned.ids["t2"]);
    assert!(owned.harness.service.active_download(&hold_on).is_some());

    // The library now shows Hold On, and Intro has left it since.
    let ownership = owned
        .harness
        .service
        .services
        .ownership
        .clone()
        .expect("ownership");
    ownership.set_search(search_from(Some(vec![
        flac("nd-2", "Drake", "Hold On", 200),
        flac("nd-3", "Drake", "Started", 181),
        flac("nd-4", "Drake", "Too Much", 260),
    ])));
    ownership.forget();
    owned.harness.service.set_finished_for(Duration::ZERO);

    assert!(owned.album("album-1").await);

    assert_eq!(
        owned.harness.backend.transfers(),
        2,
        "Intro is fetched, and Hold On is never fetched twice"
    );
    assert!(
        owned.harness.service.active_download(&hold_on).is_none(),
        "Intro's start let Hold On's record go"
    );
}

fn album(artist: &str, title: &str, songs: Vec<Song>) -> Album {
    Album {
        artist: artist.into(),
        title: title.into(),
        songs,
        ..Default::default()
    }
}

#[test]
fn the_album_summary_says_what_was_kept() {
    let nwts = album("Drake", "NWTS", vec![]);
    let summary = BaseDownloadService::build_album_summary(&nwts, 1, 1, 0, 2, 1).expect("a summary");
    assert_eq!(summary.kept_count, Some(2));
    assert_eq!(summary.upgrading_count, Some(1));
    assert!(BaseDownloadService::build_album_summary(&nwts, 0, 0, 0, 4, 0).is_some());
    assert!(BaseDownloadService::build_album_summary(&nwts, 0, 0, 0, 0, 0).is_none());
}

// ---- the album walk's notices -------------------------------------------------------------

/// A heart on an album whose track list never loaded used to do nothing and say nothing: no
/// download, no notification, and the source chain stopped there.
#[test]
fn album_walk_refusal_names_why_nothing_can_be_downloaded() {
    let empty = album("A", "B", vec![]);
    let unkeyed = album(
        "A",
        "B",
        vec![Song {
            title: "t".into(),
            ..Default::default()
        }],
    );
    let walkable = album(
        "A",
        "B",
        vec![Song {
            title: "t".into(),
            external_id: Some("x".into()),
            ..Default::default()
        }],
    );

    assert!(BaseDownloadService::album_walk_refusal(None).is_some());
    assert!(
        BaseDownloadService::album_walk_refusal(Some(&empty))
            .expect("refused")
            .contains("No track list")
    );
    assert!(BaseDownloadService::album_walk_refusal(Some(&unkeyed)).is_some());
    assert!(BaseDownloadService::album_walk_refusal(Some(&walkable)).is_none());
}

#[test]
fn album_summary_is_skipped_when_the_walk_did_nothing() {
    // A re-star whose tracks are all already present must not ping the phone.
    let album = album("A", "B", vec![]);

    assert!(BaseDownloadService::build_album_summary(&album, 0, 0, 0, 0, 0).is_none());
    assert!(BaseDownloadService::build_album_summary(&album, 1, 1, 0, 0, 0).is_some());
}

/// A walk with no track list refuses, and an album heart says so once.
#[tokio::test]
async fn a_walk_with_no_track_list_is_refused_and_downloads_nothing() {
    let root = tempfile::tempdir().expect("a temp dir");
    let harness = build(
        root.path(),
        AppSettings::default(),
        None,
        None,
        DownloadServices::default(),
    );

    let walked = harness
        .service
        .download_album_with_source(
            "test",
            "missing",
            DownloadSource::Soulseek,
            false,
            &CancellationToken::new(),
            None,
        )
        .await
        .expect("answered");

    assert!(!walked);
    assert_eq!(harness.backend.transfers(), 0);
    // Another provider's album is not this service's to walk.
    assert!(
        !harness
            .service
            .download_album_with_source(
                "other",
                "x",
                DownloadSource::Soulseek,
                false,
                &CancellationToken::new(),
                None
            )
            .await
            .expect("answered")
    );
}

/// Alice's album walk misses a track no source brings. Her want of it ends; Bob's own want of the
/// same song, which his own chain still fetches, stays open and his row is not failed.
#[tokio::test]
async fn a_walk_that_misses_a_track_fails_only_its_askers_want_of_it() {
    let root = tempfile::tempdir().expect("a temp dir");
    let tracker = Arc::new(AcquisitionTracker::new(None, octo_core::common::Clock::system()));
    let track = Song {
        title: "Song t1".into(),
        artist: "Artist".into(),
        album: "Album".into(),
        duration: Some(1),
        external_provider: Some("test".into()),
        external_id: Some("t1".into()),
        ..Default::default()
    };
    let metadata = FakeMetadata::default();
    metadata
        .songs
        .lock()
        .insert(("test".into(), "t1".into()), track.clone());
    metadata.albums.lock().insert(
        ("test".into(), "a1".into()),
        Album {
            id: "a1".into(),
            title: "Album".into(),
            artist: "Artist".into(),
            songs: vec![track],
            ..Default::default()
        },
    );
    let harness = build(
        root.path(),
        AppSettings::default(),
        None,
        Some(Arc::new(metadata)),
        DownloadServices {
            tracker: Some(tracker.clone()),
            ..Default::default()
        },
    );
    for user in ["alice", "bob"] {
        tracker.begin("test", "t1", None, Some(user), None, None, None);
    }
    let ended: Arc<Mutex<usize>> = Arc::default();
    let counted = ended.clone();
    tracker.subscribe_ended(Arc::new(move |_| *counted.lock() += 1));

    let walked = harness
        .service
        .download_album_with_source(
            "test",
            "a1",
            DownloadSource::Soulseek,
            false,
            &CancellationToken::new(),
            Some(vec!["alice".into()]),
        )
        .await
        .expect("walked");

    assert!(!walked);
    assert_eq!(harness.backend.transfers(), 1, "the walk tried the track");
    assert_eq!(tracker.open_wants("test", "t1"), ["bob"]);
    assert_ne!(tracker.state_of("test", "t1"), Some(AcquisitionState::Failed));
    assert_eq!(*ended.lock(), 0);
}

/// Hold On and Too Much as the person's own sign-in found them, by each track's external id.
fn the_persons_two(owned: &Owned) -> PersonOwned {
    Arc::new(HashMap::from([
        (owned.ids["t2"].clone(), "nd-2".to_string()),
        (owned.ids["t4"].clone(), "nd-4".to_string()),
    ]))
}

#[tokio::test]
async fn a_walk_leaves_out_the_songs_the_person_already_has() {
    // Intro is in another person's folder: the scan account sees it, the person does not.
    let owned = build_owned_with(
        &NWTS_FIVE,
        vec![flac("nd-1", "Drake", "Intro", 90)],
        DownloadSource::Soulseek,
        false,
        None,
        None,
    );

    assert!(
        PERSON_OWNED
            .scope(the_persons_two(&owned), owned.album("album-1"))
            .await
    );
    // Intro, Started and Connect: three starts, none for the person's two. Intro starts too:
    // the per-track check of the scan account's view is off for this walk.
    assert_eq!(owned.harness.backend.transfers(), 3);
}

/// Two downloads at once, so the walk runs each track on its own spawned task.
fn two_at_once() -> Arc<DownloadConcurrency> {
    let concurrency = Arc::new(DownloadConcurrency::new(Arc::new(SettingsStore::for_tests(
        AppSettings {
            soulseek: octo_core::settings::SoulseekSettings {
                parallel_downloads: 2,
                ..Default::default()
            },
            ..Default::default()
        },
    ))));
    concurrency.prove();
    concurrency
}

#[tokio::test]
async fn a_parallel_walk_still_fetches_a_song_only_another_folder_has() {
    // Intro is in another person's folder; the lanes run on tasks of their own.
    let owned = build_owned_with(
        &NWTS_FIVE,
        vec![flac("nd-1", "Drake", "Intro", 90)],
        DownloadSource::Soulseek,
        false,
        Some(two_at_once()),
        None,
    );

    assert!(
        PERSON_OWNED
            .scope(the_persons_two(&owned), owned.album("album-1"))
            .await
    );
    assert_eq!(owned.harness.backend.transfers(), 3);
}

#[tokio::test]
async fn a_parallel_walk_without_the_persons_songs_still_skips_what_the_scan_account_has() {
    let owned = build_owned_with(
        &NWTS_FIVE,
        vec![flac("nd-1", "Drake", "Intro", 90)],
        DownloadSource::Soulseek,
        false,
        Some(two_at_once()),
        None,
    );

    assert!(owned.album("album-1").await);
    // Intro is skipped by the scan account's view, as it always was.
    assert_eq!(owned.harness.backend.transfers(), 4);
}

#[tokio::test]
async fn without_the_persons_songs_the_walk_skips_as_today() {
    let owned = build_owned_with(
        &NWTS_FIVE,
        vec![
            flac("nd-2", "Drake", "Hold On", 200),
            flac("nd-4", "Drake", "Too Much", 260),
        ],
        DownloadSource::Soulseek,
        false,
        None,
        None,
    );

    assert!(owned.album("album-1").await);
    assert_eq!(
        owned.harness.backend.transfers(),
        3,
        "the scan account's view skips its two"
    );
    assert_eq!(
        owned.harness.backend.prepared_for.lock().clone(),
        vec![vec![
            "Intro".to_string(),
            "Started".to_string(),
            "Connect".to_string()
        ]],
        "only the songs the library lacks are looked for by folder"
    );
}

#[tokio::test]
async fn a_walk_with_the_persons_songs_never_shares_a_walk_without_them() {
    // Intro is in another person's folder: the scan account's walk skips it, the person needs it.
    let owned = build_owned_with(
        &NWTS_FIVE,
        vec![flac("nd-1", "Drake", "Intro", 90)],
        DownloadSource::Soulseek,
        false,
        None,
        None,
    );
    let mut held = owned.harness.backend.hold_next();
    let (scan, theirs) = tokio::join!(owned.album("album-1"), async {
        // The walk without them is on its first song.
        held.reached().await;
        let theirs = PERSON_OWNED.scope(the_persons_two(&owned), owned.album("album-1"));
        tokio::pin!(theirs);
        // One poll: it finds that walk running and waits on it.
        assert!(futures::poll!(theirs.as_mut()).is_pending());
        held.go();
        theirs.await
    });

    assert!(scan && theirs);
    // Four for the walk without them. The walk with them leaves out their two, skips Started and
    // Connect as already downloaded, and fetches Intro: two walks, not one.
    assert_eq!(owned.harness.backend.transfers(), 5);
}

/// An album with two songs of one title, the second one later on the album.
const SKITS: [(&str, &str, i32); 3] = [("t1", "Skit", 60), ("t2", "Hold On", 200), ("t3", "Skit", 75)];

#[tokio::test]
async fn a_walk_fetches_the_second_of_two_songs_named_alike_when_the_person_has_the_first() {
    let owned = build_owned_with(&SKITS, Vec::new(), DownloadSource::Soulseek, false, None, None);
    let catalog = Album {
        title: "NWTS".into(),
        artist: "Drake".into(),
        songs: SKITS
            .iter()
            .map(|(track, title, seconds)| Song {
                external_id: Some(owned.ids[*track].clone()),
                title: title.to_string(),
                artist: "Drake".into(),
                duration: Some(*seconds),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    let listed = vec![serde_json::json!({"id": "nd-1", "title": "Skit", "suffix": "flac", "bitRate": 900})];
    let crate::services::library::heart_ownership::PersonAlbum::Partly(theirs) =
        crate::services::manage::wanted_hearts::person_album(catalog, &listed, None)
    else {
        panic!("the person has one of the three songs");
    };

    assert!(
        PERSON_OWNED
            .scope(Arc::clone(&theirs), owned.album("album-1"))
            .await
    );
    assert_eq!(
        owned.harness.backend.transfers(),
        2,
        "Hold On and the second Skit"
    );
    assert_eq!(
        *theirs,
        HashMap::from([(owned.ids["t1"].clone(), "nd-1".to_string())]),
        "the person's Skit is the first one"
    );
}
