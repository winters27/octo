//! Who may open the store, how a stopped holder is taken over, and how a live one is never overrun.

use std::io::ErrorKind;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc;

use crate::class::FsClass;
use crate::store::{LockKind, Store, StoreError, StoreState};
use crate::test_host::{
    FUSE, Gate, HB, LIMIT, LOCAL, LockStep, NFS_NOLOCK, TestHost, block, count, held_by, insert, leftovers,
    lock_path, open_with_owner, owner_now, owner_path, record, rt, schema_v1, until, wait_state,
};

fn instance_in_owner_file(dir: &std::path::Path) -> Option<String> {
    owner_now(dir).map(|holder| holder.instance)
}

#[test]
fn a_local_store_writes_nothing_to_its_folder_at_rest() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    let a = TestHost::new("host-a", 101, LOCAL);
    let store = a.open(dir.path());
    block(&rt, store.opened()).unwrap();
    let status = store.status();
    assert_eq!(status.lock, LockKind::Ofd);
    assert!(!status.owner_file);
    assert!(!status.single_connection);
    assert_eq!(status.fs_class, Some(FsClass::Local));
    let before = a.writes();
    for _ in 0..10 {
        a.ticker.tick();
    }
    assert_eq!(a.writes(), before, "a heartbeat on a local folder writes nothing");
    assert!(!owner_path(dir.path()).exists());
    block(&rt, store.close());
    dir.close().unwrap();
}

#[test]
fn a_rename_that_lands_on_a_new_owner_puts_it_back_and_one_server_opens() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(owner_path(dir.path()), record("host-gone", 9, "gone", 7)).unwrap();
    let a = TestHost::new("host-a", 101, NFS_NOLOCK);
    let b = TestHost::new("host-b", 202, NFS_NOLOCK);
    let gate = Gate::new();
    let at_rename = Arc::clone(&gate);
    b.on_rename(move || at_rename.pass());
    let sa = a.open(dir.path());
    let sb = b.open(dir.path());
    // B judges the stopped owner and stops right before its rename.
    b.ticker.release();
    gate.wait_blocked(1);
    // A judges it too, renames it, reads it back, removes it, locks and creates its own owner file.
    a.ticker.tick();
    assert_eq!(instance_in_owner_file(dir.path()).as_deref(), Some(sa.instance()));
    // B's rename now takes A's live file: it reads back A's instance, links it back, and is held.
    gate.open();
    let state = wait_state(&rt, &sb, |s| matches!(s, StoreState::Held { .. }));
    assert_eq!(held_by(&state), Some("host-a (process 101)"));
    // A's three checks find its own file in place.
    for _ in 0..3 {
        a.ticker.tick();
    }
    block(&rt, sa.opened()).unwrap();
    assert_eq!(instance_in_owner_file(dir.path()).as_deref(), Some(sa.instance()));
    assert!(leftovers(dir.path()).is_empty());
    assert!(!b.locks().is_held(&lock_path(dir.path())));
    block(&rt, sb.close());
    block(&rt, sa.close());
    dir.close().unwrap();
}

#[test]
fn an_owner_file_whose_counter_moves_keeps_the_store_held_across_windows() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(owner_path(dir.path()), record("host-l", 303, "live", 1)).unwrap();
    let b = TestHost::new("host-b", 202, NFS_NOLOCK);
    let store = b.open(dir.path());
    for beat in 2..6 {
        // B read the owner file once and watches it.
        b.ticker.wait_for_wait();
        std::fs::write(owner_path(dir.path()), record("host-l", 303, "live", beat)).unwrap();
        // B reads it again: the counter moved.
        b.ticker.tick();
        assert_eq!(held_by(&store.status().state), Some("host-l (process 303)"));
        assert!(!b.locks().is_held(&lock_path(dir.path())));
        // B's pause ends and it reads the owner file again.
        b.ticker.tick();
    }
    assert_eq!(instance_in_owner_file(dir.path()).as_deref(), Some("live"));
    block(&rt, store.close());
    dir.close().unwrap();
}

#[test]
fn a_failed_lock_gives_an_owner_file_and_one_connection() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    let a = TestHost::new("host-a", 101, LOCAL);
    a.push_lock(LockStep::Unsupported("No locks available".to_string()));
    let store = open_with_owner(&rt, &a, dir.path());
    let status = store.status();
    assert_eq!(status.lock, LockKind::OwnerFileOnly);
    assert!(status.owner_file);
    assert!(status.single_connection);
    assert_eq!(status.vfs, if cfg!(unix) { "unix-none" } else { "win32" });
    assert!(status.mode.contains("exclusive"), "{}", status.mode);
    assert!(status.note.unwrap_or_default().contains("No locks available"));
    insert(&rt, &store, "one").unwrap();
    assert_eq!(count(&rt, &store), 1);
    assert_eq!(
        instance_in_owner_file(dir.path()).as_deref(),
        Some(store.instance())
    );
    block(&rt, store.close());
    assert!(!owner_path(dir.path()).exists());
    dir.close().unwrap();
}

#[test]
fn a_fuse_folder_gives_an_owner_file_and_the_reader_pool() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    let a = TestHost::new("host-a", 101, FUSE);
    let store = open_with_owner(&rt, &a, dir.path());
    let status = store.status();
    assert_eq!(status.lock, LockKind::OfdWithOwnerFile);
    assert!(status.owner_file);
    assert!(!status.single_connection);
    assert_eq!(status.fs_type, "fuse.sshfs");
    assert_eq!(status.fs_class, Some(FsClass::HostLocal));
    if cfg!(unix) {
        assert_eq!(status.vfs, "unix-excl");
    }
    block(&rt, store.close());
    dir.close().unwrap();
}

fn stopped_owner_is_taken_over(owner_host: &str, owner_pid: u32) {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(owner_path(dir.path()), record(owner_host, owner_pid, "old", 41)).unwrap();
    let b = TestHost::new("octo-91bc", 101, NFS_NOLOCK);
    let store = b.open(dir.path());
    // The judge window, then the three checks of the new owner file.
    for _ in 0..4 {
        b.ticker.tick();
    }
    block(&rt, store.opened()).unwrap();
    assert_eq!(
        instance_in_owner_file(dir.path()).as_deref(),
        Some(store.instance())
    );
    assert!(leftovers(dir.path()).is_empty());
    block(&rt, store.close());
    dir.close().unwrap();
}

#[test]
fn an_owner_file_left_by_a_killed_process_with_our_pid_is_taken_over() {
    stopped_owner_is_taken_over("octo-91bc", 101);
}

#[test]
fn an_owner_file_left_by_a_container_since_recreated_is_taken_over() {
    stopped_owner_is_taken_over("octo-7f3a", 1);
}

#[test]
fn a_host_clock_ten_minutes_off_changes_nothing() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    let a = TestHost::new("host-a", 101, NFS_NOLOCK);
    let b = TestHost::new("host-b", 202, NFS_NOLOCK);
    b.boot.store(600_000, Ordering::SeqCst);
    let sa = open_with_owner(&rt, &a, dir.path());
    let sb = b.open(dir.path());
    // B watches A's owner file while A beats once.
    b.ticker.wait_for_wait();
    a.ticker.tick();
    b.ticker.tick();
    assert_eq!(held_by(&sb.status().state), Some("host-a (process 101)"));
    // A closes and removes its owner file; B opens on its next try.
    block(&rt, sa.close());
    for _ in 0..4 {
        b.ticker.tick();
    }
    block(&rt, sb.opened()).unwrap();
    insert(&rt, &sb, "one").unwrap();
    assert_eq!(sb.status().lease_waits, 0);
    block(&rt, sb.close());
    dir.close().unwrap();
}

#[test]
fn two_servers_racing_a_take_over_open_one() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(owner_path(dir.path()), record("host-gone", 9, "gone", 3)).unwrap();
    let a = TestHost::new("host-a", 101, NFS_NOLOCK);
    let b = TestHost::new("host-b", 202, NFS_NOLOCK);
    let sa = a.open(dir.path());
    let sb = b.open(dir.path());
    // Both watch the stopped owner. A takes it over first; B's second read finds A's new file. B must have read the
    // stopped owner before A takes over, or its first read already sees A's file.
    b.ticker.wait_for_wait();
    a.ticker.tick();
    b.ticker.tick();
    assert_eq!(held_by(&sb.status().state), Some("host-a (process 101)"));
    for _ in 0..3 {
        a.ticker.tick();
    }
    block(&rt, sa.opened()).unwrap();
    assert_eq!(instance_in_owner_file(dir.path()).as_deref(), Some(sa.instance()));
    assert!(!sb.status().state.is_usable());
    block(&rt, sb.close());
    block(&rt, sa.close());
    dir.close().unwrap();
}

#[test]
fn two_servers_opening_an_empty_folder_together_open_one() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    let a = TestHost::new("host-a", 101, NFS_NOLOCK);
    let b = TestHost::new("host-b", 202, NFS_NOLOCK);
    let sa = a.open(dir.path());
    let sb = b.open(dir.path());
    let mut settled = false;
    for _ in 0..12 {
        a.ticker.tick();
        b.ticker.tick();
        let (sta, stb) = (sa.status().state, sb.status().state);
        let one_open =
            (sta.is_usable() && held_by(&stb).is_some()) || (stb.is_usable() && held_by(&sta).is_some());
        if one_open {
            settled = true;
            break;
        }
    }
    assert!(settled, "one server opens and the other is held");
    let winner = if sa.status().state.is_usable() { &sa } else { &sb };
    assert_eq!(
        instance_in_owner_file(dir.path()).as_deref(),
        Some(winner.instance())
    );
    block(&rt, sb.close());
    block(&rt, sa.close());
    dir.close().unwrap();
}

#[derive(Clone, Copy)]
enum WakeFirst {
    Writer,
    Heartbeat,
}

fn paused_owner_is_fenced(first: WakeFirst) {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    let a = TestHost::new("host-a", 101, NFS_NOLOCK);
    let sa = open_with_owner(&rt, &a, dir.path());
    insert(&rt, &sa, "before").unwrap();
    // A's writer is inside a write when A stops.
    let (inside_tx, inside_rx) = mpsc::channel();
    let (go_tx, go_rx) = mpsc::channel::<()>();
    let held = rt.spawn({
        let sa = sa.clone();
        async move {
            sa.write(move |ctx| {
                ctx.execute("INSERT INTO t (id) VALUES ('during')", [])?;
                inside_tx.send(()).unwrap();
                go_rx.recv().unwrap();
                Ok(())
            })
            .await
        }
    });
    inside_rx.recv_timeout(LIMIT).unwrap();
    let queued = rt.spawn({
        let sa = sa.clone();
        async move {
            sa.write(|ctx| {
                ctx.execute("INSERT INTO t (id) VALUES ('after')", [])?;
                Ok(())
            })
            .await
        }
    });
    until("the second write is queued", || sa.queued_writes() == 1);
    // While A is stopped its boot clock runs on and B takes the store over.
    a.boot.fetch_add(60_000, Ordering::SeqCst);
    let b = TestHost::new("host-b", 202, NFS_NOLOCK);
    let sb = b.open(dir.path());
    for _ in 0..4 {
        b.ticker.tick();
    }
    block(&rt, sb.opened()).unwrap();
    match first {
        WakeFirst::Writer => {
            go_tx.send(()).unwrap();
            until("A's commit waits on the lease", || sa.status().lease_waits >= 1);
            a.ticker.release();
        }
        WakeFirst::Heartbeat => {
            a.ticker.release();
            until("A is fenced", || {
                sa.status().note.is_some_and(|note| note.contains("taken over"))
            });
            go_tx.send(()).unwrap();
        }
    }
    assert!(matches!(block(&rt, held).unwrap(), Err(StoreError::Fenced)));
    assert!(matches!(block(&rt, queued).unwrap(), Err(StoreError::Fenced)));
    a.ticker.wait_for_wait();
    assert_eq!(
        sa.status().note.as_deref(),
        Some("store taken over by host-b (process 202)")
    );
    assert_eq!(instance_in_owner_file(dir.path()).as_deref(), Some(sb.instance()));
    assert_eq!(count(&rt, &sb), 1, "only the row from before the pause is there");
    block(&rt, sa.close());
    block(&rt, sb.close());
    dir.close().unwrap();
}

#[test]
fn a_paused_owner_is_fenced_when_its_writer_wakes_first() {
    paused_owner_is_fenced(WakeFirst::Writer);
}

#[test]
fn a_paused_owner_is_fenced_when_its_heartbeat_wakes_first() {
    paused_owner_is_fenced(WakeFirst::Heartbeat);
}

#[test]
fn a_link_that_fails_removes_the_renamed_file_and_holds() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(owner_path(dir.path()), record("host-gone", 9, "gone", 3)).unwrap();
    let b = TestHost::new("host-b", 202, NFS_NOLOCK);
    let owner = owner_path(dir.path());
    // Between B's judgment and its rename, a live server takes the store over.
    b.on_rename(move || std::fs::write(&owner, record("host-l", 303, "live", 1)).unwrap());
    b.fail_link(ErrorKind::Other);
    let store = b.open(dir.path());
    b.ticker.tick();
    assert_eq!(held_by(&store.status().state), Some("host-l (process 303)"));
    assert!(!owner_path(dir.path()).exists(), "the renamed file is removed");
    assert!(leftovers(dir.path()).is_empty());
    // The next try finds no owner file, and still no leftover name.
    b.ticker.tick();
    assert!(leftovers(dir.path()).is_empty());
    block(&rt, store.close());
    dir.close().unwrap();
}

#[test]
fn a_dead_owner_file_on_a_local_folder_is_taken_over_with_an_owner_file_and_a_clean_reopen_makes_none() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(owner_path(dir.path()), record("host-gone", 9, "gone", 3)).unwrap();
    // The lock works, but the stopped server kept the store by its owner file, so the take-over keeps one too.
    let a = TestHost::new("host-a", 101, LOCAL);
    let store = a.open(dir.path());
    for _ in 0..4 {
        a.ticker.tick();
    }
    block(&rt, store.opened()).unwrap();
    let status = store.status();
    assert_eq!(status.lock, LockKind::OfdWithOwnerFile);
    assert!(status.owner_file);
    assert_eq!(
        instance_in_owner_file(dir.path()).as_deref(),
        Some(store.instance())
    );
    assert!(leftovers(dir.path()).is_empty());
    block(&rt, store.close());
    assert!(!owner_path(dir.path()).exists());
    // A clean reopen finds no owner file: the lock alone keeps the store and nothing is written at rest.
    let b = TestHost::new("host-b", 202, LOCAL);
    let store = b.open(dir.path());
    block(&rt, store.opened()).unwrap();
    assert!(!owner_path(dir.path()).exists());
    assert_eq!(store.status().lock, LockKind::Ofd);
    assert!(!store.status().owner_file);
    assert!(leftovers(dir.path()).is_empty());
    let before = b.writes();
    for _ in 0..5 {
        b.ticker.tick();
    }
    assert_eq!(b.writes(), before);
    block(&rt, store.close());
    dir.close().unwrap();
}

#[test]
fn an_owner_file_that_appears_after_a_local_open_fences_before_its_creator_writes() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    let a = TestHost::new("host-a", 101, LOCAL);
    let sa = a.open(dir.path());
    block(&rt, sa.opened()).unwrap();
    // C sees the same folder as a share without locks, so its lock does not meet A's.
    let c = TestHost::new("host-c", 303, NFS_NOLOCK);
    let sc = c.open(dir.path());
    c.ticker.wait_for_wait();
    assert_eq!(instance_in_owner_file(dir.path()).as_deref(), Some(sc.instance()));
    assert_eq!(sc.status().state, StoreState::Opening);
    // Within one interval A sees the owner file and stops.
    a.ticker.tick();
    assert_eq!(
        sa.status().state,
        StoreState::TakenOver {
            by: "host-c (process 303)".to_string()
        }
    );
    assert!(matches!(insert(&rt, &sa, "late"), Err(StoreError::NotOpen(_))));
    assert_eq!(sc.status().state, StoreState::Opening, "C has not opened yet");
    for _ in 0..3 {
        c.ticker.tick();
    }
    block(&rt, sc.opened()).unwrap();
    insert(&rt, &sc, "from-c").unwrap();
    // A tries again and finds C alive.
    a.ticker.tick();
    c.ticker.tick();
    a.ticker.tick();
    assert_eq!(held_by(&sa.status().state), Some("host-c (process 303)"));
    block(&rt, sa.close());
    block(&rt, sc.close());
    dir.close().unwrap();
}

#[test]
fn owner_file_reads_of_300_ms_for_100_ticks_make_no_write_wait() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    let a = TestHost::new("host-a", 101, NFS_NOLOCK);
    let store = open_with_owner(&rt, &a, dir.path());
    a.delay_reads(300);
    for n in 0..100 {
        a.ticker.tick();
        insert(&rt, &store, &format!("row-{n}")).unwrap();
    }
    assert_eq!(store.status().lease_waits, 0);
    assert_eq!(count(&rt, &store), 100);
    block(&rt, store.close());
    dir.close().unwrap();
}

#[test]
fn one_late_tick_makes_a_write_wait_and_then_commit() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    let a = TestHost::new("host-a", 101, NFS_NOLOCK);
    let store = open_with_owner(&rt, &a, dir.path());
    // The boot clock jumps past the lease with no heartbeat (the keeper thread was late).
    a.boot.fetch_add(5_000, Ordering::SeqCst);
    let write = rt.spawn({
        let store = store.clone();
        async move {
            store
                .write(|ctx| {
                    ctx.execute("INSERT INTO t (id) VALUES ('late')", [])?;
                    Ok(())
                })
                .await
        }
    });
    until("the write waits on the lease", || store.status().lease_waits == 1);
    a.ticker.tick();
    block(&rt, write).unwrap().unwrap();
    assert_eq!(count(&rt, &store), 1);
    assert_eq!(store.status().lease_waits, 1);
    block(&rt, store.close());
    dir.close().unwrap();
}

#[test]
fn a_slow_last_check_before_the_open_makes_the_first_write_wait_for_a_heartbeat() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    let a = TestHost::new("host-a", 101, NFS_NOLOCK);
    let store = a.open(dir.path());
    a.ticker.tick();
    a.ticker.tick();
    // The last check before the open answers three intervals late, as a slow share or a long open would.
    a.delay_reads(3 * HB);
    a.ticker.tick();
    block(&rt, store.opened()).unwrap();
    a.delay_reads(0);
    let write = rt.spawn({
        let store = store.clone();
        async move {
            store
                .write(|ctx| {
                    ctx.execute("INSERT INTO t (id) VALUES ('first')", [])?;
                    Ok(())
                })
                .await
        }
    });
    until("the first write waits on the lease", || {
        store.status().lease_waits == 1
    });
    a.ticker.tick();
    block(&rt, write).unwrap().unwrap();
    assert_eq!(count(&rt, &store), 1);
    assert_eq!(store.status().lease_waits, 1);
    block(&rt, store.close());
    dir.close().unwrap();
}

#[test]
fn a_read_back_with_our_judged_instance_but_a_moved_counter_is_put_back() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(owner_path(dir.path()), record("host-l", 303, "live", 5)).unwrap();
    let b = TestHost::new("host-b", 202, NFS_NOLOCK);
    let owner = owner_path(dir.path());
    // The owner was only slow: it beats between B's judgment and B's rename.
    b.on_rename(move || std::fs::write(&owner, record("host-l", 303, "live", 6)).unwrap());
    let store = b.open(dir.path());
    b.ticker.tick();
    assert_eq!(held_by(&store.status().state), Some("host-l (process 303)"));
    let back = owner_now(dir.path()).expect("the owner file is back");
    assert_eq!((back.instance.as_str(), back.beat), ("live", 6));
    assert!(leftovers(dir.path()).is_empty());
    block(&rt, store.close());
    dir.close().unwrap();
}

#[test]
fn the_lease_check_before_each_row_stops_a_long_batch_and_rolls_it_back() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    let a = TestHost::new("host-a", 101, NFS_NOLOCK);
    let store = open_with_owner(&rt, &a, dir.path());
    let (at_tx, at_rx) = mpsc::channel();
    let (go_tx, go_rx) = mpsc::channel::<()>();
    let batch = rt.spawn({
        let store = store.clone();
        async move {
            store
                .write_rows(vec!["a", "b", "c", "d"], move |sp, row| {
                    sp.execute("INSERT INTO t (id) VALUES (?1)", [row])?;
                    if *row == "b" {
                        at_tx.send(()).unwrap();
                        go_rx.recv().unwrap();
                    }
                    Ok(())
                })
                .await
        }
    });
    at_rx.recv_timeout(LIMIT).unwrap();
    std::fs::write(owner_path(dir.path()), record("host-b", 202, "other", 1)).unwrap();
    a.ticker.release();
    until("A is fenced", || store.status().note.is_some());
    go_tx.send(()).unwrap();
    assert!(matches!(block(&rt, batch).unwrap(), Err(StoreError::Fenced)));
    a.ticker.wait_for_wait();
    assert_eq!(crate::test_host::raw_count(&dir.path().join("library.db")), 0);
    block(&rt, store.close());
    dir.close().unwrap();
}

#[test]
fn held_names_the_holder_from_the_lock_file_and_retry_now_opens() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    let a = TestHost::new("host-a", 101, LOCAL);
    let b = TestHost::with_locks("host-b", 202, LOCAL, a.locks());
    let sa = a.open(dir.path());
    block(&rt, sa.opened()).unwrap();
    let sb = b.open(dir.path());
    let state = wait_state(&rt, &sb, |s| matches!(s, StoreState::Held { .. }));
    assert_eq!(held_by(&state), Some("host-a (process 101)"));
    block(&rt, sa.close());
    sb.retry_now();
    block(&rt, sb.opened()).unwrap();
    block(&rt, sb.close());
    dir.close().unwrap();
}

#[test]
fn a_hung_owner_read_ends_writes_fenced_and_close_still_completes() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    let a = TestHost::new("host-a", 101, NFS_NOLOCK);
    let mut options = a.options();
    options.times.watchdog_ms = 300;
    let store = Store::open_with(dir.path().join("library.db"), schema_v1(), options).unwrap();
    for _ in 0..3 {
        a.ticker.tick();
    }
    block(&rt, store.opened()).unwrap();
    let gate = a.gate_reads();
    // The heartbeat's read hangs; the look gives up after 300 ms and the keeper goes on.
    a.ticker.tick();
    gate.wait_blocked(1);
    a.boot.fetch_add(10_000, Ordering::SeqCst);
    assert!(matches!(insert(&rt, &store, "x"), Err(StoreError::Fenced)));
    block(&rt, store.close());
    assert_eq!(store.status().state, StoreState::Closed);
    assert!(
        owner_path(dir.path()).exists(),
        "a folder that does not answer keeps the owner file; the next open judges it"
    );
    gate.open();
    dir.close().unwrap();
}

#[test]
fn a_close_during_a_hung_folder_read_ends_at_once() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    let a = TestHost::new("host-a", 101, NFS_NOLOCK);
    let mut options = a.options();
    options.times.watchdog_ms = 60_000;
    options.times.close_grace_ms = 60_000;
    let store = Store::open_with(dir.path().join("library.db"), schema_v1(), options).unwrap();
    for _ in 0..3 {
        a.ticker.tick();
    }
    block(&rt, store.opened()).unwrap();
    let gate = a.gate_reads();
    a.ticker.release();
    gate.wait_blocked(1);
    // The heartbeat waits up to 60 s for the read, and a close bounds it only to 60 s more; only the close's abort
    // ends that wait within the case's 10 s.
    block(&rt, store.close());
    assert_eq!(store.status().state, StoreState::Closed);
    gate.open();
    dir.close().unwrap();
}

#[test]
fn a_lock_that_does_not_answer_in_time_turns_into_an_owner_file() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    let a = TestHost::new("host-a", 101, LOCAL);
    let gate = Gate::new();
    a.push_lock(LockStep::Block(Arc::clone(&gate)));
    let mut options = a.options();
    options.times.lock_deadline_ms = 300;
    let store = Store::open_with(dir.path().join("library.db"), schema_v1(), options).unwrap();
    for _ in 0..3 {
        a.ticker.tick();
    }
    block(&rt, store.opened()).unwrap();
    let status = store.status();
    assert_eq!(status.lock, LockKind::OwnerFileOnly);
    assert!(
        status
            .note
            .unwrap_or_default()
            .contains("did not answer within 300 ms")
    );
    // The lock comes back late and is let go at once.
    gate.open();
    until("the late lock is let go", || {
        !a.locks().is_held(&lock_path(dir.path()))
    });
    block(&rt, store.close());
    dir.close().unwrap();
}

#[test]
fn a_close_during_a_lock_request_that_does_not_answer_ends_at_once() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    let a = TestHost::new("host-a", 101, LOCAL);
    let gate = Gate::new();
    a.push_lock(LockStep::Block(Arc::clone(&gate)));
    let mut options = a.options();
    options.times.lock_deadline_ms = 60_000;
    let store = Store::open_with(dir.path().join("library.db"), schema_v1(), options).unwrap();
    gate.wait_blocked(1);
    block(&rt, store.close());
    assert_eq!(store.status().state, StoreState::Closed);
    gate.open();
    until("the late lock is let go", || {
        !a.locks().is_held(&lock_path(dir.path()))
    });
    dir.close().unwrap();
}

#[test]
fn leftover_names_go_on_their_second_sighting() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("library.db.owner.deadbeef.1"), "old").unwrap();
    std::fs::write(dir.path().join("library.db.owner.fixedid.4"), "ours").unwrap();
    let a = TestHost::new("host-a", 101, LOCAL);
    let mut options = a.options();
    options.instance = Some("fixedid".to_string());
    let store = Store::open_with(dir.path().join("library.db"), schema_v1(), options).unwrap();
    // Another server's aside means an owner file was taken over here, so even this folder opens with an owner
    // file, through its three checks.
    for _ in 0..3 {
        a.ticker.tick();
    }
    block(&rt, store.opened()).unwrap();
    assert!(store.status().owner_file);
    assert_eq!(
        leftovers(dir.path()),
        vec!["library.db.owner.deadbeef.1".to_string()]
    );
    a.ticker.tick();
    assert!(leftovers(dir.path()).is_empty());
    block(&rt, store.close());
    dir.close().unwrap();
}

#[cfg(target_os = "linux")]
mod real_lock {
    use std::io::{BufRead, BufReader};
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::sync::Arc;
    use std::sync::atomic::AtomicU64;

    use crate::class::FsClass;
    use crate::holder::Holder;
    use crate::host::{LockTry, RealHost, StoreHost};
    use crate::store::{OpenOptions, Store, StoreState};
    use crate::test_host::{HB, block, held_by, rt, schema_v1, test_times, wait_state};
    use crate::ticker::{ManualTicker, Ticker};

    const CHILD_ENV: &str = "OCTO_STORE_CHILD_LOCK";
    const CHILD_READY: &str = "octo-store-child-locked";

    fn real_store(db: &Path) -> (Store, Arc<ManualTicker>) {
        let ticker = ManualTicker::new(HB, Arc::new(AtomicU64::new(0)));
        let options = OpenOptions {
            host: Arc::new(RealHost::new()),
            ticker: Some(Arc::clone(&ticker) as Arc<dyn Ticker>),
            times: test_times(),
            readers: 2,
            instance: None,
            copy_step_pages: 256,
            reader_init: None,
        };
        (Store::open_with(db, schema_v1(), options).unwrap(), ticker)
    }

    #[test]
    fn a_child_holding_the_lock_file_keeps_the_store_held_until_it_exits() {
        let rt = rt();
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("library.db.lock");
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "lock_tests::real_lock::child_holds_lock",
                "--nocapture",
                "--test-threads",
                "1",
            ])
            .env(CHILD_ENV, &lock)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut out = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        loop {
            line.clear();
            assert!(
                out.read_line(&mut line).unwrap() > 0,
                "the child ended before it locked"
            );
            // The test harness prints the child's test name and leaves the line open while it runs, so the ready
            // word ends that line.
            if line.trim_end().ends_with(CHILD_READY) {
                break;
            }
        }
        let (store, ticker) = real_store(&dir.path().join("library.db"));
        let state = wait_state(&rt, &store, |s| matches!(s, StoreState::Held { .. }));
        assert_eq!(
            store.status().fs_class,
            Some(FsClass::Local),
            "this case needs a local temp folder"
        );
        assert!(
            held_by(&state)
                .unwrap()
                .ends_with(&format!("(process {})", child.id())),
            "{state:?}"
        );
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
        // The held store tries again by itself after its pause.
        ticker.tick();
        block(&rt, store.opened()).unwrap();
        block(&rt, store.close());
        dir.close().unwrap();
    }

    #[test]
    fn a_second_store_in_the_same_process_is_held() {
        let rt = rt();
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("library.db");
        let (first, _first_ticker) = real_store(&db);
        block(&rt, first.opened()).unwrap();
        let (second, second_ticker) = real_store(&db);
        let state = wait_state(&rt, &second, |s| matches!(s, StoreState::Held { .. }));
        assert!(
            held_by(&state)
                .unwrap()
                .ends_with(&format!("(process {})", std::process::id())),
            "{state:?}"
        );
        block(&rt, first.close());
        second_ticker.tick();
        block(&rt, second.opened()).unwrap();
        block(&rt, second.close());
        dir.close().unwrap();
    }

    /// Run as a child by the case above: holds the lock until its input closes.
    #[test]
    fn child_holds_lock() {
        let Some(path) = std::env::var_os(CHILD_ENV) else {
            return;
        };
        let host = RealHost::new();
        let LockTry::Locked(mut handle) = host.try_lock(Path::new(&path)) else {
            panic!("the child could not lock");
        };
        let identity = host.identity();
        let holder = Holder {
            host: identity.host,
            boot_id: identity.boot_id,
            instance: "child".to_string(),
            pid: identity.pid,
            start_ticks: identity.start_ticks,
            beat: 0,
        };
        handle.write_record(holder.record().as_bytes()).unwrap();
        println!("{CHILD_READY}");
        let mut sink = String::new();
        let _ = std::io::stdin().read_line(&mut sink);
        drop(handle);
    }
}
