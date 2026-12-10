//! The song list in Octo mode: read from library.db, never from the Navidrome address the
//! settings still name.

use std::sync::Arc;

use octo_core::settings::{AppSettings, ServerMode, ServerSettings, SettingsStore, SubsonicSettings};

use super::octo_fixture::OctoRig;
use super::*;

#[tokio::test]
async fn octo_mode_lists_the_songs_of_library_db_and_asks_no_navidrome() {
    let rig = OctoRig::new().await;
    let halo = rig
        .song("s-halo", "Beyonce/Halo.flac", "Halo", "Beyonce", "I Am")
        .await;
    let sorry = rig.file("Beyonce/Sorry.flac");
    rig.row(
        "s-sorry",
        "Beyonce/Sorry.flac",
        "Sorry",
        "Beyonce",
        "Lemonade",
        "[00:01.00]sorry",
        "explicit",
    )
    .await;
    rig.missing("s-gone", "Beyonce/Gone.flac", "Gone", "Beyonce", "Lemonade")
        .await;
    let identity = NavidromeIdentityService::new(rig.settings.clone(), reqwest::Client::new());
    let http = reqwest::Client::new();

    let list = list_for(
        &rig.settings,
        Some(rig.store.clone()),
        Some(&identity),
        Some(&http),
        &rig.root.to_string_lossy(),
    )
    .await;

    assert!(list.asked && list.whole, "a list read whole");
    assert_eq!(list.songs.len(), 2, "the lost song is not listed");
    let halo = &list.songs[&full_path(&halo.to_string_lossy())];
    assert_eq!(halo.id.as_deref(), Some("s-halo"));
    assert_eq!(halo.artist.as_deref(), Some("Beyonce"));
    assert_eq!(halo.title.as_deref(), Some("Halo"));
    assert_eq!(halo.album.as_deref(), Some("I Am"));
    assert_eq!(halo.album_id.as_deref(), Some("album-of-s-halo"));
    assert_eq!(halo.duration, Some(261.0));
    assert_eq!(halo.explicit_status.as_deref(), Some(""));
    assert!(!halo.has_tag_lyrics() && !halo.missing);
    let sorry = &list.songs[&full_path(&sorry.to_string_lossy())];
    assert!(sorry.has_tag_lyrics());
    assert_eq!(sorry.explicit_status.as_deref(), Some("e"));
    assert_eq!(rig.requests().await, 0, "Navidrome was not asked");
}

#[tokio::test]
async fn octo_mode_without_the_library_open_asks_for_no_list_and_asks_no_navidrome() {
    let rig = OctoRig::new().await;
    rig.song("s-halo", "Beyonce/Halo.flac", "Halo", "Beyonce", "I Am")
        .await;
    let settings = Arc::new(SettingsStore::for_tests(AppSettings {
        server: ServerSettings {
            mode: ServerMode::Octo,
            ..Default::default()
        },
        subsonic: SubsonicSettings {
            url: Some(rig.fake.uri()),
            admin_username: Some("amy".to_string()),
            admin_password: Some("ApiPass123".to_string()),
            ..Default::default()
        },
        ..Default::default()
    }));
    settings.fix_startup_mode();
    let identity = NavidromeIdentityService::new(Arc::clone(&settings), reqwest::Client::new());
    let http = reqwest::Client::new();

    let listed = list_for(&settings, None, Some(&identity), Some(&http), "/music").await;

    assert!(!listed.asked && !listed.whole && listed.songs.is_empty());
    assert_eq!(rig.requests().await, 0, "Octo mode asked the Navidrome address");

    let base_url = settings.current().subsonic.url.clone();
    let _ = list(Some(&identity), Some(&http), base_url.as_deref(), "/music").await;
    assert!(
        rig.requests().await > 0,
        "the sign-in this test holds reaches the Navidrome address when Navidrome is asked"
    );
}

#[tokio::test]
async fn navidrome_mode_leaves_library_db_alone() {
    let rig = OctoRig::new().await;
    rig.song("s-halo", "Beyonce/Halo.flac", "Halo", "Beyonce", "I Am")
        .await;
    let settings = SettingsStore::for_tests(AppSettings::default());

    let list = list_for(&settings, Some(rig.store.clone()), None, None, "/music").await;

    assert!(
        list.songs.is_empty(),
        "Navidrome mode reads Navidrome's list, not library.db"
    );
    assert!(!list.asked);
}
