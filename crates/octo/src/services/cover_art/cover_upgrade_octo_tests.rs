//! The cover upgrade in Octo mode: album names and the thumbnail come from library.db and the
//! album's folder, never from the Navidrome address the settings still name.

use async_trait::async_trait;

use super::*;
use crate::services::cover_art::album_cover_finder::FoundCover;
use crate::services::library::navidrome_song_list::octo_fixture::OctoRig;

struct NoFinder;

#[async_trait]
impl IAlbumCoverFinder for NoFinder {
    async fn find(&self, _query: &AlbumCoverQuery) -> Option<FoundCover> {
        None
    }
}

fn worker(rig: &OctoRig) -> CoverUpgradeWorker {
    let library: Arc<dyn ILocalLibraryService> = rig.local();
    CoverUpgradeWorker::new(
        Arc::new(CoverUpgradeStore::new(None)),
        Arc::new(CoverUpgradeJournal::new(Some(
            rig.dir.path().join("cover-upgrade-journal.jsonl"),
        ))),
        Arc::new(NoFinder),
        rig.settings.clone(),
        CoverUpgradeServices {
            library: Some(library),
            identity: Some(Arc::new(NavidromeIdentityService::new(
                rig.settings.clone(),
                reqwest::Client::new(),
            ))),
            http: Some(reqwest::Client::new()),
            write_gate: None,
        },
    )
}

#[tokio::test]
async fn octo_mode_the_thumbnail_is_read_in_process_and_asks_no_navidrome() {
    let rig = OctoRig::new().await;
    rig.cover_album().await;

    let (bytes, kind) = worker(&rig).album_cover("alb-1").await.expect("a picture");

    assert!(kind.starts_with("image/"), "{kind}");
    let (width, _) = cover_image::measure(&bytes).expect("an image");
    assert!(width > 0 && width <= 300, "{width}");
    assert!(worker(&rig).album_cover("nobody").await.is_none());
    assert_eq!(rig.requests().await, 0, "Navidrome was not asked");
}

#[tokio::test]
async fn octo_mode_the_album_of_each_file_comes_from_library_db_and_asks_no_navidrome() {
    let rig = OctoRig::new().await;
    let file = rig
        .song("s-halo", "Beyonce/Halo.flac", "Halo", "Beyonce", "I Am")
        .await;

    let albums = worker(&rig).navidrome_albums(&rig.root.to_string_lossy()).await;

    assert_eq!(
        albums
            .get(&full_path(&file.to_string_lossy()))
            .map(String::as_str),
        Some("album-of-s-halo")
    );
    assert_eq!(rig.requests().await, 0, "Navidrome was not asked");
}
