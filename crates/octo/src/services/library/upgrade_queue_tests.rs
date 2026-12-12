//! The upgrade queue, and the worker that runs it. The Better quality page's endpoint tests
//! belong to the admin controller.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use chrono::{TimeZone, Utc};
use futures::FutureExt;
use octo_core::common::Clock;
use octo_core::settings::{AppSettings, LibraryAction, SettingsStore, SoulseekSettings};
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;

use wiremock::matchers::path;
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::services::soulseek::soulseek_link::OFFLINE_TEXT;

fn ask(id: &str) -> UpgradeAsk {
    UpgradeAsk {
        navidrome_id: id.to_string(),
        title: Some(format!("Song {id}")),
        artist: Some("Artist".to_string()),
        ..Default::default()
    }
}

fn asks(ids: &[&str]) -> Vec<UpgradeAsk> {
    ids.iter().map(|id| ask(id)).collect()
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/rust-migration/fixtures/state")
        .join(name)
}

// ---- The queue ---------------------------------------------------------------------------

#[test]
fn a_song_already_queued_is_not_queued_twice() {
    let queue = UpgradeQueue::new();
    queue.add(asks(&["a", "b"]), "alice", "app", None);
    let (jobs, refused) = queue.add(asks(&["a"]), "bob", "page", None);
    assert!(refused.is_none());
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].requested_by, "alice");
    assert_eq!(queue.snapshot().len(), 2);
    assert_eq!(queue.open_count(), 2);
}

#[test]
fn only_jobs_that_have_not_started_can_be_canceled() {
    let queue = UpgradeQueue::new();
    queue.add(asks(&["a", "b"]), "alice", "app", None);
    let running = queue.take_next().expect("a job");
    assert_eq!(queue.cancel(&["a", "b"]), 1);
    let left = queue.snapshot();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].navidrome_id, running.navidrome_id);
}

#[test]
fn a_restart_keeps_the_queue_and_a_running_job_goes_back_in_it() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("upgrades.json");
    let queue = UpgradeQueue::with_path(Some(path.clone()));
    queue.add(asks(&["a", "b"]), "alice", "app", None);
    assert_eq!(queue.take_next().expect("a job").state, UpgradeStates::WORKING);

    let again = UpgradeQueue::with_path(Some(path));
    assert!(
        again
            .snapshot()
            .iter()
            .all(|job| job.state == UpgradeStates::QUEUED)
    );
    assert_eq!(again.open_count(), 2);
}

#[test]
fn finished_jobs_are_kept_a_week() {
    let now = Arc::new(Mutex::new(Utc.with_ymd_and_hms(2026, 10, 3, 12, 0, 0).unwrap()));
    let clock_now = now.clone();
    let queue = UpgradeQueue::new().with_clock(Clock::new(move || *clock_now.lock()));
    queue.add(asks(&["a"]), "alice", "app", None);
    queue.update("a", |job| job.state = UpgradeStates::UPGRADED.to_string());
    *now.lock() += chrono::TimeDelta::days(6);
    assert_eq!(queue.snapshot().len(), 1);
    *now.lock() += chrono::TimeDelta::days(2);
    assert!(queue.snapshot().is_empty());
}

#[test]
fn each_person_sees_their_own_jobs() {
    let queue = UpgradeQueue::new();
    queue.add(asks(&["a"]), "alice", "app", None);
    queue.add(asks(&["b"]), "bob", "app", None);
    let mine = queue.snapshot_for(Some("Alice"));
    assert_eq!(mine.len(), 1);
    assert_eq!(mine[0].navidrome_id, "a");
}

#[test]
fn clear_forgets_only_finished_jobs() {
    let queue = UpgradeQueue::new();
    queue.add(asks(&["a", "b"]), "alice", "app", None);
    queue.update("a", |job| job.state = UpgradeStates::NOT_FOUND.to_string());
    assert_eq!(queue.clear_finished(), 1);
    let left = queue.snapshot();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].navidrome_id, "b");
}

// ---- The worker --------------------------------------------------------------------------

type Apply = Arc<dyn Fn(LibraryActionRequest) -> BoxFuture<'static, LibraryActionOutcome> + Send + Sync>;

fn seams(width: i32, apply: Apply, offline: Arc<AtomicBool>) -> UpgradeWorkerSeams {
    seams_with_mornye(width, apply, offline, Arc::new(|_| async { false }.boxed()))
}

/// The same, with Mornye's check keeping it from every extension while `kept` is set.
fn seams_with_mornye(
    width: i32,
    apply: Apply,
    offline: Arc<AtomicBool>,
    passed: HoldOverFn,
) -> UpgradeWorkerSeams {
    UpgradeWorkerSeams {
        apply: Arc::new(move |request| {
            let apply = apply.clone();
            async move { Ok(apply(request).await) }.boxed()
        }),
        describe: Arc::new(|_| async { None }.boxed()),
        width: Arc::new(move || width),
        soulseek_offline: Arc::new(move || {
            let offline = offline.load(Ordering::SeqCst);
            async move { offline }.boxed()
        }),
        mornye_hold_over: passed,
        source_name: Arc::new(|| "Soulseek".to_string()),
        acoust_id_on: Arc::new(|| true),
    }
}

/// An outcome Mornye's check kept, on the pause of check `label` that ends at `until`.
fn kept_on(label: &str, until: chrono::DateTime<chrono::Utc>) -> LibraryActionOutcome {
    LibraryActionOutcome {
        code: Some(LibraryActionCodes::MORNYE_KEPT.to_string()),
        mornye_wait: Some(Box::new(octo_core::spotiflac::check::CheckPause {
            until_utc: until,
            labels: vec![label.to_string()],
            holding: Vec::new(),
            url: String::new(),
        })),
        ..outcome(LibraryActionState::Failed, "Waiting for Mornye's check.")
    }
}

/// A Mornye with two gateways, `A` paused and `B` passing, and the real seam reading it.
async fn mornye_with_a_paused_and_b_passing(paused_a: Arc<AtomicBool>) -> (MockServer, HoldOverFn) {
    struct Sessions(Arc<AtomicBool>);
    impl wiremock::Respond for Sessions {
        fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
            let a = if self.0.load(Ordering::SeqCst) {
                ("unverified", 900.0)
            } else {
                ("active", 0.0)
            };
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"result": {"sessions": [
                {"key": "gateway-a-1", "kind": "gateway", "label": "A", "extensions": ["a-ext"], "state": a.0, "auth_paused_s": a.1},
                {"key": "gateway-b-1", "kind": "gateway", "label": "B", "extensions": ["b-ext"], "state": "active", "auth_paused_s": 0.0}
            ]}}))
        }
    }
    let server = MockServer::builder().start().await;
    Mock::given(path("/api/get_signed_sessions"))
        .respond_with(Sessions(paused_a))
        .mount(&server)
        .await;
    Mock::given(path("/api/get_download_services"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"result": {"services": [
                {"id": "ext:a-ext", "label": "A", "extensions": ["a-ext"]},
                {"id": "ext:b-ext", "label": "B", "extensions": ["b-ext"]}
            ]}})),
        )
        .mount(&server)
        .await;
    let settings = Arc::new(SettingsStore::for_tests(octo_core::settings::AppSettings {
        spotiflac: octo_core::settings::SpotiflacSettings {
            enabled: true,
            url: server.uri(),
            ..Default::default()
        },
        ..Default::default()
    }));
    // A read is fresh for no time here, so each look reads Mornye again.
    let check = crate::services::spotiflac::MornyeCheck::new(
        Arc::new(crate::services::spotiflac::MornyeCheckStore::new(None)),
        crate::services::spotiflac::CheckTimes {
            fresh_for: std::time::Duration::ZERO,
            call_bound: std::time::Duration::from_secs(5),
        },
        None,
    );
    let client =
        Arc::new(crate::services::spotiflac::SpotiflacClient::new(Arc::clone(&settings)).with_check(check));
    let sources = Arc::new(UpgradeSources::new(settings, None).with_spotiflac(client));
    (server, mornye_hold_over_with(Some(sources)))
}

fn worker(
    queue: &Arc<UpgradeQueue>,
    width: i32,
    apply: Apply,
    offline: Option<Arc<AtomicBool>>,
) -> Arc<UpgradeWorker> {
    Arc::new(UpgradeWorker::with_seams(
        queue.clone(),
        seams(width, apply, offline.unwrap_or_default()),
        None,
        None,
        None,
    ))
}

fn outcome(state: LibraryActionState, detail: &str) -> LibraryActionOutcome {
    LibraryActionOutcome::new(state, Some(detail.to_string()))
}

#[tokio::test]
async fn no_more_run_at_once_than_downloads_may() {
    let queue = Arc::new(UpgradeQueue::new());
    queue.add(
        (0..6).map(|i| ask(&format!("s{i}"))).collect(),
        "alice",
        "app",
        None,
    );
    let (release, released) = tokio::sync::watch::channel(false);
    let inside = Arc::new(AtomicUsize::new(0));
    let most = Arc::new(AtomicUsize::new(0));
    let (counted, peak) = (inside.clone(), most.clone());
    let apply: Apply = Arc::new(move |_| {
        let (inside, most, mut released) = (counted.clone(), peak.clone(), released.clone());
        async move {
            let now = inside.fetch_add(1, Ordering::SeqCst) + 1;
            most.fetch_max(now, Ordering::SeqCst);
            let _ = released.wait_for(|go| *go).await;
            inside.fetch_sub(1, Ordering::SeqCst);
            outcome(LibraryActionState::Applied, "Replaced with x.flac.")
        }
        .boxed()
    });
    let worker = worker(&queue, 3, apply, None);
    let ct = CancellationToken::new();

    assert_eq!(worker.tick(&ct).await, 3);
    assert_eq!(worker.tick(&ct).await, 0);
    for _ in 0..1000 {
        if inside.load(Ordering::SeqCst) >= 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    release.send(true).expect("released");
    worker.drain().await;
    assert_eq!(worker.tick(&ct).await, 3);
    worker.drain().await;

    assert_eq!(most.load(Ordering::SeqCst), 3);
    assert!(
        queue
            .snapshot()
            .iter()
            .all(|job| job.state == UpgradeStates::UPGRADED)
    );
}

#[tokio::test]
async fn during_an_outage_a_job_waits_then_runs_once_soulseek_is_back() {
    let queue = Arc::new(UpgradeQueue::new());
    queue.add(asks(&["a"]), "alice", "app", None);
    let offline = Arc::new(AtomicBool::new(true));
    let tries = Arc::new(AtomicUsize::new(0));
    let (out, tried) = (offline.clone(), tries.clone());
    let apply: Apply = Arc::new(move |_| {
        tried.fetch_add(1, Ordering::SeqCst);
        let answer = if out.load(Ordering::SeqCst) {
            LibraryActionOutcome {
                code: Some(LibraryActionCodes::SOULSEEK_OFFLINE.to_string()),
                ..outcome(LibraryActionState::Failed, OFFLINE_TEXT)
            }
        } else {
            outcome(LibraryActionState::Applied, "Replaced.")
        };
        async move { answer }.boxed()
    });
    let worker = worker(&queue, 1, apply, Some(offline.clone()));
    let ct = CancellationToken::new();

    worker.tick(&ct).await;
    worker.drain().await;
    let job = queue.snapshot().remove(0);
    assert_eq!(job.state, UpgradeStates::WAITING);
    assert_eq!(job.detail.as_deref(), Some("Waiting for Soulseek"));

    assert_eq!(worker.tick(&ct).await, 0, "still out: not tried again");
    offline.store(false, Ordering::SeqCst);
    assert_eq!(worker.tick(&ct).await, 1);
    worker.drain().await;
    assert_eq!(queue.snapshot()[0].state, UpgradeStates::UPGRADED);
    assert_eq!(tries.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_job_waiting_for_mornyes_check_says_so() {
    let queue = Arc::new(UpgradeQueue::new());
    queue.add(asks(&["a"]), "alice", "app", None);
    let words = "Waiting for Mornye's check, which it could not pass for Example; it allows its next try at 14:05 UTC.";
    let apply: Apply = Arc::new(move |_| {
        let answer = LibraryActionOutcome {
            code: Some(LibraryActionCodes::MORNYE_CHECK.to_string()),
            ..outcome(LibraryActionState::Failed, words)
        };
        async move { answer }.boxed()
    });
    let worker = worker(&queue, 1, apply, None);
    worker.tick(&CancellationToken::new()).await;
    worker.drain().await;
    let job = queue.snapshot().remove(0);
    assert_eq!(job.state, UpgradeStates::WAITING);
    assert_eq!(job.detail.as_deref(), Some(words));
}

#[tokio::test]
async fn a_job_one_gateways_pause_kept_waits_for_that_pause_not_for_every_extension() {
    // slskd is up the whole time; gateway A's pause kept the song, gateway B passes but had none.
    let paused_a = Arc::new(AtomicBool::new(true));
    let (_mornye, passed) = mornye_with_a_paused_and_b_passing(paused_a.clone()).await;
    let queue = Arc::new(UpgradeQueue::new());
    queue.add(asks(&["a"]), "alice", "app", None);
    let tries = Arc::new(AtomicUsize::new(0));
    let tried = tries.clone();
    let until = chrono::Utc::now() + chrono::Duration::minutes(15);
    let apply: Apply = Arc::new(move |_| {
        tried.fetch_add(1, Ordering::SeqCst);
        let answer = kept_on("A", until);
        async move { answer }.boxed()
    });
    let worker = Arc::new(UpgradeWorker::with_seams(
        queue.clone(),
        seams_with_mornye(1, apply, Arc::default(), passed),
        None,
        None,
        None,
    ));
    let ct = CancellationToken::new();
    for _ in 0..3 {
        worker.tick(&ct).await;
        worker.drain().await;
    }
    assert_eq!(
        tries.load(Ordering::SeqCst),
        1,
        "never again while A's pause holds"
    );
    let job = queue.snapshot().remove(0);
    assert_eq!(
        (job.state.as_str(), job.wait.as_deref()),
        (UpgradeStates::WAITING, Some(LibraryActionCodes::MORNYE_KEPT))
    );
    assert_eq!(
        job.mornye_hold.as_ref().map(|hold| hold.labels.clone()),
        Some(vec!["A".to_string()])
    );

    // Someone passes A's check: the job goes back at once.
    paused_a.store(false, Ordering::SeqCst);
    worker.tick(&ct).await;
    worker.drain().await;
    assert_eq!(tries.load(Ordering::SeqCst), 2, "once A's check passes");
}

#[tokio::test]
async fn once_a_pause_ends_one_kept_job_tries_and_the_others_follow_its_answer() {
    let queue = Arc::new(UpgradeQueue::new());
    queue.add(asks(&["a", "b", "c"]), "alice", "app", None);
    let tries = Arc::new(AtomicUsize::new(0));
    let tried = tries.clone();
    let ended = chrono::Utc::now() - chrono::Duration::seconds(1);
    let next = chrono::Utc::now() + chrono::Duration::minutes(45);
    // The first round is kept on a pause that already ended; every later try fails again.
    let apply: Apply = Arc::new(move |_| {
        let n = tried.fetch_add(1, Ordering::SeqCst);
        let answer = kept_on("A", if n < 3 { ended } else { next });
        async move { answer }.boxed()
    });
    let worker = Arc::new(UpgradeWorker::with_seams(
        queue.clone(),
        seams_with_mornye(3, apply, Arc::default(), Arc::new(|_| async { false }.boxed())),
        None,
        None,
        None,
    ));
    let ct = CancellationToken::new();
    worker.tick(&ct).await;
    worker.drain().await;
    assert_eq!(tries.load(Ordering::SeqCst), 3, "the first round of all three");

    for _ in 0..3 {
        worker.tick(&ct).await;
        worker.drain().await;
    }
    assert_eq!(
        tries.load(Ordering::SeqCst),
        4,
        "one scout, whose try failed again"
    );
    assert!(
        queue.snapshot().iter().all(|job| job
            .mornye_hold
            .as_ref()
            .is_some_and(|hold| hold.until_utc == next)),
        "the others now wait for the scout's new pause"
    );
}

#[tokio::test]
async fn a_restart_while_a_scout_is_on_its_way_sends_no_second_one() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("upgrades.json");
    let ended = chrono::Utc::now() - chrono::Duration::seconds(1);
    {
        let before = UpgradeQueue::with_path(Some(path.clone()));
        before.add(asks(&["a", "b"]), "alice", "app", None);
        // a went back alone when its pause ended and was running at the restart; b still waits.
        before.update("a", |job| {
            job.state = UpgradeStates::WORKING.to_string();
            job.mornye_scout = true;
        });
        before.update("b", |job| {
            job.state = UpgradeStates::WAITING.to_string();
            job.wait = Some(LibraryActionCodes::MORNYE_KEPT.to_string());
            job.mornye_hold = Some(MornyeHold {
                labels: vec!["A".to_string()],
                ..MornyeHold::until(ended)
            });
        });
    }
    let queue = Arc::new(UpgradeQueue::with_path(Some(path)));
    let tries = Arc::new(AtomicUsize::new(0));
    let tried = tries.clone();
    let apply: Apply = Arc::new(move |_| {
        tried.fetch_add(1, Ordering::SeqCst);
        async { outcome(LibraryActionState::Applied, "Upgraded") }.boxed()
    });
    let worker = worker(&queue, 3, apply, None);
    let ct = CancellationToken::new();

    worker.tick(&ct).await;
    worker.drain().await;
    assert_eq!(
        tries.load(Ordering::SeqCst),
        1,
        "only the scout from before the restart"
    );
    let b = queue
        .snapshot()
        .into_iter()
        .find(|job| job.navidrome_id == "b")
        .expect("b");
    assert_eq!(b.state, UpgradeStates::WAITING);

    // The scout's try is known, so b is the next one to go.
    worker.tick(&ct).await;
    worker.drain().await;
    assert_eq!(tries.load(Ordering::SeqCst), 2);
    assert!(queue.snapshot().iter().all(|job| !job.mornye_scout));
}

#[test]
fn a_finished_run_moves_the_holds_it_shares_a_check_with_and_leaves_the_rest() {
    let queue = UpgradeQueue::new();
    queue.add(asks(&["a", "b", "c"]), "alice", "app", None);
    let early = Utc.with_ymd_and_hms(2026, 11, 1, 12, 0, 0).unwrap();
    let later = Utc.with_ymd_and_hms(2026, 11, 1, 13, 0, 0).unwrap();
    for (id, label) in [("b", "A"), ("c", "B")] {
        queue.update(id, |job| {
            job.state = UpgradeStates::WAITING.to_string();
            job.wait = Some(LibraryActionCodes::MORNYE_KEPT.to_string());
            job.mornye_hold = Some(MornyeHold {
                labels: vec![label.to_string()],
                ..MornyeHold::until(early)
            });
        });
    }
    queue.update("a", |job| job.mornye_scout = true);

    queue.finish_run("a", |job| {
        job.state = UpgradeStates::WAITING.to_string();
        job.wait = Some(LibraryActionCodes::MORNYE_KEPT.to_string());
        job.mornye_hold = Some(MornyeHold {
            labels: vec!["A".to_string()],
            ..MornyeHold::until(later)
        });
    });

    let jobs = queue.snapshot();
    let hold = |id: &str| {
        jobs.iter()
            .find(|job| job.navidrome_id == id)
            .and_then(|job| job.mornye_hold.as_ref())
            .map(|hold| hold.until_utc)
    };
    assert!(jobs.iter().all(|job| !job.mornye_scout), "a's try is known");
    assert_eq!(hold("b"), Some(later), "b shares check A");
    assert_eq!(hold("c"), Some(early), "c waits on another check");
}

/// Holds job `id` on Mornye's check `label` until `until`.
fn hold_on(queue: &UpgradeQueue, id: &str, label: &str, until: chrono::DateTime<Utc>) {
    queue.update(id, |job| {
        job.state = UpgradeStates::WAITING.to_string();
        job.wait = Some(LibraryActionCodes::MORNYE_KEPT.to_string());
        job.mornye_hold = Some(MornyeHold {
            labels: vec![label.to_string()],
            ..MornyeHold::until(until)
        });
    });
}

#[test]
fn a_wait_read_from_mornyes_words_moves_the_holds_on_its_extensions_checks_only() {
    let queue = UpgradeQueue::new();
    queue.add(asks(&["a", "b", "c"]), "alice", "app", None);
    let early = Utc.with_ymd_and_hms(2026, 11, 1, 12, 0, 0).unwrap();
    let later = Utc.with_ymd_and_hms(2026, 11, 1, 13, 0, 0).unwrap();
    hold_on(&queue, "b", "Qobuz", early);
    hold_on(&queue, "c", "Tidal", early);

    // Mornye's words kept a's song on the Qobuz extension while its gateway read as working:
    // nothing to watch, but it shares Qobuz's check.
    queue.finish_run("a", |job| {
        job.state = UpgradeStates::WAITING.to_string();
        job.wait = Some(LibraryActionCodes::MORNYE_KEPT.to_string());
        job.mornye_hold = Some(MornyeHold {
            holding: vec!["Qobuz".to_string()],
            ..MornyeHold::until(later)
        });
    });

    let jobs = queue.snapshot();
    let hold = |id: &str| {
        jobs.iter()
            .find(|job| job.navidrome_id == id)
            .and_then(|job| job.mornye_hold.as_ref())
            .map(|hold| hold.until_utc)
    };
    assert_eq!(hold("b"), Some(later), "b waits on the same check");
    assert_eq!(hold("c"), Some(early), "Tidal's own pause is left alone");
}

#[test]
fn one_ended_job_goes_back_as_the_scout_and_passing_ones_go_back_unmarked() {
    let queue = UpgradeQueue::new();
    queue.add(asks(&["a", "b", "c"]), "alice", "app", None);
    let now = Utc::now();
    hold_on(&queue, "a", "A", now - chrono::Duration::seconds(1));
    hold_on(&queue, "b", "A", now - chrono::Duration::seconds(1));
    hold_on(&queue, "c", "B", now + chrono::Duration::minutes(30));
    let judged = queue
        .snapshot()
        .into_iter()
        .find(|job| job.navidrome_id == "c")
        .and_then(|job| job.mornye_hold)
        .expect("c's hold");
    let passing: HashMap<String, MornyeHold> = [("c".to_string(), judged)].into();

    assert_eq!(queue.release_mornye(&passing, now), 2);
    let jobs = queue.snapshot();
    let job = |id: &str| {
        jobs.iter()
            .find(|job| job.navidrome_id == id)
            .cloned()
            .expect("a job")
    };
    assert_eq!(
        (job("a").state.as_str(), job("a").mornye_scout),
        (UpgradeStates::QUEUED, true)
    );
    assert_eq!(
        (job("c").state.as_str(), job("c").mornye_scout),
        (UpgradeStates::QUEUED, false)
    );
    assert_eq!(job("b").state, UpgradeStates::WAITING);

    // While a is on its way, b's ended pause sends nothing more.
    assert_eq!(queue.release_mornye(&HashMap::new(), now), 0);
    assert!(queue.mornye_scout_on_its_way());
}

#[tokio::test]
async fn a_pass_read_before_a_hold_moved_does_not_let_that_job_go() {
    // b's pause ends before the scout's new one, so the scout's try moves its end.
    a_pass_read_before_a_scouts_try_leaves_b_waiting(5).await;
}

#[tokio::test]
async fn a_pass_read_before_a_scouts_try_on_the_same_check_does_not_let_a_later_ending_job_go() {
    // b's pause ends after the scout's new one: its end stays, the scout's try still counts.
    a_pass_read_before_a_scouts_try_leaves_b_waiting(60).await;
}

/// A read finds check A passing while scout a's try comes back held on A until 45 minutes from
/// now; b, held on A until `b_ends_in` minutes from now, stays waiting.
async fn a_pass_read_before_a_scouts_try_leaves_b_waiting(b_ends_in: i64) {
    let queue = Arc::new(UpgradeQueue::new());
    queue.add(asks(&["a", "b"]), "alice", "app", None);
    let next = Utc::now() + chrono::Duration::minutes(45);
    queue.update("a", |job| {
        job.state = UpgradeStates::WORKING.to_string();
        job.mornye_scout = true;
    });
    hold_on(
        &queue,
        "b",
        "A",
        Utc::now() + chrono::Duration::minutes(b_ends_in),
    );
    // The read says A passes, and while it is read a's try comes back held on A's new pause.
    let finishing = queue.clone();
    let passed: HoldOverFn = Arc::new(move |_| {
        finishing.finish_run("a", |job| {
            job.state = UpgradeStates::WAITING.to_string();
            job.wait = Some(LibraryActionCodes::MORNYE_KEPT.to_string());
            job.mornye_hold = Some(MornyeHold {
                labels: vec!["A".to_string()],
                ..MornyeHold::until(next)
            });
        });
        async { true }.boxed()
    });
    let tries = Arc::new(AtomicUsize::new(0));
    let tried = tries.clone();
    let apply: Apply = Arc::new(move |_| {
        tried.fetch_add(1, Ordering::SeqCst);
        async { outcome(LibraryActionState::Applied, "Upgraded") }.boxed()
    });
    let worker = Arc::new(UpgradeWorker::with_seams(
        queue.clone(),
        seams_with_mornye(2, apply, Arc::default(), passed),
        None,
        None,
        None,
    ));

    worker.tick(&CancellationToken::new()).await;
    worker.drain().await;

    assert_eq!(tries.load(Ordering::SeqCst), 0, "b's hold changed after the read");
    let b = queue
        .snapshot()
        .into_iter()
        .find(|job| job.navidrome_id == "b")
        .expect("b");
    assert_eq!(b.state, UpgradeStates::WAITING);
}

#[tokio::test]
async fn a_scout_that_finishes_while_the_checks_are_read_sends_no_second_one_on_the_old_end() {
    let queue = Arc::new(UpgradeQueue::new());
    queue.add(asks(&["a", "b"]), "alice", "app", None);
    let ended = Utc::now() - chrono::Duration::seconds(1);
    let next = Utc::now() + chrono::Duration::minutes(45);
    // a is the scout, running; b waits on the same check's pause, which has ended.
    queue.update("a", |job| {
        job.state = UpgradeStates::WORKING.to_string();
        job.mornye_scout = true;
    });
    hold_on(&queue, "b", "A", ended);
    // While b's checks are read, a's try comes back held again on a later pause.
    let finishing = queue.clone();
    let passed: HoldOverFn = Arc::new(move |_| {
        finishing.finish_run("a", |job| {
            job.state = UpgradeStates::WAITING.to_string();
            job.wait = Some(LibraryActionCodes::MORNYE_KEPT.to_string());
            job.mornye_hold = Some(MornyeHold {
                labels: vec!["A".to_string()],
                ..MornyeHold::until(next)
            });
        });
        async { false }.boxed()
    });
    let tries = Arc::new(AtomicUsize::new(0));
    let tried = tries.clone();
    let apply: Apply = Arc::new(move |_| {
        tried.fetch_add(1, Ordering::SeqCst);
        async { outcome(LibraryActionState::Applied, "Upgraded") }.boxed()
    });
    let worker = Arc::new(UpgradeWorker::with_seams(
        queue.clone(),
        seams_with_mornye(2, apply, Arc::default(), passed),
        None,
        None,
        None,
    ));

    worker.tick(&CancellationToken::new()).await;
    worker.drain().await;

    assert_eq!(tries.load(Ordering::SeqCst), 0, "b waits for a's new pause");
    let b = queue
        .snapshot()
        .into_iter()
        .find(|job| job.navidrome_id == "b")
        .expect("b");
    assert_eq!(b.state, UpgradeStates::WAITING);
    assert_eq!(b.mornye_hold.map(|hold| hold.until_utc), Some(next));
}

#[test]
fn soulseek_coming_back_leaves_the_jobs_mornyes_check_kept() {
    let queue = UpgradeQueue::new();
    queue.add(asks(&["a", "b"]), "alice", "app", None);
    queue.update("a", |job| {
        job.state = UpgradeStates::WAITING.to_string();
        job.wait = Some(LibraryActionCodes::SOULSEEK_OFFLINE.to_string());
    });
    hold_on(&queue, "b", "A", Utc::now() - chrono::Duration::seconds(1));
    assert_eq!(queue.requeue(), 1);
    let b = queue
        .snapshot()
        .into_iter()
        .find(|job| job.navidrome_id == "b")
        .expect("b");
    assert_eq!(b.state, UpgradeStates::WAITING);
}

#[test]
fn a_hold_keeps_the_address_of_the_mornye_that_paused() {
    let pause = octo_core::spotiflac::check::CheckPause {
        until_utc: Utc::now(),
        labels: vec!["A".to_string()],
        holding: Vec::new(),
        url: "http://spotiflac:8000".to_string(),
    };
    assert_eq!(MornyeHold::of(&pause).url, "http://spotiflac:8000");
}

/// A Mornye that must never be asked, with slskd set up and logged in, and the real seams over
/// them: the settings to switch Mornye off or move it, and the worker (starting nothing).
async fn untouched_mornye() -> (MockServer, Arc<SettingsStore>, UpgradeWorkerSeams) {
    let server = MockServer::builder().start().await;
    Mock::given(wiremock::matchers::any())
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;
    let settings = Arc::new(SettingsStore::for_tests(AppSettings {
        soulseek: SoulseekSettings {
            base_url: Some("http://slskd:5030".into()),
            username: Some("u".into()),
            password: Some("p".into()),
            ..Default::default()
        },
        spotiflac: octo_core::settings::SpotiflacSettings {
            enabled: true,
            url: server.uri(),
            ..Default::default()
        },
        ..Default::default()
    }));
    let client = Arc::new(crate::services::spotiflac::SpotiflacClient::new(Arc::clone(
        &settings,
    )));
    let sources = Arc::new(UpgradeSources::new(Arc::clone(&settings), None).with_spotiflac(client));
    let apply: Apply = Arc::new(|_| async { outcome(LibraryActionState::Applied, "Upgraded") }.boxed());
    let mut seams = seams_with_mornye(
        0,
        apply,
        Arc::default(),
        mornye_hold_over_with(Some(sources.clone())),
    );
    seams.soulseek_offline = soulseek_offline_with(Some(sources), None);
    (server, settings, seams)
}

/// Three jobs Mornye's check at `url` kept for another hour (c on a pause that names no check, as
/// one read from Mornye's words can), and one waiting for Soulseek.
fn three_kept_and_one_waiting(queue: &UpgradeQueue, url: &str) {
    queue.add(asks(&["a", "b", "c", "d"]), "alice", "app", None);
    for id in ["a", "b", "c"] {
        queue.update(id, |job| {
            job.state = UpgradeStates::WAITING.to_string();
            job.wait = Some(LibraryActionCodes::MORNYE_KEPT.to_string());
            job.mornye_hold = Some(MornyeHold {
                labels: if id == "c" {
                    Vec::new()
                } else {
                    vec!["A".to_string()]
                },
                url: url.to_string(),
                ..MornyeHold::until(Utc::now() + chrono::Duration::hours(1))
            });
        });
    }
    queue.update("d", |job| {
        job.state = UpgradeStates::WAITING.to_string();
        job.wait = Some(LibraryActionCodes::SOULSEEK_OFFLINE.to_string());
    });
}

fn assert_all_back_unmarked(queue: &UpgradeQueue) {
    for job in queue.snapshot() {
        assert_eq!(job.state, UpgradeStates::QUEUED, "{}", job.navidrome_id);
        assert!(
            !job.mornye_scout,
            "{} went back with the others",
            job.navidrome_id
        );
        assert_eq!(job.mornye_hold, None, "{}", job.navidrome_id);
    }
}

#[tokio::test]
async fn switching_mornye_off_sends_every_job_its_check_kept_back_at_once_without_asking_it() {
    let (mornye, settings, seams) = untouched_mornye().await;
    let queue = Arc::new(UpgradeQueue::new());
    three_kept_and_one_waiting(&queue, &mornye.uri());
    let mut off = (*settings.current()).clone();
    off.spotiflac.enabled = false;
    settings.set(off);
    let worker = Arc::new(UpgradeWorker::with_seams(queue.clone(), seams, None, None, None));

    worker.tick(&CancellationToken::new()).await;

    assert_all_back_unmarked(&queue);
    mornye.verify().await;
}

#[tokio::test]
async fn moving_mornye_to_another_address_sends_every_job_its_check_kept_back_at_once() {
    let (mornye, settings, seams) = untouched_mornye().await;
    let elsewhere = MockServer::builder().start().await;
    Mock::given(wiremock::matchers::any())
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&elsewhere)
        .await;
    let queue = Arc::new(UpgradeQueue::new());
    three_kept_and_one_waiting(&queue, &mornye.uri());
    let mut moved = (*settings.current()).clone();
    moved.spotiflac.url = elsewhere.uri();
    settings.set(moved);
    let worker = Arc::new(UpgradeWorker::with_seams(queue.clone(), seams, None, None, None));

    worker.tick(&CancellationToken::new()).await;

    assert_all_back_unmarked(&queue);
    mornye.verify().await;
    elsewhere.verify().await;
}

#[tokio::test]
async fn while_mornye_stays_the_same_its_holds_are_kept() {
    // The hold's checks are read from the same Mornye: it answers that A is still paused.
    let paused_a = Arc::new(AtomicBool::new(true));
    let (mornye, passed) = mornye_with_a_paused_and_b_passing(paused_a).await;
    let queue = Arc::new(UpgradeQueue::new());
    queue.add(asks(&["a"]), "alice", "app", None);
    queue.update("a", |job| {
        job.state = UpgradeStates::WAITING.to_string();
        job.wait = Some(LibraryActionCodes::MORNYE_KEPT.to_string());
        job.mornye_hold = Some(MornyeHold {
            labels: vec!["A".to_string()],
            url: mornye.uri(),
            ..MornyeHold::until(Utc::now() + chrono::Duration::hours(1))
        });
    });
    let apply: Apply = Arc::new(|_| async { outcome(LibraryActionState::Applied, "Upgraded") }.boxed());
    let worker = Arc::new(UpgradeWorker::with_seams(
        queue.clone(),
        seams_with_mornye(0, apply, Arc::default(), passed),
        None,
        None,
        None,
    ));

    worker.tick(&CancellationToken::new()).await;

    assert_eq!(queue.snapshot()[0].state, UpgradeStates::WAITING);
}

#[tokio::test]
async fn a_slow_mornye_never_holds_up_a_song_that_is_ready_to_go() {
    let queue = Arc::new(UpgradeQueue::new());
    queue.add(asks(&["held", "ready"]), "alice", "app", None);
    hold_on(&queue, "held", "A", Utc::now() + chrono::Duration::hours(1));
    // Mornye never answers whether the held song's checks pass.
    let never: HoldOverFn = Arc::new(|_| futures::future::pending().boxed());
    let started = Arc::new(tokio::sync::Notify::new());
    let tell = started.clone();
    let apply: Apply = Arc::new(move |_| {
        tell.notify_one();
        async { outcome(LibraryActionState::Applied, "Upgraded") }.boxed()
    });
    let worker = Arc::new(UpgradeWorker::with_seams(
        queue.clone(),
        seams_with_mornye(2, apply, Arc::default(), never),
        None,
        None,
        None,
    ));
    let ct = CancellationToken::new();
    let ticking = {
        let (worker, ct) = (worker.clone(), ct.clone());
        tokio::spawn(async move { worker.tick(&ct).await })
    };

    // The read never ends, so a tick that waits for it never starts the song.
    let ran = tokio::time::timeout(Duration::from_secs(30), started.notified()).await;
    ticking.abort();

    assert!(ran.is_ok(), "the ready song waited for Mornye's answer");
}

#[tokio::test]
async fn a_slow_read_of_whether_a_source_can_search_never_holds_up_a_song_that_is_ready_to_go() {
    let queue = Arc::new(UpgradeQueue::new());
    queue.add(asks(&["waiting", "ready"]), "alice", "app", None);
    queue.update("waiting", |job| {
        job.state = UpgradeStates::WAITING.to_string();
        job.wait = Some(LibraryActionCodes::SOULSEEK_OFFLINE.to_string());
    });
    let started = Arc::new(tokio::sync::Notify::new());
    let tell = started.clone();
    let apply: Apply = Arc::new(move |_| {
        tell.notify_one();
        async { outcome(LibraryActionState::Applied, "Upgraded") }.boxed()
    });
    let mut seams = seams(2, apply, Arc::default());
    // Whether slskd can be used goes through Mornye when slskd cannot; that read never ends here.
    seams.soulseek_offline = Arc::new(|| futures::future::pending().boxed());
    let worker = Arc::new(UpgradeWorker::with_seams(queue.clone(), seams, None, None, None));
    let ct = CancellationToken::new();
    let ticking = {
        let (worker, ct) = (worker.clone(), ct.clone());
        tokio::spawn(async move { worker.tick(&ct).await })
    };

    // The read never ends, so a tick that waits for it never starts the song.
    let ran = tokio::time::timeout(Duration::from_secs(30), started.notified()).await;
    ticking.abort();

    assert!(ran.is_ok(), "the ready song waited for the read");
}

#[tokio::test]
async fn a_job_waiting_for_a_mornye_that_does_not_answer_says_so_and_goes_back_once_it_can() {
    let queue = Arc::new(UpgradeQueue::new());
    queue.add(asks(&["a"]), "alice", "app", None);
    let offline = Arc::new(AtomicBool::new(true));
    let first = Arc::new(AtomicBool::new(true));
    let apply: Apply = Arc::new(move |_| {
        let out = first.swap(false, Ordering::SeqCst);
        async move {
            if out {
                LibraryActionOutcome {
                    code: Some(LibraryActionCodes::MORNYE_OUT.to_string()),
                    ..outcome(LibraryActionState::Failed, "Mornye is not answering.")
                }
            } else {
                outcome(LibraryActionState::Applied, "Upgraded")
            }
        }
        .boxed()
    });
    let worker = worker(&queue, 1, apply, Some(offline.clone()));
    let ct = CancellationToken::new();

    worker.tick(&ct).await;
    worker.drain().await;
    let job = queue.snapshot().remove(0);
    assert_eq!(job.state, UpgradeStates::WAITING);
    assert_eq!(
        job.detail.as_deref(),
        Some("Waiting for Mornye, which is not answering or cannot download now")
    );

    offline.store(false, Ordering::SeqCst);
    worker.tick(&ct).await;
    worker.drain().await;
    assert_eq!(queue.snapshot().remove(0).state, UpgradeStates::UPGRADED);
}

#[test]
fn a_kept_jobs_hold_and_scout_mark_survive_a_restart() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("upgrades.json");
    let until = Utc.with_ymd_and_hms(2026, 11, 1, 12, 0, 0).unwrap();
    let hold = MornyeHold {
        labels: vec!["A".to_string()],
        holding: vec!["A".to_string(), "A two".to_string()],
        url: "http://spotiflac:8000".to_string(),
        ..MornyeHold::until(until)
    };
    {
        let before = UpgradeQueue::with_path(Some(path.clone()));
        before.add(asks(&["a"]), "alice", "app", None);
        before.update("a", |job| {
            job.state = UpgradeStates::WAITING.to_string();
            job.wait = Some(LibraryActionCodes::MORNYE_KEPT.to_string());
            job.mornye_hold = Some(hold.clone());
            job.mornye_scout = true;
        });
    }
    let job = UpgradeQueue::with_path(Some(path)).snapshot().remove(0);
    assert_eq!(job.mornye_hold, Some(hold));
    assert_eq!(job.wait.as_deref(), Some(LibraryActionCodes::MORNYE_KEPT));
    assert!(job.mornye_scout);
}

#[test]
fn outcomes_map_on_the_code_not_the_words() {
    let cases = [
        (LibraryActionState::Applied, None, UpgradeStates::UPGRADED),
        (LibraryActionState::Rehearsed, None, UpgradeStates::REHEARSED),
        (
            LibraryActionState::FolderUnavailable,
            Some(LibraryActionCodes::MUSIC_FOLDER_UNAVAILABLE),
            UpgradeStates::WAITING,
        ),
        (
            LibraryActionState::FolderUnavailable,
            Some(LibraryActionCodes::POOL_FOLDER_UNAVAILABLE),
            UpgradeStates::WAITING,
        ),
        (
            LibraryActionState::Failed,
            Some(LibraryActionCodes::SOULSEEK_OFFLINE),
            UpgradeStates::WAITING,
        ),
        (
            LibraryActionState::Failed,
            Some(LibraryActionCodes::MORNYE_CHECK),
            UpgradeStates::WAITING,
        ),
        (
            LibraryActionState::Failed,
            Some(LibraryActionCodes::MORNYE_KEPT),
            UpgradeStates::WAITING,
        ),
        (
            LibraryActionState::Failed,
            Some(LibraryActionCodes::NO_REPLACEMENT),
            UpgradeStates::NOT_FOUND,
        ),
        (LibraryActionState::Skipped, None, UpgradeStates::SKIPPED),
        (LibraryActionState::Unresolved, None, UpgradeStates::FAILED),
        (LibraryActionState::Failed, None, UpgradeStates::FAILED),
    ];
    for (state, code, expected) in cases {
        let outcome = LibraryActionOutcome {
            code: code.map(str::to_string),
            ..outcome(state, "No Soulseek FLAC found, whatever")
        };
        assert_eq!(UpgradeWorker::state_for(&outcome), expected, "{state:?} {code:?}");
    }
}

#[tokio::test]
async fn the_replacements_download_is_written_on_the_job() {
    let queue = Arc::new(UpgradeQueue::new());
    queue.add(asks(&["a"]), "alice", "app", None);
    let apply: Apply = Arc::new(|request| {
        if let Some(queued) = &request.on_replacement_queued {
            queued("soulseek", "ext-1");
        }
        assert_eq!(request.action, LibraryAction::BetterQuality);
        assert_eq!(request.username, "alice");
        assert!(request.on_replacement_queued.is_some());
        async { outcome(LibraryActionState::Applied, "ok") }.boxed()
    });
    let worker = worker(&queue, 1, apply, None);
    worker.tick(&CancellationToken::new()).await;
    worker.drain().await;
    assert_eq!(
        queue.snapshot()[0].acquisition_key.as_deref(),
        Some("soulseek:ext-1")
    );
}

#[tokio::test]
async fn a_song_with_no_copy_anywhere_is_not_retried_by_the_weekly_run() {
    let store = Arc::new(QualityUpgradeStore::new());
    let queue = Arc::new(UpgradeQueue::new());
    queue.add(
        vec![UpgradeAsk {
            navidrome_id: "a".into(),
            attempt_key: Some("Artist/a.mp3|100".into()),
            ..Default::default()
        }],
        "alice",
        "page",
        None,
    );
    let apply: Apply = Arc::new(|_| {
        async {
            LibraryActionOutcome {
                code: Some(LibraryActionCodes::NO_REPLACEMENT.to_string()),
                ..outcome(LibraryActionState::Failed, "nothing")
            }
        }
        .boxed()
    });
    let worker = Arc::new(UpgradeWorker::with_seams(
        queue.clone(),
        seams(1, apply, Arc::default()),
        None,
        Some(store.clone()),
        None,
    ));
    worker.tick(&CancellationToken::new()).await;
    worker.drain().await;
    assert!(store.snapshot().attempts.contains_key("Artist/a.mp3|100"));
    assert_eq!(
        queue.snapshot()[0].detail.as_deref(),
        Some("No lossless copy of this song on Soulseek right now. Your copy is unchanged.")
    );
}

/// `AudioFixtures.Mp3`: twenty silent MPEG-1 Layer III frames, 128 kbps, 44.1 kHz.
fn mp3() -> Vec<u8> {
    let mut bytes = vec![0u8; 417 * 20];
    for frame in 0..20 {
        bytes[frame * 417..frame * 417 + 4].copy_from_slice(&[0xFF, 0xFB, 0x90, 0x64]);
    }
    bytes
}

/// A FLAC file of only a STREAMINFO block describing `seconds` of 16-bit stereo, no frames.
fn flac_of(seconds: u64) -> Vec<u8> {
    let mut bytes = b"fLaC".to_vec();
    bytes.extend_from_slice(&[0x80, 0x00, 0x00, 0x22]);
    bytes.extend_from_slice(&[0x10, 0x00, 0x10, 0x00]);
    bytes.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    let packed: u64 = (44100u64 << 44) | (1u64 << 41) | (15u64 << 36) | (44100u64 * seconds);
    bytes.extend_from_slice(&packed.to_be_bytes());
    bytes.extend_from_slice(&[0u8; 16]);
    bytes
}

fn soulseek(settings: SoulseekSettings) -> Arc<SettingsStore> {
    Arc::new(SettingsStore::for_tests(AppSettings {
        soulseek: settings,
        ..Default::default()
    }))
}

fn idle_seams() -> UpgradeWorkerSeams {
    seams(
        1,
        Arc::new(|_| async { outcome(LibraryActionState::Failed, "unused") }.boxed()),
        Arc::default(),
    )
}

#[test]
fn an_upgrade_says_what_changed_and_what_it_passed() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let new_file = dir.path().join("Song.flac");
    std::fs::write(&new_file, flac_of(200)).expect("written");
    let kept = dir.path().join(".octo-trash").join("2026-10-03").join("Song.mp3");
    std::fs::create_dir_all(kept.parent().expect("a folder")).expect("created");
    std::fs::write(&kept, mp3()).expect("written");
    let settings = soulseek(SoulseekSettings {
        verify_downloads: true,
        acoust_id_api_key: "key".into(),
        detect_transcodes: true,
        ..Default::default()
    });
    let worker = UpgradeWorker::with_seams(
        Arc::new(UpgradeQueue::new()),
        idle_seams(),
        None,
        None,
        Some(settings),
    );

    let result = worker.report(
        &LibraryActionOutcome {
            new_path: Some(new_file.to_string_lossy().into_owned()),
            quarantine_path: Some(kept.to_string_lossy().into_owned()),
            ..outcome(LibraryActionState::Applied, "Replaced.")
        },
        &UpgradeJob {
            started_utc: Some(Utc::now() - chrono::TimeDelta::seconds(68)),
            ..Default::default()
        },
    );

    assert_eq!(result.after.as_deref(), Some("FLAC 16-bit 44.1 kHz"));
    assert!(
        result.before.as_deref().is_some_and(|b| b.starts_with("MP3")),
        "{:?}",
        result.before
    );
    assert_eq!(result.new_file.as_deref(), Some("Song.flac"));
    assert_eq!(result.kept_at.as_deref(), Some(".octo-trash/2026-10-03"));
    assert_eq!(
        result.checks,
        [
            "the same length",
            "AcoustID: the same recording",
            "the spectrum: really lossless, not a converted MP3"
        ]
    );
    let seconds = result.seconds.expect("timed");
    assert!((67.0..=70.0).contains(&seconds), "{seconds}");
}

#[test]
fn without_acoust_id_the_report_does_not_claim_it() {
    let settings = soulseek(SoulseekSettings {
        verify_downloads: false,
        detect_transcodes: true,
        ..Default::default()
    });
    let worker = UpgradeWorker::with_seams(
        Arc::new(UpgradeQueue::new()),
        idle_seams(),
        None,
        None,
        Some(settings),
    );
    let result = worker.report(
        &outcome(LibraryActionState::Applied, "ok"),
        &UpgradeJob::default(),
    );
    assert!(!result.checks.iter().any(|check| check.contains("AcoustID")));
}

/// With a key set but AcoustID not usable now (a user key needed and none connected), the report
/// claims no AcoustID check: none ran.
#[test]
fn with_acoust_id_unusable_the_report_does_not_claim_it() {
    let settings = soulseek(SoulseekSettings {
        verify_downloads: true,
        acoust_id_api_key: "key".into(),
        ..Default::default()
    });
    let worker = UpgradeWorker::with_seams(
        Arc::new(UpgradeQueue::new()),
        UpgradeWorkerSeams {
            acoust_id_on: Arc::new(|| false),
            ..idle_seams()
        },
        None,
        None,
        Some(settings),
    );
    let result = worker.report(
        &outcome(LibraryActionState::Applied, "ok"),
        &UpgradeJob::default(),
    );
    assert!(!result.checks.iter().any(|check| check.starts_with("AcoustID")));
    assert!(
        result
            .checks
            .contains(&"Same recording by sound (no AcoustID account)".to_string())
    );
}

/// A picked copy skips the sound comparison, so its report claims none while AcoustID is unusable.
#[test]
fn a_picked_copy_claims_no_sound_check_while_acoust_id_is_unusable() {
    let settings = soulseek(SoulseekSettings {
        verify_downloads: true,
        ..Default::default()
    });
    let worker = UpgradeWorker::with_seams(
        Arc::new(UpgradeQueue::new()),
        UpgradeWorkerSeams {
            acoust_id_on: Arc::new(|| false),
            ..idle_seams()
        },
        None,
        None,
        Some(settings),
    );
    let job = UpgradeJob {
        pick: Some(PickedCopy {
            source: "Soulseek".into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    let result = worker.report(&outcome(LibraryActionState::Applied, "ok"), &job);
    assert!(!result.checks.iter().any(|check| check.contains("sound")));
    assert!(!result.checks.iter().any(|check| check.contains("AcoustID")));
}

// ---- The state file, the limit and the words ---------------------------------------------

/// The state file reads and writes back byte for byte.
#[test]
fn the_upgrades_fixture_round_trips_byte_for_byte() {
    let original = std::fs::read(fixture("upgrades.json")).expect("the fixture");
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("upgrades.json");
    std::fs::write(&path, &original).expect("copied");

    // The fixture was written on 2026-10-03; read it on that day, so its finished jobs are
    // still inside the keep window whatever day the test runs.
    let written = Utc.with_ymd_and_hms(2026, 10, 3, 12, 0, 0).unwrap();
    let queue = UpgradeQueue::with_path(Some(path.clone())).with_clock(Clock::fixed(written));
    // Add always writes, even when nothing was asked.
    queue.add(Vec::new(), "nobody", "app", None);
    assert_eq!(
        String::from_utf8(std::fs::read(&path).expect("written")).expect("text"),
        String::from_utf8(original).expect("text")
    );
    let jobs = queue.snapshot();
    assert_eq!(jobs[0].result.as_ref().and_then(|r| r.seconds), Some(269.0));
}

/// A file that cannot be read starts an empty queue (it is not set aside) and is overwritten on
/// the next change.
#[test]
fn an_unreadable_file_starts_an_empty_queue() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("upgrades.json");
    std::fs::write(&path, "{ not json").expect("written");
    let queue = UpgradeQueue::with_path(Some(path.clone()));
    assert!(queue.snapshot().is_empty());
    assert_eq!(std::fs::read_dir(dir.path()).expect("listed").count(), 1);
    queue.add(asks(&["a"]), "alice", "app", None);
    assert!(
        std::fs::read_to_string(&path)
            .expect("read")
            .starts_with("[{\"NavidromeId\":\"a\"")
    );
}

#[test]
fn a_full_queue_refuses_with_a_reason() {
    let queue = UpgradeQueue::new();
    let many: Vec<UpgradeAsk> = (0..UpgradeQueue::MAX_OPEN_JOBS)
        .map(|i| ask(&i.to_string()))
        .collect();
    queue.add(many, "alice", "app", None);
    let (jobs, refused) = queue.add(asks(&["x", "y", "0"]), "alice", "app", None);
    assert_eq!(jobs.len(), 1, "the queued one answers as it stands");
    assert_eq!(
        refused.as_deref(),
        Some("2 songs were left out: 5000 are already waiting.")
    );
}

#[test]
fn kept_folders_and_sizes_keep_their_text() {
    assert_eq!(
        kept_folder("/music/.octo-trash/2026-10-03/a/b.mp3"),
        ".octo-trash/2026-10-03/a"
    );
    assert_eq!(kept_folder("/music/Kept/b.mp3"), "/music/Kept");
    assert_eq!(size(Some(31_457_280)), ", 30.0 MB");
    assert_eq!(size(Some(8_650_752)), ", 8.3 MB");
    assert_eq!(size(Some(0)), "");
    assert_eq!(size(None), "");
}

/// The journal name of each job's request, by navidrome id, with Show who asked `show` (no
/// settings for None). Each job is `(id, origin, picked)`, asked by alice.
async fn journal_names(show: Option<bool>, jobs: &[(&str, &str, bool)]) -> Vec<(String, JournalName)> {
    let queue = Arc::new(UpgradeQueue::new());
    for (id, origin, picked) in jobs {
        let mut asked = ask(id);
        if *picked {
            asked.pick = Some(PickedCopy {
                source: "Soulseek".into(),
                ..Default::default()
            });
        }
        queue.add(vec![asked], "alice", origin, None);
    }
    let seen: Arc<Mutex<Vec<(String, JournalName)>>> = Arc::default();
    let record = seen.clone();
    let apply: Apply = Arc::new(move |request| {
        record
            .lock()
            .push((request.navidrome_id.clone(), request.journal_name.clone()));
        async { outcome(LibraryActionState::Skipped, "Recorded.") }.boxed()
    });
    let settings = show.map(|on| {
        let mut settings = AppSettings::default();
        settings.subsonic.record_requested_by = on;
        Arc::new(SettingsStore::for_tests(settings))
    });
    let worker = Arc::new(UpgradeWorker::with_seams(
        queue.clone(),
        seams(16, apply, Arc::default()),
        None,
        None,
        settings,
    ));
    worker.tick(&CancellationToken::new()).await;
    worker.drain().await;
    let mut seen = seen.lock().clone();
    seen.sort_by(|a, b| a.0.cmp(&b.0));
    seen
}

/// A replacement Octo started after someone's download (a heart's, a recheck's, a family
/// request's) is written with no name while Show who asked is off and with the asker while it is
/// on; a job the person queued (`app`, `page`, `find`), a copy they picked, and every job of a
/// runner with no settings keep the asker as before.
#[tokio::test]
async fn a_replacement_octo_started_after_a_download_keeps_its_asker_off_the_record_while_show_who_asked_is_off()
 {
    let jobs = [
        ("a-heart", "heart", false),
        ("b-recheck", "recheck", false),
        ("c-request", "request", false),
        ("d-app", "app", false),
        ("e-page", "page", false),
        ("f-find", "find", false),
        ("g-picked", "heart", true),
    ];
    let named = |id: &str, name: JournalName| (id.to_string(), name);
    let shown = |name: Option<&str>| JournalName::Shown(name.map(str::to_string));

    assert_eq!(
        journal_names(Some(false), &jobs).await,
        [
            named("a-heart", shown(None)),
            named("b-recheck", shown(None)),
            named("c-request", shown(None)),
            named("d-app", JournalName::Asker),
            named("e-page", JournalName::Asker),
            named("f-find", JournalName::Asker),
            named("g-picked", JournalName::Asker),
        ]
    );
    assert_eq!(
        journal_names(Some(true), &jobs).await,
        [
            named("a-heart", shown(Some("alice"))),
            named("b-recheck", shown(Some("alice"))),
            named("c-request", shown(Some("alice"))),
            named("d-app", JournalName::Asker),
            named("e-page", JournalName::Asker),
            named("f-find", JournalName::Asker),
            named("g-picked", JournalName::Asker),
        ]
    );
    let unset = journal_names(None, &jobs).await;
    assert_eq!(unset.len(), 7);
    assert!(
        unset.iter().all(|(_, name)| *name == JournalName::Asker),
        "{unset:?}"
    );
}

#[tokio::test]
async fn folder_unavailable_keeps_job_waiting_separately_from_soulseek_and_requeues_on_reopen() {
    use crate::services::common::download_picks::PickedCopy;
    use crate::services::gate::test_kit::{ScriptedChecker, TestGate};

    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path().join("music");
    std::fs::create_dir_all(&root).expect("music dir");
    let test_gate = TestGate::new(root.clone(), dir.path().join("pool"));
    let checker = Arc::new(ScriptedChecker::new(root.clone(), dir.path().join("pool")));
    checker.set_wait(Target::MusicRoot, "The music folder is not answering.", false);
    test_gate.gate.set_checker(checker.clone());

    let queue = Arc::new(UpgradeQueue::new());
    let pick = PickedCopy {
        source: "Soulseek".into(),
        peer: Some("peer-1".into()),
        file: Some("Artist/Song.flac".into()),
        size: 1024,
        format: Some("flac".into()),
        bit_rate: None,
        bit_depth: Some(16),
        sample_rate: Some(44_100),
        length: Some(200),
        release_guid: None,
        indexer_id: None,
        release_title: None,
        anyway: None,
        wrong_version: false,
    };
    queue.add(
        vec![UpgradeAsk {
            navidrome_id: "song-a".into(),
            title: Some("Song A".into()),
            artist: Some("Artist".into()),
            pick: Some(pick.clone()),
            ..Default::default()
        }],
        "alice",
        "find",
        None,
    );

    let calls = Arc::new(AtomicUsize::new(0));
    let seen_picked_id = Arc::new(Mutex::new(None));
    let calls_ref = Arc::clone(&calls);
    let picked_ref = Arc::clone(&seen_picked_id);
    let apply: Apply = Arc::new(move |request| {
        let n = calls_ref.fetch_add(1, Ordering::SeqCst);
        *picked_ref.lock() = request.picked_id.clone();
        async move {
            if n == 0 {
                LibraryActionOutcome {
                    code: Some(LibraryActionCodes::MUSIC_FOLDER_UNAVAILABLE.to_string()),
                    ..outcome(
                        LibraryActionState::FolderUnavailable,
                        "The music folder is not answering.",
                    )
                }
            } else {
                outcome(LibraryActionState::Applied, "Replaced.")
            }
        }
        .boxed()
    });
    let worker = Arc::new(
        UpgradeWorker::with_seams(queue.clone(), seams(1, apply, Arc::default()), None, None, None)
            .with_gate_parts(Some(test_gate.parts())),
    );

    // First tick hits FolderUnavailable: job stays WAITING with its pick intact.
    assert_eq!(worker.tick(&CancellationToken::new()).await, 1);
    worker.drain().await;
    let job = queue.snapshot()[0].clone();
    assert_eq!(job.state, UpgradeStates::WAITING);
    assert_eq!(
        job.wait.as_deref(),
        Some(LibraryActionCodes::MUSIC_FOLDER_UNAVAILABLE)
    );
    assert_eq!(job.pick, Some(pick));
    assert_eq!(
        seen_picked_id.lock().as_deref(),
        Some("slsk:peer-1:Artist/Song.flac")
    );
    assert_eq!(queue.folder_waits(), vec![Target::MusicRoot]);

    // Soulseek is online, yet the music root is still closed: tick must not requeue or retry.
    assert_eq!(queue.requeue(), 0);
    assert_eq!(worker.tick(&CancellationToken::new()).await, 0);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Reopen the music root and run one passing check so last_answer becomes Pass.
    checker.set_pass(Target::MusicRoot);
    let gate_inner = Arc::clone(&test_gate.gate);
    test_gate
        .gate
        .run_root(|mut unlocked| async move {
            let _ = gate_inner
                .check_now(
                    &mut unlocked,
                    Target::MusicRoot,
                    &crate::services::gate::GateCancel::none(),
                )
                .await;
        })
        .await;

    // Next tick sees Pass, requeues the folder-waiting job, and finishes Upgraded.
    assert_eq!(worker.tick(&CancellationToken::new()).await, 1);
    worker.drain().await;
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(queue.snapshot()[0].state, UpgradeStates::UPGRADED);
    assert!(queue.folder_waits().is_empty());
}

#[tokio::test]
async fn background_better_quality_waits_on_closed_root_and_finishes_on_reopen() {
    use octo_core::settings::{LibraryActionDefinition, LibraryActionSettings, SubsonicSettings};
    use serde_json::json;
    use wiremock::matchers::any;

    use crate::services::gate::test_kit::ScriptedChecker;
    use crate::services::library::library_action_journal::LibraryActionJournal;
    use crate::services::library::library_action_test_support::{Extras, executor, store};

    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path().join("music");
    let config = dir.path().join("config");
    std::fs::create_dir_all(root.join("Artist")).expect("music dir");
    std::fs::create_dir_all(&config).expect("config dir");
    let song = root.join("Artist/Song.mp3");
    std::fs::write(&song, mp3()).expect("song written");
    let song_len = std::fs::metadata(&song).expect("stat").len() as i64;

    let navidrome = MockServer::builder().start().await;
    Mock::given(path("/auth/login"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"token": "jwt", "isAdmin": true, "username": "admin"})),
        )
        .mount(&navidrome)
        .await;
    Mock::given(path("/api/song/nd-bg"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "nd-bg",
            "path": "Artist/Song.mp3",
            "size": song_len,
            "title": "Song",
            "artist": "Artist",
            "album": "Album",
            "suffix": "mp3",
            "duration": 100
        })))
        .mount(&navidrome)
        .await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&navidrome)
        .await;

    let settings = store(AppSettings {
        library_actions: LibraryActionSettings {
            enabled: true,
            dry_run: false,
            allowed_users: vec!["alice".into()],
            actions: vec![LibraryActionDefinition {
                action: LibraryAction::BetterQuality,
                enabled: true,
                ..Default::default()
            }],
            ..Default::default()
        },
        subsonic: SubsonicSettings {
            url: Some(navidrome.uri()),
            admin_username: Some("admin".into()),
            admin_password: Some("secret".into()),
            auto_detect_download_path: false,
            ..Default::default()
        },
        ..Default::default()
    });
    settings.set_raw("Library:DownloadPath", Some(&root.to_string_lossy()));

    let journal_path = config.join("library-actions.json");
    let journal = Arc::new(LibraryActionJournal::with_path(Some(journal_path.clone())));
    let acq_queue = Arc::new(crate::services::common::TrackAcquisitionQueue::new());
    let consumer_stop = CancellationToken::new();
    let consumer = {
        let acq_queue = Arc::clone(&acq_queue);
        let stop = consumer_stop.clone();
        tokio::spawn(async move {
            while let Some(req) = acq_queue.dequeue(&stop).await {
                acq_queue.release(&req);
                req.completion
                    .try_set_error(anyhow::anyhow!("no replacement found"));
            }
        })
    };
    let exec = executor(
        &settings,
        Extras {
            journal: Some(journal.clone()),
            queue: Some(acq_queue),
            ..Default::default()
        },
    );
    let checker = Arc::new(ScriptedChecker::new(root.clone(), dir.path().join("pool")));
    checker.set_wait(Target::MusicRoot, "The music folder is not answering.", false);
    exec.gate_parts().gate.set_checker(checker.clone());

    let queue = Arc::new(UpgradeQueue::new());
    queue.add(asks(&["nd-bg"]), "alice", "app", None);
    let worker = Arc::new(
        UpgradeWorker::with_seams(
            queue.clone(),
            UpgradeWorkerSeams {
                apply: apply_with(exec.clone()),
                ..idle_seams()
            },
            None,
            None,
            Some(settings.clone()),
        )
        .with_gate_parts(Some(exec.gate_parts())),
    );

    // Closed before touch: executor returns FolderUnavailable, nothing is journaled (0 entries,
    // no state 7 on disk), and the upgrade job waits on the music root.
    assert_eq!(worker.tick(&CancellationToken::new()).await, 1);
    worker.drain().await;
    let job = queue.snapshot()[0].clone();
    assert_eq!(job.state, UpgradeStates::WAITING);
    assert_eq!(
        job.wait.as_deref(),
        Some(LibraryActionCodes::MUSIC_FOLDER_UNAVAILABLE)
    );
    assert!(
        journal.recent(10).is_empty(),
        "FolderUnavailable must leave zero journal entries"
    );
    journal.flush();
    if let Ok(raw) = std::fs::read_to_string(&journal_path) {
        assert!(
            !raw.contains("\"State\":7"),
            "state 7 must never serialize to the journal: {raw}"
        );
    }

    // Reopen the music root and let one check pass: the job requeues and runs against the open root.
    checker.set_pass(Target::MusicRoot);
    let gate = exec.gate_parts().gate;
    let gate_inner = Arc::clone(&gate);
    gate.run_root(|mut unlocked| async move {
        let _ = gate_inner
            .check_now(
                &mut unlocked,
                Target::MusicRoot,
                &crate::services::gate::GateCancel::none(),
            )
            .await;
    })
    .await;

    assert_eq!(worker.tick(&CancellationToken::new()).await, 1);
    worker.drain().await;
    assert_ne!(
        queue.snapshot()[0].state,
        UpgradeStates::WAITING,
        "reopened root advances the waiting upgrade job"
    );
    consumer_stop.cancel();
    let _ = consumer.await;
    journal.shutdown();
}

#[tokio::test]
async fn pool_folder_unavailable_uses_members_folder_vocabulary() {
    let queue = Arc::new(UpgradeQueue::new());
    queue.add(asks(&["a"]), "alice", "app", None);
    let apply: Apply = Arc::new(|_| {
        async {
            LibraryActionOutcome {
                state: LibraryActionState::FolderUnavailable,
                detail: None,
                code: Some(LibraryActionCodes::POOL_FOLDER_UNAVAILABLE.to_string()),
                ..LibraryActionOutcome::default()
            }
        }
        .boxed()
    });
    let worker = worker(&queue, 1, apply, None);
    worker.tick(&CancellationToken::new()).await;
    worker.drain().await;
    let job = queue.snapshot().remove(0);
    assert_eq!(job.state, UpgradeStates::WAITING);
    assert_eq!(job.detail.as_deref(), Some("Waiting for the members folder"));
}

// ---- Dashboard asks ------------------------------------------------------------------------

fn mark_of(queue: &UpgradeQueue, id: &str) -> Option<Via> {
    queue
        .snapshot()
        .into_iter()
        .find(|job| job.navidrome_id == id)
        .and_then(|job| job.via)
}

/// T-R2e. A dashboard ask for a song with an open heart job that has no pick takes that job over:
/// one job, marked as the dashboard's, its asker and origin unchanged; the admin may then change
/// its pick; and it runs with a dashboard policy that names the person who hearted. Fails without
/// the change because `add` answers the open job untouched, `replace_pick` refuses anyone but the
/// asker, and the runner resolves the asker's app gates.
#[tokio::test]
async fn a_dashboard_ask_takes_over_an_open_heart_job_and_runs_it_as_the_dashboard() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("upgrades.json");
    let queue = Arc::new(UpgradeQueue::with_path(Some(path.clone())));
    queue.add(asks(&["a"]), "hana", "heart", None);
    let admin = DashboardAdmin::for_test("root");

    let (jobs, refused) = queue.add(asks(&["a"]), "root", "page", Some(&admin));
    assert!(refused.is_none());
    assert_eq!(jobs.len(), 1);
    assert_eq!(
        (jobs[0].requested_by.as_str(), jobs[0].origin.as_str()),
        ("hana", "heart")
    );
    assert_eq!(jobs[0].via, Some(Via::Dashboard));
    assert_eq!(queue.snapshot().len(), 1);
    let text = std::fs::read_to_string(&path).expect("the queue file");
    assert!(text.contains("\"Via\""), "{text}");

    let pick = PickedCopy {
        source: "Soulseek".into(),
        ..Default::default()
    };
    assert!(queue.replace_pick("a", "root", pick.clone(), None).is_none());
    let picked = queue
        .replace_pick("a", "root", pick, Some(&admin))
        .expect("the admin may change the pick");
    assert_eq!(picked.requested_by, "hana");
    assert_eq!(picked.via, Some(Via::Dashboard));

    let heard: Arc<Mutex<Option<(bool, Option<String>, String, JournalName)>>> = Arc::default();
    let record = heard.clone();
    let apply: Apply = Arc::new(move |request| {
        let seen = (
            request.policy.from_dashboard(),
            request.policy.user().map(str::to_string),
            request.username.clone(),
            request.journal_name.clone(),
        );
        *record.lock() = Some(seen);
        async { outcome(LibraryActionState::Skipped, "Recorded.") }.boxed()
    });
    let worker = worker(&queue, 1, apply, None);
    worker.tick(&CancellationToken::new()).await;
    worker.drain().await;
    let (from_dashboard, user, username, name) = heard.lock().clone().expect("the job ran");
    assert!(from_dashboard);
    assert_eq!(user.as_deref(), Some("hana"));
    assert_eq!(username, "hana");
    assert_eq!(name, JournalName::Asker);
}

/// T-R2e. A dashboard pick that replaces the pick on the admin's own open app job moves that job
/// onto the dashboard path; a dashboard pick on someone else's unmarked job is refused and leaves
/// it unmarked. Fails without the change because `replace_pick` never sets `via`, and with a
/// takeover rule that skipped the mark check the second pick would pass.
#[test]
fn a_dashboard_pick_on_the_admins_own_app_job_marks_it() {
    let queue = UpgradeQueue::new();
    let mut asked = ask("a");
    asked.pick = Some(PickedCopy {
        source: "Soulseek".into(),
        ..Default::default()
    });
    queue.add(vec![asked], "root", "find", None);
    assert_eq!(mark_of(&queue, "a"), None);
    let admin = DashboardAdmin::for_test("root");
    let pick = PickedCopy {
        source: "Lidarr".into(),
        ..Default::default()
    };
    let moved = queue.replace_pick("a", "root", pick.clone(), Some(&admin));
    assert!(moved.is_some());
    assert_eq!(mark_of(&queue, "a"), Some(Via::Dashboard));

    queue.add(asks(&["b"]), "alice", "app", None);
    let refused = queue.replace_pick("b", "root", pick, Some(&admin));
    assert!(refused.is_none());
    assert_eq!(mark_of(&queue, "b"), None);
}

/// T-R2e. A dashboard ask leaves a job that already has a pick, or is running, as it is, and marks
/// only the new job; the mark is written to the file once and read back after a restart. Fails
/// without the change if the takeover skipped its pick or state check, or `via` were not kept on
/// disk.
#[test]
fn a_dashboard_ask_leaves_picked_or_running_jobs_alone_and_its_mark_survives_a_restart() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("upgrades.json");
    let queue = UpgradeQueue::with_path(Some(path.clone()));
    queue.add(asks(&["r"]), "hana", "heart", None);
    assert_eq!(queue.take_next().expect("a job").navidrome_id, "r");
    let mut asked = ask("p");
    asked.pick = Some(PickedCopy {
        source: "Soulseek".into(),
        ..Default::default()
    });
    queue.add(vec![asked], "hana", "find", None);
    let admin = DashboardAdmin::for_test("root");

    let (jobs, _) = queue.add(asks(&["p", "r", "n"]), "root", "page", Some(&admin));
    assert_eq!(jobs.len(), 3);
    assert_eq!(mark_of(&queue, "p"), None);
    assert_eq!(mark_of(&queue, "r"), None);
    assert_eq!(mark_of(&queue, "n"), Some(Via::Dashboard));
    let text = std::fs::read_to_string(&path).expect("the queue file");
    assert_eq!(text.matches("\"Via\"").count(), 1, "{text}");
    assert!(text.contains("\"dashboard\""), "{text}");

    let again = UpgradeQueue::with_path(Some(path));
    assert_eq!(mark_of(&again, "n"), Some(Via::Dashboard));
}

#[test]
fn finished_jobs_prune_and_persist_on_snapshot_add_and_finish_run() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("upgrades.json");
    let t0 = Utc.with_ymd_and_hms(2026, 11, 1, 0, 0, 0).unwrap();
    let now = Arc::new(Mutex::new(t0));
    let clock = {
        let now = now.clone();
        Clock::new(move || *now.lock())
    };
    let queue = UpgradeQueue::with_path(Some(path.clone())).with_clock(clock);
    queue.add(asks(&["old-a", "old-b", "open-c"]), "alice", "app", None);
    queue.finish_run("old-a", |job| job.state = UpgradeStates::UPGRADED.to_string());
    queue.finish_run("old-b", |job| job.state = UpgradeStates::FAILED.to_string());

    // Advance past KEEP_FINISHED: snapshot() must prune old finished jobs AND persist to disk.
    *now.lock() = t0 + UpgradeQueue::KEEP_FINISHED + TimeDelta::minutes(1);
    let snap = queue.snapshot();
    assert_eq!(snap.len(), 1);
    assert_eq!(snap[0].navidrome_id, "open-c");

    // Verify upgrades.json on disk no longer contains old-a or old-b.
    let disk = std::fs::read_to_string(&path).expect("read upgrades.json");
    assert!(!disk.contains("old-a"));
    assert!(!disk.contains("old-b"));
    assert!(disk.contains("open-c"));

    // Finish open-c, advance past KEEP_FINISHED, then add() a new job -> old finished job pruned too.
    queue.finish_run("open-c", |job| job.state = UpgradeStates::UPGRADED.to_string());
    *now.lock() += UpgradeQueue::KEEP_FINISHED + TimeDelta::minutes(1);
    queue.add(asks(&["fresh"]), "alice", "app", None);
    let disk2 = std::fs::read_to_string(&path).expect("read upgrades.json");
    assert!(!disk2.contains("open-c"));
    assert!(disk2.contains("fresh"));
}

#[test]
fn finished_jobs_above_cap_evict_oldest_by_updated_utc_without_touching_open_jobs() {
    let t0 = Utc.with_ymd_and_hms(2026, 11, 1, 0, 0, 0).unwrap();
    let queue = UpgradeQueue::new().with_clock(Clock::fixed(t0));
    {
        let mut jobs = queue.jobs.lock();
        jobs.set(
            "open-1".into(),
            UpgradeJob {
                navidrome_id: "open-1".into(),
                state: UpgradeStates::QUEUED.to_string(),
                queued_utc: t0 - TimeDelta::hours(100),
                updated_utc: t0 - TimeDelta::hours(100),
                ..Default::default()
            },
        );
        for i in 0..(UpgradeQueue::MAX_FINISHED_JOBS + 50) {
            let id = format!("fin-{i:04}");
            let ts = t0 + TimeDelta::seconds(i as i64);
            jobs.set(
                id.clone(),
                UpgradeJob {
                    navidrome_id: id,
                    state: UpgradeStates::UPGRADED.to_string(),
                    queued_utc: ts,
                    updated_utc: ts,
                    ..Default::default()
                },
            );
        }
    }

    let snap = queue.snapshot();
    assert_eq!(snap.len(), UpgradeQueue::MAX_FINISHED_JOBS + 1);
    assert!(snap.iter().any(|j| j.navidrome_id == "open-1"));
    assert!(!snap.iter().any(|j| j.navidrome_id == "fin-0000"));
    assert!(!snap.iter().any(|j| j.navidrome_id == "fin-0049"));
    assert!(snap.iter().any(|j| j.navidrome_id == "fin-0050"));
    assert!(snap.iter().any(|j| j.navidrome_id == "fin-2049"));
}
