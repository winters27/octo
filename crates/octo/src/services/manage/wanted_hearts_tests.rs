//! The live album-heart check: when only the person can say, and the answers it keeps.

use octo_core::settings::{AppSettings, SubsonicSettings};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::wanted_hearts::*;
use crate::app::AppState;
use crate::services::library::heart_ownership::{PersonAlbum, PersonAlbums};

#[tokio::test]
async fn without_a_navidrome_address_the_library_check_stands() {
    let state = AppState::for_tests(AppSettings::default());
    assert!(!only_the_person_can_say(&state).await);
}

async fn person_can_say_with_folders(folders: usize) -> bool {
    let navidrome = MockServer::start().await;
    let listed: Vec<Value> = (1..=folders)
        .map(|id| json!({"id": id, "name": format!("Folder {id}")}))
        .collect();
    Mock::given(method("GET"))
        .and(path("/rest/getMusicFolders"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "subsonic-response": {
                "status": "ok",
                "version": "1.16.1",
                "musicFolders": {"musicFolder": listed}
            }
        })))
        .mount(&navidrome)
        .await;
    let state = AppState::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            url: Some(navidrome.uri()),
            auto_detect_download_path: false,
            ..Default::default()
        },
        ..Default::default()
    });
    state.navidrome_identity.capture_login(
        br#"{"token":"jwt","isAdmin":true,"username":"scan","subsonicToken":"st","subsonicSalt":"ss"}"#,
    );
    assert!(
        state.navidrome_identity.get_scan_auth().is_some(),
        "the scan account is signed in"
    );
    only_the_person_can_say(&state).await
}

#[tokio::test]
async fn one_music_folder_leaves_the_album_check_to_the_scan_account() {
    assert!(
        !person_can_say_with_folders(1).await,
        "one folder: the scan account sees what the person sees"
    );
    assert!(
        person_can_say_with_folders(2).await,
        "two folders: only the person's own sign-in can say"
    );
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

#[tokio::test]
async fn live_heart_check_enforces_ttl_cap_and_user_purge_and_person_asks_prunes_stale_entries() {
    use std::time::{Duration, Instant};

    let state = AppState::for_tests(AppSettings::default());
    wire(&state);
    let check = LiveHeartCheck::new(&state);
    let t0 = Instant::now();

    check.hold_at("alice", "deezer", "old-album", true, t0);
    assert_eq!(check.held_of_at("alice", t0 + Duration::from_secs(60)).len(), 1);
    assert!(
        check.held_of_at("alice", t0 + HELD_TTL).is_empty(),
        "held hearts older than 1h must expire"
    );

    let total = MAX_HELD_HEARTS + 20;
    for i in 0..total {
        let user = format!("u{}", i % 16);
        let at = t0 + Duration::from_micros(i as u64);
        check.hold_at(&user, "deezer", &format!("al-{i}"), false, at);
    }
    let count_after_cap: usize = (0..16)
        .map(|u| {
            check
                .held_of_at(&format!("u{u}"), t0 + Duration::from_secs(1))
                .len()
        })
        .sum();
    assert_eq!(count_after_cap, MAX_HELD_HEARTS);

    let wired = state
        .heart_ownership
        .person_albums()
        .expect("wired person_albums");
    wired.hold("bob", "deezer", "bob-album", true);
    assert_eq!(wired.held_of("bob").len(), 1);
    state.user_data.purge_user("bob").await.expect("purge bob");
    assert!(
        wired.held_of("bob").is_empty(),
        "purge_user hook must clear held hearts for deleted user"
    );

    let asks = &state.wanted_wake.person_asks;
    asks.mark("carol");
    assert!(asks.take_due("carol", 1_000).is_some());
    asks.set_pending("carol", false);
    asks.replace(&[], 1_000 + super::wanted::PERSON_SETTLE_GAP_MS - 1);
    asks.mark("carol");
    assert!(
        asks.take_due("carol", 1_000 + super::wanted::PERSON_SETTLE_GAP_MS - 1)
            .is_none(),
        "throttle stays active within PERSON_SETTLE_GAP_MS"
    );
    asks.set_pending("carol", false);
    asks.replace(&[], 1_000 + super::wanted::PERSON_SETTLE_GAP_MS);
    asks.mark("carol");
    assert_eq!(
        asks.take_due("carol", 1_000 + super::wanted::PERSON_SETTLE_GAP_MS),
        Some(None),
        "stale last_ms entry must be evicted once PERSON_SETTLE_GAP_MS elapses"
    );
}

#[tokio::test]
async fn pruning_and_eviction_clear_person_asks_for_emptied_users() {
    use std::time::{Duration, Instant};

    let state = AppState::for_tests(AppSettings::default());
    let check = LiveHeartCheck::new(&state);
    let t0 = Instant::now();

    check.hold_at("alice", "deezer", "al-old", true, t0);
    assert_eq!(state.wanted_wake.person_asks.len(), 1);

    check.hold_at("bob", "deezer", "al-new", true, t0 + HELD_TTL);
    assert!(
        state.wanted_wake.person_asks.take_due("alice", 0).is_none(),
        "expired user must be cleared from person_asks when pruned during another user's hold"
    );
    assert_eq!(state.wanted_wake.person_asks.len(), 1);

    let t1 = t0 + HELD_TTL + Duration::from_secs(10);
    check.hold_at("victim", "deezer", "al-victim", false, t1);
    for i in 0..MAX_HELD_HEARTS {
        let user = format!("fill{}", i % 16);
        let at = t1 + Duration::from_micros((i + 1) as u64);
        check.hold_at(&user, "deezer", &format!("al-{i}"), false, at);
    }
    assert!(
        state.wanted_wake.person_asks.take_due("victim", 0).is_none(),
        "evicted user must be cleared from person_asks"
    );
    assert_eq!(state.wanted_wake.person_asks.len(), 16);
    assert!(
        check.held_of_at("victim", t1 + Duration::from_secs(1)).is_empty(),
        "victim must be evicted once MAX_HELD_HEARTS is exceeded"
    );

    check.hold_at(
        "  MixedCase  ",
        "deezer",
        "al-mixed",
        false,
        t1 + Duration::from_secs(2),
    );
    assert_eq!(state.wanted_wake.person_asks.len(), 17);
    check.release("mixedcase", "deezer", "al-mixed");
    assert_eq!(
        state.wanted_wake.person_asks.len(),
        16,
        "trimmed lowercase normalization must clear person_asks consistently across hold and release"
    );
}
