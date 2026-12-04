//! Generations wherever an owner file keeps the store: a take-over copies the stopped owner's generation before it
//! writes, beats while it copies, and a late commit of the stopped owner misses the copy. A local folder whose lock
//! works keeps one file; a network folder keeps an owner file even when its lock works.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc;

use rusqlite::config::DbConfig;
use rusqlite::{Connection, OpenFlags};
use tokio::runtime::Runtime;

use crate::class::FsClass;
use crate::generation::{self, Names, gen_text, parse_gen};
use crate::store::{LockKind, Store, StoreError, StoreState};
use crate::test_host::{
    LIMIT, LOCAL, LockStep, NFS, NFS_NOLOCK, TestHost, block, count, held_by, insert, open_with_owner,
    owner_path, raw_count, record, rt, schema_v1, until, wait_state,
};

/// Rows of 4 KB each, so the file spans many pages and a copy of one page per step takes many steps.
const ROWS: i64 = 12;

/// A library written and closed by a server on a local folder.
fn seed(rt: &Runtime, dir: &Path) {
    let host = TestHost::new("host-s", 404, LOCAL);
    let store = host.open(dir);
    block(rt, store.opened()).unwrap();
    for n in 0..ROWS {
        let id = format!("seed-{n}");
        block(
            rt,
            store.write(move |ctx| {
                ctx.execute("INSERT INTO t (id, body) VALUES (?1, zeroblob(4096))", [&id])?;
                Ok(())
            }),
        )
        .unwrap();
    }
    block(rt, store.close());
}

/// The owner file of a server that stopped.
fn stopped_owner(dir: &Path) {
    std::fs::write(owner_path(dir), record("host-gone", 9, "gone", 3)).unwrap();
}

/// Opens with a copy that moves one page per step.
fn open_slow_copy(host: &Arc<TestHost>, dir: &Path) -> Store {
    let mut options = host.options();
    options.copy_step_pages = 1;
    Store::open_with(dir.join("library.db"), schema_v1(), options).expect("the store starts")
}

fn recorded(dir: &Path) -> Option<u64> {
    std::fs::read(dir.join("library.gen"))
        .ok()
        .and_then(|bytes| parse_gen(&bytes))
}

fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .expect("the case folder lists")
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .collect();
    names.sort();
    names
}

fn copies(dir: &Path) -> Vec<String> {
    names_in(dir)
        .into_iter()
        .filter(|name| name.contains(".copy."))
        .collect()
}

/// Adds a row to `db` from outside the store, on the file layer the store uses for that folder.
fn raw_insert(db: &Path, id: &str) {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = if cfg!(unix) {
        Connection::open_with_flags_and_vfs(db, flags, "unix-excl")
    } else {
        Connection::open_with_flags(db, flags)
    }
    .expect("the file opens");
    conn.execute("INSERT INTO t (id) VALUES (?1)", [id])
        .expect("the row goes in");
}

/// Rows `leave_wal_frames` adds.
const WAL_ROWS: i64 = 4;

/// Adds `WAL_ROWS` rows to `db` from outside the store and leaves them in its write-ahead log: no automatic
/// checkpoint, and a close with no checkpoint.
fn leave_wal_frames(db: &Path) {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = if cfg!(unix) {
        Connection::open_with_flags_and_vfs(db, flags, "unix-excl")
    } else {
        Connection::open_with_flags(db, flags)
    }
    .expect("the file opens");
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
        .expect("the close skips its checkpoint");
    conn.execute_batch("PRAGMA wal_autocheckpoint = 0")
        .expect("automatic checkpoints stop");
    for n in 0..WAL_ROWS {
        conn.execute(
            "INSERT INTO t (id, body) VALUES (?1, zeroblob(4096))",
            [format!("wal-{n}")],
        )
        .expect("the row goes in");
    }
}

fn has_row(rt: &Runtime, store: &Store, id: &str) -> bool {
    let id = id.to_string();
    let found: i64 = block(
        rt,
        store.read(move |conn| {
            conn.query_row("SELECT count(*) FROM t WHERE id = ?1", [&id], |row| row.get(0))
        }),
    )
    .unwrap();
    found == 1
}

/// Steps a store through the judge window and two checks of its new owner file, then arms a turnstile on its owner
/// file reads and lets the third check through: answers once the copy is between its first two steps.
fn copy_under_way(host: &Arc<TestHost>) -> Arc<crate::test_host::Turnstile> {
    for _ in 0..3 {
        host.ticker.tick();
    }
    let turn = host.turnstile_owner_reads();
    host.ticker.release();
    turn.wait_arrivals(1);
    turn.pass_one();
    turn.wait_arrivals(2);
    turn
}

#[test]
fn generation_names_parse_and_leave_other_files_alone() {
    let names = Names::new("library.db");
    assert_eq!(names.file(0), "library.db");
    assert_eq!(names.file(3), "library.3.db");
    assert_eq!(names.gen_file(), "library.gen");
    assert_eq!(names.generation_of("library.3.db-wal"), Some(3));
    assert_eq!(names.generation_of("library.db-shm"), Some(0));
    for other in [
        "library.db.owner",
        "library.db.lock",
        "library.db.before-migration",
        "library.3.db.damaged-1",
        "library.03.db",
        "library.x.db",
        "library.gen",
    ] {
        assert_eq!(names.generation_of(other), None, "{other}");
    }
    assert_eq!(
        names.copy_temp_of(&names.copy_temp(4, "abc")),
        Some((4, "abc".to_string()))
    );
    assert_eq!(
        names.copy_temp_of("library.4.db.copy.abc-journal"),
        Some((4, "abc".to_string()))
    );
    assert_eq!(names.gen_temp_of(&names.gen_temp("abc")).as_deref(), Some("abc"));
    assert_eq!(parse_gen(gen_text(7).as_bytes()), Some(7));
    assert_eq!(parse_gen(b"7\n"), None);
    let listing = [
        "library.db",
        "library.2.db",
        "library.5.db-wal",
        "library.6.db.copy.x",
    ]
    .map(String::from);
    assert_eq!(
        generation::live(&names, None, &listing),
        0,
        "with no record, numbered files are not trusted"
    );
    assert_eq!(
        generation::live(&names, Some(1), &listing),
        2,
        "a companion alone is no finished generation"
    );
    assert_eq!(
        generation::live(&names, Some(3), &listing),
        3,
        "a lower finished file never wins"
    );
    assert_eq!(
        generation::next(&names, Some(1), &listing),
        7,
        "a new number goes above unfinished copies too"
    );
}

#[test]
fn a_paused_owners_late_commit_answers_lease_lost_and_misses_the_new_generation() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    let a = TestHost::new("host-a", 101, NFS_NOLOCK);
    let sa = open_with_owner(&rt, &a, dir.path());
    insert(&rt, &sa, "before").unwrap();
    // A's writer stops inside its commit, after the lease check before it.
    let (inside_tx, inside_rx) = mpsc::channel();
    let (go_tx, go_rx) = mpsc::channel::<()>();
    let boot = Arc::clone(&a.boot);
    let late = rt.spawn({
        let sa = sa.clone();
        async move {
            sa.write(move |ctx| {
                ctx.execute("INSERT INTO t (id) VALUES ('late')", [])?;
                let mut pause = Some((inside_tx, go_rx, boot));
                ctx.commit_hook(Some(move || {
                    if let Some((inside, go, boot)) = pause.take() {
                        let _ = inside.send(());
                        let _ = go.recv();
                        // The pause counts on the boot clock, as a stopped process's pause does.
                        boot.fetch_add(60_000, Ordering::SeqCst);
                    }
                    false
                }));
                Ok(())
            })
            .await
        }
    });
    inside_rx.recv_timeout(LIMIT).unwrap();
    // B takes the store over, copies A's generation and writes in the copy.
    let b = TestHost::new("host-b", 202, NFS_NOLOCK);
    let sb = b.open(dir.path());
    for _ in 0..4 {
        b.ticker.tick();
    }
    block(&rt, sb.opened()).unwrap();
    assert_eq!(sb.path(), dir.path().join("library.1.db"));
    assert_eq!(sb.status().generation, 1);
    assert_eq!(recorded(dir.path()), Some(1));
    insert(&rt, &sb, "from-b").unwrap();
    // A's commit lands in generation 0; the check after it waits on the lease and A's heartbeat finds B.
    go_tx.send(()).unwrap();
    until("A's commit waits on the lease", || sa.status().lease_waits >= 1);
    a.ticker.release();
    assert!(matches!(block(&rt, late).unwrap(), Err(StoreError::LeaseLost)));
    assert_eq!(count(&rt, &sb), 2);
    assert!(has_row(&rt, &sb, "before") && has_row(&rt, &sb, "from-b"));
    assert!(
        !has_row(&rt, &sb, "late"),
        "the late commit is not in the live generation"
    );
    a.ticker.wait_for_wait();
    block(&rt, sa.close());
    assert_eq!(
        raw_count(&dir.path().join("library.db")),
        2,
        "it landed in generation 0"
    );
    block(&rt, sb.close());
    dir.close().unwrap();
}

/// Unix only: the owner-file-only server's connection keeps SQLite's exclusive locking mode, which on Windows holds a
/// real lock on the file that the copy's read would wait on; Linux builds that open on `unix-none`, which takes none.
#[cfg(unix)]
#[test]
fn a_local_owner_file_server_stopped_mid_commit_is_fenced_by_a_new_generation_when_a_locking_server_takes_over()
 {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    // A's lock call fails on this local folder, so A keeps the store by its owner file alone.
    let a = TestHost::new("host-a", 101, LOCAL);
    a.push_lock(LockStep::Unsupported("No locks available".to_string()));
    let sa = open_with_owner(&rt, &a, dir.path());
    assert_eq!(sa.status().lock, LockKind::OwnerFileOnly);
    insert(&rt, &sa, "before").unwrap();
    // A's writer stops inside its commit, after the lease check before it.
    let (inside_tx, inside_rx) = mpsc::channel();
    let (go_tx, go_rx) = mpsc::channel::<()>();
    let boot = Arc::clone(&a.boot);
    let late = rt.spawn({
        let sa = sa.clone();
        async move {
            sa.write(move |ctx| {
                ctx.execute("INSERT INTO t (id) VALUES ('late')", [])?;
                let mut pause = Some((inside_tx, go_rx, boot));
                ctx.commit_hook(Some(move || {
                    if let Some((inside, go, boot)) = pause.take() {
                        let _ = inside.send(());
                        let _ = go.recv();
                        boot.fetch_add(60_000, Ordering::SeqCst);
                    }
                    false
                }));
                Ok(())
            })
            .await
        }
    });
    inside_rx.recv_timeout(LIMIT).unwrap();
    // B's lock works on the same folder, but A never held it: B takes A's owner file over and copies first.
    let b = TestHost::new("host-b", 202, LOCAL);
    let sb = b.open(dir.path());
    for _ in 0..4 {
        b.ticker.tick();
    }
    block(&rt, sb.opened()).unwrap();
    assert_eq!(sb.status().lock, LockKind::OfdWithOwnerFile);
    assert_eq!(sb.path(), dir.path().join("library.1.db"));
    assert_eq!(recorded(dir.path()), Some(1));
    insert(&rt, &sb, "from-b").unwrap();
    // A's commit lands in generation 0; the check after it waits on the lease and A's heartbeat finds B.
    go_tx.send(()).unwrap();
    until("A's commit waits on the lease", || sa.status().lease_waits >= 1);
    a.ticker.release();
    assert!(matches!(block(&rt, late).unwrap(), Err(StoreError::LeaseLost)));
    assert!(has_row(&rt, &sb, "before") && has_row(&rt, &sb, "from-b"));
    assert!(
        !has_row(&rt, &sb, "late"),
        "the late commit is not in the live generation"
    );
    assert_eq!(count(&rt, &sb), 2);
    a.ticker.wait_for_wait();
    block(&rt, sa.close());
    assert_eq!(
        raw_count(&dir.path().join("library.db")),
        2,
        "it landed in generation 0"
    );
    block(&rt, sb.close());
    dir.close().unwrap();
}

#[test]
fn a_source_that_changes_during_the_copy_is_copied_again() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    seed(&rt, dir.path());
    stopped_owner(dir.path());
    let b = TestHost::new("host-b", 202, NFS_NOLOCK);
    let store = open_slow_copy(&b, dir.path());
    let turn = copy_under_way(&b);
    // Generation 0 changes under the copy.
    raw_insert(&dir.path().join("library.db"), "changed");
    turn.disarm();
    let state = wait_state(&rt, &store, |s| matches!(s, StoreState::Failed { .. }));
    assert!(
        state.describe().contains("changed while it was copied"),
        "{state:?}"
    );
    assert_eq!(
        store.status().note.as_deref(),
        Some("Copying the library to a new generation (attempt 1)")
    );
    assert!(copies(dir.path()).is_empty(), "the rejected copy is gone");
    assert!(!dir.path().join("library.1.db").exists());
    assert_eq!(
        recorded(dir.path()),
        Some(0),
        "the record named the source before the first copy"
    );
    // The pause, then a new owner file and its three checks, then the second copy.
    for _ in 0..4 {
        b.ticker.tick();
    }
    block(&rt, store.opened()).unwrap();
    assert_eq!(store.path(), dir.path().join("library.1.db"));
    assert_eq!(recorded(dir.path()), Some(1));
    assert_eq!(count(&rt, &store), ROWS + 1);
    assert!(has_row(&rt, &store, "changed"));
    block(&rt, store.close());
    dir.close().unwrap();
}

#[test]
fn a_copy_that_fills_the_disk_names_the_space_and_parks_before_it_tries_again() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    seed(&rt, dir.path());
    stopped_owner(dir.path());
    let b = TestHost::new("host-b", 202, NFS_NOLOCK);
    // One page a step, so the second step meets the full disk with part of the copy written.
    b.fill_disk_at_copy_step(2);
    let store = open_slow_copy(&b, dir.path());
    // The judge window and two checks of the new owner file; the third check lets the copy begin.
    for _ in 0..3 {
        b.ticker.tick();
    }
    b.ticker.release();
    let state = wait_state(&rt, &store, |s| matches!(s, StoreState::Failed { .. }));
    assert!(state.describe().contains("the disk is full"), "{state:?}");
    let source = dir.path().join("library.db");
    let wal = dir.path().join("library.db-wal");
    let need =
        std::fs::metadata(&source).map_or(0, |m| m.len()) + std::fs::metadata(&wal).map_or(0, |m| m.len());
    assert_eq!(
        store.status().note,
        Some(format!(
            "Copying the library to a new generation (attempt 1): the disk is full: copying the library database \
             needs about {} MB free beside it",
            need.div_ceil(1_048_576).max(1)
        ))
    );
    assert!(copies(dir.path()).is_empty(), "the partial copy is gone");
    assert!(!dir.path().join("library.1.db").exists());
    assert_eq!(recorded(dir.path()), Some(0));
    // The keeper parks instead of pausing one interval.
    assert_eq!(b.ticker.wait_length(), u64::from(crate::keeper::PARK_HALVES));
    // The park, then a new owner file and its three checks, then a copy with room.
    for _ in 0..4 {
        b.ticker.tick();
    }
    block(&rt, store.opened()).unwrap();
    assert_eq!(store.path(), dir.path().join("library.1.db"));
    assert_eq!(recorded(dir.path()), Some(1));
    assert_eq!(count(&rt, &store), ROWS);
    block(&rt, store.close());
    dir.close().unwrap();
}

#[test]
fn a_damaged_library_that_did_not_change_ends_corrupt_instead_of_copying_again() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    seed(&rt, dir.path());
    stopped_owner(dir.path());
    // Every page after the first (which holds the schema and the header) is overwritten.
    let db = dir.path().join("library.db");
    for companion in ["library.db-wal", "library.db-shm"] {
        let _ = std::fs::remove_file(dir.path().join(companion));
    }
    let mut bytes = std::fs::read(&db).unwrap();
    let page = match u16::from_be_bytes([bytes[16], bytes[17]]) {
        1 => 65_536,
        size => usize::from(size),
    };
    assert!(bytes.len() > page * 2, "the seed spans many pages");
    bytes[page..].fill(0xFF);
    std::fs::write(&db, &bytes).unwrap();
    let b = TestHost::new("host-b", 202, NFS_NOLOCK);
    let store = b.open(dir.path());
    // The judge window and two checks of the new owner file; the third check lets the copy begin.
    for _ in 0..3 {
        b.ticker.tick();
    }
    b.ticker.release();
    let state = wait_state(&rt, &store, |s| matches!(s, StoreState::Corrupt { .. }));
    assert!(matches!(state, StoreState::Corrupt { .. }), "{state:?}");
    assert_eq!(
        store.status().note.as_deref(),
        Some("Copying the library to a new generation (attempt 1)")
    );
    assert!(copies(dir.path()).is_empty(), "{:?}", names_in(dir.path()));
    assert!(!dir.path().join("library.1.db").exists());
    assert_eq!(recorded(dir.path()), Some(0));
    block(&rt, store.close());
    dir.close().unwrap();
}

#[test]
fn a_library_damaged_on_its_first_page_ends_corrupt_when_a_take_over_begins_its_copy() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    seed(&rt, dir.path());
    stopped_owner(dir.path());
    // The header is overwritten, so the copy source's first read answers that the file is not a database.
    let db = dir.path().join("library.db");
    for companion in ["library.db-wal", "library.db-shm"] {
        let _ = std::fs::remove_file(dir.path().join(companion));
    }
    let mut bytes = std::fs::read(&db).unwrap();
    bytes[..100].fill(0xFF);
    std::fs::write(&db, &bytes).unwrap();
    let b = TestHost::new("host-b", 202, NFS_NOLOCK);
    let store = b.open(dir.path());
    // The judge window and two checks of the new owner file; the third check lets the copy begin.
    for _ in 0..3 {
        b.ticker.tick();
    }
    b.ticker.release();
    let state = wait_state(&rt, &store, |s| {
        matches!(s, StoreState::Corrupt { .. } | StoreState::Failed { .. })
    });
    assert!(matches!(state, StoreState::Corrupt { .. }), "{state:?}");
    assert!(copies(dir.path()).is_empty(), "{:?}", names_in(dir.path()));
    assert!(!dir.path().join("library.1.db").exists());
    block(&rt, store.close());
    dir.close().unwrap();
}

#[test]
fn a_take_over_aside_alone_makes_the_next_owner_copy_first() {
    let rt = rt();
    for class in [NFS_NOLOCK, LOCAL] {
        let dir = tempfile::tempdir().unwrap();
        seed(&rt, dir.path());
        // A server moved a stopped owner's file aside and stopped before it wrote its own: the aside is all that is
        // left.
        std::fs::write(
            dir.path().join("library.db.owner.dead.1"),
            record("host-gone", 9, "gone", 3),
        )
        .unwrap();
        assert!(!owner_path(dir.path()).exists());
        let e = TestHost::new("host-e", 606, class);
        let store = open_with_owner(&rt, &e, dir.path());
        assert_eq!(store.path(), dir.path().join("library.1.db"), "{class}");
        assert_eq!(store.status().generation, 1, "{class}");
        assert!(store.status().owner_file, "{class}");
        assert_eq!(recorded(dir.path()), Some(1), "{class}");
        assert_eq!(count(&rt, &store), ROWS, "{class}");
        block(&rt, store.close());
        dir.close().unwrap();
    }
}

#[test]
fn a_copy_leaves_the_source_write_ahead_log_as_it_was() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    seed(&rt, dir.path());
    let wal = dir.path().join("library.db-wal");
    leave_wal_frames(&dir.path().join("library.db"));
    let wal_bytes = std::fs::metadata(&wal).unwrap().len();
    assert!(wal_bytes > 0, "the seed leaves frames in the log");
    stopped_owner(dir.path());
    let b = TestHost::new("host-b", 202, NFS_NOLOCK);
    let store = b.open(dir.path());
    for _ in 0..4 {
        b.ticker.tick();
    }
    block(&rt, store.opened()).unwrap();
    assert_eq!(store.path(), dir.path().join("library.1.db"));
    assert_eq!(
        count(&rt, &store),
        ROWS + WAL_ROWS,
        "the copy took the log's rows"
    );
    assert_eq!(
        std::fs::metadata(&wal).unwrap().len(),
        wal_bytes,
        "closing the copy's source wrote nothing to generation 0"
    );
    block(&rt, store.close());
    dir.close().unwrap();
}

#[test]
fn a_stray_numbered_file_with_no_generation_record_is_never_opened_or_removed() {
    let rt = rt();
    for class in [LOCAL, NFS_NOLOCK] {
        let dir = tempfile::tempdir().unwrap();
        seed(&rt, dir.path());
        let stray = dir.path().join("library.7.db");
        std::fs::write(&stray, b"a file someone else keeps").unwrap();
        let a = TestHost::new("host-a", 101, class);
        let store = if class == LOCAL {
            let store = a.open(dir.path());
            block(&rt, store.opened()).unwrap();
            store
        } else {
            open_with_owner(&rt, &a, dir.path())
        };
        assert_eq!(store.path(), dir.path().join("library.db"), "{class}");
        assert_eq!(store.status().generation, 0, "{class}");
        assert_eq!(count(&rt, &store), ROWS, "{class}");
        // Two heartbeats a heartbeat interval apart: a leftover goes on the second.
        a.ticker.tick();
        a.ticker.tick();
        assert!(stray.exists(), "{class}");
        assert!(dir.path().join("library.db").exists(), "{class}");
        assert_eq!(count(&rt, &store), ROWS, "{class}");
        block(&rt, store.close());
        assert_eq!(std::fs::read(&stray).unwrap(), b"a file someone else keeps");
        assert_eq!(recorded(dir.path()), None, "{class}");
        dir.close().unwrap();
    }
}

#[test]
fn an_old_generation_goes_on_its_second_sighting() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    seed(&rt, dir.path());
    stopped_owner(dir.path());
    let b = TestHost::new("host-b", 202, NFS_NOLOCK);
    let store = b.open(dir.path());
    for _ in 0..4 {
        b.ticker.tick();
    }
    block(&rt, store.opened()).unwrap();
    assert_eq!(store.path(), dir.path().join("library.1.db"));
    assert!(dir.path().join("library.db").exists());
    // The first heartbeat sees generation 0; the next, a heartbeat interval on, removes it with its companions.
    b.ticker.tick();
    assert!(dir.path().join("library.db").exists(), "seen once, kept");
    b.ticker.tick();
    assert!(!dir.path().join("library.db").exists());
    assert!(
        names_in(dir.path())
            .iter()
            .all(|name| !name.starts_with("library.db-"))
    );
    assert!(dir.path().join("library.1.db").exists());
    assert_eq!(count(&rt, &store), ROWS);
    block(&rt, store.close());
    dir.close().unwrap();
}

#[test]
fn a_local_folder_with_working_locks_copies_only_when_it_takes_an_owner_file_over() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    seed(&rt, dir.path());
    // The seed's server held the store by its lock alone: no owner file, no generation file, no copy.
    assert!(!owner_path(dir.path()).exists());
    assert_eq!(recorded(dir.path()), None);
    stopped_owner(dir.path());
    let b = TestHost::new("host-b", 202, LOCAL);
    let store = b.open(dir.path());
    // The judge window and the three checks of B's own owner file: a stopped server's owner file means it did not
    // hold the lock, so the lock cannot fence it and B copies first.
    for _ in 0..4 {
        b.ticker.tick();
    }
    block(&rt, store.opened()).unwrap();
    assert_eq!(store.status().lock, LockKind::OfdWithOwnerFile);
    assert_eq!(store.path(), dir.path().join("library.1.db"));
    assert_eq!(store.status().generation, 1);
    assert_eq!(recorded(dir.path()), Some(1));
    assert!(copies(dir.path()).is_empty(), "{:?}", names_in(dir.path()));
    assert_eq!(count(&rt, &store), ROWS);
    block(&rt, store.close());
    // The next open finds no owner file, so the lock alone keeps it, and it still opens the recorded generation.
    let e = TestHost::new("host-e", 606, LOCAL);
    let se = e.open(dir.path());
    block(&rt, se.opened()).unwrap();
    assert_eq!(se.status().lock, LockKind::Ofd);
    assert!(!owner_path(dir.path()).exists());
    assert_eq!(se.path(), dir.path().join("library.1.db"));
    assert!(!dir.path().join("library.2.db").exists());
    assert_eq!(count(&rt, &se), ROWS);
    block(&rt, se.close());
    dir.close().unwrap();
}

#[test]
fn a_generation_record_whose_file_is_missing_fails_the_open_and_never_falls_back() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    seed(&rt, dir.path());
    std::fs::write(dir.path().join("library.gen"), gen_text(2)).unwrap();
    let a = TestHost::new("host-a", 101, LOCAL);
    let store = a.open(dir.path());
    let state = wait_state(&rt, &store, |s| {
        matches!(s, StoreState::Corrupt { .. } | StoreState::Failed { .. })
    });
    assert!(matches!(state, StoreState::Corrupt { .. }), "{state:?}");
    assert!(state.describe().contains("library.2.db is missing"), "{state:?}");
    assert!(
        !dir.path().join("library.2.db").exists(),
        "no empty file is made under the recorded name"
    );
    assert_eq!(
        raw_count(&dir.path().join("library.db")),
        ROWS,
        "the plain file is left as it was"
    );
    assert!(matches!(insert(&rt, &store, "x"), Err(StoreError::NotOpen(_))));
    // A rebuild is taken from here: it makes a fresh file under the recorded name and leaves the plain file alone.
    block(&rt, store.rebuild()).unwrap();
    assert!(store.state().borrow().is_usable());
    assert_eq!(store.path(), dir.path().join("library.2.db"));
    assert_eq!(store.status().generation, 2);
    assert_eq!(count(&rt, &store), 0);
    assert_eq!(
        raw_count(&dir.path().join("library.db")),
        ROWS,
        "the plain file is still left as it was"
    );
    block(&rt, store.close());
    dir.close().unwrap();
}

#[test]
fn a_third_server_sees_the_new_owner_alive_throughout_a_long_copy() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    seed(&rt, dir.path());
    stopped_owner(dir.path());
    let b = TestHost::new("host-b", 202, NFS_NOLOCK);
    let sb = open_slow_copy(&b, dir.path());
    let turn = copy_under_way(&b);
    // C reads B's owner file and watches it.
    let c = TestHost::new("host-c", 303, NFS_NOLOCK);
    let sc = c.open(dir.path());
    c.ticker.wait_for_wait();
    for window in 0..3u64 {
        // B copies one more step and beats.
        turn.pass_one();
        turn.wait_arrivals(3 + window);
        // C's watch ends: the counter moved, so B is alive.
        c.ticker.tick();
        assert_eq!(held_by(&sc.status().state), Some("host-b (process 202)"));
        assert!(!sb.status().state.is_usable(), "B is still copying");
        assert!(!dir.path().join("library.1.db").exists());
        // C's pause ends; it reads B's owner file and watches again.
        c.ticker.tick();
    }
    turn.disarm();
    block(&rt, sb.opened()).unwrap();
    assert_eq!(sb.path(), dir.path().join("library.1.db"));
    assert_eq!(count(&rt, &sb), ROWS);
    assert_eq!(held_by(&sc.status().state), Some("host-b (process 202)"));
    block(&rt, sc.close());
    block(&rt, sb.close());
    dir.close().unwrap();
}

#[test]
fn a_lease_lost_mid_copy_leaves_no_new_generation_file() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    seed(&rt, dir.path());
    stopped_owner(dir.path());
    let b = TestHost::new("host-b", 202, NFS_NOLOCK);
    let store = open_slow_copy(&b, dir.path());
    let turn = copy_under_way(&b);
    // Another server takes the store over between two of B's steps.
    std::fs::write(owner_path(dir.path()), record("host-l", 303, "live", 1)).unwrap();
    turn.disarm();
    let state = wait_state(&rt, &store, |s| matches!(s, StoreState::Held { .. }));
    assert_eq!(held_by(&state), Some("host-l (process 303)"));
    assert!(copies(dir.path()).is_empty(), "the unfinished copy is gone");
    assert!(
        names_in(dir.path())
            .iter()
            .all(|name| !name.starts_with("library.1.")),
        "{:?}",
        names_in(dir.path())
    );
    assert_eq!(
        recorded(dir.path()),
        Some(0),
        "only the record written before the copy"
    );
    assert_eq!(raw_count(&dir.path().join("library.db")), ROWS);
    block(&rt, store.close());
    dir.close().unwrap();
}

#[test]
fn a_crash_mid_copy_makes_the_next_owner_copy_again_from_the_last_generation() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    seed(&rt, dir.path());
    // A copier stopped for good mid-copy: its owner file, its kept aside, its unfinished copy and the record it wrote
    // before copying stay behind, so generation 0 is still live.
    std::fs::write(dir.path().join("library.gen"), gen_text(0)).unwrap();
    std::fs::write(owner_path(dir.path()), record("host-d", 505, "dead", 9)).unwrap();
    std::fs::write(
        dir.path().join("library.db.owner.dead.1"),
        record("host-gone", 9, "gone", 3),
    )
    .unwrap();
    std::fs::write(dir.path().join("library.1.db.copy.dead"), b"half a copy").unwrap();
    std::fs::write(
        dir.path().join("library.1.db.copy.dead-journal"),
        b"half a journal",
    )
    .unwrap();
    let e = TestHost::new("host-e", 606, NFS_NOLOCK);
    let store = e.open(dir.path());
    for _ in 0..4 {
        e.ticker.tick();
    }
    block(&rt, store.opened()).unwrap();
    assert_eq!(store.path(), dir.path().join("library.1.db"));
    assert_eq!(recorded(dir.path()), Some(1));
    assert!(copies(dir.path()).is_empty(), "{:?}", names_in(dir.path()));
    assert_eq!(count(&rt, &store), ROWS);
    block(&rt, store.close());
    dir.close().unwrap();
}

#[test]
fn a_clean_close_and_reopen_keeps_the_new_generation() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    seed(&rt, dir.path());
    stopped_owner(dir.path());
    let b = TestHost::new("host-b", 202, NFS_NOLOCK);
    let sb = b.open(dir.path());
    for _ in 0..4 {
        b.ticker.tick();
    }
    block(&rt, sb.opened()).unwrap();
    assert_eq!(sb.path(), dir.path().join("library.1.db"));
    insert(&rt, &sb, "from-b").unwrap();
    block(&rt, sb.close());
    assert!(!owner_path(dir.path()).exists());
    // The next server finds no owner file and no aside: it opens generation 1 as it is.
    let e = TestHost::new("host-e", 606, NFS_NOLOCK);
    let se = open_with_owner(&rt, &e, dir.path());
    assert_eq!(se.path(), dir.path().join("library.1.db"));
    assert_eq!(se.status().generation, 1);
    assert_eq!(recorded(dir.path()), Some(1));
    assert!(!dir.path().join("library.2.db").exists());
    assert!(copies(dir.path()).is_empty());
    assert_eq!(count(&rt, &se), ROWS + 1);
    block(&rt, se.close());
    dir.close().unwrap();
}

#[test]
fn a_server_with_real_locks_keeps_an_owner_file_that_a_nolock_server_sees() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    // A mounts the share with locks; its lock holds, and it keeps an owner file all the same.
    let a = TestHost::new("host-a", 101, NFS);
    let sa = open_with_owner(&rt, &a, dir.path());
    let status = sa.status();
    assert_eq!(status.fs_class, Some(FsClass::Shared));
    assert_eq!(status.lock, LockKind::OfdWithOwnerFile);
    assert!(status.owner_file);
    // B mounts the same share without locks, on another kernel: A's lock is no sign to it, A's owner file is.
    let b = TestHost::new("host-b", 202, NFS_NOLOCK);
    let sb = b.open(dir.path());
    for _ in 0..3 {
        // B read A's owner file once and watches it while A beats.
        b.ticker.wait_for_wait();
        a.ticker.tick();
        // B reads it again: the counter moved.
        b.ticker.tick();
        assert_eq!(held_by(&sb.status().state), Some("host-a (process 101)"));
        // B's pause ends and it reads the owner file again.
        b.ticker.tick();
    }
    assert!(!sb.status().state.is_usable());
    assert_eq!(owner_now_instance(dir.path()).as_deref(), Some(sa.instance()));
    assert_eq!(recorded(dir.path()), None);
    insert(&rt, &sa, "from-a").unwrap();
    block(&rt, sb.close());
    block(&rt, sa.close());
    dir.close().unwrap();
}

#[test]
fn an_owner_file_only_open_on_a_local_folder_makes_and_keeps_generations() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    seed(&rt, dir.path());
    stopped_owner(dir.path());
    let b = TestHost::new("host-b", 202, LOCAL);
    b.push_lock(LockStep::Unsupported("No locks available".to_string()));
    let sb = b.open(dir.path());
    for _ in 0..4 {
        b.ticker.tick();
    }
    block(&rt, sb.opened()).unwrap();
    let status = sb.status();
    assert_eq!(status.fs_class, Some(FsClass::Local));
    assert_eq!(status.lock, LockKind::OwnerFileOnly);
    assert_eq!(status.generation, 1);
    assert_eq!(sb.path(), dir.path().join("library.1.db"));
    assert_eq!(recorded(dir.path()), Some(1));
    insert(&rt, &sb, "from-b").unwrap();
    block(&rt, sb.close());
    // The next open, kept by its lock this time, follows the recorded generation.
    let e = TestHost::new("host-e", 606, LOCAL);
    let se = e.open(dir.path());
    block(&rt, se.opened()).unwrap();
    assert_eq!(se.status().lock, LockKind::Ofd);
    assert_eq!(se.path(), dir.path().join("library.1.db"));
    assert_eq!(se.status().generation, 1);
    assert!(!dir.path().join("library.2.db").exists());
    assert_eq!(count(&rt, &se), ROWS + 1);
    block(&rt, se.close());
    dir.close().unwrap();
}

#[test]
fn a_local_folder_with_working_locks_makes_neither_file() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    let a = TestHost::new("host-a", 101, LOCAL);
    let store = a.open(dir.path());
    block(&rt, store.opened()).unwrap();
    insert(&rt, &store, "one").unwrap();
    for _ in 0..5 {
        a.ticker.tick();
    }
    assert_eq!(store.status().lock, LockKind::Ofd);
    assert_eq!(store.status().generation, 0);
    assert_eq!(store.path(), dir.path().join("library.db"));
    block(&rt, store.close());
    assert!(!owner_path(dir.path()).exists());
    assert_eq!(recorded(dir.path()), None);
    assert!(
        names_in(dir.path())
            .iter()
            .all(|name| !name.starts_with("library.gen") && !name.contains(".copy.")),
        "{:?}",
        names_in(dir.path())
    );
    dir.close().unwrap();
}

fn owner_now_instance(dir: &Path) -> Option<String> {
    crate::test_host::owner_now(dir).map(|holder| holder.instance)
}
