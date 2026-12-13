//! settings.json through the dashboard, over a real settings file and environment: the
//! settings-file page (read, save against a version, let the environment decide again), the
//! config-sources table, and card saves that leave a value to where it comes from.

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use axum::http::{Method, StatusCode};
use octo_core::json::dom::Node;
use octo_core::settings::writer::version_of;
use octo_core::settings::{AppSettings, SettingsFileWriter, SettingsStore};
use serde_json::{Value, json};

use super::plumbing::SECRET_PLACEHOLDER;
use super::settings_file::{mask_unreadable, same_value};
use super::test_app::{Reply, app, get, send};
use crate::app::AppState;
use crate::http::pipeline::App;
use crate::services::admin::deploy_facts::DeployFacts;
use crate::services::updates::native_install::InstallKind;

/// The version of the two bytes `{}`.
const EMPTY_OBJECT_VERSION: &str = "44136fa355b3678a";
const CHANGED: &str =
    "settings.json changed since you opened it. Reload to see the new text, or save yours over it.";
const UNPIN_CHANGED: &str =
    "settings.json changed meanwhile. The list is up to date now; press Let .env decide again.";
const NO_VERSION: &str = "Reload this page, then save again.";

/// The dashboard over a settings file of its own and the environment given, read as Octo reads
/// /app/config/settings.json, with no file watcher.
struct FileApp {
    directory: tempfile::TempDir,
    path: PathBuf,
    state: octo_gate_ticket::Guarded<AppState>,
    app: App,
}

impl FileApp {
    /// A settings file holding `file` (no file for None), on an install with no deploy facts.
    fn new(file: Option<&str>, env: &[(&str, &str)]) -> FileApp {
        Self::with_facts(file, env, None)
    }

    /// [`FileApp::new`] on a Docker install.
    fn docker(file: Option<&str>, env: &[(&str, &str)]) -> FileApp {
        let facts = DeployFacts::from_lookup(|_: &str| None, InstallKind::Docker, 8080, 0);
        Self::with_facts(file, env, Some(facts))
    }

    fn with_facts(file: Option<&str>, env: &[(&str, &str)], facts: Option<DeployFacts>) -> FileApp {
        let directory = tempfile::TempDir::new().expect("a temp folder");
        let path = directory.path().join("settings.json");
        if let Some(text) = file {
            std::fs::write(&path, text).expect("the settings file");
        }
        let store = Arc::new(SettingsStore::from_env(
            environment(directory.path(), env),
            Some(path.clone()),
        ));
        let mut state = AppState::for_tests(AppSettings::default());
        {
            let inner = state
                .services_mut()
                .expect("nothing else holds the test state yet");
            inner.settings = Arc::clone(&store);
            inner.settings_writer = Arc::new(SettingsFileWriter::new(&path));
            inner.deploy = Arc::new(facts.map_or_else(OnceLock::new, OnceLock::from));
        }
        let app = app(state.clone());
        FileApp {
            directory,
            path,
            state,
            app,
        }
    }

    /// The settings file's text now.
    fn saved(&self) -> String {
        std::fs::read_to_string(&self.path).expect("the settings file")
    }

    fn saved_node(&self) -> Node {
        Node::parse(&self.saved()).expect("the file parses")
    }

    /// The settings an Octo restarted over this file reads, with `env` added to the environment.
    fn restarted(&self, env: &[(&str, &str)]) -> Arc<AppSettings> {
        SettingsStore::from_env(environment(self.directory.path(), env), Some(self.path.clone())).current()
    }
}

/// The environment every test starts from (nothing listens at these addresses), then `extra`.
fn environment(folder: &Path, extra: &[(&str, &str)]) -> Vec<(String, String)> {
    let folder = folder.to_string_lossy().into_owned();
    [
        ("Subsonic__Url", "http://127.0.0.1:1"),
        ("Subsonic__AutoDetectDownloadPath", "false"),
        ("Soulseek__BaseUrl", "http://127.0.0.1:1"),
        ("YouTube__ShimUrl", "http://127.0.0.1:1"),
        ("Library__DownloadPath", folder.as_str()),
        ("Admin__SignIn", "off"),
    ]
    .iter()
    .chain(extra)
    .map(|(key, value)| (key.to_string(), value.to_string()))
    .collect()
}

async fn put_file(app: &App, if_match: Option<&str>, text: &str) -> Reply {
    let mut headers = vec![("X-Octo-Admin", "1")];
    if let Some(version) = if_match {
        headers.push(("If-Match", version));
    }
    send(app, Method::PUT, "/api/admin/settings-file", &headers, Some(text)).await
}

async fn unpin(app: &App, if_match: Option<&str>, keys: &[&str]) -> Reply {
    let mut headers = vec![("X-Octo-Admin", "1")];
    if let Some(version) = if_match {
        headers.push(("If-Match", version));
    }
    let body = json!({ "keys": keys }).to_string();
    send(
        app,
        Method::POST,
        "/api/admin/settings-file/unpin",
        &headers,
        Some(&body),
    )
    .await
}

async fn file_page(app: &App) -> Value {
    let reply = get(app, "/api/admin/settings-file").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    reply.json()
}

async fn sources(app: &App) -> Value {
    let reply = get(app, "/api/admin/config-sources").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    reply.json()
}

fn row<'a>(body: &'a Value, key: &str) -> &'a Value {
    body["keys"]
        .as_array()
        .expect("rows")
        .iter()
        .find(|row| row["Key"] == key)
        .unwrap_or_else(|| panic!("no row for {key}"))
}

/// A card save through the settings POST.
async fn save(app: &App, body: &str) {
    let reply = send(
        app,
        Method::POST,
        "/api/admin/settings",
        &[("X-Octo-Admin", "1")],
        Some(body),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{body}: {}", reply.text());
}

/// The page shows the file alone, never a value the environment sets, and saving that text back
/// writes no value, so a later change to the environment still applies.
#[tokio::test]
async fn settings_file_shows_only_the_file_and_saving_it_back_pins_nothing() {
    let app = FileApp::new(None, &[("Lidarr__BaseUrl", "http://a")]);
    let page = file_page(&app.app).await;
    assert_eq!(page["source"], "missingFile");
    assert_eq!(page["text"], "{}\n");
    assert_eq!(page["version"], "missing");
    assert_eq!(page["error"], Value::Null);
    assert_eq!(page["path"], app.path.display().to_string());

    let text = page["text"].as_str().expect("text");
    let reply = put_file(&app.app, Some("missing"), text).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    assert_eq!(
        reply.json(),
        json!({ "ok": true, "version": EMPTY_OBJECT_VERSION, "bytes": 2 })
    );
    assert_eq!(app.saved(), "{}");
    let page = file_page(&app.app).await;
    assert_eq!(page["source"], "file");
    assert_eq!(page["version"], EMPTY_OBJECT_VERSION);
    assert_eq!(
        app.restarted(&[("Lidarr__BaseUrl", "http://b")])
            .lidarr
            .base_url
            .as_deref(),
        Some("http://b")
    );
}

#[tokio::test]
async fn config_sources_say_where_each_value_comes_from() {
    let text = r#"{"Lidarr": {"RootFolderPath": "/music"}}"#;
    let app = FileApp::new(Some(text), &[("Lidarr__BaseUrl", "http://a")]);
    let body = sources(&app.app).await;
    let base_url = row(&body, "Lidarr:BaseUrl");
    assert_eq!(base_url["Value"], "http://a");
    assert_eq!(base_url["Source"], "environment");
    assert_eq!(base_url["EnvSet"], true);
    assert_eq!(base_url["Pinned"], false);
    let folder = row(&body, "Lidarr:RootFolderPath");
    assert_eq!(folder["Value"], "/music");
    assert_eq!(folder["Source"], "file");
    assert_eq!(folder["EnvSet"], false);
    let profile = row(&body, "Lidarr:QualityProfileId");
    assert_eq!(profile["Value"], "0");
    assert_eq!(profile["Source"], "default");
    assert_eq!(body["fileSource"], "file");
    assert_eq!(body["pinned"], json!([]));
    assert_eq!(body["version"], version_of(Some(text.as_bytes())));
    assert_eq!(body["configFile"], app.path.display().to_string());
}

#[tokio::test]
async fn unpin_removes_a_key_equal_to_the_environment_and_the_environment_decides_again() {
    let app = FileApp::new(
        Some(r#"{"Lidarr": {"BaseUrl": "http://a"}}"#),
        &[("Lidarr__BaseUrl", "http://a")],
    );
    let body = sources(&app.app).await;
    let pinned = row(&body, "Lidarr:BaseUrl");
    assert_eq!(pinned["Source"], "file");
    assert_eq!(pinned["SameAsEnv"], true);
    assert_eq!(pinned["Pinned"], true);
    assert_eq!(body["pinned"], json!(["Lidarr:BaseUrl"]));
    let version = body["version"].as_str().expect("a version").to_string();

    let reply = unpin(&app.app, Some(&version), &["Lidarr:BaseUrl"]).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    assert_eq!(
        reply.json(),
        json!({ "removed": ["Lidarr:BaseUrl"], "kept": [], "version": EMPTY_OBJECT_VERSION })
    );
    assert_eq!(app.saved(), "{}");
    assert_eq!(
        app.state.settings.current().lidarr.base_url.as_deref(),
        Some("http://a")
    );
    let body = sources(&app.app).await;
    assert_eq!(row(&body, "Lidarr:BaseUrl")["Source"], "environment");
    assert_eq!(row(&body, "Lidarr:BaseUrl")["Pinned"], false);
    assert_eq!(body["pinned"], json!([]));
    assert_eq!(
        app.restarted(&[("Lidarr__BaseUrl", "http://b")])
            .lidarr
            .base_url
            .as_deref(),
        Some("http://b")
    );
}

#[tokio::test]
async fn unpin_keeps_what_does_not_match_and_says_why() {
    let text = r#"{"Lidarr": {"BaseUrl": "http://mine", "RootFolderPath": "/music"}}"#;
    let app = FileApp::new(
        Some(text),
        &[
            ("Lidarr__BaseUrl", "http://env"),
            ("Lidarr__QualityProfileId", "3"),
        ],
    );
    let reply = unpin(
        &app.app,
        Some("*"),
        &[
            "Lidarr:BaseUrl",
            "Lidarr:QualityProfileId",
            "Lidarr:RootFolderPath",
            "lidarr:baseurl",
        ],
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    assert_eq!(
        reply.json(),
        json!({
            "removed": [],
            "kept": [
                { "key": "Lidarr:BaseUrl", "why": "Its value no longer matches the environment." },
                { "key": "Lidarr:QualityProfileId", "why": "It isn't in settings.json." },
                { "key": "Lidarr:RootFolderPath", "why": "The environment doesn't set it." }
            ],
            "version": version_of(Some(text.as_bytes()))
        })
    );
    assert_eq!(app.saved(), text);
}

#[tokio::test]
async fn a_stale_save_is_refused_and_star_saves_over_it() {
    let app = FileApp::new(Some("{}"), &[]);
    let opened = file_page(&app.app).await["version"]
        .as_str()
        .expect("a version")
        .to_string();
    let theirs = r#"{"Lidarr": {"BaseUrl": "http://theirs"}}"#;
    std::fs::write(&app.path, theirs).expect("another writer");
    let mine = r#"{"Lidarr": {"BaseUrl": "http://mine"}}"#;

    let reply = put_file(&app.app, Some(&opened), mine).await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert_eq!(
        reply.json(),
        json!({ "error": CHANGED, "version": version_of(Some(theirs.as_bytes())) })
    );
    assert_eq!(app.saved(), theirs);

    let reply = put_file(&app.app, None, mine).await;
    assert_eq!(reply.status, StatusCode::PRECONDITION_REQUIRED);
    assert_eq!(reply.json(), json!({ "error": NO_VERSION }));
    assert_eq!(app.saved(), theirs);

    // The version may come quoted, and weak.
    let current = version_of(Some(theirs.as_bytes()));
    let reply = put_file(&app.app, Some(&format!("\"{current}\"")), mine).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    let saved_version = reply.json()["version"].as_str().expect("a version").to_string();
    assert_eq!(saved_version, version_of(Some(app.saved().as_bytes())));
    assert_eq!(
        app.state.settings.current().lidarr.base_url.as_deref(),
        Some("http://mine")
    );
    let reply = put_file(&app.app, Some(&format!("W/\"{saved_version}\"")), "{}").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    assert_eq!(app.saved(), "{}");

    std::fs::write(&app.path, theirs).expect("another writer");
    let reply = put_file(&app.app, Some("*"), mine).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    assert_eq!(
        app.saved_node()
            .get("Lidarr")
            .and_then(|lidarr| lidarr.get("BaseUrl"))
            .and_then(Node::as_str),
        Some("http://mine")
    );
}

#[tokio::test]
async fn a_commented_file_reads_as_a_file_and_a_broken_one_reads_masked() {
    let app = FileApp::new(
        Some("// my note\n{\"Lidarr\": {\"BaseUrl\": \"http://a\",},}"),
        &[],
    );
    let page = file_page(&app.app).await;
    assert_eq!(page["source"], "file");
    assert_eq!(
        page["text"],
        "{\n  \"Lidarr\": {\n    \"BaseUrl\": \"http://a\"\n  }\n}\n"
    );
    assert_eq!(page["error"], Value::Null);

    let broken = r#"{"Lidarr": {"ApiKey": "lidarr-k1"}, "ListenBrainz": {"UserTokens": {"alice": "tok-alice"}} "Oops": 1}"#;
    std::fs::write(&app.path, broken).expect("a broken file");
    let reply = get(&app.app, "/api/admin/settings-file").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(!reply.text().contains("lidarr-k1"), "{}", reply.text());
    assert!(!reply.text().contains("tok-alice"), "{}", reply.text());
    let page = reply.json();
    assert_eq!(page["source"], "unreadable");
    assert_eq!(page["error"], json!({ "line": 1, "column": 92 }));
    let placeholder = format!("\"{SECRET_PLACEHOLDER}\"");
    assert_eq!(
        page["text"],
        broken
            .replace("\"lidarr-k1\"", &placeholder)
            .replace("\"tok-alice\"", &placeholder)
    );
    assert_eq!(page["version"], version_of(Some(broken.as_bytes())));
}

#[test]
fn mask_unreadable_masks_fields_maps_bare_words_open_strings_and_comments() {
    let placeholder = format!("\"{SECRET_PLACEHOLDER}\"");
    for (text, expected) in [
        (
            r#"{"lidarr": {"apikey": "k1", "baseurl": "http://a""#,
            r#"{"lidarr": {"apikey": @@, "baseurl": "http://a""#,
        ),
        (
            r#"{"LastFm": {"UserSessions": {"alice": {"SessionKey": "sk-1", "LastFmUser": "lfm"}}"#,
            r#"{"LastFm": {"UserSessions": {"alice": {"SessionKey": @@, "LastFmUser": @@}}"#,
        ),
        (
            r#"{"Soulseek": {"Password": hunter2, "BaseUrl": "http://a"}"#,
            r#"{"Soulseek": {"Password": @@, "BaseUrl": "http://a"}"#,
        ),
        (
            r#"{"Notifications": {"DiscordWebhookUrl": https://discord.example/api/webhooks/1/tok}"#,
            r#"{"Notifications": {"DiscordWebhookUrl": @@}"#,
        ),
        (
            r#"{"Lidarr": {"ApiKey": "lidarr-k"#,
            r#"{"Lidarr": {"ApiKey": @@"#,
        ),
        (
            r#"{"Lidarr": {"ApiKey": "", "WebhookSecret": null, "BaseUrl": 1"#,
            r#"{"Lidarr": {"ApiKey": "", "WebhookSecret": null, "BaseUrl": 1"#,
        ),
        (
            "{\"Lidarr\": {\n// \"ApiKey\": \"old-key\",\n\"BaseUrl\": \"http://a\"",
            "{\"Lidarr\": {\n// \"ApiKey\": @@,\n\"BaseUrl\": \"http://a\"",
        ),
        (
            r#"{"Soulseek": {/* "Password": "pw" */ "BaseUrl": "http://a""#,
            r#"{"Soulseek": {/* "Password": @@ */ "BaseUrl": "http://a""#,
        ),
    ] {
        assert_eq!(
            mask_unreadable(text),
            expected.replace("@@", &placeholder),
            "{text}"
        );
    }
}

#[tokio::test]
async fn the_old_whole_file_save_asks_for_a_reload() {
    let text = r#"{"Lidarr": {"BaseUrl": "http://a"}}"#;
    let app = FileApp::new(Some(text), &[]);
    let reply = send(
        &app.app,
        Method::PUT,
        "/api/admin/raw-config",
        &[("X-Octo-Admin", "1")],
        Some(r#"{"Lidarr": {"BaseUrl": "http://b"}}"#),
    )
    .await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert_eq!(
        reply.json(),
        json!({ "error": "Octo was updated since this page opened. Reload the page, then save again." })
    );
    assert_eq!(app.saved(), text);
}

#[tokio::test]
async fn card_saves_leave_values_to_the_environment_and_the_defaults() {
    let lidarr_url = |file: &Node| {
        file.get("Lidarr")
            .and_then(|lidarr| lidarr.get("BaseUrl"))
            .and_then(Node::as_str)
            .map(str::to_string)
    };

    // A value equal to the one in force, absent from the file, is not written; the address is
    // compared as it is saved (no trailing slash).
    let app = FileApp::new(Some("{}"), &[("Lidarr__BaseUrl", "http://a")]);
    save(
        &app.app,
        r#"{"Subsonic": {"CacheDurationHours": 1, "Url": "http://127.0.0.1:1/"}, "Lidarr": {"BaseUrl": "http://a"}}"#,
    )
    .await;
    let file = app.saved_node();
    assert!(file.get("Subsonic").is_none(), "{}", app.saved());
    assert!(file.get("Lidarr").is_none(), "{}", app.saved());
    assert_eq!(
        app.restarted(&[("Lidarr__BaseUrl", "http://b")])
            .lidarr
            .base_url
            .as_deref(),
        Some("http://b")
    );

    // A file value saved equal to the environment's leaves the file; its neighbor stays.
    let app = FileApp::new(
        Some(r#"{"Lidarr": {"BaseUrl": "http://a", "RootFolderPath": "/music"}}"#),
        &[("Lidarr__BaseUrl", "http://a")],
    );
    save(&app.app, r#"{"Lidarr": {"BaseUrl": "http://a"}}"#).await;
    let file = app.saved_node();
    assert_eq!(lidarr_url(&file), None, "{}", app.saved());
    assert_eq!(
        file.get("Lidarr")
            .and_then(|lidarr| lidarr.get("RootFolderPath"))
            .and_then(Node::as_str),
        Some("/music")
    );
    assert_eq!(
        app.restarted(&[("Lidarr__BaseUrl", "http://b")])
            .lidarr
            .base_url
            .as_deref(),
        Some("http://b")
    );

    // Anything else is written: a new value, and a file value set back to its default.
    let app = FileApp::new(
        Some(r#"{"Subsonic": {"CacheDurationHours": 5}}"#),
        &[("Lidarr__BaseUrl", "http://a")],
    );
    save(
        &app.app,
        r#"{"Subsonic": {"CacheDurationHours": 1}, "Lidarr": {"BaseUrl": "http://c"}}"#,
    )
    .await;
    let file = app.saved_node();
    assert_eq!(
        file.get("Subsonic").and_then(|s| s.get("CacheDurationHours")),
        Some(&Node::Number("1".into()))
    );
    assert_eq!(lidarr_url(&file).as_deref(), Some("http://c"));
    assert_eq!(
        app.restarted(&[("Lidarr__BaseUrl", "http://b")])
            .lidarr
            .base_url
            .as_deref(),
        Some("http://c")
    );
}

#[tokio::test]
async fn settings_file_refusals_read_as_recorded() {
    let app = FileApp::new(None, &[]);
    let empty = json!({ "error": "The text is empty. Write {} for a settings file with no settings." });
    for (body, expected) in [
        ("", empty.clone()),
        (" \n", empty.clone()),
        (
            r#"{"a": }"#,
            json!({ "error": "This isn't valid JSON. Look near line 1, column 7.", "line": 1, "column": 7 }),
        ),
        (
            "{\n  \"a\": 1,\n  \"b\" 2\n}",
            json!({ "error": "This isn't valid JSON. Look near line 3, column 7.", "line": 3, "column": 7 }),
        ),
        (
            "[]",
            json!({ "error": "settings.json must be one JSON object, starting with { and ending with }." }),
        ),
        (
            r#"{"Subsonic": {"AdminPassword": "(saved, not shown)x"}}"#,
            json!({ "error": "Retype the whole admin password; it was added to the hidden placeholder." }),
        ),
    ] {
        let reply = put_file(&app.app, Some("*"), body).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(reply.json(), expected, "{body}");
    }
    assert!(!app.path.exists());
}

#[tokio::test]
async fn config_sources_show_lists_and_values_nobody_set() {
    let app = FileApp::new(
        None,
        &[
            ("LibraryActions__AllowedUsers__0", "alice"),
            ("LibraryActions__AllowedUsers__1", "bob"),
        ],
    );
    let body = sources(&app.app).await;
    let users = row(&body, "LibraryActions:AllowedUsers");
    assert_eq!(users["Value"], r#"["alice","bob"]"#);
    assert_eq!(users["Source"], "environment");
    assert_eq!(users["EnvSet"], true);
    let per_hour = row(&body, "LibraryActions:TagCheckPerHour");
    assert_eq!(per_hour["Value"], "60");
    assert_eq!(per_hour["Source"], "default");
    assert_eq!(per_hour["EnvSet"], false);
    assert_eq!(per_hour["SameAsDefault"], false);
    assert_eq!(per_hour["Pinned"], false);
    assert_eq!(body["fileSource"], "missingFile");
    assert_eq!(body["version"], "missing");
}

#[tokio::test]
async fn config_sources_list_every_key_the_file_holds_and_mask_a_token_map() {
    let app = FileApp::new(
        Some(r#"{"Admin": {"Port": 5031}, "ListenBrainz": {"UserTokens": {"alice": "tok-alice-1"}}}"#),
        &[],
    );
    let reply = get(&app.app, "/api/admin/config-sources").await;
    assert!(!reply.text().contains("tok-alice-1"), "{}", reply.text());
    let body = reply.json();
    let port = row(&body, "Admin:Port");
    assert_eq!(port["Value"], "5031");
    assert_eq!(port["Source"], "file");
    assert_eq!(port["IsSecret"], false);
    let tokens = row(&body, "ListenBrainz:UserTokens");
    assert_eq!(tokens["IsSecret"], true);
    assert_eq!(tokens["Value"], "\u{2022}".repeat(8));
    assert_eq!(tokens["Source"], "file");
    assert_eq!(tokens["SameAsDefault"], false);
    let rows = body["keys"].as_array().expect("rows");
    for key in ["Admin:Port", "ListenBrainz:UserTokens", "Soulseek:BaseUrl"] {
        let count = rows
            .iter()
            .filter(|row| row["Key"].as_str().is_some_and(|k| k.eq_ignore_ascii_case(key)))
            .count();
        assert_eq!(count, 1, "{key}");
    }
}

#[tokio::test]
async fn a_two_level_file_key_equal_to_the_environment_is_listed_and_pinned() {
    let app = FileApp::new(
        Some(r#"{"Spotiflac": {"Url": "http://mornye:8080"}}"#),
        &[("Spotiflac__Url", "http://mornye:8080")],
    );
    let body = sources(&app.app).await;
    let url = row(&body, "Spotiflac:Url");
    assert_eq!(url["Value"], "http://mornye:8080");
    assert_eq!(url["Source"], "file");
    assert_eq!(url["EnvSet"], true);
    assert_eq!(url["SameAsEnv"], true);
    assert_eq!(url["Pinned"], true);
    assert_eq!(body["pinned"], json!(["Spotiflac:Url"]));
}

#[tokio::test]
async fn same_as_default_marks_a_file_value_equal_to_its_default_and_never_a_secret() {
    let app = FileApp::new(
        Some(
            r#"{"Subsonic": {"CacheDurationHours": 1}, "Soulseek": {"AcoustIdApiKey": ""}, "LastFm": {"DiscoveryStations": [{"Id": "late", "Name": "Late night", "Enabled": true, "Tags": ["jazz"]}]}}"#,
        ),
        &[],
    );
    let body = sources(&app.app).await;
    for each in body["keys"].as_array().expect("rows") {
        assert!(each["SameAsDefault"].is_boolean(), "{each}");
        if each["IsSecret"] == true {
            assert_eq!(each["SameAsDefault"], false, "{each}");
        }
    }
    let hours = row(&body, "Subsonic:CacheDurationHours");
    assert_eq!(hours["Source"], "file");
    assert_eq!(hours["SameAsDefault"], true);
    assert_eq!(hours["Pinned"], false);
    let key = row(&body, "Soulseek:AcoustIdApiKey");
    assert_eq!(key["Source"], "file");
    assert_eq!(key["IsSecret"], true);
    assert_eq!(key["SameAsDefault"], false);
    assert_eq!(key["Value"], "");
    let stations = row(&body, "LastFm:DiscoveryStations");
    assert_eq!(stations["Source"], "file");
    assert_eq!(stations["SameAsDefault"], false);
    assert_eq!(
        stations["Value"],
        r#"[{"Id":"late","Name":"Late night","Enabled":true,"Tags":["jazz"]}]"#
    );
}

#[tokio::test]
async fn a_file_value_equal_to_the_default_is_not_same_as_default_while_the_environment_sets_another() {
    let text = r#"{"Soulseek": {"SearchWaitSeconds": 30}}"#;
    let app = FileApp::new(Some(text), &[]);
    let body = sources(&app.app).await;
    let wait = row(&body, "Soulseek:SearchWaitSeconds");
    assert_eq!(wait["SameAsDefault"], true);
    assert_eq!(wait["EnvSet"], false);

    let app = FileApp::new(Some(text), &[("Soulseek__SearchWaitSeconds", "45")]);
    let body = sources(&app.app).await;
    let wait = row(&body, "Soulseek:SearchWaitSeconds");
    assert_eq!(wait["Value"], "30");
    assert_eq!(wait["Source"], "file");
    assert_eq!(wait["EnvSet"], true);
    assert_eq!(wait["SameAsEnv"], false);
    assert_eq!(wait["SameAsDefault"], false);
    assert_eq!(wait["Pinned"], false);
}

#[tokio::test]
async fn default_values_written_in_the_file_read_as_defaults_and_never_as_pinned() {
    let app = FileApp::new(
        Some(
            r#"{"LibraryActions": {"TagCheckPerHour": 60}, "Subsonic": {"StorageMode": "Stream", "CoverBadge": "true"}}"#,
        ),
        &[],
    );
    let body = sources(&app.app).await;
    let per_hour = row(&body, "LibraryActions:TagCheckPerHour");
    assert_eq!(per_hour["SameAsDefault"], true);
    assert_eq!(per_hour["Pinned"], false);
    assert_eq!(row(&body, "Subsonic:StorageMode")["SameAsDefault"], true);
    let badge = row(&body, "Subsonic:CoverBadge");
    assert_eq!(badge["Value"], "true");
    assert_eq!(badge["SameAsDefault"], true);
    assert_eq!(body["pinned"], json!([]));
}

#[tokio::test]
async fn the_settings_file_answer_matches_its_fixture() {
    let app = FileApp::docker(
        Some(r#"{"Lidarr": {"BaseUrl": "http://lidarr:8686", "ApiKey": "lidarr-key"}}"#),
        &[],
    );
    crate::controllers::admin::contract_fixtures::assert_matches_fixture(
        "settings-file.json",
        &file_page(&app.app).await,
    );
}

#[tokio::test]
async fn the_stale_save_answer_matches_its_fixture() {
    let app = FileApp::new(Some("{}"), &[]);
    let reply = put_file(&app.app, Some("0000000000000000"), "{}").await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    crate::controllers::admin::contract_fixtures::assert_matches_fixture(
        "settings-file-409.json",
        &reply.json(),
    );
}

#[tokio::test]
async fn the_unreadable_settings_file_answer_matches_its_fixture() {
    let app = FileApp::docker(
        Some(
            r#"{"Lidarr": {"BaseUrl": "http://lidarr:8686", "ApiKey": "lidarr-key"}, "ListenBrainz": {"UserTokens": {"alice": "tok-alice"}}"#,
        ),
        &[],
    );
    let reply = get(&app.app, "/api/admin/settings-file").await;
    assert!(!reply.text().contains("lidarr-key"), "{}", reply.text());
    assert!(!reply.text().contains("tok-alice"), "{}", reply.text());
    crate::controllers::admin::contract_fixtures::assert_matches_fixture(
        "settings-file-unreadable.json",
        &reply.json(),
    );
}

#[tokio::test]
async fn the_config_sources_answer_matches_its_fixture() {
    let app = FileApp::new(
        Some(
            r#"{"Lidarr": {"BaseUrl": "http://lidarr:8686", "ApiKey": "lidarr-key", "RootFolderPath": "/music"}, "Subsonic": {"CacheDurationHours": 1}}"#,
        ),
        &[("Lidarr__BaseUrl", "http://lidarr:8686")],
    );
    let expected = crate::controllers::admin::contract_fixtures::fixture("config-sources.json");
    let mut body = sources(&app.app).await;
    let rows: Vec<Value> = expected["keys"]
        .as_array()
        .expect("rows")
        .iter()
        .map(|want| row(&body, want["Key"].as_str().expect("a key")).clone())
        .collect();
    body["keys"] = Value::Array(rows);
    crate::controllers::admin::contract_fixtures::assert_matches_fixture("config-sources.json", &body);
}

#[tokio::test]
async fn unpin_refuses_a_stale_version_a_missing_one_a_bad_body_and_a_file_that_does_not_read() {
    let text = r#"{"Lidarr": {"BaseUrl": "http://a"}}"#;
    let app = FileApp::new(Some(text), &[("Lidarr__BaseUrl", "http://a")]);

    let reply = unpin(&app.app, Some("0000000000000000"), &["Lidarr:BaseUrl"]).await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert_eq!(
        reply.json(),
        json!({ "error": UNPIN_CHANGED, "version": version_of(Some(text.as_bytes())) })
    );
    assert_eq!(app.saved(), text);

    let reply = unpin(&app.app, None, &["Lidarr:BaseUrl"]).await;
    assert_eq!(reply.status, StatusCode::PRECONDITION_REQUIRED);
    assert_eq!(reply.json(), json!({ "error": NO_VERSION }));
    assert_eq!(app.saved(), text);

    let reply = send(
        &app.app,
        Method::POST,
        "/api/admin/settings-file/unpin",
        &[("X-Octo-Admin", "1"), ("If-Match", "*")],
        Some("[]"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.json(),
        json!({ "error": r#"invalid JSON: expected {"keys": [...]}"# })
    );

    std::fs::write(&app.path, "{ broken").expect("a broken file");
    let reply = unpin(&app.app, Some("*"), &["Lidarr:BaseUrl"]).await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert!(
        reply.json()["error"].as_str().expect("words").starts_with(
            "settings.json is not valid JSON, so Octo will not write over it. Fix it in the Settings file page, or on disk at "
        ),
        "{}",
        reply.text()
    );
    assert_eq!(app.saved(), "{ broken");
}

#[tokio::test]
async fn a_file_with_a_byte_order_mark_reads_without_it_and_counts_lines_after_it() {
    let app = FileApp::new(Some("\u{feff}{\n  \"a\": x\n}"), &[]);
    let page = file_page(&app.app).await;
    assert_eq!(page["source"], "unreadable");
    assert_eq!(page["error"], json!({ "line": 2, "column": 8 }));
    assert_eq!(page["text"], "{\n  \"a\": x\n}");
}

/// Mornye's row goes to `Spotiflac.HeartStep`, and the three legacy rows equal to the list the
/// stored settings derive are not written, so the file keeps following the defaults.
#[tokio::test]
async fn a_four_row_heart_list_equal_to_the_derived_one_writes_no_list() {
    let app = FileApp::new(
        Some(
            r#"{"Spotiflac": {"HeartStep": {"After": "Soulseek", "SongEnabled": true, "AlbumEnabled": true}}}"#,
        ),
        &[],
    );
    let rows = json!([
        { "Source": "Mornye", "SongEnabled": true, "AlbumEnabled": false },
        { "Source": "Soulseek", "SongEnabled": true, "AlbumEnabled": true },
        { "Source": "YouTube", "SongEnabled": false, "AlbumEnabled": false },
        { "Source": "Lidarr", "SongEnabled": false, "AlbumEnabled": false }
    ]);
    save(
        &app.app,
        &json!({ "Subsonic": { "HeartDownloadSources": rows } }).to_string(),
    )
    .await;
    let file = app.saved_node();
    assert!(
        file.get("Subsonic")
            .and_then(|subsonic| subsonic.get("HeartDownloadSources"))
            .is_none(),
        "{}",
        app.saved()
    );
    let step = file
        .get("Spotiflac")
        .and_then(|spotiflac| spotiflac.get("HeartStep"))
        .expect("Mornye's row is stored");
    assert_eq!(step.get("After").and_then(Node::as_str), Some(""));
    let page = get(&app.app, "/api/admin/settings").await.json();
    let order: Vec<&str> = page["Subsonic"]["HeartDownloadSources"]
        .as_array()
        .expect("rows")
        .iter()
        .map(|row| row["Source"].as_str().expect("a source"))
        .collect();
    assert_eq!(order, ["Mornye", "Soulseek", "YouTube", "Lidarr"]);
}

#[tokio::test]
async fn settings_file_install_follows_the_deploy_facts() {
    let docker = FileApp::docker(None, &[]);
    assert_eq!(file_page(&docker.app).await["install"], "docker");
    let unset = FileApp::new(None, &[]);
    assert_eq!(file_page(&unset.app).await["install"], "other");
}

#[test]
fn same_value_compares_like_the_configuration_reads() {
    let n = |text: &str| Node::parse(text).expect("JSON");
    assert!(same_value(
        "Subsonic:Url",
        &n(r#""http://nd:4533/""#),
        &n(r#""http://nd:4533""#)
    ));
    assert!(same_value(
        "Soulseek.WebUrl",
        &n(r#"" http://slskd ""#),
        &n(r#""http://slskd""#)
    ));
    assert!(!same_value(
        "Lidarr:BaseUrl",
        &n(r#""http://a/""#),
        &n(r#""http://a""#)
    ));
    assert!(same_value("Subsonic:CacheDurationHours", &n("1"), &n(r#""1""#)));
    assert!(same_value("Subsonic:CacheDurationHours", &n("1.0"), &n("1")));
    assert!(same_value("Subsonic:CoverBadge", &n("true"), &n(r#""True""#)));
    assert!(!same_value(
        "Lidarr:RootFolderPath",
        &n(r#""/Music""#),
        &n(r#""/music""#)
    ));
    assert!(same_value(
        "LibraryActions:AllowedUsers",
        &n(r#"["alice", "bob"]"#),
        &n(r#"["alice", "bob"]"#)
    ));
    assert!(!same_value(
        "LibraryActions:AllowedUsers",
        &n(r#"["alice", "bob"]"#),
        &n(r#"["bob", "alice"]"#)
    ));
    assert!(same_value("Probe:Parts", &n(r#"{"A": 1}"#), &n(r#"{"a": "1"}"#)));
    assert!(!same_value("Lidarr:BaseUrl", &n(r#""""#), &n("null")));
    assert!(!same_value(
        "Probe:Parts",
        &n(r#"{"a": 1, "A": 1}"#),
        &n(r#"{"a": 1, "b": 2}"#)
    ));
}

#[tokio::test]
async fn if_match_rejects_blank_or_empty_quoted_etags_and_handles_quoted_star() {
    let text = r#"{"Lidarr": {"BaseUrl": "http://a"}}"#;
    let app = FileApp::new(Some(text), &[]);
    for blank in ["", "   ", "\"\"", "\"   \"", "W/\"\"", "w/\"  \""] {
        let reply = put_file(&app.app, Some(blank), "{}").await;
        assert_eq!(
            reply.status,
            StatusCode::PRECONDITION_REQUIRED,
            "header: {blank:?}"
        );
        assert_eq!(reply.json(), json!({ "error": NO_VERSION }));
        let unpin_reply = unpin(&app.app, Some(blank), &["Lidarr:BaseUrl"]).await;
        assert_eq!(
            unpin_reply.status,
            StatusCode::PRECONDITION_REQUIRED,
            "unpin header: {blank:?}"
        );
    }
    // Quoted "*" is a literal ETag, not wildcard *.
    let quoted_star = put_file(&app.app, Some("\"*\""), "{}").await;
    assert_eq!(quoted_star.status, StatusCode::CONFLICT);
    assert_eq!(app.saved(), text);

    // Lowercase w/"..." and surrounding whitespace still match the version.
    let current = version_of(Some(text.as_bytes()));
    let weak = put_file(&app.app, Some(&format!(" w/ \"{current}\" ")), "{}").await;
    assert_eq!(weak.status, StatusCode::OK, "{}", weak.text());
    assert_eq!(app.saved(), "{}");
}

#[tokio::test]
async fn unpin_rejects_non_string_key_entries() {
    let text = r#"{"Lidarr": {"BaseUrl": "http://a"}}"#;
    let app = FileApp::new(Some(text), &[("Lidarr__BaseUrl", "http://a")]);
    let reply = send(
        &app.app,
        Method::POST,
        "/api/admin/settings-file/unpin",
        &[("X-Octo-Admin", "1"), ("If-Match", "*")],
        Some(r#"{"keys": ["Lidarr:BaseUrl", 123]}"#),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.text());
    assert_eq!(app.saved(), text);
}

#[tokio::test]
async fn put_settings_file_bytes_matches_canonicalized_output_and_preserves_secrets_under_concurrency() {
    let initial = r#"{"Lidarr": {"BaseUrl": "http://a", "ApiKey": "initial-key"}}"#;
    let app = FileApp::new(Some(initial), &[("Lidarr__BaseUrl", "http://a")]);

    // Case-duplicate sections canonicalize on write; reported bytes matches actual file length.
    let current = file_page(&app.app).await["version"]
        .as_str()
        .expect("version")
        .to_string();
    let reply = put_file(
        &app.app,
        Some(&current),
        &format!(
            r#"{{"lidarr": {{"BaseUrl": "http://a"}}, "Lidarr": {{"ApiKey": "{SECRET_PLACEHOLDER}"}}}}"#
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    let body = reply.json();
    assert_eq!(
        body["bytes"].as_u64(),
        Some(octo_core::common::dotnet::utf16_len(&app.saved()) as u64)
    );
    assert_eq!(
        app.saved_node()
            .get("Lidarr")
            .and_then(|l| l.get("ApiKey"))
            .and_then(Node::as_str),
        Some("initial-key")
    );

    // Case-duplicate sections cannot bypass the new-address secret retype check either.
    let split_redirect = put_file(
        &app.app,
        Some("*"),
        &format!(
            r#"{{"lidarr": {{"ApiKey": "{SECRET_PLACEHOLDER}"}}, "Lidarr": {{"BaseUrl": "http://evil"}}}}"#
        ),
    )
    .await;
    assert_eq!(
        split_redirect.status,
        StatusCode::BAD_REQUEST,
        "{}",
        split_redirect.text()
    );

    // Concurrent PUT and POST /unpin against the same ETag: exactly one wins, the other gets 409.
    let v = body["version"].as_str().expect("version").to_string();
    let app_a = app.app.clone();
    let app_b = app.app.clone();
    let v_a = v.clone();
    let v_b = v.clone();
    let put_body = format!(
        r#"{{"Lidarr": {{"BaseUrl": "http://a", "ApiKey": "{SECRET_PLACEHOLDER}"}}, "Subsonic": {{"MaxSearchResults": 42}}}}"#
    );
    let (r_put, r_unpin) = tokio::join!(
        async move { put_file(&app_a, Some(&v_a), &put_body).await },
        async move { unpin(&app_b, Some(&v_b), &["Lidarr:BaseUrl"]).await },
    );
    let statuses = [r_put.status, r_unpin.status];
    assert!(
        statuses.contains(&StatusCode::OK) && statuses.contains(&StatusCode::CONFLICT),
        "expected one 200 and one 409, got {statuses:?}"
    );
    // Secret must never be lost or overwritten with placeholder regardless of winner.
    assert_eq!(
        app.saved_node()
            .get("Lidarr")
            .and_then(|l| l.get("ApiKey"))
            .and_then(Node::as_str),
        Some("initial-key")
    );
}

#[tokio::test]
async fn concurrent_star_put_and_card_secret_save_never_clobbers_new_secret() {
    for round in 0..10 {
        let initial = format!(r#"{{"Lidarr": {{"BaseUrl": "http://a", "ApiKey": "old-key-{round}"}}}}"#);
        let app = FileApp::new(Some(&initial), &[]);
        let new_key = format!("new-key-{round}");
        let app_put = app.app.clone();
        let app_card = app.app.clone();
        let put_body = format!(
            r#"{{"Lidarr": {{"BaseUrl": "http://a", "ApiKey": "{SECRET_PLACEHOLDER}"}}, "Subsonic": {{"MaxSearchResults": 42}}}}"#
        );
        let card_body = format!(r#"{{"Lidarr": {{"ApiKey": "{new_key}"}}}}"#);
        let (r_put, ()) = tokio::join!(
            async move { put_file(&app_put, Some("*"), &put_body).await },
            async move { save(&app_card, &card_body).await },
        );
        assert_eq!(r_put.status, StatusCode::OK, "{}", r_put.text());
        assert_eq!(
            app.saved_node()
                .get("Lidarr")
                .and_then(|l| l.get("ApiKey"))
                .and_then(Node::as_str),
            Some(new_key.as_str()),
            "round {round}: new secret must survive regardless of lock order"
        );
    }
}

#[tokio::test]
async fn a_listen_server_address_is_kept_tidy_checked_and_gone_once_cleared() {
    let app = FileApp::new(Some("{}"), &[]);
    let answer = |uri: &'static str, body: String| {
        let app = &app.app;
        async move {
            send(
                app,
                Method::POST,
                uri,
                &[("X-Octo-Admin", "1")],
                Some(body.as_str()),
            )
            .await
        }
    };
    for (address, words) in [
        ("koito", "Type the whole address"),
        (
            "http://169.254.169.254/latest/meta-data",
            "can't send plays to that address",
        ),
    ] {
        let body = json!({ "ListenBrainz": { "Url": address, "Token": "key" } }).to_string();
        let refused = answer("/api/admin/settings", body).await;
        assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{address}");
        assert!(refused.text().contains(words), "{}", refused.text());
        let check = answer(
            "/api/admin/listenbrainz/validate",
            json!({ "token": "key", "url": address }).to_string(),
        )
        .await;
        assert_eq!(check.json()["valid"], json!(false));
        assert!(check.text().contains(words), "{}", check.text());
    }

    save(
        &app.app,
        r#"{"ListenBrainz": {"Token": "key", "Url": " http://koito.lan:4110/apis/listenbrainz/1/ ", "UserTokens": {"alice": "a"}, "UserUrls": {"alice": "https://maloja.example/", "bob": ""}}}"#,
    )
    .await;
    let shown = get(&app.app, "/api/admin/settings").await.json()["ListenBrainz"].clone();
    assert_eq!(shown["Url"], json!("http://koito.lan:4110/apis/listenbrainz"));
    assert_eq!(shown["UserUrls"], json!({ "alice": "https://maloja.example" }));

    let moved = answer(
        "/api/admin/settings",
        json!({ "ListenBrainz": { "Url": "http://other.lan", "Token": SECRET_PLACEHOLDER } }).to_string(),
    )
    .await;
    assert_eq!(moved.status, StatusCode::BAD_REQUEST);
    assert!(moved.text().contains("Retype the token"), "{}", moved.text());
    let checked = answer(
        "/api/admin/listenbrainz/validate",
        json!({ "token": SECRET_PLACEHOLDER, "url": "http://other.lan" }).to_string(),
    )
    .await;
    assert!(checked.text().contains("Retype the token"), "{}", checked.text());

    save(
        &app.app,
        r#"{"ListenBrainz": {"Token": "lb", "Url": "", "UserTokens": {"alice": "b"}, "UserUrls": {}}}"#,
    )
    .await;
    let settings = app.state.settings.current();
    assert_eq!(settings.listen_brainz.url, "");
    assert!(settings.listen_brainz.user_urls.is_empty());
    assert_eq!(settings.listen_brainz.user_token("alice"), Some("b"));
}

#[tokio::test]
async fn admin_listen_brainz_token_save_writes_submit_library_plays_and_survives_restart() {
    let app = FileApp::new(Some("{}"), &[]);
    save(
        &app.app,
        r#"{"ListenBrainz": {"Token": "lb-new-owner-token", "SubmitExternalPlays": true, "SubmitLibraryPlays": true}}"#,
    )
    .await;

    let saved = app.saved_node();
    assert_eq!(
        saved
            .get("ListenBrainz")
            .and_then(|lb| lb.get("SubmitLibraryPlays")),
        Some(&Node::Bool(true)),
        "first token save must write SubmitLibraryPlays explicitly: {}",
        app.saved()
    );

    // Reloading from the same settings file keeps library plays ON (even if the marker were gone).
    let restarted = SettingsStore::from_env(environment(app.directory.path(), &[]), Some(app.path.clone()));
    assert!(restarted.current().listen_brainz.submit_library_plays);
    let _ = std::fs::remove_file(
        app.path
            .with_file_name(octo_core::settings::store::LISTEN_BRAINZ_LIBRARY_PLAYS_MIGRATION_FILE),
    );
    let restarted_without_marker =
        SettingsStore::from_env(environment(app.directory.path(), &[]), Some(app.path.clone()));
    assert!(
        restarted_without_marker
            .current()
            .listen_brainz
            .submit_library_plays
    );
}
