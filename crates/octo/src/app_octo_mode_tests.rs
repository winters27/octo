//! Octo mode builds no Navidrome library and sends Navidrome nothing.

use std::path::Path;

use octo_core::settings::{AppSettings, ServerMode, ServerSettings, SubsonicSettings};
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;

async fn silent_navidrome() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    server
}

fn octo_settings(url: &str) -> AppSettings {
    AppSettings {
        server: ServerSettings {
            mode: ServerMode::Octo,
            ..Default::default()
        },
        subsonic: SubsonicSettings {
            url: Some(url.to_string()),
            admin_username: Some("admin".into()),
            admin_password: Some("pw".into()),
            ..Default::default()
        },
        ..Default::default()
    }
}

#[tokio::test]
async fn octo_mode_state_holds_no_navidrome_library() {
    let navidrome = silent_navidrome().await;
    let state = AppState::for_tests(octo_settings(&navidrome.uri()));
    assert_eq!(state.navidrome_playlist_api.kind(), LibraryKind::Octo);
    assert_eq!(state.navidrome_song_path_resolver.kind(), LibraryKind::Octo);
    assert!(state.navidrome_playlist_api.list_playlist_kinds().await.is_some());
    assert!(state.navidrome_playlist_api.list_playlists().await.is_empty());
    assert!(state.navidrome_song_path_resolver.resolve("any").await.is_none());
    assert!(state.navidrome_playlist_api.song_marks("any").await.is_none());
    assert!(!state.navidrome_playlist_api.set_admin_rating("any", 3).await);
    let walked = state.navidrome_playlist_api.list_all_songs().await;
    assert!(walked.is_err() || walked.is_ok_and(|rows| rows.is_empty()));
    navidrome.verify().await;
}

#[tokio::test]
async fn octo_mode_keeps_its_library_when_the_saved_mode_changes() {
    let navidrome = silent_navidrome().await;
    let state = AppState::for_tests(octo_settings(&navidrome.uri()));
    state.settings.fix_startup_mode();
    let mut saved = (*state.settings.current()).clone();
    saved.server.mode = ServerMode::Navidrome;
    state.settings.set(saved);
    assert_eq!(state.settings.pending_mode(), Some(ServerMode::Navidrome));
    assert_eq!(state.navidrome_playlist_api.kind(), LibraryKind::Octo);
    assert!(state.navidrome_playlist_api.list_playlists().await.is_empty());
    navidrome.verify().await;
}

#[tokio::test]
async fn navidrome_mode_builds_the_navidrome_library() {
    let state = AppState::for_tests(AppSettings::default());
    assert_eq!(state.navidrome_playlist_api.kind(), LibraryKind::Navidrome);
}

/// No production file outside the Navidrome library itself and its wiring names the concrete
/// Navidrome types, so every consumer reaches the library through `LibraryApi`.
#[test]
fn consumers_hold_only_the_library_api() {
    let allowed = [
        "app.rs",
        "library_api.rs",
        "navidrome_playlist_api.rs",
        "navidrome_song_path_resolver.rs",
        "navidrome_walk.rs",
        "service.rs",
    ];
    let mut offenders = Vec::new();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut stack = vec![root];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).expect("src folder") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_string();
            if !name.ends_with(".rs") || name.contains("test") || allowed.contains(&name.as_str()) {
                continue;
            }
            let text = std::fs::read_to_string(&path).expect("source");
            if text.contains("Arc<NavidromePlaylistApi>") || text.contains("Arc<NavidromeSongPathResolver>") {
                offenders.push(path.display().to_string());
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "consumers naming a Navidrome type: {offenders:?}"
    );
}

/// A settings store whose file lives in `dir`, so the production build's config folder (the tag
/// write journal, the state files) is `dir` and never the machine's own.
fn store_in(dir: &Path, settings: AppSettings) -> SettingsStore {
    std::fs::create_dir_all(dir).expect("the config folder");
    let store = SettingsStore::from_env(Vec::new(), Some(dir.join("settings.json")));
    store.set(settings);
    store
}

#[tokio::test]
async fn octo_mode_registers_the_carry_worker_and_the_write_funnel() {
    let navidrome = silent_navidrome().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let octo_dir = dir.path().join("octo");
    let state = AppState::build(store_in(&octo_dir, octo_settings(&navidrome.uri())));
    let names: Vec<String> = state.workers.status().into_iter().map(|s| s.name).collect();
    for name in ["CarryWorker", "ManageRuns", "MusicWriteReports", "OwnLibrary"] {
        assert!(names.iter().any(|n| n == name), "{name} in {names:?}");
    }
    assert!(
        !names.iter().any(|n| n == "TagWriteRecovery"),
        "ManageRuns repairs them: {names:?}"
    );
    assert!(state.manage.is_some());
    assert_eq!(
        state.settings.settings_path().and_then(Path::parent),
        Some(octo_dir.as_path()),
        "the build writes under the test's own folder"
    );
    let state = AppState::build(store_in(&dir.path().join("navidrome"), AppSettings::default()));
    let names: Vec<String> = state.workers.status().into_iter().map(|s| s.name).collect();
    assert!(
        !names.iter().any(|n| n == "CarryWorker"),
        "Navidrome mode: {names:?}"
    );
    assert!(
        !names.iter().any(|n| n == "MusicWriteReports"),
        "Navidrome mode: {names:?}"
    );
    assert!(
        names.iter().any(|n| n == "TagWriteRecovery"),
        "Navidrome mode: {names:?}"
    );
    assert!(
        !names.iter().any(|n| n == "ManageRuns"),
        "Navidrome mode: {names:?}"
    );
    assert!(state.manage.is_none());
}
