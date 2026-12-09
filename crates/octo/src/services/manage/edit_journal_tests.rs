//! The edit journal over `edit_file` rows: armed items, durable writes, backups by item, the
//! batch hold, and the file journal for everything else.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use octo_store::Store;
use octo_store::rusqlite::params;

use super::edit_journal::{EDIT_KEY, EditJournal, key_of, pk_of};
use crate::services::gate::tag_journal::{FileTagJournal, Step, TagIntent, TagJournal, Tier};
use crate::services::own_library::schema;

struct Kit {
    _tmp: tempfile::TempDir,
    data: PathBuf,
    rt: tokio::runtime::Runtime,
    store: Store,
}

fn kit() -> Kit {
    let tmp = tempfile::tempdir().expect("tmp");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&data).expect("data");
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    let db = tmp.path().join("library.db");
    let store = rt.block_on(async move {
        let store = Store::open(db, schema::schema()).expect("the store starts");
        store.opened().await.expect("the store opens");
        store
    });
    Kit {
        _tmp: tmp,
        data,
        rt,
        store,
    }
}

fn journal(kit: &Kit) -> Arc<EditJournal> {
    let store = kit.store.clone();
    Arc::new(
        EditJournal::open(
            &kit.data,
            FileTagJournal::open(&kit.data).expect("file journal"),
            Arc::new(move || Some(store.clone())),
            kit.rt.handle().clone(),
        )
        .expect("journal"),
    )
}

fn add_item(kit: &Kit, run: &str, state: &str) -> i64 {
    let (run, state) = (run.to_string(), state.to_string());
    kit.rt
        .block_on(kit.store.write(move |ctx| {
            ctx.execute(
                "INSERT OR IGNORE INTO edit_run (run, kind, state, label, started_by, created_at)
                 VALUES (?1, 'edit', 'running', 'Edit', 'admin', 1)",
                params![run],
            )?;
            ctx.execute(
                "INSERT INTO edit_file (run, seq, role, sk, state) VALUES (?1, 1, 'song', 7, ?2)",
                params![run, state],
            )?;
            Ok(ctx.last_insert_rowid())
        }))
        .expect("item")
}

fn row(kit: &Kit, pk: i64) -> (String, Option<String>, Option<String>, Option<String>) {
    kit.rt
        .block_on(kit.store.read(move |conn| {
            conn.query_row(
                "SELECT state, tier, step, intent FROM edit_file WHERE pk = ?1",
                params![pk],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
        }))
        .expect("row")
}

fn intent(run: &str, path: &Path) -> TagIntent {
    TagIntent {
        tier: Tier::Region,
        run: run.to_string(),
        path: path.to_path_buf(),
        dev: 1,
        ino: 2,
        size: 300,
        temp: None,
        links: vec![PathBuf::from("/music/other/link.flac")],
        runs: vec![(0, 120)],
        step: Step::Begun,
        temp_dev: None,
        temp_ino: None,
    }
}

#[test]
fn an_armed_item_keeps_its_intent_in_its_row_and_its_backup_by_pk_across_a_restart() {
    let kit = kit();
    let pk = add_item(&kit, "w-run-1", "queued");
    let first = journal(&kit);
    let path = Path::new("/music/a.flac");
    let key = {
        let _armed = first.arm("w-run-1", pk, false);
        let key = first.begin(&intent("w-run-1", path)).expect("begin");
        first
            .write_backup(key, "region", &mut &b"old region bytes"[..])
            .expect("backup");
        first.step(key, Step::BackedUp).expect("step");
        key
    };
    assert_eq!(key & EDIT_KEY, EDIT_KEY);
    assert_eq!(pk_of(key), Some(pk));
    let (state, tier, step, open) = row(&kit, pk);
    assert_eq!(
        (state.as_str(), tier.as_deref(), step.as_deref()),
        ("intent", Some("region"), Some("backed_up"))
    );
    assert!(open.is_some(), "the record is open until done");
    let backup = kit
        .data
        .join("edit-runs")
        .join("w-run-1")
        .join(format!("{pk}.region"));
    assert_eq!(
        std::fs::read(&backup).expect("backup on disk"),
        b"old region bytes"
    );
    drop(first);

    // A new journal over the same store, as after a restart, finds the intent and its backup.
    let again = journal(&kit);
    let open = again.open_intents().expect("open intents");
    let found = open
        .iter()
        .find(|(found, _)| *found == key)
        .expect("the intent survives");
    assert_eq!(found.1.step, Step::BackedUp);
    assert_eq!(found.1.path, path);
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(
        &mut again.read_backup(key, "region").expect("backup opens"),
        &mut bytes,
    )
    .expect("read");
    assert_eq!(bytes, b"old region bytes");

    again.done(key).expect("done");
    let (state, _, _, open) = row(&kit, pk);
    assert_eq!(
        state, "intent",
        "the run, not the journal, moves the item to done"
    );
    assert!(open.is_none(), "the record is closed");
    assert!(!backup.exists(), "the backup is gone at done");
    assert!(
        !kit.data.join("edit-runs").join("w-run-1").exists(),
        "an empty run folder is removed"
    );
}

#[test]
fn every_journal_write_is_durable() {
    let kit = kit();
    let pk = add_item(&kit, "w-run-2", "queued");
    let journal = journal(&kit);
    let _armed = journal.arm("w-run-2", pk, false);
    let key = journal
        .begin(&intent("w-run-2", Path::new("/music/b.flac")))
        .expect("begin");
    journal.step(key, Step::BackedUp).expect("step");
    journal.done(key).expect("done");
    let writes = journal.durability();
    assert_eq!(writes.len(), 3, "begin, step and done each commit once");
    assert!(
        writes.iter().all(|durable| *durable),
        "every commit is synchronous = FULL"
    );
}

#[test]
fn a_rename_intent_records_the_staged_copys_new_dev_and_ino() {
    let kit = kit();
    let pk = add_item(&kit, "w-run-9", "queued");
    let journal = journal(&kit);
    let _armed = journal.arm("w-run-9", pk, false);
    let renamed = TagIntent {
        tier: Tier::Rename,
        temp_dev: Some(8),
        temp_ino: Some(9),
        ..intent("w-run-9", Path::new("/music/r.flac"))
    };
    journal.begin(&renamed).expect("begin");
    let ids: (Option<i64>, Option<i64>) = kit
        .rt
        .block_on(kit.store.read(move |conn| {
            conn.query_row(
                "SELECT new_dev, new_ino FROM edit_file WHERE pk = ?1",
                params![pk],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
        }))
        .expect("row");
    assert_eq!(ids, (Some(8), Some(9)));
}

#[test]
fn writes_of_unarmed_runs_go_to_the_file_journal() {
    let kit = kit();
    let journal = journal(&kit);
    let key = journal
        .begin(&intent("app-run", Path::new("/music/c.mp3")))
        .expect("begin");
    assert_eq!(key & EDIT_KEY, 0, "a file journal key");
    assert!(kit.data.join("tag-writes").join(format!("{key}.json")).exists());
    assert!(
        journal
            .open_intents()
            .expect("open")
            .iter()
            .any(|(found, _)| *found == key)
    );
    assert_eq!(
        journal.temp_name("app-run", 41, 7),
        ".octo-edit-app-run-41-7",
        "named by inode and sequence"
    );
    journal.done(key).expect("done");
    assert!(!kit.data.join("tag-writes").join(format!("{key}.json")).exists());
}

#[test]
fn temp_copies_of_armed_items_are_named_by_pk_and_never_collide() {
    let kit = kit();
    let pool = add_item(&kit, "w-run-3", "queued");
    let copy = add_item(&kit, "w-run-3", "queued");
    let journal = journal(&kit);
    let first = {
        let _armed = journal.arm("w-run-3", pool, false);
        journal.temp_name("w-run-3", 5, 0)
    };
    let second = {
        let _armed = journal.arm("w-run-3", copy, false);
        journal.temp_name("w-run-3", 5, 0)
    };
    assert_eq!(first, format!(".octo-edit-w-run-3-{pool}"));
    assert_eq!(second, format!(".octo-edit-w-run-3-{copy}"));
    assert_ne!(first, second, "two items on one inode get two names");
    assert_eq!(
        journal.temp_name("w-run-3", 5, 2),
        ".octo-edit-w-run-3-5-2",
        "disarmed: the file journal's name"
    );
}

#[test]
fn a_batched_item_stays_open_until_its_batch_commits() {
    let kit = kit();
    let pk = add_item(&kit, "w-run-4", "queued");
    let journal = journal(&kit);
    let key = {
        let _armed = journal.arm("w-run-4", pk, true);
        let key = journal
            .begin(&intent("w-run-4", Path::new("/music/d.flac")))
            .expect("begin");
        journal
            .write_backup(key, "region", &mut &b"bytes"[..])
            .expect("backup");
        journal.step(key, Step::BackedUp).expect("step");
        journal.done(key).expect("done is held");
        key
    };
    let backup = kit
        .data
        .join("edit-runs")
        .join("w-run-4")
        .join(format!("{pk}.region"));
    assert!(backup.exists(), "the backup stays until the batch commits");
    assert!(row(&kit, pk).3.is_some(), "the record stays open in the store");
    assert!(
        !journal
            .open_intents()
            .expect("open")
            .iter()
            .any(|(found, _)| *found == key),
        "a held item is not an intent to recover while this process runs"
    );
    assert!(
        self::journal(&kit)
            .open_intents()
            .expect("open")
            .iter()
            .any(|(found, _)| *found == key),
        "after a restart the held item is recovered"
    );
    let held = journal.take_held("w-run-4");
    assert_eq!(held, vec![pk]);
    kit.rt
        .block_on(kit.store.write(move |ctx| {
            for pk in &held {
                EditJournal::finish_in(ctx, *pk)?;
            }
            Ok(())
        }))
        .expect("batch commit");
    journal.drop_backups("w-run-4", &[pk]).expect("drop");
    assert!(row(&kit, pk).3.is_none());
    assert!(!backup.exists());
}

#[test]
fn a_batched_item_that_ends_outside_its_batch_lets_its_hold_and_backups_go() {
    let kit = kit();
    let finished = add_item(&kit, "w-run-6", "queued");
    let torn = add_item(&kit, "w-run-6", "queued");
    let journal = journal(&kit);
    for (pk, name) in [(finished, "/music/f.flac"), (torn, "/music/g.flac")] {
        let _armed = journal.arm("w-run-6", pk, true);
        let key = journal.begin(&intent("w-run-6", Path::new(name))).expect("begin");
        journal
            .write_backup(key, "region", &mut &b"bytes"[..])
            .expect("backup");
        if pk == finished {
            journal.done(key).expect("done is held");
        }
    }
    let backup = |pk: i64| {
        kit.data
            .join("edit-runs")
            .join("w-run-6")
            .join(format!("{pk}.region"))
    };
    // The worker closes the finished item's record outside a batch, then lets it go.
    kit.rt
        .block_on(kit.store.write(move |ctx| {
            EditJournal::finish_in(ctx, finished)?;
            Ok(())
        }))
        .expect("the item ends");
    journal.drop_held("w-run-6", finished).expect("let go");
    assert!(!backup(finished).exists(), "a finished write's backup goes");
    assert!(journal.take_held("w-run-6").is_empty(), "nothing is left held");
    journal.drop_held("w-run-6", torn).expect("nothing held");
    assert!(
        backup(torn).exists(),
        "a write that never finished keeps its backup for recovery"
    );
    assert!(row(&kit, torn).3.is_some(), "and its record");
}

#[test]
fn a_begin_for_an_item_that_is_not_waiting_is_refused() {
    let kit = kit();
    let pk = add_item(&kit, "w-run-5", "done");
    let journal = journal(&kit);
    let _armed = journal.arm("w-run-5", pk, false);
    assert!(
        journal
            .begin(&intent("w-run-5", Path::new("/music/e.flac")))
            .is_err()
    );
    assert_eq!(key_of(pk) & !EDIT_KEY, pk as u64);
}

#[test]
fn a_staged_copys_intent_never_removes_an_item_backup_of_the_same_number() {
    let kit = kit();
    let pk = add_item(&kit, "w-run-7", "queued");
    assert_eq!(
        pk, 1,
        "the first item, so its number meets the file journal's first key"
    );
    let journal = journal(&kit);
    let song = Path::new("/music/h.flac");
    let _armed = journal.arm("w-run-7", pk, true);
    // A batched item, written and held, keeps its backup until its batch commits.
    let item = journal
        .begin(&TagIntent {
            tier: Tier::Runs,
            ..intent("w-run-7", song)
        })
        .expect("begin");
    journal
        .write_backup(item, "region", &mut &b"item bytes"[..])
        .expect("backup");
    journal.step(item, Step::BackedUp).expect("step");
    journal.done(item).expect("done is held");
    // The next item's full copy: its own intent goes to the file journal and ends there.
    let copy = journal
        .begin_copy(&TagIntent {
            tier: Tier::Rename,
            temp: Some(PathBuf::from("/music/.octo-edit-w-run-7-2")),
            ..intent("w-run-7", song)
        })
        .expect("copy intent");
    assert_eq!(copy, 1, "the file journal's first key");
    journal.done(copy).expect("the copy intent ends");
    let backup = kit
        .data
        .join("edit-runs")
        .join("w-run-7")
        .join(format!("{pk}.region"));
    assert_eq!(
        std::fs::read(&backup).expect("the held item's backup is still there"),
        b"item bytes"
    );
}
