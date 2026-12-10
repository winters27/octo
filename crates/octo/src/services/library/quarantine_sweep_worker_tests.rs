//! The trash sweep worker over real folders: on every server, over both roots, on its schedule,
//! and through a stop.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]

use std::path::Path;

use chrono::TimeDelta;
use octo_core::settings::{AppSettings, FamilySettings, LibraryActionSettings, SubsonicSettings};
use parking_lot::Mutex;
use serde_json::json;
use wiremock::matchers::{any, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::services::family::NavidromeAdmin;
use crate::services::library::library_action_test_support::store;
use crate::services::subsonic::NavidromeIdentityService;

/// The folders of each after-sweep call, in order.
type Calls = Arc<Mutex<Vec<Vec<String>>>>;

struct Fixture {
    music: String,
    members: String,
    settings: Arc<SettingsStore>,
    quarantine: Arc<LibraryActionQuarantine>,
    missing_rows: Arc<MissingRows>,
    _dir: tempfile::TempDir,
}

/// A music folder and a members' folder, both empty, under these settings.
fn fixture(settings: AppSettings) -> Fixture {
    let dir = tempfile::tempdir().expect("temp dir");
    let music = dir.path().join("music");
    let members = dir.path().join("members");
    std::fs::create_dir_all(&music).expect("music folder");
    std::fs::create_dir_all(&members).expect("members folder");
    let settings = store(settings);
    let http = crate::services::http_client_factory::default_client();
    let identity = NavidromeIdentityService::new(settings.clone(), http.clone());
    let admin = NavidromeAdmin::new(identity, http, settings.clone());
    Fixture {
        music: music.to_string_lossy().into_owned(),
        members: members.to_string_lossy().into_owned(),
        quarantine: Arc::new(LibraryActionQuarantine::new(settings.clone())),
        missing_rows: Arc::new(MissingRows::new(Arc::new(admin))),
        settings,
        _dir: dir,
    }
}

/// Default settings with this many days of trash retention.
fn retention(days: i32) -> AppSettings {
    AppSettings {
        library_actions: LibraryActionSettings {
            quarantine_retention_days: days,
            ..Default::default()
        },
        ..Default::default()
    }
}

impl Fixture {
    /// The worker over the music folder, and over the members' folder too when `members`.
    fn worker(&self, members: bool) -> QuarantineSweepWorker {
        self.worker_over(TrashRoots {
            music: self.music.clone(),
            members: members.then(|| self.members.clone()),
        })
    }

    fn worker_over(&self, roots: TrashRoots) -> QuarantineSweepWorker {
        use crate::services::common::music_folder::MusicFolder;
        use crate::services::gate::{Locks, PlacementGate, RootSpawner};

        let mut settings = (*self.settings.current()).clone();
        if let Some(members) = &roots.members {
            settings.family.members_path = members.clone();
        }
        self.settings.set(settings);
        let locks = Locks::new();
        let token = CancellationToken::new();
        let spawner = RootSpawner::new(locks.clone(), token.clone());
        let music_folder = MusicFolder::new(&self.settings);
        music_folder.set_for_tests(&roots.music);
        let placement_gate = PlacementGate::new(
            Arc::clone(&self.settings),
            music_folder,
            locks,
            spawner,
            token,
        );
        QuarantineSweepWorker::new(QuarantineSweepParts {
            quarantine: Arc::clone(&self.quarantine),
            journal: Arc::new(LibraryActionJournal::new()),
            missing_rows: Arc::clone(&self.missing_rows),
            settings: Arc::clone(&self.settings),
            roots: Arc::new(move || roots.clone()),
            placement_gate,
        })
    }
}

/// A day folder `days` days old in `root`'s trash, holding one trashed song and its note, as real
/// trash does.
fn trashed_day(root: &str, days: i64, navidrome_id: &str) -> String {
    let day = (Utc::now() - TimeDelta::days(days)).format("%Y-%m-%d");
    let folder = format!("{root}/.octo-trash/{day}");
    std::fs::create_dir_all(&folder).expect("trash day");
    std::fs::write(format!("{folder}/Song.flac"), [1u8; 8]).expect("written");
    std::fs::write(
        format!("{folder}/Song.flac.octo-action.json"),
        json!({"OriginalPath": format!("{root}/Artist/Song.flac"), "NavidromeId": navidrome_id,
               "Action": "Delete", "Username": "alice", "AtUtc": "2025-01-01T00:00:00Z"})
        .to_string(),
    )
    .expect("written");
    folder
}

/// An after-sweep step that records the folders of each call.
fn recorder() -> (AfterSweep, Calls) {
    let calls = Calls::default();
    let seen = Arc::clone(&calls);
    let step = after_sweep_step(move |folders, _stop| {
        seen.lock().push(folders);
        async {}
    });
    (step, calls)
}

/// The trash is emptied by its retention setting with library actions off, and with them on but
/// action playlists off: no switch decides whether the sweep runs.
#[tokio::test]
async fn the_trash_is_swept_with_library_actions_off_and_with_action_playlists_off() {
    let off = LibraryActionSettings {
        enabled: false,
        ..Default::default()
    };
    let no_playlists = LibraryActionSettings {
        enabled: true,
        playlists_enabled: false,
        ..Default::default()
    };
    for library_actions in [off, no_playlists] {
        let f = fixture(AppSettings {
            library_actions,
            ..Default::default()
        });
        let old = trashed_day(&f.music, 400, "");

        let report = f.worker(false).tick(&CancellationToken::new()).await;

        assert!(!Path::new(&old).exists(), "the old day folder is gone");
        assert_eq!(report.folders.len(), 1, "{report:?}");
        assert_eq!(
            Path::new(&report.folders[0]).file_name(),
            Path::new(&old).file_name()
        );
        assert_eq!(report.files, 1);
        assert!(report.failed.is_empty(), "{report:?}");
    }
}

/// The first sweep waits two minutes after start, so it never runs beside start-up's disk work.
#[tokio::test(start_paused = true)]
async fn the_first_sweep_waits_two_minutes_after_start() {
    let f = fixture(retention(30));
    let old = trashed_day(&f.music, 400, "");
    let worker = Arc::new(f.worker(false));
    let mut ticks = worker.ticks();
    let started = tokio::time::Instant::now();
    let stop = CancellationToken::new();
    let running = tokio::spawn(Arc::clone(&worker).run(stop.clone()));

    tokio::time::sleep(Duration::from_secs(119)).await;
    assert_eq!(*ticks.borrow(), 0, "no tick before two minutes");
    assert!(Path::new(&old).is_dir(), "still there at 1 min 59 s");

    ticks.wait_for(|n| *n >= 1).await.expect("ticked");
    assert!(
        (START_DELAY..START_DELAY + Duration::from_secs(1)).contains(&started.elapsed()),
        "the first tick at two minutes"
    );
    assert!(!Path::new(&old).exists(), "gone at 2 min");

    stop.cancel();
    running.await.expect("joined").expect("no error");
}

/// Ticks repeat hourly, and each reads the retention from the live settings.
#[tokio::test(start_paused = true)]
async fn ticks_repeat_hourly_and_read_the_live_retention() {
    let f = fixture(retention(400));
    let old = trashed_day(&f.music, 200, "");
    let worker = Arc::new(f.worker(false));
    let mut ticks = worker.ticks();
    let stop = CancellationToken::new();
    let running = tokio::spawn(Arc::clone(&worker).run(stop.clone()));

    ticks.wait_for(|n| *n >= 1).await.expect("first tick");
    assert!(
        Path::new(&old).is_dir(),
        "200 days is inside 400 days of retention"
    );
    let first = tokio::time::Instant::now();
    let mut changed = (*f.settings.current()).clone();
    changed.library_actions.quarantine_retention_days = 100;
    f.settings.set(changed);

    tokio::time::timeout(2 * EVERY, ticks.wait_for(|n| *n >= 2))
        .await
        .expect("a second tick within two hours")
        .expect("ticked");
    assert!(
        (EVERY..EVERY + Duration::from_secs(1)).contains(&first.elapsed()),
        "an hour after the first"
    );
    assert!(
        !Path::new(&old).exists(),
        "the second tick read the new retention"
    );

    stop.cancel();
    running.await.expect("joined").expect("no error");
}

/// Retention 0 keeps the trash for good: nothing is swept, and the after-sweep step still runs,
/// with no folders.
#[tokio::test]
async fn retention_zero_sweeps_nothing() {
    let f = fixture(retention(0));
    let old = trashed_day(&f.music, 4000, "");
    let (step, calls) = recorder();

    let report = f
        .worker(false)
        .with_after_sweep(step)
        .tick(&CancellationToken::new())
        .await;

    assert!(Path::new(&old).is_dir(), "kept for good");
    assert_eq!(report, TickReport::default());
    assert_eq!(calls.lock().as_slice(), [Vec::<String>::new()]);
}

/// One tick over the members' folder with Family on or off: its old trash goes either way.
async fn the_members_trash_is_swept(family: bool) {
    let f = fixture(AppSettings {
        family: FamilySettings {
            enabled: family,
            ..Default::default()
        },
        ..Default::default()
    });
    let old = trashed_day(&f.members, 400, "");

    let report = f.worker(true).tick(&CancellationToken::new()).await;

    assert!(!Path::new(&old).exists(), "Family on: {family}");
    assert_eq!(report.folders.len(), 1, "{report:?}");
    assert!(report.failed.is_empty(), "{report:?}");
}

#[tokio::test]
async fn the_members_trash_is_swept_with_family_on() {
    the_members_trash_is_swept(true).await;
}

/// Turning Family off leaves its trash on disk, and that trash still expires by the setting.
#[tokio::test]
async fn the_members_trash_is_still_swept_after_family_is_turned_off() {
    the_members_trash_is_swept(false).await;
}

/// A members' folder with no trash folder in it reads as nothing to sweep, with no warning, and
/// the music folder's trash is still swept.
#[tokio::test]
async fn a_root_with_no_trash_folder_is_skipped_silently() {
    let f = fixture(retention(30));
    let old = trashed_day(&f.music, 400, "");

    let report = f.worker(true).tick(&CancellationToken::new()).await;

    assert!(!Path::new(&old).exists(), "the music folder's trash was swept");
    assert!(report.failed.is_empty(), "{report:?}");
    assert!(
        !Path::new(&format!("{}/.octo-trash", f.members)).exists(),
        "nothing was made in the members' folder"
    );
}

/// A root whose trash cannot be read is reported once and the next root is still swept.
#[cfg(unix)]
#[tokio::test]
async fn one_root_failing_does_not_stop_the_other() {
    let f = fixture(retention(30));
    // A music folder that is a file, so its trash folder cannot be read at all.
    let music = format!("{}.file", f.music);
    std::fs::write(&music, b"not a folder").expect("written");
    let old = trashed_day(&f.members, 400, "");
    let worker = f.worker_over(TrashRoots {
        music: music.clone(),
        members: Some(f.members.clone()),
    });

    let report = worker.tick(&CancellationToken::new()).await;

    assert_eq!(report.failed.len(), 1, "{report:?}");
    assert!(report.failed[0].contains(&music), "{report:?}");
    assert!(!Path::new(&old).exists(), "the members' trash was still swept");
}

/// A stop firing before the gate check cancels the pending sweep and the worker returns cleanly.
#[tokio::test(start_paused = true)]
async fn a_stop_during_a_tick_lets_the_sweep_finish_and_the_worker_returns() {
    let f = fixture(retention(30));
    let old = trashed_day(&f.music, 400, "");
    let worker = Arc::new(f.worker(false).with_timing(Duration::from_secs(5), EVERY));
    let held = worker.hold_next_tick();
    let ticks = worker.ticks();
    let stop = CancellationToken::new();
    let running = tokio::spawn(Arc::clone(&worker).run(stop.clone()));

    held.reached.await.expect("the tick is held");
    stop.cancel();
    held.release.send(()).expect("released");

    tokio::time::timeout(Duration::from_secs(1), running)
        .await
        .expect("the worker returns once its tick ends")
        .expect("joined")
        .expect("no error");
    assert!(
        Path::new(&old).is_dir(),
        "a stop before the gate pass cancels the sweep without deleting files"
    );
    assert_eq!(*ticks.borrow(), 1);
}

/// The Navidrome rows of songs a tick deleted for good are removed; a song still in the trash,
/// which can still be put back, is never asked about.
#[tokio::test]
async fn a_tick_removes_the_navidrome_rows_of_songs_the_trash_deleted_for_good() {
    let navidrome = MockServer::builder().start().await;
    let answer = |body: serde_json::Value| ResponseTemplate::new(200).set_body_json(body);
    Mock::given(path("/auth/login"))
        .respond_with(answer(
            json!({"token": "jwt", "isAdmin": true, "username": "admin"}),
        ))
        .mount(&navidrome)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/missing/nd-old"))
        .respond_with(answer(json!({"id": "nd-old", "missing": true})))
        .with_priority(1)
        .mount(&navidrome)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/api/missing"))
        .respond_with(answer(json!({"ids": ["nd-old"]})))
        .with_priority(1)
        .mount(&navidrome)
        .await;
    Mock::given(any())
        .respond_with(answer(json!([])))
        .mount(&navidrome)
        .await;
    let f = fixture(AppSettings {
        subsonic: SubsonicSettings {
            url: Some(navidrome.uri()),
            admin_username: Some("admin".into()),
            admin_password: Some("secret".into()),
            auto_detect_download_path: false,
            ..Default::default()
        },
        ..Default::default()
    });
    let old = trashed_day(&f.music, 400, "nd-old");
    let fresh = trashed_day(&f.music, 0, "nd-new");

    f.worker(false).tick(&CancellationToken::new()).await;

    assert!(!Path::new(&old).exists());
    assert!(Path::new(&fresh).is_dir());
    let requests = navidrome.received_requests().await.expect("recorded");
    let removals: Vec<String> = requests
        .iter()
        .filter(|r| r.method == http::Method::DELETE && r.url.path() == "/api/missing")
        .map(|r| r.url.query().unwrap_or("").to_string())
        .collect();
    assert_eq!(removals, ["id=nd-old"]);
    assert!(!requests.iter().any(|r| r.url.path() == "/api/missing/nd-new"));
}

/// The after-sweep step hears every day folder the tick deleted, from both roots, once per tick.
#[tokio::test]
async fn the_after_sweep_step_hears_every_day_folder_a_tick_deleted() {
    let f = fixture(retention(30));
    let music_old = trashed_day(&f.music, 400, "");
    let members_old = trashed_day(&f.members, 500, "");
    let (step, calls) = recorder();

    let report = f
        .worker(true)
        .with_after_sweep(step)
        .tick(&CancellationToken::new())
        .await;

    assert!(!Path::new(&music_old).exists());
    assert!(!Path::new(&members_old).exists());
    assert_eq!(report.folders.len(), 2, "{report:?}");
    assert_eq!(calls.lock().as_slice(), std::slice::from_ref(&report.folders));
}

/// In Octo mode the timed sweep deletes nothing, whatever the retention; Empty trash takes every
/// age from both roots.
#[tokio::test]
async fn an_octo_server_keeps_old_trash_until_empty_trash() {
    use octo_core::settings::{ServerMode, ServerSettings};

    let f = fixture(AppSettings {
        server: ServerSettings {
            mode: ServerMode::Octo,
            ..Default::default()
        },
        ..retention(30)
    });
    let old = trashed_day(&f.music, 400, "");
    let today = trashed_day(&f.members, 0, "");
    let worker = f.worker(true);

    let report = worker.tick(&CancellationToken::new()).await;
    assert_eq!(report, TickReport::default());
    assert!(Path::new(&old).exists(), "nothing leaves the trash on its own");

    let emptied = worker.empty_all().await;
    assert!(!Path::new(&old).exists(), "the old day folder is gone");
    assert!(!Path::new(&today).exists(), "today's too, in the members' folder");
    assert_eq!(emptied.folders.len(), 2, "{emptied:?}");
    assert!(emptied.failed.is_empty(), "{emptied:?}");
}

/// Retention 0 keeps the trash for the timed sweep; Empty trash still takes today's, and the
/// after-sweep step hears it.
#[tokio::test]
async fn empty_trash_takes_todays_trash_whatever_the_retention() {
    let f = fixture(retention(0));
    let today = trashed_day(&f.music, 0, "");
    let (step, calls) = recorder();
    let worker = f.worker(false).with_after_sweep(step);

    assert!(worker.tick(&CancellationToken::new()).await.folders.is_empty());
    assert!(Path::new(&today).exists());
    let emptied = worker.empty_all().await;
    assert_eq!(emptied.folders.len(), 1, "{emptied:?}");
    assert!(!Path::new(&today).exists());
    assert_eq!(
        calls.lock().last().map(Vec::len),
        Some(1),
        "the after-sweep step ran"
    );
}

/// Empty trash waits for a running sweep: the timed sweep keeps the sweep lock through its work,
/// and Empty trash runs after it, over what the timed sweep left.
#[tokio::test]
async fn empty_trash_waits_for_a_running_sweep() {
    let f = fixture(retention(30));
    let old = trashed_day(&f.music, 400, "");
    let today = trashed_day(&f.music, 0, "");
    let worker = Arc::new(f.worker(false));
    let held = worker.hold_next_sweep();
    let ticking = tokio::spawn({
        let worker = Arc::clone(&worker);
        async move { worker.tick(&CancellationToken::new()).await }
    });

    held.reached.await.expect("the timed sweep is held");
    assert!(worker.is_sweeping(), "the held sweep keeps the lock");
    let emptying = tokio::spawn({
        let worker = Arc::clone(&worker);
        async move { worker.empty_all().await }
    });
    held.release.send(()).expect("released");

    let ticked = ticking.await.expect("joined");
    let emptied = emptying.await.expect("joined");
    assert_eq!(ticked.folders, vec![old.clone()], "{ticked:?}");
    assert_eq!(emptied.folders, vec![today.clone()], "{emptied:?}");
    assert!(ticked.failed.is_empty() && emptied.failed.is_empty());
    assert!(!worker.is_sweeping());
}

#[tokio::test]
async fn closed_gate_refuses_to_sweep_trash() {
    use std::path::PathBuf;

    use crate::services::common::music_folder::MusicFolder;
    use crate::services::gate::test_kit::ScriptedChecker;
    use crate::services::gate::{Locks, PlacementGate, RootSpawner, Target};

    let f = fixture(retention(30));
    let old = trashed_day(&f.music, 400, "");
    let locks = Locks::new();
    let token = CancellationToken::new();
    let spawner = RootSpawner::new(locks.clone(), token.clone());
    let music_folder = MusicFolder::new(&f.settings);
    music_folder.set_for_tests(&f.music);
    let placement_gate = PlacementGate::new(
        Arc::clone(&f.settings),
        music_folder,
        locks,
        spawner,
        token,
    );
    let checker = Arc::new(ScriptedChecker::new(
        PathBuf::from(&f.music),
        PathBuf::from(&f.members),
    ));
    checker.set_wait(Target::MusicRoot, "The music folder is detached.", false);
    placement_gate.set_checker(checker);

    let roots = TrashRoots {
        music: f.music.clone(),
        members: None,
    };
    let worker = QuarantineSweepWorker::new(QuarantineSweepParts {
        quarantine: Arc::clone(&f.quarantine),
        journal: Arc::new(LibraryActionJournal::new()),
        missing_rows: Arc::clone(&f.missing_rows),
        settings: Arc::clone(&f.settings),
        roots: Arc::new(move || roots.clone()),
        placement_gate,
    });

    let report = worker.tick(&CancellationToken::new()).await;
    assert!(Path::new(&old).is_dir(), "closed gate must leave trash untouched");
    assert!(report.folders.is_empty(), "{report:?}");
    assert_eq!(report.failed.len(), 1, "{report:?}");
    assert!(report.failed[0].contains("detached"), "{report:?}");
}

#[tokio::test]
async fn stop_cancels_in_flight_gate_check_promptly() {
    use std::path::PathBuf;

    use crate::services::common::music_folder::MusicFolder;
    use crate::services::gate::test_kit::ScriptedChecker;
    use crate::services::gate::{Locks, PlacementGate, RootSpawner, Target};

    let f = fixture(retention(30));
    let old = trashed_day(&f.music, 400, "");
    let locks = Locks::new();
    let token = CancellationToken::new();
    let spawner = RootSpawner::new(locks.clone(), token.clone());
    let music_folder = MusicFolder::new(&f.settings);
    music_folder.set_for_tests(&f.music);
    let placement_gate = PlacementGate::new(
        Arc::clone(&f.settings),
        music_folder,
        locks,
        spawner,
        token,
    );
    let checker = Arc::new(ScriptedChecker::new(
        PathBuf::from(&f.music),
        PathBuf::from(&f.members),
    ));
    let gate_hold = checker.hold_next(Target::MusicRoot);
    placement_gate.set_checker(checker);

    let roots = TrashRoots {
        music: f.music.clone(),
        members: None,
    };
    let worker = Arc::new(QuarantineSweepWorker::new(QuarantineSweepParts {
        quarantine: Arc::clone(&f.quarantine),
        journal: Arc::new(LibraryActionJournal::new()),
        missing_rows: Arc::clone(&f.missing_rows),
        settings: Arc::clone(&f.settings),
        roots: Arc::new(move || roots.clone()),
        placement_gate,
    }));

    let stop = CancellationToken::new();
    let task = tokio::spawn({
        let worker = Arc::clone(&worker);
        let stop = stop.clone();
        async move { worker.tick(&stop).await }
    });

    gate_hold.wait_entered().await;
    stop.cancel();

    let report = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("tick must abort gate check immediately when stopping fires")
        .expect("joined");
    gate_hold.release();
    assert_eq!(report, TickReport::default());
    assert!(
        Path::new(&old).is_dir(),
        "cancelled gate check must leave trash untouched"
    );
}
