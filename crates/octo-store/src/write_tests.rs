//! Savepoints and a full disk, the close, migrations, snapshots, damage, durable writes, readers and FTS.

use std::sync::Arc;
use std::sync::mpsc;

use rusqlite::Connection;
use rusqlite::ffi::{self, ErrorCode};

use crate::conn::{Migration, Schema};
use crate::fts::{fts5_external, fts5_rebuild};
use crate::store::{Store, StoreError, StoreState, WriteOptions};
use crate::test_host::{
    ENDLESS, Gate, LIMIT, LOCAL, LockStep, NFS_NOLOCK, T_V1, TestHost, block, count, insert, lock_path,
    open_with_owner, owner_path, raw_count, rt, schema_v1, until, wait_state,
};
use crate::writer::RowError;

fn open_local(rt: &tokio::runtime::Runtime, dir: &std::path::Path) -> (Arc<TestHost>, Store) {
    let host = TestHost::new("host-a", 101, LOCAL);
    let store = host.open(dir);
    block(rt, store.opened()).unwrap();
    (host, store)
}

const T_V2: &[Migration] = &[
    T_V1[0],
    Migration {
        to_version: 2,
        sql: "ALTER TABLE t ADD COLUMN note TEXT;",
    },
];

const T_BROKEN: &[Migration] = &[
    T_V1[0],
    Migration {
        to_version: 2,
        sql: "CREATE TABLE u (id INTEGER PRIMARY KEY); SELECT missing_column FROM u;",
    },
];

fn meta(conn: &Connection, key: &str) -> String {
    conn.query_row("SELECT value FROM meta WHERE key = ?1", [key], |row| row.get(0))
        .unwrap()
}

#[test]
fn a_constraint_error_drops_only_its_row_and_the_rest_commits() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    let (_host, store) = open_local(&rt, dir.path());
    let outcome = block(
        &rt,
        store.write_rows(vec!["a", "b", "a", "c", "bad"], |sp, row| {
            if *row == "bad" {
                return Err(RowError::Own("bad row".to_string()));
            }
            sp.execute("INSERT INTO t (id) VALUES (?1)", [row])?;
            Ok(())
        }),
    )
    .unwrap();
    assert_eq!(outcome.committed, 3);
    let failed: Vec<usize> = outcome.failed.iter().map(|f| f.index).collect();
    assert_eq!(failed, vec![2, 4]);
    assert!(
        matches!(&outcome.failed[0].error, RowError::Sql(e) if e.sqlite_error_code() == Some(ErrorCode::ConstraintViolation))
    );
    assert!(matches!(&outcome.failed[1].error, RowError::Own(reason) if reason == "bad row"));
    assert_eq!(count(&rt, &store), 3);
    assert_eq!(store.status().state, StoreState::Open);
    block(&rt, store.close());
    dir.close().unwrap();
}

#[test]
fn a_quiet_heartbeat_folds_the_write_ahead_log_into_the_file() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    let (host, store) = open_local(&rt, dir.path());
    let rows: Vec<String> = (0..2000).map(|i| format!("row-{i}")).collect();
    block(
        &rt,
        store.write_rows(rows, |sp, row| {
            sp.execute("INSERT INTO t (id) VALUES (?1)", [row])?;
            Ok(())
        }),
    )
    .unwrap();
    let wal = dir.path().join("library.db-wal");
    let wal_bytes = || std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0);
    assert!(wal_bytes() > 0, "the writes went to the log first");
    host.ticker.tick();
    host.ticker.tick();
    until("the log is folded into the file", || wal_bytes() == 0);
    assert_eq!(count(&rt, &store), 2000);
    block(&rt, store.close());
    dir.close().unwrap();
}

#[test]
fn a_full_disk_commits_nothing_of_the_batch_and_the_next_write_clears_the_state() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    let (_host, store) = open_local(&rt, dir.path());
    block(
        &rt,
        store.write(|ctx| {
            let pages: i64 = ctx.query_row("PRAGMA page_count", [], |row| row.get(0))?;
            let _: i64 = ctx.query_row(&format!("PRAGMA max_page_count = {}", pages + 4), [], |row| {
                row.get(0)
            })?;
            Ok(())
        }),
    )
    .unwrap();
    let rows: Vec<String> = (0..50).map(|n| format!("row-{n}")).collect();
    let result = block(
        &rt,
        store.write_rows(rows, |sp, row| {
            sp.execute("INSERT INTO t (id, body) VALUES (?1, zeroblob(4096))", [row])?;
            Ok(())
        }),
    );
    assert!(
        matches!(&result, Err(StoreError::WriteFailed { code }) if code == "SQLITE_FULL"),
        "{result:?}"
    );
    assert_eq!(
        store.status().state,
        StoreState::WriteFailed {
            code: "SQLITE_FULL".to_string()
        }
    );
    assert_eq!(
        store.status().last_error.as_deref(),
        Some("library database write failed: SQLITE_FULL")
    );
    assert_eq!(count(&rt, &store), 0, "nothing of the batch committed");
    block(
        &rt,
        store.write(|ctx| {
            let _: i64 = ctx.query_row("PRAGMA max_page_count = 1073741823", [], |row| row.get(0))?;
            Ok(())
        }),
    )
    .unwrap();
    assert_eq!(store.status().state, StoreState::Open);
    insert(&rt, &store, "after").unwrap();
    assert_eq!(count(&rt, &store), 1);
    block(&rt, store.close());
    dir.close().unwrap();
}

#[test]
fn a_close_in_the_middle_of_a_batch_rolls_it_back_and_releases_everything() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    let host = TestHost::new("host-a", 101, NFS_NOLOCK);
    let store = open_with_owner(&rt, &host, dir.path());
    let (at_tx, at_rx) = mpsc::channel();
    let (go_tx, go_rx) = mpsc::channel::<()>();
    let batch = rt.spawn({
        let store = store.clone();
        async move {
            store
                .write_rows(vec!["a", "b", "c"], move |sp, row| {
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
    let closing = rt.spawn({
        let store = store.clone();
        async move { store.close().await }
    });
    until("the close begins", || store.cancel_token().is_cancelled());
    go_tx.send(()).unwrap();
    assert!(matches!(block(&rt, batch).unwrap(), Err(StoreError::Cancelled)));
    block(&rt, closing).unwrap();
    assert_eq!(store.status().state, StoreState::Closed);
    assert!(!host.locks().is_held(&lock_path(dir.path())));
    assert!(!owner_path(dir.path()).exists());
    let db = dir.path().join("library.db");
    assert_eq!(raw_count(&db), 0);
    for name in [
        "library.db",
        "library.db-wal",
        "library.db-shm",
        "library.db.lock",
    ] {
        let path = dir.path().join(name);
        if path.exists() {
            std::fs::remove_file(&path)
                .unwrap_or_else(|e| panic!("{name} stays locked after the close: {e}"));
        }
    }
    dir.close().unwrap();
}

#[test]
fn a_read_in_flight_during_the_close_succeeds() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    let (_host, store) = open_local(&rt, dir.path());
    insert(&rt, &store, "one").unwrap();
    let (at_tx, at_rx) = mpsc::channel();
    let (go_tx, go_rx) = mpsc::channel::<()>();
    let reading = rt.spawn({
        let store = store.clone();
        async move {
            store
                .read(move |conn| {
                    at_tx.send(()).unwrap();
                    go_rx.recv().unwrap();
                    conn.query_row("SELECT count(*) FROM t", [], |row| row.get::<_, i64>(0))
                })
                .await
        }
    });
    at_rx.recv_timeout(LIMIT).unwrap();
    let closing = rt.spawn({
        let store = store.clone();
        async move { store.close().await }
    });
    until("the close begins", || store.cancel_token().is_cancelled());
    go_tx.send(()).unwrap();
    assert_eq!(block(&rt, reading).unwrap().unwrap(), 1);
    block(&rt, closing).unwrap();
    assert_eq!(store.status().state, StoreState::Closed);
    dir.close().unwrap();
}

#[test]
fn stuck_work_is_interrupted_after_the_grace() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    let host = TestHost::new("host-a", 101, LOCAL);
    let mut options = host.options();
    options.times.close_grace_ms = 100;
    let store = Store::open_with(dir.path().join("library.db"), schema_v1(), options).unwrap();
    block(&rt, store.opened()).unwrap();
    let (read_tx, read_rx) = mpsc::channel();
    let (write_tx, write_rx) = mpsc::channel();
    let reading = rt.spawn({
        let store = store.clone();
        async move {
            store
                .read(move |conn| {
                    read_tx.send(()).unwrap();
                    conn.query_row(ENDLESS, [], |row| row.get::<_, i64>(0))
                })
                .await
        }
    });
    let writing = rt.spawn({
        let store = store.clone();
        async move {
            store
                .write(move |ctx| {
                    write_tx.send(()).unwrap();
                    let n: i64 = ctx.query_row(ENDLESS, [], |row| row.get(0))?;
                    Ok(n)
                })
                .await
        }
    });
    read_rx.recv_timeout(LIMIT).unwrap();
    write_rx.recv_timeout(LIMIT).unwrap();
    block(&rt, store.close());
    assert!(matches!(block(&rt, writing).unwrap(), Err(StoreError::Cancelled)));
    assert!(matches!(block(&rt, reading).unwrap(), Err(StoreError::Cancelled)));
    assert_eq!(store.status().state, StoreState::Closed);
    dir.close().unwrap();
}

#[test]
fn a_write_before_the_open_fails_at_once() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    let host = TestHost::new("host-a", 101, LOCAL);
    let gate = Gate::new();
    host.push_lock(LockStep::Block(Arc::clone(&gate)));
    let store = host.open(dir.path());
    gate.wait_blocked(1);
    assert!(matches!(
        insert(&rt, &store, "early"),
        Err(StoreError::NotOpen(line)) if line == "library database is opening"
    ));
    gate.open();
    block(&rt, store.opened()).unwrap();
    insert(&rt, &store, "now").unwrap();
    block(&rt, store.close());
    assert!(matches!(insert(&rt, &store, "late"), Err(StoreError::Closed)));
    dir.close().unwrap();
}

#[test]
fn a_fresh_file_gets_every_migration_and_both_versions() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    let host = TestHost::new("host-a", 101, LOCAL);
    let schema = Schema {
        version: 2,
        min_reader_version: 1,
        migrations: T_V2,
    };
    let store = Store::open_with(dir.path().join("library.db"), schema, host.options()).unwrap();
    block(&rt, store.opened()).unwrap();
    assert_eq!(store.status().schema_version, 2);
    block(&rt, store.close());
    let conn = Connection::open(dir.path().join("library.db")).unwrap();
    assert_eq!(meta(&conn, "schema_version"), "2");
    assert_eq!(meta(&conn, "min_reader_version"), "1");
    conn.execute("INSERT INTO t (id, note) VALUES ('x', 'y')", [])
        .unwrap();
    drop(conn);
    assert!(
        !dir.path().join("library.db.before-migration").exists(),
        "a fresh file needs no copy"
    );
    dir.close().unwrap();
}

#[test]
fn an_upgrade_keeps_a_copy_from_before_it() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    let host = TestHost::new("host-a", 101, LOCAL);
    let first = host.open(dir.path());
    block(&rt, first.opened()).unwrap();
    insert(&rt, &first, "kept").unwrap();
    block(&rt, first.close());
    let schema = Schema {
        version: 2,
        min_reader_version: 1,
        migrations: T_V2,
    };
    let second = Store::open_with(dir.path().join("library.db"), schema, host.options()).unwrap();
    block(&rt, second.opened()).unwrap();
    assert_eq!(second.status().schema_version, 2);
    assert_eq!(count(&rt, &second), 1);
    block(&rt, second.close());
    let copy = Connection::open(dir.path().join("library.db.before-migration")).unwrap();
    assert_eq!(meta(&copy, "schema_version"), "1");
    assert_eq!(
        copy.query_row("SELECT count(*) FROM t", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert!(
        copy.prepare("SELECT note FROM t").is_err(),
        "the copy is from before the upgrade"
    );
    drop(copy);
    dir.close().unwrap();
}

#[test]
fn a_failed_migration_changes_nothing() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    let host = TestHost::new("host-a", 101, LOCAL);
    let first = host.open(dir.path());
    block(&rt, first.opened()).unwrap();
    block(&rt, first.close());
    let schema = Schema {
        version: 2,
        min_reader_version: 1,
        migrations: T_BROKEN,
    };
    let second = Store::open_with(dir.path().join("library.db"), schema, host.options()).unwrap();
    let state = wait_state(&rt, &second, |s| matches!(s, StoreState::Failed { .. }));
    assert!(
        state.describe().contains("schema upgrade to version 2 failed"),
        "{state:?}"
    );
    block(&rt, second.close());
    let conn = Connection::open(dir.path().join("library.db")).unwrap();
    assert_eq!(meta(&conn, "schema_version"), "1");
    assert!(
        conn.prepare("SELECT id FROM u").is_err(),
        "the half-done upgrade rolled back"
    );
    drop(conn);
    dir.close().unwrap();
}

fn file_with_versions(dir: &std::path::Path, version: &str, min_reader: &str) {
    let conn = Connection::open(dir.join("library.db")).unwrap();
    conn.execute_batch(&format!(
        "CREATE TABLE meta (key TEXT PRIMARY KEY NOT NULL, value TEXT NOT NULL) STRICT;
         INSERT INTO meta VALUES ('schema_version', '{version}'), ('min_reader_version', '{min_reader}');"
    ))
    .unwrap();
}

#[test]
fn a_newer_file_this_octo_can_read_opens() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    file_with_versions(dir.path(), "5", "1");
    let (_host, store) = open_local(&rt, dir.path());
    assert_eq!(store.status().schema_version, 5);
    block(&rt, store.close());
    dir.close().unwrap();
}

#[test]
fn a_newer_file_this_octo_cannot_read_stays_closed() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    file_with_versions(dir.path(), "5", "3");
    let host = TestHost::new("host-a", 101, LOCAL);
    let store = host.open(dir.path());
    assert!(matches!(block(&rt, store.opened()), Err(StoreError::NotOpen(_))));
    assert_eq!(
        store.status().state,
        StoreState::TooNew {
            file_version: 5,
            min_reader_version: 3
        }
    );
    assert!(matches!(insert(&rt, &store, "x"), Err(StoreError::NotOpen(_))));
    block(&rt, store.close());
    dir.close().unwrap();
}

#[test]
fn a_malformed_schema_is_refused_at_open() {
    let gapped: &'static [Migration] = &[Migration {
        to_version: 2,
        sql: "SELECT 1;",
    }];
    let schema = Schema {
        version: 1,
        min_reader_version: 1,
        migrations: gapped,
    };
    let dir = tempfile::tempdir().unwrap();
    assert!(matches!(
        Store::open(dir.path().join("library.db"), schema),
        Err(StoreError::Schema(_))
    ));
    let too_high = Schema {
        version: 1,
        min_reader_version: 2,
        migrations: T_V1,
    };
    assert!(matches!(
        Store::open(dir.path().join("library.db"), too_high),
        Err(StoreError::Schema(_))
    ));
    assert!(matches!(Store::open("", schema_v1()), Err(StoreError::Path(_))));
    dir.close().unwrap();
}

#[test]
fn a_snapshot_is_a_consistent_copy_and_replaces_an_older_one() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    let (_host, store) = open_local(&rt, dir.path());
    insert(&rt, &store, "a").unwrap();
    let dest = dir.path().join("backup.db");
    let bytes = block(&rt, store.snapshot(&dest)).unwrap();
    assert!(bytes > 0);
    insert(&rt, &store, "b").unwrap();
    block(&rt, store.snapshot(&dest)).unwrap();
    assert_eq!(raw_count(&dest), 2);
    assert!(!dir.path().join("backup.db.tmp").exists());
    block(&rt, store.close());
    dir.close().unwrap();
}

#[test]
fn a_damaged_file_stays_closed_until_rebuilt() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("library.db"),
        "this is not a database ".repeat(200),
    )
    .unwrap();
    let host = TestHost::new("host-a", 101, LOCAL);
    let store = host.open(dir.path());
    let state = wait_state(&rt, &store, |s| matches!(s, StoreState::Corrupt { .. }));
    assert!(state.describe().starts_with("library database is damaged: "));
    assert!(matches!(insert(&rt, &store, "x"), Err(StoreError::NotOpen(_))));
    block(&rt, store.rebuild()).unwrap();
    block(&rt, store.opened()).unwrap();
    insert(&rt, &store, "fresh").unwrap();
    let aside = std::fs::read_to_string(dir.path().join("library.db.damaged-1")).unwrap();
    assert!(aside.starts_with("this is not a database"));
    assert!(
        store
            .status()
            .note
            .unwrap_or_default()
            .contains("library.db.damaged-1")
    );
    assert!(matches!(block(&rt, store.rebuild()), Err(StoreError::Refused(_))));
    block(&rt, store.close());
    dir.close().unwrap();
}

#[test]
fn a_corrupt_answer_in_a_session_ends_it_damaged() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    let (_host, store) = open_local(&rt, dir.path());
    let result = block(
        &rt,
        store.write(|_ctx| -> Result<(), StoreError> {
            Err(StoreError::Sql(rusqlite::Error::SqliteFailure(
                ffi::Error::new(ffi::SQLITE_CORRUPT),
                Some("injected".to_string()),
            )))
        }),
    );
    assert!(matches!(&result, Err(StoreError::WriteFailed { code }) if code == "SQLITE_CORRUPT"));
    wait_state(&rt, &store, |s| matches!(s, StoreState::Corrupt { .. }));
    block(&rt, store.close());
    dir.close().unwrap();
}

#[test]
fn a_durable_write_commits_with_full_sync_and_the_next_goes_back_to_normal() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    let (_host, store) = open_local(&rt, dir.path());
    let during: i64 = block(
        &rt,
        store.write_with(WriteOptions { durable: true }, |ctx| {
            ctx.execute("INSERT INTO t (id) VALUES ('kept')", [])?;
            Ok(ctx.query_row("PRAGMA synchronous", [], |row| row.get(0))?)
        }),
    )
    .unwrap();
    let after: i64 = block(
        &rt,
        store.write(|ctx| Ok(ctx.query_row("PRAGMA synchronous", [], |row| row.get(0))?)),
    )
    .unwrap();
    assert_eq!((during, after), (2, 1));
    block(&rt, store.close());
    dir.close().unwrap();
}

#[test]
fn reads_run_on_the_readers_and_never_write() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    let (_host, store) = open_local(&rt, dir.path());
    let (at_tx, at_rx) = mpsc::channel();
    let (go_tx, go_rx) = mpsc::channel::<()>();
    let reading = rt.spawn({
        let store = store.clone();
        async move {
            store
                .read(move |conn| {
                    at_tx.send(()).unwrap();
                    go_rx.recv().unwrap();
                    conn.query_row("SELECT count(*) FROM t", [], |row| row.get::<_, i64>(0))
                })
                .await
        }
    });
    at_rx.recv_timeout(LIMIT).unwrap();
    // The write commits while the read holds its connection.
    insert(&rt, &store, "during").unwrap();
    go_tx.send(()).unwrap();
    assert_eq!(block(&rt, reading).unwrap().unwrap(), 1);
    let refused = block(
        &rt,
        store.read(|conn| conn.execute("INSERT INTO t (id) VALUES ('no')", [])),
    );
    assert!(
        matches!(&refused, Err(StoreError::Sql(e)) if e.sqlite_error_code() == Some(ErrorCode::ReadOnly)),
        "{refused:?}"
    );
    assert_eq!(store.status().state, StoreState::Open);
    block(&rt, store.close());
    dir.close().unwrap();
}

#[test]
fn a_panic_in_a_write_rolls_back_and_the_writer_goes_on() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    let (_host, store) = open_local(&rt, dir.path());
    let panicked = rt.block_on(rt.spawn({
        let store = store.clone();
        async move {
            store
                .write(|ctx| -> Result<(), StoreError> {
                    ctx.execute("INSERT INTO t (id) VALUES ('lost')", [])?;
                    panic!("a broken closure");
                })
                .await
        }
    }));
    assert!(panicked.is_err_and(|e| e.is_panic()));
    insert(&rt, &store, "after").unwrap();
    assert_eq!(count(&rt, &store), 1);
    block(&rt, store.close());
    dir.close().unwrap();
}

fn songs_schema() -> Schema {
    let fts = fts5_external(
        "songs",
        "id",
        "songs_fts",
        &["title", "artist"],
        "unicode61 remove_diacritics 2",
    )
    .expect("plain names");
    let sql: &'static str = Box::leak(
        format!(
            "CREATE TABLE songs (id INTEGER PRIMARY KEY, title TEXT NOT NULL, artist TEXT NOT NULL);\n{fts}"
        )
        .into_boxed_str(),
    );
    let migrations: &'static [Migration] =
        Box::leak(vec![Migration { to_version: 1, sql }].into_boxed_slice());
    Schema {
        version: 1,
        min_reader_version: 1,
        migrations,
    }
}

fn hits(rt: &tokio::runtime::Runtime, store: &Store, query: &str) -> Vec<i64> {
    let query = query.to_string();
    block(
        rt,
        store.read(move |conn| {
            let mut statement =
                conn.prepare("SELECT rowid FROM songs_fts WHERE songs_fts MATCH ?1 ORDER BY rowid")?;
            let rows = statement.query_map([query], |row| row.get(0))?;
            rows.collect()
        }),
    )
    .unwrap()
}

#[test]
fn the_fts_index_follows_inserts_updates_and_deletes() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    let host = TestHost::new("host-a", 101, LOCAL);
    let store = Store::open_with(dir.path().join("library.db"), songs_schema(), host.options()).unwrap();
    block(&rt, store.opened()).unwrap();
    block(
        &rt,
        store.write(|ctx| {
            ctx.execute_batch(
                "INSERT INTO songs (id, title, artist) VALUES (1, 'Déjà Vu', 'Beyoncé');
                 INSERT INTO songs (id, title, artist) VALUES (2, 'Halo', 'Beyoncé');",
            )?;
            Ok(())
        }),
    )
    .unwrap();
    assert_eq!(hits(&rt, &store, "beyonce"), vec![1, 2]);
    assert_eq!(hits(&rt, &store, "deja"), vec![1]);
    block(
        &rt,
        store.write(|ctx| {
            ctx.execute("UPDATE songs SET artist = 'Solange' WHERE id = 2", [])?;
            ctx.execute("DELETE FROM songs WHERE id = 1", [])?;
            let rebuild = fts5_rebuild("songs_fts")?;
            ctx.execute_batch(&rebuild)?;
            Ok(())
        }),
    )
    .unwrap();
    assert_eq!(hits(&rt, &store, "beyonce"), Vec::<i64>::new());
    assert_eq!(hits(&rt, &store, "solange"), vec![2]);
    assert!(matches!(
        fts5_external("songs; DROP TABLE t", "id", "f", &["a"], "unicode61"),
        Err(StoreError::Schema(_))
    ));
    assert!(matches!(
        fts5_external("songs", "id", "f", &[], "unicode61"),
        Err(StoreError::Schema(_))
    ));
    block(&rt, store.close());
    dir.close().unwrap();
}

#[test]
fn write_failed_marks_state_and_clears_on_next_write() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    let host = TestHost::new("host-a", 101, LOCAL);
    let store = Store::open_with(dir.path().join("library.db"), schema_v1(), host.options()).unwrap();
    block(&rt, store.opened()).unwrap();
    block(
        &rt,
        store.write(|ctx| {
            ctx.execute("INSERT INTO t(id) VALUES ('7')", [])?;
            Ok(())
        }),
    )
    .unwrap();
    let err = store.write_failed("WITNESS_COPY_ENOSPC", "no space left on device");
    assert!(matches!(
        err,
        StoreError::WriteFailed { ref code } if code == "WITNESS_COPY_ENOSPC"
    ));
    let status = store.status();
    assert_eq!(
        status.state,
        StoreState::WriteFailed {
            code: "WITNESS_COPY_ENOSPC".to_string()
        }
    );
    assert_eq!(status.last_error.as_deref(), Some("no space left on device"));
    let count: i64 = block(
        &rt,
        store.read(|conn| conn.query_row("SELECT count(*) FROM t", [], |row| row.get(0))),
    )
    .unwrap();
    assert_eq!(count, 1);
    block(
        &rt,
        store.write(|ctx| {
            ctx.execute("INSERT INTO t(id) VALUES ('8')", [])?;
            Ok(())
        }),
    )
    .unwrap();
    assert_eq!(store.status().state, StoreState::Open);
    block(&rt, store.close());
    dir.close().unwrap();
}

static READER_INITS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static WRITER_INITS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn count_reader_init(conn: &Connection) -> rusqlite::Result<()> {
    READER_INITS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    add_probe(conn)
}

fn count_writer_init(conn: &Connection) -> rusqlite::Result<()> {
    WRITER_INITS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    add_probe(conn)
}

fn add_probe(conn: &Connection) -> rusqlite::Result<()> {
    conn.create_scalar_function(
        "probe_init",
        0,
        rusqlite::functions::FunctionFlags::SQLITE_UTF8
            | rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC,
        |_| Ok(7i64),
    )
}

fn open_with_init(
    rt: &tokio::runtime::Runtime,
    lock: Option<LockStep>,
    dir: &std::path::Path,
    init: fn(&Connection) -> rusqlite::Result<()>,
) -> (Arc<TestHost>, Store) {
    let host = TestHost::new("host-a", 101, LOCAL);
    if let Some(step) = lock {
        host.push_lock(step);
    }
    let mut options = host.options();
    options.reader_init = Some(init);
    let store = Store::open_with(dir.join("library.db"), schema_v1(), options).expect("the store starts");
    for _ in 0..3 {
        host.ticker.tick();
    }
    block(rt, store.opened()).expect("the store opens");
    (host, store)
}

fn probe(rt: &tokio::runtime::Runtime, store: &Store) -> Result<i64, StoreError> {
    block(
        rt,
        store.read(|conn| conn.query_row("SELECT probe_init()", [], |row| row.get::<_, i64>(0))),
    )
}

#[test]
fn reader_init_runs_once_on_every_reader_and_on_the_writer() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    let (_host, store) = open_with_init(&rt, None, dir.path(), count_reader_init);
    assert!(!store.status().single_connection);
    assert_eq!(READER_INITS.load(std::sync::atomic::Ordering::SeqCst), 3);
    for _ in 0..4 {
        assert_eq!(probe(&rt, &store).unwrap(), 7);
    }
    let written = block(
        &rt,
        store.write(|ctx| Ok(ctx.query_row("SELECT probe_init()", [], |row| row.get::<_, i64>(0))?)),
    );
    assert_eq!(written.expect("a write knows the reader functions"), 7);
    assert_eq!(READER_INITS.load(std::sync::atomic::Ordering::SeqCst), 3);
}

#[test]
fn reader_init_runs_on_the_writer_when_reads_run_there() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    let (_host, store) = open_with_init(
        &rt,
        Some(LockStep::Unsupported("No locks available".to_string())),
        dir.path(),
        count_writer_init,
    );
    assert!(store.status().single_connection);
    assert_eq!(WRITER_INITS.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(probe(&rt, &store).unwrap(), 7);
}

#[test]
fn without_reader_init_no_function_is_added() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    let (_host, store) = open_local(&rt, dir.path());
    assert!(probe(&rt, &store).is_err());
}
