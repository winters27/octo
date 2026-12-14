//! While hearted albums are left to Lidarr, the songs in its artist folders are off limits to every
//! worker, and Octo's own songs, its other music and the mode switched off are as before.

use std::path::PathBuf;

use octo_core::settings::{AppSettings, LidarrSettings};
use tempfile::TempDir;

use super::*;
use crate::services::common::MusicFolder;
use crate::services::lidarr::fake_lidarr::FakeLidarr;
use crate::services::lidarr::{LidarrPendingAlbums, PendingAlbum};
use crate::services::local::LocalSongMapping;
use crate::services::local::test_support::FakeLocalLibrary;

struct Kit {
    folder: TempDir,
    lidarr: FakeLidarr,
    _server: wiremock::MockServer,
    settings: Arc<SettingsStore>,
    pending: Arc<LidarrPendingAlbums>,
    library: Arc<FakeLocalLibrary>,
}

impl Kit {
    async fn start(on: bool) -> Kit {
        let folder = tempfile::tempdir().expect("a folder");
        let music = folder.path().join("music");
        std::fs::create_dir_all(&music).expect("a music folder");
        let (lidarr, server) = FakeLidarr::start(&music).await;
        lidarr.add_album(false);
        let settings = Arc::new(SettingsStore::for_tests(AppSettings {
            lidarr: LidarrSettings {
                base_url: Some(server.uri()),
                api_key: Some("k".into()),
                root_folder_path: Some("/data/music".into()),
                keeps_albums: on,
                ..Default::default()
            },
            ..Default::default()
        }));
        settings.set_raw("Library:DownloadPath", Some(&music.to_string_lossy()));
        Kit {
            folder,
            lidarr,
            _server: server,
            settings,
            pending: Arc::new(LidarrPendingAlbums::new(None)),
            library: Arc::new(FakeLocalLibrary::default()),
        }
    }

    fn files(&self) -> Arc<LidarrFiles> {
        let client = Arc::new(LidarrClient::new(self.settings.clone()));
        let music = LidarrArtistMusic::with_music_folder(
            client.clone(),
            self.settings.clone(),
            MusicFolder::new(&self.settings),
        );
        LidarrFiles::new(
            client,
            self.settings.clone(),
            music,
            Arc::downgrade(&(self.library.clone() as Arc<dyn ILocalLibraryService>)),
            self.pending.clone(),
            Arc::new(LidarrKeptAlbums::new(Some(self.folder.path().join("kept.json")))),
        )
    }

    fn at(&self, relative: &str) -> std::path::PathBuf {
        self.folder.path().join("music").join(relative)
    }
}

#[tokio::test]
async fn the_songs_in_lidarrs_artist_folders_are_lidarrs() {
    let kit = Kit::start(true).await;
    let theirs = kit.lidarr.import(1, "Angel", "FLAC");
    let files = kit.files();
    assert_eq!(files.keeps(Path::new(&theirs)), Some(LIDARR_SILENT));
    assert!(files.read().await);

    assert_eq!(files.keeps(Path::new(&theirs)), Some(LIDARR_KEEPS));
    assert_eq!(files.keeps(&kit.at("Someone Else/Album/01.flac")), None);
    assert_eq!(files.keeps(&kit.at(".octo-incoming/x.flac")), None);

    let placed = Path::new(&theirs).with_file_name("09 - Octo's own.flac");
    files.made(&placed);
    assert_eq!(files.keeps(&placed), None);
    files.gone(&placed);
    assert_eq!(files.keeps(&placed), Some(LIDARR_KEEPS));
}

/// A restart knows the folders before Lidarr answers, whether or not it ever does.
#[tokio::test]
async fn a_restart_knows_lidarrs_folders_while_lidarr_is_down() {
    let kit = Kit::start(true).await;
    let theirs = kit.lidarr.import(1, "Angel", "FLAC");
    assert!(kit.files().read().await);
    kit.lidarr.set_down(true);
    let files = kit.files();
    assert!(!files.read().await);
    assert_eq!(files.keeps(Path::new(&theirs)), Some(LIDARR_KEEPS));
    assert_eq!(files.keeps(&kit.at("Someone Else/Album/01.flac")), None);
}

/// Octo's own song in such a folder is Octo's until Lidarr puts its own file in its place.
#[tokio::test]
async fn a_song_octo_placed_is_octos_until_lidarr_replaces_it() {
    let kit = Kit::start(true).await;
    let path = kit.lidarr.import(1, "Angel", "FLAC");
    kit.library.by_tags.lock().push((
        "Massive Attack".into(),
        "Angel".into(),
        None,
        LocalSongMapping {
            external_provider: "soulseek".into(),
            external_id: "angel".into(),
            local_path: path.clone(),
            ..Default::default()
        },
    ));
    let files = kit.files();
    assert!(files.read().await);
    assert_eq!(files.keeps(Path::new(&path)), None);

    files.lidarr_placed(std::slice::from_ref(&path)).await;
    assert_eq!(files.keeps(Path::new(&path)), Some(LIDARR_KEEPS));
    assert!(kit.library.get_mappings().await.is_empty());
}

/// An album Octo still follows the old way is Octo's to finish.
#[tokio::test]
async fn an_artist_octo_still_follows_the_old_way_is_not_off_limits() {
    let kit = Kit::start(true).await;
    let path = kit.lidarr.import(1, "Angel", "FLAC");
    let files = kit.files();
    assert!(files.read().await);
    kit.pending.remember(PendingAlbum {
        foreign_album_id: "rg".into(),
        lidarr_artist_id: 5,
        ..Default::default()
    });
    assert_eq!(files.keeps(Path::new(&path)), None);
    kit.pending.forget("rg");
    assert_eq!(files.keeps(Path::new(&path)), Some(LIDARR_KEEPS));
}

#[tokio::test]
async fn nothing_is_off_limits_while_the_mode_is_off() {
    let kit = Kit::start(false).await;
    let files = kit.files();
    let asked = kit.lidarr.requests().len();
    assert!(files.read().await);
    assert!(!files.watches());
    assert_eq!(kit.lidarr.requests().len(), asked);
}

/// Switching the mode on reads Lidarr's folders at once.
#[tokio::test]
async fn switching_the_mode_on_reads_the_folders() {
    let kit = Kit::start(false).await;
    let theirs = kit.lidarr.import(1, "Angel", "FLAC");
    let files = kit.files();
    let stop = CancellationToken::new();
    let running = tokio::spawn(files.clone().run(stop.clone()));
    let mut on = (*kit.settings.current()).clone();
    on.lidarr.keeps_albums = true;
    kit.settings.set(on);
    crate::services::common::test_fakes::until(|| files.reads() == 1).await;
    assert_eq!(files.keeps(Path::new(&theirs)), Some(LIDARR_KEEPS));
    stop.cancel();
    running.await.expect("ended").expect("no failure");
}

/// Blank or unmappable RootFolderPath fails closed rather than treating Lidarr as empty, and
/// recovers once mapped.
#[tokio::test]
async fn blank_root_folder_stays_fail_closed_until_mapped() {
    let kit = Kit::start(true).await;
    let theirs = kit.lidarr.import(1, "Angel", "FLAC");
    let mut blank = (*kit.settings.current()).clone();
    blank.lidarr.root_folder_path = None;
    kit.settings.set(blank);

    let files = kit.files();
    assert!(!files.read().await);
    assert_eq!(files.keeps(Path::new(&theirs)), Some(LIDARR_SILENT));

    let mut fixed = (*kit.settings.current()).clone();
    fixed.lidarr.root_folder_path = Some("/data/music".into());
    kit.settings.set(fixed);
    assert!(files.read().await);
    assert_eq!(files.keeps(Path::new(&theirs)), Some(LIDARR_KEEPS));
}

/// When Lidarr is offline on restart, saved folders still guard Lidarr's songs while Octo's own
/// placed songs are read from the library and stay editable.
#[tokio::test]
async fn offline_restart_updates_octos_on_saved_folders() {
    let kit = Kit::start(true).await;
    let theirs = kit.lidarr.import(1, "Angel", "FLAC");
    let shared_kept = PathBuf::from(&theirs);
    let octos = shared_kept.with_file_name("02 - Octo.flac");
    std::fs::write(&octos, b"octo").expect("write octos");
    let octos_str = octos.to_string_lossy().into_owned();
    let kept_store = Arc::new(LidarrKeptAlbums::new(Some(kit.folder.path().join("kept.json"))));
    let client = Arc::new(LidarrClient::new(kit.settings.clone()));
    let music = LidarrArtistMusic::with_music_folder(
        client.clone(),
        kit.settings.clone(),
        MusicFolder::new(&kit.settings),
    );
    let initial = LidarrFiles::new(
        client.clone(),
        kit.settings.clone(),
        music.clone(),
        Arc::downgrade(&(kit.library.clone() as Arc<dyn ILocalLibraryService>)),
        kit.pending.clone(),
        kept_store.clone(),
    );
    assert!(initial.read().await);

    kit.library.by_tags.lock().push((
        "Massive Attack".into(),
        "Octo".into(),
        None,
        LocalSongMapping {
            external_provider: "soulseek".into(),
            external_id: "octo-song".into(),
            local_path: octos_str,
            ..Default::default()
        },
    ));
    kit.lidarr.set_down(true);

    let restarted = LidarrFiles::new(
        client,
        kit.settings.clone(),
        music,
        Arc::downgrade(&(kit.library.clone() as Arc<dyn ILocalLibraryService>)),
        kit.pending.clone(),
        kept_store,
    );
    assert!(!restarted.read().await);
    assert_eq!(restarted.keeps(&shared_kept), Some(LIDARR_KEEPS));
    assert_eq!(restarted.keeps(&octos), None);
}
