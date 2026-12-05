use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use octo_core::settings::OwnLibrarySettings;
use parking_lot::Mutex;
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::services::own_library::state::{ScanNotice, ScanNoticeCell};
use crate::services::own_library::timer::ManualTimer;

const FIRST: &str = "2026-12-03T10:00:00Z";
const SECOND: &str = "2026-12-03T11:00:00Z";

fn notice(scanning: bool, last: &str) -> ScanNotice {
    ScanNotice {
        scanning,
        last_scan: Some(last.to_owned()),
    }
}

/// Navidrome as a script: each poll reads the next notice (the last repeats), each sync takes
/// the next step (then `Adopted`).
struct Scripted {
    scan: ScanNoticeCell,
    reads: Mutex<VecDeque<Result<ScanNotice, String>>>,
    steps: Mutex<VecDeque<FollowStep>>,
    synced: Mutex<Vec<SyncTrigger>>,
    calls: watch::Sender<(u64, u64)>,
}

#[async_trait]
impl NavidromeFollow for Scripted {
    async fn poll(&self) -> Result<(), String> {
        let read = {
            let mut reads = self.reads.lock();
            if reads.len() > 1 {
                reads.pop_front()
            } else {
                reads.front().cloned()
            }
        };
        self.calls.send_modify(|(polls, _)| *polls += 1);
        match read.expect("a scripted read") {
            Ok(notice) => {
                self.scan.set(notice);
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    async fn sync(&self, trigger: SyncTrigger) -> FollowStep {
        self.synced.lock().push(trigger);
        let step = self.steps.lock().pop_front().unwrap_or(FollowStep::Adopted);
        self.calls.send_modify(|(_, syncs)| *syncs += 1);
        step
    }
}

#[derive(Default)]
struct Hooks {
    unverified: AtomicBool,
    lines: Mutex<Vec<Option<String>>>,
    wholes_asked: AtomicUsize,
    after_sync: AtomicUsize,
}

#[async_trait]
impl FollowHooks for Hooks {
    async fn ready(&self) -> bool {
        !self.unverified.load(Ordering::SeqCst)
    }

    async fn synced(&self) {
        self.after_sync.fetch_add(1, Ordering::SeqCst);
    }

    fn line(&self, line: Option<String>) {
        self.lines.lock().push(line);
    }

    fn request_whole(&self) {
        self.wholes_asked.fetch_add(1, Ordering::SeqCst);
    }
}

struct Rig {
    navidrome: Arc<Scripted>,
    hooks: Arc<Hooks>,
    timer: Arc<ManualTimer>,
    kick: Arc<Notify>,
    wholes: watch::Sender<u64>,
    calls: watch::Receiver<(u64, u64)>,
    cancel: CancellationToken,
    task: JoinHandle<()>,
    _settings: watch::Sender<OwnLibrarySettings>,
}

const TIMES: FollowTimes = FollowTimes {
    idle_poll_ms: 60_000,
    busy_poll_ms: 2_000,
    settle_ms: 1_000,
};

fn rig(
    start: ScanNotice,
    reads: Vec<Result<ScanNotice, String>>,
    steps: Vec<FollowStep>,
    quick_minutes: i32,
    hooks: Hooks,
) -> Rig {
    let scan = ScanNoticeCell::new(start);
    let (calls_tx, calls) = watch::channel((0, 0));
    let navidrome = Arc::new(Scripted {
        scan: scan.clone(),
        reads: Mutex::new(reads.into()),
        steps: Mutex::new(steps.into()),
        synced: Mutex::new(Vec::new()),
        calls: calls_tx,
    });
    let hooks = Arc::new(hooks);
    let timer = ManualTimer::new();
    let kick = Arc::new(Notify::new());
    let (wholes, wholes_rx) = watch::channel(0);
    let own = OwnLibrarySettings {
        quick_scan_minutes: quick_minutes,
        ..Default::default()
    };
    let (settings, settings_rx) = watch::channel(own);
    let cancel = CancellationToken::new();
    let task = tokio::spawn(run(
        FollowDeps {
            follow: Arc::clone(&navidrome) as Arc<dyn NavidromeFollow>,
            hooks: Arc::clone(&hooks) as Arc<dyn FollowHooks>,
            scan,
            kick: Arc::clone(&kick),
            timer: Arc::clone(&timer) as Arc<dyn crate::services::own_library::timer::Timer>,
            times: TIMES,
            settings: settings_rx,
            wholes: wholes_rx,
        },
        cancel.clone(),
    ));
    Rig {
        navidrome,
        hooks,
        timer,
        kick,
        wholes,
        calls,
        cancel,
        task,
        _settings: settings,
    }
}

impl Rig {
    async fn polls(&mut self, count: u64) {
        self.calls
            .wait_for(|(polls, _)| *polls >= count)
            .await
            .expect("the follow runs");
    }

    async fn syncs(&mut self, count: u64) {
        self.calls
            .wait_for(|(_, syncs)| *syncs >= count)
            .await
            .expect("the follow runs");
    }

    /// Waits until the loop sleeps again, then moves its timer.
    async fn advance(&self, ms: u64) {
        self.timer.wait_sleepers(1).await;
        self.timer.advance(Duration::from_millis(ms));
    }

    fn synced(&self) -> Vec<SyncTrigger> {
        self.navidrome.synced.lock().clone()
    }

    async fn stop(self) {
        self.cancel.cancel();
        self.task.await.expect("the follow ends");
    }
}

#[tokio::test]
async fn a_scan_that_ends_syncs_once() {
    let mut rig = rig(
        notice(false, FIRST),
        vec![Ok(notice(true, FIRST)), Ok(notice(false, SECOND))],
        vec![],
        0,
        Hooks::default(),
    );
    rig.polls(1).await;
    rig.advance(TIMES.busy_poll_ms).await;
    rig.syncs(1).await;
    rig.advance(TIMES.idle_poll_ms).await;
    rig.polls(3).await;
    assert_eq!(rig.synced(), vec![SyncTrigger::ScanEnded]);
    assert_eq!(rig.hooks.after_sync.load(Ordering::SeqCst), 1);
    assert_eq!(rig.hooks.lines.lock().last(), Some(&None));
    rig.stop().await;
}

#[tokio::test]
async fn while_scanning_the_follow_polls_at_the_busy_pace() {
    let mut rig = rig(
        notice(false, FIRST),
        vec![Ok(notice(true, FIRST))],
        vec![],
        0,
        Hooks::default(),
    );
    rig.polls(1).await;
    rig.advance(TIMES.busy_poll_ms).await;
    rig.polls(2).await;
    rig.advance(TIMES.busy_poll_ms).await;
    rig.polls(3).await;
    assert!(rig.synced().is_empty(), "no sync while Navidrome scans");
    rig.stop().await;
}

#[tokio::test]
async fn needs_pass_asks_a_whole_pass_and_syncs_when_it_ends() {
    let mut rig = rig(
        ScanNotice::default(),
        vec![Ok(notice(false, FIRST))],
        vec![FollowStep::NeedsPass, FollowStep::Adopted],
        0,
        Hooks::default(),
    );
    rig.syncs(1).await;
    assert_eq!(rig.hooks.wholes_asked.load(Ordering::SeqCst), 1);

    rig.wholes.send_replace(1);
    rig.syncs(2).await;
    assert_eq!(rig.synced(), vec![SyncTrigger::ScanEnded, SyncTrigger::ScanEnded]);

    // A later whole pass asks nothing more: the follow waited for one.
    rig.wholes.send_replace(2);
    rig.advance(TIMES.idle_poll_ms).await;
    rig.polls(2).await;
    assert_eq!(rig.synced().len(), 2);
    rig.stop().await;
}

#[tokio::test]
async fn the_quick_timer_syncs_while_navidrome_is_idle() {
    let mut rig = rig(
        notice(false, FIRST),
        vec![Ok(notice(false, FIRST))],
        vec![],
        1,
        Hooks::default(),
    );
    rig.polls(1).await;
    assert!(rig.synced().is_empty());
    rig.advance(60_000).await;
    rig.syncs(1).await;
    assert_eq!(rig.synced(), vec![SyncTrigger::Timer]);
    rig.stop().await;
}

#[tokio::test]
async fn nothing_syncs_while_the_placement_is_unverified() {
    let hooks = Hooks::default();
    hooks.unverified.store(true, Ordering::SeqCst);
    let mut rig = rig(
        ScanNotice::default(),
        vec![Ok(notice(false, FIRST))],
        vec![],
        1,
        hooks,
    );
    rig.polls(1).await;
    rig.advance(60_000).await;
    rig.polls(2).await;
    assert!(rig.synced().is_empty());
    assert_eq!(rig.hooks.after_sync.load(Ordering::SeqCst), 0);
    rig.stop().await;
}

#[tokio::test]
async fn a_kick_polls_after_the_settle_wait() {
    let mut rig = rig(
        notice(false, FIRST),
        vec![Ok(notice(false, FIRST)), Ok(notice(true, FIRST))],
        vec![],
        0,
        Hooks::default(),
    );
    rig.polls(1).await;
    rig.timer.wait_sleepers(1).await;
    let started = rig.timer.started();
    rig.kick.notify_one();
    // The kick's settle sleep, not the idle sleep it replaced.
    rig.timer.wait_started(started + 1).await;
    rig.advance(TIMES.settle_ms).await;
    rig.polls(2).await;
    assert!(
        rig.navidrome.scan.get().scanning,
        "the kick's poll read the new scan"
    );
    rig.stop().await;
}

#[tokio::test]
async fn a_failed_poll_and_a_failed_sync_each_say_so() {
    let mut rig = rig(
        notice(false, FIRST),
        vec![Err("connection refused".to_owned()), Ok(notice(false, SECOND))],
        vec![
            FollowStep::Failed("the store is closed".to_owned()),
            FollowStep::Skipped(Some("Navidrome is down".to_owned())),
        ],
        0,
        Hooks::default(),
    );
    rig.polls(1).await;
    rig.advance(TIMES.idle_poll_ms).await;
    rig.syncs(1).await;
    let lines = rig.hooks.lines.lock().clone();
    assert_eq!(
        lines,
        vec![
            Some("Octo cannot read Navidrome's scan state: connection refused".to_owned()),
            Some("Taking Navidrome's song ids failed: the store is closed".to_owned()),
        ]
    );
    rig.stop().await;
}
