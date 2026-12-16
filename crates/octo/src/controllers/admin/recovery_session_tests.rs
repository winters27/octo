//! The sign-in page's facts and words: the session answer per install kind (and the contract
//! fixture the page's tests read), whether Navidrome is set, the words each refusal says, where
//! the recovery code is logged, and the family alert keys.

use std::path::Path;

use axum::http::{Method, StatusCode};
use octo_core::settings::{AppSettings, SubsonicSettings};
use serde_json::{Value, json};
use tracing::Level;

use super::browse::{
    NAVIDROME_UNREACHABLE, NO_NAVIDROME_ADDRESS, NOT_AN_ADMIN, WRONG_RECOVERY_CODE, WRONG_SIGN_IN,
};
use super::test_app::{Reply, admin_write, app, get};
use crate::app::{AppState, TestServices};
use crate::http::pipeline::App;
use crate::services::admin::deploy_facts::DeployFacts;
use crate::services::test_support::{LogCapture, refused_address};
use crate::services::updates::native_install::InstallKind;

const FIXTURE: &str =
    include_str!("../../../../../wwwroot/admin/tests/fixtures/contract/browse-session.json");

/// Octo with the sign-in on, its state in `dir`, and Navidrome at `navidrome` (no address when
/// `None`).
fn state_in(dir: &Path, navidrome: Option<&str>) -> octo_gate_ticket::Guarded<AppState> {
    let settings = AppSettings {
        subsonic: SubsonicSettings {
            url: navidrome.map(str::to_string),
            auto_detect_download_path: false,
            ..Default::default()
        },
        ..Default::default()
    };
    AppState::for_tests_with(
        settings,
        TestServices {
            sign_in: Some("required".to_string()),
            config_dir: Some(dir.to_path_buf()),
            raw_settings: navidrome
                .map(|url| vec![("Subsonic:Url".to_string(), url.to_string())])
                .unwrap_or_default(),
            ..Default::default()
        },
    )
}

fn facts(install: InstallKind) -> DeployFacts {
    DeployFacts {
        install,
        app_port_env: None,
        listener_port: 8080,
        admin_port: 0,
    }
}

async fn recovery_sign_in(router: &App, code: &str) -> Reply {
    let body = json!({ "code": code }).to_string();
    admin_write(router, Method::POST, "/api/admin/auth/recovery", Some(&body)).await
}

async fn sign_in(router: &App, body: &str) -> Reply {
    admin_write(router, Method::POST, "/api/admin/browse/auth", Some(body)).await
}

/// The session answer with the code file's path written as the fixture writes it.
fn any_path(mut session: Value) -> Value {
    session["recoveryHint"]["file"] = json!("<any>");
    session
}

/// T-R6i. Fails without the change because the answer has no `navidromeSet`, `install` or
/// `recoveryHint`.
#[tokio::test]
async fn the_session_answer_matches_the_contract_fixture_for_every_install() {
    let fixture: Value = serde_json::from_str(FIXTURE).expect("the fixture is JSON");

    let dir = tempfile::tempdir().expect("a temp dir");
    let docker = state_in(dir.path(), None);
    docker
        .deploy
        .set(facts(InstallKind::Docker))
        .expect("facts are set once");
    let answer = get(&app((*docker).clone()), "/api/admin/browse/session")
        .await
        .json();
    assert_eq!(answer, fixture);

    for (install, log_command) in [
        (InstallKind::Native, json!("journalctl -u octo")),
        (InstallKind::Other, Value::Null),
    ] {
        let dir = tempfile::tempdir().expect("a temp dir");
        let state = state_in(dir.path(), None);
        state.deploy.set(facts(install)).expect("facts are set once");
        let file = state.admin_recovery_code.file_path().display().to_string();
        let answer = get(&app((*state).clone()), "/api/admin/browse/session")
            .await
            .json();
        assert_eq!(
            answer["recoveryHint"]["file"],
            file.as_str(),
            "{}",
            install.as_str()
        );
        assert!(Path::new(&file).is_absolute(), "{file}");
        let mut want = fixture.clone();
        want["install"] = json!(install.as_str());
        want["recoveryHint"] = json!({ "logCommand": log_command, "catCommand": null, "file": "<any>" });
        assert_eq!(any_path(answer), want, "{}", install.as_str());
    }
}

/// T-R6a. Fails without the change because neither answer carries `navidromeSet`.
#[tokio::test]
async fn the_session_and_the_recovery_answer_say_whether_navidrome_is_set() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let blank = state_in(dir.path(), None);
    let router = app(blank.clone());
    assert_eq!(
        get(&router, "/api/admin/browse/session").await.json()["navidromeSet"],
        false
    );
    let code = blank.admin_recovery_code.current().expect("a recovery code");
    let reply = recovery_sign_in(&router, &code).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    assert_eq!(reply.json()["recovery"], true);
    assert_eq!(reply.json()["navidromeSet"], false);

    let other_dir = tempfile::tempdir().expect("a temp dir");
    let set = state_in(other_dir.path(), Some("http://192.0.2.1:4533"));
    let router = app(set.clone());
    let session = get(&router, "/api/admin/browse/session").await.json();
    assert_eq!(session["navidromeSet"], true);
    // A state no startup set facts on reads as an other install.
    assert_eq!(session["install"], "other");
    assert!(session["recoveryHint"]["logCommand"].is_null());
    let code = set.admin_recovery_code.current().expect("a recovery code");
    assert_eq!(
        recovery_sign_in(&router, &code).await.json()["navidromeSet"],
        true
    );
}

/// T-R6b. Fails without the change because only the file's path is logged.
#[tokio::test]
async fn a_recovery_sign_in_with_no_address_logs_the_next_code_at_info() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let state = state_in(dir.path(), None);
    let router = app(state.clone());
    let code = state.admin_recovery_code.current().expect("a recovery code");
    let (logs, _guard) = LogCapture::start();
    let reply = recovery_sign_in(&router, &code).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    let next = state.admin_recovery_code.current().expect("the next code");
    assert_ne!(next, code);
    let info = logs.at(Level::INFO);
    assert!(info.iter().any(|line| line.contains(&next)), "{info:?}");
    let warnings = logs.at(Level::WARN);
    assert!(!warnings.iter().any(|line| line.contains(&next)), "{warnings:?}");
}

/// T-R6c (guard). With an address set, the next code is never logged.
#[tokio::test]
async fn with_an_address_set_the_next_code_is_never_logged() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let state = state_in(dir.path(), Some("http://192.0.2.1:4533"));
    let router = app(state.clone());
    let code = state.admin_recovery_code.current().expect("a recovery code");
    let (logs, _guard) = LogCapture::start();
    let reply = recovery_sign_in(&router, &code).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    let next = state.admin_recovery_code.current().expect("the next code");
    for level in [Level::TRACE, Level::DEBUG, Level::INFO, Level::WARN, Level::ERROR] {
        let lines = logs.at(level);
        assert!(
            !lines.iter().any(|line| line.contains(&next)),
            "{level}: {lines:?}"
        );
    }
}

/// T-R6d. Fails without the change because the words and their names do not exist. Rows 188
/// and 192 (a refused password, a non-admin) need a Navidrome that answers; their routes are
/// pinned by `admin_contract_tests.rs:941, 945`.
#[tokio::test]
async fn every_sign_in_refusal_says_the_contract_words() {
    assert_eq!(
        NO_NAVIDROME_ADDRESS,
        "Octo doesn't know your Navidrome address yet. Sign in with the recovery code from Octo's log, then add the address on Music server."
    );
    assert_eq!(
        NAVIDROME_UNREACHABLE,
        "Octo can't reach Navidrome to check your sign-in. If Navidrome is down or has moved, use the recovery code."
    );
    assert_eq!(
        WRONG_SIGN_IN,
        "That username or password is wrong. Use the one you sign in to Navidrome with."
    );
    assert_eq!(
        NOT_AN_ADMIN,
        "That account can't change Octo. Sign in with a Navidrome admin account. The first account made in Navidrome is one."
    );
    assert_eq!(
        WRONG_RECOVERY_CODE,
        "That isn't the recovery code. Each code works once. The newest is in the recovery code file, and Octo's log says where that file is."
    );

    let dir = tempfile::tempdir().expect("a temp dir");
    let blank_state = state_in(dir.path(), None);
    let blank = app((*blank_state).clone());
    let reply = sign_in(&blank, r#"{"username":"a","password":"b"}"#).await;
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(reply.json()["error"], NO_NAVIDROME_ADDRESS);

    let other_dir = tempfile::tempdir().expect("a temp dir");
    let closed = format!("http://{}", refused_address());
    let unreachable_state = state_in(other_dir.path(), Some(&closed));
    let unreachable = app((*unreachable_state).clone());
    let reply = sign_in(&unreachable, r#"{"username":"","password":""}"#).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(reply.json()["error"], "Username and password are required.");
    let reply = sign_in(&unreachable, r#"{"username":"a","password":"b"}"#).await;
    assert_eq!(reply.status, StatusCode::BAD_GATEWAY);
    assert_eq!(reply.json()["error"], NAVIDROME_UNREACHABLE);
    let reply = recovery_sign_in(&unreachable, "WRONG-WRONG-WRONG-WRONG").await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(reply.json()["error"], WRONG_RECOVERY_CODE);
}

/// T-R11a. Fails without the change because the two keys are listed only with the Family
/// section.
#[tokio::test]
async fn the_family_alert_keys_are_listed_with_family_off() {
    let state = AppState::for_tests(AppSettings::default());
    let settings = get(&app((*state).clone()), "/api/admin/settings").await.json();
    assert!(
        settings.get("Family").is_none(),
        "Family stays unlisted while unused"
    );
    let notifications = &settings["Notifications"];
    assert!(
        notifications["NotifyFamilyRequests"].is_boolean(),
        "{notifications}"
    );
    assert!(
        notifications["NotifyFamilyDevices"].is_boolean(),
        "{notifications}"
    );
    assert!(
        notifications["NotifyFamilyLeft"].is_boolean(),
        "{notifications}"
    );
}
