//! Server panics: the note file, the slot table, the hook path, the ingest into the store, the
//! drain of the repeats, the slot release and the stop worker. Clocks are settable; nothing
//! here waits on real time except a 5 second ceiling on work that must finish at once.
#![allow(clippy::string_slice)]

use std::cell::RefCell;
use std::fs;
use std::io::Write;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, Barrier, mpsc};
use std::time::Duration;

use chrono::{TimeZone, Utc};
use octo_core::common::Clock;
use octo_core::settings::{GateSettings, SettingsStore};
use octo_gate_ticket::quiet::{QuietHold, QuietLevel};
use octo_gate_ticket::{DataMutex, DriverThread, TimerSeam};

use super::model::{DetailsHeading, HeadingTable, RemovedGroup, heading_shaped_lines};
use super::needles::{NeedleSources, server_needles};
use super::server_panic::*;
use super::signature::server_panic_signature;
use super::store::{CrashStore, RemovedHook, StoreError};
use crate::logging::LogFile;
use crate::workers::WorkerSupervisor;

const START_MS: i64 = 1_800_000_000_000;

struct World {
    _dir: tempfile::TempDir,
    store: Arc<CrashStore>,
    panics: Arc<ServerPanics>,
    now: Arc<AtomicI64>,
    pending: PathBuf,
}

fn world() -> World {
    let dir = tempfile::tempdir().expect("a temp dir");
    let now = Arc::new(AtomicI64::new(START_MS));
    let clock = {
        let now = Arc::clone(&now);
        Clock::new(move || {
            Utc.timestamp_millis_opt(now.load(Ordering::SeqCst))
                .single()
                .expect("a time")
        })
    };
    let store = Arc::new(CrashStore::open(dir.path().join("crash-reports"), clock));
    let panics = Arc::new(ServerPanics::new(Arc::new(SlotTable::new())));
    let hook: RemovedHook = {
        let panics = Arc::clone(&panics);
        Arc::new(move |removed: &[RemovedGroup]| panics.release_removed(removed))
    };
    store.set_removed_hook(hook);
    let pending = store.pending_dir();
    fs::create_dir_all(&pending).expect("the pending folder");
    World {
        _dir: dir,
        store,
        panics,
        now,
        pending,
    }
}

fn note(file: &str, line: u32, message: &str) -> Note {
    Note {
        schema: 1,
        thread: "main".into(),
        file: file.into(),
        line,
        column: 5,
        message: message.into(),
        tail: String::new(),
        version: "2026.12.02".into(),
        started_ms: START_MS - 90_000,
        panicked_ms: START_MS,
    }
}

fn put(w: &World, stem: &str, note: &Note) {
    fs::write(
        w.pending.join(format!("{stem}.json")),
        serde_json::to_vec(note).expect("a note"),
    )
    .expect("a note file");
    w.panics.table().add_waiting(1);
}

fn stem(n: u32) -> String {
    format!("{n:013}-1-1")
}

fn ingest(w: &World) -> IngestReport {
    w.store
        .ingest(&w.panics, IngestMode::Read, IngestScrub::default)
        .expect("an ingest")
}

fn hit(w: &World, file: &str, line: u32, message: &str) -> SlotDecision {
    record_panic(
        w.panics.table(),
        &w.pending,
        &LogFile::off(),
        1_000,
        "main",
        file,
        line,
        5,
        message,
    )
}

fn names_in(dir: &Path, extension: &str) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .expect("a folder")
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(extension))
        .collect();
    names.sort();
    names
}

#[test]
fn write_note_writes_a_part_then_the_note() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let n = note("src/a.rs", 1, "boom");
    assert!(write_note(dir.path(), "0000000000001-1-1", &n));
    assert_eq!(
        names_in(dir.path(), ""),
        vec!["0000000000001-1-1.json".to_string()]
    );
    let back: Note =
        serde_json::from_slice(&fs::read(dir.path().join("0000000000001-1-1.json")).expect("a file"))
            .expect("json");
    assert_eq!(back, n);
}

#[test]
fn write_note_ignores_an_unwritable_folder() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let blocker = dir.path().join("blocker");
    fs::write(&blocker, "a file").expect("blocker");
    assert!(!write_note(
        &blocker.join("pending"),
        "x",
        &note("src/a.rs", 1, "boom")
    ));
}

#[test]
fn write_note_makes_a_missing_folder_once() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let folder = dir.path().join("deep").join("pending");
    assert!(write_note(&folder, "x", &note("src/a.rs", 1, "boom")));
    assert!(folder.join("x.json").is_file());
}

#[test]
fn the_hook_path_takes_no_lock_and_never_names_the_thread_from_std() {
    let source = include_str!("server_panic.rs");
    let start = source
        .find("// ---- hook path: no locks ----")
        .expect("start marker");
    let end = source.find("// ---- end of hook path ----").expect("end marker");
    assert!(start < end);
    let region = &source[start..end];
    for banned in [
        ".lock(",
        "Mutex",
        "RwLock",
        "std::thread::current",
        "thread::current",
        ".unwrap()",
        ".expect(",
        "panic!(",
    ] {
        assert!(!region.contains(banned), "the hook path mentions {banned}");
    }
}

#[test]
fn the_slot_table_gives_one_note_to_eight_threads_at_one_location() {
    let table = Arc::new(SlotTable::new());
    let barrier = Arc::new(Barrier::new(8));
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let table = Arc::clone(&table);
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                table.decide(77)
            })
        })
        .collect();
    let decisions: Vec<SlotDecision> = handles.into_iter().map(|h| h.join().expect("a thread")).collect();
    let notes = decisions
        .iter()
        .filter(|d| matches!(d, SlotDecision::Note { .. }))
        .count();
    assert_eq!(notes, 1);
    let slot = decisions
        .iter()
        .find_map(|d| match d {
            SlotDecision::Note { slot } | SlotDecision::Counted { slot } => Some(*slot),
            SlotDecision::Overflow => None,
        })
        .expect("a slot");
    assert_eq!(table.count_at(slot), 7);
}

#[test]
fn two_locations_forced_to_one_start_slot_keep_their_own_counts() {
    let table = SlotTable::new();
    assert_eq!(table.decide(64), SlotDecision::Note { slot: 0 });
    assert_eq!(table.decide(128), SlotDecision::Note { slot: 1 });
    assert_eq!(table.decide(64), SlotDecision::Counted { slot: 0 });
    assert_eq!(table.decide(128), SlotDecision::Counted { slot: 1 });
    assert_eq!(table.decide(128), SlotDecision::Counted { slot: 1 });
    assert_eq!(table.count_at(0), 1);
    assert_eq!(table.count_at(1), 2);
}

#[test]
fn a_full_table_counts_into_overflow() {
    let table = SlotTable::with_caps(1_000, 1_000);
    for hash in 1..=SLOT_COUNT as u64 {
        assert!(matches!(table.decide(hash), SlotDecision::Note { .. }));
    }
    assert_eq!(table.decide(SLOT_COUNT as u64 + 1), SlotDecision::Overflow);
    assert_eq!(table.decide(SLOT_COUNT as u64 + 2), SlotDecision::Overflow);
    assert_eq!(table.take_overflow(), 2);
    assert_eq!(table.take_overflow(), 0);
    assert!(
        matches!(table.decide(1), SlotDecision::Counted { .. }),
        "a known location still counts"
    );
}

#[test]
fn the_twenty_note_and_fifty_waiting_caps_hold() {
    let table = SlotTable::new();
    for hash in 1..=20u64 {
        assert!(
            matches!(table.decide(hash), SlotDecision::Note { .. }),
            "note {hash}"
        );
    }
    assert!(
        matches!(table.decide(21), SlotDecision::Counted { .. }),
        "the twenty-first location is counted"
    );
    let waiting = SlotTable::with_caps(1_000, 3);
    for hash in 1..=3u64 {
        assert!(matches!(waiting.decide(hash), SlotDecision::Note { .. }));
    }
    assert!(
        matches!(waiting.decide(4), SlotDecision::Counted { .. }),
        "a fourth waiting note is counted"
    );
    waiting.sub_waiting(1);
    assert!(
        matches!(waiting.decide(5), SlotDecision::Note { .. }),
        "a read frees room"
    );
}

#[test]
fn a_released_slot_is_claimed_again_with_a_new_note() {
    let table = SlotTable::new();
    let SlotDecision::Note { slot } = table.decide(5) else {
        panic!("a first note");
    };
    table.set_known(slot, true);
    assert!(table.release_hash(5));
    assert!(!table.is_known(slot));
    assert_eq!(table.find(5), None);
    assert!(matches!(table.decide(5), SlotDecision::Note { .. }));
}

#[test]
fn release_keeps_a_colliding_location_from_getting_two_slots() {
    let table = SlotTable::new();
    assert_eq!(table.decide(64), SlotDecision::Note { slot: 0 });
    assert_eq!(table.decide(128), SlotDecision::Note { slot: 1 });
    assert!(table.release_hash(64));
    assert_eq!(table.decide(128), SlotDecision::Counted { slot: 1 });
    assert_eq!(table.count_at(1), 1);
}

#[test]
fn location_hash_is_nonzero_and_depends_on_every_part() {
    let base = location_hash("src/a.rs", 10, 5);
    assert_ne!(base, 0);
    assert_ne!(base, location_hash("src/b.rs", 10, 5));
    assert_ne!(base, location_hash("src/a.rs", 11, 5));
    assert_ne!(base, location_hash("src/a.rs", 10, 6));
    assert_eq!(base, location_hash("src/a.rs", 10, 5));
}

#[test]
fn the_thread_name_is_unnamed_until_set_and_survives_destroyed_locals() {
    struct Late(mpsc::Sender<&'static str>);
    impl Drop for Late {
        fn drop(&mut self) {
            let _ = self.0.send(thread_name());
        }
    }
    thread_local! {
        static LATE: RefCell<Option<Late>> = const { RefCell::new(None) };
    }
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        assert_eq!(thread_name(), UNNAMED);
        set_thread_name("probe");
        assert_eq!(thread_name(), "probe");
        LATE.with(|late| *late.borrow_mut() = Some(Late(tx)));
    })
    .join()
    .expect("the thread");
    let seen = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the local was dropped");
    assert!(
        seen == "probe" || seen == UNNAMED,
        "read {seen} while locals were destroyed"
    );
}

#[test]
fn the_note_holds_the_tail_including_the_rolled_file() {
    let w = world();
    let logs = w._dir.path().join("logs");
    fs::create_dir_all(&logs).expect("logs");
    fs::write(logs.join("server.log.1"), "rolled line\n").expect("rolled");
    fs::write(logs.join("server.log"), "current line\n").expect("current");
    let log = LogFile::at(logs.join("server.log"));
    let decision = record_panic(
        w.panics.table(),
        &w.pending,
        &log,
        1_000,
        "probe",
        "src/a.rs",
        3,
        4,
        "boom",
    );
    assert!(matches!(decision, SlotDecision::Note { .. }));
    let files = names_in(&w.pending, ".json");
    assert_eq!(files.len(), 1);
    let back: Note =
        serde_json::from_slice(&fs::read(w.pending.join(&files[0])).expect("a file")).expect("json");
    assert_eq!(back.thread, "probe");
    assert_eq!(back.tail, "rolled line\ncurrent line\n");
    assert_eq!(back.version, octo_core::VERSION);
    assert_eq!(w.panics.table().waiting(), 1);
}

#[test]
fn a_failed_note_write_is_counted_and_the_reservation_given_back() {
    let w = world();
    let blocker = w._dir.path().join("blocker");
    fs::write(&blocker, "x").expect("blocker");
    let table = w.panics.table();
    let decision = record_panic(
        table,
        &blocker.join("pending"),
        &LogFile::off(),
        1,
        "main",
        "src/a.rs",
        1,
        1,
        "boom",
    );
    let SlotDecision::Counted { slot } = decision else {
        panic!("a counted decision, got {decision:?}");
    };
    assert_eq!(table.count_at(slot), 1);
    assert_eq!(table.waiting(), 0);
}

#[test]
fn starting_over_a_pending_folder_adopts_parts_and_seeds_the_waiting_total() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let pending = dir.path().join("pending");
    fs::create_dir_all(&pending).expect("folder");
    let valid = serde_json::to_vec(&note("src/a.rs", 1, "boom")).expect("json");
    fs::write(pending.join("a.part"), &valid).expect("part");
    fs::write(pending.join("b.json"), &valid).expect("json");
    fs::write(pending.join("c.taking"), &valid).expect("taking");
    fs::write(pending.join("d.bad"), "x").expect("bad");
    let table = SlotTable::new();
    assert!(start_pending(&pending, &table));
    assert!(pending.join("a.json").is_file() && !pending.join("a.part").exists());
    assert_eq!(table.waiting(), 3);
    let fresh = dir.path().join("made").join("pending");
    assert!(start_pending(&fresh, &table) && fresh.is_dir());
    assert_eq!(table.waiting(), 0);
}

#[test]
fn a_truncated_adopted_part_ends_as_bad() {
    let w = world();
    fs::write(w.pending.join("t.part"), "{\"sch").expect("part");
    assert!(start_pending(&w.pending, w.panics.table()));
    assert_eq!(w.panics.table().waiting(), 1);
    let report = ingest(&w);
    assert_eq!((report.taken, report.bad, report.stored), (1, 1, 0));
    assert!(w.pending.join("t.bad").is_file());
    assert_eq!(w.panics.table().waiting(), 0);
}

#[test]
fn sixty_notes_are_read_fifty_at_a_time_and_each_batch_saves_once() {
    let w = world();
    for n in 0..60 {
        put(&w, &stem(n), &note(&format!("src/f{n}.rs"), 1, "boom"));
    }
    assert_eq!(w.panics.table().waiting(), 60);
    let saves = w.store.saves();
    let first = ingest(&w);
    assert_eq!((first.taken, first.stored, first.remaining), (50, 50, 10));
    assert_eq!(w.store.saves() - saves, 1, "fifty notes, one save");
    assert_eq!(w.panics.table().waiting(), 10);
    let second = ingest(&w);
    assert_eq!((second.stored, second.remaining), (10, 0));
    assert_eq!(w.store.saves() - saves, 2);
    assert_eq!(w.panics.table().waiting(), 0);
    assert_eq!(w.store.list().expect("list").groups.len(), 60);
}

#[test]
fn a_bad_note_becomes_bad_and_lowers_the_waiting_total() {
    let w = world();
    fs::write(w.pending.join(format!("{}.json", stem(1))), "not json").expect("garbage");
    w.panics.table().add_waiting(1);
    let mut wrong = note("src/a.rs", 1, "boom");
    wrong.schema = 2;
    put(&w, &stem(2), &wrong);
    put(&w, &stem(3), &note("src/b.rs", 1, "boom"));
    let report = ingest(&w);
    assert_eq!((report.taken, report.bad, report.stored), (3, 2, 1));
    assert_eq!(names_in(&w.pending, ".bad").len(), 2);
    assert!(names_in(&w.pending, ".json").is_empty() && names_in(&w.pending, ".taking").is_empty());
    assert_eq!(w.panics.table().waiting(), 0);
}

#[test]
fn a_taking_note_is_read_at_startup_and_only_once() {
    let w = world();
    let valid = note("src/a.rs", 1, "boom");
    fs::write(
        w.pending.join(format!("{}.taking", stem(1))),
        serde_json::to_vec(&valid).expect("json"),
    )
    .expect("taking");
    w.panics.table().add_waiting(1);
    put(&w, &stem(2), &note("src/b.rs", 1, "boom"));
    let read = ingest(&w);
    assert_eq!(read.stored, 1, "a dashboard read leaves the half-read note");
    assert!(w.pending.join(format!("{}.taking", stem(1))).exists());
    let start = w
        .store
        .ingest(&w.panics, IngestMode::Startup, IngestScrub::default)
        .expect("startup");
    assert_eq!(start.stored, 1);
    assert!(names_in(&w.pending, ".taking").is_empty());
    let again = w
        .store
        .ingest(&w.panics, IngestMode::Startup, IngestScrub::default)
        .expect("startup again");
    assert_eq!(again.taken, 0);
    assert_eq!(w.panics.table().waiting(), 0);
}

#[test]
fn counts_are_drained_in_the_same_save_and_a_repeat_shows_as_new() {
    let w = world();
    assert!(matches!(
        hit(&w, "src/a.rs", 10, "boom"),
        SlotDecision::Note { .. }
    ));
    for _ in 0..3 {
        assert!(matches!(
            hit(&w, "src/a.rs", 10, "boom"),
            SlotDecision::Counted { .. }
        ));
    }
    let saves = w.store.saves();
    let report = ingest(&w);
    assert_eq!((report.stored, report.drained), (1, 3));
    assert_eq!(w.store.saves() - saves, 1, "the drain rides the same save");
    let view = w.store.list().expect("list");
    assert_eq!(view.groups[0].group.count, 4);
    assert_eq!(view.groups[0].group.last_seen, START_MS);
    assert!(view.groups[0].new);

    w.store.viewed(START_MS).expect("viewed");
    assert!(!w.store.list().expect("list").groups[0].new);
    w.now.store(START_MS + 60_000, Ordering::SeqCst);
    hit(&w, "src/a.rs", 10, "boom");
    hit(&w, "src/a.rs", 10, "boom");
    let again = ingest(&w);
    assert_eq!((again.stored, again.drained), (0, 2));
    let view = w.store.list().expect("list");
    assert_eq!(view.groups[0].group.count, 6);
    assert_eq!(view.groups[0].group.last_seen, START_MS + 60_000);
    assert!(
        view.groups[0].new,
        "a repeat after the page was viewed is new again"
    );
}

#[test]
fn a_slot_whose_group_is_not_known_yet_keeps_its_count() {
    let w = world();
    let SlotDecision::Note { slot } = hit(&w, "src/a.rs", 10, "boom") else {
        panic!("a note");
    };
    hit(&w, "src/a.rs", 10, "boom");
    hit(&w, "src/a.rs", 10, "boom");
    assert_eq!(w.store.drain(&w.panics).expect("a drain"), 0);
    assert_eq!(w.panics.table().count_at(slot), 2);
    let report = ingest(&w);
    assert_eq!((report.stored, report.drained), (1, 2));
    assert_eq!(w.panics.table().count_at(slot), 0);
    assert!(w.panics.table().is_known(slot));
}

#[test]
fn a_failed_save_puts_the_counts_back_and_the_notes_return_to_json() {
    let w = world();
    hit(&w, "src/a.rs", 10, "boom");
    assert_eq!(ingest(&w).stored, 1);
    let SlotDecision::Counted { slot } = hit(&w, "src/a.rs", 10, "boom") else {
        panic!("a count");
    };
    assert!(matches!(
        hit(&w, "src/b.rs", 20, "other"),
        SlotDecision::Note { .. }
    ));
    assert_eq!(w.panics.table().waiting(), 1);
    fs::create_dir_all(w.store.folder().join("index.json.tmp"))
        .expect("a folder where the save's temp file goes");
    let failed = w.store.ingest(&w.panics, IngestMode::Read, IngestScrub::default);
    assert!(matches!(failed, Err(StoreError::SaveFailed(_))), "{failed:?}");
    assert_eq!(w.panics.table().count_at(slot), 1, "the swapped count came back");
    assert_eq!(
        names_in(&w.pending, ".json").len(),
        1,
        "the note is waiting again"
    );
    assert!(names_in(&w.pending, ".taking").is_empty());
    assert_eq!(w.panics.table().waiting(), 1);
    fs::remove_dir(w.store.folder().join("index.json.tmp")).expect("the fault goes");
    let report = ingest(&w);
    assert_eq!((report.stored, report.drained), (1, 1));
    assert_eq!(w.panics.table().waiting(), 0);
}

#[test]
fn an_overflow_count_is_reported_once() {
    let w = world();
    w.panics.table().add_overflow(7);
    let first = ingest(&w);
    assert_eq!(first.overflow, 7);
    assert!(!first.saved, "nothing to store means no save");
    assert_eq!(ingest(&w).overflow, 0);
    assert_eq!(
        overflow_words(7),
        "7 server panics were counted but could not be listed, because every panic slot was in use."
    );
}

#[test]
fn the_same_message_on_two_lines_is_one_group() {
    let w = world();
    put(
        &w,
        &stem(1),
        &note("crates/octo/src/a.rs", 100, "index out of bounds: the len is 3"),
    );
    put(
        &w,
        &stem(2),
        &note("crates/octo/src/a.rs", 140, "index out of bounds: the len is 3"),
    );
    let report = ingest(&w);
    assert_eq!(report.stored, 2);
    let view = w.store.list().expect("list");
    assert_eq!(view.groups.len(), 1);
    assert_eq!(view.groups[0].group.count, 2);
}

#[test]
fn a_registry_path_with_two_crate_versions_is_one_group() {
    let w = world();
    let old = "/root/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/tokio-1.40.0/src/runtime/io.rs";
    let new = "/root/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/tokio-1.41.1/src/runtime/io.rs";
    put(&w, &stem(1), &note(old, 10, "boom in the driver"));
    put(&w, &stem(2), &note(new, 12, "boom in the driver"));
    ingest(&w);
    assert_eq!(w.store.list().expect("list").groups.len(), 1);
}

#[test]
fn backtick_spans_and_hex_runs_fold_but_short_words_do_not() {
    let w = world();
    put(
        &w,
        &stem(1),
        &note("src/a.rs", 1, "cannot open `a.db` for id 3f9a1c77d2e4b801"),
    );
    put(
        &w,
        &stem(2),
        &note("src/a.rs", 1, "cannot open `b.db` for id 0a1b2c3d4e5f6789"),
    );
    ingest(&w);
    assert_eq!(
        w.store.list().expect("list").groups.len(),
        1,
        "spans and hex runs fold"
    );
    let apart = world();
    put(&apart, &stem(1), &note("src/a.rs", 1, "bad"));
    put(&apart, &stem(2), &note("src/a.rs", 1, "face"));
    ingest(&apart);
    assert_eq!(
        apart.store.list().expect("list").groups.len(),
        2,
        "`bad` and `face` are not hex runs"
    );
}

#[test]
fn a_note_from_an_older_version_keeps_its_own_version_and_uptime() {
    let w = world();
    let mut old = note("src/a.rs", 1, "boom");
    old.version = "2026.09.30.1".into();
    old.started_ms = START_MS - 11_100_000;
    put(&w, &stem(1), &old);
    ingest(&w);
    let view = w.store.list().expect("list");
    let group = &view.groups[0].group;
    assert_eq!(group.versions, vec!["2026.09.30.1".to_string()]);
    assert!(
        group.title.starts_with("Server 2026.09.30.1: panic in a.rs"),
        "{}",
        group.title
    );
    let detail = w
        .store
        .detail(&group.signature)
        .expect("detail")
        .expect("a group");
    let text = detail.text.expect("a text");
    assert!(text.contains("Octo 2026.09.30.1"), "{text}");
    assert!(text.contains("Up for 3 h 5 min"), "{text}");
}

#[test]
fn uptime_words_reads_each_size() {
    assert_eq!(uptime_words(-5), "0 s");
    assert_eq!(uptime_words(59_000), "59 s");
    assert_eq!(uptime_words(60_000), "1 min");
    assert_eq!(uptime_words(3_660_000), "1 h 1 min");
    assert_eq!(uptime_words(90_000_000), "1 d 1 h");
}

#[test]
fn a_server_panic_detail_carries_the_notice_once_under_the_message() {
    let mut n = note("src/a.rs", 1, "first line\nsecond line");
    n.tail = "2026-12-03T10:00:01.000Z  WARN octo::b: slow\n".into();
    let text = prepare_note("x", &n, &IngestScrub::default()).report.details;
    assert_eq!(text.matches(FOR_ISSUE_NOTICE).count(), 1, "{text}");
    assert!(
        text.contains(&format!("second line\n{FOR_ISSUE_NOTICE}\n\nLog (newest last):")),
        "{text}"
    );
    let quiet = prepare_note("y", &note("src/a.rs", 1, ""), &IngestScrub::default())
        .report
        .details;
    assert_eq!(quiet.matches(FOR_ISSUE_NOTICE).count(), 1, "{quiet}");
}

#[test]
fn the_report_has_the_server_shape() {
    let n = note("crates/octo/src/a.rs", 10, "boom in the driver");
    let prepared = prepare_note("0000000000001-1-1", &n, &IngestScrub::default());
    let r = &prepared.report;
    assert_eq!(
        (r.platform.as_str(), r.kind.as_str(), r.problem.as_str()),
        ("server", "panic", "panic")
    );
    assert_eq!((r.os.clone(), r.build.as_str(), r.user.as_str()), (None, "", ""));
    assert_eq!(r.place, "a.rs");
    assert_eq!(r.title, "Server 2026.12.02: panic in a.rs");
    assert_eq!(
        r.top,
        vec!["thread 'main' panicked at crates/octo/src/a.rs:10:5".to_string()]
    );
    assert!(r.system.starts_with("Linux "));
    assert!(r.happened_at.ends_with('Z'));
    assert_eq!(r.signature, server_panic_signature(&n.file, &n.message));
    assert_eq!(r.signature.len(), 16);
    assert_eq!(
        r.id,
        uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_URL, b"0000000000001-1-1")
            .hyphenated()
            .to_string()
    );
    assert_eq!(prepared.hash, location_hash(&n.file, 10, 5));
    assert_eq!(r.message.as_deref(), Some("boom in the driver"));
    assert_eq!(
        prepare_note("x", &note("src/a.rs", 1, ""), &IngestScrub::default())
            .report
            .message,
        None
    );
}

#[test]
fn a_rustc_library_path_is_cut_in_the_title_place_and_top_line() {
    let file = "/rustc/abcdef0123456789abcdef0123456789abcdef01/library/core/src/option.rs";
    let prepared = prepare_note(
        "x",
        &note(file, 2, "called `Option::unwrap()` on a `None` value"),
        &IngestScrub::default(),
    );
    assert_eq!(prepared.report.place, "option.rs");
    assert!(prepared.report.top[0].contains("library/core/src/option.rs"));
    assert!(
        !prepared.report.top[0].contains("/rustc/"),
        "{}",
        prepared.report.top[0]
    );
    assert!(!prepared.report.details.contains("/rustc/"));
}

#[test]
fn server_panic_details_use_only_listed_headings() {
    let mut n = note("crates/octo/src/a.rs", 10, "first line\n\nsecond line\nServer:\n");
    n.tail = "2026-12-03T10:00:00.000Z  INFO octo::a: fine\n2026-12-03T10:00:01.000Z  WARN octo::b: slow\n2026-12-03T10:00:02.000Z ERROR octo::c: failed:\n".into();
    let text = prepare_note("x", &n, &IngestScrub::default()).report.details;
    let headings = heading_shaped_lines(&text);
    assert_eq!(
        headings,
        vec![
            DetailsHeading::Server.line(),
            DetailsHeading::Panic.line(),
            DetailsHeading::ServerLog.line()
        ],
        "{text}"
    );
    let table = HeadingTable::embedded();
    for line in headings {
        assert!(table.role_of(line).is_some(), "{line} is in the table");
    }
    assert!(!text.contains("\n\n\n"));
}

#[test]
fn names_and_folders_are_scrubbed_from_the_message_and_the_log_section() {
    let needles = server_needles(&NeedleSources {
        users: vec!["marigold".into()],
        soulseek_user: None,
        last_fm_user: None,
        devices: Vec::new(),
        hosts: Vec::new(),
        computers: Vec::new(),
        os_release_id: None,
    });
    let scrub = IngestScrub {
        folders: vec!["/srv/music".into()],
        needles,
    };
    let mut n = note(
        "src/a.rs",
        1,
        "could not open /srv/music/Artist/song.flac for marigold",
    );
    n.tail = "2026-12-03T10:00:00.000Z  WARN octo::x: failed for marigold under /srv/music/a\n".into();
    let report = prepare_note("x", &n, &scrub).report;
    for text in [report.message.clone().unwrap_or_default(), report.details.clone()] {
        assert!(!text.contains("marigold"), "{text}");
        assert!(!text.contains("/srv/music/"), "{text}");
    }
}

#[test]
fn the_log_section_keeps_only_warnings_and_errors_and_unquotes_them() {
    let mut n = note("src/a.rs", 1, "boom");
    n.tail = [
        "2026-12-03T10:00:00.000Z  INFO octo::a: fine",
        "2026-12-03T10:00:01.000Z  WARN octo::b: could not find \"Secret Song\" at /x?t=abc",
        "2026-12-03T10:00:02.000Z ERROR octo::c: bad",
        "",
    ]
    .join("\n");
    let text = prepare_note("x", &n, &IngestScrub::default()).report.details;
    let log = text.split("Log (newest last):").nth(1).expect("a log section");
    assert!(log.contains("WARN") && log.contains("ERROR"));
    assert!(!log.contains("INFO") && !log.contains("fine"));
    assert!(!log.contains("Secret Song") && !log.contains("t=abc"));
    let quiet = prepare_note("y", &note("src/a.rs", 1, "boom"), &IngestScrub::default())
        .report
        .details;
    assert!(
        !quiet.contains("Log (newest last):"),
        "no log section for an empty tail"
    );
}

#[test]
fn a_panic_while_reading_notes_ends_that_note_as_bad_and_returns_the_rest() {
    let w = world();
    for n in 1..=3 {
        put(&w, &stem(n), &note(&format!("src/f{n}.rs"), 1, "boom"));
    }
    w.panics.set_panic_on(Some(&stem(2)));
    let stopped = catch_unwind(AssertUnwindSafe(|| {
        w.store.ingest(&w.panics, IngestMode::Read, IngestScrub::default)
    }));
    assert!(stopped.is_err(), "the seam stopped the read");
    w.panics.recover_after_panic(&w.pending);
    assert_eq!(names_in(&w.pending, ".bad"), vec![format!("{}.bad", stem(2))]);
    assert_eq!(
        names_in(&w.pending, ".json"),
        vec![format!("{}.json", stem(1)), format!("{}.json", stem(3))]
    );
    assert!(names_in(&w.pending, ".taking").is_empty());
    assert_eq!(w.panics.table().waiting(), 2);
    w.panics.set_panic_on(None);
    let report = ingest(&w);
    assert_eq!((report.stored, report.bad), (2, 0));
    assert_eq!(w.panics.table().waiting(), 0);
}

#[test]
fn a_panic_outside_any_note_sends_the_whole_batch_to_bad() {
    let w = world();
    put(&w, &stem(1), &note("src/a.rs", 1, "boom"));
    put(&w, &stem(2), &note("src/b.rs", 1, "boom"));
    for n in [1, 2] {
        fs::rename(
            w.pending.join(format!("{}.json", stem(n))),
            w.pending.join(format!("{}.taking", stem(n))),
        )
        .expect("taken");
    }
    w.panics.begin_batch(vec![stem(1), stem(2)]);
    w.panics.recover_after_panic(&w.pending);
    assert_eq!(names_in(&w.pending, ".bad").len(), 2);
    assert!(names_in(&w.pending, ".json").is_empty());
}

#[test]
fn the_newest_ten_bad_notes_are_kept() {
    let w = world();
    for n in 0..12 {
        fs::write(w.pending.join(format!("00000000000{n:02}-9-9.bad")), "x").expect("bad");
    }
    put(&w, &stem(1_000), &note("src/a.rs", 1, "boom"));
    ingest(&w);
    let kept = names_in(&w.pending, ".bad");
    assert_eq!(kept.len(), 10);
    assert_eq!(kept[0], "0000000000002-9-9.bad");
    assert_eq!(kept[9], "0000000000011-9-9.bad");
}

#[test]
fn a_removed_group_frees_its_slot_so_the_next_panic_is_listed_again() {
    let w = world();
    assert!(matches!(
        hit(&w, "src/a.rs", 10, "boom"),
        SlotDecision::Note { .. }
    ));
    assert_eq!(ingest(&w).stored, 1);
    let signature = w.store.list().expect("list").groups[0].group.signature.clone();
    assert!(w.store.remove(&signature).expect("remove"));
    let again = record_panic(
        w.panics.table(),
        &w.pending,
        &LogFile::off(),
        1_000,
        "worker-2",
        "src/a.rs",
        10,
        5,
        "boom",
    );
    assert!(
        matches!(again, SlotDecision::Note { .. }),
        "the freed slot lists the panic again"
    );
    assert!(matches!(
        hit(&w, "src/a.rs", 10, "boom"),
        SlotDecision::Counted { .. }
    ));
    let report = ingest(&w);
    assert_eq!((report.stored, report.drained), (1, 1));
    let view = w.store.list().expect("list");
    assert_eq!(view.groups[0].group.count, 2);
    let detail = w
        .store
        .detail(&signature)
        .expect("detail")
        .expect("the group is back");
    assert!(detail.text.expect("a text").contains("thread 'worker-2'"));
}

#[test]
fn a_store_that_cannot_answer_leaves_the_notes_alone() {
    let w = world();
    fs::create_dir_all(w.store.folder().join("index.json")).expect("a folder where the index goes");
    // A store opened over the fault cannot read its index, so it cannot answer at all.
    let now = Arc::clone(&w.now);
    let clock = Clock::new(move || {
        Utc.timestamp_millis_opt(now.load(Ordering::SeqCst))
            .single()
            .expect("a time")
    });
    let down = CrashStore::open(w.store.folder().to_path_buf(), clock);
    put(&w, &stem(1), &note("src/a.rs", 1, "boom"));
    let refused = down.ingest(&w.panics, IngestMode::Read, IngestScrub::default);
    assert!(matches!(refused, Err(StoreError::Unavailable(_))), "{refused:?}");
    assert_eq!(names_in(&w.pending, ".json").len(), 1);
    assert_eq!(w.panics.table().waiting(), 1);
    fs::remove_dir(w.store.folder().join("index.json")).expect("the fault goes");
    let stored = down
        .ingest(&w.panics, IngestMode::Read, IngestScrub::default)
        .expect("an ingest");
    assert_eq!(stored.stored, 1);
}

#[tokio::test]
async fn the_stop_worker_runs_its_work_once_when_the_supervisor_stops() {
    let workers = WorkerSupervisor::new();
    let runs = Arc::new(AtomicU32::new(0));
    let counted = Arc::clone(&runs);
    register_stop_worker(&workers, move || {
        let counted = Arc::clone(&counted);
        async move {
            counted.fetch_add(1, Ordering::SeqCst);
        }
    });
    assert!(workers.status().iter().any(|worker| worker.name == STOP_WORKER));
    workers.start();
    for _ in 0..5 {
        tokio::task::yield_now().await;
    }
    assert_eq!(runs.load(Ordering::SeqCst), 0, "nothing runs before the stop");
    let report = workers.shutdown(Duration::from_secs(5)).await;
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    assert!(
        report.stopped.iter().any(|name| name == STOP_WORKER),
        "{report:?}"
    );
}

#[tokio::test]
async fn app_state_build_registers_the_stop_worker() {
    let config = tempfile::tempdir().expect("a temp dir");
    let state = crate::app::AppState::build(SettingsStore::from_env(
        Vec::new(),
        Some(config.path().join("settings.json")),
    ));
    assert!(
        state
            .workers
            .status()
            .iter()
            .any(|worker| worker.name == STOP_WORKER),
        "CrashReportsStop is in workers.status()"
    );
}

#[test]
fn a_hit_after_a_write_failure_still_leaves_no_partial_file() {
    let w = world();
    let blocker = w._dir.path().join("blocker");
    let mut file = fs::File::create(&blocker).expect("blocker");
    file.write_all(b"x").expect("write");
    assert!(!write_note(&blocker.join("p"), "n", &note("src/a.rs", 1, "boom")));
    assert!(!blocker.join("p").exists());
}

fn run_child_test(env_key: &str, test_name: &str, extra_env: &[(&str, &str)]) -> std::process::Output {
    let exe = std::env::current_exe().expect("test executable path");
    let mut cmd = std::process::Command::new(exe);
    cmd.env(env_key, "1").args([
        "--exact",
        "--test-threads=1",
        &format!("services::crash_reports::server_panic_tests::{test_name}"),
    ]);
    for (key, value) in extra_env {
        cmd.env(key, value);
    }
    cmd.output().expect("spawn child test")
}

fn read_notes_in(dir: &Path) -> Vec<Note> {
    names_in(dir, ".json")
        .iter()
        .map(|name| serde_json::from_slice(&fs::read(dir.join(name)).expect("note file")).expect("note json"))
        .collect()
}

#[track_caller]
fn panic_recording_location(
    recorded: &std::sync::Mutex<Option<(&'static str, u32, u32)>>,
    message: &'static str,
) {
    let loc = std::panic::Location::caller();
    *recorded.lock().expect("location lock") = Some((loc.file(), loc.line(), loc.column()));
    panic!("{message}");
}

#[test]
fn decide_note_leaves_tail_empty_and_finish_note_attaches_tail() {
    let w = world();
    let log_path = w._dir.path().join("server.log");
    fs::write(&log_path, "2026-12-05T10:00:00.000Z  WARN octo::a: tail line\n").expect("log");
    let log = LogFile::at(log_path);

    let queued = decide_note(
        w.panics.table(),
        1_000,
        "probe",
        "src/split.rs",
        12,
        3,
        "split boom",
    )
    .expect("first location gets a note");
    assert!(queued.note.tail.is_empty(), "decide_note performs no file I/O");
    assert!(finish_note(queued, w.panics.table(), &w.pending, &log));

    let notes = read_notes_in(&w.pending);
    assert_eq!(notes.len(), 1);
    assert_eq!(
        notes[0].tail,
        "2026-12-05T10:00:00.000Z  WARN octo::a: tail line\n"
    );

    let blocker = w._dir.path().join("blocker");
    fs::write(&blocker, "file").expect("blocker");
    let failing = decide_note(
        w.panics.table(),
        1_000,
        "probe",
        "src/split_fail.rs",
        20,
        4,
        "fail boom",
    )
    .expect("second location gets a note");
    let slot = failing.slot;
    assert!(!finish_note(
        failing,
        w.panics.table(),
        &blocker.join("pending"),
        &log
    ));
    assert_eq!(w.panics.table().count_at(slot), 1);
    assert_eq!(w.panics.table().waiting(), 1);
}

#[test]
fn runtime_worker_and_blocking_panics_release_locks_while_note_write_is_held() {
    const ENV_KEY: &str = "OCTO_PANIC_CHILD_RUNTIME_LOCKS";
    if std::env::var_os(ENV_KEY).is_none() {
        let output = run_child_test(
            ENV_KEY,
            "runtime_worker_and_blocking_panics_release_locks_while_note_write_is_held",
            &[],
        );
        assert!(
            output.status.success(),
            "child failed: status={:?}\nstdout={}\nstderr={}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return;
    }

    struct LocalKey;

    let root = tempfile::tempdir().expect("temp dir");
    let pending = root.path().join("crash-reports").join("pending");
    let write_seam = test_seams::NoteWriteSeam::new(true);
    let _write_guard = test_seams::install_write_seam(write_seam.clone());
    let timer = TimerSeam::new();
    let _timer_guard = test_seams::install_note_wait_timer(timer.clone());
    let note_wait = Duration::from_secs(60);
    assert!(install_panic_hook(pending.clone(), LogFile::off(), note_wait));

    let rt = crate::runtime::builder()
        .worker_threads(2)
        .build()
        .expect("runtime");

    // Worker thread holding async locks (placement lock and download permit equivalent).
    let placement = Arc::new(tokio::sync::Mutex::new(()));
    let downloads = Arc::new(tokio::sync::Semaphore::new(1));
    let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
    let placement_for_panic = Arc::clone(&placement);
    let downloads_for_panic = Arc::clone(&downloads);
    let worker_handle = rt.spawn(async move {
        let _place = placement_for_panic.lock().await;
        let _permit = downloads_for_panic.acquire().await.expect("permit");
        let _ = entered_tx.send(());
        panic!("worker panic under placement lock");
    });

    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("worker acquired locks");
    write_seam.wait_entered(1);
    let armed = timer.wait_armed_blocking(PANIC_NOTE_TIMER);
    assert_eq!(armed.duration, note_wait);
    assert!(
        names_in(&pending, ".json").is_empty(),
        "no note lands while write is held"
    );
    assert!(timer.fire_label(PANIC_NOTE_TIMER));

    let join_err = rt.block_on(worker_handle).expect_err("worker task panicked");
    assert!(join_err.is_panic());

    // Second task takes both locks and completes while the note write is still held.
    let placed_second = rt.block_on(async {
        let _place = placement.lock().await;
        let _permit = downloads.acquire().await.expect("permit");
        true
    });
    assert!(placed_second);
    assert!(
        names_in(&pending, ".json").is_empty(),
        "second placement finished while note write remained held"
    );

    write_seam.release();
    assert_eq!(drain_notes(Duration::from_secs(5)), DrainOutcome::Drained);
    let notes = read_notes_in(&pending);
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].thread, crate::runtime::RUNTIME_THREAD_NAME);
    assert_eq!(notes[0].message, "worker panic under placement lock");

    // Blocking-pool thread from the same runtime builder behaves the same way.
    write_seam.hold();
    let blocking_lock = Arc::new(tokio::sync::Mutex::new(()));
    let blocking_guard = blocking_lock
        .clone()
        .try_lock_owned()
        .expect("take lock for blocking task");
    let blocking_handle = rt.spawn_blocking(move || {
        let _held = blocking_guard;
        panic!("blocking pool panic");
    });

    write_seam.wait_entered(2);
    let armed = timer.wait_armed_blocking(PANIC_NOTE_TIMER);
    assert_eq!(armed.duration, note_wait);
    assert_eq!(names_in(&pending, ".json").len(), 1);
    assert!(timer.fire_label(PANIC_NOTE_TIMER));

    let blocking_err = rt.block_on(blocking_handle).expect_err("blocking task panicked");
    assert!(blocking_err.is_panic());
    let second_blocking = rt.block_on(async {
        let _guard = blocking_lock.lock().await;
        true
    });
    assert!(second_blocking);
    assert_eq!(names_in(&pending, ".json").len(), 1);

    write_seam.release();
    assert_eq!(drain_notes(Duration::from_secs(5)), DrainOutcome::Drained);
    let notes = read_notes_in(&pending);
    assert_eq!(notes.len(), 2);
    assert!(
        notes
            .iter()
            .any(|n| n.thread == crate::runtime::RUNTIME_THREAD_NAME && n.message == "blocking pool panic")
    );

    // A DataMutex hold on a runtime thread elevates to Guarded and returns without waiting on the timer.
    write_seam.hold();
    let guarded_data = Arc::new(DataMutex::<u32, LocalKey>::new(0));
    let data_for_task = Arc::clone(&guarded_data);
    let guarded_handle = rt.spawn(async move {
        let _guard = data_for_task.lock(&LocalKey);
        panic!("guarded hold on runtime thread");
    });
    let guarded_err = rt
        .block_on(guarded_handle)
        .expect_err("guarded runtime task panicked");
    assert!(guarded_err.is_panic());
    assert!(
        timer.armed().is_empty(),
        "guarded hold on a runtime thread must not arm the panic-note ack wait"
    );
    write_seam.wait_entered(3);
    write_seam.release();
    assert_eq!(drain_notes(Duration::from_secs(5)), DrainOutcome::Drained);
    let notes = read_notes_in(&pending);
    assert_eq!(notes.len(), 3);
    assert!(notes.iter().any(|n| {
        n.thread == crate::runtime::RUNTIME_THREAD_NAME && n.message == "guarded hold on runtime thread"
    }));
}

#[test]
fn nested_data_mutex_holds_keep_panic_quiet_until_outer_guard_drops() {
    const ENV_KEY: &str = "OCTO_PANIC_CHILD_NESTED_HOLDS";
    if std::env::var_os(ENV_KEY).is_none() {
        let output = run_child_test(
            ENV_KEY,
            "nested_data_mutex_holds_keep_panic_quiet_until_outer_guard_drops",
            &[],
        );
        assert!(
            output.status.success(),
            "child failed: status={:?}\nstdout={}\nstderr={}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return;
    }

    struct KeyA;
    struct KeyB;
    static PREVIOUS_CALLS: AtomicU32 = AtomicU32::new(0);

    let root = tempfile::tempdir().expect("temp dir");
    let pending = root.path().join("crash-reports").join("pending");
    std::panic::set_hook(Box::new(|_| {
        PREVIOUS_CALLS.fetch_add(1, Ordering::SeqCst);
    }));
    let write_seam = test_seams::NoteWriteSeam::new(false);
    let _write_guard = test_seams::install_write_seam(write_seam.clone());
    assert!(install_panic_hook(
        pending.clone(),
        LogFile::off(),
        GateSettings::default().panic_note_wait(),
    ));

    let outer_lock = DataMutex::<u32, KeyA>::new(1);
    let inner_lock = DataMutex::<u32, KeyB>::new(2);
    let handle = std::thread::Builder::new()
        .name("plain-probe".to_string())
        .spawn(move || {
            set_thread_name("plain-probe");
            let outer = outer_lock.lock(&KeyA);
            {
                let _inner = inner_lock.lock(&KeyB);
            }
            // Inner guard dropped; outer guard is still held so panic stays quiet.
            let _ = catch_unwind(AssertUnwindSafe(|| {
                panic!("quiet under outer data mutex");
            }));
            assert_eq!(drain_notes(Duration::from_secs(5)), DrainOutcome::Drained);
            assert_eq!(PREVIOUS_CALLS.load(Ordering::SeqCst), 0);

            drop(outer);
            // Both guards dropped; panic runs loud on the panicking thread.
            let _ = catch_unwind(AssertUnwindSafe(|| {
                panic!("loud after both data mutexes dropped");
            }));
            assert_eq!(PREVIOUS_CALLS.load(Ordering::SeqCst), 1);
        })
        .expect("spawn probe thread");
    handle.join().expect("probe thread finished");

    let threads = write_seam.threads();
    assert_eq!(
        threads,
        vec![WRITER_THREAD.to_string(), "plain-probe".to_string()]
    );
    assert_eq!(read_notes_in(&pending).len(), 2);
}

#[test]
fn full_line_room_drops_repeats_keeps_note_room_and_closed_writer_counts_only() {
    const ENV_KEY: &str = "OCTO_PANIC_CHILD_FULL_AND_CLOSED";
    if std::env::var_os(ENV_KEY).is_none() {
        let output = run_child_test(
            ENV_KEY,
            "full_line_room_drops_repeats_keeps_note_room_and_closed_writer_counts_only",
            &[],
        );
        assert!(
            output.status.success(),
            "child failed: status={:?}\nstdout={}\nstderr={}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return;
    }

    fn repeat_site() {
        panic!("repeat quiet site");
    }

    fn second_site() {
        panic!("second quiet site");
    }

    fn third_site() -> (&'static str, u32, u32) {
        let recorded = std::sync::Mutex::new(None);
        let _ = catch_unwind(AssertUnwindSafe(|| {
            panic_recording_location(&recorded, "third quiet site after writer stop");
        }));
        recorded
            .into_inner()
            .expect("location lock")
            .expect("location recorded")
    }

    let root = tempfile::tempdir().expect("temp dir");
    let pending = root.path().join("crash-reports").join("pending");
    let write_seam = test_seams::NoteWriteSeam::new(true);
    let _write_guard = test_seams::install_write_seam(write_seam.clone());
    assert!(install_panic_hook(
        pending.clone(),
        LogFile::off(),
        GateSettings::default().panic_note_wait(),
    ));

    // First panic claims the slot and blocks the writer inside write_note.
    let _ = std::thread::spawn(|| {
        let _quiet = QuietHold::new(QuietLevel::Guarded);
        let _ = catch_unwind(repeat_site);
    })
    .join();
    write_seam.wait_entered(1);

    // Forty-five repeats at the same known location exceed LINE_ROOM (44), all return without blocking.
    let (done_tx, done_rx) = mpsc::channel();
    for _ in 0..45 {
        let tx = done_tx.clone();
        std::thread::spawn(move || {
            let _quiet = QuietHold::new(QuietLevel::Guarded);
            let _ = catch_unwind(repeat_site);
            let _ = tx.send(());
        });
    }
    for _ in 0..45 {
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("repeat panic thread returned");
    }
    assert!(
        deferred_dropped() >= 1,
        "expected at least one repeat line dropped past LINE_ROOM"
    );

    // A new panic location still finds room in NOTE_QUEUE even while LINE_ROOM is full.
    let _ = std::thread::spawn(|| {
        let _quiet = QuietHold::new(QuietLevel::Guarded);
        let _ = catch_unwind(second_site);
    })
    .join();
    assert!(names_in(&pending, ".json").is_empty());

    write_seam.release();
    assert_eq!(drain_notes(Duration::from_secs(5)), DrainOutcome::Drained);
    assert_eq!(read_notes_in(&pending).len(), 2);

    // Stop the writer; a quiet panic at a third location returns at once, counts 1, and writes no file.
    assert!(test_seams::stop_writer());
    let waiting_before = global_table().waiting();
    let (file, line, col) = std::thread::spawn(|| {
        let _quiet = QuietHold::new(QuietLevel::Guarded);
        third_site()
    })
    .join()
    .expect("third site thread");

    let hash = location_hash(file, line, col);
    let slot = global_table().find(hash).expect("third location claimed a slot");
    assert_eq!(global_table().count_at(slot), 1);
    assert_eq!(global_table().waiting(), waiting_before);
    assert_eq!(read_notes_in(&pending).len(), 2);
}

#[test]
fn runtime_panic_followed_by_immediate_abort_leaves_its_note_on_disk() {
    const ENV_KEY: &str = "OCTO_PANIC_CHILD_ABORT";
    const DIR_KEY: &str = "OCTO_PANIC_CHILD_ABORT_DIR";
    if std::env::var_os(ENV_KEY).is_some() {
        struct AbortOnUnwind;
        impl Drop for AbortOnUnwind {
            fn drop(&mut self) {
                std::process::abort();
            }
        }

        let root = PathBuf::from(std::env::var_os(DIR_KEY).expect("child dir"));
        let pending = root.join("crash-reports").join("pending");
        let log_path = root.join("server.log");
        fs::write(
            &log_path,
            "2026-12-05T10:00:00.000Z  WARN octo::probe: abort tail marker\n",
        )
        .expect("log");
        assert!(install_panic_hook(
            pending,
            LogFile::at(log_path),
            GateSettings::default().panic_note_wait(),
        ));

        let rt = crate::runtime::builder()
            .worker_threads(1)
            .build()
            .expect("runtime");
        let _ = rt.block_on(rt.spawn(async {
            let _abort = AbortOnUnwind;
            panic!("runtime panic before abort");
        }));
        return;
    }

    let dir = tempfile::tempdir().expect("temp dir");
    let dir_str = dir.path().to_str().expect("utf8 path").to_string();
    let output = run_child_test(
        ENV_KEY,
        "runtime_panic_followed_by_immediate_abort_leaves_its_note_on_disk",
        &[(DIR_KEY, &dir_str)],
    );
    assert!(
        !output.status.success(),
        "child must abort right after the panic hook returns"
    );

    let pending = dir.path().join("crash-reports").join("pending");
    let notes = read_notes_in(&pending);
    assert_eq!(notes.len(), 1, "note must be on disk before process abort");
    assert_eq!(notes[0].schema, NOTE_SCHEMA);
    assert_eq!(notes[0].thread, crate::runtime::RUNTIME_THREAD_NAME);
    assert_eq!(notes[0].message, "runtime panic before abort");
    assert!(notes[0].tail.contains("abort tail marker"));

    let store = CrashStore::open(dir.path().join("crash-reports"), Clock::system());
    let panics = ServerPanics::new(Arc::new(SlotTable::new()));
    let report = store
        .ingest(&panics, IngestMode::Startup, IngestScrub::default)
        .expect("ingest");
    assert_eq!(report.stored, 1);
}

#[test]
fn runtime_panic_returns_when_panic_note_timer_fires_under_held_write() {
    const ENV_KEY: &str = "OCTO_PANIC_CHILD_TIMER_BOUND";
    if std::env::var_os(ENV_KEY).is_none() {
        let output = run_child_test(
            ENV_KEY,
            "runtime_panic_returns_when_panic_note_timer_fires_under_held_write",
            &[],
        );
        assert!(
            output.status.success(),
            "child failed: status={:?}\nstdout={}\nstderr={}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return;
    }

    let root = tempfile::tempdir().expect("temp dir");
    let pending = root.path().join("crash-reports").join("pending");
    let write_seam = test_seams::NoteWriteSeam::new(true);
    let _write_guard = test_seams::install_write_seam(write_seam.clone());
    let timer = TimerSeam::new();
    let _timer_guard = test_seams::install_note_wait_timer(timer.clone());
    let configured_wait = Duration::from_secs(300);
    assert!(install_panic_hook(
        pending.clone(),
        LogFile::off(),
        configured_wait,
    ));

    let rt = crate::runtime::builder()
        .worker_threads(1)
        .build()
        .expect("runtime");
    let (done_tx, done_rx) = mpsc::sync_channel::<()>(1);
    let handle = rt.spawn(async move {
        let _ = catch_unwind(|| {
            panic!("held write runtime panic");
        });
        let _ = done_tx.send(());
    });

    write_seam.wait_entered(1);
    let armed = timer.wait_armed_blocking(PANIC_NOTE_TIMER);
    assert_eq!(armed.duration, configured_wait);
    assert!(
        done_rx.try_recv().is_err(),
        "runtime hook stays waiting until ack or panic-note timer"
    );
    assert!(names_in(&pending, ".json").is_empty());

    assert!(timer.fire_label(PANIC_NOTE_TIMER));
    done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("runtime hook returned when timer fired");
    rt.block_on(handle).expect("task completed");
    assert!(
        names_in(&pending, ".json").is_empty(),
        "hook returned before held write was released"
    );

    write_seam.release();
    assert_eq!(drain_notes(Duration::from_secs(5)), DrainOutcome::Drained);
    let notes = read_notes_in(&pending);
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].thread, crate::runtime::RUNTIME_THREAD_NAME);
    assert_eq!(notes[0].message, "held write runtime panic");
}

#[test]
fn writer_panic_in_tail_read_counts_item_and_writes_writer_and_next_notes() {
    const ENV_KEY: &str = "OCTO_PANIC_CHILD_WRITER_PANIC";
    if std::env::var_os(ENV_KEY).is_none() {
        let output = run_child_test(
            ENV_KEY,
            "writer_panic_in_tail_read_counts_item_and_writes_writer_and_next_notes",
            &[],
        );
        assert!(
            output.status.success(),
            "child failed: status={:?}\nstdout={}\nstderr={}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return;
    }

    fn first_item() -> (&'static str, u32, u32) {
        let recorded = std::sync::Mutex::new(None);
        let _ = catch_unwind(AssertUnwindSafe(|| {
            panic_recording_location(&recorded, "first item hits writer tail panic");
        }));
        recorded
            .into_inner()
            .expect("location lock")
            .expect("location recorded")
    }

    fn next_item() {
        panic!("second item after writer recovers");
    }

    let root = tempfile::tempdir().expect("temp dir");
    let pending = root.path().join("crash-reports").join("pending");
    assert!(install_panic_hook(
        pending.clone(),
        LogFile::off(),
        GateSettings::default().panic_note_wait(),
    ));
    test_seams::arm_tail_panic_once();

    let (file, line, col) = std::thread::spawn(|| {
        let _quiet = QuietHold::new(QuietLevel::Guarded);
        first_item()
    })
    .join()
    .expect("first item thread");

    // First drain waits for item 1's turn (which panics and queues the writer's own note).
    assert_eq!(drain_notes(Duration::from_secs(5)), DrainOutcome::Drained);

    let _ = std::thread::spawn(|| {
        let _quiet = QuietHold::new(QuietLevel::Guarded);
        let _ = catch_unwind(next_item);
    })
    .join();

    // Second drain waits for both the writer's own note and item 2's note.
    assert_eq!(drain_notes(Duration::from_secs(5)), DrainOutcome::Drained);

    let slot = global_table()
        .find(location_hash(file, line, col))
        .expect("first item slot");
    assert_eq!(
        global_table().count_at(slot),
        1,
        "panicked writer turn counts the lost note as a failed write"
    );

    let notes = read_notes_in(&pending);
    assert_eq!(notes.len(), 2, "writer panic note and next item note both land");
    assert!(
        notes
            .iter()
            .all(|n| n.message != "first item hits writer tail panic")
    );
    assert!(
        notes
            .iter()
            .any(|n| n.thread == WRITER_THREAD && n.message == "simulated tail read failure"),
        "writer's own panic got a note on the next turn: {notes:?}"
    );
    assert!(
        notes
            .iter()
            .any(|n| n.message == "second item after writer recovers"),
        "next item landed after writer recovered: {notes:?}"
    );
}

#[test]
fn driver_thread_quiet_panic_ingests_with_ticket_label_and_tail() {
    const ENV_KEY: &str = "OCTO_PANIC_CHILD_DRIVER_INGEST";
    if std::env::var_os(ENV_KEY).is_none() {
        let output = run_child_test(
            ENV_KEY,
            "driver_thread_quiet_panic_ingests_with_ticket_label_and_tail",
            &[],
        );
        assert!(
            output.status.success(),
            "child failed: status={:?}\nstdout={}\nstderr={}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return;
    }

    struct DriverKey;
    struct DoneOnDrop(mpsc::SyncSender<()>);
    impl Drop for DoneOnDrop {
        fn drop(&mut self) {
            let _ = self.0.try_send(());
        }
    }

    let root = tempfile::tempdir().expect("temp dir");
    let pending = root.path().join("crash-reports").join("pending");
    let log_path = root.path().join("server.log");
    fs::write(
        &log_path,
        "2026-12-05T10:00:00.000Z  WARN octo::driver: driver quiet tail marker\n",
    )
    .expect("log");
    assert!(install_panic_hook(
        pending.clone(),
        LogFile::at(log_path),
        GateSettings::default().panic_note_wait(),
    ));

    let driver = DriverThread::<DriverKey>::start().expect("driver thread");
    let (done_tx, done_rx) = mpsc::sync_channel::<()>(1);
    let _handle = driver.spawn(&DriverKey, async move {
        let _done = DoneOnDrop(done_tx);
        panic!("driver thread boom");
    });
    done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("driver future unwound");
    driver.shutdown();

    assert_eq!(drain_notes(Duration::from_secs(5)), DrainOutcome::Drained);
    let notes = read_notes_in(&pending);
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].schema, NOTE_SCHEMA);
    assert_eq!(notes[0].thread, "octo-action-drivers");
    assert_eq!(notes[0].message, "driver thread boom");
    assert!(notes[0].tail.contains("driver quiet tail marker"));

    let expected_sig = server_panic_signature(&notes[0].file, &notes[0].message);
    let store = CrashStore::open(root.path().join("crash-reports"), Clock::system());
    let panics = ServerPanics::new(global_table());
    let report = store
        .ingest(&panics, IngestMode::Read, IngestScrub::default)
        .expect("ingest");
    assert_eq!(report.stored, 1);

    let view = store.list().expect("list");
    assert_eq!(view.groups.len(), 1);
    assert_eq!(view.groups[0].group.signature, expected_sig);
    let detail = store
        .detail(&expected_sig)
        .expect("detail")
        .expect("group")
        .text
        .expect("detail text");
    assert!(
        detail.contains("thread 'octo-action-drivers' panicked at"),
        "{detail}"
    );
    assert!(detail.contains("driver quiet tail marker"), "{detail}");
}

#[test]
fn stop_worker_drains_queued_notes_before_ingest_and_times_out_when_held() {
    const ENV_KEY: &str = "OCTO_PANIC_CHILD_DRAIN";
    if std::env::var_os(ENV_KEY).is_none() {
        let output = run_child_test(
            ENV_KEY,
            "stop_worker_drains_queued_notes_before_ingest_and_times_out_when_held",
            &[],
        );
        assert!(
            output.status.success(),
            "child failed: status={:?}\nstdout={}\nstderr={}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return;
    }

    let root = tempfile::tempdir().expect("temp dir");
    let pending = root.path().join("crash-reports").join("pending");
    let write_seam = test_seams::NoteWriteSeam::new(true);
    let _write_guard = test_seams::install_write_seam(write_seam.clone());
    assert!(install_panic_hook(
        pending.clone(),
        LogFile::off(),
        GateSettings::default().panic_note_wait(),
    ));

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");

    // Part 1: stop worker waits in drain_notes until the held write is released, then ingests the note.
    set_stop_drain_bound(Duration::from_secs(5));
    let store = Arc::new(CrashStore::open(
        root.path().join("crash-reports"),
        Clock::system(),
    ));
    let panics = Arc::new(ServerPanics::new(global_table()));
    let workers = Arc::new(WorkerSupervisor::new());
    let ingest_started = Arc::new(AtomicBool::new(false));
    {
        let store = Arc::clone(&store);
        let panics = Arc::clone(&panics);
        let ingest_started = Arc::clone(&ingest_started);
        register_stop_worker(&workers, move || {
            let store = Arc::clone(&store);
            let panics = Arc::clone(&panics);
            let ingest_started = Arc::clone(&ingest_started);
            async move {
                ingest_started.store(true, Ordering::SeqCst);
                let _ = panics.ingest_on_stop(&store, IngestScrub::default);
            }
        });
    }
    rt.block_on(async {
        workers.start();
        while !workers
            .status()
            .iter()
            .any(|w| w.name == STOP_WORKER && w.state == crate::workers::WorkerState::Running)
        {
            tokio::task::yield_now().await;
        }
    });

    let _ = std::thread::spawn(|| {
        let _quiet = QuietHold::new(QuietLevel::Guarded);
        let _ = catch_unwind(|| {
            panic!("queued before shutdown drain");
        });
    })
    .join();
    write_seam.wait_entered(1);

    let shutdown_workers = Arc::clone(&workers);
    let shutdown_task = rt.spawn(async move { shutdown_workers.shutdown(Duration::from_secs(5)).await });
    assert!(!ingest_started.load(Ordering::SeqCst));
    write_seam.release();

    let report = rt.block_on(shutdown_task).expect("shutdown task");
    assert!(report.stopped.iter().any(|name| name == STOP_WORKER));
    assert!(ingest_started.load(Ordering::SeqCst));
    let list = store.list().expect("list");
    assert_eq!(list.groups.len(), 1);
    assert_eq!(
        list.groups[0].group.message.as_deref(),
        Some("queued before shutdown drain")
    );

    // Part 2: with a 50 ms bound and an unreleased write, drain_notes returns TimedOut and shutdown goes on.
    write_seam.hold();
    set_stop_drain_bound(Duration::from_millis(50));
    let _ = std::thread::spawn(|| {
        let _quiet = QuietHold::new(QuietLevel::Guarded);
        let _ = catch_unwind(|| {
            panic!("held past short drain bound");
        });
    })
    .join();
    write_seam.wait_entered(2);
    assert_eq!(drain_notes(Duration::from_millis(50)), DrainOutcome::TimedOut);

    let workers2 = WorkerSupervisor::new();
    let second_ran = Arc::new(AtomicBool::new(false));
    {
        let second_ran = Arc::clone(&second_ran);
        register_stop_worker(&workers2, move || {
            let second_ran = Arc::clone(&second_ran);
            async move {
                second_ran.store(true, Ordering::SeqCst);
            }
        });
    }
    let report2 = rt.block_on(async {
        workers2.start();
        while !workers2
            .status()
            .iter()
            .any(|w| w.name == STOP_WORKER && w.state == crate::workers::WorkerState::Running)
        {
            tokio::task::yield_now().await;
        }
        workers2.shutdown(Duration::from_secs(5)).await
    });
    write_seam.release();
    assert!(second_ran.load(Ordering::SeqCst));
    assert!(report2.stopped.iter().any(|name| name == STOP_WORKER));
}

#[test]
fn quiet_panic_writes_two_default_lines_to_stderr_without_backtrace() {
    const ENV_KEY: &str = "OCTO_PANIC_CHILD_STDERR";
    if std::env::var_os(ENV_KEY).is_some() {
        let root = tempfile::tempdir().expect("temp dir");
        let pending = root.path().join("crash-reports").join("pending");
        assert!(install_panic_hook(
            pending,
            LogFile::off(),
            GateSettings::default().panic_note_wait(),
        ));

        let _ = std::thread::spawn(|| {
            set_thread_name("quiet-alpha");
            let _quiet = QuietHold::new(QuietLevel::Guarded);
            let _ = catch_unwind(|| {
                panic!("quiet alpha boom");
            });
        })
        .join();

        let rt = crate::runtime::builder()
            .worker_threads(1)
            .build()
            .expect("runtime");
        let _ = rt.block_on(rt.spawn(async {
            panic!("quiet runtime boom");
        }));
        assert_eq!(drain_notes(Duration::from_secs(5)), DrainOutcome::Drained);
        return;
    }

    let output = run_child_test(
        ENV_KEY,
        "quiet_panic_writes_two_default_lines_to_stderr_without_backtrace",
        &[("RUST_BACKTRACE", "1")],
    );
    assert!(
        output.status.success(),
        "child failed: status={:?}\nstdout={}\nstderr={}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("thread 'quiet-alpha' panicked at ") && stderr.contains("\nquiet alpha boom\n"),
        "missing guarded quiet panic lines: {stderr}"
    );
    assert!(
        stderr.contains("thread 'tokio-runtime-worker' panicked at ")
            && stderr.contains("\nquiet runtime boom\n"),
        "missing runtime quiet panic lines: {stderr}"
    );
    assert!(
        !stderr.contains("stack backtrace:"),
        "quiet panics must not capture or print a backtrace even with RUST_BACKTRACE=1: {stderr}"
    );
}
