//! The crash report routes over the whole application: an app's signed upload and the
//! dashboard's page. A wiremock Navidrome answers the sign-ins; a settable clock stands in for
//! the store's time, so nothing here waits on real time.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::http::{Method, StatusCode};
use chrono::{DateTime, TimeDelta, TimeZone, Utc};
use octo_core::common::Clock;
use octo_core::family::abilities::Preset;
use octo_core::family::device::{Device, NetworkPlace};
use octo_core::settings::{
    AppSettings, FamilySettings, LastFmUserSession, RadioSourceSettings, SoulseekSettings, SubsonicSettings,
};
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use wiremock::matchers::{body_partial_json, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::{folder_inputs, host_name_from, needle_sources, os_release_id};
use crate::app::{AppState, TestServices};
use crate::controllers::admin::test_app::{Reply, admin_write, app, get, send};
use crate::http::pipeline::{App, app_routes};
use crate::http::static_files::StaticAssets;
use crate::services::crash_reports::model::{parse_upload, prepare_upload};
use crate::services::family::device_registry::{Sighting, detected_device_id};
use crate::services::family::{Member, SharedLibraries, passwords};

const PASSWORD: &str = "correct-horse";
const BOB_PASSWORD: &str = "bob-pass-1";
const SIG_A: &str = "a1b2c3d4e5f60718";
const SIG_B: &str = "b1b2c3d4e5f60719";
const UPLOAD: &str = "/api/apps/crash-reports";
const LIST: &str = "/api/admin/crash-reports";

struct Crash {
    app: App,
    state: octo_gate_ticket::Guarded<AppState>,
    nd: MockServer,
    clock: Arc<Mutex<DateTime<Utc>>>,
    dir: tempfile::TempDir,
}

impl Crash {
    fn advance(&self, seconds: i64) {
        *self.clock.lock() += TimeDelta::seconds(seconds);
    }

    fn now_ms(&self) -> i64 {
        self.clock.lock().timestamp_millis()
    }

    fn store_dir(&self) -> PathBuf {
        self.dir.path().join("crash-reports")
    }
}

fn member(state: &AppState, name: &str, suspended: bool) -> Member {
    Member {
        username: name.into(),
        display_name: name[..1].to_uppercase() + &name[1..],
        preset: Preset::Listener,
        edits: Map::new(),
        navidrome_user_id: format!("u-{name}"),
        navidrome_password: state.family_vault.seal("hidden").expect("sealed"),
        personal_library_id: None,
        shared_libraries: SharedLibraries::All,
        account_password: passwords::seal(&state.family_vault, PASSWORD).expect("sealed"),
        created: Utc::now(),
        suspended,
        ntfy_topic: String::new(),
    }
}

fn device(id: &str, user: &str) -> Device {
    Device {
        id: id.into(),
        username: user.into(),
        name: "Pixel 9".into(),
        created: Utc::now(),
        last_seen: None,
        app: String::new(),
        place: NetworkPlace::Home,
        seen_apps: Vec::new(),
        navidrome_jwt: None,
        quality: Default::default(),
    }
}

async fn crash() -> Crash {
    crash_with(|_| {}, None, |_| {}).await
}

/// The family `winters` owns with the listener `alex` (an app password), a Navidrome that
/// knows `bob` and refuses `mallory`, and a store clock that starts at 2026-12-03 12:00 UTC.
/// `prepare` runs on the config folder before the state opens the store.
async fn crash_with(
    change: impl FnOnce(&mut AppSettings),
    sign_in: Option<&str>,
    prepare: impl FnOnce(&Path),
) -> Crash {
    let nd = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/rest/ping"))
        .and(query_param("u", "mallory"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"{"subsonic-response":{"status":"failed","version":"1.16.1","type":"navidrome","error":{"code":40,"message":"Wrong username or password"}}}"#,
            "application/json",
        ))
        .with_priority(1)
        .mount(&nd)
        .await;
    Mock::given(method("GET"))
        .and(path("/rest/ping"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"{"subsonic-response":{"status":"ok","version":"1.16.1","type":"navidrome"}}"#,
            "application/json",
        ))
        .mount(&nd)
        .await;
    Mock::given(method("POST"))
        .and(path("/auth/login"))
        .and(body_partial_json(
            json!({ "username": "admin", "password": "pw" }),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "u-admin", "isAdmin": true, "token": "jwt-1", "username": "admin",
            "subsonicToken": "tok", "subsonicSalt": "salt",
        })))
        .mount(&nd)
        .await;
    let dir = tempfile::tempdir().expect("a temp dir");
    prepare(dir.path());
    let closed = format!("http://{}", crate::services::test_support::refused_address());
    let mut settings = AppSettings {
        soulseek: SoulseekSettings {
            base_url: Some(closed.clone()),
            ..Default::default()
        },
        radio_sources: RadioSourceSettings {
            sonic_url: format!("{closed}/sonic"),
            ..Default::default()
        },
        subsonic: SubsonicSettings {
            url: Some(nd.uri()),
            admin_username: Some("admin".into()),
            admin_password: Some("pw".into()),
            ..Default::default()
        },
        family: FamilySettings {
            enabled: true,
            members_path: dir.path().join("members").to_string_lossy().into_owned(),
            ..Default::default()
        },
        ..Default::default()
    };
    change(&mut settings);
    let now = Arc::new(Mutex::new(
        Utc.with_ymd_and_hms(2026, 12, 3, 12, 0, 0)
            .single()
            .expect("a time"),
    ));
    let clock = {
        let now = Arc::clone(&now);
        Clock::new(move || *now.lock())
    };
    let state = AppState::for_tests_with(
        settings,
        TestServices {
            config_dir: Some(dir.path().to_path_buf()),
            sign_in: sign_in.map(str::to_string),
            crash_clock: Some(clock),
            raw_settings: vec![
                ("YouTube:ShimUrl".into(), closed.clone()),
                ("Soulseek:BaseUrl".into(), closed),
                (
                    "Library:DownloadPath".into(),
                    dir.path().join("configured").to_string_lossy().into_owned(),
                ),
            ],
            ..Default::default()
        },
    );
    assert!(state.family_vault.create_key_if_missing().expect("a key"));
    state.family_store.set_owner("winters");
    state.family_store.upsert_member(member(&state, "alex", false));
    let router = app((*state).clone());
    Crash {
        app: router,
        state,
        nd,
        clock: now,
        dir,
    }
}

fn uuid(n: u32) -> String {
    format!("0b8f1c2e-4d3a-4f6b-9a7c-{n:012x}")
}

fn upload_json(id: &str, signature: &str) -> Value {
    json!({
        "schema": 1,
        "id": id,
        "platform": "android",
        "os": null,
        "appVersion": "1.14.0",
        "build": "1140",
        "system": "Android 15, Google Pixel 8",
        "kind": "crash",
        "happenedAt": "2026-12-03T11:59:00Z",
        "signature": signature,
        "title": "Android 1.14.0: NullPointerException in MixAudioOutput.ringAt",
        "problem": "NullPointerException",
        "place": "MixAudioOutput.ringAt",
        "message": "Attempt to read from field 'runs' on a null object reference",
        "top": [
            "java.lang.NullPointerException",
            "at app.winters.octo.audio.MixAudioOutput.ringAt(MixAudioOutput.kt:212)"
        ],
        "details": "Octo 1.14.0 (1140)\nAndroid 15, Google Pixel 8\n",
    })
}

async fn upload_as(c: &Crash, who: &str, password: &str, body: &Value) -> Reply {
    let uri = format!("{UPLOAD}?u={who}&p={password}&v=1.16.1&c=Octo&f=json");
    send(&c.app, Method::POST, &uri, &[], Some(&body.to_string())).await
}

async fn upload(c: &Crash, id: &str, signature: &str) -> Reply {
    upload_as(c, "alex", PASSWORD, &upload_json(id, signature)).await
}

async fn list(c: &Crash) -> Value {
    let reply = get(&c.app, LIST).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    reply.json()
}

fn sig_url(sig: &str, tail: &str) -> String {
    format!("{LIST}/{sig}{tail}")
}

async fn write(c: &Crash, method: Method, uri: &str, body: Option<&Value>) -> Reply {
    admin_write(&c.app, method, uri, body.map(Value::to_string).as_deref()).await
}

fn groups_of(view: &Value) -> &Vec<Value> {
    view["groups"].as_array().expect("groups")
}

#[tokio::test]
async fn crash_reports_upload_groups_by_signature() {
    let c = crash().await;
    let first = upload(&c, &uuid(1), SIG_A).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.text());
    assert_eq!(first.json()["stored"], true);
    assert_eq!(first.json()["count"], 1);
    c.advance(60);
    let second = upload(&c, &uuid(2), SIG_A).await;
    assert_eq!(second.json()["count"], 2);
    c.advance(60);
    assert_eq!(upload(&c, &uuid(3), SIG_B).await.status, StatusCode::OK);

    let view = list(&c).await;
    let groups = groups_of(&view);
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0]["signature"], SIG_B, "the newest report leads");
    assert_eq!(groups[1]["signature"], SIG_A);
    assert_eq!(groups[1]["count"], 2);
    assert_eq!(groups[1]["people"], json!(["alex"]));
    assert_eq!(groups[1]["reports"].as_array().expect("reports").len(), 2);
    assert_eq!(groups[0]["new"], true);
    assert_eq!(view["new"], 2);
    assert_eq!(view["serverTime"], c.now_ms());

    let detail = get(&c.app, &sig_url(SIG_A, "")).await.json();
    assert_eq!(detail["draft"]["repo"], "winters27/octo-player");
    assert!(
        detail["text"]
            .as_str()
            .expect("a kept text")
            .contains("Octo 1.14.0")
    );
}

#[tokio::test]
async fn crash_reports_upload_needs_a_signed_call() {
    let c = crash().await;
    let body = upload_json(&uuid(1), SIG_A).to_string();
    let unmarked = send(&c.app, Method::POST, UPLOAD, &[], Some(&body)).await;
    assert_eq!(unmarked.status, StatusCode::FORBIDDEN);

    let marked = send(
        &c.app,
        Method::POST,
        UPLOAD,
        &[("X-Octo-Family", "1")],
        Some(&body),
    )
    .await;
    assert_eq!(marked.status, StatusCode::UNAUTHORIZED);
    assert_eq!(marked.json()["signIn"], true);

    let cookie = send(
        &c.app,
        Method::POST,
        UPLOAD,
        &[("X-Octo-Family", "1"), ("Cookie", "octo_family=0123456789ABCDEF")],
        Some(&body),
    )
    .await;
    assert_eq!(
        cookie.status,
        StatusCode::UNAUTHORIZED,
        "a cookie session is not an app"
    );

    let wrong = upload_as(&c, "alex", "wrong-password", &upload_json(&uuid(1), SIG_A)).await;
    assert_eq!(wrong.status, StatusCode::UNAUTHORIZED);
    assert_eq!(wrong.json()["signIn"], true);

    let refused = upload_as(&c, "mallory", "x", &upload_json(&uuid(1), SIG_A)).await;
    assert_eq!(refused.status, StatusCode::UNAUTHORIZED);

    assert!(groups_of(&list(&c).await).is_empty(), "nothing was stored");
}

#[tokio::test]
async fn crash_reports_upload_works_with_family_off() {
    let c = crash_with(|settings| settings.family.enabled = false, None, |_| {}).await;
    let reply = upload_as(&c, "bob", BOB_PASSWORD, &upload_json(&uuid(1), SIG_A)).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    assert_eq!(reply.json()["stored"], true);
    let view = list(&c).await;
    assert_eq!(groups_of(&view)[0]["people"], json!(["bob"]));
}

#[tokio::test]
async fn crash_reports_upload_paused_member_refused() {
    let c = crash().await;
    c.state.family_store.upsert_member(member(&c.state, "alex", true));
    let reply = upload(&c, &uuid(1), SIG_A).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert!(reply.text().contains("paused"), "{}", reply.text());
    assert!(groups_of(&list(&c).await).is_empty());
}

#[tokio::test]
async fn crash_reports_upload_adds_no_device() {
    let c = crash().await;
    let known = detected_device_id(
        "alex",
        &Sighting {
            client: "Octo".into(),
            ..Default::default()
        },
    );
    c.state.family_store.add_device(device(&known, "alex"));
    let mut before: Vec<String> = c.state.family_store.devices().into_iter().map(|d| d.id).collect();
    before.sort();
    let reply = upload(&c, &uuid(1), SIG_A).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    let mut after: Vec<String> = c.state.family_store.devices().into_iter().map(|d| d.id).collect();
    after.sort();
    assert_eq!(before, after);
}

#[tokio::test]
async fn crash_reports_oversized_body_413() {
    let c = crash().await;
    let mut big = upload_json(&uuid(1), SIG_A);
    big["details"] = json!("x".repeat(600 * 1024));
    let reply = upload_as(&c, "alex", PASSWORD, &big).await;
    assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(groups_of(&list(&c).await).is_empty());

    let mut roomy = upload_json(&uuid(2), SIG_A);
    roomy["details"] = json!("y".repeat(450_000));
    let kept = upload_as(&c, "alex", PASSWORD, &roomy).await;
    assert_eq!(kept.status, StatusCode::OK, "{}", kept.text());
    let detail = get(&c.app, &sig_url(SIG_A, "")).await.json();
    let text = detail["text"].as_str().expect("a kept text");
    assert!(text.len() <= 400_000, "{} bytes kept", text.len());
}

#[tokio::test]
async fn crash_reports_upload_scrubs_effective_folders() {
    let c = crash().await;
    let detected = c.dir.path().join("volume1").join("music");
    std::fs::create_dir_all(&detected).expect("a music folder");
    let detected = detected.to_string_lossy().into_owned();
    Mock::given(method("GET"))
        .and(path("/api/library"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            { "id": 1, "name": "Music", "path": "/music", "remotePath": detected }
        ])))
        .mount(&c.nd)
        .await;
    assert_eq!(
        c.state
            .navidrome_identity
            .detect_music_folder(true)
            .await
            .as_deref(),
        Some(detected.as_str())
    );
    let configured = c
        .state
        .settings
        .raw("Library:DownloadPath")
        .expect("a configured folder");
    assert_ne!(configured, detected);
    let inputs = folder_inputs(&c.state);
    assert_eq!(inputs.effective_download, detected);
    assert_eq!(inputs.raw_download, configured);

    let song = format!("{detected}/Artist/Album/01 Song.flac");
    let mut body = upload_json(&uuid(1), SIG_A);
    body["message"] = json!(format!("Could not open {song} for reading"));
    body["details"] = json!(format!(
        "Octo 1.14.0\n2026-12-03T11:58:00 WARN octo::placement skipped {song}\n"
    ));
    let reply = upload_as(&c, "alex", PASSWORD, &body).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());

    let own = format!("{configured}/Other/Album/02 Song.flac");
    let mut second = upload_json(&uuid(2), SIG_B);
    second["message"] = json!(format!("Could not open {own} for reading"));
    assert_eq!(
        upload_as(&c, "alex", PASSWORD, &second).await.status,
        StatusCode::OK
    );

    let first = get(&c.app, &sig_url(SIG_A, "")).await.json();
    let message = first["group"]["message"].as_str().expect("a message");
    assert!(!message.contains(&detected), "{message}");
    let text = first["text"].as_str().expect("a kept text");
    assert!(!text.contains(&detected), "{text}");
    assert!(
        text.contains("WARN"),
        "the line stays, only the path goes: {text}"
    );
    let other = get(&c.app, &sig_url(SIG_B, "")).await.json();
    let message = other["group"]["message"].as_str().expect("a message");
    assert!(!message.contains(&configured), "{message}");
}

#[tokio::test]
async fn crash_reports_route_upload_400_words() {
    let c = crash().await;
    let not_json = send(
        &c.app,
        Method::POST,
        &format!("{UPLOAD}?u=alex&p={PASSWORD}&v=1.16.1&c=Octo"),
        &[],
        Some("this is not json"),
    )
    .await;
    assert_eq!(not_json.status, StatusCode::BAD_REQUEST);
    assert_eq!(not_json.json()["error"], "The report is not valid JSON.");

    let mut schema = upload_json(&uuid(1), SIG_A);
    schema["schema"] = json!(2);
    let reply = upload_as(&c, "alex", PASSWORD, &schema).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.json()["error"], "schema must be 1.");

    let mut server = upload_json(&uuid(1), SIG_A);
    server["platform"] = json!("server");
    let reply = upload_as(&c, "alex", PASSWORD, &server).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.json()["error"],
        "platform must be android, desktop or iphone."
    );

    let mut kind = upload_json(&uuid(1), SIG_A);
    kind["kind"] = json!("panic");
    let reply = upload_as(&c, "alex", PASSWORD, &kind).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert!(
        reply.json()["error"]
            .as_str()
            .expect("words")
            .contains("not allowed")
    );

    assert!(groups_of(&list(&c).await).is_empty());
}

#[tokio::test]
async fn crash_reports_route_failed_save_503() {
    let c = crash().await;
    let blocker = c.store_dir().join("index.json.tmp");
    std::fs::create_dir_all(&blocker).expect("a blocking folder");
    let reply = upload(&c, &uuid(1), SIG_A).await;
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        reply.json()["error"],
        "Octo could not save the report. Try again later."
    );
    let dir_text = c.dir.path().to_string_lossy().into_owned();
    assert!(!reply.text().contains(&dir_text), "no folder in an app's answer");
    assert!(groups_of(&list(&c).await).is_empty(), "memory is unchanged");

    std::fs::remove_dir(&blocker).expect("the folder goes");
    let retry = upload(&c, &uuid(1), SIG_A).await;
    assert_eq!(retry.status, StatusCode::OK, "{}", retry.text());
    assert_eq!(retry.json()["stored"], true);
    assert_eq!(retry.json()["count"], 1);
}

#[tokio::test]
async fn crash_reports_route_per_person_limit_429() {
    let c = crash().await;
    for n in 1..=60 {
        let reply = upload(&c, &uuid(n), SIG_A).await;
        assert_eq!(reply.status, StatusCode::OK, "upload {n}: {}", reply.text());
    }
    let counted = upload(&c, &uuid(100), SIG_A).await;
    assert_eq!(counted.status, StatusCode::OK);
    assert_eq!(counted.json()["stored"], false);
    assert_eq!(counted.json()["count"], 61);

    let limited = upload(&c, &uuid(101), SIG_B).await;
    assert_eq!(limited.status, StatusCode::TOO_MANY_REQUESTS);
    let wait = limited.json()["retryAfter"].as_u64().expect("a wait");
    assert!(wait > 0);
    assert_eq!(limited.header("retry-after"), Some(wait.to_string().as_str()));
    assert_eq!(
        groups_of(&list(&c).await).len(),
        1,
        "the unknown signature recorded nothing"
    );

    c.advance(25 * 3600);
    let later = upload(&c, &uuid(101), SIG_B).await;
    assert_eq!(later.status, StatusCode::OK, "{}", later.text());
    assert_eq!(later.json()["stored"], true);
}

#[tokio::test]
async fn crash_reports_admin_routes_need_sign_in() {
    let c = crash_with(|_| {}, Some("required"), |_| {}).await;
    let mut templates: Vec<String> = app_routes(&StaticAssets::default())
        .templates()
        .into_iter()
        .filter(|template| template.starts_with("/api/admin/crash-reports"))
        .collect();
    templates.sort();
    assert_eq!(
        templates,
        [
            "/api/admin/crash-reports",
            "/api/admin/crash-reports/viewed",
            "/api/admin/crash-reports/{sig}",
            "/api/admin/crash-reports/{sig}/issue",
            "/api/admin/crash-reports/{sig}/opened",
            "/api/admin/crash-reports/{sig}/reports/{id}",
        ]
    );
    for template in &templates {
        let concrete: String = template
            .split('/')
            .map(|part| if part.starts_with('{') { "x" } else { part })
            .collect::<Vec<_>>()
            .join("/");
        for verb in [Method::GET, Method::POST, Method::PUT, Method::DELETE] {
            let body = (verb != Method::GET).then_some("{}");
            let reply = send(&c.app, verb.clone(), &concrete, &[("X-Octo-Admin", "1")], body).await;
            assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{verb} {concrete}");
            assert_eq!(reply.json()["signIn"], true, "{verb} {concrete}");
        }
    }
    let token = c.state.browse_sessions.create_recovery();
    let signed = send(
        &c.app,
        Method::GET,
        LIST,
        &[("X-Octo-Browse-Token", token.as_str())],
        None,
    )
    .await;
    assert_eq!(signed.status, StatusCode::OK, "{}", signed.text());
}

#[tokio::test]
async fn crash_reports_absent_from_anonymous_status() {
    let c = crash_with(|_| {}, Some("required"), |_| {}).await;
    assert_eq!(upload(&c, &uuid(1), SIG_A).await.status, StatusCode::OK);

    let anonymous = get(&c.app, "/api/admin/status").await;
    assert_eq!(anonymous.status, StatusCode::OK, "{}", anonymous.text());
    let body = anonymous.json();
    assert_eq!(body["signedIn"], false);
    assert!(body.get("crashes").is_none(), "{body}");

    let token = c.state.browse_sessions.create_recovery();
    let signed = send(
        &c.app,
        Method::GET,
        "/api/admin/status",
        &[("X-Octo-Browse-Token", token.as_str())],
        None,
    )
    .await;
    assert_eq!(signed.status, StatusCode::OK, "{}", signed.text());
    assert_eq!(signed.json()["crashes"], json!({ "new": 1 }));
}

#[tokio::test]
async fn crash_reports_status_leaves_crashes_out_when_unavailable() {
    let c = crash_with(
        |_| {},
        None,
        |dir| {
            std::fs::create_dir_all(dir.join("crash-reports").join("index.json"))
                .expect("a folder where the index file goes");
        },
    )
    .await;
    let status = get(&c.app, "/api/admin/status").await;
    assert_eq!(status.status, StatusCode::OK, "{}", status.text());
    assert!(status.json().get("crashes").is_none());

    let broken = get(&c.app, LIST).await;
    assert_eq!(broken.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        broken.json()["error"]
            .as_str()
            .expect("words")
            .starts_with("The crash report store is unavailable")
    );
    let refused = upload(&c, &uuid(1), SIG_A).await;
    assert_eq!(refused.status, StatusCode::SERVICE_UNAVAILABLE);

    std::fs::remove_dir(c.store_dir().join("index.json")).expect("the folder goes");
    assert!(groups_of(&list(&c).await).is_empty(), "the next call loads again");
    assert_eq!(
        get(&c.app, "/api/admin/status").await.json()["crashes"],
        json!({ "new": 0 })
    );
}

#[tokio::test]
async fn crash_reports_download_checks_id() {
    let c = crash().await;
    upload(&c, &uuid(0xa1), SIG_A).await;
    upload(&c, &uuid(0xb2), SIG_B).await;
    let id = uuid(0xa1);
    let url = sig_url(SIG_A, &format!("/reports/{id}"));
    let reply = get(&c.app, &url).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    assert_eq!(reply.header("content-type"), Some("text/plain; charset=utf-8"));
    assert_eq!(
        reply.header("content-disposition"),
        Some(format!("attachment; filename=\"octo-crash-{SIG_A}-2026-12-03.txt\"").as_str())
    );
    assert_eq!(reply.header("x-content-type-options"), Some("nosniff"));
    assert_eq!(reply.header("cache-control"), Some("no-store"));
    assert!(reply.text().contains("Octo 1.14.0 (1140)"));

    let upper = sig_url(SIG_A, &format!("/reports/{}", id.to_uppercase()));
    assert_eq!(get(&c.app, &upper).await.status, StatusCode::OK);
    let braced = sig_url(SIG_A, &format!("/reports/%7B{id}%7D"));
    assert_eq!(get(&c.app, &braced).await.status, StatusCode::OK);

    for bad in ["not-a-uuid", "0000", "index.json"] {
        let reply = get(&c.app, &sig_url(SIG_A, &format!("/reports/{bad}"))).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{bad}");
    }
    let dots = get(&c.app, &sig_url(SIG_A, "/reports/..")).await;
    assert_eq!(
        dots.status,
        StatusCode::BAD_REQUEST,
        "a dot segment never reaches the handler"
    );
    let other = get(&c.app, &sig_url(SIG_A, &format!("/reports/{}", uuid(0xb2)))).await;
    assert_eq!(other.status, StatusCode::NOT_FOUND, "another group's report");
    let unknown = get(&c.app, &sig_url("ffffffffffffffff", &format!("/reports/{id}"))).await;
    assert_eq!(unknown.status, StatusCode::NOT_FOUND);
    let short = get(&c.app, &sig_url("a1b2", &format!("/reports/{id}"))).await;
    assert_eq!(short.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn crash_reports_route_detail_issue_and_opened() {
    let c = crash().await;
    upload(&c, &uuid(1), SIG_A).await;
    let detail = get(&c.app, &sig_url(SIG_A, "")).await;
    assert_eq!(detail.status, StatusCode::OK);
    let body = detail.json();
    assert_eq!(body["group"]["signature"], SIG_A);
    assert!(body["group"]["issue"].is_null());
    assert!(body["group"]["openedOnGitHubAt"].is_null());
    assert!(
        body["draft"]["url"]
            .as_str()
            .expect("a url")
            .starts_with("https://github.com/winters27/octo-player/issues/new?")
    );
    for key in [
        "title",
        "body",
        "urlNoCopy",
        "urlPrefix",
        "encodedBody",
        "clipboard",
    ] {
        assert!(body["draft"][key].is_string(), "draft.{key}");
    }
    let upper = SIG_A.to_uppercase();
    for unknown in ["ffffffffffffffff", "not-a-signature", upper.as_str()] {
        assert_eq!(
            get(&c.app, &sig_url(unknown, "")).await.status,
            StatusCode::NOT_FOUND,
            "{unknown}"
        );
    }

    let opened = write(&c, Method::POST, &sig_url(SIG_A, "/opened"), None).await;
    assert_eq!(opened.status, StatusCode::OK);
    let seen = get(&c.app, &sig_url(SIG_A, "")).await.json();
    assert_eq!(seen["group"]["openedOnGitHubAt"], c.now_ms());
    let gone = write(&c, Method::POST, &sig_url("ffffffffffffffff", "/opened"), None).await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND);

    let issue_url = sig_url(SIG_A, "/issue");
    let put = |link: &str| json!({ "link": link });
    let set = write(
        &c,
        Method::PUT,
        &issue_url,
        Some(&put("https://github.com/winters27/octo-player/issues/31")),
    )
    .await;
    assert_eq!(set.status, StatusCode::OK, "{}", set.text());
    assert_eq!(set.json()["issue"]["number"], 31);
    assert_eq!(set.json()["issue"]["repo"], "winters27/octo-player");
    let bare = write(&c, Method::PUT, &issue_url, Some(&put("#32"))).await;
    assert_eq!(bare.json()["issue"]["number"], 32);
    let moved = write(
        &c,
        Method::PUT,
        &issue_url,
        Some(&put("https://github.com/winters27/octo/issues/9")),
    )
    .await;
    assert_eq!(moved.json()["issue"]["repo"], "winters27/octo");
    for bad in [
        "https://example.com/winters27/octo/issues/1",
        "12345678901",
        "nope",
    ] {
        let reply = write(&c, Method::PUT, &issue_url, Some(&put(bad))).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{bad}");
        assert!(
            reply.json()["error"]
                .as_str()
                .expect("words")
                .contains("issue link")
        );
    }
    let not_json = admin_write(&c.app, Method::PUT, &issue_url, Some("oops")).await;
    assert_eq!(not_json.status, StatusCode::BAD_REQUEST);
    let nobody = write(
        &c,
        Method::PUT,
        &sig_url("ffffffffffffffff", "/issue"),
        Some(&put("#1")),
    )
    .await;
    assert_eq!(nobody.status, StatusCode::NOT_FOUND);

    let linked = get(&c.app, &sig_url(SIG_A, "")).await.json();
    assert_eq!(linked["group"]["issue"]["number"], 9);
    let cleared = write(&c, Method::DELETE, &issue_url, None).await;
    assert_eq!(cleared.status, StatusCode::OK);
    let unlinked = get(&c.app, &sig_url(SIG_A, "")).await.json();
    assert!(unlinked["group"]["issue"].is_null());
    let missing = write(&c, Method::DELETE, &sig_url("ffffffffffffffff", "/issue"), None).await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn crash_reports_route_viewed_is_clamped_to_now() {
    let c = crash().await;
    upload(&c, &uuid(1), SIG_A).await;
    let view = list(&c).await;
    assert_eq!(view["new"], 1);
    let viewed = write(
        &c,
        Method::POST,
        &format!("{LIST}/viewed"),
        Some(&json!({ "upTo": view["serverTime"] })),
    )
    .await;
    assert_eq!(viewed.status, StatusCode::OK, "{}", viewed.text());
    assert_eq!(viewed.json()["viewedAt"], view["serverTime"]);
    let after = list(&c).await;
    assert_eq!(after["new"], 0);
    assert_eq!(groups_of(&after)[0]["new"], false);

    c.advance(60);
    let far = write(
        &c,
        Method::POST,
        &format!("{LIST}/viewed"),
        Some(&json!({ "upTo": 9_000_000_000_000_000_i64 })),
    )
    .await;
    assert_eq!(far.json()["viewedAt"], c.now_ms(), "held at the store's now");
    c.advance(60);
    upload(&c, &uuid(2), SIG_B).await;
    assert_eq!(list(&c).await["new"], 1, "a later crash is still new");

    for bad in [Some("{}"), Some("oops"), None] {
        let reply = admin_write(&c.app, Method::POST, &format!("{LIST}/viewed"), bad).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{bad:?}");
    }
}

#[tokio::test]
async fn crash_reports_route_remove_group() {
    let c = crash().await;
    upload(&c, &uuid(1), SIG_A).await;
    upload(&c, &uuid(2), SIG_B).await;
    let text_file = c.store_dir().join("texts").join(format!("{}.txt", uuid(1)));
    assert!(text_file.exists(), "the text is on disk");
    let removed = write(&c, Method::DELETE, &sig_url(SIG_A, ""), None).await;
    assert_eq!(removed.status, StatusCode::OK, "{}", removed.text());
    assert!(!text_file.exists(), "the text goes with the group");
    let view = list(&c).await;
    assert_eq!(groups_of(&view).len(), 1);
    assert_eq!(groups_of(&view)[0]["signature"], SIG_B);
    assert_eq!(
        write(&c, Method::DELETE, &sig_url(SIG_A, ""), None).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get(&c.app, &sig_url(SIG_A, "")).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn crash_reports_needle_sources_and_folder_inputs() {
    let c = crash_with(
        |settings| {
            settings.soulseek.username = Some("slsk-brandon".into());
            settings.last_fm.user_sessions.insert(
                "alex".into(),
                LastFmUserSession {
                    session_key: "k".into(),
                    last_fm_user: "alex_fm".into(),
                },
            );
            settings.server.public_url = "https://octo.example.org:8443/".into();
            settings.subsonic.url = Some("http://nd.example.net:4533".into());
            settings.subsonic.library_path = "/srv/library".into();
            settings.family.members_path = "/srv/members".into();
        },
        None,
        |_| {},
    )
    .await;
    c.state.family_store.add_device(device("d1", "alex"));
    assert_eq!(upload(&c, &uuid(1), SIG_A).await.status, StatusCode::OK);
    c.state.family_store.upsert_member({
        let mut sam = member(&c.state, "sam", false);
        sam.display_name = "Sammy".into();
        sam
    });

    let sources = needle_sources(&c.state);
    for name in ["winters", "alex", "Alex", "admin", "sam", "Sammy"] {
        assert!(
            sources.users.iter().any(|user| user == name),
            "{name} in {:?}",
            sources.users
        );
    }
    assert_eq!(sources.soulseek_user.as_deref(), Some("slsk-brandon"));
    assert_eq!(sources.last_fm_user.as_deref(), Some("alex_fm"));
    assert!(sources.devices.iter().any(|name| name == "Pixel 9"));
    assert!(
        sources.hosts.iter().any(|host| host == "nd.example.net"),
        "{:?}",
        sources.hosts
    );
    assert!(
        sources.hosts.iter().any(|host| host == "octo.example.org"),
        "{:?}",
        sources.hosts
    );

    let inputs = folder_inputs(&c.state);
    assert_eq!(inputs.library, "/srv/library");
    assert_eq!(inputs.members.as_deref(), Some("/srv/members"));
    assert_eq!(inputs.raw_download, inputs.effective_download, "no detection ran");

    let auto = crash_with(
        |settings| settings.family.members_path = String::new(),
        None,
        |_| {},
    )
    .await;
    assert_eq!(folder_inputs(&auto.state).members, None, "Auto adds no folder");
}

#[test]
fn crash_reports_hostname_and_os_release_readers() {
    assert_eq!(
        host_name_from(Some("octo-box\n"), Some("other")).as_deref(),
        Some("octo-box")
    );
    assert_eq!(
        host_name_from(Some("  \n"), Some("fallback")).as_deref(),
        Some("fallback")
    );
    assert_eq!(
        host_name_from(None, Some(" env-host ")).as_deref(),
        Some("env-host")
    );
    assert_eq!(host_name_from(None, None), None);
    assert_eq!(host_name_from(Some(""), Some(" ")), None);

    let debian = "PRETTY_NAME=\"Debian GNU/Linux 12\"\nNAME=\"Debian\"\nID=debian\nID_LIKE=ubuntu\n";
    assert_eq!(os_release_id(debian).as_deref(), Some("debian"));
    assert_eq!(os_release_id("ID=\"alpine\"\n").as_deref(), Some("alpine"));
    assert_eq!(os_release_id("ID_LIKE=debian\nNAME=x\n"), None);
    assert_eq!(os_release_id("ID=\n"), None);
    assert_eq!(os_release_id(""), None);
}

#[tokio::test]
async fn folder_inputs_redacts_both_active_and_pending_music_folders() {
    let c = crash_with(
        |settings| settings.subsonic.auto_detect_download_path = false,
        None,
        |_| {},
    )
    .await;
    let active = c.state.music_folder.current_string();
    let pending = c
        .dir
        .path()
        .join("pending-restart")
        .to_string_lossy()
        .into_owned();
    assert_ne!(active, pending);
    c.state.settings.set_raw("Library:DownloadPath", Some(&pending));

    let inputs = folder_inputs(&c.state);
    assert_eq!(inputs.effective_download, active);
    assert_eq!(inputs.raw_download, pending);

    let folders = crate::services::crash_reports::needles::upload_folders(&inputs);
    assert!(folders.iter().any(|folder| folder == &active), "{folders:?}");
    assert!(folders.iter().any(|folder| folder == &pending), "{folders:?}");
}

/// T-R6f, crash reports. An upload holding the code is stored masked, and a report stored
/// before the mask existed is masked when the dashboard serves it. Fails without the change
/// because the upload scrub and the three routes leave the code in.
#[tokio::test]
async fn crash_reports_mask_the_recovery_code() {
    let c = crash().await;
    let code = c.state.admin_recovery_code.current().expect("a recovery code");

    let mut body = upload_json(&uuid(0xc1), SIG_A);
    body["details"] = json!(format!("Octo 1.14.0 (1140)\nsigned in with {code}\n"));
    assert_eq!(
        upload_as(&c, "alex", PASSWORD, &body).await.status,
        StatusCode::OK
    );
    let (stored, _) = c
        .state
        .crash_reports
        .report_text(SIG_A, &uuid(0xc1))
        .expect("the store answers")
        .expect("the report's text");
    assert!(!stored.contains(&code), "{stored}");
    assert!(stored.contains("[recovery code]"), "{stored}");

    // Stored as it came, the way a report kept by an older Octo was.
    let mut old = upload_json(&uuid(0xc2), SIG_B);
    old["message"] = json!(format!("recovery {code} failed"));
    old["details"] = json!(format!("Octo 1.14.0 (1140)\nthe code was {code}\n"));
    let parsed = parse_upload(old.to_string().as_bytes()).unwrap_or_else(|_| panic!("a valid upload"));
    let report =
        prepare_upload(parsed, "alex", &|text: &str| text.to_string()).unwrap_or_else(|_| panic!("a report"));
    assert!(c.state.crash_reports.upload(&report).is_ok());

    let detail = get(&c.app, &sig_url(SIG_B, "")).await;
    assert_eq!(detail.status, StatusCode::OK, "{}", detail.text());
    assert!(!detail.text().contains(&code), "{}", detail.text());
    assert!(detail.text().contains("[recovery code]"), "{}", detail.text());

    let download = get(&c.app, &sig_url(SIG_B, &format!("/reports/{}", uuid(0xc2)))).await;
    assert_eq!(download.status, StatusCode::OK, "{}", download.text());
    assert!(!download.text().contains(&code), "{}", download.text());
    assert!(download.text().contains("[recovery code]"), "{}", download.text());

    // The issue answer goes through the same mask and keeps a link as it is.
    let set = write(
        &c,
        Method::PUT,
        &sig_url(SIG_B, "/issue"),
        Some(&json!({ "link": "#41" })),
    )
    .await;
    assert_eq!(set.status, StatusCode::OK, "{}", set.text());
    assert_eq!(set.json()["issue"]["number"], 41);
}
