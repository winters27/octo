//! The ownership check in Octo mode: the library's copy is found through library.db in this
//! process, never through the Navidrome address the settings still name.

use super::*;
use crate::services::library::navidrome_song_list::octo_fixture::OctoRig;
use crate::services::local::ILocalLibraryService;

#[tokio::test]
async fn octo_mode_finds_the_owned_copy_through_library_db_and_asks_no_navidrome() {
    let rig = OctoRig::new().await;
    let file = rig
        .song("s-halo", "Beyonce/Halo.flac", "Halo", "Beyonce", "I Am")
        .await;
    rig.missing("s-gone", "Beyonce/Lost.flac", "Lost", "Beyonce", "I Am")
        .await;
    let local: Arc<dyn ILocalLibraryService> = rig.local();
    let ownership = LibraryOwnership::new(
        rig.settings.clone(),
        Some(OwnershipNavidrome {
            identity: NavidromeIdentityService::new(rig.settings.clone(), reqwest::Client::new()),
            http: reqwest::Client::new(),
            resolver: rig.api.clone(),
        }),
        local,
    );

    let copy = ownership
        .find(Some("Beyonce"), Some("Halo"), Some(261), Some("I Am"))
        .await
        .expect("the library's copy");

    assert_eq!(copy.navidrome_id.as_deref(), Some("s-halo"));
    assert_eq!(copy.absolute_path, file.to_string_lossy());
    assert_eq!(copy.suffix, "flac");
    assert!(
        ownership
            .find(Some("Beyonce"), Some("Lost"), Some(261), Some("I Am"))
            .await
            .is_none(),
        "a song the library lost is not owned"
    );
    assert_eq!(rig.requests().await, 0, "Navidrome was not asked");
}
