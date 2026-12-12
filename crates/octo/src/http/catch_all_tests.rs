//! The catch-all's faithful relay, through the whole pipeline, against a Navidrome stood in
//! for by wiremock.

use axum::http::{HeaderMap, Method};
use http_body_util::BodyExt;
use octo_core::settings::{AppSettings, SubsonicSettings};
use tower::ServiceExt;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::http::pipeline::{App, build_with};
use crate::http::routes::RouteSet;

fn state(url: &str) -> octo_gate_ticket::Guarded<AppState> {
    AppState::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            url: Some(url.to_string()),
            ..Default::default()
        },
        ..Default::default()
    })
}

fn app(state: &AppState) -> App {
    build_with(state.clone(), RouteSet::new())
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

async fn send(app: &App, method: Method, uri: &str, headers: &[(&str, &str)], body: &str) -> Reply {
    let mut req = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let res = app
        .clone()
        .oneshot(req.body(Body::from(body.to_string())).expect("request"))
        .await
        .expect("infallible");
    let (parts, body) = res.into_parts();
    let body = body.collect().await.expect("body").to_bytes();
    Reply {
        status: parts.status,
        headers: parts.headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    }
}

#[test]
fn octo_owned_paths_are_matched_as_the_controller_matched_them() {
    for (endpoint, owned) in [
        ("admin", true),
        ("administrator", true),
        ("Admin/nope.js", true),
        ("api/admin/whatever", true),
        ("API/ADMINISTRATOR", true),
        ("assets/x.png", true),
        ("Assets", false),
        ("favicon.ico", true),
        ("FAVICON.ICO", true),
        ("favicon.ico/x", false),
        ("player", true),
        ("player/nope.js", true),
        ("PLAYER/foo", true),
        ("//admin", true),
        ("//administrator", true),
        ("//dashboard", true),
        ("api//admin/settings", true),
        ("//api///admin/settings", true),
        ("api//family/settings", true),
        ("//family", true),
        ("//player", true),
        ("//assets/x.png", true),
        ("//assets", true),
        ("//favicon.ico", true),
        ("//favicon.ico/x", false),
        ("rest/ping", false),
        ("api/song", false),
    ] {
        assert_eq!(is_octo_owned(endpoint), owned, "{endpoint}");
    }
}

#[test]
fn the_endpoint_is_the_decoded_path_but_an_encoded_slash() {
    assert_eq!(endpoint_of("/rest/getFoo.view"), "rest/getFoo.view");
    assert_eq!(endpoint_of("/%61dmin/x"), "admin/x");
    assert_eq!(
        endpoint_of("/api/song/a%20b%2Fc%2fd%C3%A9"),
        "api/song/a b%2Fc%2fdé"
    );
    assert_eq!(endpoint_of("/"), "");
}

#[tokio::test]
async fn an_unknown_subsonic_call_is_relayed_with_its_status_body_and_allowlisted_headers() {
    let server = MockServer::builder().start().await;
    Mock::given(method("GET"))
        .and(path("/rest/getNothingAtAll"))
        .respond_with(
            ResponseTemplate::new(404)
                .insert_header("Vary", "Origin")
                .insert_header("X-Not-Allowlisted", "x")
                .set_body_raw("404 page not found\n", "text/plain; charset=utf-8"),
        )
        .mount(&server)
        .await;
    let app = state(&server.uri()).map(|s| app(&s));

    let r = send(
        &app,
        Method::GET,
        "/rest/getNothingAtAll?u=admin&id=A&id=B",
        &[],
        "",
    )
    .await;

    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_eq!(r.body, "404 page not found\n");
    assert_eq!(r.headers["content-type"], "text/plain; charset=utf-8");
    assert_eq!(r.headers["vary"], "Origin");
    assert!(!r.headers.contains_key("x-not-allowlisted"));
    // Written as a stream, so sent chunked rather than with a length.
    assert!(!r.headers.contains_key("content-length"));
    let sent = &server.received_requests().await.expect("recording")[0];
    // The repeated id goes upstream as the client sent it, not as "A,B".
    assert_eq!(sent.url.query(), Some("u=admin&id=A&id=B"));
}

#[tokio::test]
async fn a_method_the_routes_do_not_take_is_relayed_with_that_method() {
    let server = MockServer::start().await;
    Mock::given(method("DELETE"))
        .and(path("/rest/getAlbum"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(r#"{"subsonic-response":{}}"#, "application/json"),
        )
        .mount(&server)
        .await;
    let app = state(&server.uri()).map(|s| app(&s));

    let r = send(&app, Method::DELETE, "/rest/getAlbum?f=json&id=x", &[], "").await;

    assert_eq!(
        (r.status, r.body.as_str()),
        (StatusCode::OK, r#"{"subsonic-response":{}}"#)
    );
}

#[tokio::test]
async fn a_json_body_is_forwarded_as_sent_with_the_parameters_in_the_query() {
    let server = MockServer::builder().start().await;
    Mock::given(method("POST"))
        .and(path("/rest/getUser"))
        .and(query_param("username", "admin"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    let app = state(&server.uri()).map(|s| app(&s));
    let body = r#"{"u": "admin", "p": "pw", "f": "json", "username": "admin"}"#;

    let r = send(
        &app,
        Method::POST,
        "/rest/getUser",
        &[("Content-Type", "application/json")],
        body,
    )
    .await;

    // Nothing upstream sets a content type, so the answer is labeled by f.
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.headers["content-type"], "application/json");
    let sent = &server.received_requests().await.expect("recording")[0];
    assert_eq!(String::from_utf8_lossy(&sent.body), body);
    assert_eq!(sent.headers["content-type"], "application/json");
    assert_eq!(sent.url.query(), Some("u=admin&p=pw&f=json&username=admin"));
}

#[tokio::test]
async fn a_native_admin_login_passing_through_is_captured() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/auth/login"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "token": "jwt", "isAdmin": true, "username": "admin", "subsonicToken": "t", "subsonicSalt": "s",
        })))
        .mount(&server)
        .await;
    let state = state(&server.uri());
    let app = app(&state);

    let r = send(
        &app,
        Method::POST,
        "/auth/login",
        &[("Content-Type", "application/json")],
        r#"{"username":"admin","password":"pw"}"#,
    )
    .await;

    assert_eq!(r.status, StatusCode::OK);
    assert!(state.navidrome_identity.has_admin_identity());
    assert_eq!(
        state
            .navidrome_identity
            .username_for_native_token(Some("jwt"))
            .as_deref(),
        Some("admin")
    );
}

#[tokio::test]
async fn an_unreachable_navidrome_is_the_error_envelope() {
    let address = crate::services::test_support::refused_address();
    let app = state(&format!("http://{address}")).map(|s| app(&s));

    let r = send(&app, Method::GET, "/rest/getArtists?f=json", &[], "").await;

    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(
        r.body,
        format!(
            r#"{{"subsonic-response":{{"status":"failed","version":"1.16.1","error":{{"code":0,"message":"Error connecting to Subsonic server: Could not connect to {address}: the connection was refused."}}}}}}"#
        )
    );
}

#[tokio::test]
async fn octo_owned_paths_and_the_root_are_never_relayed() {
    let server = MockServer::builder().start().await;
    let app = state(&server.uri()).map(|s| app(&s));

    assert_eq!(
        send(&app, Method::GET, "/favicon.ico", &[], "").await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        send(&app, Method::POST, "/%61dmin/x", &[], "").await.status,
        StatusCode::NOT_FOUND
    );
    for uri in [
        "///admin",
        "///dashboard",
        "/api//admin/settings",
        "/api//family/settings",
    ] {
        assert_eq!(
            send(&app, Method::GET, uri, &[], "").await.status,
            StatusCode::NOT_FOUND,
            "{uri}"
        );
    }
    for method in [Method::GET, Method::HEAD] {
        assert_eq!(
            send(&app, method.clone(), "/", &[], "").await.status,
            StatusCode::FOUND,
            "{method} /"
        );
    }
    assert!(server.received_requests().await.expect("recording").is_empty());
}

/// #80: the bare address with another method binds an empty endpoint and is relayed to
/// Navidrome's own root; only GET and HEAD are redirected.
#[tokio::test]
async fn a_post_to_the_bare_address_is_relayed() {
    let server = MockServer::builder().start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(405).set_body_raw("nope", "text/plain"))
        .mount(&server)
        .await;
    let app = state(&server.uri()).map(|s| app(&s));

    let r = send(&app, Method::POST, "/", &[], "").await;

    assert_eq!(r.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(r.body, "nope");
    assert_eq!(server.received_requests().await.expect("recording").len(), 1);
}

// ---- savePlayQueue, read for the songs fetched ahead ------------------------------------------

/// A state with the songs fetched ahead on or off, and one outside song in its registry.
fn prefetch_state(url: &str, on: bool) -> (octo_gate_ticket::Guarded<AppState>, String) {
    let state = AppState::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            url: Some(url.to_string()),
            ..Default::default()
        },
        prefetch: octo_core::settings::PrefetchSettings {
            enabled: on,
            ..Default::default()
        },
        ..Default::default()
    });
    let outside = state.external_id_registry.register(
        octo_core::soulseek::soulseek_metadata_service::SoulseekRouting {
            kind: octo_core::soulseek::soulseek_metadata_service::RoutingKind::Song,
            artist: Some("Artist".into()),
            title: Some("Outside".into()),
            ..Default::default()
        },
    );
    (state, outside)
}

fn ok_json(body: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.to_string(), "application/json")
}

#[tokio::test]
async fn a_saved_play_queue_is_relayed_as_it_came_and_read_for_the_songs_fetched_ahead() {
    let server = MockServer::builder().start().await;
    Mock::given(path("/rest/savePlayQueue"))
        .respond_with(ok_json(r#"{"subsonic-response":{"status":"ok","saved":1}}"#))
        .mount(&server)
        .await;
    Mock::given(path("/rest/ping"))
        .respond_with(ok_json(r#"{"subsonic-response":{"status":"ok"}}"#))
        .mount(&server)
        .await;
    let uri = "/rest/savePlayQueue?id=lib-1&id=lib-2&id=lib-3&current=lib-2&u=alice&t=tok&s=salt&v=1.16.1&c=Octo&f=json";

    let (off, _) = prefetch_state(&server.uri(), false);
    let before = send(&app(&off), Method::GET, uri, &[], "").await;
    let (on, _) = prefetch_state(&server.uri(), true);
    let after = send(&app(&on), Method::GET, uri, &[], "").await;

    assert_eq!(after.status, before.status);
    assert_eq!(after.body, before.body);
    assert_eq!(
        after.headers.get("content-type"),
        before.headers.get("content-type")
    );
    crate::services::common::test_fakes::until(|| on.prefetch.saved_queue_of("alice").is_some()).await;
    let saved = on.prefetch.saved_queue_of("alice").expect("saved");
    assert_eq!(saved.ids, ["lib-1", "lib-2", "lib-3"]);
    assert_eq!(saved.current.as_deref(), Some("lib-2"));
}

#[tokio::test]
async fn a_saved_queue_that_starts_with_an_outside_song_is_answered_as_before_and_read() {
    let server = MockServer::builder().start().await;
    Mock::given(path("/rest/ping"))
        .respond_with(ok_json(r#"{"subsonic-response":{"status":"ok"}}"#))
        .mount(&server)
        .await;
    Mock::given(path("/rest/savePlayQueueByIndex"))
        .respond_with(ok_json(r#"{"subsonic-response":{"status":"ok"}}"#))
        .mount(&server)
        .await;

    let (off, outside) = prefetch_state(&server.uri(), false);
    let (on, outside_on) = prefetch_state(&server.uri(), true);
    assert_eq!(outside, outside_on, "the registry's ids are the routing's");
    let uri = format!(
        "/rest/savePlayQueueByIndex?id={outside}&currentIndex=0&u=alice&t=tok&s=salt&v=1.16.1&c=Octo&f=json"
    );
    let before = send(&app(&off), Method::GET, &uri, &[], "").await;
    let after = send(&app(&on), Method::GET, &uri, &[], "").await;
    assert_eq!(after.status, before.status);
    assert_eq!(after.body, before.body);
    crate::services::common::test_fakes::until(|| on.prefetch.saved_queue_of("alice").is_some()).await;
    let saved = on.prefetch.saved_queue_of("alice").expect("saved");
    assert_eq!(saved.ids, std::slice::from_ref(&outside));
    assert_eq!(saved.current.as_deref(), Some(outside.as_str()));
    assert_eq!(saved.current_index, Some(0));
}

#[tokio::test]
async fn a_saved_queue_with_a_refused_sign_in_is_not_read() {
    let server = MockServer::builder().start().await;
    Mock::given(path("/rest/ping"))
        .respond_with(ok_json(
            r#"{"subsonic-response":{"status":"failed","error":{"code":40,"message":"Wrong username or password"}}}"#,
        ))
        .mount(&server)
        .await;
    let (on, outside) = prefetch_state(&server.uri(), true);
    let uri = format!("/rest/savePlayQueue?id={outside}&u=mallory&t=bad&s=salt&v=1.16.1&c=x&f=json");
    send(&app(&on), Method::GET, &uri, &[], "").await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(on.prefetch.saved_queue_of("mallory").is_none());
}

fn counted_body(total: usize, read: Arc<std::sync::atomic::AtomicUsize>) -> Body {
    const CHUNK: usize = 64 * 1024;
    let chunks = total.div_ceil(CHUNK);
    let stream = futures::stream::iter((0..chunks).map(move |n| {
        let len = CHUNK.min(total - n * CHUNK);
        read.fetch_add(len, std::sync::atomic::Ordering::SeqCst);
        Ok::<_, std::io::Error>(bytes::Bytes::from(vec![b'a'; len]))
    }));
    Body::from_stream(stream)
}

async fn send_body(app: &App, uri: &str, content_type: &str, length: Option<usize>, body: Body) -> Reply {
    let mut req = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header("content-type", content_type);
    if let Some(length) = length {
        req = req.header("content-length", length.to_string());
    }
    let res = app
        .clone()
        .oneshot(req.body(body).expect("request"))
        .await
        .expect("infallible");
    let (parts, body) = res.into_parts();
    let body = body.collect().await.expect("body").to_bytes();
    Reply {
        status: parts.status,
        headers: parts.headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    }
}

#[tokio::test]
async fn rest_body_over_the_cap_is_refused_with_words_and_never_read_whole() {
    let state = state("http://127.0.0.1:9");
    let app = app(&state);
    let limit = crate::http::rest_body::REST_BODY_LIMIT;
    for uri in [
        "/rest/notAnAction.view?f=json",
        "/rest/getPlaylists.view?f=json",
        "/rest/download.view?f=json&id=1",
        "/rest/getTranscodeStream.view?f=json&mediaId=1",
    ] {
        for content_type in [
            "application/x-www-form-urlencoded",
            "application/json",
            "multipart/form-data; boundary=x",
        ] {
            let read = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let stated = send_body(
                &app,
                uri,
                content_type,
                Some(25 * 1024 * 1024),
                counted_body(25 * 1024 * 1024, Arc::clone(&read)),
            )
            .await;
            assert!(
                stated.body.contains("That request is too large."),
                "{uri} {content_type}: {}",
                stated.body
            );
            assert!(stated.body.contains("10"), "{uri}: {}", stated.body);
            assert!(
                stated.body.contains(r#""octoCode":"too_large""#),
                "{uri}: {}",
                stated.body
            );
            assert!(
                read.load(std::sync::atomic::Ordering::SeqCst) <= limit,
                "{uri} read past the cap"
            );
            let read = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let chunked = send_body(
                &app,
                uri,
                content_type,
                None,
                counted_body(2 * limit, Arc::clone(&read)),
            )
            .await;
            assert!(
                chunked.body.contains("That request is too large."),
                "{uri} chunked: {}",
                chunked.body
            );
            assert!(read.load(std::sync::atomic::Ordering::SeqCst) <= limit + 64 * 1024);
        }
    }
}

#[tokio::test]
async fn rest_body_of_one_mebibyte_is_read() {
    let state = state("http://127.0.0.1:9");
    let app = app(&state);
    let limit = crate::http::rest_body::REST_BODY_LIMIT;
    let read = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let reply = send_body(
        &app,
        "/rest/notAnAction.view?f=json",
        "application/octet-stream",
        Some(limit),
        counted_body(limit, Arc::clone(&read)),
    )
    .await;
    assert!(
        !reply.body.contains("That request is too large."),
        "{}",
        reply.body
    );
    assert_eq!(read.load(std::sync::atomic::Ordering::SeqCst), limit);
}

#[tokio::test]
async fn the_too_large_refusal_carries_its_octo_code_in_xml_too() {
    let state = state("http://127.0.0.1:9");
    let app = app(&state);
    let limit = crate::http::rest_body::REST_BODY_LIMIT;
    let read = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let reply = send_body(
        &app,
        "/rest/getPlaylists.view",
        "application/x-www-form-urlencoded",
        Some(2 * limit),
        counted_body(2 * limit, Arc::clone(&read)),
    )
    .await;
    assert!(
        reply.body.contains("That request is too large."),
        "{}",
        reply.body
    );
    assert!(reply.body.contains(r#"octoCode="too_large""#), "{}", reply.body);
    assert!(reply.body.contains(r#"status="failed""#), "{}", reply.body);
}

#[tokio::test]
async fn rest_body_sign_in_that_disagrees_with_the_query_is_refused() {
    let state = state("http://127.0.0.1:9");
    let app = app(&state);
    let reply = send(
        &app,
        Method::POST,
        "/rest/getPlaylists.view?u=a&p=x&f=json&v=1.16.1&c=t",
        &[("content-type", "application/x-www-form-urlencoded")],
        "u=intruder&p=x",
    )
    .await;
    assert!(reply.body.contains("Sign-in details disagree."), "{}", reply.body);
    assert!(reply.body.contains("40"), "{}", reply.body);
    let unregistered = send(
        &app,
        Method::POST,
        "/rest/notAnAction.view?u=a&p=x&f=json",
        &[("content-type", "application/json")],
        r#"{"u":"intruder"}"#,
    )
    .await;
    assert!(
        unregistered.body.contains("Sign-in details disagree."),
        "{}",
        unregistered.body
    );
}

/// The pipeline over every route Octo answers itself, so a `/rest` call reaches its own handler.
fn routed_app(state: &AppState) -> App {
    build_with(
        state.clone(),
        crate::http::pipeline::app_routes(&crate::http::static_files::StaticAssets::default()),
    )
}

/// The Subsonic error code of a JSON answer, if it is one.
fn error_code(body: &str) -> Option<i64> {
    let doc: serde_json::Value = serde_json::from_str(body).ok()?;
    doc.get("subsonic-response")?.get("error")?.get("code")?.as_i64()
}

const ROUTED: [&str; 6] = [
    "/rest/search3.view?f=json&query=a",
    "/rest/getTopSongs.view?f=json&artist=a",
    "/rest/download.view?f=json&id=1",
    "/rest/getTranscodeStream.view?f=json&mediaId=1",
    "/rest/unstar.view?f=json&id=1",
    "/rest/getStarred2.view?f=json",
];

#[tokio::test]
async fn rest_body_refusals_come_from_every_handler_family_with_words() {
    let state = state("http://127.0.0.1:9");
    let app = routed_app(&state);
    let limit = crate::http::rest_body::REST_BODY_LIMIT;
    for uri in ROUTED {
        let read = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let large = send_body(
            &app,
            uri,
            "application/x-www-form-urlencoded",
            Some(2 * limit),
            counted_body(2 * limit, Arc::clone(&read)),
        )
        .await;
        assert_eq!(
            large.status,
            StatusCode::OK,
            "{uri}: a Subsonic error, not a bare 413"
        );
        assert!(
            large.body.contains("That request is too large."),
            "{uri}: {}",
            large.body
        );
        assert_eq!(error_code(&large.body), Some(10), "{uri}: {}", large.body);
        assert!(
            read.load(std::sync::atomic::Ordering::SeqCst) <= limit,
            "{uri} read past the cap"
        );

        let joined = if uri.contains('?') { '&' } else { '?' };
        let disagree = send(
            &app,
            Method::POST,
            &format!("{uri}{joined}u=a&p=x&v=1.16.1&c=t"),
            &[("content-type", "application/x-www-form-urlencoded")],
            "u=intruder&p=x",
        )
        .await;
        assert_eq!(disagree.status, StatusCode::OK, "{uri}");
        assert!(
            disagree.body.contains("Sign-in details disagree."),
            "{uri}: {}",
            disagree.body
        );
        assert_eq!(error_code(&disagree.body), Some(40), "{uri}: {}", disagree.body);
    }
}

#[tokio::test]
async fn rest_body_over_the_cap_is_refused_with_words_while_a_hearts_mark_waits() {
    let state = state("http://127.0.0.1:9");
    state.star_on_arrival.remember_landed("ext-a", "nd-a", "alex");
    assert!(state.star_on_arrival.marks_anyone());
    let app = routed_app(&state);
    let limit = crate::http::rest_body::REST_BODY_LIMIT;
    let read = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let large = send_body(
        &app,
        "/rest/getAlbum.view?f=json&id=1&u=alex&p=pw&v=1.16.1&c=t",
        "application/x-www-form-urlencoded",
        Some(2 * limit),
        counted_body(2 * limit, Arc::clone(&read)),
    )
    .await;
    assert_eq!(large.status, StatusCode::OK, "a Subsonic error, not a bare 413");
    assert!(
        large.body.contains("That request is too large."),
        "{}",
        large.body
    );
    assert_eq!(error_code(&large.body), Some(10), "{}", large.body);
    assert!(read.load(std::sync::atomic::Ordering::SeqCst) <= limit);
}

#[tokio::test]
async fn a_large_body_outside_rest_keeps_the_relay_limit() {
    let state = state("http://127.0.0.1:9");
    let app = routed_app(&state);
    let size = 2 * crate::http::rest_body::REST_BODY_LIMIT;
    let read = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let reply = send_body(
        &app,
        "/api/song",
        "application/json",
        Some(size),
        counted_body(size, Arc::clone(&read)),
    )
    .await;
    assert!(
        !reply.body.contains("That request is too large."),
        "{}",
        reply.body
    );
    assert_ne!(reply.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        read.load(std::sync::atomic::Ordering::SeqCst),
        size,
        "the whole body was read for the relay"
    );
}

#[tokio::test]
async fn the_bare_address_follows_the_mode_octo_started_in() {
    let state = AppState::for_tests(AppSettings {
        server: octo_core::settings::ServerSettings {
            mode: octo_core::settings::ServerMode::Octo,
            ..Default::default()
        },
        ..Default::default()
    });
    state.settings.fix_startup_mode();
    let mut saved = (*state.settings.current()).clone();
    saved.server.mode = octo_core::settings::ServerMode::Navidrome;
    state.settings.set(saved);
    let app = app(&state);
    let reply = send(&app, Method::GET, "/", &[], "").await;
    let location = reply
        .headers
        .get("location")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert_eq!(
        location, "player/",
        "the saved Navidrome mode waits for a restart"
    );
}

// ---- The streamed relay -----------------------------------------------------------------------

use futures::StreamExt as _;

/// A Navidrome stand-in whose answer to every path is `headers`, then `first`, then waits until
/// the test sends the rest through the returned sender (dropping it ends the body). Also keeps
/// the request headers it saw.
#[allow(
    clippy::disallowed_methods,
    reason = "test harness hold points; no gate guard held"
)]
async fn gated_upstream(
    status: u16,
    headers: &'static [(&'static str, &'static str)],
    first: &'static str,
) -> (
    String,
    tokio::sync::mpsc::Sender<bytes::Bytes>,
    Arc<parking_lot::Mutex<Vec<HeaderMap>>>,
) {
    let (tx, rx) = tokio::sync::mpsc::channel::<bytes::Bytes>(4);
    let rx = Arc::new(tokio::sync::Mutex::new(Some(rx)));
    let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let seen_by_route = Arc::clone(&seen);
    let route = move |req: Request| {
        let rx = Arc::clone(&rx);
        let seen = Arc::clone(&seen_by_route);
        async move {
            seen.lock().push(req.headers().clone());
            let rest = rx.lock().await.take();
            let first_chunk = futures::stream::once(async move {
                Ok::<bytes::Bytes, std::io::Error>(bytes::Bytes::from_static(first.as_bytes()))
            });
            let rest = futures::stream::unfold(rest, |rest| async move {
                let mut rest = rest?;
                let chunk = rest.recv().await?;
                Some((Ok::<bytes::Bytes, std::io::Error>(chunk), Some(rest)))
            });
            let mut response = Response::new(Body::from_stream(first_chunk.chain(rest)));
            *response.status_mut() = StatusCode::from_u16(status).expect("a status");
            for (name, value) in headers {
                response
                    .headers_mut()
                    .insert(HeaderName::from_static(name), HeaderValue::from_static(value));
            }
            response
        }
    };
    let router = axum::Router::new().fallback(route);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a port");
    let address = listener.local_addr().expect("an address");
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (format!("http://{address}"), tx, seen)
}

/// Sends `uri` through the app and reads the answer's head and its first chunk, while the
/// upstream still holds the rest. Only a regression waits here: the passing path waits on the
/// upstream's first chunk, and the breaker is there so a buffered relay fails with words
/// instead of hanging.
async fn head_and_first_chunk(app: &App, method: Method, uri: &str) -> (Response, bytes::Bytes) {
    const HANG_BREAKER: std::time::Duration = std::time::Duration::from_secs(20);
    let read = async {
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("infallible");
        let (parts, mut body) = res.into_parts();
        let first = loop {
            match body.frame().await {
                Some(Ok(frame)) => {
                    if let Ok(data) = frame.into_data() {
                        break data;
                    }
                }
                other => panic!("the body ended before its first chunk: {other:?}"),
            }
        };
        (Response::from_parts(parts, body), first)
    };
    tokio::time::timeout(HANG_BREAKER, read)
        .await
        .expect("the download did not answer before its whole body arrived")
}

const AUTH: &str = "u=a&p=b&v=1.16.1&c=t";

#[tokio::test]
async fn a_library_download_streams_before_navidrome_finishes() {
    let (url, rest, _) = gated_upstream(
        200,
        &[
            ("content-type", "application/zip"),
            ("content-disposition", "attachment; filename=\"A.zip\""),
        ],
        "chunk one",
    )
    .await;
    let state = state(&url);
    let app = app(&state);
    let (res, first) =
        head_and_first_chunk(&app, Method::GET, &format!("/rest/download.view?id=al-1&{AUTH}")).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(&first[..], b"chunk one");
    assert_eq!(res.headers()["content-type"], "application/zip");
    assert_eq!(
        res.headers()["content-disposition"],
        "attachment; filename=\"A.zip\""
    );
    rest.send(bytes::Bytes::from_static(b" and two"))
        .await
        .expect("sent");
    drop(rest);
    let tail = res.into_body().collect().await.expect("the rest").to_bytes();
    assert_eq!(&tail[..], b" and two");
}

#[tokio::test]
async fn a_library_transcode_streams_the_same_way() {
    let (url, rest, _) = gated_upstream(200, &[("content-type", "audio/ogg")], "ogg one").await;
    let state = state(&url);
    let app = app(&state);
    let (_, first) = head_and_first_chunk(
        &app,
        Method::GET,
        &format!("/rest/getTranscodeStream.view?mediaId=s-1&{AUTH}"),
    )
    .await;
    assert_eq!(&first[..], b"ogg one");
    drop(rest);
}

#[tokio::test]
async fn a_download_in_another_case_streams_too() {
    let (url, rest, _) = gated_upstream(200, &[("content-type", "audio/flac")], "flac one").await;
    let state = state(&url);
    let app = app(&state);
    let (_, first) =
        head_and_first_chunk(&app, Method::GET, &format!("/rest/Download.view?id=s-1&{AUTH}")).await;
    assert_eq!(&first[..], b"flac one");
    drop(rest);
}

#[tokio::test]
async fn the_streamed_relay_never_sends_on_the_default_client() {
    let (url, rest, _) = gated_upstream(200, &[("content-type", "audio/flac")], "whole").await;
    drop(rest);
    // A default client that can send no plain http request at all: the relay must not use it.
    let unusable = reqwest::Client::builder()
        .https_only(true)
        .build()
        .expect("a client");
    let state = state(&url).map(|state| {
        let Ok(mut inner) = Arc::try_unwrap(state.inner) else {
            panic!("a fresh test state is held once");
        };
        inner.subsonic_proxy = SubsonicProxyService::with_clients(
            Arc::clone(&inner.settings),
            unusable,
            crate::services::http_client_factory::streaming_client(),
        );
        // The held files were built over the services the state was made with.
        inner.held_files = std::sync::OnceLock::new();
        let state = AppState {
            inner: Arc::new(inner),
        };
        state.rewire_held_files();
        state
    });
    let reply = send(
        &app(&state),
        Method::GET,
        &format!("/rest/download.view?id=s-1&{AUTH}"),
        &[],
        "",
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.body, "whole");
}

#[tokio::test]
async fn range_and_if_range_go_up_and_a_partial_answer_comes_back() {
    let (url, rest, seen) = gated_upstream(
        206,
        &[
            ("content-type", "audio/flac"),
            ("content-range", "bytes 0-4/100"),
            ("content-length", "5"),
        ],
        "abcde",
    )
    .await;
    drop(rest);
    let reply = send(
        &app(&state(&url)),
        Method::GET,
        &format!("/rest/download.view?id=s-1&{AUTH}"),
        &[("Range", "bytes=0-4"), ("If-Range", "\"etag-1\"")],
        "",
    )
    .await;
    assert_eq!(reply.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(reply.headers["content-range"], "bytes 0-4/100");
    assert_eq!(reply.headers["content-length"], "5");
    let asked = seen.lock()[0].clone();
    assert_eq!(asked["range"], "bytes=0-4");
    assert_eq!(asked["if-range"], "\"etag-1\"");
}

#[tokio::test]
async fn a_disabled_download_envelope_and_a_404_pass_through_unchanged() {
    let envelope =
        r#"{"subsonic-response":{"status":"failed","error":{"code":50,"message":"downloads are disabled"}}}"#;
    let (url, rest, _) = gated_upstream(200, &[("content-type", "application/json")], envelope).await;
    drop(rest);
    let reply = send(
        &app(&state(&url)),
        Method::GET,
        &format!("/rest/download.view?id=s-1&f=json&{AUTH}"),
        &[],
        "",
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.body, envelope);

    let (url, rest, _) = gated_upstream(404, &[("content-type", "text/plain")], "gone").await;
    drop(rest);
    let reply = send(
        &app(&state(&url)),
        Method::GET,
        &format!("/rest/download.view?id=s-1&{AUTH}"),
        &[],
        "",
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(reply.body, "gone");
}

#[tokio::test]
async fn head_on_a_library_song_keeps_its_length_and_type() {
    let (url, rest, _) = gated_upstream(
        200,
        &[("content-type", "audio/flac"), ("content-length", "1234")],
        "",
    )
    .await;
    drop(rest);
    let reply = send(
        &app(&state(&url)),
        Method::HEAD,
        &format!("/rest/stream.view?id=library-track&{AUTH}"),
        &[],
        "",
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.headers["content-length"], "1234");
    assert_eq!(reply.headers["content-type"], "audio/flac");
}

#[tokio::test]
async fn an_answer_with_no_type_gets_the_format_and_a_204_has_no_body() {
    let (url, rest, _) = gated_upstream(200, &[], "bare").await;
    drop(rest);
    let reply = send(
        &app(&state(&url)),
        Method::GET,
        &format!("/rest/download.view?id=s-1&f=json&{AUTH}"),
        &[],
        "",
    )
    .await;
    assert_eq!(reply.headers["content-type"], "application/json");

    let (url, rest, _) = gated_upstream(204, &[], "ignored").await;
    drop(rest);
    let reply = send(
        &app(&state(&url)),
        Method::GET,
        &format!("/rest/download.view?id=s-1&{AUTH}"),
        &[],
        "",
    )
    .await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT);
    assert!(reply.body.is_empty());
}
