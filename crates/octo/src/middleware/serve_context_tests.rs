//! Which paths get a serve context, who it names (Family on and off, an API key), and that every
//! route is covered or left out with a reason.

use std::collections::HashSet;

use axum::body::Body;
use axum::http::Method;
use axum::response::IntoResponse;
use axum::routing::get;
use tower::ServiceExt;

use super::*;
use crate::app::{AppState, TestServices};
use crate::http::pipeline::{app_routes, build_with};
use crate::http::routes::RouteSet;
use crate::http::static_files::StaticAssets;

#[test]
fn covered_paths_are_the_song_answers() {
    for path in [
        "/rest/getPlaylist",
        "/rest/search3.view",
        "/api/song/abc",
        "/rest/getSong.view/",
    ] {
        assert!(covered(path), "{path}");
    }
    for path in [
        "/rest/stream",
        "/rest/stream.view",
        "/rest/getCoverArt",
        "/rest/scrobble.view",
        "/rest/importFile",
        "/admin/index.html",
        "///admin",
        "/dashboard",
        "///dashboard",
        "/api/admin/settings",
        "/api//admin/settings",
        "/family",
        "/api//family/settings",
        "/radio/stream/token",
        "/",
    ] {
        assert!(!covered(path), "{path}");
    }
    assert!(under("/api//admin/settings", "/api/admin"));
    assert!(!under("/api/administrator", "/api/admin"));
}

/// Every Subsonic route is covered unless it is on the exclusion list, and every name on the list
/// is a route.
#[test]
fn every_route_is_covered_or_left_out_with_a_reason() {
    // Relayed to Navidrome by the catch-all, with no route of their own.
    const RELAYED: &[&str] = &["getAvatar", "hls"];
    let templates = app_routes(&StaticAssets::default()).templates();
    let names: HashSet<String> = templates
        .iter()
        .filter_map(|template| rest_endpoint_name(template).map(str::to_string))
        .collect();
    for (name, why) in EXCLUDED {
        assert!(!why.is_empty());
        assert!(
            names.iter().any(|route| route.eq_ignore_ascii_case(name)) || RELAYED.contains(name),
            "{name} is on the exclusion list but is no route"
        );
        assert!(!covered(&format!("/rest/{name}.view")), "{name}");
    }
    for template in &templates {
        let Some(name) = rest_endpoint_name(template) else {
            continue;
        };
        let left_out = EXCLUDED
            .iter()
            .any(|(excluded, _)| name.eq_ignore_ascii_case(excluded));
        assert_eq!(covered(template), !left_out, "{template}");
    }
}

/// A probe route answering whether it ran inside a serve context, and for whom.
fn probe(state: AppState) -> crate::http::pipeline::App {
    let routes = RouteSet::new()
        .subsonic(
            "probeRows",
            get(|| async {
                match current() {
                    Some(context) => {
                        format!("in:{}:{}", context.user().unwrap_or(""), context.client).into_response()
                    }
                    None => "out".into_response(),
                }
            }),
        )
        .subsonic(
            "stream",
            get(|| async { if current().is_some() { "in" } else { "out" }.into_response() }),
        );
    build_with(state, routes)
}

async fn body_of(app: &crate::http::pipeline::App, uri: &str) -> String {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(uri)
                .body(Body::empty())
                .expect("a request"),
        )
        .await
        .expect("infallible");
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("a body");
    String::from_utf8_lossy(&bytes).into_owned()
}

#[tokio::test]
async fn with_family_off_the_context_names_u_and_the_client() {
    let state = AppState::for_tests_with(Default::default(), TestServices::default());
    let app = probe((*state).clone());
    assert_eq!(
        body_of(&app, "/rest/probeRows?u=alice&c=Octo").await,
        "in:alice:Octo"
    );
    assert_eq!(body_of(&app, "/rest/stream?u=alice&c=Octo").await, "out");
}

#[tokio::test]
async fn an_api_keys_owner_is_named_before_the_handler_runs() {
    use wiremock::matchers::any;
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let navidrome = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"{"subsonic-response":{"status":"ok","version":"1.16.1","tokenInfo":{"username":"erin"}}}"#,
            "application/json",
        ))
        .mount(&navidrome)
        .await;
    let state = AppState::for_tests_with(
        octo_core::settings::AppSettings {
            subsonic: octo_core::settings::SubsonicSettings {
                url: Some(navidrome.uri()),
                auto_detect_download_path: false,
                ..Default::default()
            },
            ..Default::default()
        },
        TestServices::default(),
    );
    let app = probe((*state).clone());
    assert_eq!(body_of(&app, "/rest/probeRows?apiKey=k1&c=x").await, "in:erin:x");
}

#[tokio::test]
async fn an_api_keys_owner_lookup_before_the_handler_tells_navidrome_who_asked() {
    use wiremock::matchers::any;
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let navidrome = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"{"subsonic-response":{"status":"ok","version":"1.16.1","tokenInfo":{"username":"erin"}}}"#,
            "application/json",
        ))
        .mount(&navidrome)
        .await;
    let state = AppState::for_tests_with(
        octo_core::settings::AppSettings {
            subsonic: octo_core::settings::SubsonicSettings {
                url: Some(navidrome.uri()),
                auto_detect_download_path: false,
                ..Default::default()
            },
            ..Default::default()
        },
        TestServices::default(),
    );
    let app = probe((*state).clone());
    let mut request = Request::builder()
        .method(Method::GET)
        .uri("/rest/probeRows?apiKey=k1&c=x")
        .header("X-Forwarded-For", "1.2.3.4")
        .body(Body::empty())
        .expect("a request");
    request
        .extensions_mut()
        .insert(axum::extract::ConnectInfo::<std::net::SocketAddr>(
            "203.0.113.9:50000".parse().expect("an address"),
        ));
    app.clone().oneshot(request).await.expect("infallible");
    let asked: Vec<_> = navidrome
        .received_requests()
        .await
        .expect("recording")
        .into_iter()
        .filter(|r| r.url.path() == "/rest/tokenInfo")
        .collect();
    assert!(!asked.is_empty());
    for request in &asked {
        let sent: Vec<String> = request
            .headers
            .get_all("x-forwarded-for")
            .iter()
            .map(|v| v.to_str().expect("text").to_string())
            .collect();
        assert_eq!(sent, ["203.0.113.9"]);
    }
}

#[tokio::test]
async fn a_form_body_is_read_within_the_gates_limit_and_handed_on() {
    let state = AppState::for_tests_with(Default::default(), TestServices::default());
    let routes = RouteSet::new().subsonic(
        "probeForm",
        axum::routing::post(|body: axum::body::Bytes| async move {
            let user = current()
                .and_then(|context| context.user().map(str::to_string))
                .unwrap_or_default();
            format!("{user}|{}", String::from_utf8_lossy(&body)).into_response()
        }),
    );
    let app = build_with((*state).clone(), routes);
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/rest/probeForm")
                .header("content-type", "application/x-www-form-urlencoded")
                .header("content-length", "17")
                .body(Body::from("u=bob&c=Symfonium"))
                .expect("a request"),
        )
        .await
        .expect("infallible");
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("a body");
    assert_eq!(String::from_utf8_lossy(&bytes), "bob|u=bob&c=Symfonium");
}

/// With Family on, the context names the caller the family gate read, never `u`: here the gate's
/// caller is put on the request as the gate puts it, and the layer runs alone.
#[tokio::test]
async fn with_family_on_the_context_names_the_gates_caller() {
    let state = AppState::for_tests_with(
        octo_core::settings::AppSettings {
            family: octo_core::settings::FamilySettings {
                enabled: true,
                ..Default::default()
            },
            ..Default::default()
        },
        TestServices::default(),
    );
    let app = axum::Router::<AppState>::new()
        .route(
            "/rest/probeRows",
            get(|| async {
                match current() {
                    Some(context) => {
                        let family = context.family.as_ref().map_or("", |caller| caller.user.as_str());
                        format!("in:{}:{family}", context.user().unwrap_or("")).into_response()
                    }
                    None => "out".into_response(),
                }
            }),
        )
        .layer(axum::middleware::from_fn_with_state(
            (*state).clone(),
            serve_context,
        ))
        .with_state((*state).clone());
    let mut request = Request::builder()
        .method(Method::GET)
        .uri("/rest/probeRows?u=impostor&c=x")
        .body(Body::empty())
        .expect("a request");
    request
        .extensions_mut()
        .insert(crate::services::family::FamilyCaller::unmanaged("fiona", false));
    let response = app.oneshot(request).await.expect("infallible");
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("a body");
    assert_eq!(String::from_utf8_lossy(&bytes), "in:fiona:fiona");
}

#[test]
fn shapes_follow_navidromes_client_rules() {
    let state = AppState::for_tests_with(Default::default(), TestServices::default());
    let context = |client: &str| ServeContext {
        user: Arc::new(OnceLock::new()),
        client: client.into(),
        user_agent: String::new(),
        octo_device: false,
        family: None,
        held: state.held_files(),
    };
    assert_eq!(context("DSub").song_shape(), ServeShape::Legacy);
    assert_eq!(
        context("DSub2").song_shape(),
        ServeShape::Full,
        "songs match exactly"
    );
    assert_eq!(
        context("Sub").album_shape(),
        ServeShape::Legacy,
        "albums by substring"
    );
    assert_eq!(
        context("").album_shape(),
        ServeShape::Legacy,
        "no client counts for albums"
    );
    assert_eq!(context("").song_shape(), ServeShape::Full);
    assert_eq!(context("SubMusic").song_shape(), ServeShape::Minimal);
    assert_eq!(
        context("SubMusic").album_shape(),
        ServeShape::Full,
        "minimal is songs only"
    );
    assert_eq!(context("Octo").song_shape(), ServeShape::Full);
    assert_eq!(context("playSub_iPhone12Pro").song_shape(), ServeShape::FileFacts);
    assert_eq!(context("play:Sub").song_shape(), ServeShape::FileFacts);
    assert_eq!(
        context("playSub_iPhone12Pro").album_shape(),
        ServeShape::FileFacts,
        "albums keep their keys too"
    );
    assert_eq!(context("DSub").album_shape(), ServeShape::Legacy);
    assert_eq!(context("Amperfy").song_shape(), ServeShape::Full);
}

#[test]
fn play_sub_is_known_by_its_client_or_its_user_agent() {
    assert!(needs_file_facts("playSub_iPhone12Pro", ""));
    assert!(needs_file_facts("PLAY:SUB", ""));
    assert!(
        needs_file_facts("test,playSub_iPhone12Pro", ""),
        "a repeated c reads as its values joined"
    );
    assert!(needs_file_facts(
        "",
        "playSub/4087 CFNetwork/3896.200.61 Darwin/27.2.0"
    ));
    assert!(!needs_file_facts("Feishin", "Mozilla/5.0 playSub-ish"));
    assert!(!needs_file_facts("", ""));
    assert!(!needs_file_facts("Symfonium", "Symfonium/12"));
}

#[tokio::test]
async fn a_sign_in_check_fills_an_empty_user_cell() {
    let state = AppState::for_tests_with(Default::default(), TestServices::default());
    let context = ServeContext {
        user: Arc::new(OnceLock::new()),
        client: "test".into(),
        user_agent: String::new(),
        octo_device: false,
        family: None,
        held: state.held_files(),
    };
    let seen = scope(context, async {
        note_user("carol");
        note_user("dave");
        current().and_then(|context| context.user().map(str::to_string))
    })
    .await;
    assert_eq!(seen.as_deref(), Some("carol"), "the first name stays");
}

/// The exclusion list is the reviewed one: a name added or dropped is a change someone has to
/// look at here.
#[test]
fn the_exclusion_list_is_the_reviewed_one() {
    let names: Vec<&str> = EXCLUDED.iter().map(|(name, _)| *name).collect();
    assert_eq!(
        names,
        [
            "stream",
            "download",
            "hls",
            "getTranscodeStream",
            "getCoverArt",
            "getAvatar",
            "scrobble",
            "importFile",
            "importText",
            "setCover",
            "setArtistImage",
            "getArtistImage",
            "getCoverCandidate",
            "octoConnectEvents",
            "octoConnectDevices",
            "octoConnectState",
            "octoConnectCommand",
            "octoConnectAck",
            "octoConnectTransfer",
            "octoConnectLeave",
            "octoConnectResume",
        ]
    );
    assert_eq!(
        LEFT_OUT,
        [
            "/admin",
            "/dashboard",
            "/api/admin",
            "/family",
            "/api/family",
            "/assets",
            "/radio"
        ]
    );
}

/// Every `/api` route is covered unless it sits under one of the reviewed left-out prefixes,
/// and every left-out `/api` prefix holds a route.
#[test]
fn every_api_route_is_covered_or_under_a_reviewed_prefix() {
    let templates = app_routes(&StaticAssets::default()).templates();
    let api: Vec<&String> = templates
        .iter()
        .filter(|template| under(template, "/api"))
        .collect();
    assert!(!api.is_empty(), "the routes hold /api paths");
    for template in &api {
        let left_out = LEFT_OUT.iter().any(|prefix| under(template, prefix));
        assert_eq!(covered(template), !left_out, "{template}");
    }
    for prefix in LEFT_OUT.iter().filter(|prefix| under(prefix, "/api")) {
        assert!(
            api.iter().any(|template| under(template, prefix)),
            "{prefix} is left out but holds no route"
        );
    }
}

/// A route on a path the serve context leaves out that reads rows fails the test: the guard's
/// panic goes through the pipeline's panic layer in test builds instead of becoming a 500.
#[tokio::test]
#[should_panic(expected = "no serve context")]
async fn a_route_reading_rows_where_the_context_is_left_out_fails_the_test() {
    let state = AppState::for_tests_with(Default::default(), TestServices::default());
    let reader = (*state).clone();
    let routes = RouteSet::new().subsonic(
        "stream",
        get(move || {
            let reader = reader.clone();
            async move {
                let _ = reader.row_facts("ext-soulseek-song-probe");
                "read".into_response()
            }
        }),
    );
    let app = build_with((*state).clone(), routes);
    body_of(&app, "/rest/stream?u=alice&c=x").await;
}
