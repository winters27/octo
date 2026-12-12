//! The page's Undo the last change kept in `<config>/health-undo.json`: it survives a restart, a
//! run's start and end keep the file true to memory, and a saved step whose change was put back
//! another way does nothing. The app wiring: one trash for the music folder, and a test state that
//! never reads or writes the file.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]

use std::time::Duration;

use octo_core::settings::{AppSettings, LibraryActionSettings, SubsonicSettings};
use tokio::sync::Notify;
use wiremock::matchers::path;
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::app::{AppState, TestServices};
use crate::services::health::health_fixes::{TagChange, fix_actions};
use crate::services::library::library_action_test_support::{slash_root, store};
use crate::services::library::library_api::NavidromeLibraryApi;
use crate::services::library::library_edit_service::LibraryEditServices;
use crate::services::library::library_snapshot::ReadPage;
use crate::services::library::library_tag_edits::{TagEditEntry, TagEditJournal, tag_edit_kinds};
use crate::services::library::{
    LibraryActionEntry, LibraryActionJournal, LibraryActionQuarantine, NavidromeSongPathResolver, PathSource,
    ResolvedSongFile, StoredActionState,
};
use crate::services::local::test_support::FakeLocalLibrary;
use crate::services::subsonic::NavidromeIdentityService;
use crate::services::test_support::{flac, mp3};

const UNDO_FILE: &str = "health-undo.json";

/// A health service over an empty library that keeps its offer in `dir`'s `health-undo.json`.
fn service_at(dir: &Path, services: HealthServices) -> Arc<LibraryHealthService> {
    let read_page: ReadPage =
        Arc::new(|_start, _count| async { Some((Vec::<LibrarySongRow>::new(), 0_usize)) }.boxed());
    let snapshot = Arc::new(LibrarySnapshot::with(read_page, Clock::system()));
    let settings = Arc::new(SettingsStore::for_tests(AppSettings::default()));
    Arc::new(
        LibraryHealthService::new(
            snapshot,
            Arc::new(LibraryRescan::new(None)),
            settings,
            services,
            Clock::system(),
        )
        .with_undo_file(dir.join(UNDO_FILE)),
    )
}

/// Answers every step `applied`, keeping what was sent.
fn answer_applied(health: &LibraryHealthService) -> Arc<Mutex<Vec<FixStep>>> {
    let sent: Arc<Mutex<Vec<FixStep>>> = Arc::default();
    let kept = Arc::clone(&sent);
    health.configure(move |seams| {
        seams.send = Some(Arc::new(move |step: FixStep, _user: String| {
            kept.lock().push(step);
            async { Ok(FixAnswer::new("applied", None)) }.boxed()
        }));
    });
    sent
}

/// The run going now, once it has ended.
async fn finished(health: &LibraryHealthService) -> Arc<HealthRun> {
    for _ in 0..1000 {
        if !health.run().is_some_and(|run| run.is_running()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    health.run().expect("a run")
}

/// `steps` run as a fix by winters, to its end.
async fn fixed(health: &Arc<LibraryHealthService>, steps: Vec<FixStep>) -> Arc<HealthRun> {
    assert!(
        health
            .app_start_fix("Fixing copies", None, steps, "winters")
            .is_none()
    );
    finished(health).await
}

/// An offer of the run `run_id` that puts back `steps`.
fn offer(run_id: &str, steps: Vec<FixStep>) -> UndoOffer {
    (
        "winters".to_string(),
        steps,
        run_id.to_string(),
        HealthScope::Shared,
    )
}

#[tokio::test]
async fn the_undo_offer_survives_a_restart() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let health = service_at(dir.path(), HealthServices::default());
    answer_applied(&health);
    fixed(&health, vec![FixStep::remove_copy("copy", "Copy")]).await;
    assert_eq!(health.undo_count(), 1);
    drop(health);

    let restarted = service_at(dir.path(), HealthServices::default());
    let sent = answer_applied(&restarted);
    assert_eq!(
        restarted.undo_count(),
        1,
        "the offer is read back after a restart"
    );
    assert!(restarted.app_start_undo("winters").is_none());
    let run = finished(&restarted).await;

    assert_eq!(run.kind, "undo");
    assert_eq!(*sent.lock(), [FixStep::new(fix_actions::RESTORE, "copy", "Copy")]);
    assert_eq!(restarted.undo_count(), 0);
}

#[tokio::test]
async fn a_cleared_offer_survives_a_restart() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let health = service_at(dir.path(), HealthServices::default());
    answer_applied(&health);
    fixed(&health, vec![FixStep::remove_copy("copy", "Copy")]).await;
    let (reached, gate) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    {
        let (reached, gate) = (Arc::clone(&reached), Arc::clone(&gate));
        health.configure(move |seams| {
            seams.send = Some(Arc::new(move |_step: FixStep, _user: String| {
                reached.notify_one();
                let gate = Arc::clone(&gate);
                async move {
                    gate.notified().await;
                    Ok(FixAnswer::new("applied", None))
                }
                .boxed()
            }));
        });
    }

    assert!(health.app_start_undo("winters").is_none());
    reached.notified().await;
    let restarted = service_at(dir.path(), HealthServices::default());

    assert_eq!(
        restarted.undo_count(),
        0,
        "an undo that started is never offered again"
    );
    gate.notify_one();
    finished(&health).await;
}

#[tokio::test]
async fn two_saves_of_the_offer_keep_the_newest() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let health = service_at(dir.path(), HealthServices::default());
    let restore = |id: &str| vec![FixStep::new(fix_actions::RESTORE, id, id)];
    health.state.lock().undo = Some(offer("run-a", restore("a")));
    let (reached, release) = health.hold_next_save();
    let first = tokio::spawn({
        let health = Arc::clone(&health);
        async move { health.save_undo().await }
    });
    tokio::task::spawn_blocking(move || reached.recv_timeout(Duration::from_secs(60)))
        .await
        .expect("joined")
        .expect("the first save is held");

    health.state.lock().undo = Some(offer("run-b", restore("b")));
    let mut second = tokio::spawn({
        let health = Arc::clone(&health);
        async move { health.save_undo().await }
    });
    // A save that did not wait for the first one's lock would have landed by now.
    let early = tokio::time::timeout(Duration::from_millis(300), &mut second)
        .await
        .is_ok();
    release.send(()).expect("released");
    first.await.expect("the first save");
    if !early {
        second.await.expect("the second save");
    }

    let restarted = service_at(dir.path(), HealthServices::default());
    let saved = restarted.state.lock().undo.clone();
    assert_eq!(saved.map(|(_, _, run_id, _)| run_id).as_deref(), Some("run-b"));
}

#[tokio::test]
async fn an_unreadable_offer_file_offers_nothing_and_is_left() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let file = dir.path().join(UNDO_FILE);
    std::fs::write(&file, b"{\"User\": \"winters\", \"RunId\"").expect("written");

    let health = service_at(dir.path(), HealthServices::default());

    assert_eq!(health.undo_count(), 0);
    assert_eq!(
        std::fs::read(&file).expect("still there"),
        b"{\"User\": \"winters\", \"RunId\""
    );
}

#[tokio::test]
async fn a_fix_runs_start_removes_the_saved_offer_and_its_end_saves_what_memory_holds() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let file = dir.path().join(UNDO_FILE);
    let health = service_at(dir.path(), HealthServices::default());
    answer_applied(&health);
    fixed(&health, vec![FixStep::remove_copy("a", "A")]).await;
    let saved_a = std::fs::read(&file).expect("A's offer is saved");
    // B's first step is held, and notes whether the offer was still on disk when it began.
    let (reached, gate) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let seen: Arc<Mutex<Option<bool>>> = Arc::default();
    {
        let (reached, gate, seen, file) = (
            Arc::clone(&reached),
            Arc::clone(&gate),
            Arc::clone(&seen),
            file.clone(),
        );
        health.configure(move |seams| {
            seams.send = Some(Arc::new(move |_step: FixStep, _user: String| {
                {
                    let mut seen = seen.lock();
                    if seen.is_none() {
                        *seen = Some(file.exists());
                    }
                }
                reached.notify_one();
                let gate = Arc::clone(&gate);
                async move {
                    gate.notified().await;
                    Ok(FixAnswer {
                        unchanged: true,
                        ..FixAnswer::new("skipped", None)
                    })
                }
                .boxed()
            }));
        });
    }

    assert!(
        health
            .app_start_fix(
                "Fixing copies",
                None,
                vec![FixStep::remove_copy("b", "B")],
                "winters"
            )
            .is_none()
    );
    reached.notified().await;

    assert_eq!(
        *seen.lock(),
        Some(false),
        "the offer is gone before the first step runs"
    );
    assert_eq!(health.undo_count(), 1, "memory keeps A's offer while B runs");
    assert_eq!(
        service_at(dir.path(), HealthServices::default()).undo_count(),
        0,
        "a restart during B offers nothing"
    );
    gate.notify_one();
    finished(&health).await;
    assert_eq!(
        std::fs::read(&file).expect("saved again"),
        saved_a,
        "B had nothing to undo, so the file holds A's offer again"
    );
    assert_eq!(service_at(dir.path(), HealthServices::default()).undo_count(), 1);
}

#[tokio::test]
async fn a_run_that_panics_leaves_the_saved_offer_on_what_memory_holds() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let file = dir.path().join(UNDO_FILE);
    let health = service_at(dir.path(), HealthServices::default());
    answer_applied(&health);
    fixed(&health, vec![FixStep::remove_copy("a", "A")]).await;
    let saved_a = std::fs::read(&file).expect("A's offer is saved");
    health.configure(|seams| {
        seams.send = Some(Arc::new(|step: FixStep, _user: String| {
            async move {
                if step.id == "b" {
                    panic!("the step panics");
                }
                Ok(FixAnswer::new("applied", None))
            }
            .boxed()
        }));
    });

    let run = fixed(&health, vec![FixStep::remove_copy("b", "B")]).await;

    assert_eq!(run.progress().state, "failed");
    assert_eq!(std::fs::read(&file).expect("saved again"), saved_a);
    assert_eq!(
        service_at(dir.path(), HealthServices::default()).undo_count(),
        1,
        "a restart still offers A's undo"
    );
}

/// A music folder with its trash, the action history, the edit journal and the edit service over
/// them, as the app wires them. With `navidrome`, the resolver asks that stand-in Navidrome.
struct Edits {
    root: PathBuf,
    music: String,
    quarantine: Arc<LibraryActionQuarantine>,
    actions: Arc<LibraryActionJournal>,
    tags: Arc<TagEditJournal>,
    edits: Arc<LibraryEditService>,
    _dir: tempfile::TempDir,
}

impl Edits {
    fn new(navidrome: Option<&MockServer>) -> Edits {
        let dir = tempfile::tempdir().expect("a temp dir");
        let root = dir.path().join("music");
        std::fs::create_dir_all(&root).expect("the music folder");
        let music = slash_root(&root);
        let settings = store(AppSettings {
            library_actions: LibraryActionSettings {
                enabled: true,
                dry_run: false,
                allowed_users: vec!["alice".into()],
                keep_replaced_originals: true,
                quarantine_retention_days: 30,
                ..Default::default()
            },
            subsonic: SubsonicSettings {
                url: navidrome.map(MockServer::uri),
                admin_username: Some("admin".into()),
                admin_password: Some("secret".into()),
                auto_detect_download_path: false,
                ..Default::default()
            },
            ..Default::default()
        });
        settings.set_raw("Library:DownloadPath", Some(&music));
        let http = crate::services::http_client_factory::default_client();
        let resolver = NavidromeLibraryApi::resolver_only(Arc::new(NavidromeSongPathResolver::new(
            NavidromeIdentityService::new(Arc::clone(&settings), http.clone()),
            Arc::new(FakeLocalLibrary::default()),
            http,
            Arc::clone(&settings),
        )));
        let quarantine = Arc::new(LibraryActionQuarantine::new(Arc::clone(&settings)));
        let actions = Arc::new(LibraryActionJournal::new());
        let tags = Arc::new(TagEditJournal::new(None));
        let edits = Arc::new(LibraryEditService::new(
            resolver,
            Arc::clone(&quarantine),
            Arc::clone(&actions),
            Arc::clone(&tags),
            Arc::new(LibraryRescan::new(None)),
            settings,
            LibraryEditServices::default(),
        ));
        Edits {
            root,
            music,
            quarantine,
            actions,
            tags,
            edits,
            _dir: dir,
        }
    }

    /// A file in the library at `relative`; answers its path.
    fn file(&self, relative: &str, bytes: &[u8]) -> String {
        let at = self.root.join(relative);
        std::fs::create_dir_all(at.parent().expect("a folder")).expect("the folder");
        std::fs::write(&at, bytes).expect("written");
        slash_root(&at)
    }

    /// A song alice removed: its file in the trash with its note, and the removal in the history.
    fn removed(&self, id: &str) {
        let original = self.file(&format!("Daft Punk/{id}.flac"), &flac());
        let size = std::fs::metadata(&original).expect("there").len() as i64;
        let moved = self.quarantine.move_file(
            &song(id, &original, size),
            &self.music,
            LibraryAction::Delete,
            "alice",
        );
        assert!(moved.moved, "{:?}", moved.error);
        self.actions.record(LibraryActionEntry {
            key: LibraryActionJournal::make_key(LibraryAction::Delete, id, "1:2"),
            action: LibraryAction::Delete,
            navidrome_id: id.into(),
            username: "alice".into(),
            title: "Digital Love".into(),
            artist: "Daft Punk".into(),
            album: "Discovery".into(),
            source_path: Some(original),
            quarantine_path: moved.quarantine_path,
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
    }
}

fn song(id: &str, path: &str, size: i64) -> ResolvedSongFile {
    ResolvedSongFile {
        navidrome_id: id.into(),
        absolute_path: path.into(),
        size_bytes: size,
        title: "Digital Love".into(),
        artist: "Daft Punk".into(),
        album: "Discovery".into(),
        suffix: Path::new(path)
            .extension()
            .map(|extension| extension.to_string_lossy().into_owned())
            .unwrap_or_default(),
        duration_seconds: Some(298),
        source: PathSource::NativeApi,
        album_artist: None,
        raw_path: None,
        library_id: None,
    }
}

#[tokio::test]
async fn a_saved_restore_step_runs_only_while_its_song_is_in_the_trash() {
    let rig = Edits::new(None);
    rig.removed("nd-kept");
    let dir = tempfile::tempdir().expect("a temp dir");
    let steps = vec![
        FixStep::new(fix_actions::RESTORE, "nd-gone", "Gone"),
        FixStep::new(fix_actions::RESTORE, "nd-kept", "Kept"),
    ];
    save_offer(&dir.path().join(UNDO_FILE), Some(&offer("run-a", steps))).expect("saved");
    let health = service_at(
        dir.path(),
        HealthServices {
            edits: Some(Arc::clone(&rig.edits)),
            ..Default::default()
        },
    );
    let sent = answer_applied(&health);

    assert!(health.app_start_undo("winters").is_none());
    let run = finished(&health).await;

    assert_eq!(
        *sent.lock(),
        [FixStep::new(fix_actions::RESTORE, "nd-kept", "Kept")],
        "only the song still in the trash is put back"
    );
    let outcome = run.progress().outcome.expect("an outcome");
    assert_eq!(
        outcome.unchanged,
        [FixStep::new(fix_actions::RESTORE, "nd-gone", "Gone")]
    );
    assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
}

#[tokio::test]
async fn a_saved_undo_step_runs_only_while_the_runs_edit_is_the_newest_not_undone() {
    let rig = Edits::new(None);
    let edit = |song: &str, run: Option<&str>| TagEditEntry {
        id: uuid::Uuid::new_v4().simple().to_string(),
        navidrome_id: song.into(),
        kind: tag_edit_kinds::RETAG.into(),
        at_utc: Utc::now(),
        run_id: run.map(str::to_string),
        ..TagEditEntry::default()
    };
    // nd-1: an older edit, then the run's, which an app has undone since.
    rig.tags.record(edit("nd-1", None), false);
    let undone = edit("nd-1", Some("run-a"));
    let undone_id = undone.id.clone();
    rig.tags.record(undone, false);
    rig.tags.mark_undone(&undone_id, false);
    // nd-2: an older edit, then the run's, still the newest.
    rig.tags.record(edit("nd-2", None), false);
    rig.tags.record(edit("nd-2", Some("run-a")), false);
    let dir = tempfile::tempdir().expect("a temp dir");
    let steps = vec![
        FixStep::new(fix_actions::UNDO, "nd-1", "One"),
        FixStep::new(fix_actions::UNDO, "nd-2", "Two"),
    ];
    save_offer(&dir.path().join(UNDO_FILE), Some(&offer("run-a", steps))).expect("saved");
    let health = service_at(
        dir.path(),
        HealthServices {
            edits: Some(Arc::clone(&rig.edits)),
            ..Default::default()
        },
    );
    let sent = answer_applied(&health);

    assert!(health.app_start_undo("winters").is_none());
    let run = finished(&health).await;

    assert_eq!(
        *sent.lock(),
        [FixStep::new(fix_actions::UNDO, "nd-2", "Two")],
        "the edit before the run's is never undone for it"
    );
    let outcome = run.progress().outcome.expect("an outcome");
    assert_eq!(
        outcome.unchanged,
        [FixStep::new(fix_actions::UNDO, "nd-1", "One")]
    );
}

/// Navidrome's admin sign-in, for a resolver that asks the stand-in.
async fn signed_in(navidrome: &MockServer) {
    Mock::given(path("/auth/login"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"{"token":"jwt","isAdmin":true,"username":"admin"}"#,
            "application/json",
        ))
        .mount(navidrome)
        .await;
}

/// Navidrome shows the song `id` as the file at `relative` in `music`.
async fn shows(navidrome: &MockServer, id: &str, music: &str, relative: &str) {
    let size = std::fs::metadata(Path::new(music).join(relative))
        .expect("there")
        .len();
    let body = serde_json::json!({
        "id": id, "path": relative, "libraryPath": music, "size": size, "suffix": "mp3",
        "title": "Digital Love", "artist": "Daft Punk", "album": "Discovery", "duration": 2,
    });
    Mock::given(path(format!("/api/song/{id}")))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body.to_string(), "application/json"))
        .mount(navidrome)
        .await;
}

#[tokio::test]
async fn a_runs_tag_edits_carry_the_runs_id() {
    let navidrome = MockServer::builder().start().await;
    let rig = Edits::new(Some(&navidrome));
    rig.file("Daft Punk/edited.mp3", &mp3());
    signed_in(&navidrome).await;
    shows(&navidrome, "nd-1", &rig.music, "Daft Punk/edited.mp3").await;
    let dir = tempfile::tempdir().expect("a temp dir");
    let health = service_at(
        dir.path(),
        HealthServices {
            edits: Some(Arc::clone(&rig.edits)),
            ..Default::default()
        },
    );
    let step = FixStep::retag_with(
        "nd-1",
        "Digital Love",
        &[TagChange::new("title", None, "Digital Love")],
    );

    let policy = crate::services::library::library_action_policy::LibraryActionPolicy::for_run(
        &crate::services::library::library_action_policy::RunCaller::Dashboard(
            crate::controllers::admin::run_caller::DashboardAdmin::for_test("admin"),
        ),
        &LibraryActionSettings::default(),
    );
    assert!(
        health
            .start_fix("Filling in tags", None, vec![step], "admin", policy)
            .is_none()
    );
    let run = finished(&health).await;

    let outcome = run.progress().outcome.expect("an outcome");
    assert_eq!(outcome.done.len(), 1, "{:?}", outcome.failed);
    assert_eq!(
        rig.tags.last("nd-1").and_then(|edit| edit.run_id).as_deref(),
        Some(run.id.as_str())
    );
    assert!(rig.edits.has_undo("nd-1", &run.id));
}

#[tokio::test]
async fn tidy_and_library_actions_share_one_quarantine() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let state = AppState::build(SettingsStore::from_env(
        Vec::new(),
        Some(dir.path().join("settings.json")),
    ));
    let tidy = state
        .tidy_worker
        .quarantine()
        .expect("the tidy follows the trash notes");
    assert!(Arc::ptr_eq(tidy, &state.library_action_quarantine));
    assert!(Arc::ptr_eq(
        state.library_action_executor.quarantine(),
        &state.library_action_quarantine
    ));

    let harness = AppState::for_tests(AppSettings::default());
    let tidy = harness
        .tidy_worker
        .quarantine()
        .expect("the tidy follows the trash notes");
    assert!(Arc::ptr_eq(tidy, &harness.library_action_quarantine));
    assert!(Arc::ptr_eq(
        harness.library_action_executor.quarantine(),
        &harness.library_action_quarantine
    ));
}

#[tokio::test]
async fn a_server_reads_its_saved_offer() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let steps = vec![FixStep::new(fix_actions::RESTORE, "copy", "Copy")];
    save_offer(&dir.path().join(UNDO_FILE), Some(&offer("run-a", steps))).expect("saved");

    let state = AppState::build(SettingsStore::from_env(
        Vec::new(),
        Some(dir.path().join("settings.json")),
    ));

    assert_eq!(state.library_health.undo_count(), 1);
}

#[tokio::test]
async fn a_test_state_never_reads_or_writes_the_saved_offer() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let file = dir.path().join(UNDO_FILE);
    let steps = vec![FixStep::new(fix_actions::RESTORE, "copy", "Copy")];
    save_offer(&file, Some(&offer("run-a", steps))).expect("saved");
    let before = std::fs::read(&file).expect("saved");

    let state = AppState::for_tests_with(
        AppSettings::default(),
        TestServices {
            config_dir: Some(dir.path().to_path_buf()),
            ..Default::default()
        },
    );
    assert_eq!(state.library_health.undo_count(), 0);
    answer_applied(&state.library_health);
    fixed(
        &state.library_health,
        vec![FixStep::remove_copy("other", "Other")],
    )
    .await;

    assert_eq!(
        state.library_health.undo_count(),
        1,
        "the run's own offer stays in memory"
    );
    assert_eq!(std::fs::read(&file).expect("still there"), before);
}

#[tokio::test]
async fn the_start_pass_runs_in_the_staging_sweep_worker_after_the_sweep_with_its_stop_token() {
    let source = include_str!("../../app.rs").replace("\r\n", "\n");
    let at = source
        .find("workers.register(\"KeepMarksStagingSweep\", move |stopping| {")
        .expect("the worker takes its stop token");
    let body = &source[at..];
    let body = &body[..body.find("});").expect("the worker's end")];
    let sweep = body
        .find("keep.sweep_staging().await;")
        .expect("the staging sweep");
    let pass = body
        .find("keep.start_pass(stopping).await;")
        .expect("the start pass gets the stop token");
    assert!(sweep < pass, "the staging leftovers go before the start pass");
    assert_eq!(
        source.matches("\"KeepMarksStagingSweep\"").count(),
        1,
        "registered in one place"
    );

    let dir = tempfile::tempdir().expect("a temp dir");
    let state = AppState::build(SettingsStore::from_env(
        Vec::new(),
        Some(dir.path().join("settings.json")),
    ));
    assert!(
        state
            .workers
            .status()
            .iter()
            .any(|w| w.name == "KeepMarksStagingSweep")
    );
    let harness = AppState::for_tests(AppSettings::default());
    assert!(
        !harness
            .workers
            .status()
            .iter()
            .any(|w| w.name == "KeepMarksStagingSweep")
    );
}
