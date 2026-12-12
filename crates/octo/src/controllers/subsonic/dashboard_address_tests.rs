//! `getDashboardAddress` and the Family session's `dashboardPort`, on an install whose dashboard
//! has a port of its own and on one where it shares Octo's port. Requests come in on the main
//! port, where the web player and the Family page live.

use std::net::SocketAddr;

use axum::body::Body;
use axum::extract::{ConnectInfo, Request};
use axum::http::{Method, StatusCode};
use http_body_util::BodyExt;
use octo_core::settings::{AppSettings, ServerMode, ServerSettings};
use serde_json::{Value, json};
use tower::ServiceExt;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer};

use super::super::test_app::{navidrome_json, settings};
use crate::app::{AppState, TestServices};
use crate::http::pipeline::{App, build_with_port};
use crate::http::routes::RouteSet;
use crate::services::accounts::{CreateUserInput, UserRoles};
use crate::services::admin::deploy_facts::DeployFacts;
use crate::services::updates::native_install::InstallKind;

const ADMIN_PORT: u16 = 5275;
const OWNER_PASSWORD: &str = "OwnerPass123";
const LISTENER_PASSWORD: &str = "ListenerPass1";

/// The facts startup sets: the main listener on 8080, the dashboard on `admin_port` (0: shared).
fn facts(admin_port: u16) -> DeployFacts {
    DeployFacts {
        install: InstallKind::Docker,
        app_port_env: None,
        listener_port: 8080,
        admin_port,
    }
}

/// The dashboard address and Family routes behind the whole pipeline, split on `admin_port`.
fn app(state: &AppState, admin_port: u16) -> App {
    let routes = RouteSet::new()
        .merge(super::routes())
        .merge(crate::controllers::family::routes());
    build_with_port(state.clone(), routes, admin_port)
}

/// An Octo-mode server with the owner `owner` and the listener `ana`, started with the
/// dashboard on `admin_port`.
async fn octo_server(admin_port: u16) -> (octo_gate_ticket::Guarded<AppState>, tempfile::TempDir) {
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
        .bootstrap_owner("owner", OWNER_PASSWORD, Some("Owner"), None)
        .await
        .expect("the owner");
    state
        .accounts
        .create_user(CreateUserInput {
            username: "ana".to_string(),
            password: LISTENER_PASSWORD.to_string(),
            display_name: "Ana".to_string(),
            email: "ana@example.com".to_string(),
            is_admin: false,
            roles: UserRoles::default(),
            library_ids: vec![1],
        })
        .await
        .expect("a listener");
    state.deploy.set(facts(admin_port)).expect("facts are set once");
    (state, dir)
}

/// One answer: its status, the cookies it set and its body.
struct Answer {
    status: StatusCode,
    cookies: Vec<String>,
    body: String,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("not JSON ({e}): {}", self.body))
    }

    fn envelope(&self) -> Value {
        self.json()["subsonic-response"].clone()
    }
}

/// Sends one request from a home address on Octo's main port.
async fn ask(app: &App, method: Method, uri: &str, headers: &[(&str, &str)], body: &str) -> Answer {
    let mut request = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let mut request = request.body(Body::from(body.to_string())).expect("a request");
    let from: SocketAddr = "192.168.1.20:50000".parse().expect("an address");
    request.extensions_mut().insert(ConnectInfo(from));
    let response = app.clone().oneshot(request).await.expect("infallible");
    let (parts, body) = response.into_parts();
    let body = body.collect().await.expect("a body").to_bytes();
    Answer {
        status: parts.status,
        cookies: parts
            .headers
            .get_all("set-cookie")
            .iter()
            .filter_map(|value| value.to_str().ok().map(str::to_string))
            .collect(),
        body: String::from_utf8_lossy(&body).into_owned(),
    }
}

fn address_uri(user: &str, password: &str, format: &str) -> String {
    format!("/rest/getDashboardAddress?u={user}&p={password}&v=1.16.1&c=test&f={format}")
}

async fn dashboard_address(app: &App, user: &str, password: &str) -> Answer {
    ask(app, Method::GET, &address_uri(user, password, "json"), &[], "").await
}

/// The Family session of `user` after signing in on the Family page.
async fn family_session(app: &App, user: &str, password: &str) -> Value {
    let body = json!({ "username": user, "password": password }).to_string();
    let signed = ask(
        app,
        Method::POST,
        "/api/family/auth",
        &[("content-type", "application/json"), ("x-octo-family", "1")],
        &body,
    )
    .await;
    assert_eq!(signed.status, StatusCode::OK, "{}", signed.body);
    let cookie = signed
        .cookies
        .iter()
        .find(|cookie| cookie.starts_with("octo_family="))
        .and_then(|cookie| cookie.split(';').next())
        .expect("a family cookie")
        .to_string();
    let session = ask(
        app,
        Method::GET,
        "/api/family/session",
        &[("cookie", &cookie)],
        "",
    )
    .await;
    assert_eq!(session.status, StatusCode::OK, "{}", session.body);
    session.json()
}

/// Fails without the change: there is no `getDashboardAddress`, so the call falls to the
/// catch-all and carries no `dashboardAddress`.
#[tokio::test]
async fn on_a_split_install_an_admin_learns_the_dashboards_own_port() {
    let (state, _dir) = octo_server(ADMIN_PORT).await;
    let app = app(&state, ADMIN_PORT);
    let answer = dashboard_address(&app, "owner", OWNER_PASSWORD).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    let envelope = answer.envelope();
    assert_eq!(envelope["status"], "ok", "{envelope}");
    assert_eq!(
        envelope["dashboardAddress"],
        json!({ "split": true, "port": ADMIN_PORT })
    );
    let xml = ask(
        &app,
        Method::GET,
        &address_uri("owner", OWNER_PASSWORD, "xml"),
        &[],
        "",
    )
    .await;
    assert!(
        xml.body.contains(r#"<dashboardAddress split="true" port="5275""#),
        "{}",
        xml.body
    );
}

/// Fails without the change for the same reason; then guards that a shared install keeps the
/// same-origin link (no port to swap in).
#[tokio::test]
async fn on_a_shared_install_the_answer_says_the_dashboard_is_on_this_port() {
    let (state, _dir) = octo_server(0).await;
    let app = app(&state, 0);
    let envelope = dashboard_address(&app, "owner", OWNER_PASSWORD).await.envelope();
    assert_eq!(envelope["status"], "ok", "{envelope}");
    assert_eq!(
        envelope["dashboardAddress"],
        json!({ "split": false, "port": null })
    );
    let xml = ask(
        &app,
        Method::GET,
        &address_uri("owner", OWNER_PASSWORD, "xml"),
        &[],
        "",
    )
    .await;
    assert!(
        xml.body.contains(r#"<dashboardAddress split="false""#),
        "{}",
        xml.body
    );
    assert!(!xml.body.contains("port="), "{}", xml.body);
}

/// A listener, a wrong password and no sign-in at all are never told the port.
#[tokio::test]
async fn only_an_admin_is_told_where_the_dashboard_listens() {
    let (state, _dir) = octo_server(ADMIN_PORT).await;
    let app = app(&state, ADMIN_PORT);
    let listener = dashboard_address(&app, "ana", LISTENER_PASSWORD).await;
    assert_eq!(listener.envelope()["status"], "failed", "{}", listener.body);
    assert_eq!(listener.envelope()["error"]["code"], 50, "{}", listener.body);
    let wrong = dashboard_address(&app, "owner", "not-the-password").await;
    assert_eq!(wrong.envelope()["status"], "failed", "{}", wrong.body);
    let nobody = ask(
        &app,
        Method::GET,
        "/rest/getDashboardAddress?v=1.16.1&c=test&f=json",
        &[],
        "",
    )
    .await;
    assert_eq!(nobody.envelope()["status"], "failed", "{}", nobody.body);
    for answer in [&listener, &wrong, &nobody] {
        assert!(!answer.body.contains("5275"), "{}", answer.body);
        assert!(
            answer.envelope().get("dashboardAddress").is_none(),
            "{}",
            answer.body
        );
    }
}

/// In Navidrome mode the caller's own sign-in asks Navidrome whether they are an admin.
#[tokio::test]
async fn in_navidrome_mode_navidromes_admins_learn_the_port_and_listeners_do_not() {
    let nd = MockServer::start().await;
    for (user, admin) in [("nd-admin", true), ("bob", false)] {
        Mock::given(method("GET"))
            .and(path("/rest/getUser"))
            .and(query_param("u", user))
            .respond_with(navidrome_json(&format!(
                r#"{{"subsonic-response":{{"status":"ok","version":"1.16.1","type":"navidrome","user":{{"username":"{user}","adminRole":{admin}}}}}}}"#
            )))
            .mount(&nd)
            .await;
    }
    let state = AppState::for_tests(settings(&nd.uri()));
    state.deploy.set(facts(ADMIN_PORT)).expect("facts are set once");
    let app = app(&state, ADMIN_PORT);
    let admin = dashboard_address(&app, "nd-admin", "pw").await.envelope();
    assert_eq!(admin["status"], "ok", "{admin}");
    assert_eq!(admin["dashboardAddress"]["port"], ADMIN_PORT);
    let listener = dashboard_address(&app, "bob", "pw").await;
    assert_eq!(listener.envelope()["error"]["code"], 50, "{}", listener.body);
    assert!(!listener.body.contains("5275"), "{}", listener.body);
}

/// Fails without the change: the Family session carries no `dashboardPort`. The owner, who
/// gets the Server dashboard link, is given the port on a split install and null on a shared
/// one; an admin who is not the family's owner gets no link and no port.
#[tokio::test]
async fn the_family_owner_is_given_the_dashboards_port_only_on_a_split_install() {
    let (split, _split_dir) = octo_server(ADMIN_PORT).await;
    let split_app = app(&split, ADMIN_PORT);
    let owner = family_session(&split_app, "owner", OWNER_PASSWORD).await;
    assert_eq!(owner["owner"], true, "{owner}");
    assert_eq!(owner["dashboardPort"], ADMIN_PORT, "{owner}");

    let (shared, _shared_dir) = octo_server(0).await;
    let shared_app = app(&shared, 0);
    let owner = family_session(&shared_app, "owner", OWNER_PASSWORD).await;
    assert_eq!(owner["owner"], true, "{owner}");
    assert!(owner["dashboardPort"].is_null(), "{owner}");
    assert!(
        owner.get("dashboardPort").is_some(),
        "dashboardPort is sent, as null"
    );

    split.family_store.set_owner("someone-else");
    let not_owner = family_session(&split_app, "owner", OWNER_PASSWORD).await;
    assert_eq!(not_owner["owner"], false, "{not_owner}");
    assert!(not_owner["dashboardPort"].is_null(), "{not_owner}");
}
