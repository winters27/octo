//! The library manager's wiring as a client sees it: the extension list per caller and mode, the
//! throttle on the credentials it checks, and a Family class for every Manage route.

use std::collections::BTreeSet;

use axum::body::Body;
use axum::http::{Method, StatusCode};
use octo_core::family::endpoints::{EndpointClass, rest_class, rest_endpoint_name};
use octo_core::settings::{AppSettings, ServerMode, ServerSettings};
use serde_json::Value;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer};

use super::test_app::*;
use crate::app::AppState;
use crate::http::pipeline::App;
use crate::services::accounts::{CreateUserInput, UserRoles};
use crate::services::manage::image_in::is_upload_endpoint;
use crate::services::manage::test_fixture::Fixture;

const LIST: &str = "/rest/getOpenSubsonicExtensions?f=json&v=1.16.1&c=test";

fn names(reply: &Reply) -> Vec<String> {
    reply.envelope()["openSubsonicExtensions"]
        .as_array()
        .expect("an extension list")
        .iter()
        .filter_map(|e| e["name"].as_str().map(str::to_string))
        .collect()
}

fn has(names: &[String], name: &str) -> bool {
    names.iter().any(|n| n == name)
}

/// An Octo-mode app with the owner (an admin) and lee (a listener).
async fn octo_app() -> (octo_gate_ticket::Guarded<AppState>, App) {
    let state = AppState::for_tests(AppSettings {
        server: ServerSettings {
            mode: ServerMode::Octo,
            ..Default::default()
        },
        ..Default::default()
    });
    state.settings.fix_startup_mode();
    state
        .accounts
        .bootstrap_owner("owner", "OwnerPass123", None, None)
        .await
        .expect("the owner");
    state
        .accounts
        .create_user(CreateUserInput {
            username: "lee".to_string(),
            password: "ListenPass123".to_string(),
            display_name: "Lee".to_string(),
            email: "lee@example.com".to_string(),
            is_admin: false,
            roles: UserRoles::default(),
            library_ids: vec![],
        })
        .await
        .expect("a listener");
    let app = app(&state);
    (state, app)
}

#[tokio::test]
async fn octo_mode_lists_the_library_to_everyone_and_manage_to_admins() {
    let (_state, app) = octo_app().await;

    let anonymous = names(&get(&app, LIST).await);
    let listener = names(&get(&app, &format!("{LIST}&u=lee&p=ListenPass123")).await);
    let admin = names(&get(&app, &format!("{LIST}&u=owner&p=OwnerPass123")).await);

    for list in [&anonymous, &listener, &admin] {
        assert!(has(list, "octoLibrary") && has(list, "octoWanted"), "{list:?}");
    }
    assert!(!has(&anonymous, "octoManage"), "{anonymous:?}");
    assert!(!has(&listener, "octoManage"), "{listener:?}");
    assert!(has(&admin, "octoManage"), "{admin:?}");
}

#[tokio::test]
async fn twenty_one_bad_tries_are_throttled_and_still_get_the_listener_list() {
    let (_state, app) = octo_app().await;

    for attempt in 1..=21 {
        let reply = get(&app, &format!("{LIST}&u=owner&p=wrong")).await;
        assert_eq!(reply.envelope()["status"], "ok", "attempt {attempt}");
        let list = names(&reply);
        assert!(
            has(&list, "octoLibrary") && has(&list, "octoWanted"),
            "attempt {attempt}: {list:?}"
        );
        assert!(!has(&list, "octoManage"), "attempt {attempt}: {list:?}");
    }
    // The right password now meets the throttle: still no admin list.
    let list = names(&get(&app, &format!("{LIST}&u=owner&p=OwnerPass123")).await);
    assert!(!has(&list, "octoManage"), "{list:?}");
}

#[tokio::test]
async fn navidrome_mode_lists_wanted_only() {
    let navidrome = MockServer::start().await;
    Mock::given(any())
        .respond_with(navidrome_json(
            r#"{"subsonic-response":{"status":"ok","version":"1.16.1","type":"navidrome","openSubsonic":true,"openSubsonicExtensions":[]}}"#,
        ))
        .mount(&navidrome)
        .await;
    let state = AppState::for_tests(settings(&navidrome.uri()));
    state.settings.fix_startup_mode();
    let app = app(&state);

    let list = names(&get(&app, &format!("{LIST}&u=owner&p=whatever")).await);

    assert!(has(&list, "octoWanted"), "{list:?}");
    assert!(!has(&list, "octoLibrary"), "{list:?}");
    assert!(!has(&list, "octoManage"), "{list:?}");
    assert!(state.manage.is_none());
}

#[test]
fn every_manage_route_has_a_family_class_and_the_manager_is_admin_only() {
    let names: Vec<String> = super::manage::routes()
        .templates()
        .into_iter()
        .filter_map(|template| rest_endpoint_name(&template).map(str::to_string))
        .collect();
    assert!(!names.is_empty());
    let unclassified: Vec<&String> = names.iter().filter(|name| rest_class(name).is_none()).collect();
    assert!(unclassified.is_empty(), "no family class: {unclassified:?}");
    let admin_only: Vec<&String> = names
        .iter()
        .filter(|name| ADMIN_ONLY.contains(&name.as_str()))
        .collect();
    assert!(!admin_only.is_empty(), "{names:?}");
    for name in admin_only {
        assert_eq!(rest_class(name), Some(EndpointClass::Admin), "{name}");
    }
}

/// The Manage routes whose Family class is Admin, each once.
fn admin_routes() -> BTreeSet<String> {
    super::manage::routes()
        .templates()
        .into_iter()
        .filter_map(|template| rest_endpoint_name(&template).map(str::to_string))
        .filter(|name| rest_class(name) == Some(EndpointClass::Admin))
        .collect()
}

/// The `subsonic-response` of a JSON answer; None for any other answer.
fn answer_of(reply: &Reply) -> Option<Value> {
    if reply.status != StatusCode::OK {
        return None;
    }
    let body: Value = serde_json::from_str(&reply.text()).ok()?;
    Some(body["subsonic-response"].clone())
}

#[tokio::test]
async fn a_listener_calling_any_admin_manage_action_in_octo_mode_gets_code_50_not_admin() {
    let fixture = Fixture::start().await;
    fixture.user("bob", false, &[1]).await;
    assert!(fixture.state.settings.startup_mode().is_octo());
    assert!(
        fixture.state.manage.is_some(),
        "Octo mode builds the manage service"
    );
    let app = app(&fixture.state);
    let routes = admin_routes();
    for name in ADMIN_ONLY {
        assert!(routes.contains(*name), "{name} is mounted and Admin: {routes:?}");
    }

    for name in &routes {
        let uri = format!("/rest/{name}?f=json&v=1.16.1&c=test&u=bob&p=Password123%21&id=s1&runId=r1");
        let by_get = get(&app, &uri).await;
        // An upload takes only a picture body; its content gate answers before the admin check
        // for any other type, so an upload is sent as a picture.
        let kind = if is_upload_endpoint(name) {
            "image/jpeg"
        } else {
            "application/x-www-form-urlencoded"
        };
        let headers = [("content-type", kind)];
        let by_post = send(&app, Method::POST, &uri, &headers, Body::empty()).await;
        let answers: Vec<Value> = [by_get, by_post].iter().filter_map(answer_of).collect();

        assert!(
            answers
                .iter()
                .any(|answer| answer["error"]["code"] == 50 && answer["error"]["octoCode"] == "not_admin"),
            "{name}: {answers:?}"
        );
        assert!(
            answers.iter().all(|answer| answer["status"] != "ok"),
            "{name}: {answers:?}"
        );
    }
}

/// The `octoManage` actions; every one is for admins only.
const ADMIN_ONLY: &[&str] = &[
    "manageEdit",
    "manageRemove",
    "getManageItem",
    "getManageRun",
    "getManageRuns",
    "manageUndo",
    "manageFinish",
    "manageCancel",
    "manageKeep",
    "previewMerge",
    "mergeArtists",
    "splitArtist",
    "manageLookup",
    "manageApplyMatch",
    "findCovers",
    "getCoverCandidate",
    "setCover",
    "removeCover",
    "setArtistImage",
    "removeArtistImage",
];

#[tokio::test]
async fn an_apps_retag_in_octo_mode_becomes_a_manage_run_in_the_run_list() {
    let fixture = Fixture::start().await;
    let lib = fixture.add_library("Music").await;
    fixture
        .add_song(crate::services::manage::test_fixture::SongSpec::new(
            lib, "s1", "One",
        ))
        .await;
    let mut settings = octo_core::settings::AppSettings::clone(&fixture.state.settings.current());
    settings.library_actions.enabled = true;
    // A dry run rehearses through the edit service alone; this edit is meant to run.
    settings.library_actions.dry_run = false;
    settings.library_actions.allowed_users = vec!["owner".to_string()];
    fixture.state.settings.set(settings);
    let app = app(&fixture.state);
    let auth = "f=json&v=1.16.1&c=test&u=owner&p=OwnerPass123%21";

    let reply = get(
        &app,
        &format!("/rest/libraryAction?{auth}&id=s1&action=retag&title=Live"),
    )
    .await;
    assert_eq!(reply.envelope()["status"], "ok", "{}", reply.text());

    let runs = get(&app, &format!("/rest/getManageRuns?{auth}")).await;
    let listed = &runs.envelope()["manageRuns"];
    let all: Vec<&Value> = listed["queued"]
        .as_array()
        .into_iter()
        .flatten()
        .chain(listed["recent"].as_array().into_iter().flatten())
        .chain(listed["active"].as_object().map(|_| &listed["active"]))
        .collect();
    let app_run = all
        .iter()
        .find(|run| run["kind"] == "app")
        .unwrap_or_else(|| panic!("the app's edit is a Manage run: {}", runs.text()));
    assert_eq!(app_run["label"], crate::services::manage::app_runs::RETAG_LABEL);
    assert_eq!(app_run["startedBy"], "owner");
}

/// A JPEG of `side` x `side` noise pixels at quality 100, which stays large after encoding.
fn noise_jpeg(side: u32) -> Vec<u8> {
    let mut seed: u32 = 0x9E37_79B9;
    let pixels = image::RgbImage::from_fn(side, side, |_, _| {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        let [a, b, c, _] = seed.to_le_bytes();
        image::Rgb([a, b, c])
    });
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 100)
        .encode_image(&pixels)
        .expect("a jpeg");
    jpeg
}

/// `bytes` as a streamed body that counts what was read of it.
fn counted_body(bytes: Vec<u8>, read: std::sync::Arc<std::sync::atomic::AtomicUsize>) -> Body {
    let pieces: Vec<Vec<u8>> = bytes.chunks(64 * 1024).map(<[u8]>::to_vec).collect();
    let stream = futures::stream::iter(pieces.into_iter().map(move |piece| {
        read.fetch_add(piece.len(), std::sync::atomic::Ordering::SeqCst);
        Ok::<_, std::io::Error>(bytes::Bytes::from(piece))
    }));
    Body::from_stream(stream)
}

#[tokio::test]
async fn a_cover_upload_over_one_mib_passes_unread_to_its_own_gate_while_a_heart_mark_waits() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let fixture = Fixture::start().await;
    assert!(!fixture.state.settings.current().family.enabled, "Family is off");
    let lib = fixture.add_library("Music").await;
    let ak = fixture.add_album(lib, "al-cover", "Cover Album", "Artist").await;
    fixture
        .add_song(crate::services::manage::test_fixture::SongSpec {
            album: "Cover Album".to_string(),
            album_fk: Some(ak),
            ..crate::services::manage::test_fixture::SongSpec::new(lib, "so-cover", "One")
        })
        .await;
    fixture
        .state
        .star_on_arrival
        .remember_landed("ext-a", "nd-a", "owner");
    assert!(
        fixture.state.star_on_arrival.marks_anyone(),
        "a heart's mark waits"
    );
    let app = app(&fixture.state);
    let picture = noise_jpeg(1024);
    assert!(
        picture.len() > 1 << 20,
        "the picture is over 1 MiB: {}",
        picture.len()
    );
    let length = picture.len().to_string();
    let headers = [
        ("content-type", "image/jpeg"),
        ("content-length", length.as_str()),
    ];

    // A wrong sign-in: refused by the upload's own sign-in check, with none of the picture read.
    let read = Arc::new(AtomicUsize::new(0));
    let refused = send(
        &app,
        Method::POST,
        "/rest/setCover?f=json&v=1.16.1&c=test&u=owner&p=wrong&id=al-cover",
        &headers,
        counted_body(picture.clone(), Arc::clone(&read)),
    )
    .await;
    assert_eq!(refused.envelope()["error"]["code"], 40, "{}", refused.text());
    assert_eq!(
        read.load(Ordering::SeqCst),
        0,
        "no layer read the picture before the sign-in"
    );

    // The owner: the whole picture reaches the handler and a cover run starts.
    let read = Arc::new(AtomicUsize::new(0));
    let reply = send(
        &app,
        Method::POST,
        "/rest/setCover?f=json&v=1.16.1&c=test&u=owner&p=OwnerPass123%21&id=al-cover",
        &headers,
        counted_body(picture.clone(), Arc::clone(&read)),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    assert_eq!(reply.envelope()["status"], "ok", "{}", reply.text());
    assert!(
        reply.envelope()["manageRun"]["runId"].is_string(),
        "{}",
        reply.text()
    );
    assert_eq!(
        read.load(Ordering::SeqCst),
        picture.len(),
        "read once, whole, by the upload"
    );
}
