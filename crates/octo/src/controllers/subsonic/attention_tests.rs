use axum::http::Method;
use octo_core::settings::{AppSettings, ServerMode, ServerSettings};

use super::super::test_app::{app, get, send};
use super::{done_json, failed_json, page_json, trash_json};
use crate::app::{AppState, TestServices};
use crate::services::accounts::{CreateUserInput, UpdateUserInput, UserRoles};
use crate::services::manage::attention::host::Done;
use crate::services::manage::attention::hub::{Page, TrashPage, TrashRow};
use crate::services::manage::attention::{Fix, Item, Refusal, octo_codes, words};

/// A server in Octo mode with an account store: the owner, the member `ana` and the admin `bo`.
async fn octo_server() -> (octo_gate_ticket::Guarded<AppState>, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("a temp dir");
    let settings = AppSettings {
        server: ServerSettings {
            mode: ServerMode::Octo,
            ..Default::default()
        },
        ..Default::default()
    };
    let state = AppState::for_tests_with(
        settings,
        TestServices {
            config_dir: Some(dir.path().to_path_buf()),
            ..Default::default()
        },
    );
    state
        .accounts
        .bootstrap_owner("owner", "OwnerPass123", Some("Owner"), None)
        .await
        .expect("the owner");
    for (name, is_admin) in [("ana", false), ("bo", true)] {
        state
            .accounts
            .create_user(CreateUserInput {
                username: name.to_string(),
                password: "ListenerPass1".to_string(),
                display_name: name.to_string(),
                email: format!("{name}@example.com"),
                is_admin,
                roles: UserRoles::default(),
                library_ids: vec![1],
            })
            .await
            .expect("an account");
    }
    (state, dir)
}

fn as_user(path: &str, user: &str, password: &str, rest: &str) -> String {
    format!("/rest/{path}?u={user}&p={password}&v=1.16.1&c=test{rest}")
}

#[tokio::test]
async fn a_navidrome_mode_server_answers_not_octo_before_anything_else() {
    let state = AppState::for_tests(AppSettings::default());
    let app = app(&state);
    let listed = get(&app, "/rest/getAttention?f=json").await;
    let acted = send(
        &app,
        Method::POST,
        "/rest/attentionAction?f=json&kind=missing&key=song:a&action=dismiss",
        &[],
        "",
    )
    .await;
    for reply in [listed, acted] {
        let envelope = reply.envelope();
        assert_eq!(envelope["status"], "failed");
        assert_eq!(envelope["error"]["code"], 0);
        assert_eq!(envelope["error"]["octoCode"], octo_codes::NOT_OCTO);
        assert_eq!(
            envelope["error"]["message"],
            "This needs Octo to run its own library"
        );
    }
}

#[tokio::test]
async fn an_xml_caller_gets_the_plain_error() {
    let state = AppState::for_tests(AppSettings::default());
    let reply = get(&app(&state), "/rest/getAttention").await;
    let text = reply.text();
    assert!(text.contains("status=\"failed\""), "{text}");
    assert!(text.contains("This needs Octo to run its own library"), "{text}");
}

#[tokio::test]
async fn an_octo_server_answers_an_xml_ask_with_code_10() {
    let (state, _dir) = octo_server().await;
    let reply = get(
        &app(&state),
        &as_user("getAttention", "owner", "OwnerPass123", "&f=xml"),
    )
    .await;
    let text = reply.text();
    assert!(text.contains("status=\"failed\""), "{text}");
    assert!(text.contains("code=\"10\""), "{text}");
    assert!(text.contains("Ask for this with f=json."), "{text}");
}

#[tokio::test]
async fn only_an_active_admin_gets_past_the_admin_check() {
    let (state, _dir) = octo_server().await;
    let app = app(&state);
    let listed = |user: &str| as_user("getAttention", user, "ListenerPass1", "&f=json");

    let member = get(&app, &listed("ana")).await.envelope();
    assert_eq!(member["error"]["code"], 50);
    assert_eq!(member["error"]["octoCode"], octo_codes::NOT_ADMIN);
    assert_eq!(
        member["error"]["message"],
        "Only an admin can change the library."
    );
    let acted = send(
        &app,
        Method::POST,
        &as_user(
            "attentionAction",
            "ana",
            "ListenerPass1",
            "&f=json&kind=missing&key=song:a&action=dismiss",
        ),
        &[],
        "",
    )
    .await
    .envelope();
    assert_eq!(acted["error"]["code"], 50, "a fix asks the same");

    // Past the check, a test server's list says its library is not open
    let admin = get(&app, &listed("bo")).await.envelope();
    assert_eq!(admin["error"]["octoCode"], octo_codes::FAILED);
    assert_eq!(admin["error"]["message"], words::NOT_OPEN);
    let owner = get(&app, &as_user("getAttention", "owner", "OwnerPass123", "&f=json"))
        .await
        .envelope();
    assert_eq!(
        owner["error"]["message"],
        words::NOT_OPEN,
        "the owner is an admin"
    );

    state
        .accounts
        .update_user_by_username(
            "bo",
            UpdateUserInput {
                is_admin: Some(false),
                ..Default::default()
            },
        )
        .await
        .expect("demoted");
    let demoted = get(&app, &listed("bo")).await.envelope();
    assert_eq!(demoted["error"]["code"], 50, "every call reads the account again");
}

#[tokio::test]
async fn a_member_never_gets_the_trash_or_its_family_rows() {
    let (state, _dir) = octo_server().await;
    let app = app(&state);
    let member = get(
        &app,
        &as_user("getAttention", "ana", "ListenerPass1", "&f=json&kind=trash"),
    )
    .await
    .envelope();
    assert_eq!(member["error"]["code"], 50);
    assert!(member.get("attention").is_none(), "no rows, no counts");
    let put_back = send(
        &app,
        Method::POST,
        &as_user(
            "attentionAction",
            "ana",
            "ListenerPass1",
            "&f=json&kind=trash&key=pool:/m/.octo-trash/p.flac&action=restore",
        ),
        &[],
        "",
    )
    .await
    .envelope();
    assert_eq!(
        put_back["error"]["code"], 50,
        "a Family file is not put back by a member"
    );
}

#[test]
fn a_fix_answers_its_state_and_a_lyrics_batch_its_counts() {
    let fixed = done_json(&Done::fixed("Removed from the library."));
    assert_eq!(fixed["state"], "fixed");
    assert!(fixed["runId"].is_null());
    assert!(fixed.get("found").is_none() && fixed.get("looked").is_none());
    let run = done_json(&Done::run("r1".to_string(), "Moving it to the library's trash."));
    assert_eq!(
        (run["runId"].as_str(), run["state"].as_str()),
        (Some("r1"), Some("fixed"))
    );
    let batch = done_json(&Done {
        counts: Some((3, 50)),
        ..Done::words("Found lyrics for 3 of 50 songs.")
    });
    assert_eq!(batch["state"], "started");
    assert_eq!(
        (batch["found"].as_u64(), batch["looked"].as_u64()),
        (Some(3), Some(50))
    );
}

#[test]
fn a_refusal_carries_its_octo_code() {
    let value = failed_json(&Refusal::changed());
    let error = &value["subsonic-response"]["error"];
    assert_eq!(error["code"], 70);
    assert_eq!(error["octoCode"], "attention_changed");
    assert_eq!(error["message"], "This changed. Refresh to see it now.");
    assert_eq!(value["subsonic-response"]["openSubsonic"], true);
}

#[test]
fn a_page_answers_the_keys_the_player_reads() {
    let mut item = Item::new("missing", "song:a".to_string());
    item.title = "A".to_string();
    item.fixes = vec![Fix::fine()];
    let item = item.seal();
    let page = Page {
        counts: vec![("missing", 1), ("no-cover", 0)],
        trash: 3,
        total: 1,
        items: vec![item.clone()],
        next: Some("0|song:a".to_string()),
        capped: vec!["missing"],
    };
    let value = page_json(&page);
    assert_eq!(value["counts"]["missing"], 1);
    assert_eq!(value["counts"]["trash"], 3);
    assert_eq!(value["total"], 1);
    assert_eq!(value["next"], "0|song:a");
    assert_eq!(value["capped"][0], "missing");
    let shown = &value["items"][0];
    assert_eq!(shown["kind"], "missing");
    assert_eq!(shown["check"], item.check.as_str());
    assert_eq!(shown["songIds"], serde_json::json!([]));
    assert_eq!(shown["fixes"][0]["id"], "dismiss");
    assert_eq!(
        shown["fixes"][0]["does"],
        "Hides it from this list. Nothing in the library changes."
    );
    assert!(
        shown.get("target").is_none(),
        "the server's target stays on the server"
    );
    assert!(shown.get("members").is_none());

    let trash = TrashPage {
        counts: vec![("missing", 1)],
        total: 1,
        rows: vec![TrashRow {
            key: "run:r1:4".to_string(),
            source: "run",
            song_id: "s4".to_string(),
            title: "Four".to_string(),
            artist: "Artist".to_string(),
            album: "Album".to_string(),
            removed_by: "ana".to_string(),
            removed_at: 7,
            run_id: Some("r1".to_string()),
            item: Some(4),
            blocks_downloads: false,
        }],
        next: None,
        run_count: 1,
        app_count: 2,
        pool_count: 4,
    };
    let value = trash_json(&trash);
    assert_eq!(value["counts"]["trash"], 7, "every trash counts on the chip");
    assert_eq!(value["trash"]["runCount"], 1);
    assert_eq!(value["trash"]["appCount"], 2);
    assert_eq!(value["trash"]["poolCount"], 4);
    assert!(
        value["trash"].get("keepDays").is_none(),
        "nothing leaves the trash on its own"
    );
    let row = &value["trash"]["rows"][0];
    assert!(row.get("daysLeft").is_none());
    assert_eq!(row["removedAt"], 7);
    assert_eq!(row["runId"], "r1");
    assert_eq!(row["item"], 4);
    assert_eq!(row["blocksDownloads"], false);
    assert!(value["trash"]["next"].is_null());
}
