//! A password change in Octo mode through the real routes: the sign-in a page load started its
//! work with, an open tab and another device keep re-checking the old password after the change,
//! and none of that locks the person out of the new one; real wrong guesses still lock.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Method, Request};
use http_body_util::BodyExt;
use octo_core::family::codes::subsonic_token;
use octo_core::settings::{AppSettings, ServerMode, ServerSettings, SubsonicSettings};
use serde_json::Value;
use tower::ServiceExt;

use crate::app::{AppState, TestServices};
use crate::http::pipeline::{App, app_routes, build_with};
use crate::http::static_files::StaticAssets;
use crate::services::accounts::{
    AccountAuthOutcome, AccountService, AccountThrottle, CreateUserInput, UserRoles,
};

const OLD_PASSWORD: &str = "OwnerPass123!";
const NEW_PASSWORD: &str = "Brand new pass 456";
const LOCKED: &str = "Too many failed authentication attempts";

/// The browser, on the same machine as Octo: the address Octo's own work is checked from too.
const BROWSER: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

struct OctoServer {
    state: octo_gate_ticket::Guarded<AppState>,
    app: App,
    _dir: tempfile::TempDir,
}

impl OctoServer {
    async fn start() -> OctoServer {
        let dir = tempfile::tempdir().expect("a temp dir");
        let settings = AppSettings {
            server: ServerSettings {
                mode: ServerMode::Octo,
                ..Default::default()
            },
            subsonic: SubsonicSettings {
                url: Some(String::new()),
                auto_detect_download_path: false,
                enable_search_discovery: false,
                ..Default::default()
            },
            ..Default::default()
        };
        let state = AppState::for_tests_with(
            settings,
            TestServices {
                config_dir: Some(dir.path().to_path_buf()),
                deezer_base_url: Some("http://127.0.0.1:1".to_string()),
                last_fm_base_url: Some("http://127.0.0.1:1".to_string()),
                ..Default::default()
            },
        );
        state
            .accounts
            .bootstrap_owner("owner", OLD_PASSWORD, Some("Owner"), Some("owner@octo.local"))
            .await
            .expect("the owner is made");
        let app = build_with((*state).clone(), app_routes(&StaticAssets::default()));
        OctoServer {
            state,
            app,
            _dir: dir,
        }
    }

    async fn send(&self, method: Method, uri: &str, form: Option<String>) -> Value {
        let mut request = Request::builder().method(method).uri(uri);
        if form.is_some() {
            request = request.header("content-type", "application/x-www-form-urlencoded");
        }
        let mut request = request
            .body(form.map_or_else(Body::empty, Body::from))
            .expect("a valid request");
        request
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::new(BROWSER, 50_000)));
        let response = self
            .app
            .clone()
            .oneshot(request)
            .await
            .expect("the app is infallible");
        let body = response
            .into_body()
            .collect()
            .await
            .expect("the body reads")
            .to_bytes();
        envelope(&body)
    }

    async fn shares(&self, sign_in: &str) -> Value {
        self.send(Method::GET, &format!("/rest/getShares?{sign_in}&f=json"), None)
            .await
    }

    async fn change_password(&self, sign_in: &str, new_password: &str) -> Value {
        let body = format!(
            "{sign_in}&f=json&username=owner&password=enc:{}",
            hex::encode(new_password.as_bytes())
        );
        self.send(Method::POST, "/rest/changePassword", Some(body)).await
    }

    /// One re-check Octo's own work makes with the sign-in it was started with, the way Made
    /// for you relays its walk: through the shared proxy, for nobody's request.
    async fn background_recheck(&self, session: &[(&str, String)]) -> Value {
        let reply = self
            .state
            .subsonic_proxy
            .relay("rest/ping", session.iter().map(|(k, v)| (*k, v.as_str())))
            .await
            .expect("the library server answers");
        envelope(&reply.body)
    }

    async fn stop(self) {
        self.state.accounts.close().await;
        self.state.user_data.close().await;
    }
}

fn envelope(body: &[u8]) -> Value {
    let document: Value = serde_json::from_slice(body)
        .unwrap_or_else(|_| panic!("a JSON answer: {}", String::from_utf8_lossy(body)));
    document["subsonic-response"].clone()
}

fn ok(envelope: &Value) {
    assert_eq!(envelope["status"], "ok", "{envelope}");
}

fn wrong_password(envelope: &Value) {
    assert_eq!(envelope["status"], "failed", "{envelope}");
    assert_eq!(envelope["error"]["code"], 40, "{envelope}");
    let message = envelope["error"]["message"].as_str().unwrap_or_default();
    assert!(!message.contains("Too many"), "counted as a guess: {envelope}");
}

fn refused(envelope: &Value) {
    assert_eq!(envelope["status"], "failed", "{envelope}");
}

fn locked(envelope: &Value) {
    assert_eq!(envelope["status"], "failed", "{envelope}");
    let message = envelope["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains(LOCKED), "not locked: {envelope}");
}

/// The web player's sign-in: one salt for the whole session, as `subsonic.js` keeps it.
fn session(password: &str, salt: &str) -> Vec<(&'static str, String)> {
    vec![
        ("u", "owner".to_string()),
        ("t", subsonic_token(password, salt)),
        ("s", salt.to_string()),
        ("v", "1.16.1".to_string()),
        ("c", "octo-web".to_string()),
        ("f", "json".to_string()),
    ]
}

fn query(session: &[(&str, String)]) -> String {
    session
        .iter()
        .filter(|(key, _)| *key != "f")
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join("&")
}

/// More stale re-checks than the throttle allows wrong tries.
const RECHECKS: usize = AccountThrottle::MAX_PER_ACCOUNT * 3;

#[tokio::test]
async fn work_a_page_load_started_never_locks_the_owner_out_of_a_new_password() {
    let server = OctoServer::start().await;
    let old_session = session(OLD_PASSWORD, "pageload01");
    ok(&server.shares(&query(&old_session)).await);
    ok(&server.background_recheck(&old_session).await);

    ok(&server.change_password(&query(&old_session), NEW_PASSWORD).await);

    for _ in 0..RECHECKS {
        wrong_password(&server.background_recheck(&old_session).await);
    }
    let new_session = session(NEW_PASSWORD, "afterchange");
    ok(&server.shares(&query(&new_session)).await);
    server.stop().await;
}

#[tokio::test]
async fn a_tab_or_device_still_on_the_old_password_never_locks_the_owner_out() {
    let server = OctoServer::start().await;
    ok(&server.shares(&query(&session(OLD_PASSWORD, "phone0000"))).await);
    ok(&server
        .change_password(&query(&session(OLD_PASSWORD, "laptop000")), NEW_PASSWORD)
        .await);

    for attempt in 0..RECHECKS {
        let phone = session(OLD_PASSWORD, &format!("phone{attempt:04}"));
        wrong_password(&server.shares(&query(&phone)).await);
    }
    ok(&server.shares(&query(&session(NEW_PASSWORD, "laptop001"))).await);
    server.stop().await;
}

#[tokio::test]
async fn old_password_tries_never_count_but_twenty_wrong_guesses_still_lock() {
    let server = OctoServer::start().await;
    ok(&server.shares(&query(&session(OLD_PASSWORD, "pageload01"))).await);
    ok(&server
        .change_password(&query(&session(OLD_PASSWORD, "pageload01")), NEW_PASSWORD)
        .await);
    for attempt in 0..RECHECKS {
        wrong_password(
            &server
                .shares(&query(&session(OLD_PASSWORD, &format!("old{attempt:04}"))))
                .await,
        );
    }

    for guess in 0..AccountThrottle::MAX_PER_ACCOUNT {
        let guess = session(&format!("Guess number {guess}"), &format!("guess{guess:04}"));
        refused(&server.shares(&query(&guess)).await);
    }
    locked(&server.shares(&query(&session(NEW_PASSWORD, "afterguess"))).await);
    locked(&server.shares(&query(&session(OLD_PASSWORD, "afterguess"))).await);
    server.stop().await;
}

#[tokio::test]
async fn twenty_wrong_guesses_at_the_door_lock_with_no_change_at_all() {
    let server = OctoServer::start().await;
    ok(&server.shares(&query(&session(OLD_PASSWORD, "pageload01"))).await);
    for guess in 0..AccountThrottle::MAX_PER_ACCOUNT {
        let guess = session(&format!("Guess number {guess}"), &format!("guess{guess:04}"));
        refused(&server.shares(&query(&guess)).await);
    }
    locked(&server.shares(&query(&session(OLD_PASSWORD, "afterguess"))).await);
    server.stop().await;
}

#[tokio::test]
async fn deleting_an_account_either_way_forgets_its_passwords() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let accounts = AccountService::new(dir.path(), octo_core::common::Clock::system());
    accounts
        .bootstrap_owner("owner", OLD_PASSWORD, None, None)
        .await
        .expect("the owner is made");
    let mut ids = Vec::new();
    for name in ["by-id", "by-name"] {
        let password = format!("{name} password 1");
        let made = accounts
            .create_user(CreateUserInput {
                username: name.to_string(),
                password: password.clone(),
                display_name: name.to_string(),
                email: String::new(),
                is_admin: false,
                roles: UserRoles::default(),
                library_ids: Vec::new(),
            })
            .await
            .expect("the account is made");
        let sign_in = [("u", name), ("p", password.as_str())]
            .into_iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect();
        assert!(matches!(
            accounts.authenticate_params(&sign_in, None, BROWSER).await,
            AccountAuthOutcome::Accepted(_)
        ));
        assert_eq!(accounts.throttle.earlier_passwords(&made.id, "other").len(), 1);
        ids.push(made.id);
    }

    accounts.delete_user_by_id(&ids[0]).await.expect("deleted by id");
    accounts
        .delete_user_by_username("by-name")
        .await
        .expect("deleted by name");
    for id in &ids {
        assert!(
            accounts.throttle.earlier_passwords(id, "other").is_empty(),
            "{id} kept"
        );
    }
    accounts.close().await;
}
