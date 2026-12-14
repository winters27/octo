//! The admin door in front of a server that is not Navidrome: a stand-in for one that calls every
//! account an admin, as Plexsonic does, and can turn into Navidrome or stop answering.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use octo_core::common::Clock;
use octo_core::settings::{AppSettings, FamilySettings, SubsonicSettings};
use parking_lot::Mutex;
use serde_json::{Value, json};

use super::browse::{NAVIDROME_UNREACHABLE, NOT_NAVIDROME};
use super::test_app::{Reply, admin_write, app, get, send};
use crate::app::{AppState, TestServices};
use crate::controllers::family::WRITE_HEADER;
use crate::http::pipeline::App;
use crate::services::admin::{AdminRoleCheck, BrowseSessionStore};
use crate::services::subsonic::NavidromeProof;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Being {
    Plexsonic,
    Navidrome,
    Restarting,
}

struct MusicServer {
    being: Mutex<Being>,
    login_status: Mutex<Option<StatusCode>>,
    proof_pings: AtomicUsize,
    logins: AtomicUsize,
}

impl MusicServer {
    async fn serve(being: Being) -> (Arc<MusicServer>, String) {
        let server = Arc::new(MusicServer {
            being: Mutex::new(being),
            login_status: Mutex::new(None),
            proof_pings: AtomicUsize::new(0),
            logins: AtomicUsize::new(0),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a local port");
        let address = listener.local_addr().expect("an address");
        let routes = Router::new().fallback(answer).with_state(Arc::clone(&server));
        tokio::spawn(async move { axum::serve(listener, routes).await });
        (server, format!("http://{address}"))
    }

    fn becomes(&self, being: Being) {
        *self.being.lock() = being;
    }
}

fn json_answer(value: &Value) -> Response {
    (
        [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
        value.to_string(),
    )
        .into_response()
}

async fn answer(State(server): State<Arc<MusicServer>>, uri: Uri, body: Bytes) -> Response {
    let being = *server.being.lock();
    if being == Being::Restarting {
        return StatusCode::BAD_GATEWAY.into_response();
    }
    let kind = if being == Being::Navidrome {
        "navidrome"
    } else {
        "Plexsonic"
    };
    let query: Vec<(String, String)> =
        url::form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
            .into_owned()
            .collect();
    let user = query
        .iter()
        .find(|(name, _)| name == "u")
        .map(|(_, user)| user.clone());
    let envelope = |inner: Value| {
        let mut root = json!({
            "status": "ok", "version": "1.16.1", "type": kind, "serverVersion": "0.1.20", "openSubsonic": true,
        });
        for (name, value) in inner.as_object().expect("an object") {
            root[name] = value.clone();
        }
        json_answer(&json!({ "subsonic-response": root }))
    };
    match uri.path() {
        "/auth/login" => {
            server.logins.fetch_add(1, Ordering::SeqCst);
            if let Some(status) = *server.login_status.lock() {
                return status.into_response();
            }
            let sent: Value = serde_json::from_slice(&body).unwrap_or_default();
            if sent["password"] != "pw" {
                return StatusCode::UNAUTHORIZED.into_response();
            }
            json_answer(&json!({
                "id": "1", "name": sent["username"], "username": sent["username"], "isAdmin": true,
                "token": "t", "subsonicSalt": "s", "subsonicToken": "st",
            }))
        }
        "/api/user" if being == Being::Navidrome => {
            json_answer(&json!([{ "userName": "owner", "isAdmin": true }]))
        }
        "/rest/ping" if user.is_none() => {
            server.proof_pings.fetch_add(1, Ordering::SeqCst);
            envelope(json!({ "status": "failed", "error": { "code": 10, "message": "missing" } }))
        }
        "/rest/ping" => envelope(json!({})),
        "/rest/getUser" => envelope(json!({ "user": { "username": user, "adminRole": true } })),
        "/rest/getPlaylists" => {
            envelope(json!({ "playlists": { "playlist": [{ "id": "p1", "name": "Mine" }] } }))
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

struct Octo {
    server: Arc<MusicServer>,
    state: octo_gate_ticket::Guarded<AppState>,
    app: App,
    ahead: Arc<Mutex<chrono::TimeDelta>>,
    _config: tempfile::TempDir,
}

impl Octo {
    async fn before(being: Being) -> Octo {
        Self::with_sessions(being, |_| {}).await
    }

    async fn with_sessions(being: Being, prepare: impl FnOnce(&Path)) -> Octo {
        let config = tempfile::tempdir().expect("a temp dir");
        prepare(config.path());
        let (server, url) = MusicServer::serve(being).await;
        let state = AppState::for_tests_with(
            AppSettings {
                subsonic: SubsonicSettings {
                    url: Some(url.clone()),
                    auto_detect_download_path: false,
                    ..Default::default()
                },
                family: FamilySettings {
                    enabled: true,
                    ..Default::default()
                },
                ..Default::default()
            },
            TestServices {
                sign_in: Some("required".to_string()),
                config_dir: Some(config.path().to_path_buf()),
                raw_settings: vec![("Subsonic:Url".to_string(), url)],
                ..Default::default()
            },
        );
        let ahead = Arc::new(Mutex::new(chrono::TimeDelta::zero()));
        let clock = {
            let ahead = Arc::clone(&ahead);
            Clock::new(move || chrono::Utc::now() + *ahead.lock())
        };
        state.subsonic_proxy.navidrome_proof().set_clock(clock.clone());
        state.admin_role_check.set_clock(clock);
        let app = app((*state).clone());
        Octo {
            server,
            state,
            app,
            ahead,
            _config: config,
        }
    }

    fn later(&self, by: chrono::TimeDelta) {
        *self.ahead.lock() += by;
    }

    async fn sign_in(&self, user: &str, password: &str) -> Reply {
        let body = json!({ "username": user, "password": password }).to_string();
        admin_write(&self.app, Method::POST, "/api/admin/browse/auth", Some(&body)).await
    }

    async fn settings_with(&self, token: &str) -> StatusCode {
        send(
            &self.app,
            Method::GET,
            "/api/admin/settings",
            &[("X-Octo-Browse-Token", token)],
            None,
        )
        .await
        .status
    }

    async fn family_sign_in(&self, user: &str) -> Reply {
        let body = json!({ "username": user, "password": "pw" }).to_string();
        send(
            &self.app,
            Method::POST,
            "/api/family/auth",
            &[(WRITE_HEADER, "1")],
            Some(&body),
        )
        .await
    }
}

const SIGNED: &str = "u=stranger&p=pw&v=1.16.1&c=test&f=json";

/// Fails without the change because the stranger gets a 200 and a session cookie.
#[tokio::test]
async fn an_account_of_another_server_never_opens_the_dashboard() {
    let octo = Octo::before(Being::Plexsonic).await;
    let reply = octo.sign_in("stranger", "pw").await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "{}", reply.text());
    assert_eq!(reply.json()["error"], NOT_NAVIDROME);
    assert!(reply.header("set-cookie").is_none());
    assert_eq!(
        octo.server.logins.load(Ordering::SeqCst),
        0,
        "the password stays here"
    );

    let code = octo.state.admin_recovery_code.current().expect("a recovery code");
    let recovery = admin_write(
        &octo.app,
        Method::POST,
        "/api/admin/auth/recovery",
        Some(&json!({ "code": code }).to_string()),
    )
    .await;
    assert_eq!(recovery.status, StatusCode::OK, "the recovery code always works");
    let cookie = recovery
        .header("set-cookie")
        .and_then(|cookie| cookie.split(';').next())
        .expect("a session cookie")
        .to_string();
    let facts = send(
        &octo.app,
        Method::GET,
        "/api/admin/library-status",
        &[("Cookie", &cookie)],
        None,
    )
    .await;
    assert_eq!(facts.json()["isNavidrome"], false);
    let status = send(
        &octo.app,
        Method::GET,
        "/api/admin/status",
        &[("Cookie", &cookie)],
        None,
    )
    .await;
    let card = &status.json()["services"]["navidrome"];
    assert_eq!(
        (&card["ok"], &card["warning"]),
        (&json!(true), &json!(true)),
        "{card}"
    );

    octo.server.becomes(Being::Navidrome);
    octo.later(NavidromeProof::KEEP_NO);
    assert_eq!(octo.sign_in("owner", "pw").await.status, StatusCode::OK);
}

/// Fails without the change because every route below treats the stranger as an admin.
#[tokio::test]
async fn an_account_of_another_server_is_no_admin_in_the_apps_and_music_still_plays() {
    let octo = Octo::before(Being::Plexsonic).await;
    let downloads = get(&octo.app, &format!("/api/admin/downloads?{SIGNED}")).await;
    assert_eq!(downloads.status, StatusCode::FORBIDDEN, "{}", downloads.text());

    let actions = get(&octo.app, &format!("/rest/getLibraryActions?{SIGNED}")).await;
    let actions = &actions.json()["subsonic-response"]["libraryActions"];
    assert_eq!(
        (&actions["admin"], &actions["adminKnown"]),
        (&json!(false), &json!(true))
    );

    let address = get(&octo.app, &format!("/rest/getDashboardAddress?{SIGNED}")).await;
    assert_eq!(address.json()["subsonic-response"]["error"]["code"], 50);

    let family = octo.family_sign_in("stranger").await;
    assert_eq!(family.status, StatusCode::FORBIDDEN, "{}", family.text());
    assert_eq!(
        family.json()["error"],
        crate::controllers::family::account::NOT_NAVIDROME
    );
    assert_eq!(
        octo.server.logins.load(Ordering::SeqCst),
        0,
        "the family sign-in password never goes to a non-Navidrome server"
    );

    *octo.server.login_status.lock() = Some(StatusCode::NOT_FOUND);
    let family_404 = octo.family_sign_in("stranger").await;
    assert_eq!(family_404.status, StatusCode::FORBIDDEN, "{}", family_404.text());
    assert_eq!(
        family_404.json()["error"],
        crate::controllers::family::account::NOT_NAVIDROME
    );
    assert_eq!(octo.server.logins.load(Ordering::SeqCst), 0);
    *octo.server.login_status.lock() = None;

    octo.state.family_store.set_owner("owner");
    let as_owner = send(
        &octo.app,
        Method::GET,
        "/api/family/session?u=owner&p=pw&v=1.16.1&c=test",
        &[],
        None,
    )
    .await;
    assert_eq!(as_owner.json()["owner"], false, "{}", as_owner.text());

    let playlists = get(&octo.app, &format!("/rest/getPlaylists?{SIGNED}")).await;
    assert!(playlists.text().contains("Mine"), "{}", playlists.text());
    assert_eq!(
        octo.server.proof_pings.load(Ordering::SeqCst),
        1,
        "one question for them all"
    );

    octo.server.becomes(Being::Navidrome);
    octo.later(NavidromeProof::KEEP_NO);
    let downloads = get(&octo.app, &format!("/api/admin/downloads?{SIGNED}")).await;
    assert_eq!(downloads.status, StatusCode::OK);
    let actions = get(&octo.app, &format!("/rest/getLibraryActions?{SIGNED}")).await;
    assert_eq!(
        actions.json()["subsonic-response"]["libraryActions"]["admin"],
        true
    );
    assert_eq!(octo.family_sign_in("owner").await.json()["role"], "Owner");
}

#[tokio::test]
async fn a_navidrome_that_cannot_be_asked_is_not_called_something_else() {
    let octo = Octo::before(Being::Restarting).await;
    let reply = octo.sign_in("owner", "pw").await;
    assert_eq!(reply.status, StatusCode::BAD_GATEWAY);
    assert_eq!(reply.json()["error"], NAVIDROME_UNREACHABLE);
    octo.server.becomes(Being::Navidrome);
    assert_eq!(octo.sign_in("owner", "pw").await.status, StatusCode::OK);
}

/// Fails without the change because nothing tells an older sign-in of another server's account
/// from a real admin's.
#[tokio::test]
async fn an_older_sign_in_no_navidrome_vouched_for_ends_at_another_server() {
    let token = Arc::new(Mutex::new(String::new()));
    let minted = Arc::clone(&token);
    let octo = Octo::with_sessions(Being::Plexsonic, move |config| {
        *minted.lock() = older_sign_in(config);
    })
    .await;
    let token = token.lock().clone();
    assert_eq!(octo.settings_with(&token).await, StatusCode::UNAUTHORIZED);
    assert!(octo.state.browse_sessions.kind_of(Some(&token)).is_none());
}

#[tokio::test]
async fn a_sign_in_a_navidrome_vouched_for_stays_when_the_address_is_changed_by_mistake() {
    let token = Arc::new(Mutex::new(String::new()));
    let minted = Arc::clone(&token);
    let octo = Octo::with_sessions(Being::Navidrome, move |config| {
        *minted.lock() = older_sign_in(config);
    })
    .await;
    let older = token.lock().clone();
    let reply = octo.sign_in("owner", "pw").await;
    let newer = reply
        .header("set-cookie")
        .and_then(|cookie| cookie.split(';').next())
        .and_then(|cookie| cookie.split_once('='))
        .map(|(_, token)| token.to_string())
        .expect("a session cookie");
    assert_eq!(octo.settings_with(&older).await, StatusCode::OK);

    octo.server.becomes(Being::Plexsonic);
    for _ in 0..3 {
        octo.later(AdminRoleCheck::EVERY);
        assert_eq!(octo.settings_with(&older).await, StatusCode::OK);
        assert_eq!(octo.settings_with(&newer).await, StatusCode::OK);
    }
    assert_eq!(octo.sign_in("owner", "pw").await.status, StatusCode::FORBIDDEN);
}

/// A dashboard sign-in of `owner` as the file held it before sign-ins were vouched for.
fn older_sign_in(config: &Path) -> String {
    let file = config.join("browse-sessions.json");
    let token = BrowseSessionStore::new(Some(&file)).create("owner");
    let mut saved: Value =
        serde_json::from_str(&std::fs::read_to_string(&file).expect("the file")).expect("JSON");
    let vouched = saved[0]
        .as_object_mut()
        .expect("a session")
        .shift_remove("Vouched");
    assert_eq!(vouched, Some(json!(true)));
    std::fs::write(&file, saved.to_string()).expect("writes");
    token
}

#[tokio::test]
async fn family_sign_in_with_blank_url_returns_503_before_any_login() {
    let octo = Octo::before(Being::Plexsonic).await;
    let mut cleared = (*octo.state.settings.current()).clone();
    cleared.subsonic.url = None;
    octo.state.settings.set(cleared);
    let reply = octo.family_sign_in("owner").await;
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE, "{}", reply.text());
    assert!(
        reply.json()["error"]
            .as_str()
            .is_some_and(|words| words.contains("address")),
        "{}",
        reply.text()
    );
}

#[tokio::test]
async fn test_connection_and_settings_file_save_clear_the_kept_proof_at_once() {
    let octo = Octo::before(Being::Plexsonic).await;
    assert_eq!(octo.sign_in("owner", "pw").await.status, StatusCode::FORBIDDEN);

    let code = octo.state.admin_recovery_code.current().expect("a recovery code");
    let recovery = admin_write(
        &octo.app,
        Method::POST,
        "/api/admin/auth/recovery",
        Some(&json!({ "code": code }).to_string()),
    )
    .await;
    let cookie = recovery
        .header("set-cookie")
        .and_then(|cookie| cookie.split(';').next())
        .expect("a session cookie")
        .to_string();

    octo.server.becomes(Being::Navidrome);
    let url = octo
        .state
        .settings
        .current()
        .subsonic
        .url
        .clone()
        .expect("saved url");
    let tested = send(
        &octo.app,
        Method::POST,
        "/api/admin/navidrome/test",
        &[
            ("Cookie", &cookie),
            ("X-Octo-Admin", "1"),
            ("Content-Type", "application/json"),
        ],
        Some(&json!({ "url": url }).to_string()),
    )
    .await;
    assert_eq!(tested.status, StatusCode::OK, "{}", tested.text());
    assert_eq!(tested.json()["ok"], true);
    assert_eq!(
        octo.sign_in("owner", "pw").await.status,
        StatusCode::OK,
        "testing the saved address clears KEEP_NO right away"
    );

    octo.server.becomes(Being::Plexsonic);
    let saved_file = send(
        &octo.app,
        Method::PUT,
        "/api/admin/settings-file",
        &[
            ("Cookie", &cookie),
            ("X-Octo-Admin", "1"),
            ("If-Match", "*"),
            ("Content-Type", "application/json"),
        ],
        Some(&json!({ "Subsonic": { "Url": url } }).to_string()),
    )
    .await;
    assert_eq!(saved_file.status, StatusCode::OK, "{}", saved_file.text());
    assert_eq!(
        octo.sign_in("owner", "pw").await.status,
        StatusCode::FORBIDDEN,
        "saving settings.json clears KEEP right away"
    );
}

#[tokio::test]
async fn an_older_unvouched_sign_in_ends_during_the_unknown_retry_window_when_the_server_is_not_navidrome() {
    let token = Arc::new(Mutex::new(String::new()));
    let minted = Arc::clone(&token);
    let octo = Octo::with_sessions(Being::Restarting, move |config| {
        *minted.lock() = older_sign_in(config);
    })
    .await;
    let token = token.lock().clone();

    assert_eq!(
        octo.settings_with(&token).await,
        StatusCode::OK,
        "unreachable sets the 5-minute RETRY_UNKNOWN window without revoking"
    );
    octo.server.becomes(Being::Plexsonic);
    assert_eq!(
        octo.settings_with(&token).await,
        StatusCode::UNAUTHORIZED,
        "legacy unvouched session is revoked right away once OtherMusicServer answers"
    );
    assert!(octo.state.browse_sessions.kind_of(Some(&token)).is_none());
}
