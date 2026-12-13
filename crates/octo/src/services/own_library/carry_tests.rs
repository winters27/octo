use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use octo_library::LibPath;
use octo_store::{Store, StoreError};
use rusqlite::{Connection, params, params_from_iter};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::services::own_library::clock::ManualClock;
use crate::services::own_library::{meta, schema};
use crate::services::user_data::UserDataService;

struct Kit {
    _dir: tempfile::TempDir,
    library: Store,
    userdata: Store,
    worker: Arc<CarryWorker>,
    wake: Arc<CarryWake>,
}

async fn kit() -> Kit {
    let dir = tempfile::tempdir().expect("tempdir");
    let library =
        Store::open(dir.path().join("library.db"), schema::schema()).expect("the library store starts");
    library.opened().await.expect("the library store is ready");
    let user_data = UserDataService::new(dir.path(), octo_core::common::Clock::system());
    user_data.open_store().await.expect("userdata opens");
    let userdata = user_data.live_store().expect("userdata is open");
    let wake = CarryWake::new();
    let worker = CarryWorker::new(
        library.clone(),
        user_data,
        Arc::clone(&wake),
        ManualClock::new(5_000),
    );
    Kit {
        _dir: dir,
        library,
        userdata,
        worker,
        wake,
    }
}

async fn within<F: Future>(work: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(10), work)
        .await
        .expect("the worker answered in time")
}

fn row(starred: bool, rating: i32, plays: i64) -> AnnRow {
    AnnRow {
        starred,
        starred_utc: starred.then(|| "2026-01-01T00:00:00Z".to_owned()),
        rating,
        play_count: plays,
        last_played_utc: (plays > 0).then(|| "2026-01-02T00:00:00Z".to_owned()),
        rated_utc: (rating > 0).then(|| format!("2026-02-0{rating}T00:00:00.000Z")),
    }
}

async fn add_merge(
    kit: &Kit,
    kind: &str,
    old: &str,
    new: &str,
    origin: &str,
    target_seq: Option<i64>,
) -> i64 {
    let (kind, old, new, origin) = (kind.to_owned(), old.to_owned(), new.to_owned(), origin.to_owned());
    kit.library
        .write(move |tx| {
            tx.execute(
                "INSERT INTO id_merge (kind, old_id, new_id, origin, at, carried, target_seq)
                 VALUES (?1, ?2, ?3, ?4, 1000, 0, ?5)",
                params![kind, old, new, origin, target_seq],
            )?;
            Ok(tx.last_insert_rowid())
        })
        .await
        .expect("the merge row")
}

async fn carried(kit: &Kit, seq: i64) -> bool {
    kit.library
        .read(move |conn| {
            conn.query_row(
                "SELECT carried = 1 FROM id_merge WHERE seq = ?1",
                [seq],
                |found| found.get(0),
            )
        })
        .await
        .expect("reads")
}

async fn set_ann(kit: &Kit, user: &str, item_type: &str, id: &str, value: AnnRow) {
    let (user, item_type, id) = (user.to_owned(), item_type.to_owned(), id.to_owned());
    kit.userdata
        .write(move |tx| {
            let conn: &Connection = tx;
            write_annotation(conn, &user, &item_type, &id, &value)?;
            Ok(())
        })
        .await
        .expect("the annotation");
}

async fn ann(kit: &Kit, user: &str, item_type: &str, id: &str) -> Option<AnnRow> {
    let (user, item_type, id) = (user.to_owned(), item_type.to_owned(), id.to_owned());
    kit.userdata
        .read(move |conn| annotation_of(conn, &user, &item_type, &id))
        .await
        .expect("reads")
}

async fn plays(kit: &Kit, user: &str, item_type: &str, id: &str) -> i64 {
    ann(kit, user, item_type, id)
        .await
        .map_or(0, |found| found.play_count)
}

async fn add_plays(kit: &Kit, user: &str, item_type: &str, id: &str, more: i64) {
    let mut now = ann(kit, user, item_type, id).await.unwrap_or_default();
    now.play_count += more;
    now.last_played_utc = Some("2026-03-01T00:00:00Z".to_owned());
    set_ann(kit, user, item_type, id, now).await;
}

async fn user_count(kit: &Kit, sql: &'static str) -> i64 {
    kit.userdata
        .read(move |conn| conn.query_row(sql, [], |found| found.get(0)))
        .await
        .expect("counts")
}

fn plan_details(conn: &Connection, sql: &str) -> rusqlite::Result<Vec<String>> {
    let mut statement = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
    // The plan does not depend on the values, so every parameter is bound as NULL.
    let unbound = vec![rusqlite::types::Null; statement.parameter_count()];
    statement
        .query_map(params_from_iter(unbound), |found| found.get::<_, String>(3))?
        .collect()
}

#[tokio::test]
async fn a_restore_replayed_after_a_crash_moves_nothing_twice() {
    let kit = kit().await;
    set_ann(&kit, "alice", "album", "al-a", row(true, 4, 3)).await;
    let merge = add_merge(&kit, "album", "al-a", "al-b", "run-1", None).await;
    kit.worker.drain().await.expect("the merge carries");
    assert_eq!(plays(&kit, "alice", "album", "al-b").await, 3);
    add_plays(&kit, "alice", "album", "al-b", 6).await;

    let undo = add_merge(&kit, "undo_carry", "al-a", "al-b", "undo-1", Some(merge)).await;
    kit.worker.fail_after_userdata.store(true, Ordering::SeqCst);
    assert!(
        kit.worker.drain().await.is_err(),
        "the drain stops after the user data commit"
    );
    assert!(!carried(&kit, undo).await);

    kit.worker.fail_after_userdata.store(false, Ordering::SeqCst);
    let out = kit.worker.drain().await.expect("the replay drains");
    assert_eq!(out.merges, 1);
    assert!(carried(&kit, undo).await);
    assert_eq!(
        plays(&kit, "alice", "album", "al-a").await,
        3,
        "the snapshot comes back once"
    );
    assert_eq!(
        plays(&kit, "alice", "album", "al-b").await,
        6,
        "the carried plays come off once"
    );
}

#[tokio::test]
async fn ten_thousand_song_merges_carry_in_chunks_over_indexes() {
    let kit = kit().await;
    kit.userdata
        .write(|tx| {
            tx.execute(
                "INSERT INTO playlist (id, owner, name, created_utc, updated_utc)
                 VALUES ('pl', 'alice', 'Big', 't', 't')",
                [],
            )?;
            {
                let mut scrobble = tx.prepare(
                    "INSERT INTO scrobble_history (username, song_id, played_utc)
                     VALUES ('alice', ?1, '2026-01-01T00:00:00Z')",
                )?;
                for n in 0..200_000 {
                    scrobble.execute([format!("old-{}", n % 10_000)])?;
                }
                let mut track = tx.prepare(
                    "INSERT INTO playlist_track (playlist_id, position, song_id, added_utc)
                     VALUES ('pl', ?1, ?2, 't')",
                )?;
                for n in 0..50_000i64 {
                    track.execute(params![n, format!("old-{}", n % 10_000)])?;
                }
            }
            Ok(())
        })
        .await
        .expect("the user data");
    kit.library
        .write(|tx| {
            let mut merge = tx.prepare(
                "INSERT INTO id_merge (kind, old_id, new_id, origin, at, carried)
                 VALUES ('song', ?1, ?2, 'scan', 1000, 0)",
            )?;
            for n in 0..10_000 {
                merge.execute(params![format!("old-{n}"), format!("new-{n}")])?;
            }
            Ok(())
        })
        .await
        .expect("the merge rows");

    let started = Instant::now();
    let out = kit.worker.drain().await.expect("drains");
    let took = started.elapsed();
    assert_eq!(out.merges, 10_000);
    assert_eq!(out.userdata_commits, 20, "chunks of 500 rows");
    assert!(
        took < Duration::from_secs(60),
        "carried in seconds, took {took:?}"
    );
    assert_eq!(
        user_count(
            &kit,
            "SELECT COUNT(*) FROM scrobble_history WHERE song_id LIKE 'old-%'"
        )
        .await,
        0
    );
    assert_eq!(
        user_count(
            &kit,
            "SELECT COUNT(*) FROM scrobble_history WHERE song_id LIKE 'new-%'"
        )
        .await,
        200_000
    );
    assert_eq!(
        user_count(
            &kit,
            "SELECT COUNT(*) FROM playlist_track WHERE song_id LIKE 'new-%'"
        )
        .await,
        50_000
    );

    let plans = kit
        .userdata
        .read(|conn| {
            let mut all = Vec::new();
            for sql in [
                REKEY_SCROBBLES,
                REKEY_PLAYLIST,
                REKEY_BOUND,
                ANNOTATIONS_OF,
                BOOKMARKS_OF,
            ] {
                all.push((sql, plan_details(conn, sql)?));
            }
            Ok(all)
        })
        .await
        .expect("plans");
    for (sql, details) in plans {
        assert!(
            details.iter().any(|detail| detail.starts_with("SEARCH")),
            "{sql} uses an index: {details:?}"
        );
        assert!(
            !details.iter().any(|detail| detail.starts_with("SCAN")),
            "{sql} scans: {details:?}"
        );
    }
}

#[tokio::test]
async fn bookmarks_on_both_ids_keep_the_newer_and_queues_follow() {
    let kit = kit().await;
    kit.userdata
        .write(|tx| {
            tx.execute_batch(
                "INSERT INTO bookmark (username, song_id, position_ms, comment, created_utc, updated_utc)
                 VALUES ('alice', 'old', 111, 'old one', 't', '2026-02-01T00:00:00Z'),
                        ('alice', 'new', 222, 'new one', 't', '2026-01-01T00:00:00Z'),
                        ('bob', 'old', 333, '', 't', '2026-01-01T00:00:00Z');
                 INSERT INTO play_queue (username, current_id, current_index, position_ms, changed_by,
                     changed_utc, song_ids_json)
                 VALUES ('alice', 'old', 1, 0, '', 't', '[\"x\",\"old\",\"y\"]');",
            )?;
            Ok(())
        })
        .await
        .expect("the user data");
    let seq = add_merge(&kit, "song", "old", "new", "scan", None).await;

    kit.worker.drain().await.expect("no constraint error");
    assert!(carried(&kit, seq).await);
    let alice: (i64, String) = kit
        .userdata
        .read(|conn| {
            conn.query_row(
                "SELECT position_ms, comment FROM bookmark WHERE username = 'alice' AND song_id = 'new'",
                [],
                |found| Ok((found.get(0)?, found.get(1)?)),
            )
        })
        .await
        .expect("alice keeps one bookmark");
    assert_eq!(alice, (111, "old one".to_owned()), "the newer bookmark stays");
    assert_eq!(
        user_count(&kit, "SELECT COUNT(*) FROM bookmark WHERE username = 'alice'").await,
        1
    );
    assert_eq!(
        user_count(
            &kit,
            "SELECT COUNT(*) FROM bookmark WHERE username = 'bob' AND song_id = 'new'"
        )
        .await,
        1
    );
    assert_eq!(
        user_count(
            &kit,
            "SELECT COUNT(*) FROM carry_log WHERE item_type = 'bookmark'"
        )
        .await,
        1,
        "the dropped bookmark is logged"
    );
    let queue: (Option<String>, String) = kit
        .userdata
        .read(|conn| {
            conn.query_row(
                "SELECT current_id, song_ids_json FROM play_queue WHERE username = 'alice'",
                [],
                |found| Ok((found.get(0)?, found.get(1)?)),
            )
        })
        .await
        .expect("the queue");
    assert_eq!(queue.0.as_deref(), Some("new"));
    assert_eq!(id_list(&queue.1), vec!["x", "new", "y"]);
}

#[tokio::test]
async fn an_undo_whose_reverse_merge_carried_everything_is_only_marked() {
    let kit = kit().await;
    set_ann(&kit, "alice", "artist", "ar-drake", row(true, 4, 10)).await;
    let rename = add_merge(&kit, "artist", "ar-drake", "ar-future", "run-1", None).await;
    kit.worker.drain().await.expect("the rename carries");
    add_plays(&kit, "alice", "artist", "ar-future", 5).await;

    let reverse = add_merge(&kit, "artist", "ar-future", "ar-drake", "undo-1", None).await;
    let undo = add_merge(
        &kit,
        "undo_carry",
        "ar-drake",
        "ar-future",
        "undo-1",
        Some(rename),
    )
    .await;
    kit.worker.drain().await.expect("the undo carries");

    assert!(carried(&kit, reverse).await);
    assert!(carried(&kit, undo).await);
    let drake = ann(&kit, "alice", "artist", "ar-drake")
        .await
        .expect("Drake has the rows back");
    assert_eq!(drake.play_count, 15, "the snapshot plus the 5 plays since");
    assert!(drake.starred);
    assert_eq!(drake.rating, 4);
    assert!(ann(&kit, "alice", "artist", "ar-future").await.is_none());
    let undo_log = kit
        .userdata
        .read(move |conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM carry_log WHERE seq = ?1 AND item_type != 'done'",
                [undo],
                |found| found.get::<_, i64>(0),
            )
        })
        .await
        .expect("counts");
    assert_eq!(undo_log, 0, "the restore changed nothing");
}

#[tokio::test]
async fn an_undo_without_a_reverse_merge_restores_and_keeps_interim_plays() {
    let kit = kit().await;
    set_ann(&kit, "alice", "artist", "ar-drake", row(true, 4, 10)).await;
    set_ann(&kit, "alice", "artist", "ar-future", row(false, 2, 7)).await;
    let rename = add_merge(&kit, "artist", "ar-drake", "ar-future", "run-1", None).await;
    kit.worker.drain().await.expect("the rename carries");
    let future = ann(&kit, "alice", "artist", "ar-future").await.expect("merged");
    assert_eq!((future.play_count, future.rating, future.starred), (17, 4, true));
    add_plays(&kit, "alice", "artist", "ar-future", 5).await;

    let undo = add_merge(
        &kit,
        "undo_carry",
        "ar-drake",
        "ar-future",
        "undo-1",
        Some(rename),
    )
    .await;
    kit.worker.drain().await.expect("the undo carries");

    assert!(carried(&kit, undo).await);
    let drake = ann(&kit, "alice", "artist", "ar-drake")
        .await
        .expect("Drake's snapshot");
    assert_eq!(drake, row(true, 4, 10), "Drake gains none of Future's own");
    let future = ann(&kit, "alice", "artist", "ar-future")
        .await
        .expect("Future keeps its own");
    assert_eq!(future.play_count, 12, "its own 7 and the 5 since");
    assert_eq!(future.rating, 2);
    assert!(!future.starred);
}

#[tokio::test]
async fn an_undo_before_the_carry_runs_after_the_merge() {
    let kit = kit().await;
    set_ann(&kit, "alice", "album", "al-a", row(true, 5, 4)).await;
    set_ann(&kit, "alice", "album", "al-b", row(false, 1, 2)).await;
    let merge = add_merge(&kit, "album", "al-a", "al-b", "run-1", None).await;
    let undo = add_merge(&kit, "undo_carry", "al-a", "al-b", "undo-1", Some(merge)).await;

    let out = kit.worker.drain().await.expect("drains both");
    assert_eq!(out.merges, 2);
    assert!(carried(&kit, merge).await && carried(&kit, undo).await);
    assert_eq!(ann(&kit, "alice", "album", "al-a").await, Some(row(true, 5, 4)));
    assert_eq!(ann(&kit, "alice", "album", "al-b").await, Some(row(false, 1, 2)));
}

#[tokio::test]
async fn an_undo_after_plays_takes_off_only_the_carried_plays() {
    let kit = kit().await;
    set_ann(&kit, "alice", "album", "al-a", row(true, 3, 3)).await;
    set_ann(&kit, "alice", "album", "al-b", row(false, 0, 2)).await;
    let merge = add_merge(&kit, "album", "al-a", "al-b", "run-1", None).await;
    kit.worker.drain().await.expect("the merge carries");
    add_plays(&kit, "alice", "album", "al-b", 4).await;
    assert_eq!(plays(&kit, "alice", "album", "al-b").await, 9);

    add_merge(&kit, "undo_carry", "al-a", "al-b", "undo-1", Some(merge)).await;
    kit.worker.drain().await.expect("the undo carries");

    let old = ann(&kit, "alice", "album", "al-a")
        .await
        .expect("the old album has its stars");
    assert!(old.starred);
    assert_eq!((old.play_count, old.rating), (3, 3));
    let target = ann(&kit, "alice", "album", "al-b").await.expect("the target");
    assert_eq!(target.play_count, 6, "current minus the plays carried in");
    assert!(!target.starred, "the merged star goes back");
    assert_eq!(target.rating, 0);
    assert_eq!(
        target.last_played_utc.as_deref(),
        Some("2026-03-01T00:00:00Z"),
        "a newer last play is kept"
    );
}

#[tokio::test]
async fn a_purged_song_leaves_playlists_queues_bookmarks_and_annotations() {
    let kit = kit().await;
    kit.userdata
        .write(|tx| {
            tx.execute_batch(
                "INSERT INTO playlist (id, owner, name, created_utc, updated_utc)
                 VALUES ('pl', 'alice', 'Mix', 't', 't');
                 INSERT INTO playlist_track (playlist_id, position, song_id, added_utc)
                 VALUES ('pl', 0, 's0', 'a0'), ('pl', 1, 's1', 'a1'), ('pl', 2, 's2', 'a2');
                 INSERT INTO play_queue (username, current_id, current_index, position_ms, changed_by,
                     changed_utc, song_ids_json)
                 VALUES ('alice', 's1', 0, 0, '', 't', '[\"s1\",\"s2\"]'),
                        ('bob', 's2', 1, 0, '', 't', '[\"s1\",\"s2\"]');
                 INSERT INTO bookmark (username, song_id, created_utc, updated_utc)
                 VALUES ('alice', 's1', 't', 't');
                 INSERT INTO annotation (username, item_type, item_id, starred, play_count)
                 VALUES ('alice', 'song', 's1', 1, 3);
                 INSERT INTO scrobble_history (username, song_id, played_utc)
                 VALUES ('alice', 's1', '2026-01-01T00:00:00Z');",
            )?;
            Ok(())
        })
        .await
        .expect("the user data");
    kit.library
        .write(|tx| {
            tx.execute(
                "INSERT INTO purge_log (song_id, at, cleaned) VALUES ('s1', 1000, 0)",
                [],
            )?;
            Ok(())
        })
        .await
        .expect("the purge row");

    let out = kit.worker.drain().await.expect("drains");
    assert_eq!(out.purges, 1);
    let tracks: Vec<(i64, String)> = kit
        .userdata
        .read(|conn| {
            conn.prepare(
                "SELECT position, song_id FROM playlist_track WHERE playlist_id = 'pl' ORDER BY position",
            )?
            .query_map([], |found| Ok((found.get(0)?, found.get(1)?)))?
            .collect()
        })
        .await
        .expect("tracks");
    assert_eq!(tracks, vec![(0, "s0".to_owned()), (1, "s2".to_owned())]);
    let queues: Vec<(String, Option<String>, Option<i64>, String)> = kit
        .userdata
        .read(|conn| {
            conn.prepare(
                "SELECT username, current_id, current_index, song_ids_json FROM play_queue ORDER BY username",
            )?
            .query_map([], |found| {
                Ok((found.get(0)?, found.get(1)?, found.get(2)?, found.get(3)?))
            })?
            .collect()
        })
        .await
        .expect("queues");
    assert_eq!(queues[0].1, None, "alice's current song was removed");
    assert_eq!(queues[0].2, None);
    assert_eq!(id_list(&queues[0].3), vec!["s2"]);
    assert_eq!(queues[1].1.as_deref(), Some("s2"));
    assert_eq!(queues[1].2, Some(0), "bob's index closes up");
    assert_eq!(user_count(&kit, "SELECT COUNT(*) FROM bookmark").await, 0);
    assert_eq!(user_count(&kit, "SELECT COUNT(*) FROM annotation").await, 0);
    assert_eq!(
        user_count(&kit, "SELECT COUNT(*) FROM scrobble_history WHERE song_id = 's1'").await,
        1,
        "history stays history"
    );
    let cleaned: bool = kit
        .library
        .read(|conn| conn.query_row("SELECT cleaned = 1 FROM purge_log", [], |found| found.get(0)))
        .await
        .expect("reads");
    assert!(cleaned);
}

async fn live_song_with_navidrome_alias(kit: &Kit) {
    kit.library
        .write(|tx| {
            let conn: &Connection = tx;
            let lib = meta::create_library(conn, "Music", Path::new("/music"), 1, &LibPath::root(), 1_000)
                .map_err(|error| StoreError::Refused(error.to_string()))?;
            conn.execute(
                "INSERT INTO song (id, id_source, lib, rel_path, last_rel_path, birth_utc, created_utc,
                     created_source, updated_utc)
                 VALUES ('live-1', 'minted', ?1, x'612e6d7033', x'612e6d7033', 1000, 1000,
                     'first-sight', 1000)",
                [lib],
            )?;
            let sk = conn.last_insert_rowid();
            conn.execute("INSERT INTO song_alias (id, sk) VALUES ('nd-1', ?1)", [sk])?;
            Ok(())
        })
        .await
        .expect("the library rows");
}

#[tokio::test]
async fn user_data_on_an_alias_is_rekeyed_to_the_live_song() {
    let kit = kit().await;
    live_song_with_navidrome_alias(&kit).await;
    set_ann(&kit, "alice", "song", "nd-1", row(true, 5, 2)).await;
    kit.userdata
        .write(|tx| {
            tx.execute_batch(
                "INSERT INTO playlist (id, owner, name, created_utc, updated_utc)
                 VALUES ('pl', 'alice', 'Mix', 't', 't');
                 INSERT INTO playlist_track (playlist_id, position, song_id, added_utc)
                 VALUES ('pl', 0, 'nd-1', 't'), ('pl', 1, 'live-1', 't');",
            )?;
            Ok(())
        })
        .await
        .expect("the user data");

    assert_eq!(kit.worker.rekey_aliases().await.expect("re-keys"), 1);
    assert_eq!(
        kit.worker.rekey_aliases().await.expect("again"),
        0,
        "an open row is not written twice"
    );
    let origin: (String, String, String) = kit
        .library
        .read(|conn| {
            conn.query_row(
                "SELECT old_id, new_id, origin FROM id_merge WHERE kind = 'song'",
                [],
                |found| Ok((found.get(0)?, found.get(1)?, found.get(2)?)),
            )
        })
        .await
        .expect("the merge row");
    assert_eq!(
        origin,
        ("nd-1".to_owned(), "live-1".to_owned(), REKEY_ORIGIN.to_owned())
    );

    kit.worker.drain().await.expect("drains");
    assert_eq!(ann(&kit, "alice", "song", "live-1").await, Some(row(true, 5, 2)));
    assert!(ann(&kit, "alice", "song", "nd-1").await.is_none());
    assert_eq!(
        user_count(
            &kit,
            "SELECT COUNT(*) FROM playlist_track WHERE song_id = 'live-1'"
        )
        .await,
        2
    );
    assert_eq!(kit.worker.rekey_aliases().await.expect("after the carry"), 0);
}

#[tokio::test]
async fn the_worker_rekeys_aliases_before_its_first_drain() {
    let kit = kit().await;
    live_song_with_navidrome_alias(&kit).await;
    set_ann(&kit, "alice", "song", "nd-1", row(true, 5, 2)).await;
    let stop = CancellationToken::new();
    let run = tokio::spawn(Arc::clone(&kit.worker).run(stop.clone()));

    within(kit.worker.wait_drains(1)).await;
    assert_eq!(
        ann(&kit, "alice", "song", "live-1").await,
        Some(row(true, 5, 2)),
        "the worker's start re-keys the alias, and its first drain carries it"
    );
    assert!(ann(&kit, "alice", "song", "nd-1").await.is_none());
    stop.cancel();
    within(run).await.expect("joins").expect("ends cleanly");
}

#[tokio::test]
async fn album_moved_rows_are_never_carried() {
    let kit = kit().await;
    kit.library
        .write(|tx| {
            tx.execute(
                "INSERT INTO album_moved (from_id, to_id, pass, at_utc, created_utc)
                 VALUES ('al-old', 'al-new', 1, 1000, 1000)",
                [],
            )?;
            Ok(())
        })
        .await
        .expect("the old move row");
    set_ann(&kit, "alice", "album", "al-old", row(true, 5, 3)).await;

    kit.worker.rekey_aliases().await.expect("re-keys");
    let out = kit.worker.drain().await.expect("drains");
    assert_eq!(out, DrainOutcome::default());
    assert_eq!(ann(&kit, "alice", "album", "al-old").await, Some(row(true, 5, 3)));
    assert!(ann(&kit, "alice", "album", "al-new").await.is_none());
    let merges: i64 = kit
        .library
        .read(|conn| conn.query_row("SELECT COUNT(*) FROM id_merge", [], |found| found.get(0)))
        .await
        .expect("counts");
    assert_eq!(merges, 0);
}

#[tokio::test]
async fn the_worker_carries_what_was_waiting_when_it_started() {
    let kit = kit().await;
    set_ann(&kit, "alice", "album", "al-a", row(true, 4, 3)).await;
    let seq = add_merge(&kit, "album", "al-a", "al-b", "scan", None).await;
    let stop = CancellationToken::new();
    let run = tokio::spawn(Arc::clone(&kit.worker).run(stop.clone()));

    within(kit.worker.wait_drains(1)).await;
    assert!(carried(&kit, seq).await);
    assert_eq!(plays(&kit, "alice", "album", "al-b").await, 3);
    stop.cancel();
    within(run).await.expect("joins").expect("ends cleanly");
}

#[tokio::test]
async fn the_worker_stops_on_its_token() {
    let kit = kit().await;
    let stop = CancellationToken::new();
    let run = tokio::spawn(Arc::clone(&kit.worker).run(stop.clone()));
    within(kit.worker.wait_drains(1)).await;
    stop.cancel();
    within(run).await.expect("joins").expect("ends cleanly");
}

#[tokio::test]
async fn an_idle_worker_carries_a_new_merge_when_woken() {
    let kit = kit().await;
    let stop = CancellationToken::new();
    let run = tokio::spawn(Arc::clone(&kit.worker).run(stop.clone()));
    within(kit.worker.wait_drains(1)).await;
    assert_eq!(kit.worker.drain_count(), 1, "idle after an empty drain");

    set_ann(&kit, "alice", "album", "al-a", row(true, 4, 3)).await;
    let seq = add_merge(&kit, "album", "al-a", "al-b", "scan", None).await;
    kit.wake.wake();
    within(kit.worker.wait_drains(2)).await;
    assert!(carried(&kit, seq).await);
    stop.cancel();
    within(run).await.expect("joins").expect("ends cleanly");
}

#[tokio::test]
async fn prune_history_drops_expired_completed_rows_and_preserves_recent_and_open_work() {
    let dir = tempfile::tempdir().expect("tempdir");
    let library = Store::open(dir.path().join("library.db"), schema::schema()).expect("library store");
    library.opened().await.expect("library ready");
    let user_data = UserDataService::new(dir.path(), octo_core::common::Clock::system());
    user_data.open_store().await.expect("userdata opens");
    let userdata = user_data.live_store().expect("userdata open");

    let day_ms: i64 = 24 * 60 * 60 * 1_000;
    let now_ms: i64 = 1_800_000_000_000;
    let old_ms = now_ms - 95 * day_ms;
    let recent_ms = now_ms - 10 * day_ms;

    let clock = ManualClock::new(now_ms);
    let wake = CarryWake::new();
    let worker = CarryWorker::new(library.clone(), user_data, wake, clock);

    let (old_done_seq, old_protected_seq, recent_done_seq): (i64, i64, i64) = library
        .write(move |tx| {
            tx.execute(
                "INSERT INTO id_merge (kind, old_id, new_id, origin, at, carried)
                 VALUES ('song', 'o1', 'n1', 'scan', ?1, 1)",
                [old_ms],
            )?;
            let old_done = tx.last_insert_rowid();
            tx.execute(
                "INSERT INTO id_merge (kind, old_id, new_id, origin, at, carried)
                 VALUES ('song', 'o2', 'n2', 'scan', ?1, 1)",
                [old_ms],
            )?;
            let old_protected = tx.last_insert_rowid();
            tx.execute(
                "INSERT INTO id_merge (kind, old_id, new_id, origin, at, carried, target_seq)
                 VALUES ('undo_carry', 'n2', 'o2', 'undo', ?1, 0, ?2)",
                params![now_ms, old_protected],
            )?;
            tx.execute(
                "INSERT INTO id_merge (kind, old_id, new_id, origin, at, carried)
                 VALUES ('song', 'o3', 'n3', 'scan', ?1, 0)",
                [old_ms],
            )?;
            tx.execute(
                "INSERT INTO id_merge (kind, old_id, new_id, origin, at, carried)
                 VALUES ('song', 'o4', 'n4', 'scan', ?1, 1)",
                [recent_ms],
            )?;
            let recent_done = tx.last_insert_rowid();
            tx.execute(
                "INSERT INTO purge_log (song_id, at, cleaned) VALUES ('p-old-done', ?1, 1)",
                [old_ms],
            )?;
            tx.execute(
                "INSERT INTO purge_log (song_id, at, cleaned) VALUES ('p-old-open', ?1, 0)",
                [old_ms],
            )?;
            tx.execute(
                "INSERT INTO purge_log (song_id, at, cleaned) VALUES ('p-recent-done', ?1, 1)",
                [recent_ms],
            )?;
            tx.execute(
                "INSERT INTO album_moved (from_id, to_id, pass, at_utc, created_utc)
                 VALUES ('am-old', 'am-new1', 1, ?1, ?1)",
                [old_ms],
            )?;
            tx.execute(
                "INSERT INTO album_moved (from_id, to_id, pass, at_utc, created_utc)
                 VALUES ('am-recent', 'am-new2', 2, ?1, ?1)",
                [recent_ms],
            )?;
            Ok((old_done, old_protected, recent_done))
        })
        .await
        .expect("seed history");

    userdata
        .write(move |tx| {
            for seq in [old_done_seq, old_protected_seq, recent_done_seq] {
                tx.execute(
                    "INSERT INTO carry_log (seq, user, item_type, old_row, new_row)
                     VALUES (?1, 'alice', 'song', '{}', '{}')",
                    [seq],
                )?;
            }
            Ok(())
        })
        .await
        .expect("seed carry_log");

    let first = worker.prune_history_if_due().await.expect("prune");
    assert_eq!(
        first,
        PruneOutcome {
            id_merges: 1,
            carry_logs: 1,
            purge_logs: 1,
            album_moved: 1,
        }
    );

    let (merges_left, purges_left, moved_left): (i64, i64, i64) = library
        .read(|conn| {
            Ok((
                conn.query_row("SELECT COUNT(*) FROM id_merge", [], |r| r.get(0))?,
                conn.query_row("SELECT COUNT(*) FROM purge_log", [], |r| r.get(0))?,
                conn.query_row("SELECT COUNT(*) FROM album_moved", [], |r| r.get(0))?,
            ))
        })
        .await
        .expect("library counts");
    assert_eq!((merges_left, purges_left, moved_left), (4, 2, 1));

    let carry_logs_left: Vec<i64> = userdata
        .read(|conn| {
            let mut stmt = conn.prepare("SELECT seq FROM carry_log ORDER BY seq")?;
            stmt.query_map([], |r| r.get(0))?.collect()
        })
        .await
        .expect("carry_log rows");
    assert_eq!(carry_logs_left, vec![old_protected_seq, recent_done_seq]);

    let second = worker.prune_history_if_due().await.expect("throttled prune");
    assert_eq!(second, PruneOutcome::default());
}

#[tokio::test]
async fn prune_history_preserves_id_merge_and_carry_log_for_live_edit_runs() {
    let dir = tempfile::tempdir().expect("tempdir");
    let now_ms = 200 * 24 * 60 * 60 * 1_000_i64;
    let old_ms = now_ms - HISTORY_RETENTION_MS - 10_000;
    let library = Store::open(dir.path().join("library.db"), schema::schema()).expect("library");
    library.opened().await.expect("opened");
    let user_data = UserDataService::new(dir.path(), octo_core::common::Clock::system());
    let userdata = user_data.store().ensure_open().await.expect("userdata");
    let clock = ManualClock::new(now_ms);
    let worker = CarryWorker::new(library.clone(), Arc::clone(&user_data), CarryWake::new(), clock);

    let (live_run_seq, plain_seq): (i64, i64) = library
        .write(move |tx| {
            tx.execute(
                "INSERT INTO edit_run (run, kind, state, label, started_by, total, created_at, finished_at)
                 VALUES ('remove-old-trashed', 'remove', 'done', 'Remove', 'admin', 1, ?1, ?1)",
                [old_ms],
            )?;
            tx.execute(
                "INSERT INTO id_merge (kind, old_id, new_id, origin, at, carried)
                 VALUES ('song', 'rem-old', 'rem-new', 'remove-old-trashed', ?1, 1)",
                [old_ms],
            )?;
            let live_run = tx.last_insert_rowid();
            tx.execute(
                "INSERT INTO id_merge (kind, old_id, new_id, origin, at, carried)
                 VALUES ('song', 'scan-old', 'scan-new', 'scan', ?1, 1)",
                [old_ms],
            )?;
            let plain = tx.last_insert_rowid();
            Ok((live_run, plain))
        })
        .await
        .expect("seed edit_run and merges");

    userdata
        .write(move |tx| {
            for seq in [live_run_seq, plain_seq] {
                tx.execute(
                    "INSERT INTO carry_log (seq, user, item_type, old_row, new_row)
                     VALUES (?1, 'alice', 'song', '{}', '{}')",
                    [seq],
                )?;
            }
            Ok(())
        })
        .await
        .expect("seed carry_log");

    let first = worker.prune_history().await.expect("first prune");
    assert_eq!(first.id_merges, 1);
    assert_eq!(first.carry_logs, 1);

    let remaining_merges: Vec<i64> = library
        .read(|conn| {
            let mut stmt = conn.prepare("SELECT seq FROM id_merge ORDER BY seq")?;
            stmt.query_map([], |r| r.get(0))?.collect()
        })
        .await
        .expect("read id_merge");
    assert_eq!(remaining_merges, vec![live_run_seq]);

    let remaining_logs: Vec<i64> = userdata
        .read(|conn| {
            let mut stmt = conn.prepare("SELECT seq FROM carry_log ORDER BY seq")?;
            stmt.query_map([], |r| r.get(0))?.collect()
        })
        .await
        .expect("read carry_log");
    assert_eq!(remaining_logs, vec![live_run_seq]);

    library
        .write(|tx| {
            tx.execute("DELETE FROM edit_run WHERE run = 'remove-old-trashed'", [])?;
            Ok(())
        })
        .await
        .expect("delete edit_run");

    let second = worker.prune_history().await.expect("second prune");
    assert_eq!(second.id_merges, 1);
    assert_eq!(second.carry_logs, 1);
}
