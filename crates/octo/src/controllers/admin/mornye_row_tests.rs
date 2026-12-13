//! Mornye's row among the heart download sources through the settings page: where a save stores
//! it, and what the page reads back, over a real settings file and environment.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::http::{Method, StatusCode};
use octo_core::settings::{AppSettings, SettingsFileWriter, SettingsStore};
use serde_json::{Value, json};

use super::test_app::{admin_write, app, get};
use crate::app::AppState;
use crate::http::pipeline::App;

/// The settings page over a settings file of its own.
struct Server {
    _dir: tempfile::TempDir,
    path: PathBuf,
    store: Arc<SettingsStore>,
    app: App,
}

impl Server {
    fn new(file: Value, env: &[(&str, &str)]) -> Server {
        let dir = tempfile::tempdir().expect("a temp folder");
        let path = dir.path().join("settings.json");
        std::fs::write(&path, file.to_string()).expect("the settings file");
        let (store, app) = over(&path, env);
        Server {
            _dir: dir,
            path,
            store,
            app,
        }
    }

    /// Another server over the same file, with its own environment.
    fn again(&self, env: &[(&str, &str)]) -> (Arc<SettingsStore>, App) {
        over(&self.path, env)
    }

    fn file(&self) -> Value {
        serde_json::from_str(&std::fs::read_to_string(&self.path).expect("the settings file")).expect("JSON")
    }
}

fn over(path: &Path, env: &[(&str, &str)]) -> (Arc<SettingsStore>, App) {
    let mut env: Vec<(String, String)> = env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    // These tests are about what a save stores, not who may save.
    env.push(("Admin__SignIn".into(), "off".into()));
    let store = Arc::new(SettingsStore::from_env(env, Some(path.to_path_buf())));
    let mut state = AppState::for_tests(AppSettings::default());
    {
        let inner = state
            .services_mut()
            .expect("nothing else holds the test state yet");
        inner.settings = Arc::clone(&store);
        inner.settings_writer = Arc::new(SettingsFileWriter::new(path));
    }
    (store, app((*state).clone()))
}

async fn save(app: &App, body: Value) {
    let reply = admin_write(app, Method::POST, "/api/admin/settings", Some(&body.to_string())).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
}

async fn page(app: &App) -> Value {
    let reply = get(app, "/api/admin/settings").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    reply.json()
}

fn order(page: &Value) -> Vec<String> {
    page["Subsonic"]["HeartDownloadSources"]
        .as_array()
        .expect("the heart list")
        .iter()
        .map(|row| row["Source"].as_str().expect("a source").to_string())
        .collect()
}

fn rows(list: &[(&str, bool, bool)]) -> Value {
    Value::Array(
        list.iter()
            .map(
                |(source, song, album)| json!({"Source": source, "SongEnabled": song, "AlbumEnabled": album}),
            )
            .collect(),
    )
}

fn heart_list(list: &[(&str, bool, bool)]) -> Value {
    json!({"Subsonic": {"HeartDownloadSources": rows(list)}})
}

/// The stored keys agree with each other and the environment: the next read moves nothing.
fn agrees(store: &SettingsStore) {
    assert!(!store.current().mornye_heart_place().reconciled);
}

// T-R4h and T-R4s. Fails without the change because the list is saved with its Mornye row,
// which the binder cannot read, and no row or placement is stored.
#[tokio::test]
async fn mornye_posted_above_soulseek_is_stored_as_posted_apart_from_the_list() {
    let server = Server::new(json!({}), &[]);

    save(
        &server.app,
        heart_list(&[
            ("Mornye", true, false),
            ("Soulseek", true, true),
            ("YouTube", true, false),
            ("Lidarr", false, false),
        ]),
    )
    .await;

    let file = server.file();
    assert_eq!(
        file["Spotiflac"]["HeartStep"],
        json!({"After": "", "SongEnabled": true, "AlbumEnabled": false})
    );
    assert_eq!(file["Spotiflac"]["Placement"], "BeforeSoulseek");
    assert_eq!(
        file["Subsonic"]["HeartDownloadSources"],
        rows(&[
            ("Soulseek", true, true),
            ("YouTube", true, false),
            ("Lidarr", false, false)
        ])
    );
    assert!(
        !file["Subsonic"]["HeartDownloadSources"]
            .to_string()
            .contains("Mornye")
    );
    let page = page(&server.app).await;
    assert_eq!(order(&page), ["Mornye", "Soulseek", "YouTube", "Lidarr"]);
    assert_eq!(
        page["Subsonic"]["HeartDownloadSources"][0],
        json!({"Source": "Mornye", "SongEnabled": true, "AlbumEnabled": false})
    );
    agrees(&server.store);
}

// T-R4i. Fails without the change because the flag is not a setting: it is never read back, and
// without a matching placement the next read would drop it.
#[tokio::test]
async fn a_posted_asian_scripts_flag_is_stored_as_posted() {
    let server = Server::new(json!({}), &[]);

    save(&server.app, json!({"Spotiflac": {"AsianScriptsFirst": true}})).await;

    let file = server.file();
    assert_eq!(file["Spotiflac"]["AsianScriptsFirst"], true);
    assert_eq!(file["Spotiflac"]["Placement"], "BeforeSoulseekForAsianScripts");
    assert!(file["Spotiflac"].get("HeartStep").is_none());
    let page = page(&server.app).await;
    assert_eq!(page["Spotiflac"]["AsianScriptsFirst"], true);
    assert_eq!(order(&page), ["Soulseek", "Mornye", "YouTube", "Lidarr"]);
    agrees(&server.store);
}

// T-R4e. Fails without the change because there is no stored row to keep.
#[tokio::test]
async fn a_stale_tab_saving_the_list_without_mornye_keeps_the_stored_row() {
    let server = Server::new(
        json!({
            "Subsonic": {"HeartDownloadSources": rows(&[("Soulseek", true, true), ("YouTube", true, true), ("Lidarr", false, false)])},
            "Spotiflac": {"HeartStep": {"After": "YouTube", "SongEnabled": true, "AlbumEnabled": false}}
        }),
        &[],
    );

    save(
        &server.app,
        heart_list(&[
            ("YouTube", true, true),
            ("Soulseek", true, true),
            ("Lidarr", false, false),
        ]),
    )
    .await;

    let file = server.file();
    assert_eq!(
        file["Spotiflac"]["HeartStep"],
        json!({"After": "YouTube", "SongEnabled": true, "AlbumEnabled": false})
    );
    assert_eq!(file["Spotiflac"]["Placement"], "BeforeSoulseek");
    assert_eq!(
        order(&page(&server.app).await),
        ["YouTube", "Mornye", "Soulseek", "Lidarr"]
    );
    agrees(&server.store);
}

// T-R4m. Fails without the change because the page reads no Mornye row (no fourth row).
#[tokio::test]
async fn an_address_save_with_nothing_stored_writes_no_row() {
    let server = Server::new(json!({}), &[]);

    save(
        &server.app,
        json!({"Spotiflac": {"Enabled": true, "Url": "http://mornye:8010"}}),
    )
    .await;

    let file = server.file();
    assert_eq!(file["Spotiflac"]["Url"], "http://mornye:8010");
    for key in ["HeartStep", "Placement", "AsianScriptsFirst"] {
        assert!(file["Spotiflac"].get(key).is_none(), "{key} in {file}");
    }
    assert_eq!(
        order(&page(&server.app).await),
        ["Soulseek", "Mornye", "YouTube", "Lidarr"]
    );
    agrees(&server.store);
}

// T-R4u, first case. Fails without the change because there is no row to read; with a save
// that pinned the placement, the environment would stop applying.
#[tokio::test]
async fn an_environment_placement_moves_the_stored_row_and_an_unrelated_save_pins_nothing() {
    let server = Server::new(
        json!({"Spotiflac": {"HeartStep": {"After": "Soulseek", "SongEnabled": true, "AlbumEnabled": true}}}),
        &[],
    );
    let (store, app) = server.again(&[("Spotiflac__Placement", "BeforeSoulseek")]);
    assert_eq!(
        order(&page(&app).await),
        ["Mornye", "Soulseek", "YouTube", "Lidarr"]
    );

    save(&app, json!({"Lidarr": {"BaseUrl": "http://lidarr:8686"}})).await;

    let file = server.file();
    assert!(file["Spotiflac"].get("Placement").is_none(), "{file}");
    assert_eq!(
        file["Spotiflac"]["HeartStep"],
        json!({"After": "", "SongEnabled": true, "AlbumEnabled": true})
    );
    assert_eq!(
        order(&page(&app).await),
        ["Mornye", "Soulseek", "YouTube", "Lidarr"]
    );
    agrees(&store);
}

// T-R4u, second case. Fails without the change because there is no row to read.
#[tokio::test]
async fn a_hand_edited_placement_holds_through_an_address_save() {
    let server = Server::new(
        json!({"Spotiflac": {
            "HeartStep": {"After": "Soulseek", "SongEnabled": true, "AlbumEnabled": true},
            "Placement": "BeforeSoulseek"
        }}),
        &[],
    );
    assert_eq!(
        order(&page(&server.app).await),
        ["Mornye", "Soulseek", "YouTube", "Lidarr"]
    );

    save(
        &server.app,
        json!({"Spotiflac": {"Enabled": true, "Url": "http://mornye:8010"}}),
    )
    .await;

    assert_eq!(
        order(&page(&server.app).await),
        ["Mornye", "Soulseek", "YouTube", "Lidarr"]
    );
    let file = server.file();
    assert_eq!(file["Spotiflac"]["Placement"], "BeforeSoulseek");
    assert_eq!(file["Spotiflac"]["HeartStep"]["After"], "");
    agrees(&server.store);
}

// T-R4f and T-R4s. Fails without the change because moving the row back below would leave a
// placement pinned in the file, so the second server's environment would not apply.
#[tokio::test]
async fn moving_mornye_above_soulseek_and_back_leaves_no_placement_pinned() {
    let server = Server::new(json!({}), &[("Spotiflac__Placement", "AfterSoulseek")]);

    save(
        &server.app,
        heart_list(&[
            ("Mornye", true, false),
            ("Soulseek", true, true),
            ("YouTube", false, false),
            ("Lidarr", false, false),
        ]),
    )
    .await;
    assert_eq!(server.file()["Spotiflac"]["Placement"], "BeforeSoulseek");
    agrees(&server.store);

    save(
        &server.app,
        heart_list(&[
            ("Soulseek", true, true),
            ("Mornye", true, false),
            ("YouTube", false, false),
            ("Lidarr", false, false),
        ]),
    )
    .await;
    let file = server.file();
    assert!(file["Spotiflac"].get("Placement").is_none(), "{file}");
    assert_eq!(file["Spotiflac"]["HeartStep"]["After"], "Soulseek");
    assert!(
        !file["Subsonic"]["HeartDownloadSources"]
            .to_string()
            .contains("Mornye")
    );
    agrees(&server.store);

    let (store, app) = server.again(&[("Spotiflac__Placement", "BeforeSoulseek")]);
    let order = order(&page(&app).await);
    let at = |name: &str| order.iter().position(|source| source == name).expect("listed");
    assert!(at("Mornye") < at("Soulseek"), "{order:?}");
    assert!(store.current().mornye_heart_place().reconciled);
}

// T-R4j. Fails without the change because the page reads no AsianScriptsFirst.
#[tokio::test]
async fn the_asian_scripts_placement_reads_as_the_flag_and_saving_it_back_changes_nothing() {
    let server = Server::new(
        json!({"Spotiflac": {"Placement": "BeforeSoulseekForAsianScripts"}}),
        &[],
    );
    let before = page(&server.app).await;
    assert_eq!(before["Spotiflac"]["AsianScriptsFirst"], true);

    save(&server.app, json!({"Spotiflac": before["Spotiflac"].clone()})).await;

    let after = page(&server.app).await;
    assert_eq!(after["Spotiflac"], before["Spotiflac"]);
    assert_eq!(
        after["Subsonic"]["HeartDownloadSources"],
        before["Subsonic"]["HeartDownloadSources"]
    );
    assert_eq!(
        server.file()["Spotiflac"]["Placement"],
        "BeforeSoulseekForAsianScripts"
    );
    agrees(&server.store);
}
