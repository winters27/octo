//! The memory room under fake `/proc` and cgroup files, on a clock that advances when waited on.

use std::path::Path;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;

use super::mem_room::{MEM_CHECK_MS, MEM_WAIT_MS, MemRoom, MemShort, NOT_ENOUGH_MEMORY, needed};
use super::service::ManageClock;

const MB: u64 = 1 << 20;
const GB: u64 = 1 << 30;

type Hook = Box<dyn FnMut(u64) + Send>;

/// A clock that moves when waited on and counts the waits; a hook runs after each wait.
#[derive(Default)]
struct StepClock {
    now: AtomicI64,
    waits: AtomicU64,
    hook: Mutex<Option<Hook>>,
}

impl ManageClock for StepClock {
    fn now_ms(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }

    fn wait(&self, for_ms: u64, stop: &CancellationToken) -> bool {
        if stop.is_cancelled() {
            return false;
        }
        self.now.fetch_add(for_ms as i64, Ordering::SeqCst);
        let count = self.waits.fetch_add(1, Ordering::SeqCst) + 1;
        if let Some(hook) = self.hook.lock().as_mut() {
            hook(count);
        }
        true
    }
}

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().expect("a parent")).expect("folder");
    std::fs::write(path, text).expect("write");
}

fn cgroup(root: &Path, max: &str, current: u64, inactive: Option<u64>) {
    write(root, "sys/fs/cgroup/memory.max", &format!("{max}\n"));
    write(root, "sys/fs/cgroup/memory.current", &format!("{current}\n"));
    if let Some(inactive) = inactive {
        write(
            root,
            "sys/fs/cgroup/memory.stat",
            &format!("anon 1\nfile 2\ninactive_file {inactive}\nactive_file 3\n"),
        );
    }
}

fn meminfo(root: &Path, available: u64) {
    write(
        root,
        "proc/meminfo",
        &format!(
            "MemTotal: 99999999 kB\nMemFree: 1 kB\nMemAvailable: {} kB\n",
            available / 1024
        ),
    );
}

#[test]
fn cache_counts_as_room_and_the_edit_goes_ahead_at_once() {
    let tmp = tempfile::tempdir().expect("tmp");
    cgroup(tmp.path(), &(2 * GB).to_string(), 1900 * MB, Some(1500 * MB));
    meminfo(tmp.path(), 8 * GB);
    let room = MemRoom::new(tmp.path());
    assert_eq!(room.room(), 2 * GB - (1900 * MB - 1500 * MB));
    let clock = StepClock::default();
    assert_eq!(needed(300 * MB), 450 * MB);
    assert_eq!(room.wait_for(300 * MB, &clock, &CancellationToken::new()), Ok(()));
    assert_eq!(
        clock.waits.load(Ordering::SeqCst),
        0,
        "no wait when there is room"
    );
}

#[test]
fn anonymous_memory_waits_sixty_seconds_then_fails_with_words() {
    let tmp = tempfile::tempdir().expect("tmp");
    cgroup(tmp.path(), &(2 * GB).to_string(), 1700 * MB, Some(100 * MB));
    meminfo(tmp.path(), 8 * GB);
    let room = MemRoom::new(tmp.path());
    assert_eq!(room.room(), 2 * GB - (1700 * MB - 100 * MB));
    assert!(
        room.room() < needed(300 * MB),
        "448 MB of room is short of the 450 MB the copy needs"
    );
    let clock = StepClock::default();
    let short = room.wait_for(300 * MB, &clock, &CancellationToken::new());
    assert_eq!(short, Err(MemShort::NoRoom));
    assert_eq!(MemShort::NoRoom.to_string(), NOT_ENOUGH_MEMORY);
    assert_eq!(
        clock.waits.load(Ordering::SeqCst),
        MEM_WAIT_MS / MEM_CHECK_MS,
        "one look a second"
    );
    assert_eq!(
        clock.now_ms(),
        MEM_WAIT_MS as i64,
        "sixty seconds on the run's clock"
    );
}

#[test]
fn memory_freed_during_the_wait_lets_the_edit_go_ahead() {
    let tmp = tempfile::tempdir().expect("tmp");
    cgroup(tmp.path(), &(2 * GB).to_string(), 1700 * MB, Some(100 * MB));
    meminfo(tmp.path(), 8 * GB);
    let clock = StepClock::default();
    let root = tmp.path().to_path_buf();
    *clock.hook.lock() = Some(Box::new(move |count| {
        if count == 3 {
            write(&root, "sys/fs/cgroup/memory.current", &format!("{}\n", GB));
        }
    }));
    let room = MemRoom::new(tmp.path());
    assert_eq!(room.wait_for(300 * MB, &clock, &CancellationToken::new()), Ok(()));
    assert_eq!(clock.waits.load(Ordering::SeqCst), 3);
}

#[test]
fn no_limit_or_no_cgroup_uses_mem_available_alone() {
    let tmp = tempfile::tempdir().expect("tmp");
    meminfo(tmp.path(), 700 * MB);
    assert_eq!(MemRoom::new(tmp.path()).room(), 700 * MB, "no cgroup files");
    cgroup(tmp.path(), "max", 9 * GB, Some(0));
    assert_eq!(MemRoom::new(tmp.path()).room(), 700 * MB, "memory.max reads max");
}

#[test]
fn the_smaller_of_cgroup_room_and_mem_available_wins() {
    let tmp = tempfile::tempdir().expect("tmp");
    cgroup(tmp.path(), &(2 * GB).to_string(), 0, Some(0));
    meminfo(tmp.path(), 500 * MB);
    assert_eq!(
        MemRoom::new(tmp.path()).room(),
        500 * MB,
        "the host's free memory caps a roomy cgroup"
    );
}

#[test]
fn subtractions_saturate_and_an_unreadable_stat_counts_zero() {
    let tmp = tempfile::tempdir().expect("tmp");
    meminfo(tmp.path(), 64 * GB);
    cgroup(tmp.path(), &(2 * GB).to_string(), GB, Some(3 * GB));
    assert_eq!(
        MemRoom::new(tmp.path()).room(),
        2 * GB,
        "inactive_file above memory.current"
    );
    cgroup(tmp.path(), &(2 * GB).to_string(), 3 * GB, Some(0));
    assert_eq!(MemRoom::new(tmp.path()).room(), 0, "use above the limit");
    std::fs::remove_file(tmp.path().join("sys/fs/cgroup/memory.stat")).expect("remove stat");
    cgroup(tmp.path(), &(2 * GB).to_string(), GB, None);
    assert_eq!(
        MemRoom::new(tmp.path()).room(),
        GB,
        "no memory.stat: inactive_file is 0"
    );
}

#[test]
fn a_stop_ends_the_wait_at_once() {
    let tmp = tempfile::tempdir().expect("tmp");
    meminfo(tmp.path(), 0);
    let clock = StepClock::default();
    let stop = CancellationToken::new();
    stop.cancel();
    assert_eq!(
        MemRoom::new(tmp.path()).wait_for(300 * MB, &clock, &stop),
        Err(MemShort::Stopped)
    );
    assert_eq!(clock.waits.load(Ordering::SeqCst), 0);
}
