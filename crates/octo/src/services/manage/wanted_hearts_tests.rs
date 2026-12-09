//! The live album-heart check: when only the person can say, and the answers it keeps.

use octo_core::settings::AppSettings;

use super::wanted_hearts::*;
use crate::app::AppState;
use crate::services::library::heart_ownership::{PersonAlbum, PersonAlbums};

#[tokio::test]
async fn without_a_navidrome_address_the_library_check_stands() {
    let state = AppState::for_tests(AppSettings::default());
    assert!(!only_the_person_can_say(&state).await);
}

#[tokio::test]
async fn an_answer_is_taken_once_and_a_held_heart_marks_its_person() {
    let state = AppState::for_tests(AppSettings::default());
    let check = LiveHeartCheck::new(&state);
    check.note("Alice", "deezer", "mezzanine", PersonAlbum::Missing);
    assert!(matches!(
        check.take("alice", "deezer", "mezzanine"),
        Some(PersonAlbum::Missing)
    ));
    assert!(check.take("alice", "deezer", "mezzanine").is_none(), "taken once");
    check.hold("alice", "deezer", "mezzanine", true);
    check.hold("alice", "deezer", "mezzanine", true);
    assert_eq!(
        check.held_of("ALICE"),
        vec![("deezer".to_string(), "mezzanine".to_string(), true)]
    );
    assert!(
        state.wanted_wake.person_asks.take_due("alice", 0).is_some(),
        "the next call settles it"
    );
    check.release("alice", "deezer", "mezzanine");
    assert!(check.held_of("alice").is_empty());
}

#[tokio::test]
async fn a_chain_taking_its_answer_settles_the_held_heart() {
    let state = AppState::for_tests(AppSettings::default());
    let check = LiveHeartCheck::new(&state);
    check.hold("alice", "deezer", "mezzanine", true);
    check.note("alice", "deezer", "mezzanine", PersonAlbum::Missing);
    assert!(check.take("alice", "deezer", "mezzanine").is_some());
    assert!(
        check.held_of("alice").is_empty(),
        "no later call asks about it again"
    );
}
