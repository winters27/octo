use octo_core::settings::AppSettings;

use super::super::host::{AttentionHost, Caller, Effect, LibraryRead};
use super::super::hub::AttentionHub;
use super::super::sql::LibraryFindings;
use super::super::{octo_codes, words};
use super::AppHost;
use super::library_read;
use crate::app::AppState;
use crate::services::accounts::Principal;
use crate::services::library::UpgradeAsk;

fn caller() -> Caller {
    Caller {
        username: "ana".to_string(),
        principal: Principal::System,
    }
}

#[tokio::test]
async fn a_server_without_its_own_library_says_so() {
    let state = AppState::for_tests(AppSettings::default());
    let host = AppHost::new((*state).clone());
    let hub = AttentionHub::new();
    let refused = hub.list(&host, None, None, 10).await.expect_err("no library");
    assert_eq!(
        (refused.code, refused.octo_code, refused.words.as_str()),
        (0, octo_codes::FAILED, words::NOT_OPEN)
    );
}

#[tokio::test]
async fn the_key_moves_when_an_upgrade_job_does() {
    let state = AppState::for_tests(AppSettings::default());
    let host = AppHost::new((*state).clone());
    let before = host.key().await;
    assert_eq!(host.key().await, before, "nothing moved");
    state
        .upgrade_queue
        .add(vec![UpgradeAsk::new("song-1")], "ana", "page", None);
    assert_ne!(host.key().await, before, "a new job moves the key");
}

#[tokio::test]
async fn a_door_this_server_lacks_says_not_ready_instead_of_nothing() {
    // Built with no Manage whatever mode the test settings start in.
    let state = AppState::for_tests(AppSettings::default()).map(|state| {
        let Ok(mut inner) = std::sync::Arc::try_unwrap(state.inner) else {
            panic!("a fresh test state is held once");
        };
        inner.manage = None;
        AppState {
            inner: std::sync::Arc::new(inner),
        }
    });
    let host = AppHost::new((*state).clone());
    for effect in [
        Effect::Trash {
            ids: vec!["s1".into()],
        },
        Effect::Join {
            lead: "s1".into(),
            moving: vec!["s2".into()],
        },
        Effect::EmptyTrash {
            items: vec![1],
            pool: vec![],
            app: 0,
        },
        // The Family trash goes through Manage too.
        Effect::EmptyTrash {
            items: vec![],
            pool: vec!["/m/.octo-trash/p.flac".into()],
            app: 0,
        },
        Effect::PutBackPool {
            path: "/m/.octo-trash/p.flac".into(),
        },
        // A test state registers no trash sweep, so the app trash has no door.
        Effect::EmptyTrash {
            items: vec![],
            pool: vec![],
            app: 2,
        },
        Effect::Retry {
            user: "ana".into(),
            key: "k1".into(),
            another: false,
        },
    ] {
        let refused = host.apply(effect.clone(), caller()).await.expect_err("no door");
        assert_eq!(
            (refused.octo_code, refused.words.as_str()),
            (octo_codes::NOT_READY, words::NOT_READY),
            "{effect:?}"
        );
    }
    let closed = host
        .apply(
            Effect::LookFor {
                lib: 1,
                dir: b"A".to_vec(),
            },
            caller(),
        )
        .await
        .expect_err("no running library");
    assert_eq!(closed.words, words::NOT_OPEN);
    for effect in [
        Effect::ReadAgain {
            lib: 1,
            rel: b"A/a.flac".to_vec(),
            id: "s1".into(),
            kind: "unreadable",
        },
        Effect::FindLyrics {
            ids: vec!["s1".into()],
        },
    ] {
        let refused = host
            .apply(effect.clone(), caller())
            .await
            .expect_err("no running library");
        assert_eq!(refused.words, words::NOT_OPEN, "{effect:?}");
    }
}

#[test]
fn a_library_read_that_fails_is_told_apart_from_a_library_that_is_not_open() {
    assert!(
        matches!(
            library_read(Err::<LibraryFindings, _>("database is locked")),
            LibraryRead::Failed
        ),
        "a failed read is not a closed library"
    );
    assert!(matches!(
        library_read(Ok::<_, &str>(LibraryFindings::default())),
        LibraryRead::Read(_)
    ));
}

#[tokio::test]
async fn the_trash_is_read_with_the_list_and_carries_no_end_date() {
    let state = AppState::for_tests(AppSettings::default());
    let host = AppHost::new((*state).clone());
    let trash = host.trash().await.expect("the trash");
    assert!(trash.run.is_empty() && trash.app.is_empty() && trash.pool.is_empty());
    let sources = host.gather().await;
    assert_eq!(sources.trash, trash, "the snapshot reads the same trash");
    assert!(sources.now_ms > 0, "the read time comes with it");
}
