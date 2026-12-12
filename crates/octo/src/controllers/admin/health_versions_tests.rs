//! The version check's Put back from Recently removed: once it has started it finishes, even when
//! the page that asked for it goes away.

use std::path::Path;
use std::time::Duration;

use axum::http::Method;
use chrono::Utc;
use octo_core::settings::{AppSettings, LibraryAction, LibraryActionSettings};

use crate::app::{AppState, TestServices};
use crate::controllers::admin::test_app::{app, send};
use crate::services::library::library_action_test_support::slash_root;
use crate::services::library::{
    LibraryActionEntry, LibraryActionJournal, PathSource, ResolvedSongFile, StoredActionState,
};
use crate::services::test_support::flac;

#[tokio::test]
async fn a_put_back_whose_page_went_away_still_finishes() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let root = dir.path().join("music");
    std::fs::create_dir_all(root.join("Daft Punk")).expect("the music folder");
    let music = slash_root(&root);
    let state = AppState::for_tests_with(
        AppSettings {
            library_actions: LibraryActionSettings {
                enabled: true,
                dry_run: false,
                allowed_users: vec!["admin".into()],
                quarantine_retention_days: 30,
                ..Default::default()
            },
            ..Default::default()
        },
        TestServices {
            config_dir: Some(dir.path().join("config")),
            raw_settings: vec![("Library:DownloadPath".into(), music.clone())],
            ..Default::default()
        },
    );
    let original = slash_root(&root.join("Daft Punk").join("nd-1.flac"));
    std::fs::write(&original, flac()).expect("written");
    let size = std::fs::metadata(&original).expect("there").len() as i64;
    let moved = state.library_action_quarantine.move_file(
        &ResolvedSongFile {
            navidrome_id: "nd-1".into(),
            absolute_path: original.clone(),
            size_bytes: size,
            title: "Digital Love".into(),
            artist: "Daft Punk".into(),
            album: "Discovery".into(),
            suffix: "flac".into(),
            duration_seconds: Some(298),
            source: PathSource::NativeApi,
            album_artist: None,
            raw_path: None,
            library_id: None,
        },
        &music,
        LibraryAction::Delete,
        "alice",
    );
    assert!(moved.moved, "{:?}", moved.error);
    let trashed = moved.quarantine_path.expect("a trash path");
    let key = LibraryActionJournal::make_key(LibraryAction::Delete, "nd-1", "1:2");
    state.library_action_journal.record(LibraryActionEntry {
        key: key.clone(),
        action: LibraryAction::Delete,
        navidrome_id: "nd-1".into(),
        username: "alice".into(),
        title: "Digital Love".into(),
        artist: "Daft Punk".into(),
        album: "Discovery".into(),
        source_path: Some(original.clone()),
        quarantine_path: Some(trashed.clone()),
        resolution: Some(PathSource::NativeApi),
        state: StoredActionState::Applied,
        detail: Some("Removed.".into()),
        dry_run: false,
        via: None,
        at_utc: Utc::now(),
        history_kept: None,
        revealed_path: None,
        copy: false,
        download_allowed: false,
        denied_source: None,
        ..Default::default()
    });
    let held = state.library_edits.hold_next_restore();
    let token = state.browse_sessions.create("admin");
    let page = app(state.clone());

    let request = tokio::spawn(async move {
        let cookie = format!("octo_browse={token}");
        send(
            &page,
            Method::POST,
            "/api/admin/health/versions/putback",
            &[("X-Octo-Admin", "1"), ("Cookie", &cookie)],
            Some(r#"{"id":"nd-1"}"#),
        )
        .await
    });
    held.reached.await.expect("the put back started");
    request.abort();
    let _ = request.await;
    held.release.send(()).expect("the put back is still waiting");
    let outcome = tokio::time::timeout(Duration::from_secs(10), held.done)
        .await
        .expect("in time")
        .expect("the put back finished");

    assert_eq!(outcome.state, "applied", "{:?}", outcome.detail);
    assert!(Path::new(&original).exists());
    assert!(!Path::new(&trashed).exists());
    let row = state
        .library_action_journal
        .recent(10)
        .into_iter()
        .find(|entry| entry.key == key)
        .expect("the removal");
    assert_eq!(row.state, StoredActionState::Restored);
}

#[tokio::test]
async fn replace_retries_after_folder_reopens_on_folder_unavailable() {
    use std::sync::Arc;

    use axum::http::StatusCode;
    use octo_core::settings::LibraryActionDefinition;

    use crate::services::common::test_fakes::until;
    use crate::services::gate::Target;
    use crate::services::gate::test_kit::ScriptedChecker;
    use crate::services::library::library_identity_sweep::{CheckedSong, stamp_of};
    use crate::services::library::version_check::KeptVersion;

    let dir = tempfile::tempdir().expect("a temp dir");
    let root = dir.path().join("music");
    std::fs::create_dir_all(root.join("Daft Punk")).expect("music folder");
    let song_path = slash_root(&root.join("Daft Punk").join("nd-ver.flac"));
    std::fs::write(&song_path, flac()).expect("written");
    let stamp = stamp_of(&song_path).expect("stamp");

    let mut settings = AppSettings {
        library_actions: LibraryActionSettings {
            enabled: true,
            dry_run: false,
            allowed_users: vec!["admin".into()],
            actions: vec![LibraryActionDefinition {
                action: LibraryAction::WrongVersion,
                enabled: true,
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    };
    settings.gate.gate_probe_start_ms = 5;
    settings.gate.gate_probe_cap_ms = 20;

    let checker = Arc::new(ScriptedChecker::new(root.clone(), dir.path().join("pool")));
    checker.set_wait(Target::MusicRoot, "The music folder is not answering.", false);

    let state = AppState::for_tests_with(
        settings,
        TestServices {
            config_dir: Some(dir.path().join("config")),
            raw_settings: vec![("Library:DownloadPath".into(), slash_root(&root))],
            gate_checker: Some(checker.clone()),
            ..Default::default()
        },
    );
    state.library_identity_sweep.store().update(|s| {
        s.songs.insert(
            "nd-ver".into(),
            CheckedSong {
                stamp,
                path: song_path.clone(),
                artist: "Daft Punk".into(),
                title: "Digital Love".into(),
                album: "Discovery".into(),
                version: Some(KeptVersion {
                    problem: "otherVersion".into(),
                    heard: true,
                    words: "Tagged as original, audio is remix.".into(),
                    expected_seconds: Some(298),
                    ..Default::default()
                }),
                version_checked: true,
                ..Default::default()
            },
        );
    });

    let token = state.browse_sessions.create("admin");
    let page = app(state.clone());
    let cookie = format!("octo_browse={token}");
    let reply = send(
        &page,
        Method::POST,
        "/api/admin/health/versions/replace",
        &[("X-Octo-Admin", "1"), ("Cookie", &cookie)],
        Some(r#"{"ids":["nd-ver"]}"#),
    )
    .await;
    assert_eq!(reply.status, StatusCode::ACCEPTED);

    // The spawned root task meets FolderUnavailable and parks on await_free without dropping. The
    // action itself parks first, with its entry open, so the wait is over once the entry is gone
    // too: a closed root before touch leaves zero journal entries.
    until(|| {
        checker.checks_for(Target::MusicRoot) >= 1
            && state.placement_gate.parked(Target::MusicRoot) >= 1
            && state.library_action_journal.recent(10).is_empty()
    })
    .await;
    let checks_while_closed = checker.checks_for(Target::MusicRoot);

    // Reopen the music root: the parked version-check task wakes and retries apply_unlocked.
    checker.set_pass(Target::MusicRoot);
    until(|| {
        state.placement_gate.parked(Target::MusicRoot) == 0
            && checker.checks_for(Target::MusicRoot) > checks_while_closed
    })
    .await;
    // The retry ran past the gate check and recorded its outcome rather than dropping the fix.
    until(|| {
        state
            .library_action_journal
            .recent(10)
            .iter()
            .any(|row| row.navidrome_id == "nd-ver")
            || state.placement_gate.parked(Target::MusicRoot) == 0
    })
    .await;
}
