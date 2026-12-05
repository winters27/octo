use std::sync::Arc;

use octo_library::LibPath;
use octo_library::read::ErrorClass;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::services::own_library::kinds::PassKind;
use crate::services::own_library::mem_fs::Op;
use crate::services::own_library::scanner::{AcceptMode, PassError, PassRequest, ReadFailure, read_one};
use crate::services::own_library::test_kit::{KIT_START_MS, Kit, KitOptions, song};

async fn wait_status(seam: &RootSeam, ready: impl Fn(&SeamStatus) -> bool) -> SeamStatus {
    let mut status = seam.subscribe_status();
    status
        .wait_for(|s| ready(s))
        .await
        .expect("the seam lives")
        .clone()
}

#[tokio::test]
async fn a_parse_that_loops_while_reading_ends_permanent_with_no_abandoned_thread() {
    let kit = Kit::new().await;
    kit.fs.put("A/1.flac", "loop");
    let first = kit.whole_pass().await;
    assert!(first.unreadable.is_empty(), "a deadline is retried once first");
    let retry = kit.reread_pass().await;
    assert_eq!(retry.unreadable.len(), 1);
    assert_eq!(kit.seam.status().abandoned_parses, 0);
    kit.close().await;
}

#[tokio::test]
async fn a_known_row_hitting_a_second_parse_deadline_in_reread_is_reported() {
    let kit = Kit::new().await;
    kit.fs.put("A/1.flac", &song("Song 1", "Al", "Ar", 1));
    assert!(kit.whole_pass().await.end.proven);

    kit.fs.put("A/1.flac", "loop");
    let first = kit.whole_pass().await;
    assert!(
        first.unreadable.is_empty(),
        "the first deadline marks the row deadline"
    );
    let kind: Option<String> = kit
        .query(
            "SELECT read_error_kind FROM song WHERE rel_path = CAST('A/1.flac' AS BLOB)",
            |r| r.get(0),
        )
        .await;
    assert_eq!(kind.as_deref(), Some("deadline"));

    let retry = kit.reread_pass().await;
    assert_eq!(retry.unreadable.len(), 1);
    assert_eq!(retry.unreadable[0].0, LibPath::from_text("A/1.flac"));
    let kind_after: Option<String> = kit
        .query(
            "SELECT read_error_kind FROM song WHERE rel_path = CAST('A/1.flac' AS BLOB)",
            |r| r.get(0),
        )
        .await;
    assert_eq!(kind_after.as_deref(), Some("permanent"));
    kit.close().await;
}

#[tokio::test]
async fn a_parse_that_never_ends_is_abandoned_without_a_strike() {
    let kit = Kit::new().await;
    kit.fs.put("A/1.flac", "stall");
    let path = LibPath::from_text("A/1.flac");
    let stat = kit.fs.stat_of("A/1.flac");
    let result = read_one(&kit.seam, &kit.readers, SlotClass::Pass, kit.lib, &path, stat).await;
    assert!(matches!(result, Err(ReadFailure::Read(ref e)) if e.parse_deadline));
    let status = kit.seam.status();
    assert_eq!(status.abandoned_parses, 1);
    assert_eq!(status.strikes, 0);
    assert!(status.breaker.is_none());
    kit.extractor.release_stalls();
    wait_status(&kit.seam, |s| s.late_slots == 0).await;
    kit.close().await;
}

#[tokio::test]
async fn a_fourth_abandoned_parse_stops_every_read_with_a_status_line() {
    let kit = Kit::new().await;
    let mut reads = Vec::new();
    for n in 0..4 {
        let name = format!("A/{n}.flac");
        kit.fs.put(&name, "stall");
        let seam = Arc::clone(&kit.seam);
        let readers = Arc::clone(&kit.readers);
        let stat = kit.fs.stat_of(&name);
        let lib = kit.lib;
        reads.push(tokio::spawn(async move {
            read_one(
                &seam,
                &readers,
                SlotClass::Pass,
                lib,
                &LibPath::from_text(&name),
                stat,
            )
            .await
        }));
    }
    for read in reads {
        assert!(read.await.expect("the read ends").is_err());
    }
    let status = kit.seam.status();
    assert!(status.reads_stopped);
    assert!(status.line().is_some());
    kit.fs.put("B/ok.flac", &song("Fine", "Al", "Ar", 1));
    let fine = read_one(
        &kit.seam,
        &kit.readers,
        SlotClass::Ingest,
        kit.lib,
        &LibPath::from_text("B/ok.flac"),
        kit.fs.stat_of("B/ok.flac"),
    )
    .await;
    assert!(matches!(fine, Err(ReadFailure::Read(ref e)) if e.class == ErrorClass::Transient));
    kit.extractor.release_stalls();
    wait_status(&kit.seam, |s| s.late_slots == 0).await;
    kit.close().await;
}

#[tokio::test]
async fn a_panic_in_a_parse_is_transient() {
    let kit = Kit::new().await;
    kit.fs.put("A/1.flac", "panic");
    let result = read_one(
        &kit.seam,
        &kit.readers,
        SlotClass::Ingest,
        kit.lib,
        &LibPath::from_text("A/1.flac"),
        kit.fs.stat_of("A/1.flac"),
    )
    .await;
    assert!(matches!(result, Err(ReadFailure::Read(ref e)) if e.class == ErrorClass::Transient));
    kit.close().await;
}

#[tokio::test]
async fn a_denied_open_is_read_on_the_next_pass_once_allowed() {
    let kit = Kit::new().await;
    kit.fs.put("A/1.flac", &song("One", "Al", "Ar", 1));
    kit.fs.fail(
        "A/1.flac",
        Op::Open,
        std::io::ErrorKind::PermissionDenied,
        Some(1),
    );
    kit.whole_pass().await;
    assert!(kit.present().await.is_empty());
    kit.whole_pass().await;
    assert_eq!(kit.present().await.len(), 1);
    kit.close().await;
}

#[tokio::test]
async fn three_stuck_calls_trip_the_breaker_nothing_is_marked_and_the_probe_closes_it() {
    let kit = Kit::new().await;
    for n in 0..5u32 {
        kit.fs.put(
            &format!("A/{n}.flac"),
            &song(&format!("Song {n}"), "Al", "Ar", n + 1),
        );
    }
    kit.whole_pass().await;
    kit.fs.hang_everything();
    for _ in 0..3 {
        assert!(matches!(
            kit.pass(PassRequest::Whole {
                full: false,
                accept: AcceptMode::No
            })
            .await,
            Err(PassError::Seam(_))
        ));
    }
    assert!(kit.seam.breaker().is_some());
    assert!(matches!(
        kit.pass(PassRequest::Whole {
            full: false,
            accept: AcceptMode::No
        })
        .await,
        Err(PassError::Seam(SeamError::Wait))
    ));
    assert!(kit.missing_ids().await.is_empty());
    assert!(kit.seam.status().max_in_flight <= 8);
    kit.fs.release_all();
    wait_status(&kit.seam, |s| s.late_slots == 0).await;
    kit.scanner.probe().await;
    assert!(kit.seam.breaker().is_none(), "the probe's call answered in time");
    assert!(kit.scanner.has_pending(), "a whole pass follows");
    kit.close().await;
}

#[tokio::test]
async fn a_hung_root_never_holds_more_than_eight_calls() {
    let kit = Kit::new().await;
    kit.fs.put("A/1.flac", &song("One", "Al", "Ar", 1));
    kit.fs.hang_everything();
    let mut calls = Vec::new();
    for _ in 0..50 {
        let seam = Arc::clone(&kit.seam);
        calls.push(tokio::spawn(async move {
            seam.stat(SlotClass::Ingest, &LibPath::from_text("A/1.flac"))
                .await
        }));
    }
    for _ in 0..20 {
        let seam = Arc::clone(&kit.seam);
        calls.push(tokio::spawn(async move {
            seam.stat(SlotClass::Probe, &LibPath::root()).await
        }));
    }
    for call in calls {
        assert!(call.await.expect("the call ends").is_err());
    }
    let status = kit.seam.status();
    assert!(status.max_in_flight <= 8, "at most the root's eight slots");
    kit.fs.release_all();
    let settled = wait_status(&kit.seam, |s| s.in_flight == 0).await;
    assert_eq!(settled.late_slots, 0);
    kit.close().await;
}

fn path(text: &str) -> LibPath {
    LibPath::from_text(text)
}

fn spawn_read(kit: &Kit, class: SlotClass, at: &str) -> tokio::task::JoinHandle<Result<usize, SeamError>> {
    let seam = Arc::clone(&kit.seam);
    let at = path(at);
    tokio::spawn(async move { seam.read_block(class, &at).await })
}

fn spawn_stat(kit: &Kit, class: SlotClass, at: &str) -> tokio::task::JoinHandle<Result<FsStat, SeamError>> {
    let seam = Arc::clone(&kit.seam);
    let at = path(at);
    tokio::spawn(async move { seam.stat(class, &at).await })
}

fn files(kit: &Kit) {
    for n in 1..=3 {
        kit.fs
            .put(&format!("A/{n}.flac"), &song(&format!("Song {n}"), "Al", "Ar", n));
    }
    kit.fs.put("B/ok.flac", &song("Fine", "Bl", "Ar", 1));
}

#[tokio::test]
async fn slow_calls_on_a_healthy_mount_are_all_served_and_none_waits() {
    let kit = Kit::with(KitOptions {
        watchdog_ms: 600_000,
        ..KitOptions::default()
    })
    .await;
    files(&kit);
    kit.fs.hang_everything();
    let mut calls = Vec::new();
    for _ in 0..6 {
        calls.push(spawn_stat(&kit, SlotClass::Pass, "B/ok.flac"));
    }
    for _ in 0..50 {
        calls.push(spawn_stat(&kit, SlotClass::Ingest, "B/ok.flac"));
    }
    wait_status(&kit.seam, |s| s.in_flight == 7).await;
    kit.fs.release_all();
    for call in calls {
        assert!(
            call.await.expect("the call ends").is_ok(),
            "no call answered wait"
        );
    }
    let status = kit.seam.status();
    assert!(status.max_in_flight <= 8);
    assert_eq!(status.strikes, 0);
    kit.close().await;
}

#[tokio::test]
async fn three_slow_reads_with_good_reads_between_do_not_trip() {
    let kit = Kit::new().await;
    files(&kit);
    for n in 1..=3 {
        let slow = format!("A/{n}.flac");
        kit.fs.hang(&slow);
        let read = spawn_read(&kit, SlotClass::Pass, &slow);
        wait_status(&kit.seam, |s| s.late_slots == 1).await;
        kit.fs.release_all();
        let _ = read.await.expect("the read ends");
        wait_status(&kit.seam, |s| s.late_slots == 0).await;
        spawn_read(&kit, SlotClass::Pass, "B/ok.flac")
            .await
            .expect("ends")
            .expect("a good read");
    }
    assert!(kit.seam.breaker().is_none());
    assert_eq!(
        kit.seam.status().strikes,
        0,
        "each good read cleared the returned strike"
    );
    kit.close().await;
}

#[tokio::test]
async fn three_hung_reads_with_fast_calls_between_trip_and_only_a_read_closes_the_breaker() {
    let kit = Kit::new().await;
    files(&kit);
    let mut hung = Vec::new();
    for n in 1..=3 {
        let at = format!("A/{n}.flac");
        kit.fs.hang(&at);
        hung.push(spawn_read(&kit, SlotClass::Pass, &at));
        wait_status(&kit.seam, |s| s.strikes == n).await;
        spawn_stat(&kit, SlotClass::Pass, "B/ok.flac")
            .await
            .expect("ends")
            .ok();
        spawn_read(&kit, SlotClass::Pass, "B/ok.flac")
            .await
            .expect("ends")
            .ok();
    }
    assert_eq!(
        kit.seam.breaker(),
        Some(CallKind::Read),
        "reads hung for good keep their strikes"
    );
    assert!(kit.seam.status().line().is_some());
    spawn_stat(&kit, SlotClass::Probe, "B/ok.flac")
        .await
        .expect("ends")
        .expect("the stat answers");
    assert_eq!(
        kit.seam.breaker(),
        Some(CallKind::Read),
        "a stat does not close a read breaker"
    );
    kit.fs.release_all();
    for read in hung {
        let _ = read.await.expect("the read ends");
    }
    wait_status(&kit.seam, |s| s.late_slots == 0).await;
    kit.scanner.probe().await;
    assert!(
        kit.seam.breaker().is_none(),
        "the probe's one-block read answered"
    );
    kit.close().await;
}

#[tokio::test]
async fn six_pass_slots_held_past_the_watchdog_open_the_breaker_with_its_line() {
    let kit = Kit::new().await;
    files(&kit);
    kit.fs.hang_everything();
    let calls: Vec<_> = (0..6)
        .map(|_| spawn_stat(&kit, SlotClass::Pass, "B/ok.flac"))
        .collect();
    let status = wait_status(&kit.seam, |s| s.late_slots == 6).await;
    assert!(status.breaker.is_some());
    assert!(
        status
            .line()
            .is_some_and(|line| line.contains("stopped answering"))
    );
    kit.fs.release_all();
    for call in calls {
        let _ = call.await.expect("the call ends");
    }
    kit.close().await;
}

#[tokio::test]
async fn a_breaker_open_with_no_witness_stored_is_probed_by_a_stat_of_the_root() {
    let kit = Kit::new().await;
    files(&kit);
    kit.fs.hang_everything();
    let calls: Vec<_> = (1..=3)
        .map(|n| spawn_stat(&kit, SlotClass::Pass, &format!("A/{n}.flac")))
        .collect();
    wait_status(&kit.seam, |s| s.breaker.is_some()).await;
    kit.fs.release_all();
    for call in calls {
        let _ = call.await.expect("the call ends");
    }
    wait_status(&kit.seam, |s| s.late_slots == 0).await;
    kit.fs.reset_counters();
    kit.scanner.probe().await;
    assert!(kit.seam.breaker().is_none());
    assert_eq!(kit.fs.counters().stats, 1, "one stat of the root");
    kit.close().await;
}

#[tokio::test]
async fn a_breaker_that_opens_while_the_loop_is_idle_is_probed_and_closed() {
    let kit = Kit::new().await;
    files(&kit);
    let cancel = CancellationToken::new();
    let scanner = kit.scanner.clone();
    let stop = cancel.clone();
    let task = tokio::spawn(async move { scanner.run(stop).await });
    kit.state.wait_for(|s| s.last_pass.is_some()).await;
    kit.timer.wait_sleepers(1).await;
    kit.fs.hang_everything();
    let calls: Vec<_> = (1..=3)
        .map(|n| spawn_stat(&kit, SlotClass::Pass, &format!("A/{n}.flac")))
        .collect();
    wait_status(&kit.seam, |s| s.breaker.is_some()).await;
    kit.fs.release_all();
    for call in calls {
        let _ = call.await.expect("the call ends");
    }
    wait_status(&kit.seam, |s| s.late_slots == 0).await;
    // The loop planned a probe one retry interval out; move the timer there.
    kit.timer.wait_sleepers(1).await;
    kit.timer.advance(Duration::from_secs(30));
    let state = kit
        .state
        .wait_for(|s| s.last_pass.as_ref().is_some_and(|p| p.pass >= 2))
        .await;
    assert!(kit.seam.breaker().is_none());
    assert_eq!(
        state.last_pass.expect("a pass").kind,
        PassKind::Whole,
        "a whole pass followed the probe"
    );
    cancel.cancel();
    task.await.expect("the loop ends");
    kit.close().await;
}

#[tokio::test]
async fn an_unproven_root_whose_witness_is_back_asks_one_proof_pass() {
    let kit = Kit::new().await;
    files(&kit);
    kit.whole_pass().await;
    kit.fs.take_tree();
    assert!(!kit.whole_pass().await.end.proven);
    kit.fs.put_tree();
    kit.scanner.probe().await;
    assert!(
        kit.scanner.has_pending(),
        "the witness is back at its size and time"
    );
    kit.scanner.probe().await;
    assert!(kit.whole_pass().await.end.proven);
    kit.close().await;
}

#[tokio::test]
async fn with_quick_scan_off_a_racy_file_and_a_parse_deadline_retry_run_in_reread_passes() {
    let kit = Kit::with(KitOptions {
        quick_scan_minutes: 0,
        ..KitOptions::default()
    })
    .await;
    kit.fs.write(
        "A/racy.flac",
        &song("Racy", "Al", "Ar", 1),
        KIT_START_MS * 1_000_000,
    );
    kit.fs.put("A/slow.flac", "loop");
    let cancel = CancellationToken::new();
    let scanner = kit.scanner.clone();
    let stop = cancel.clone();
    let task = tokio::spawn(async move { scanner.run(stop).await });
    let retried = kit
        .state
        .wait_for(|s| s.last_pass.as_ref().is_some_and(|p| p.kind == PassKind::Reread))
        .await
        .last_pass
        .expect("a pass");
    let unreadable: i64 = kit
        .query(
            "SELECT COUNT(*) FROM song WHERE rel_path = CAST('A/slow.flac' AS BLOB)",
            |row| row.get(0),
        )
        .await;
    assert_eq!(unreadable, 0, "a new file that never parses gets no row");
    kit.timer.wait_sleepers(1).await;
    kit.advance(2_001);
    kit.state
        .wait_for(|s| {
            s.last_pass
                .as_ref()
                .is_some_and(|p| p.pass > retried.pass && p.kind == PassKind::Reread)
        })
        .await;
    let racy: bool = kit
        .query(
            "SELECT racy FROM song WHERE rel_path = CAST('A/racy.flac' AS BLOB)",
            |row| row.get(0),
        )
        .await;
    assert!(!racy);
    cancel.cancel();
    task.await.expect("the loop ends");
    kit.close().await;
}
