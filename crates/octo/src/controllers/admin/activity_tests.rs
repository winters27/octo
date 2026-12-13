//! The dashboard's progress toasts read every job through one shape. Each job's running, just
//! finished and long finished states, and the gaps a page used to miss (a run accepted but not
//! yet Running, a rescan slskd has not started yet). Then the views of Find songs, the Sharing
//! card, the imports and Library health, and the endpoint itself.

use axum::http::{Method, StatusCode};
use chrono::{DateTime, TimeDelta, TimeZone, Utc};
use octo_core::lyrics::{LyricsLibraryMode, LyricsLibraryRun, LyricsLibraryStatus};
use octo_core::settings::AppSettings;

use super::*;
use crate::app::AppState;
use crate::controllers::admin::test_app::{app, send};
use crate::services::common::acquisition_tracker::{AcquisitionSnapshot, AcquisitionState};
use crate::services::cover_art::{CoverUpgradeMode, CoverUpgradeRun, CoverUpgradeStatus};
use crate::services::library::duplicate_scan_worker::DuplicateScanResult;
use crate::services::library::upgrade_queue::{UpgradeJob, UpgradeStates};
use crate::services::metadata::genre_backfill_state::{GenreBackfillRun, GenreBackfillStatus};

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 10, 5, 12, 0, 0).unwrap()
}

#[test]
fn genre_accepted_but_not_running_is_running() {
    let old = GenreBackfillRun {
        run_id: "old".into(),
        status: GenreBackfillStatus::Completed,
        finished_utc: Some(now() - TimeDelta::hours(3)),
        ..Default::default()
    };
    let item = genre(&old, true, now()).expect("an item");
    assert_eq!(item.state, "running");
    assert_eq!(item.page, "tags");
    assert_eq!(item.detail.as_deref(), Some("Reading your library"));
}

#[test]
fn genre_running_counts_songs() {
    let run = GenreBackfillRun {
        run_id: "r1".into(),
        status: GenreBackfillStatus::Running,
        dry_run: false,
        processed: 120,
        total: 840,
        changed: 7,
        ..Default::default()
    };
    let item = genre(&run, false, now()).expect("an item");
    assert_eq!(
        (item.id.as_str(), item.state, item.done, item.total, item.unit),
        ("genre:r1", "running", Some(120), Some(840), Some("songs"))
    );
    assert_eq!(item.title, "Re-tagging genres");
    assert_eq!(item.detail.as_deref(), Some("7 changed so far"));
}

#[test]
fn genre_just_finished_says_how_it_ended_long_finished_is_gone() {
    let done = GenreBackfillRun {
        run_id: "r1".into(),
        status: GenreBackfillStatus::Completed,
        dry_run: true,
        changed: 42,
        finished_utc: Some(now() - TimeDelta::seconds(20)),
        ..Default::default()
    };
    let item = genre(&done, false, now()).expect("an item");
    assert_eq!(
        (item.state, item.detail.as_deref()),
        ("done", Some("42 songs would change"))
    );

    let failed = GenreBackfillRun {
        run_id: "r2".into(),
        status: GenreBackfillStatus::Failed,
        reason: Some("The music folder is read-only.".into()),
        finished_utc: Some(now() - TimeDelta::seconds(5)),
        ..Default::default()
    };
    let item = genre(&failed, false, now()).expect("an item");
    assert_eq!(
        (item.state, item.error.as_deref()),
        ("failed", Some("The music folder is read-only."))
    );

    let cancelled = GenreBackfillRun {
        run_id: "r3".into(),
        status: GenreBackfillStatus::Cancelled,
        finished_utc: Some(now() - TimeDelta::seconds(5)),
        ..Default::default()
    };
    assert_eq!(genre(&cancelled, false, now()).expect("an item").state, "stopped");

    let stale = GenreBackfillRun {
        run_id: "r4".into(),
        status: GenreBackfillStatus::Completed,
        finished_utc: Some(now() - RECENT_WINDOW - TimeDelta::seconds(1)),
        ..Default::default()
    };
    assert_eq!(genre(&stale, false, now()), None);
    assert_eq!(genre(&GenreBackfillRun::default(), false, now()), None);
}

#[test]
fn covers_counts_albums_when_looking_up_folders_when_scanning() {
    let scan = CoverUpgradeRun {
        run_id: "c1".into(),
        status: CoverUpgradeStatus::Running,
        mode: CoverUpgradeMode::Scan,
        processed: 30,
        total: 400,
        ..Default::default()
    };
    let s = covers(&scan, true, now()).expect("an item");
    assert_eq!(
        (s.title.as_str(), s.done, s.total, s.unit),
        ("Looking for soft covers", Some(30), Some(400), Some("folders"))
    );

    let apply = CoverUpgradeRun {
        run_id: "c2".into(),
        status: CoverUpgradeStatus::Running,
        mode: CoverUpgradeMode::Apply,
        albums_done: 3,
        albums_total: 12,
        ..Default::default()
    };
    let a = covers(&apply, true, now()).expect("an item");
    assert_eq!(
        (a.title.as_str(), a.done, a.total, a.unit),
        ("Replacing covers", Some(3), Some(12), Some("albums"))
    );

    let finished = CoverUpgradeRun {
        run_id: "c3".into(),
        status: CoverUpgradeStatus::Completed,
        mode: CoverUpgradeMode::Scan,
        soft: 0,
        finished_utc: Some(now() - TimeDelta::seconds(3)),
        ..Default::default()
    };
    assert_eq!(
        covers(&finished, false, now())
            .expect("an item")
            .detail
            .as_deref(),
        Some("Every cover is sharp")
    );

    let starting = CoverUpgradeRun {
        status: CoverUpgradeStatus::Completed,
        finished_utc: Some(now() - TimeDelta::days(1)),
        ..Default::default()
    };
    let item = covers(&starting, true, now()).expect("an item");
    assert_eq!((item.id.as_str(), item.state), ("covers:pending", "running"));
}

#[test]
fn lyrics_running_and_finished() {
    let run = LyricsLibraryRun {
        run_id: "l1".into(),
        status: LyricsLibraryStatus::Running,
        mode: LyricsLibraryMode::Save,
        processed: 5,
        total: 50,
        written: 4,
        ..Default::default()
    };
    let item = lyrics(&run, true, now()).expect("an item");
    assert_eq!(
        (item.title.as_str(), item.state, item.detail.as_deref()),
        ("Saving lyrics", "running", Some("4 written so far"))
    );

    let done = LyricsLibraryRun {
        run_id: "l1".into(),
        status: LyricsLibraryStatus::Completed,
        mode: LyricsLibraryMode::Save,
        written: 41,
        finished_utc: Some(now() - TimeDelta::seconds(1)),
        ..Default::default()
    };
    assert_eq!(
        lyrics(&done, false, now()).expect("an item").detail.as_deref(),
        Some("41 songs got lyrics")
    );
}

#[test]
fn upgrades_one_item_for_the_queue() {
    let jobs = [
        UpgradeJob {
            title: Some("505".into()),
            artist: Some("Arctic Monkeys".into()),
            state: UpgradeStates::WORKING.into(),
            queued_utc: now() - TimeDelta::minutes(2),
            started_utc: Some(now() - TimeDelta::minutes(1)),
            updated_utc: now(),
            ..Default::default()
        },
        UpgradeJob {
            title: Some("Fluorescent Adolescent".into()),
            artist: Some("Arctic Monkeys".into()),
            state: UpgradeStates::QUEUED.into(),
            queued_utc: now() - TimeDelta::minutes(2),
            updated_utc: now(),
            ..Default::default()
        },
    ];
    let item = upgrades(&jobs, now()).expect("an item");
    assert_eq!((item.id.as_str(), item.state), ("upgrades", "running"));
    assert_eq!(
        item.detail.as_deref(),
        Some("Arctic Monkeys · 505, 1 more waiting")
    );
    // The earliest start, or queue time for a job not started yet.
    assert_eq!(item.started_utc, Some(now() - TimeDelta::minutes(2)));

    let ended = [
        UpgradeJob {
            state: UpgradeStates::UPGRADED.into(),
            updated_utc: now() - TimeDelta::seconds(10),
            ..Default::default()
        },
        UpgradeJob {
            state: UpgradeStates::FAILED.into(),
            updated_utc: now() - TimeDelta::seconds(5),
            ..Default::default()
        },
    ];
    let finished = upgrades(&ended, now()).expect("an item");
    assert_eq!(
        (finished.state, finished.detail.as_deref()),
        ("done", Some("1 upgraded, 1 failed"))
    );
    assert_eq!(upgrades(&[], now()), None);
}

fn a(
    title: &str,
    state: AcquisitionState,
    progress: Option<f64>,
    updated: Option<DateTime<Utc>>,
    error: Option<&str>,
) -> AcquisitionSnapshot {
    AcquisitionSnapshot {
        id: format!("id-{title}"),
        provider: "deezer".into(),
        external_id: title.into(),
        artist: Some("Frank Ocean".into()),
        title: Some(title.into()),
        album: Some("Blonde".into()),
        source: Some("Soulseek".into()),
        state,
        progress,
        started_at: now() - TimeDelta::minutes(1),
        updated_at: updated.unwrap_or_else(now),
        error: error.map(str::to_string),
        ..Default::default()
    }
}

#[test]
fn downloads_one_item_while_moving_then_what_landed() {
    let moving = downloads(
        &[
            a("Nights", AcquisitionState::Queued, None, None, None),
            a(
                "Pink + White",
                AcquisitionState::Downloading,
                Some(0.64),
                None,
                None,
            ),
        ],
        now(),
    )
    .expect("an item");
    assert_eq!(
        (moving.id.as_str(), moving.title.as_str(), moving.fraction),
        ("downloads", "Fetching 2 songs", Some(0.64))
    );
    assert_eq!(
        moving.detail.as_deref(),
        Some("Frank Ocean · Pink + White · downloading")
    );

    let one = downloads(
        &[a(
            "Pink + White",
            AcquisitionState::Done,
            None,
            Some(now() - TimeDelta::seconds(4)),
            None,
        )],
        now(),
    )
    .expect("an item");
    assert_eq!(
        (one.state, one.title.as_str(), one.detail.as_deref()),
        ("done", "Added Pink + White", Some("Frank Ocean"))
    );

    let failed = downloads(
        &[a(
            "Nights",
            AcquisitionState::Failed,
            None,
            Some(now() - TimeDelta::seconds(4)),
            Some("No copy that fits was found."),
        )],
        now(),
    )
    .expect("an item");
    assert_eq!(
        (failed.state, failed.error.as_deref()),
        ("failed", Some("No copy that fits was found."))
    );

    assert_eq!(
        downloads(
            &[a(
                "Old",
                AcquisitionState::Done,
                None,
                Some(now() - TimeDelta::hours(1)),
                None
            )],
            now()
        ),
        None
    );
}

fn report(scanning: bool, failed: bool, progress: Option<f64>, files: Option<i64>) -> RescanReport {
    RescanReport {
        scanning,
        scan_progress: progress,
        scan_failed: failed,
        files,
    }
}

#[test]
fn rescan_starting_then_scanning_then_done() {
    let asked = now() - TimeDelta::seconds(3);
    let starting = rescan(&report(false, false, None, None), asked, now());
    assert_eq!(
        (starting.state, starting.detail.as_deref()),
        ("running", Some("Starting"))
    );
    let scanning = rescan(
        &report(true, false, Some(0.4), None),
        now() - TimeDelta::minutes(1),
        now(),
    );
    assert_eq!((scanning.state, scanning.fraction), ("running", Some(0.4)));
    let done = rescan(
        &report(false, false, None, Some(12000)),
        now() - TimeDelta::minutes(2),
        now(),
    );
    assert_eq!(
        (done.state, done.detail.as_deref()),
        ("done", Some("12,000 files shared"))
    );
    assert_eq!(
        rescan(
            &report(false, true, None, None),
            now() - TimeDelta::minutes(2),
            now()
        )
        .state,
        "failed"
    );
}

// ---- The job views and the endpoint ------------------------------------------------------

/// The rescan's id is the request's time in ticks, 100-nanosecond steps since 0001-01-01
/// (`share-rescan:639270...`).
#[test]
fn rescan_id_is_the_request_in_ticks() {
    let asked = Utc.with_ymd_and_hms(2026, 10, 8, 0, 35, 53).unwrap() + TimeDelta::nanoseconds(286_095_900);
    let item = rescan(&report(false, false, None, None), asked, asked);
    assert_eq!(item.id, "share-rescan:639270165532860959");
    assert_eq!(item.started_utc, Some(asked));
}

fn look(state: &str, copies: usize, sources: &[(&str, &str)], updated: DateTime<Utc>) -> FindLook {
    FindLook {
        id: "f1".into(),
        state: state.into(),
        target_title: "Nights".into(),
        copies,
        sources: sources
            .iter()
            .map(|(name, state)| (name.to_string(), state.to_string()))
            .collect(),
        started_at: now() - TimeDelta::seconds(30),
        updated_at: updated,
        error: (state == "failed").then(|| "Soulseek is not answering.".to_string()),
    }
}

#[test]
fn find_running_then_found_then_gone() {
    let asking = find(
        &[look(
            "searching",
            0,
            &[
                ("Soulseek", "searching"),
                ("YouTube", "searching"),
                ("Lidarr", "off"),
            ],
            now(),
        )],
        now(),
    )
    .expect("an item");
    assert_eq!(
        (asking.id.as_str(), asking.title.as_str(), asking.state),
        ("find:f1", "Finding copies of Nights", "running")
    );
    assert_eq!(asking.detail.as_deref(), Some("Asking Soulseek and YouTube"));

    let some = find(
        &[look("searching", 1, &[("Soulseek", "searching")], now())],
        now(),
    )
    .expect("an item");
    assert_eq!(some.detail.as_deref(), Some("1 copy so far"));

    let done = find(&[look("done", 3, &[], now() - TimeDelta::seconds(5))], now()).expect("an item");
    assert_eq!(
        (done.title.as_str(), done.state, done.detail.as_deref()),
        (
            "Looked for copies of Nights",
            "done",
            Some("3 copies found. Pick one on Fetched songs")
        )
    );
    let none = find(&[look("done", 0, &[], now())], now()).expect("an item");
    assert_eq!(none.detail.as_deref(), Some("No copies were found"));

    let failed = find(&[look("failed", 0, &[], now())], now()).expect("an item");
    assert_eq!(
        (failed.state, failed.error.as_deref()),
        ("failed", Some("Soulseek is not answering."))
    );

    assert_eq!(
        find(&[look("done", 3, &[], now() - TimeDelta::minutes(3))], now()),
        None
    );
}

#[test]
fn imports_trickle() {
    let fetching = imports(&ImportsActivity {
        trickle_state: String::new(),
        trickle_downloading: 2,
        trickle_done: 1200,
        trickle_queued: 30,
    });
    assert_eq!(fetching.len(), 1);
    assert_eq!(
        (fetching[0].id.as_str(), fetching[0].detail.as_deref()),
        ("imports:trickle", Some("1,200 done, 30 to go"))
    );
    assert!(imports(&ImportsActivity::default()).is_empty());
}

#[test]
fn health_check_and_runs() {
    let run = HealthActivity {
        id: "h1".into(),
        kind: "lookup".into(),
        label: "Looking up tags".into(),
        total: 10,
        done: 8,
        state: "done".into(),
        started_utc: now() - TimeDelta::minutes(1),
        finished_utc: Some(now() - TimeDelta::seconds(5)),
        current: None,
        found: 6,
        outcome_summary: None,
        error: None,
    };
    let items = health(Some(&run), Some(now() - TimeDelta::seconds(2)), now(), false);
    assert_eq!(
        items[0].detail.as_deref(),
        Some("Reading every song from Navidrome")
    );
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].id, "health:check");
    assert_eq!(
        (items[1].unit, items[1].detail.as_deref()),
        (Some("songs"), Some("Found tags for 6 of 8 songs"))
    );

    let fix = HealthActivity {
        kind: "fix".into(),
        state: "running".into(),
        current: Some("Fixing a title".into()),
        finished_utc: None,
        ..run.clone()
    };
    let items = health(Some(&fix), None, now(), false);
    assert_eq!(
        (items[0].state, items[0].unit, items[0].detail.as_deref()),
        ("running", Some("changes"), Some("Fixing a title"))
    );

    let old = HealthActivity {
        finished_utc: Some(now() - TimeDelta::hours(1)),
        ..run
    };
    assert!(health(Some(&old), None, now(), false).is_empty());
}

#[test]
fn octo_modes_check_reads_its_own_library() {
    let items = health(None, Some(now() - TimeDelta::seconds(2)), now(), true);
    assert_eq!(items.len(), 1);
    assert_eq!(
        (items[0].title.as_str(), items[0].detail.as_deref()),
        ("Checking your library", Some("Reading every song in the library"))
    );
}

#[test]
fn duplicates_running_then_its_result() {
    let starting = duplicates(
        &DuplicateScan {
            requested: true,
            ..Default::default()
        },
        now(),
    )
    .expect("an item");
    assert_eq!(
        (starting.state, starting.detail.as_deref()),
        ("running", Some("Starting"))
    );

    let at = now() - TimeDelta::seconds(30);
    let part = duplicates(
        &DuplicateScan {
            last: Some(DuplicateScanResult {
                at_utc: at,
                tracks: 5000,
                groups: 1200,
                added: 3,
                complete: false,
            }),
            ..Default::default()
        },
        now(),
    )
    .expect("an item");
    assert_eq!(part.id, format!("duplicates:{}", dotnet_ticks(at)));
    assert_eq!(
        part.detail.as_deref(),
        Some("1,200 sets of duplicates, 3 new (part of the library)")
    );
    assert_eq!(duplicates(&DuplicateScan::default(), now()), None);
}

/// The answer's members, nulls written, in a fixed order.
#[test]
fn an_item_keeps_its_wire_shape() {
    let item = ActivityItem::new("covers:c1", "covers", "covers", "Looking for soft covers", "done")
        .counted(3, 3, "folders")
        .detail(Some("3 albums have soft covers".into()))
        .started(Some(now()))
        .finished(Some(now()));
    assert_eq!(
        octo_core::json::to_string(&item),
        r#"{"id":"covers:c1","kind":"covers","page":"covers","title":"Looking for soft covers","state":"done","done":3,"total":3,"unit":"folders","fraction":null,"detail":"3 albums have soft covers","startedUtc":"2026-10-05T12:00:00Z","finishedUtc":"2026-10-05T12:00:00Z","error":null}"#
    );
}

/// With the sign-in off (the test default) a browser with no session is answered, as not signed
/// in; with a session, or the recovery code, the jobs are listed and `signedIn` says so.
#[tokio::test]
async fn the_endpoint_lists_jobs_for_a_signed_in_browser() {
    let state = AppState::for_tests(AppSettings::default());
    let app = app(state.clone());

    let out = send(&app, Method::GET, "/api/admin/activity", &[], None).await;
    assert_eq!(out.status, StatusCode::OK);
    assert_eq!(out.text(), r#"{"items":[],"signedIn":false}"#);

    let token = state.browse_sessions.create("admin");
    let signed = send(
        &app,
        Method::GET,
        "/api/admin/activity",
        &[("X-Octo-Browse-Token", &token)],
        None,
    )
    .await;
    assert_eq!(signed.status, StatusCode::OK, "{}", signed.text());
    assert_eq!(signed.json(), serde_json::json!({"items": [], "signedIn": true}));

    let recovery = state.browse_sessions.create_recovery();
    let signed = send(
        &app,
        Method::GET,
        "/api/admin/activity",
        &[("X-Octo-Browse-Token", &recovery)],
        None,
    )
    .await;
    assert_eq!(signed.json()["signedIn"], true);
}

/// The rescan reads slskd's own scan fields off the Sharing card's report, and an slskd that does
/// not answer reads as a rescan that has not started.
#[test]
fn a_sharing_report_is_read_as_the_rescan_saw_it() {
    use octo_core::soulseek::soulseek_sharing::build;
    use octo_core::soulseek::{PortCheckResult, PortState, ShareControl, ShareSwitchState};

    let app = r#"{"server":{"state":"Connected, LoggedIn","isConnected":true,"isLoggedIn":true},
        "shares":{"scanning":true,"scanPending":false,"faulted":false,"scanProgress":0.25,"directories":13,"files":2438}}"#;
    let report = |app: Option<&str>| {
        build(
            app,
            None,
            None,
            None,
            PortCheckResult::new(PortState::Off, None, None, None),
            ShareSwitchState {
                on: true,
                control: ShareControl::Octo,
                problem: None,
            },
            false,
            now(),
        )
    };
    let scanning = RescanReport::from(&report(Some(app)));
    assert_eq!(
        scanning,
        RescanReport {
            scanning: true,
            scan_progress: Some(0.25),
            scan_failed: false,
            files: Some(2438),
        }
    );
    let away = RescanReport::from(&report(None));
    assert_eq!(away, RescanReport::default());
    let item = rescan(&away, now() - TimeDelta::minutes(1), now());
    assert_eq!((item.state, item.detail), ("done", None));
}

#[test]
fn imports_trickle_waiting_for_music_folder() {
    let waiting = imports(&ImportsActivity {
        trickle_state: trickle_states::WAITING_FOR_MUSIC_FOLDER.to_owned(),
        trickle_downloading: 0,
        trickle_done: 14,
        trickle_queued: 5,
    });
    assert_eq!(waiting.len(), 1);
    assert_eq!(
        (
            waiting[0].id.as_str(),
            waiting[0].state,
            waiting[0].title.as_str(),
            waiting[0].detail.as_deref(),
        ),
        (
            "imports:trickle",
            "waiting",
            "Imports waiting for the music folder",
            Some("14 done, 5 waiting"),
        )
    );

    let none_done = imports(&ImportsActivity {
        trickle_state: trickle_states::WAITING_FOR_MUSIC_FOLDER.to_owned(),
        trickle_downloading: 0,
        trickle_done: 0,
        trickle_queued: 3,
    });
    assert_eq!(none_done[0].detail.as_deref(), Some("3 waiting"));

    let empty = imports(&ImportsActivity {
        trickle_state: trickle_states::WAITING_FOR_MUSIC_FOLDER.to_owned(),
        trickle_downloading: 0,
        trickle_done: 14,
        trickle_queued: 0,
    });
    assert!(empty.is_empty(), "idle trickle shows no toast");
}

#[test]
fn downloads_all_parked_shows_waiting_state_and_note() {
    let mut first = a("Nights", AcquisitionState::Queued, None, None, None);
    first.parked = true;
    first.note = Some("Waiting for the music folder".to_owned());

    let one = downloads(&[first.clone()], now()).expect("waiting download item");
    assert_eq!(one.state, "waiting");
    assert_eq!(one.title, "Waiting to fetch Nights");
    assert_eq!(
        one.detail.as_deref(),
        Some("Frank Ocean · Waiting for the music folder")
    );
    assert_eq!(one.fraction, None);

    let mut second = a("Pink + White", AcquisitionState::Queued, None, None, None);
    second.parked = true;
    second.note = Some("Waiting for the music folder".to_owned());
    let two = downloads(&[first, second], now()).expect("waiting downloads item");
    assert_eq!(two.state, "waiting");
    assert_eq!(two.title, "Waiting to fetch 2 songs");
    assert_eq!(
        two.detail.as_deref(),
        Some("Frank Ocean · Nights · Waiting for the music folder")
    );
}

#[test]
fn parked_activity_counts_targets_and_formats_closed_clock() {
    assert_eq!(parked(&ParkedActivity::default()), None);

    let music = parked(&ParkedActivity {
        music_waiting: 3,
        music_closed_ms: 720_000,
        music_closed: true,
        ..ParkedActivity::default()
    })
    .expect("music parked item");
    assert_eq!(
        (
            music.id.as_str(),
            music.kind,
            music.page,
            music.state,
            music.title.as_str(),
            music.detail.as_deref(),
        ),
        (
            "gate:parked",
            "gate",
            "status",
            "waiting",
            "Waiting for the music folder",
            Some("3 waiting · unavailable for 12 min"),
        )
    );

    let pool = parked(&ParkedActivity {
        pool_waiting: 1,
        pool_closed_ms: 90_000,
        pool_closed: true,
        ..ParkedActivity::default()
    })
    .expect("pool parked item");
    assert_eq!(pool.title, "Waiting for the members folder");
    assert_eq!(pool.detail.as_deref(), Some("1 waiting · unavailable for 1 min"));

    let both = parked(&ParkedActivity {
        music_waiting: 2,
        pool_waiting: 4,
        music_closed_ms: 3_900_000,
        pool_closed_ms: 120_000,
        music_closed: true,
        pool_closed: true,
    })
    .expect("both parked item");
    assert_eq!(both.title, "Waiting for music and members folders");
    assert_eq!(
        both.detail.as_deref(),
        Some("2 on music folder, 4 on members folder · unavailable for 1 h 5 min")
    );
}

#[tokio::test]
async fn parked_25h_keeps_tracker_row_waiting_holds_trickle_and_prefetch_and_clears_after() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use octo_core::common::Clock;
    use octo_core::settings::ImportSettings;
    use parking_lot::Mutex;
    use tokio_util::sync::CancellationToken;

    use crate::app::TestServices;
    use crate::services::common::acquisition_tracker::AcquisitionTracker;
    use crate::services::common::track_acquisition_queue::{ParkResult, ParkStage};
    use crate::services::gate::test_kit::{ScriptedChecker, TestGate};
    use crate::services::gate::{CheckAnswer, GateCancel, Target, TargetChecker};
    use crate::services::imports::import_models::{ImportTrack, import_track_states};
    use crate::services::imports::trickle_queue::TrickleQueue;
    use crate::services::imports::trickle_worker::{OwnedSong, TrickleSeams, TrickleWorker};

    let music = tempfile::tempdir().expect("music");
    let pool = tempfile::tempdir().expect("pool");
    let config = tempfile::tempdir().expect("config");
    let checker = Arc::new(ScriptedChecker::new(
        music.path().to_path_buf(),
        pool.path().to_path_buf(),
    ));
    checker.set_wait(Target::MusicRoot, "Music folder offline.", false);

    let mut settings = AppSettings {
        imports: ImportSettings {
            songs_per_hour: 12,
            ..ImportSettings::default()
        },
        ..AppSettings::default()
    };
    settings.prefetch.enabled = true;
    settings.own_library.enabled = true;

    let state = AppState::for_tests_with(
        settings,
        TestServices {
            config_dir: Some(config.path().to_path_buf()),
            gate_checker: Some(Arc::clone(&checker) as Arc<dyn TargetChecker>),
            ..Default::default()
        },
    );

    // 1. Injected tracker clock starts at `t0` and opens a queued song row.
    let clock_time = Arc::new(Mutex::new(now()));
    let clock_ref = Arc::clone(&clock_time);
    let tracker = Arc::new(AcquisitionTracker::new(
        None,
        Clock::new(move || *clock_ref.lock()),
    ));
    tracker.begin(
        "deezer",
        "song-parked",
        None,
        Some("alice"),
        Some("Frank Ocean"),
        Some("Nights"),
        Some("Blonde"),
    );

    // 2. Park a real queue request on closed MusicRoot and mark the tracker row parked.
    let _completion = state.track_acquisition_queue.enqueue(
        "deezer",
        "song-parked",
        true,
        false,
        true,
        None,
        true,
        Some("alice"),
        false,
        None,
    );
    let cancel = CancellationToken::new();
    let req = state
        .track_acquisition_queue
        .dequeue(&cancel)
        .await
        .expect("dequeued");
    let mut unlocked = TestGate::mint_unlocked_with(state.gate_locks.clone());
    let wait = match state
        .placement_gate
        .check_now(&mut unlocked, Target::MusicRoot, &GateCancel::none())
        .await
        .expect("check finishes")
    {
        CheckAnswer::Wait(wait) => wait,
        other => panic!("expected Wait, got {other:?}"),
    };
    let park_res = state
        .track_acquisition_queue
        .park(
            Arc::clone(&req),
            ParkStage::Start,
            wait.target,
            wait.line.clone(),
            wait.ticket,
            false,
            false,
            None,
        )
        .await;
    assert_eq!(
        park_res,
        ParkResult::Parked {
            released_at_insert: false
        }
    );
    tracker.park_row("deezer", "song-parked", "Waiting for the music folder");

    // 3. Advance the injected tracker clock by 25 hours (past STALLED_RETENTION = 24 h) and
    // trigger pruning: the parked row is kept and shown waiting.
    *clock_time.lock() += TimeDelta::hours(25);
    tracker.begin(
        "deezer",
        "other-song",
        None,
        Some("bob"),
        Some("Artist"),
        Some("Trigger Prune"),
        None,
    );
    let rows = tracker.for_user("alice");
    assert_eq!(rows.len(), 1, "parked row survives 25 h retention");
    assert_eq!(rows[0].external_id, "song-parked");
    assert_eq!(rows[0].state, AcquisitionState::Queued);
    assert!(rows[0].parked);
    assert_eq!(rows[0].note.as_deref(), Some("Waiting for the music folder"));
    let dl_item = downloads(&rows, *clock_time.lock()).expect("waiting download toast");
    assert_eq!(dl_item.state, "waiting");

    // 4. Trickle holds with `waitingForMusicFolder` and Prefetch holds while MusicRoot is parked.
    let trickle_queue = Arc::new(TrickleQueue::new(None));
    trickle_queue.add(
        "alice",
        &[ImportTrack {
            key: "imp-parked".to_owned(),
            title: "Imported Song".to_owned(),
            artist: "Artist".to_owned(),
            album: None,
            seconds: Some(200),
            isrc: None,
            library_id: None,
            video_id: None,
            video_length_only: false,
            added_utc: None,
        }],
    );
    let started_import = Arc::new(AtomicBool::new(false));
    let started_mark = Arc::clone(&started_import);
    let queue_for_trickle = Arc::clone(&state.track_acquisition_queue);
    let trickle = TrickleWorker::new(
        Arc::clone(&trickle_queue),
        Arc::clone(&state.settings),
        TrickleSeams {
            music_folder_parked: Arc::new(move || {
                queue_for_trickle
                    .gate_parts()
                    .is_some_and(|parts| parts.gate.parked(Target::MusicRoot) > 0)
            }),
            owned: Arc::new(|_| Box::pin(async { Ok(Some(OwnedSong(Some("nd-parked".into())))) })),
            start: Arc::new(move |_| {
                started_mark.store(true, Ordering::SeqCst);
                Box::pin(async { Ok("soulseek:imp-parked".to_owned()) })
            }),
            ..TrickleSeams::default()
        },
    );
    assert!(!trickle.tick().await, "trickle holds while MusicRoot is parked");
    assert_eq!(
        trickle.status_for("alice").state,
        trickle_states::WAITING_FOR_MUSIC_FOLDER
    );
    let prefetch_before = state.prefetch.status().await;
    assert_eq!(
        prefetch_before.paused.as_deref(),
        Some("Waiting for the music folder")
    );

    // 5. MusicRoot recovers: release the parked entry, unpark and complete the tracker row, and
    // verify both trickle and prefetch clear their music-folder hold.
    checker.set_pass(Target::MusicRoot);
    let passed = state
        .placement_gate
        .check_now(&mut unlocked, Target::MusicRoot, &GateCancel::none())
        .await
        .expect("check passes");
    assert!(matches!(passed, CheckAnswer::Pass(_)));
    let resumed = state
        .track_acquisition_queue
        .dequeue(&cancel)
        .await
        .expect("resumed request");
    state.track_acquisition_queue.release(&resumed);
    assert_eq!(state.placement_gate.parked(Target::MusicRoot), 0);

    tracker.unpark_row("deezer", "song-parked");
    tracker.complete("deezer", "song-parked", Some("nd-song-parked"));
    let after_rows = tracker.for_user("alice");
    assert_eq!(after_rows[0].state, AcquisitionState::Done);
    assert!(!after_rows[0].parked);

    assert!(trickle.tick().await, "trickle resumes after MusicRoot clears");
    trickle.drain().await;
    assert_eq!(
        trickle_queue.get("alice", "imp-parked").expect("job").state,
        import_track_states::DONE
    );
    assert!(!started_import.load(Ordering::SeqCst));
    assert_ne!(
        trickle.status_for("alice").state,
        trickle_states::WAITING_FOR_MUSIC_FOLDER
    );

    let prefetch_after = state.prefetch.status().await;
    assert_ne!(
        prefetch_after.paused.as_deref(),
        Some("Waiting for the music folder")
    );

    state.lifetime.cancel();
}

#[tokio::test]
async fn own_library_status_includes_waiting_work_and_store_warnings() {
    use std::sync::Arc;

    use tokio_util::sync::CancellationToken;

    use crate::app::TestServices;
    use crate::services::common::track_acquisition_queue::{ParkResult, ParkStage};
    use crate::services::gate::test_kit::{ScriptedChecker, TestGate};
    use crate::services::gate::{CheckAnswer, GateCancel, Target, TargetChecker};

    let music = tempfile::tempdir().expect("music");
    let pool = tempfile::tempdir().expect("pool");
    let config = tempfile::tempdir().expect("config");
    let checker = Arc::new(ScriptedChecker::new(
        music.path().to_path_buf(),
        pool.path().to_path_buf(),
    ));
    checker.set_wait(Target::Pool, "Members folder offline.", false);

    let state = AppState::for_tests_with(
        AppSettings::default(),
        TestServices {
            config_dir: Some(config.path().to_path_buf()),
            gate_checker: Some(Arc::clone(&checker) as Arc<dyn TargetChecker>),
            ..Default::default()
        },
    );

    let _c = state.track_acquisition_queue.enqueue(
        "deezer",
        "pool-song",
        true,
        false,
        true,
        None,
        true,
        Some("member"),
        false,
        None,
    );
    let cancel = CancellationToken::new();
    let req = state
        .track_acquisition_queue
        .dequeue(&cancel)
        .await
        .expect("dequeued");
    let mut unlocked = TestGate::mint_unlocked_with(state.gate_locks.clone());
    let wait = match state
        .placement_gate
        .check_now(&mut unlocked, Target::Pool, &GateCancel::none())
        .await
        .expect("check finishes")
    {
        CheckAnswer::Wait(wait) => wait,
        other => panic!("expected Wait, got {other:?}"),
    };
    let park_res = state
        .track_acquisition_queue
        .park(
            Arc::clone(&req),
            ParkStage::Start,
            wait.target,
            wait.line,
            wait.ticket,
            false,
            false,
            None,
        )
        .await;
    assert_eq!(
        park_res,
        ParkResult::Parked {
            released_at_insert: false
        }
    );

    let router = app((*state).clone());
    let status_res = send(&router, Method::GET, "/api/admin/own-library/status", &[], None).await;
    assert_eq!(status_res.status, StatusCode::OK, "{}", status_res.text());
    let status_json = status_res.json();
    assert_eq!(status_json["card"]["showWhenOff"], true);
    assert_eq!(status_json["card"]["waiting"]["total"], 1);
    assert_eq!(status_json["card"]["waiting"]["targets"][0]["id"], "pool");

    let act_res = send(&router, Method::GET, "/api/admin/activity", &[], None).await;
    assert_eq!(act_res.status, StatusCode::OK, "{}", act_res.text());
    let items = act_res.json()["items"].as_array().expect("items").clone();
    assert!(
        items
            .iter()
            .any(|item| item["id"] == "gate:parked" && item["state"] == "waiting"),
        "{items:?}"
    );

    state.lifetime.cancel();
}

#[test]
fn library_scan_activity_reports_octo_phases_and_idle() {
    use crate::services::own_library::kinds::PassKind;
    use crate::services::own_library::state::{Counts, PassNow};

    let listing_state = LibraryState {
        pass: Some(PassNow {
            lib: 1,
            pass: 1,
            kind: PassKind::Whole,
            phase: PassPhase::Listing,
            started_ms: 1_000,
            listed: 512,
            to_read: 0,
            read: 0,
        }),
        ..LibraryState::default()
    };
    let listing = library_scan_activity(true, Some(&listing_state), None).expect("listing item");
    assert_eq!(listing.id, "octo-scan");
    assert_eq!(listing.kind, "scan");
    assert_eq!(listing.page, "libscan");
    assert_eq!(listing.title, "Octo is scanning your library");
    assert_eq!(listing.state, "running");
    assert_eq!(
        listing.detail.as_deref(),
        Some("Finding music files in your library folder")
    );
    assert_eq!(listing.done, Some(512));
    assert_eq!(listing.total, None);
    assert_eq!(listing.unit, Some("files"));

    let reading_state = LibraryState {
        pass: Some(PassNow {
            lib: 1,
            pass: 1,
            kind: PassKind::Whole,
            phase: PassPhase::Reading,
            started_ms: 1_000,
            listed: 2827,
            to_read: 2827,
            read: 120,
        }),
        ..LibraryState::default()
    };
    let reading = library_scan_activity(true, Some(&reading_state), None).expect("reading item");
    assert_eq!(reading.id, "octo-scan");
    assert_eq!(reading.title, "Octo is scanning your library");
    assert_eq!(
        reading.detail.as_deref(),
        Some("Indexing songs into Octo's library")
    );
    assert_eq!(reading.done, Some(120));
    assert_eq!(reading.total, Some(2827));
    assert_eq!(reading.unit, Some("songs"));

    let reconciling_state = LibraryState {
        counts: Counts {
            present: 0,
            ..Counts::default()
        },
        pass: Some(PassNow {
            lib: 1,
            pass: 1,
            kind: PassKind::Whole,
            phase: PassPhase::Reconciling,
            started_ms: 1_000,
            listed: 2827,
            to_read: 2827,
            read: 2827,
        }),
        ..LibraryState::default()
    };
    let reconciling = library_scan_activity(true, Some(&reconciling_state), None).expect("reconciling item");
    assert_eq!(reconciling.id, "octo-scan");
    assert_eq!(reconciling.detail.as_deref(), Some("Finishing library scan"));
    assert_eq!(reconciling.done, Some(2827));
    assert_eq!(reconciling.total, None);
    assert_eq!(reconciling.unit, Some("songs"));

    let incremental_reconciling_state = LibraryState {
        counts: Counts {
            present: 2827,
            ..Counts::default()
        },
        pass: Some(PassNow {
            lib: 1,
            pass: 2,
            kind: PassKind::Whole,
            phase: PassPhase::Reconciling,
            started_ms: 2_000,
            listed: 2832,
            to_read: 5,
            read: 5,
        }),
        ..LibraryState::default()
    };
    let incremental = library_scan_activity(true, Some(&incremental_reconciling_state), None)
        .expect("incremental reconciling item");
    assert_eq!(incremental.done, Some(2827));
    assert_eq!(incremental.total, None);
    assert_eq!(incremental.unit, Some("songs"));

    let idle_state = LibraryState {
        counts: Counts {
            present: 2827,
            ..Counts::default()
        },
        pass: None,
        ..LibraryState::default()
    };
    assert_eq!(library_scan_activity(true, Some(&idle_state), None), None);
    assert_eq!(library_scan_activity(true, None, None), None);
}

#[test]
fn library_scan_activity_keeps_navidrome_scan_shape() {
    let scanning = ScanStatus {
        scanning: true,
        count: Some(430),
        ..ScanStatus::default()
    };
    let item = library_scan_activity(false, None, Some(&scanning)).expect("navidrome scan item");
    assert_eq!(item.id, "navidrome-scan");
    assert_eq!(item.kind, "scan");
    assert_eq!(item.page, "library");
    assert_eq!(item.title, "Navidrome is scanning your library");
    assert_eq!(item.state, "running");
    assert_eq!(item.done, Some(430));
    assert_eq!(item.total, None);
    assert_eq!(item.unit, Some("songs"));

    let idle = ScanStatus {
        scanning: false,
        count: Some(430),
        ..ScanStatus::default()
    };
    assert_eq!(library_scan_activity(false, None, Some(&idle)), None);
    assert_eq!(library_scan_activity(false, None, None), None);
}
