use std::path::PathBuf;
use std::sync::Arc;

use octo_core::settings::{AppSettings, SettingsStore, SubsonicSettings};
use wiremock::matchers::{body_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::{DEFAULT_DOWNLOAD_PATH, MusicFolder};
use crate::services::subsonic::NavidromeIdentityService;

#[test]
fn defaults_to_relative_downloads_when_unset() {
    let settings = SettingsStore::for_tests(AppSettings::default());
    let folder = MusicFolder::new(&settings);
    assert_eq!(folder.current(), PathBuf::from(DEFAULT_DOWNLOAD_PATH));
    assert_eq!(folder.configured_at_start(), PathBuf::from(DEFAULT_DOWNLOAD_PATH));
    assert_eq!(folder.current_string(), DEFAULT_DOWNLOAD_PATH);
    assert_eq!(folder.configured_at_start_string(), DEFAULT_DOWNLOAD_PATH);
}

#[test]
fn saved_download_path_change_waits_for_restart() {
    let settings = Arc::new(SettingsStore::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            auto_detect_download_path: false,
            ..Default::default()
        },
        ..Default::default()
    }));
    settings.set_raw("Library:DownloadPath", Some("/start-music"));
    let identity = NavidromeIdentityService::new(
        Arc::clone(&settings),
        crate::services::http_client_factory::default_client(),
    );
    let folder = MusicFolder::with_identity(&settings, identity);
    let cloned = folder.clone();

    settings.set_raw("Library:DownloadPath", Some("/saved-for-restart"));

    assert_eq!(folder.current(), PathBuf::from("/start-music"));
    assert_eq!(folder.configured_at_start(), PathBuf::from("/start-music"));
    assert_eq!(cloned.current(), PathBuf::from("/start-music"));
}

#[tokio::test]
async fn follows_navidrome_detection_live_while_configured_at_start_stays_fixed() {
    let mounted_dir = tempfile::tempdir().expect("temp dir");
    let mounted = mounted_dir.path().to_string_lossy().into_owned();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/auth/login"))
        .and(body_json(
            serde_json::json!({ "username": "admin", "password": "pw" }),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "token": "jwt-1",
            "isAdmin": true,
            "username": "admin",
            "subsonicToken": "tok",
            "subsonicSalt": "salt",
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/library"))
        .and(header("X-Nd-Authorization", "Bearer jwt-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            { "id": 1, "name": "Music", "path": "/music", "remotePath": mounted },
        ])))
        .mount(&server)
        .await;

    let settings = Arc::new(SettingsStore::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            url: Some(server.uri()),
            admin_username: Some("admin".into()),
            admin_password: Some("pw".into()),
            auto_detect_download_path: true,
            ..Default::default()
        },
        ..Default::default()
    }));
    settings.set_raw("Library:DownloadPath", Some("/start-music"));

    let folder = MusicFolder::new(&settings);
    let alias = folder.clone();
    let identity = NavidromeIdentityService::new(
        Arc::clone(&settings),
        crate::services::http_client_factory::default_client(),
    );
    folder.attach_identity(identity.clone());

    assert_eq!(alias.current(), PathBuf::from("/start-music"));
    assert_eq!(
        identity.detect_music_folder(true).await.as_deref(),
        Some(mounted.as_str())
    );
    assert_eq!(folder.current(), PathBuf::from(&mounted));
    assert_eq!(alias.current(), PathBuf::from(&mounted));
    assert_eq!(folder.configured_at_start(), PathBuf::from("/start-music"));

    let mut updated = (*settings.current()).clone();
    updated.subsonic.auto_detect_download_path = false;
    settings.set(updated);

    assert_eq!(folder.current(), PathBuf::from("/start-music"));
    assert_eq!(alias.current(), PathBuf::from("/start-music"));
}

#[test]
fn clones_share_identity_attachment_and_test_override() {
    let settings = SettingsStore::for_tests(AppSettings::default());
    settings.set_raw("Library:DownloadPath", Some("/before"));
    let folder = MusicFolder::new(&settings);
    let alias = folder.clone();

    folder.set_for_tests("/after");

    assert_eq!(folder.current(), PathBuf::from("/after"));
    assert_eq!(alias.current(), PathBuf::from("/after"));
    assert_eq!(folder.configured_at_start(), PathBuf::from("/after"));
    assert_eq!(alias.configured_at_start(), PathBuf::from("/after"));
}
