//! The lyrics page's library calls in Octo mode: library.db answers in this process, and the
//! Navidrome address the settings still name is never asked, even with a sign-in held for it.

use octo_core::settings::{AppSettings, ServerMode, ServerSettings, SubsonicSettings};
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::app::TestServices;
use crate::services::library::navidrome_song_list::octo_fixture::OctoRig;
use crate::services::library_server::in_process::InProcessLibrary;

#[tokio::test]
async fn octo_mode_admin_calls_never_reach_the_navidrome_address() {
    let fake = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(500))
        .mount(&fake)
        .await;
    let state = AppState::for_tests_with(
        AppSettings {
            server: ServerSettings {
                mode: ServerMode::Octo,
                ..Default::default()
            },
            subsonic: SubsonicSettings {
                url: Some(fake.uri()),
                ..Default::default()
            },
            ..Default::default()
        },
        TestServices::default(),
    );
    state.settings.fix_startup_mode();
    state
        .accounts
        .bootstrap_owner(
            "keeper",
            "KeeperPass123!",
            Some("Keeper"),
            Some("keeper@octo.local"),
        )
        .await
        .expect("the owner");
    assert!(
        state.navidrome_identity.get_scan_auth().is_some(),
        "the owner gives Octo a Subsonic sign-in it could send"
    );

    assert!(admin_subsonic(&state, "search3", "query=halo").await.is_none());
    assert_eq!(
        fake.received_requests().await.map_or(0, |asked| asked.len()),
        0,
        "admin_subsonic asked the Navidrome address"
    );
    let _ = admin_songs(&state, "halo").await;
    let _ = admin_song(&state, "s-halo").await;

    assert_eq!(fake.received_requests().await.map_or(0, |asked| asked.len()), 0);
}

#[tokio::test]
async fn octo_mode_a_library_song_reads_as_the_lyrics_page_expects() {
    let rig = OctoRig::new().await;
    rig.song("s-halo", "Beyonce/Halo.flac", "Halo", "Beyonce", "I Am")
        .await;
    let library = InProcessLibrary::new(rig.store.clone());

    let found = library.search_songs("Beyonce Halo", 25).await.expect("searches");
    let song = library.song("s-halo").await.expect("reads").expect("present");

    assert_eq!(
        found.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
        ["s-halo"]
    );
    let json = song_json(&song);
    assert_eq!(str_of(&json, "id").as_deref(), Some("s-halo"));
    assert_eq!(str_of(&json, "title").as_deref(), Some("Halo"));
    assert_eq!(str_of(&json, "artist").as_deref(), Some("Beyonce"));
    assert_eq!(str_of(&json, "album").as_deref(), Some("I Am"));
    assert_eq!(int_of(&json, "duration"), Some(261));
}
