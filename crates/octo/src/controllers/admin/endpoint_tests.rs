//! The library and job endpoints through the assembled pipeline (`oneshot`): the genre
//! backfill, the Better quality page, the duplicate scan's Scan now, the update card, the genre
//! presets, and the recorded facts about sessions, request binding and the lyrics `busy`
//! collision.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode};
use http_body_util::BodyExt;
use octo_core::common::Clock;
use octo_core::lyrics::{LyricsLibraryMode, LyricsLibraryRow, LyricsLibraryRun, LyricsLibraryStatus};
use octo_core::settings::{
    AppSettings, LibraryAction, LibraryActionDefinition, LibraryActionSettings, SoulseekSettings,
    SubsonicSettings, UpgradeSourceChoice,
};
use serde_json::{Value, json};
use tower::ServiceExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::app::AppState;
use crate::controllers::admin::run_caller::queued_job_caller;
use crate::http::pipeline::{App, build};
use crate::http::static_files::StaticAssets;
use crate::services::library::library_action_policy::{LibraryActionPolicy, RunCaller};
use crate::services::updates::native_install::NativeInstall;
use crate::services::updates::release_check::ReleaseCheck;
use crate::services::updates::update_host::UpdateHost;

#[path = "server_words_tests.rs"]
mod server_words_tests;

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("not JSON ({e}): {}", self.body))
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }
}

fn app(state: &AppState) -> App {
    build(state.clone(), &StaticAssets::default(), 0)
}

/// A request as the dashboard sends it: writes carry `X-Octo-Admin`, a body is JSON.
fn request(method: Method, uri: &str, token: Option<&str>, body: Option<Value>) -> Request<Body> {
    let mut builder = Request::builder().method(method.clone()).uri(uri);
    if method != Method::GET {
        builder = builder.header("X-Octo-Admin", "1");
    }
    if let Some(token) = token {
        builder = builder.header("X-Octo-Browse-Token", token);
    }
    match body {
        Some(body) => builder
            .header("Content-Type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap(),
        None => builder.body(Body::empty()).unwrap(),
    }
}

async fn send(app: &App, request: Request<Body>) -> Reply {
    let response = app.clone().oneshot(request).await.expect("the app answers");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response.into_body().collect().await.expect("a body").to_bytes();
    Reply {
        status,
        headers,
        body: String::from_utf8_lossy(&bytes).into_owned(),
    }
}

// ---- The genre backfill -----------------------------------------------------------------------

/// A button that rewrites every tag in a music library cannot be an unauthenticated destructive
/// surface, so every backfill endpoint needs a browse session.
#[tokio::test]
async fn every_backfill_endpoint_requires_a_browse_session() {
    let state = AppState::for_tests(AppSettings::default());
    let app = app(&state);
    let cases = [
        (Method::POST, "/api/admin/genre/backfill"),
        (Method::GET, "/api/admin/genre/backfill"),
        (Method::POST, "/api/admin/genre/backfill/cancel"),
        (Method::POST, "/api/admin/genre/backfill/resume"),
        (Method::POST, "/api/admin/genre/backfill/undo"),
        // Library actions list filenames and usernames, and the resolver answers with a real
        // path, so both are gated the same way.
        (Method::GET, "/api/admin/library-actions"),
        (Method::GET, "/api/admin/library/resolve?id=abc"),
    ];
    for (method, uri) in cases {
        // Sent so the request gets past the admin write guard and reaches the session gate.
        let body = (method == Method::POST).then(|| json!({ "scope": "OctoDownloads", "dryRun": true }));
        let reply = send(&app, request(method.clone(), uri, None, body)).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{method} {uri}");
        assert_eq!(
            reply.body, r#"{"error":"Sign in with your Navidrome admin account first."}"#,
            "{method} {uri}"
        );
    }
}

/// The preset is read-only and has no destructive surface, so it stays open the way the rest of
/// the settings API is.
#[tokio::test]
async fn genre_presets_is_readable_without_a_session() {
    let state = AppState::for_tests(AppSettings::default());
    let reply = send(
        &app(&state),
        request(Method::GET, "/api/admin/genre/presets", None, None),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(reply.body.contains("Hip-Hop"));
}

/// The presets are posted straight back to the settings API, so exact PascalCase keys and the
/// match mode as its NAME.
#[tokio::test]
async fn genre_presets_come_back_in_the_shape_the_settings_api_accepts() {
    let state = AppState::for_tests(AppSettings::default());
    let reply = send(
        &app(&state),
        request(Method::GET, "/api/admin/genre/presets", None, None),
    )
    .await;
    let first = &reply.json()["broad"][0];
    for key in ["Pattern", "Genre", "Enabled"] {
        assert!(first.get(key).is_some(), "{key} must be PascalCase");
    }
    assert_eq!(first["Match"], json!("Contains"));
    // The recorded first rule, byte for byte.
    assert!(reply.body.starts_with(
        r#"{"broad":[{"Id":"e7575dd6a3ed6042ec3f6649","Pattern":"trap latino","Genre":"Latin","Match":"Contains","Enabled":true},"#
    ));
}

/// An admin read from another origin carries no CORS headers.
#[tokio::test]
async fn admin_read_from_another_origin_carries_no_cors_headers() {
    let state = AppState::for_tests(AppSettings::default());
    let request = Request::builder()
        .uri("/api/admin/genre/presets")
        .header("Origin", "http://evil.example")
        .body(Body::empty())
        .unwrap();
    let reply = send(&app(&state), request).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(reply.header("access-control-allow-origin").is_none());
}

// ---- The Better quality page's endpoints -----------------------------------------------------

/// The test state for `allowed` and `dryRun`: library actions on, Better quality on, Soulseek
/// set up.
fn page(allowed: bool, dry_run: bool) -> octo_gate_ticket::Guarded<AppState> {
    AppState::for_tests(AppSettings {
        library_actions: LibraryActionSettings {
            enabled: true,
            dry_run,
            allowed_users: vec![if allowed { "admin" } else { "someone-else" }.to_string()],
            actions: vec![LibraryActionDefinition {
                action: LibraryAction::BetterQuality,
                enabled: true,
                ..Default::default()
            }],
            ..Default::default()
        },
        soulseek: SoulseekSettings {
            base_url: Some("http://127.0.0.1:1".into()),
            username: Some("slskd-user".into()),
            password: Some("slskd-pass".into()),
            ..Default::default()
        },
        ..Default::default()
    })
}

fn upgrade_body() -> Value {
    json!({ "songs": [{ "navidromeId": "nd-1", "title": "Teardrop" }] })
}

#[tokio::test]
async fn the_page_queues_only_for_a_signed_in_admin() {
    let state = page(true, false);
    let app = app(&state);
    let anonymous = send(
        &app,
        request(Method::POST, "/api/admin/upgrades", None, Some(upgrade_body())),
    )
    .await;
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);
    for uri in ["/api/admin/upgrades", "/api/admin/lossy"] {
        assert_eq!(
            send(&app, request(Method::GET, uri, None, None)).await.status,
            StatusCode::UNAUTHORIZED,
            "{uri}"
        );
    }
    assert!(state.upgrade_queue.snapshot().is_empty());

    let token = state.browse_sessions.create("admin");
    let reply = send(
        &app,
        request(
            Method::POST,
            "/api/admin/upgrades",
            Some(&token),
            Some(upgrade_body()),
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::ACCEPTED, "{}", reply.body);
    assert_eq!(reply.body, r#"{"ok":true,"queued":1,"refused":null}"#);
    let jobs = state.upgrade_queue.snapshot();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].requested_by, "admin");
    assert_eq!(jobs[0].origin, "page");

    let doc = send(
        &app,
        request(Method::GET, "/api/admin/upgrades", Some(&token), None),
    )
    .await
    .json();
    let listed = doc["jobs"].as_array().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["id"], json!("nd-1"));
    assert_eq!(doc["gate"]["allowed"], json!(true));
}

/// Refreshing the list is never a validation error ("1" and "true").
#[tokio::test]
async fn refreshing_the_list_is_never_a_validation_error() {
    let state = page(true, false);
    let app = app(&state);
    let token = state.browse_sessions.create("admin");
    for refresh in ["1", "true"] {
        let reply = send(
            &app,
            request(
                Method::GET,
                &format!("/api/admin/lossy?refresh={refresh}"),
                Some(&token),
                None,
            ),
        )
        .await;
        // The test host has no Navidrome admin credential, so the answer is that plain reason,
        // never a "the value is not valid" for the parameter itself.
        assert!(!reply.body.contains("errors"), "{refresh}: {}", reply.body);
        assert!(
            reply.body.contains("Navidrome admin credential"),
            "{refresh}: {}",
            reply.body
        );
    }
}

/// The page queues for a signed-in admin off the allowed list: the dashboard's policy never reads
/// it, and the job is marked as the dashboard's.
#[tokio::test]
async fn an_admin_not_on_the_allowed_list_still_queues_from_the_dashboard() {
    let state = page(false, false);
    let token = state.browse_sessions.create("admin");
    let reply = send(
        &app(&state),
        request(
            Method::POST,
            "/api/admin/upgrades",
            Some(&token),
            Some(upgrade_body()),
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::ACCEPTED, "{}", reply.body);
    let jobs = state.upgrade_queue.snapshot();
    let job = jobs
        .iter()
        .find(|job| job.navidrome_id == "nd-1")
        .expect("the job");
    assert!(job.via.is_some_and(|via| via.is_dashboard()), "{:?}", job.via);
}

/// With rehearsal on the page still queues, and the runner resolves the job's policy as the
/// dashboard's, which replaces for real.
#[tokio::test]
async fn while_dry_run_is_on_the_dashboard_still_queues() {
    let state = page(true, true);
    let token = state.browse_sessions.create("admin");
    let reply = send(
        &app(&state),
        request(
            Method::POST,
            "/api/admin/upgrades",
            Some(&token),
            Some(upgrade_body()),
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::ACCEPTED, "{}", reply.body);
    let jobs = state.upgrade_queue.snapshot();
    let job = jobs
        .iter()
        .find(|job| job.navidrome_id == "nd-1")
        .expect("the job");
    assert!(job.via.is_some_and(|via| via.is_dashboard()), "{:?}", job.via);
    let caller = queued_job_caller(job);
    assert!(matches!(caller, RunCaller::Dashboard(_)));
    let current = state.settings.current();
    assert!(
        LibraryActionPolicy::for_run(&caller, &current.library_actions)
            .acts_for_real(LibraryAction::BetterQuality)
    );
}

#[tokio::test]
async fn a_write_from_another_site_is_refused_even_signed_in() {
    let state = page(true, false);
    let token = state.browse_sessions.create("admin");
    let request = Request::builder()
        .method(Method::POST)
        .uri("/api/admin/upgrades")
        .header("X-Octo-Browse-Token", token)
        .header("Content-Type", "application/json")
        .body(Body::from(upgrade_body().to_string()))
        .unwrap();
    let reply = send(&app(&state), request).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert!(state.upgrade_queue.snapshot().is_empty());
}

/// Every ask names a Navidrome id (`UpgradeAsk.NavidromeId` is required), checked before the
/// session; cancel and clear answer counts.
#[tokio::test]
async fn an_ask_without_an_id_is_a_validation_error_and_cancel_and_clear_count() {
    let state = page(true, false);
    let app = app(&state);
    let reply = send(
        &app,
        request(
            Method::POST,
            "/api/admin/upgrades",
            None,
            Some(json!({ "songs": [{ "title": "x" }] })),
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.json()["errors"],
        json!({ "Songs[0].NavidromeId": ["The NavidromeId field is required."] })
    );

    let token = state.browse_sessions.create("admin");
    send(
        &app,
        request(
            Method::POST,
            "/api/admin/upgrades",
            Some(&token),
            Some(upgrade_body()),
        ),
    )
    .await;
    let reply = send(
        &app,
        request(
            Method::POST,
            "/api/admin/upgrades/cancel",
            Some(&token),
            Some(json!({ "ids": ["nd-1", "nothing"] })),
        ),
    )
    .await;
    assert_eq!(reply.body, r#"{"ok":true,"cancelled":1}"#);
    let reply = send(
        &app,
        request(Method::POST, "/api/admin/upgrades/clear", Some(&token), None),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(
        reply.body.starts_with(r#"{"ok":true,"cleared":"#),
        "{}",
        reply.body
    );
}

// ---- The duplicate scan ------------------------------------------------------------------------

#[tokio::test]
async fn scan_now_with_duplicates_off_says_what_to_turn_on() {
    let state = AppState::for_tests(AppSettings::default());
    let reply = send(
        &app(&state),
        request(Method::POST, "/api/admin/duplicates/scan", None, None),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert!(reply.body.contains("Duplicates"));
}

// ---- The update card --------------------------------------------------------------------------

/// GitHub's release list, apps' and draft releases included.
const RELEASES: &str = r####"
[
  { "tag_name": "desktop-v1.3.2", "name": "Octo for Windows and Linux 1.3.2", "draft": false, "prerelease": false, "body": "app", "html_url": "https://github.com/winters27/octo/releases/tag/desktop-v1.3.2", "published_at": "2026-10-03T10:42:57Z" },
  { "tag_name": "2026.10.05", "name": "2026.10.05", "draft": true, "prerelease": false, "body": "draft", "html_url": "", "published_at": null },
  { "tag_name": "2026.10.04", "name": "2026.10.04", "draft": false, "prerelease": true, "body": "pre", "html_url": "", "published_at": "2026-10-04T10:00:00Z" },
  { "tag_name": "android-v1.3.0", "name": "Octo for Android 1.3.0", "draft": false, "prerelease": false, "body": "app", "html_url": "", "published_at": "2026-10-03T11:20:07Z" },
  { "tag_name": "2026.10.02.1", "name": "", "draft": false, "prerelease": false, "body": "### Fix\n- one", "html_url": "https://github.com/winters27/octo/releases/tag/2026.10.02.1", "published_at": "2026-10-02T22:00:00Z" },
  { "tag_name": "2026.10.02", "name": "2026.10.02", "draft": false, "prerelease": false, "body": "two", "html_url": "https://github.com/winters27/octo/releases/tag/2026.10.02", "published_at": "2026-10-02T20:00:00Z" },
  { "tag_name": "2026.10.01", "name": "2026.10.01", "draft": false, "prerelease": false, "body": "one", "html_url": "https://github.com/winters27/octo/releases/tag/2026.10.01", "published_at": "2026-10-01T21:33:35Z" }
]
"####;

/// The update card's API, with a release check that knows a newer release.
struct UpdateFixture {
    dir: tempfile::TempDir,
    github: MockServer,
    state: octo_gate_ticket::Guarded<AppState>,
}

impl UpdateFixture {
    async fn start(running: &str) -> UpdateFixture {
        Self::start_with(running, None).await
    }

    /// The fixture as a native install from /opt/octo on an x86-64 server.
    async fn start_native(running: &str) -> UpdateFixture {
        let install = NativeInstall {
            dir: std::path::PathBuf::from("/opt/octo"),
            arch: Some("amd64"),
        };
        Self::start_with(running, Some(install)).await
    }

    async fn start_with(running: &str, native: Option<NativeInstall>) -> UpdateFixture {
        Self::start_in(running, native, AppSettings::default()).await
    }

    /// The fixture with automatic checks off: its release check has asked nothing.
    async fn start_off(running: &str) -> UpdateFixture {
        let mut settings = AppSettings::default();
        settings.updates.check = false;
        Self::start_in(running, None, settings).await
    }

    async fn start_in(running: &str, native: Option<NativeInstall>, settings: AppSettings) -> UpdateFixture {
        let dir = tempfile::tempdir().expect("a temp dir");
        let update_dir = dir.path().join("update");
        std::fs::create_dir_all(&update_dir).unwrap();
        let github = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/winters27/octo/releases"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(RELEASES.as_bytes().to_vec(), "application/json"),
            )
            .mount(&github)
            .await;
        let state = AppState::for_tests(settings);
        let check = ReleaseCheck::with_parts(
            update_dir.join("release.json"),
            reqwest::Client::new(),
            &github.uri(),
            state.settings.clone(),
            Clock::system(),
            running,
        );
        check.check(false).await;
        let state = state.map(|state| {
            let mut inner = Arc::into_inner(state.inner).expect("nothing else holds a test state");
            inner.release_check = Arc::new(check);
            inner.update_host = Arc::new(UpdateHost::for_install(&update_dir, Clock::system(), native));
            AppState {
                inner: Arc::new(inner),
            }
        });
        UpdateFixture {
            dir,
            github,
            state,
        }
    }

    fn update_dir(&self) -> std::path::PathBuf {
        self.dir.path().join("update")
    }

    fn helper(&self) {
        self.helper_of("2", "git");
    }

    /// Presses Check for updates.
    async fn check_now(&self) -> Value {
        send(
            &app(&self.state),
            request(Method::POST, "/api/admin/update/check", None, None),
        )
        .await
        .json()
    }

    /// How many times GitHub was asked.
    async fn asked(&self) -> usize {
        self.github.received_requests().await.unwrap_or_default().len()
    }

    fn helper_of(&self, version: &str, mode: &str) {
        std::fs::write(
            self.update_dir().join("helper"),
            format!("version={version}\nmode={mode}\ndir=/opt/octo\n"),
        )
        .unwrap();
    }

    fn requested(&self) -> bool {
        self.update_dir().join("request").exists()
    }

    async fn get(&self) -> Value {
        send(
            &app(&self.state),
            request(Method::GET, "/api/admin/update", None, None),
        )
        .await
        .json()
    }

    async fn post(&self, tag: &str) -> Reply {
        send(
            &app(&self.state),
            request(
                Method::POST,
                "/api/admin/update",
                None,
                Some(json!({ "tag": tag })),
            ),
        )
        .await
    }
}

fn started_now() -> String {
    format!("started={}", chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ"))
}

#[tokio::test]
async fn the_card_says_what_is_new_and_what_to_run() {
    let f = UpdateFixture::start("2026.10.01").await;
    let view = f.get().await;
    assert_eq!(view["running"], json!("2026.10.01"));
    assert_eq!(view["updateAvailable"], json!(true));
    assert_eq!(view["standing"], json!("behind"));
    assert_eq!(view["latest"]["tag"], json!("2026.10.02.1"));
    assert_eq!(view["newer"].as_array().unwrap().len(), 2);
    assert_eq!(view["helper"]["installed"], json!(false));
    assert_eq!(
        view["command"],
        json!(
            "git fetch --tags && git checkout --detach 2026.10.02.1 && (docker compose pull octo yt-dlp-shim octo-sonic || docker compose --profile source build octo-source yt-dlp-shim-source octo-sonic-source) && docker compose up -d"
        )
    );
    assert_eq!(
        view["imageCommand"],
        json!(
            "docker compose pull octo yt-dlp-shim octo-sonic && docker compose up -d octo yt-dlp-shim octo-sonic"
        )
    );
    assert_eq!(view["install"], json!("docker"));
    assert!(view.get("native").is_none());
}

#[tokio::test]
async fn a_native_install_gets_the_release_files_for_its_cpu_and_the_steps() {
    let f = UpdateFixture::start_native("2026.10.01").await;
    let view = f.get().await;
    // The version facts stay as they are for Docker.
    assert_eq!(view["running"], json!("2026.10.01"));
    assert_eq!(view["updateAvailable"], json!(true));
    assert_eq!(view["latest"]["tag"], json!("2026.10.02.1"));
    assert_eq!(view["install"], json!("native"));
    let native = &view["native"];
    assert_eq!(native["dir"], json!("/opt/octo"));
    assert_eq!(native["arch"], json!("amd64"));
    assert_eq!(native["shimDir"], json!("/opt/octo-yt-dlp-shim"));
    assert_eq!(
        native["files"],
        json!([
            "octo-2026.10.02.1-linux-amd64.tar.gz",
            "octo-yt-dlp-shim-2026.10.02.1.tar.gz",
            "SHA256SUMS"
        ])
    );
    assert_eq!(
        native["download"],
        json!("https://github.com/winters27/octo/releases/download/2026.10.02.1/")
    );
    let command = native["command"].as_str().unwrap();
    let steps: Vec<&str> = command.lines().collect();
    assert_eq!(
        steps[1],
        "base=https://github.com/winters27/octo/releases/download/2026.10.02.1 &&"
    );
    assert_eq!(
        steps[2],
        r#"curl -fLO "$base/octo-2026.10.02.1-linux-amd64.tar.gz" &&"#
    );
    assert_eq!(steps[5], "sha256sum -c --ignore-missing SHA256SUMS &&");
    assert!(steps.contains(&"mv /opt/octo /opt/octo.previous &&"), "{command}");
    assert_eq!(*steps.last().unwrap(), "systemctl restart octo-yt-dlp-shim octo");
}

#[tokio::test]
async fn a_native_install_is_never_handed_to_a_helper() {
    let f = UpdateFixture::start_native("2026.10.01").await;
    // Even a helper file left from a Docker install on the same host is not asked.
    f.helper();
    let reply = f.post("2026.10.02.1").await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert!(
        reply.json()["error"]
            .as_str()
            .unwrap()
            .contains("runs without Docker")
    );
    assert!(!f.requested());
}

#[tokio::test]
async fn an_old_helper_is_not_asked_and_the_card_says_to_reinstall_it() {
    let f = UpdateFixture::start("2026.10.01").await;
    // The helper of 2026.10.05 and before, left in place when reinstalling it failed.
    f.helper_of("1", "build");
    let reply = f.post("2026.10.02.1").await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert!(
        reply.json()["error"]
            .as_str()
            .unwrap()
            .contains("scripts/updater/install-updater.sh")
    );
    assert!(!f.requested());
    let view = f.get().await;
    assert_eq!(view["helper"]["outdated"], json!(true));
    assert_eq!(
        view["reinstallCommand"],
        json!("scripts/updater/install-updater.sh")
    );
}

#[tokio::test]
async fn the_current_helper_is_not_called_outdated() {
    let f = UpdateFixture::start("2026.10.01").await;
    f.helper();
    let helper = f.get().await["helper"].clone();
    assert_eq!(helper["outdated"], json!(false));
    assert_eq!(helper["mode"], json!("git"));
}

#[tokio::test]
async fn without_the_helper_nothing_is_requested() {
    let f = UpdateFixture::start("2026.10.01").await;
    let reply = f.post("2026.10.02.1").await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert!(reply.json()["error"].as_str().unwrap().contains("helper"));
    assert!(!f.requested());
}

#[tokio::test]
async fn only_the_newest_release_can_be_asked_for() {
    let f = UpdateFixture::start("2026.10.01").await;
    f.helper();
    assert_eq!(f.post("2026.10.02").await.status, StatusCode::CONFLICT);
    assert!(!f.requested());
}

#[tokio::test]
async fn update_now_hands_the_release_to_the_helper_once() {
    let f = UpdateFixture::start("2026.10.01").await;
    f.helper();
    let reply = f.post("2026.10.02.1").await;
    assert_eq!(reply.status, StatusCode::ACCEPTED, "{}", reply.body);
    let id = reply.json()["id"].as_str().unwrap().to_string();
    let lines = std::fs::read_to_string(f.update_dir().join("request")).unwrap();
    let lines: Vec<&str> = lines.lines().collect();
    assert!(lines.contains(&format!("id={id}").as_str()));
    assert!(lines.contains(&"tag=2026.10.02.1"));
    assert!(lines.contains(&"by=dashboard"));

    assert_eq!(f.get().await["pending"], json!(true));
    assert_eq!(f.post("2026.10.02.1").await.status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn nothing_is_newer_so_nothing_is_requested() {
    let f = UpdateFixture::start("2026.10.02.1").await;
    f.helper();
    assert_eq!(f.post("2026.10.02.1").await.status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn a_page_on_another_site_cannot_start_an_update() {
    let f = UpdateFixture::start("2026.10.01").await;
    f.helper();
    let request = Request::builder()
        .method(Method::POST)
        .uri("/api/admin/update")
        .header("Content-Type", "application/json")
        .body(Body::from(r#"{"tag":"2026.10.02.1"}"#))
        .unwrap();
    assert_eq!(send(&app(&f.state), request).await.status, StatusCode::FORBIDDEN);
    assert!(!f.requested());
}

#[tokio::test]
async fn octo_back_on_the_release_means_the_run_finished() {
    let f = UpdateFixture::start("2026.10.02.1").await;
    std::fs::write(
        f.update_dir().join("status"),
        [
            "id=a",
            "tag=2026.10.02.1",
            "from=2026.10.01",
            "state=restarting",
            "step=Restarting Octo",
            &started_now(),
        ]
        .join("\n"),
    )
    .unwrap();
    assert_eq!(f.get().await["run"]["state"], json!("done"));
}

#[tokio::test]
async fn a_failed_run_carries_the_end_of_the_log() {
    let f = UpdateFixture::start("2026.10.01").await;
    std::fs::write(
        f.update_dir().join("status"),
        [
            "id=a",
            "tag=2026.10.02.1",
            "state=failed",
            "error=The build failed, so nothing was restarted.",
            &started_now(),
        ]
        .join("\n"),
    )
    .unwrap();
    let log: Vec<String> = (1..=60).map(|i| format!("line {i}")).collect();
    std::fs::write(f.update_dir().join("log"), log.join("\n")).unwrap();
    let run = f.get().await["run"].clone();
    assert_eq!(run["state"], json!("failed"));
    let log = run["log"].as_array().unwrap();
    assert_eq!(log.len(), 40);
    assert_eq!(log[39], json!("line 60"));
}

/// The card with checks off, byte for byte (`09-admin/update`: the relaxed encoder, so `&` and
/// `<` go out unescaped), and the refusal it gives an update. The commands and `reinstallCommand`
/// pull Octo and install helper version 2.
#[tokio::test]
async fn with_checks_off_the_card_and_the_refusal_match_the_baseline() {
    let mut settings = AppSettings::default();
    settings.updates.check = false;
    let state = AppState::for_tests(settings);
    let app = app(&state);
    let reply = send(&app, request(Method::GET, "/api/admin/update", None, None)).await;
    let running = state.release_check.running().to_string();
    assert_eq!(
        reply.body,
        format!(
            r#"{{"enabled":false,"repo":"winters27/octo","running":"{running}","latest":null,"newer":[],"updateAvailable":false,"standing":"unknown","checkedUtc":null,"error":null,"askedByHand":false,"helper":{{"installed":false}},"reinstallCommand":"scripts/updater/install-updater.sh","pending":false,"pendingId":null,"unanswered":null,"run":null,"command":"git fetch --tags && git checkout --detach <release> && (docker compose pull octo yt-dlp-shim octo-sonic || docker compose --profile source build octo-source yt-dlp-shim-source octo-sonic-source) && docker compose up -d","imageCommand":"docker compose pull octo yt-dlp-shim octo-sonic && docker compose up -d octo yt-dlp-shim octo-sonic","install":"docker"}}"#
        )
    );
    let reply = send(
        &app,
        request(
            Method::POST,
            "/api/admin/update",
            None,
            Some(json!({ "tag": "2099.01.01.1" })),
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert_eq!(
        reply.body,
        r#"{"error":"Press Check for updates first, so Octo knows which release is newest."}"#
    );
}

// ---- Sessions, request binding and the recorded answers ----------------------------------------

/// `browse_user` re-issues the cookie on the settings and browse endpoints; the cover-upgrade and
/// lyrics endpoints only check `signed`, so they never set it.
#[tokio::test]
async fn only_admin_controller_endpoints_renew_the_cookie() {
    let state = AppState::for_tests(AppSettings::default());
    let app = app(&state);
    let token = state.browse_sessions.create("admin");
    let with_cookie = |uri: &str| {
        Request::builder()
            .uri(uri)
            .header("Cookie", format!("octo_browse={token}"))
            .body(Body::empty())
            .unwrap()
    };
    let reply = send(&app, with_cookie("/api/admin/notices")).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.body, r#"{"entries":[],"duplicateScan":null}"#);
    assert_eq!(
        reply.header("set-cookie"),
        Some(
            format!("octo_browse={token}; max-age=7776000; path=/api/admin; samesite=strict; httponly")
                .as_str()
        )
    );
    let reply = send(&app, with_cookie("/api/admin/covers/upgrade")).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(reply.header("set-cookie").is_none());
    // A header token alone is never answered with a cookie.
    let reply = send(
        &app,
        request(Method::GET, "/api/admin/notices", Some(&token), None),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(reply.header("set-cookie").is_none());
    // A stale cookie hides a valid header.
    let stale = Request::builder()
        .uri("/api/admin/library-actions")
        .header("Cookie", "octo_browse=stale")
        .header("X-Octo-Browse-Token", token.as_str())
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&app, stale).await.status, StatusCode::UNAUTHORIZED);
}

/// The idle runs as the reference recording has them (`09-admin/genre-backfill`,
/// `covers-upgrade`; the genre run also says whether one is `pending`), with the music path the
/// configuration gives.
#[tokio::test]
async fn the_idle_runs_answer_the_baselines_shape() {
    let state = AppState::for_tests(AppSettings::default());
    let app = app(&state);
    let token = state.browse_sessions.create("admin");
    let reply = send(
        &app,
        request(Method::GET, "/api/admin/genre/backfill", Some(&token), None),
    )
    .await;
    // The handler-test state points Library:DownloadPath at a temp folder; the recorded
    // shape is the same with that path in place of "./downloads".
    let music_path = state
        .settings
        .raw("Library:DownloadPath")
        .expect("a test download path");
    assert_eq!(
        reply.body,
        format!(
            r#"{{"runId":"","status":"Idle","pending":false,"scope":"OctoDownloads","dryRun":true,"startedUtc":null,"finishedUtc":null,"total":0,"processed":0,"changed":0,"cleared":0,"skipped":0,"failed":0,"lastPath":null,"reason":null,"errors":[],"preview":[],"canResume":false,"canUndo":false,"settingsChanged":false,"musicPath":{}}}"#,
            octo_core::json::to_string(&music_path)
        )
    );
    let reply = send(
        &app,
        request(Method::GET, "/api/admin/covers/upgrade", Some(&token), None),
    )
    .await;
    let mut run = reply.json();
    run.as_object_mut().unwrap().remove("musicPath");
    assert_eq!(
        octo_core::json::to_string(&run),
        r#"{"runId":"","status":"Idle","scope":"OctoDownloads","mode":"Scan","dryRun":true,"smallerThan":1000,"picked":null,"soft":0,"folderCovers":true,"fullSize":false,"undo":false,"startedUtc":null,"finishedUtc":null,"total":0,"processed":0,"upgraded":0,"kept":0,"files":0,"failed":0,"lastFolder":null,"reason":null,"songsTotal":0,"songsRead":0,"albumsTotal":0,"albumsDone":0,"errors":[],"preview":[],"canResume":false,"busy":false,"canUndo":false}"#
    );
}

/// The lyrics page's status is written with the run's busy count beside `running` (it once could
/// not be written at all, two members being `busy`), and only once signed in.
#[tokio::test]
async fn the_lyrics_status_with_rows_and_a_busy_count_is_written() {
    let state = AppState::for_tests(AppSettings::default());
    state.lyrics_library_store.replace(LyricsLibraryRun {
        run_id: "r1".to_string(),
        status: LyricsLibraryStatus::Completed,
        mode: LyricsLibraryMode::Preview,
        busy: 2,
        rows: vec![LyricsLibraryRow {
            id: "a".to_string(),
            path: "/music/a.mp3".to_string(),
            artist: "A".to_string(),
            title: "T".to_string(),
            result: "found".to_string(),
            kind: Some("word".to_string()),
            source: Some("KuGou".to_string()),
            preview: vec!["first".to_string()],
            found_synced: Some("[00:01.00]secret text".to_string()),
            ..LyricsLibraryRow::default()
        }],
        ..LyricsLibraryRun::default()
    });
    let app = app(&state);
    let reply = send(
        &app,
        request(Method::GET, "/api/admin/lyrics/library", None, None),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    let token = state.browse_sessions.create("admin");
    let reply = send(
        &app,
        request(Method::GET, "/api/admin/lyrics/library", Some(&token), None),
    )
    .await;

    assert_eq!(reply.status, StatusCode::OK);
    let json = reply.json();
    assert_eq!(json["busy"], json!(2));
    assert_eq!(json["running"], json!(false));
    assert_eq!(json["rows"][0]["result"], json!("found"));
    // The found lyrics stay on the server.
    assert!(!reply.body.contains("secret text"));
}

/// The cover page's status, as the same kind of page.
#[tokio::test]
async fn the_cover_status_is_written() {
    let state = AppState::for_tests(AppSettings::default());
    let app = app(&state);
    let token = state.browse_sessions.create("admin");
    let reply = send(
        &app,
        request(Method::GET, "/api/admin/covers/upgrade", Some(&token), None),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
}

/// Request binding runs before the action: a missing required member, a bad bool and an empty
/// body are 400s whether or not anyone is signed in; a body that is not JSON is a 415.
/// Every endpoint with a JSON body refuses a body as read into that endpoint's own shape: the
/// path it had reached, its words, where the reader stood, and the parameter's own entry first
/// (an optional body has none).
#[tokio::test]
async fn a_body_that_cannot_be_read_is_refused_as_each_endpoint_record_read_it() {
    let state = AppState::for_tests(AppSettings::default());
    let app = app(&state);
    let depth = "Expected depth to be zero at the end of the JSON payload. There is an open JSON object or array that should be closed.";
    let cases: [(&str, &str, Option<&str>, &str, String); 6] = [
        // The reference recording (17-covers-explicit/covers-start-bad-json).
        (
            "/api/admin/covers/upgrade",
            "{\"scope\": ",
            Some("request"),
            "$.scope",
            format!("{depth} Path: $.scope | LineNumber: 0 | BytePositionInLine: 10."),
        ),
        (
            "/api/admin/health/apply",
            "{\"steps\": [{\"with\": {\"a\": 1}}]}",
            Some("request"),
            "$.steps[0].with.a",
            "The JSON value could not be converted to System.String. Path: $.steps[0].with.a | LineNumber: 0 | BytePositionInLine: 27.".into(),
        ),
        (
            "/api/admin/upgrades",
            "{\"songs\": [{\"navidromeId\": \"x\", \"pick\": {\"size\": \"big\"}}]}",
            Some("request"),
            "$.songs[0].pick.size",
            "The JSON value could not be converted to System.Int64. Path: $.songs[0].pick.size | LineNumber: 0 | BytePositionInLine: 54.".into(),
        ),
        (
            "/api/admin/genre/backfill",
            "{\"dryRun\": \"yes\"}",
            Some("request"),
            "$.dryRun",
            "The JSON value could not be converted to Octo.Controllers.AdminController+GenreBackfillStartRequest. Path: $.dryRun | LineNumber: 0 | BytePositionInLine: 16.".into(),
        ),
        (
            "/api/admin/browse/auth",
            "{\"username\": [",
            Some("req"),
            "$.username",
            format!("{depth} Path: $.username | LineNumber: 0 | BytePositionInLine: 14."),
        ),
        (
            "/api/admin/find",
            "[1]",
            None,
            "$",
            "The JSON value could not be converted to Octo.Controllers.AdminDownloadsController+FindRequest. Path: $ | LineNumber: 0 | BytePositionInLine: 1.".into(),
        ),
    ];
    for (uri, body, parameter, path, message) in cases {
        let request = Request::builder()
            .method(Method::POST)
            .uri(uri)
            .header("X-Octo-Admin", "1")
            .header("Content-Type", "application/json")
            .body(Body::from(body))
            .unwrap();
        let reply = send(&app, request).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{uri}: {}", reply.body);
        let errors = reply.json()["errors"].clone();
        let keys: Vec<String> = errors.as_object().expect("errors").keys().cloned().collect();
        let mut expected_keys: Vec<String> = parameter.map(str::to_string).into_iter().collect();
        expected_keys.push(path.to_string());
        assert_eq!(keys, expected_keys, "{uri}");
        if let Some(parameter) = parameter {
            assert_eq!(
                errors[parameter][0],
                format!("The {parameter} field is required."),
                "{uri}"
            );
        }
        assert_eq!(errors[path][0], message.as_str(), "{uri}");
    }
}

#[tokio::test]
async fn binding_failures_come_before_the_session() {
    let state = AppState::for_tests(AppSettings::default());
    let app = app(&state);
    let reply = send(
        &app,
        request(
            Method::POST,
            "/api/admin/lyrics/review/dismiss",
            None,
            Some(json!({})),
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.header("content-type"),
        Some("application/problem+json; charset=utf-8")
    );
    assert_eq!(
        reply.json()["errors"],
        json!({ "Path": ["The Path field is required."] })
    );

    let reply = send(
        &app,
        request(
            Method::POST,
            "/api/admin/lyrics/choice",
            None,
            Some(json!({ "id": "x" })),
        ),
    )
    .await;
    assert_eq!(
        reply.json()["errors"],
        json!({ "Candidate": ["The Candidate field is required."] })
    );

    let reply = send(
        &app,
        request(
            Method::GET,
            "/api/admin/covers/upgrade/thumb/abc?found=maybe",
            None,
            None,
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.json()["errors"],
        json!({ "found": ["The value 'maybe' is not valid."] })
    );

    let empty = Request::builder()
        .method(Method::POST)
        .uri("/api/admin/genre/backfill")
        .header("X-Octo-Admin", "1")
        .header("Content-Type", "application/json")
        .body(Body::empty())
        .unwrap();
    let reply = send(&app, empty).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.json()["errors"],
        json!({ "": ["A non-empty request body is required."], "request": ["The request field is required."] })
    );

    let plain = Request::builder()
        .method(Method::POST)
        .uri("/api/admin/update")
        .header("X-Octo-Admin", "1")
        .header("Content-Type", "text/plain")
        .body(Body::from("{}"))
        .unwrap();
    assert_eq!(send(&app, plain).await.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
}

/// The refusals the reference recording has for a signed-in admin with everything off.
#[tokio::test]
async fn the_refusals_match_the_baseline() {
    // The recorded stack fetches lyrics; everything else is off.
    let mut settings = AppSettings::default();
    settings.metadata.fetch_lyrics = true;
    let state = AppState::for_tests(settings);
    let app = app(&state);
    let token = state.browse_sessions.create("admin");
    let cases: [(Method, &str, Option<Value>, StatusCode, &str); 11] = [
        (
            Method::POST,
            "/api/admin/covers/upgrade",
            Some(json!({ "albums": [] })),
            StatusCode::BAD_REQUEST,
            r#"{"error":"Pick at least one album."}"#,
        ),
        (
            Method::POST,
            "/api/admin/lyrics/library",
            Some(json!({ "mode": "Preview", "picked": [] })),
            StatusCode::BAD_REQUEST,
            r#"{"error":"Pick at least one song."}"#,
        ),
        (
            Method::POST,
            "/api/admin/genre/backfill",
            Some(json!({ "dryRun": true })),
            StatusCode::BAD_REQUEST,
            r#"{"error":"Turn genre normalization on first, or a run would change nothing."}"#,
        ),
        (
            Method::POST,
            "/api/admin/upgrades",
            Some(json!({ "songs": [] })),
            StatusCode::BAD_REQUEST,
            r#"{"error":"No songs picked."}"#,
        ),
        (
            Method::POST,
            "/api/admin/review-sweep/start",
            None,
            StatusCode::BAD_REQUEST,
            r#"{"error":"Turn on library actions and Review, set how many songs an hour to check, and save, first."}"#,
        ),
        (
            Method::POST,
            "/api/admin/review-sweep/recheck-octo",
            None,
            StatusCode::BAD_REQUEST,
            r#"{"error":"Turn on library actions and Review, and save, first."}"#,
        ),
        (
            Method::POST,
            "/api/admin/youtube-check/start",
            None,
            StatusCode::BAD_REQUEST,
            r#"{"error":"Turn on library actions and Review, set how many songs an hour to check, put someone on the allowed list, and save, first."}"#,
        ),
        (
            Method::POST,
            "/api/admin/genre/backfill/resume",
            None,
            StatusCode::BAD_REQUEST,
            r#"{"error":"There is nothing to resume."}"#,
        ),
        (
            Method::POST,
            "/api/admin/genre/backfill/undo",
            None,
            StatusCode::BAD_REQUEST,
            r#"{"error":"There is no backfill to undo."}"#,
        ),
        (
            Method::POST,
            "/api/admin/covers/upgrade/undo",
            None,
            StatusCode::BAD_REQUEST,
            r#"{"error":"There is no cover upgrade to undo."}"#,
        ),
        (
            Method::GET,
            "/api/admin/library/resolve",
            None,
            StatusCode::BAD_REQUEST,
            r#"{"error":"Pass the Navidrome song id as ?id="}"#,
        ),
    ];
    for (method, uri, body, status, expected) in cases {
        let reply = send(&app, request(method.clone(), uri, Some(&token), body)).await;
        assert_eq!(reply.status, status, "{method} {uri}: {}", reply.body);
        assert_eq!(reply.body, expected, "{method} {uri}");
    }
    for (uri, expected) in [
        ("/api/admin/review-sweep/pause", r#"{"ok":true}"#),
        ("/api/admin/review-sweep/reset", r#"{"ok":true}"#),
        ("/api/admin/youtube-check/pause", r#"{"ok":true}"#),
        ("/api/admin/youtube-check/resume", r#"{"ok":true}"#),
        ("/api/admin/genre/backfill/cancel", r#"{"cancelling":true}"#),
        ("/api/admin/covers/upgrade/cancel", r#"{"cancelling":true}"#),
        ("/api/admin/lyrics/library/cancel", r#"{"cancelling":true}"#),
    ] {
        let reply = send(&app, request(Method::POST, uri, Some(&token), None)).await;
        assert_eq!(reply.status, StatusCode::ACCEPTED, "{uri}");
        assert_eq!(reply.body, expected, "{uri}");
    }
    // A thumbnail nobody has is a ProblemDetails 404 that still carries the cache header.
    let reply = send(
        &app,
        request(
            Method::GET,
            "/api/admin/covers/upgrade/thumb/abc?found=true",
            Some(&token),
            None,
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(reply.header("cache-control"), Some("private, max-age=300"));
    assert_eq!(
        reply.header("content-type"),
        Some("application/problem+json; charset=utf-8")
    );
}

/// While another library job (the tidy) writes the music folder, a genre re-tag is refused
/// with that job's name; a preview, which writes nothing, still starts.
#[tokio::test]
async fn a_genre_apply_waits_for_another_library_job() {
    let settings = AppSettings {
        genre: octo_core::settings::GenreSettings {
            enabled: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let state = AppState::for_tests(settings);
    let app = app(&state);
    let token = state.browse_sessions.create("admin");
    let tidy = state
        .library_write_gate
        .begin_job(crate::services::gate::test_kit::leaked_unlocked(), "Tidy artists")
        .await
        .expect("free");

    let apply = send(
        &app,
        request(
            Method::POST,
            "/api/admin/genre/backfill",
            Some(&token),
            Some(json!({ "scope": "OctoDownloads", "dryRun": false })),
        ),
    )
    .await;
    assert_eq!(apply.status, StatusCode::CONFLICT, "{}", apply.body);
    assert!(
        apply.body.contains("Tidy artists is changing the music folder"),
        "{}",
        apply.body
    );

    let preview = send(
        &app,
        request(
            Method::POST,
            "/api/admin/genre/backfill",
            Some(&token),
            Some(json!({ "scope": "OctoDownloads", "dryRun": true })),
        ),
    )
    .await;
    assert_eq!(preview.status, StatusCode::ACCEPTED, "{}", preview.body);
    drop(tidy);
}

/// The ratings not acted on, newest first, with the reason in plain words, behind the browse
/// session like the action history.
#[tokio::test]
async fn ignored_ratings_list_the_reason_behind_the_session() {
    use crate::services::library::{IgnoredRating, RatingIgnored};
    use octo_core::settings::LibraryAction;

    let state = AppState::for_tests(AppSettings::default());
    let app = app(&state);
    let at = chrono::DateTime::parse_from_rfc3339("2026-10-13T08:00:00Z")
        .expect("a time")
        .with_timezone(&chrono::Utc);
    for (song, reason) in [
        ("nd-1", RatingIgnored::RatingsOff),
        ("nd-2", RatingIgnored::NotAllowed),
    ] {
        state.library_action_rating_worker.note_ignored(IgnoredRating {
            at_utc: at,
            username: "alice".into(),
            song_id: song.into(),
            artist: Some("Massive Attack".into()),
            title: (song == "nd-2").then(|| "Teardrop".to_string()),
            rating: 1,
            action: LibraryAction::Delete,
            reason: reason.reason("alice"),
        });
    }

    let signed_out = send(
        &app,
        request(
            Method::GET,
            "/api/admin/library-actions/ignored-ratings",
            None,
            None,
        ),
    )
    .await;
    assert_eq!(signed_out.status, StatusCode::UNAUTHORIZED);

    let token = state.browse_sessions.create("admin");
    let reply = send(
        &app,
        request(
            Method::GET,
            "/api/admin/library-actions/ignored-ratings",
            Some(&token),
            None,
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let body: Value = serde_json::from_str(&reply.body).expect("JSON");
    assert_eq!(
        body,
        json!({"entries": [
            {
                "atUtc": "2026-10-13T08:00:00Z",
                "username": "alice",
                "songId": "nd-2",
                "artist": "Massive Attack",
                "title": "Teardrop",
                "rating": 1,
                "action": "Delete",
                "reason": "alice is not on the allowed list. Add them to Who may trigger actions under Library actions.",
            },
            {
                "atUtc": "2026-10-13T08:00:00Z",
                "username": "alice",
                "songId": "nd-1",
                "artist": "Massive Attack",
                "title": null,
                "rating": 1,
                "action": "Delete",
                "reason": "Star ratings are off. Turn on Star ratings as commands under Library actions.",
            },
        ]})
    );
}

/// The page's list says, for each lossy song, when it was added, its genres and year, and how
/// sure its AcoustID match is: from its download's own check (with the score), else from the
/// library tag check, else not checked; and how many songs one press and the queue take.
#[tokio::test]
async fn the_list_carries_what_the_page_filters_on() {
    use chrono::{TimeZone, Utc};
    use futures::FutureExt;
    use octo_core::models::download::acquisition_event::acquisition_event_kinds;
    use octo_core::models::download::{AcquisitionEvent, DownloadHistoryEntry};

    use crate::services::library::library_identity_sweep::CheckedSong;
    use crate::services::library::quality_upgrade_worker::{LibrarySongRow, SongsWalked};

    let mut settings = AppSettings::default();
    settings.subsonic.admin_username = Some("admin".into());
    settings.subsonic.admin_password = Some("synthetic-admin-password".into());
    let state = AppState::for_tests(settings);
    let song = |id: &str, file: &str, genres: &[&str]| LibrarySongRow {
        id: id.into(),
        path: format!("/music/{file}"),
        library_path: Some("/music".into()),
        size: 4_000_000,
        suffix: "mp3".into(),
        bit_rate: 128,
        title: id.into(),
        artist: "Massive Attack".into(),
        genres: genres.iter().map(|g| g.to_string()).collect(),
        year: Some(1998),
        added_utc: Some(Utc.with_ymd_and_hms(2026, 9, 1, 12, 0, 0).unwrap()),
        ..Default::default()
    };
    let rows = vec![
        song("nd-unsure", "unsure.mp3", &["Trip Hop"]),
        song("nd-swept", "swept.mp3", &["Electronic", "Trip Hop"]),
        song("nd-plain", "plain.mp3", &[]),
    ];
    state.quality_upgrade_worker.configure(move |seams| {
        let rows = rows.clone();
        seams.list_songs = Arc::new(move || {
            let rows = rows.clone();
            async move { SongsWalked::of(rows, true) }.boxed()
        });
    });
    state.download_history.record(DownloadHistoryEntry {
        artist: "Massive Attack".into(),
        title: "nd-unsure".into(),
        path: "/music/unsure.mp3".into(),
        format: "MP3".into(),
        source: "YouTube".into(),
        downloaded_at: "2026-09-01T12:00:00Z".into(),
        log: Some(vec![AcquisitionEvent {
            at: Utc::now(),
            kind: acquisition_event_kinds::CHECK.into(),
            text: "Checked the recording".into(),
            detail: Some("AcoustID: no match above 85% (best 61%)".into()),
            candidates: None,
            heard: None,
        }]),
        ..Default::default()
    });
    state.identity_sweep_store.update(|sweep| {
        sweep.songs.insert(
            "nd-swept".into(),
            CheckedSong {
                stamp: "x".into(),
                path: "/music/swept.mp3".into(),
                artist: "Massive Attack".into(),
                title: "nd-swept".into(),
                album: String::new(),
                recording_id: Some("rec-1".into()),
                kind: None,
                kind_certain: false,
                sure: true,
                retry: false,
                findings: Vec::new(),
                changes: Default::default(),
                checked_utc: Some(Utc::now()),
                ..CheckedSong::default()
            },
        );
    });
    let token = state.browse_sessions.create("admin");

    let reply = send(
        &app(&state),
        request(Method::GET, "/api/admin/lossy?refresh=true", Some(&token), None),
    )
    .await;

    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let doc = reply.json();
    assert_eq!(doc["limits"], json!({ "perPress": 2000, "openJobs": 5000 }));
    let by_id = |id: &str| {
        doc["songs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|song| song["id"] == json!(id))
            .cloned()
            .unwrap_or_else(|| panic!("{id} listed"))
    };
    let unsure = by_id("nd-unsure");
    assert_eq!(
        unsure["match"],
        json!({ "state": "unsure", "score": 61, "by": "download" })
    );
    assert_eq!(unsure["fromYouTube"], json!(true));
    assert_eq!(unsure["added"], json!("2026-09-01T12:00:00Z"));
    assert_eq!(unsure["genres"], json!(["Trip Hop"]));
    assert_eq!(unsure["year"], json!(1998));
    assert_eq!(unsure["bitRate"], json!(128));
    assert_eq!(
        by_id("nd-swept")["match"],
        json!({ "state": "sure", "score": null, "by": "tagCheck" })
    );
    assert_eq!(
        by_id("nd-plain")["match"],
        json!({ "state": "unchecked", "score": null, "by": null })
    );
    assert_eq!(by_id("nd-plain")["fromYouTube"], json!(false));
}

/// A list Navidrome would not give whole is a 502 with the words, never a short list.
/// Fails without: `upgrades.rs`, `quality_upgrade_worker.rs`.
#[tokio::test]
async fn the_list_says_why_when_navidrome_could_not_be_read() {
    use futures::FutureExt;

    use crate::services::library::navidrome_song_walk::{FailureKind, SongSort, WalkFailure};
    use crate::services::library::quality_upgrade_worker::SongsWalked;

    let mut settings = AppSettings::default();
    settings.subsonic.admin_username = Some("admin".into());
    settings.subsonic.admin_password = Some("synthetic-admin-password".into());
    let state = AppState::for_tests(settings);
    state.quality_upgrade_worker.configure(|seams| {
        seams.list_songs = Arc::new(|| {
            async {
                SongsWalked {
                    songs: Vec::new(),
                    complete: false,
                    failure: Some((
                        WalkFailure {
                            kind: FailureKind::Refused {
                                start: 50_999,
                                status: 500,
                                line: "ambiguous column name: id".to_string(),
                            },
                            sort: SongSort::RecentlyAdded,
                        },
                        true,
                    )),
                }
            }
            .boxed()
        });
    });
    let token = state.browse_sessions.create("admin");

    let reply = send(
        &app(&state),
        request(Method::GET, "/api/admin/lossy?refresh=true", Some(&token), None),
    )
    .await;

    assert_eq!(reply.status, StatusCode::BAD_GATEWAY, "{}", reply.body);
    assert!(
        reply.body.contains("cannot list more than 50,000 songs"),
        "{}",
        reply.body
    );
}

// ---- The upgrades gate and the weekly upgrade's status (1.8.1, 1.8.2) -------------------------

/// Soulseek set up and switched on.
fn soulseek_ready() -> SoulseekSettings {
    SoulseekSettings {
        base_url: Some("http://127.0.0.1:1".into()),
        username: Some("slskd-user".into()),
        password: Some("slskd-pass".into()),
        ..Default::default()
    }
}

/// A Navidrome admin account Octo can act with.
fn admin_account() -> SubsonicSettings {
    SubsonicSettings {
        admin_username: Some("navidrome-admin".into()),
        admin_password: Some("pw".into()),
        ..Default::default()
    }
}

/// `GET /api/admin/upgrades` for the signed-in admin, over these settings.
async fn upgrades_doc(settings: AppSettings) -> (octo_gate_ticket::Guarded<AppState>, Value) {
    let state = AppState::for_tests(settings);
    let token = state.browse_sessions.create("admin");
    let doc = send(
        &app(&state),
        request(Method::GET, "/api/admin/upgrades", Some(&token), None),
    )
    .await
    .json();
    (state, doc)
}

/// The weekly upgrade's settings with nothing missing: Library actions on and rehearsing, the
/// admin listed, Better quality on, 3 a week, Soulseek ready and a Navidrome admin account.
fn weekly() -> AppSettings {
    AppSettings {
        library_actions: LibraryActionSettings {
            enabled: true,
            dry_run: true,
            allowed_users: vec!["admin".into()],
            upgrade_per_week: 3,
            actions: vec![LibraryActionDefinition {
                action: LibraryAction::BetterQuality,
                enabled: true,
                ..Default::default()
            }],
            ..Default::default()
        },
        soulseek: soulseek_ready(),
        subsonic: admin_account(),
        ..Default::default()
    }
}

/// `GET /api/admin/quality-upgrade` for the signed-in admin, over these settings.
async fn quality_upgrade_doc(settings: AppSettings) -> Value {
    let state = AppState::for_tests(settings);
    let token = state.browse_sessions.create("admin");
    send(
        &app(&state),
        request(Method::GET, "/api/admin/quality-upgrade", Some(&token), None),
    )
    .await
    .json()
}

/// Whether `actual` is the answer `expected` describes: the same keys and the same values,
/// where the string "<any>" stands for any value that is there. Says where the first
/// difference is.
fn matches_fixture(expected: &Value, actual: &Value, at: &str) -> Result<(), String> {
    match (expected, actual) {
        (Value::String(any), _) if any == "<any>" => Ok(()),
        (Value::Object(want), Value::Object(got)) => {
            let mut want_keys: Vec<&String> = want.keys().collect();
            let mut got_keys: Vec<&String> = got.keys().collect();
            want_keys.sort();
            got_keys.sort();
            if want_keys != got_keys {
                return Err(format!("{at}: keys {want_keys:?}, answered {got_keys:?}"));
            }
            for (key, value) in want {
                matches_fixture(value, &got[key], &format!("{at}.{key}"))?;
            }
            Ok(())
        }
        (Value::Array(want), Value::Array(got)) => {
            if want.len() != got.len() {
                return Err(format!("{at}: {} items, answered {}", want.len(), got.len()));
            }
            for (i, (want, got)) in want.iter().zip(got).enumerate() {
                matches_fixture(want, got, &format!("{at}[{i}]"))?;
            }
            Ok(())
        }
        _ if expected == actual => Ok(()),
        _ => Err(format!("{at}: expected {expected}, answered {actual}")),
    }
}

/// T-R2j: on default Library actions settings, with a source ready and a Navidrome admin, the
/// page's gate is open and the top `why` is still the download pace.
#[tokio::test]
async fn with_a_ready_source_the_upgrades_gate_is_open_on_default_settings() {
    let (state, doc) = upgrades_doc(AppSettings {
        soulseek: soulseek_ready(),
        subsonic: admin_account(),
        ..Default::default()
    })
    .await;
    let gate = &doc["gate"];
    assert_eq!(gate["open"], true, "{doc}");
    assert!(gate["why"].is_null(), "{doc}");
    assert_eq!(gate["fixTabs"], json!([]));
    assert_eq!(gate["enabled"], true);
    assert_eq!(gate["allowed"], true);
    assert_eq!(gate["dryRun"], false);
    assert_eq!(gate["betterQuality"], true);
    assert_eq!(doc["why"], json!(state.download_concurrency.why()));
}

/// T-R2m: with no source, and with no Navidrome admin, the gate is shut with the 1.8.1 words and
/// buttons, the sources named as "Where to look" asks for them.
#[tokio::test]
async fn the_upgrades_gate_names_what_is_missing_and_where_to_fix_it() {
    let (_, none) = upgrades_doc(AppSettings::default()).await;
    assert_eq!(none["gate"]["open"], false, "{none}");
    assert_eq!(
        none["gate"]["why"],
        "Finding higher quality needs Soulseek, Mornye or Lidarr. Set one up first."
    );
    assert_eq!(
        none["gate"]["fixTabs"],
        json!([
            { "tab": "soulseek", "label": "Set up Soulseek" },
            { "tab": "spotiflac", "label": "Set up Mornye" },
            { "tab": "lidarr", "label": "Set up Lidarr" },
        ])
    );

    let (_, lidarr_only) = upgrades_doc(AppSettings {
        library_actions: LibraryActionSettings {
            upgrade_source: UpgradeSourceChoice::Lidarr,
            ..Default::default()
        },
        ..Default::default()
    })
    .await;
    assert_eq!(
        lidarr_only["gate"]["why"],
        "Finding higher quality needs Lidarr. Set one up first."
    );
    assert_eq!(
        lidarr_only["gate"]["fixTabs"],
        json!([{ "tab": "lidarr", "label": "Set up Lidarr" }])
    );

    let (_, no_admin) = upgrades_doc(AppSettings {
        soulseek: soulseek_ready(),
        ..Default::default()
    })
    .await;
    assert_eq!(no_admin["gate"]["open"], false, "{no_admin}");
    assert_eq!(
        no_admin["gate"]["why"],
        "Octo needs a Navidrome admin account to replace songs. Add one on Music server."
    );
    assert_eq!(
        no_admin["gate"]["fixTabs"],
        json!([{ "tab": "subsonic/navidrome-admin", "label": "Add a Navidrome admin" }])
    );
}

/// T-R2n: with nothing missing and rehearsal on, the weekly upgrade is not off and says it only
/// rehearses.
#[tokio::test]
async fn the_weekly_upgrade_says_it_rehearses_while_rehearsal_is_on() {
    let doc = quality_upgrade_doc(weekly()).await;
    assert!(doc["off"].is_null(), "{doc}");
    assert!(doc["offTab"].is_null(), "{doc}");
    assert_eq!(doc["rehearsing"], true, "{doc}");
    assert_eq!(doc["perWeek"], 3);
}

/// T-R2o: each branch of `why_off`, in its order, gives its words and its tab; `reason` stays
/// the library walk's and is empty here.
#[tokio::test]
async fn the_weekly_upgrade_names_the_first_missing_piece_and_its_tab() {
    type Change = fn(&mut AppSettings);
    let cases: [(&str, Change, &str, Option<&str>); 6] = [
        (
            "per week 0",
            |s| s.library_actions.upgrade_per_week = 0,
            "Off.",
            None,
        ),
        (
            "no source",
            |s| s.soulseek = SoulseekSettings::default(),
            "Better quality has no download source set up. Set up Soulseek, Mornye or Lidarr first.",
            Some("soulseek"),
        ),
        (
            "library actions off",
            |s| s.library_actions.enabled = false,
            "Library actions are off. The weekly upgrade runs only while they are on.",
            Some("libraryactions/library-actions-enable"),
        ),
        (
            "better quality off",
            |s| s.library_actions.actions[0].enabled = false,
            "The Better quality action is off under Library actions.",
            Some("libraryactions/library-actions-list"),
        ),
        (
            "nobody allowed",
            |s| s.library_actions.allowed_users.clear(),
            "Nobody is on the Library actions allowed list, so the weekly upgrade has no one to act for.",
            Some("libraryactions/library-actions-users"),
        ),
        (
            "no navidrome admin",
            |s| s.subsonic = SubsonicSettings::default(),
            "Octo needs a Navidrome admin account to read the library. Add one on Music server.",
            Some("subsonic/navidrome-admin"),
        ),
    ];
    for (name, change, off, tab) in cases {
        let mut settings = weekly();
        change(&mut settings);
        let doc = quality_upgrade_doc(settings).await;
        let words = doc["off"].as_str().unwrap_or_else(|| panic!("{name}: {doc}"));
        if name == "no source" {
            // The sources are named by part B's shared source rule; the start and the tab are fixed.
            assert!(
                words.starts_with(off) && words.ends_with(" first."),
                "{name}: {words}"
            );
        } else {
            assert_eq!(words, off, "{name}");
        }
        assert_eq!(doc["offTab"], json!(tab), "{name}");
        assert!(doc["reason"].is_null(), "{name}: {doc}");
        assert_eq!(doc["rehearsing"], false, "{name}");
    }
}

/// T-R2s: the real answers match the contract fixtures the page's tests read.
#[tokio::test]
async fn the_upgrades_and_weekly_upgrade_answers_match_their_contract_fixtures() {
    let upgrades: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../wwwroot/admin/tests/fixtures/contract/upgrades.json"
    )))
    .expect("upgrades.json is JSON");
    let (_, no_source) = upgrades_doc(AppSettings::default()).await;
    matches_fixture(&upgrades["noSource"], &no_source, "noSource").unwrap_or_else(|e| panic!("{e}"));
    let (_, open) = upgrades_doc(AppSettings {
        soulseek: soulseek_ready(),
        subsonic: admin_account(),
        ..Default::default()
    })
    .await;
    matches_fixture(&upgrades["open"], &open, "open").unwrap_or_else(|e| panic!("{e}"));

    let weekly_fixture: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../wwwroot/admin/tests/fixtures/contract/quality-upgrade.json"
    )))
    .expect("quality-upgrade.json is JSON");
    let weekly_doc = quality_upgrade_doc(weekly()).await;
    matches_fixture(&weekly_fixture, &weekly_doc, "quality-upgrade").unwrap_or_else(|e| panic!("{e}"));
}

/// T-R2v: the Library checks and Duplicates buttons start unattended runs, so with Library
/// actions off they refuse a signed-in dashboard admin, with every other setting they need in
/// place. The words are R-9's, so only the status is asserted.
#[tokio::test]
async fn with_library_actions_off_the_library_checks_still_refuse_a_dashboard_admin() {
    let state = AppState::for_tests(AppSettings {
        library_actions: LibraryActionSettings {
            enabled: false,
            allowed_users: vec!["admin".into()],
            review_enabled: true,
            review_sweep_per_hour: 30,
            duplicates_enabled: true,
            ..Default::default()
        },
        subsonic: admin_account(),
        ..Default::default()
    });
    let app = app(&state);
    let token = state.browse_sessions.create("admin");
    for uri in [
        "/api/admin/duplicates/scan",
        "/api/admin/review-sweep/start",
        "/api/admin/review-sweep/recheck-octo",
        "/api/admin/youtube-check/start",
    ] {
        let reply = send(&app, request(Method::POST, uri, Some(&token), None)).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{uri}: {}", reply.body);
    }
}

/// The YouTube check's status is counts only, and idle until a person starts it.
#[tokio::test]
async fn the_youtube_check_is_idle_until_started_and_shows_counts_only() {
    let state = AppState::for_tests(AppSettings::default());
    let app = app(&state);

    let token = state.browse_sessions.create("admin");
    let reply = send(
        &app,
        request(Method::GET, "/api/admin/youtube-check", Some(&token), None),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let body = reply.json();
    assert_eq!(body["state"], "Idle");
    assert_eq!(body["running"], false);
    assert_eq!(body["total"], 0);
    assert_eq!(body["asked"], 0);
    assert_eq!(body["perHour"], 30);
    // Nothing that names a file or a song.
    for key in body.as_object().expect("an object").keys() {
        assert!(
            !key.to_lowercase().contains("path") && !key.to_lowercase().contains("title"),
            "{key}"
        );
    }
}

#[tokio::test]
async fn admin_endpoints_use_active_music_folder_while_library_status_shows_saved_fallback() {
    let config_dir = tempfile::tempdir().expect("config temp dir");
    let active_dir = tempfile::tempdir().expect("active temp dir");
    let pending_dir = tempfile::tempdir().expect("pending temp dir");
    let active = active_dir.path().to_string_lossy().into_owned();
    let pending = pending_dir.path().to_string_lossy().into_owned();
    let pending_file = pending_dir.path().join("song.mp3");
    std::fs::write(&pending_file, crate::services::test_support::mp3()).expect("pending file written");

    let state = AppState::for_tests_with(
        AppSettings {
            subsonic: octo_core::settings::SubsonicSettings {
                auto_detect_download_path: false,
                ..Default::default()
            },
            ..Default::default()
        },
        crate::app::TestServices {
            config_dir: Some(config_dir.path().to_path_buf()),
            raw_settings: vec![("Library:DownloadPath".into(), active.clone())],
            ..Default::default()
        },
    );
    state.settings.set_raw("Library:DownloadPath", Some(&pending));

    let app = app(&state);
    let token = state.browse_sessions.create("admin");

    let status = send(
        &app,
        request(Method::GET, "/api/admin/library-status", Some(&token), None),
    )
    .await;
    assert_eq!(status.status, StatusCode::OK, "{}", status.body);
    let status_json = status.json();
    assert_eq!(status_json["effectiveDownloadPath"], active);
    assert_eq!(status_json["configuredFallback"], pending);

    let genre = send(
        &app,
        request(Method::GET, "/api/admin/genre/backfill", Some(&token), None),
    )
    .await;
    assert_eq!(genre.status, StatusCode::OK, "{}", genre.body);
    assert_eq!(genre.json()["musicPath"], active);

    let covers = send(
        &app,
        request(Method::GET, "/api/admin/covers/upgrade", Some(&token), None),
    )
    .await;
    assert_eq!(covers.status, StatusCode::OK, "{}", covers.body);
    assert_eq!(covers.json()["musicPath"], active);

    let preview = send(
        &app,
        request(
            Method::POST,
            "/api/admin/tags/preview",
            Some(&token),
            Some(json!({ "path": pending_file.to_string_lossy() })),
        ),
    )
    .await;
    assert_eq!(preview.status, StatusCode::BAD_REQUEST, "{}", preview.body);
    assert!(
        preview.body.contains("inside the music folder"),
        "{}",
        preview.body
    );
}

/// The Better lyrics tools run while either lyrics switch is on, and say both names while neither
/// is.
#[tokio::test]
async fn the_lyrics_tools_run_while_either_switch_is_on() {
    for (fetch, beside, runs) in [
        (false, Some(true), true),
        (true, Some(false), true),
        (false, Some(false), false),
    ] {
        let mut settings = AppSettings::default();
        settings.metadata.fetch_lyrics = fetch;
        settings.metadata.lyrics_beside_downloads = beside;
        let state = AppState::for_tests(settings);
        let app = app(&state);
        let token = state.browse_sessions.create("admin");

        let walk = send(
            &app,
            request(
                Method::POST,
                "/api/admin/lyrics/library",
                Some(&token),
                Some(json!({ "mode": "Preview", "picked": [] })),
            ),
        )
        .await;
        let candidates = send(
            &app,
            request(Method::GET, "/api/admin/lyrics/candidates", Some(&token), None),
        )
        .await;

        let case = format!("fetch={fetch} beside={beside:?}");
        assert_eq!(walk.status, StatusCode::BAD_REQUEST, "{case}");
        if runs {
            assert_eq!(walk.body, r#"{"error":"Pick at least one song."}"#, "{case}");
            assert_eq!(
                candidates.status,
                StatusCode::NOT_FOUND,
                "{case}: {}",
                candidates.body
            );
        } else {
            assert_eq!(
                walk.body,
                r#"{"error":"Turn on Lyrics for downloads or Lyrics as songs play first, or a run would find nothing."}"#,
                "{case}"
            );
            assert_eq!(
                candidates.body, r#"{"error":"Turn on Lyrics for downloads or Lyrics as songs play first."}"#,
                "{case}"
            );
        }
    }
}
