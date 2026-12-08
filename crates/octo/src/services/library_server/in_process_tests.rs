//! The in-process reads of Octo's own library: search, one song and a picture, all from
//! `library.db` with no request to the Navidrome address the settings still name.

use super::in_process::InProcessLibrary;
use crate::services::library::navidrome_song_list::octo_fixture::OctoRig;

#[tokio::test]
async fn in_process_search_finds_present_songs_only() {
    let rig = OctoRig::new().await;
    rig.song("s-halo", "Beyonce/Halo.flac", "Halo", "Beyonce", "I Am")
        .await;
    rig.missing("s-gone", "Beyonce/Lost.flac", "Lost", "Beyonce", "I Am")
        .await;
    let library = InProcessLibrary::new(rig.store.clone());

    let found = library.search_songs("Halo", 25).await.expect("the search runs");
    let lost = library.search_songs("Lost", 25).await.expect("the search runs");

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].id, "s-halo");
    assert_eq!(found[0].title, "Halo");
    assert!(lost.is_empty(), "a song the library lost is not found: {lost:?}");
    assert_eq!(rig.requests().await, 0, "Navidrome was not asked");
}

#[tokio::test]
async fn in_process_song_reads_one_song_by_id() {
    let rig = OctoRig::new().await;
    rig.song("s-halo", "Beyonce/Halo.flac", "Halo", "Beyonce", "I Am")
        .await;
    let library = InProcessLibrary::new(rig.store.clone());

    let song = library
        .song("s-halo")
        .await
        .expect("the read runs")
        .expect("the song");
    let nobody = library.song("nobody").await.expect("the read runs");

    assert_eq!(song.id, "s-halo");
    assert_eq!(song.artist, "Beyonce");
    assert_eq!(song.album, "I Am");
    assert!(nobody.is_none());
    assert_eq!(rig.requests().await, 0, "Navidrome was not asked");
}

#[tokio::test]
async fn in_process_cover_reads_the_album_folder_picture() {
    let rig = OctoRig::new().await;
    rig.cover_album().await;
    let library = InProcessLibrary::new(rig.store.clone());

    let cover = library.cover("al-alb-1", Some(300)).await.expect("a picture");

    assert!(cover.content_type.starts_with("image/"), "{}", cover.content_type);
    assert!(!cover.bytes.is_empty());
    assert!(library.cover("al-nobody", Some(300)).await.is_none());
    assert_eq!(rig.requests().await, 0, "Navidrome was not asked");
}
