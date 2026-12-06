//! The panic hook in a real process: one global hook, a note per location, the previous hook
//! still called, a panic while a store lock is held, and the ingest and drain through the store.
//! One test, cases in order, each printed after its assertions pass.
#![allow(clippy::string_slice)]

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use octo::logging::LogFile;
use octo::services::crash_reports::server_panic::{
    IngestMode, IngestScrub, Note, ServerPanics, global_table, install_panic_hook, set_thread_name,
};
use octo::services::crash_reports::store::CrashStore;
use octo_core::common::Clock;
use octo_core::settings::GateSettings;

static PREVIOUS_CALLS: AtomicU32 = AtomicU32::new(0);

fn case(name: &str) {
    println!();
    println!("case: {name}");
}

fn notes_in(dir: &Path) -> Vec<Note> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| name.ends_with(".json"))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
        .iter()
        .map(|name| serde_json::from_slice(&fs::read(dir.join(name)).expect("a note")).expect("note json"))
        .collect()
}

fn first_site() {
    panic!("first boom");
}

fn lock_site(store: &CrashStore) {
    let _ = store.read(|_, _| -> () { panic!("boom while the store lock is held") });
}

fn repeat_site() {
    panic!("repeat boom");
}

fn on_probe_thread(work: fn()) {
    let _ = std::thread::spawn(move || {
        set_thread_name("probe-thread");
        work();
    })
    .join();
}

#[test]
fn the_panic_hook_notes_each_location_once_and_never_blocks() {
    let root = tempfile::tempdir().expect("a temp dir");
    let pending = root.path().join("crash-reports").join("pending");
    let log_path = root.path().join("server.log");
    fs::write(
        &log_path,
        "2026-12-03T10:00:00.000Z  WARN octo::probe: tail marker\n",
    )
    .expect("a log");
    let log = LogFile::at(log_path);

    std::panic::set_hook(Box::new(|info| {
        PREVIOUS_CALLS.fetch_add(1, Ordering::SeqCst);
        // Printed so a failing assertion in this test still shows its message.
        eprintln!("{info}");
    }));
    let note_wait = GateSettings::default().panic_note_wait();
    assert!(install_panic_hook(pending.clone(), log.clone(), note_wait));
    assert!(pending.is_dir(), "the folder is made at install");
    assert!(
        !install_panic_hook(pending.clone(), log, note_wait),
        "a second install is refused"
    );
    case("install makes the pending folder and a second install is refused");

    fs::remove_dir_all(&pending).expect("the folder goes");
    on_probe_thread(first_site);
    let notes = notes_in(&pending);
    assert_eq!(
        notes.len(),
        1,
        "the first panic wrote its note after the folder was removed"
    );
    assert_eq!(notes[0].thread, "probe-thread");
    assert!(notes[0].file.ends_with("panic_hook.rs"), "{}", notes[0].file);
    assert_eq!(notes[0].message, "first boom");
    assert!(notes[0].tail.contains("tail marker"));
    case("the first note is written after the folder is removed, with the thread and the tail");

    assert!(
        PREVIOUS_CALLS.load(Ordering::SeqCst) >= 1,
        "the hook set before it still runs"
    );
    case("the hook that was set before the install is still called");

    let store = Arc::new(CrashStore::open(
        root.path().join("crash-reports"),
        Clock::system(),
    ));
    let (done, finished) = mpsc::channel();
    let held = Arc::clone(&store);
    std::thread::spawn(move || {
        set_thread_name("probe-thread");
        let stopped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| lock_site(&held)));
        // The site panics on purpose: true means it panicked and the thread still finished.
        let _ = done.send(stopped.is_err());
    });
    assert_eq!(
        finished.recv_timeout(Duration::from_secs(5)),
        Ok(true),
        "a panic with the store lock held finished within five seconds"
    );
    assert!(
        store.read(|index, _| index.groups.len()).is_ok(),
        "the store still answers"
    );
    assert_eq!(notes_in(&pending).len(), 2);
    case("a panic while the store lock is held completes and the store still answers");

    let panics = ServerPanics::new(global_table());
    let report = store
        .ingest(&panics, IngestMode::Read, IngestScrub::default)
        .expect("an ingest");
    assert_eq!(report.stored, 2);
    let view = store.list().expect("list");
    assert!(view.groups.iter().all(|entry| {
        entry.group.platform == "server"
            && entry.group.kind == "panic"
            && entry.group.title.starts_with("Server ")
    }));
    case("ingest gives server panic groups");

    for _ in 0..3 {
        on_probe_thread(repeat_site);
    }
    let stopped = panics
        .ingest_on_stop(&store, IngestScrub::default)
        .expect("the stop's ingest");
    assert_eq!(
        (stopped.stored, stopped.drained),
        (1, 2),
        "one note and two counts"
    );
    let group = |view: &octo::services::crash_reports::model::ListView| {
        view.groups
            .iter()
            .find(|entry| entry.group.message.as_deref() == Some("repeat boom"))
            .map(|entry| entry.group.count)
    };
    assert_eq!(group(&store.list().expect("list")), Some(3));
    for _ in 0..2 {
        on_probe_thread(repeat_site);
    }
    let again = panics
        .ingest_on_stop(&store, IngestScrub::default)
        .expect("the next stop's ingest");
    assert_eq!((again.stored, again.drained), (0, 2));
    assert_eq!(group(&store.list().expect("list")), Some(5));
    case("the stop's ingest drains the counts into the group");
}
