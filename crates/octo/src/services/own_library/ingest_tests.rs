use std::sync::Arc;

use octo_library::LibPath;
use octo_library::ids::{IdSource, OsRandom, is_id_shape};
use octo_store::StoreError;
use parking_lot::Mutex;
use rusqlite::OptionalExtension;

use super::*;
use crate::services::own_library::kinds::PassPhase;
use crate::services::own_library::seam_types::CallKind;
use crate::services::own_library::state::{Breaker, Mounted};
use crate::services::own_library::test_kit::{self, Kit};

fn p(text: &str) -> LibPath {
    LibPath::from_text(text)
}

fn body(title: &str) -> String {
    format!("title={title};album=Album;artist=Artist;track=1")
}

fn ingest_for(kit: &Kit) -> Ingest {
    Ingest::new(IngestParts {
        lib: kit.lib,
        store: kit.store.clone(),
        seam: Arc::clone(&kit.seam),
        readers: Arc::clone(&kit.readers),
        state: kit.state.clone(),
        clock: kit.clock.clone(),
        reserved: Arc::new(|_: &str| false),
        ids: Box::new(OsRandom),
    })
}

async fn rig() -> (Kit, Ingest) {
    let kit = Kit::new().await;
    let ingest = ingest_for(&kit);
    (kit, ingest)
}

#[derive(Debug)]
struct Row {
    sk: i64,
    rel_path: Option<String>,
    last_rel_path: String,
    missing: bool,
    title: String,
    birth_utc: i64,
    taint: Option<String>,
    claim_released: bool,
    mtime_ns: i64,
}

/// The row an id names, live or by alias.
async fn row_of(kit: &Kit, id: &str) -> Option<Row> {
    let id = id.to_owned();
    kit.store
        .read(move |conn| {
            conn.query_row(
                "SELECT sk, rel_path, last_rel_path, missing_since IS NOT NULL, title, birth_utc,
                     taint, claim_released, mtime_ns
                 FROM song
                 WHERE id = ?1 OR sk = (SELECT sk FROM song_alias WHERE id = ?1)",
                [&id],
                |row| {
                    let text = |bytes: Vec<u8>| String::from_utf8(bytes).expect("utf-8 path");
                    Ok(Row {
                        sk: row.get(0)?,
                        rel_path: row.get::<_, Option<Vec<u8>>>(1)?.map(text),
                        last_rel_path: text(row.get(2)?),
                        missing: row.get(3)?,
                        title: row.get(4)?,
                        birth_utc: row.get(5)?,
                        taint: row.get(6)?,
                        claim_released: row.get(7)?,
                        mtime_ns: row.get(8)?,
                    })
                },
            )
            .optional()
        })
        .await
        .expect("reads")
}

async fn count(kit: &Kit, sql: &'static str) -> i64 {
    kit.store
        .read(move |conn| conn.query_row(sql, [], |row| row.get(0)))
        .await
        .expect("counts")
}

async fn sql(kit: &Kit, statement: &'static str, id: &str) {
    let id = id.to_owned();
    kit.store
        .write(move |ctx| {
            ctx.execute(statement, [&id])?;
            Ok(())
        })
        .await
        .expect("writes");
}

/// A missing row that last lived at `last`, as a pass leaves one.
async fn add_missing(kit: &Kit, id: &'static str, last: &'static str) {
    let lib = kit.lib;
    kit.store
        .write(move |ctx| {
            ctx.execute(
                "INSERT INTO song (id, id_source, lib, last_rel_path, missing_since, birth_utc,
                     created_utc, created_source, updated_utc)
                 VALUES (?1, 'minted', ?2, ?3, 2000, 1000, 1000, 'first-sight', 1000)",
                rusqlite::params![id, lib, last.as_bytes()],
            )?;
            Ok(())
        })
        .await
        .expect("writes");
}

/// The pairing rows that kept `id`: from, to and library, oldest first.
async fn pairings_of(kit: &Kit, id: &str) -> Vec<(Option<String>, String, i64)> {
    let id = id.to_owned();
    kit.store
        .read(move |conn| {
            let text = |bytes: Vec<u8>| String::from_utf8(bytes).expect("utf-8 path");
            let mut statement =
                conn.prepare("SELECT from_path, to_path, lib FROM pairing WHERE octo_id = ?1 ORDER BY pk")?;
            statement
                .query_map([&id], |row| {
                    Ok((
                        row.get::<_, Option<Vec<u8>>>(0)?.map(text),
                        text(row.get::<_, Vec<u8>>(1)?),
                        row.get(2)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .await
        .expect("reads")
}

#[tokio::test]
async fn an_ingest_adds_the_placed_file_with_a_new_id() {
    let (kit, ingest) = rig().await;
    kit.fs.write("A/one.flac", &body("One"), 1_000);
    let commits = kit.state.get().commits;
    let song = ingest.ingest(&p("A/one.flac")).await.expect("ingests");
    assert!(is_id_shape(&song.id), "{}", song.id);
    assert_eq!(song.rel_path, Some(p("A/one.flac")));
    let row = row_of(&kit, &song.id).await.expect("the row");
    assert_eq!(row.title, "One");
    assert!(!row.missing);
    assert_eq!(row.taint.as_deref(), Some("seen"));
    assert_eq!(row.mtime_ns, 1_000);
    assert_eq!(
        count(&kit, "SELECT count(*) FROM octo_written WHERE kind = 'placed'").await,
        1
    );
    assert_eq!(kit.state.get().commits, commits + 1);
    kit.close().await;
}

#[tokio::test]
async fn a_second_ingest_at_the_same_path_keeps_the_id_and_the_birth_time() {
    let (kit, ingest) = rig().await;
    kit.fs.write("A/one.flac", &body("One"), 1_000);
    let first = ingest.ingest(&p("A/one.flac")).await.expect("ingests");
    let born = row_of(&kit, &first.id).await.expect("the row").birth_utc;
    kit.clock.advance(60_000);
    kit.fs.write("A/one.flac", &body("One (remaster)"), 2_000);
    let second = ingest.ingest(&p("A/one.flac")).await.expect("ingests again");
    assert_eq!(second.id, first.id);
    let row = row_of(&kit, &first.id).await.expect("the row");
    assert_eq!(row.title, "One (remaster)");
    assert_eq!(row.birth_utc, born);
    assert_eq!(count(&kit, "SELECT count(*) FROM song").await, 1);
    kit.close().await;
}

#[tokio::test]
async fn an_ingest_revives_the_missing_row_that_claims_its_path() {
    let (kit, ingest) = rig().await;
    add_missing(&kit, "0000000000000000000009", "A/one.flac").await;
    kit.fs.write("A/one.flac", &body("One"), 1_000);
    let song = ingest.ingest(&p("A/one.flac")).await.expect("ingests");
    assert_eq!(song.id, "0000000000000000000009");
    assert!(!row_of(&kit, &song.id).await.expect("the row").missing);
    assert_eq!(
        pairings_of(&kit, &song.id).await,
        vec![(Some("A/one.flac".to_owned()), "A/one.flac".to_owned(), kit.lib)],
        "the revive is recorded"
    );
    kit.close().await;
}

#[tokio::test]
async fn an_ingest_pairs_with_a_missing_row_of_the_same_track() {
    let (kit, ingest) = rig().await;
    kit.fs.write("A/one.mp3", &body("One"), 1_000);
    let first = ingest.ingest(&p("A/one.mp3")).await.expect("ingests");
    // The file moved outside Octo and a pass marked its row missing.
    sql(
        &kit,
        "UPDATE song SET rel_path = NULL, missing_since = 5000 WHERE id = ?1",
        &first.id,
    )
    .await;
    kit.fs.remove("A/one.mp3");
    kit.fs.write("Elsewhere/one.mp3", &body("One"), 1_000);
    let song = ingest.ingest(&p("Elsewhere/one.mp3")).await.expect("ingests");
    assert_eq!(song.id, first.id);
    assert_eq!(song.rel_path, Some(p("Elsewhere/one.mp3")));
    assert_eq!(
        pairings_of(&kit, &song.id).await,
        vec![(
            Some("A/one.mp3".to_owned()),
            "Elsewhere/one.mp3".to_owned(),
            kit.lib
        )],
        "the pairing is recorded from where the row was"
    );
    kit.close().await;
}

#[tokio::test]
async fn an_ingest_answers_not_mounted_while_the_root_is_unproven_or_its_breaker_is_open() {
    let (kit, ingest) = rig().await;
    kit.fs.write("A/one.flac", &body("One"), 1_000);
    kit.state.update(|state| state.mounted = Mounted::Unproven);
    assert!(matches!(
        ingest.ingest(&p("A/one.flac")).await,
        Err(IngestError::NotMounted)
    ));
    kit.state.update(|state| {
        state.mounted = Mounted::Proven;
        state.breaker = Breaker::Open { kind: CallKind::Read };
    });
    assert!(matches!(
        ingest.ingest(&p("A/one.flac")).await,
        Err(IngestError::NotMounted)
    ));
    assert_eq!(count(&kit, "SELECT count(*) FROM song").await, 0);
    kit.state.update(|state| {
        state.mounted = Mounted::Unknown;
        state.breaker = Breaker::Closed;
    });
    ingest
        .ingest(&p("A/one.flac"))
        .await
        .expect("reads normally on unknown");
    assert_eq!(count(&kit, "SELECT count(*) FROM song").await, 1);
    kit.close().await;
}

#[tokio::test]
async fn an_absent_file_changes_nothing() {
    let (kit, ingest) = rig().await;
    kit.fs.write("A/one.flac", &body("One"), 1_000);
    let song = ingest.ingest(&p("A/one.flac")).await.expect("ingests");
    kit.fs.remove("A/one.flac");
    assert!(matches!(
        ingest.ingest(&p("A/one.flac")).await,
        Err(IngestError::Gone { .. })
    ));
    assert!(matches!(
        ingest.ingest(&p("B/never.flac")).await,
        Err(IngestError::Gone { .. })
    ));
    let row = row_of(&kit, &song.id).await.expect("the row");
    assert!(!row.missing, "a stat that finds nothing marks nothing");
    assert_eq!(count(&kit, "SELECT count(*) FROM song").await, 1);
    kit.close().await;
}

#[tokio::test]
async fn a_hung_root_answers_not_mounted_and_writes_nothing() {
    let (kit, ingest) = rig().await;
    kit.fs.write("A/one.flac", &body("One"), 1_000);
    kit.fs.hang("A/one.flac");
    assert!(matches!(
        ingest.ingest(&p("A/one.flac")).await,
        Err(IngestError::NotMounted)
    ));
    kit.fs.release_all();
    assert_eq!(count(&kit, "SELECT count(*) FROM song").await, 0);
    kit.close().await;
}

#[tokio::test]
async fn a_path_a_pass_would_skip_is_refused() {
    let (kit, ingest) = rig().await;
    kit.fs.write(".octo-incoming/one.flac", &body("One"), 1_000);
    kit.fs.write("A/one.lrc", "[00:01] la", 1_000);
    assert!(matches!(
        ingest.ingest(&p(".octo-incoming/one.flac")).await,
        Err(IngestError::NotIndexed { .. })
    ));
    assert!(matches!(
        ingest.ingest(&p("A/one.lrc")).await,
        Err(IngestError::NotIndexed { .. })
    ));
    assert_eq!(count(&kit, "SELECT count(*) FROM song").await, 0);
    kit.close().await;
}

#[tokio::test]
async fn a_stale_look_reads_again_and_a_row_holding_the_read_is_the_answer() {
    let (kit, ingest) = rig().await;
    kit.fs.write("A/one.flac", &body("One"), 1_000);
    let first = ingest.ingest(&p("A/one.flac")).await.expect("ingests");
    let lib = kit.lib;
    let ids: Arc<Mutex<Box<dyn IdSource>>> = Arc::new(Mutex::new(Box::new(OsRandom)));

    // A look taken before the row existed, with a read the row already holds: the row is the answer.
    let same = kit.read_file("A/one.flac").await;
    let held = Arc::clone(&ids);
    let readers = Arc::clone(&kit.readers);
    let applied = kit
        .store
        .write(move |ctx| {
            apply_ingest(ctx, &readers, lib, &same, None, &|_: &str| false, &held, 5_000)
                .map_err(|error| StoreError::Refused(error.to_string()))
        })
        .await
        .expect("writes");
    assert!(matches!(applied, Applied::Done(ref song) if song.id == first.id));

    // The same stale look with a newer read: nothing is written and the call reads again.
    kit.fs.write("A/one.flac", &body("One (remaster)"), 2_000);
    let newer = kit.read_file("A/one.flac").await;
    let readers = Arc::clone(&kit.readers);
    let applied = kit
        .store
        .write(move |ctx| {
            apply_ingest(ctx, &readers, lib, &newer, None, &|_: &str| false, &ids, 5_000)
                .map_err(|error| StoreError::Refused(error.to_string()))
        })
        .await
        .expect("writes");
    assert!(matches!(applied, Applied::Retry));
    assert_eq!(row_of(&kit, &first.id).await.expect("the row").title, "One");
    kit.close().await;
}

#[tokio::test]
async fn a_move_keeps_the_id_and_stores_the_stat_after_it() {
    let (kit, ingest) = rig().await;
    kit.fs.write("A/one.flac", &body("One"), 1_000);
    let song = ingest.ingest(&p("A/one.flac")).await.expect("ingests");
    let pending = ingest
        .begin_move(&p("A/one.flac"), &p("B/one.flac"))
        .await
        .expect("records");
    assert_eq!(count(&kit, "SELECT count(*) FROM pending_move").await, 1);
    kit.fs.rename("A/one.flac", "B/one.flac");
    let settled = ingest.moved(pending).await.expect("settles");
    assert_eq!(settled.moved.len(), 1);
    assert_eq!(settled.moved[0].id, song.id);
    assert!(!settled.kept);
    let row = row_of(&kit, &song.id).await.expect("the row");
    assert_eq!(row.rel_path.as_deref(), Some("B/one.flac"));
    assert_eq!(row.mtime_ns, kit.fs.stat_of("B/one.flac").mtime_ns);
    assert_eq!(count(&kit, "SELECT count(*) FROM pending_move").await, 0);
    kit.close().await;
}

#[tokio::test]
async fn a_folder_move_carries_every_row_under_it() {
    let (kit, ingest) = rig().await;
    kit.fs.write("A/one.flac", &body("One"), 1_000);
    kit.fs.write("A/disc 2/two.flac", &body("Two"), 1_000);
    kit.fs.write("AB/three.flac", &body("Three"), 1_000);
    let one = ingest.ingest(&p("A/one.flac")).await.expect("ingests");
    let two = ingest.ingest(&p("A/disc 2/two.flac")).await.expect("ingests");
    let three = ingest.ingest(&p("AB/three.flac")).await.expect("ingests");
    let pending = ingest.begin_move(&p("A"), &p("C")).await.expect("records");
    kit.fs.rename("A", "C");
    let settled = ingest.moved(pending).await.expect("settles");
    assert_eq!(settled.moved.len(), 2);
    assert_eq!(
        row_of(&kit, &one.id).await.expect("row").rel_path.as_deref(),
        Some("C/one.flac")
    );
    assert_eq!(
        row_of(&kit, &two.id).await.expect("row").rel_path.as_deref(),
        Some("C/disc 2/two.flac")
    );
    assert_eq!(
        row_of(&kit, &three.id).await.expect("row").rel_path.as_deref(),
        Some("AB/three.flac")
    );
    kit.close().await;
}

#[tokio::test]
async fn a_move_after_a_pass_marked_the_source_missing_revives_the_row_at_its_new_path() {
    let (kit, ingest) = rig().await;
    kit.fs.write("A/one.flac", &body("One"), 1_000);
    let song = ingest.ingest(&p("A/one.flac")).await.expect("ingests");
    let pending = ingest
        .begin_move(&p("A/one.flac"), &p("B/one.flac"))
        .await
        .expect("records");
    kit.fs.rename("A/one.flac", "B/one.flac");
    sql(
        &kit,
        "UPDATE song SET rel_path = NULL, missing_since = 5000 WHERE id = ?1",
        &song.id,
    )
    .await;
    let settled = ingest.moved(pending).await.expect("settles");
    assert_eq!(settled.moved[0].id, song.id);
    let row = row_of(&kit, &song.id).await.expect("the row");
    assert!(!row.missing);
    assert_eq!(row.rel_path.as_deref(), Some("B/one.flac"));
    kit.close().await;
}

#[tokio::test]
async fn a_pass_paused_before_its_commit_does_not_undo_an_ingest_or_a_move() {
    let (kit, ingest) = rig().await;
    kit.fs.write("A/one.flac", &body("One"), 1_000);
    let song = ingest.ingest(&p("A/one.flac")).await.expect("ingests");
    // The pass has listed and read A/one.flac as it was, and waits before its reconcile.
    let paused = kit.whole_pass_paused(PassPhase::Reconciling).await;
    kit.fs.write("A/one.flac", &body("One (remaster)"), 2_000);
    ingest.ingest(&p("A/one.flac")).await.expect("ingests again");
    let pending = ingest
        .begin_move(&p("A/one.flac"), &p("B/one.flac"))
        .await
        .expect("records");
    kit.fs.rename("A/one.flac", "B/one.flac");
    ingest.moved(pending).await.expect("settles");
    paused.resume().await;
    let row = row_of(&kit, &song.id).await.expect("the row");
    assert!(!row.missing, "the pass's older view did not mark it");
    assert_eq!(row.rel_path.as_deref(), Some("B/one.flac"));
    assert_eq!(row.title, "One (remaster)");
    assert_eq!(count(&kit, "SELECT count(*) FROM song").await, 1);
    kit.close().await;
}

#[tokio::test]
async fn intents_left_by_a_stopped_server_are_finished_from_disk() {
    let (kit, before_stop) = rig().await;
    kit.fs.write("A/moved.flac", &body("Moved"), 1_000);
    kit.fs.write("A/kept.flac", &body("Kept"), 1_000);
    kit.fs.write("A/lost.flac", &body("Lost"), 1_000);
    let moved = before_stop.ingest(&p("A/moved.flac")).await.expect("ingests");
    let kept = before_stop.ingest(&p("A/kept.flac")).await.expect("ingests");
    let lost = before_stop.ingest(&p("A/lost.flac")).await.expect("ingests");
    let one = before_stop
        .begin_move(&p("A/moved.flac"), &p("B/moved.flac"))
        .await
        .expect("records");
    let two = before_stop
        .begin_move(&p("A/kept.flac"), &p("B/kept.flac"))
        .await
        .expect("records");
    let three = before_stop
        .begin_move(&p("A/lost.flac"), &p("B/lost.flac"))
        .await
        .expect("records");
    kit.fs.rename("A/moved.flac", "B/moved.flac");
    kit.fs.remove("A/lost.flac");
    // The server stopped before any settle.
    std::mem::forget((one, two, three));
    let after_start = ingest_for(&kit);
    let settled = after_start.finish_pending().await.expect("finishes");
    assert_eq!(settled.len(), 3);
    assert_eq!(
        row_of(&kit, &moved.id).await.expect("row").rel_path.as_deref(),
        Some("B/moved.flac")
    );
    assert_eq!(
        row_of(&kit, &kept.id).await.expect("row").rel_path.as_deref(),
        Some("A/kept.flac")
    );
    let lost_row = row_of(&kit, &lost.id).await.expect("row");
    assert!(!lost_row.missing, "a file at neither path concludes nothing");
    assert_eq!(
        count(&kit, "SELECT count(*) FROM pending_move").await,
        1,
        "d9 keeps it"
    );
    let mark = after_start.intent_mark().await.expect("reads");
    assert_eq!(after_start.drop_unresolved(mark).await.expect("drops"), 1);
    assert_eq!(count(&kit, "SELECT count(*) FROM pending_move").await, 0);
    kit.close().await;
}

#[tokio::test]
async fn a_move_in_progress_is_left_alone_by_finish_pending() {
    let (kit, ingest) = rig().await;
    kit.fs.write("A/one.flac", &body("One"), 1_000);
    let song = ingest.ingest(&p("A/one.flac")).await.expect("ingests");
    let pending = ingest
        .begin_move(&p("A/one.flac"), &p("B/one.flac"))
        .await
        .expect("records");
    assert!(ingest.finish_pending().await.expect("finishes").is_empty());
    assert_eq!(ingest.drop_unresolved(i64::MAX).await.expect("drops"), 0);
    assert_eq!(count(&kit, "SELECT count(*) FROM pending_move").await, 1);
    kit.fs.rename("A/one.flac", "B/one.flac");
    let settled = ingest.moved(pending).await.expect("settles");
    assert_eq!(settled.moved[0].id, song.id);
    kit.close().await;
}

#[tokio::test]
async fn an_abandoned_move_drops_its_intent_and_moves_nothing() {
    let (kit, ingest) = rig().await;
    kit.fs.write("A/one.flac", &body("One"), 1_000);
    let song = ingest.ingest(&p("A/one.flac")).await.expect("ingests");
    let pending = ingest
        .begin_move(&p("A/one.flac"), &p("B/one.flac"))
        .await
        .expect("records");
    let settled = ingest.abandon(pending).await.expect("settles");
    assert_eq!(settled.stayed, 1);
    assert!(!settled.kept);
    assert_eq!(
        row_of(&kit, &song.id).await.expect("row").rel_path.as_deref(),
        Some("A/one.flac")
    );
    assert_eq!(count(&kit, "SELECT count(*) FROM pending_move").await, 0);
    kit.close().await;
}

#[tokio::test]
async fn replaced_by_keeps_the_id_and_birth_and_takes_the_new_file() {
    let (kit, ingest) = rig().await;
    kit.fs.write("A/one.mp3", &body("One"), 1_000);
    let song = ingest.ingest(&p("A/one.mp3")).await.expect("ingests");
    let born = row_of(&kit, &song.id).await.expect("row").birth_utc;
    kit.clock.advance(60_000);
    let pending = ingest
        .begin_replace(&p("A/one.mp3"), &p("A/one.flac"))
        .await
        .expect("records");
    kit.fs.write("A/one.flac", &body("One (lossless)"), 3_000);
    kit.fs.remove("A/one.mp3");
    let settled = ingest.replaced_by(pending).await.expect("settles");
    assert_eq!(settled.moved[0].id, song.id);
    let row = row_of(&kit, &song.id).await.expect("row");
    assert_eq!(row.rel_path.as_deref(), Some("A/one.flac"));
    assert_eq!(row.title, "One (lossless)");
    assert_eq!(row.birth_utc, born);
    assert_eq!(count(&kit, "SELECT count(*) FROM song").await, 1);
    assert_eq!(
        count(
            &kit,
            "SELECT count(*) FROM octo_written WHERE rel_path = CAST('A/one.flac' AS BLOB)"
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &kit,
            "SELECT count(*) FROM octo_written WHERE rel_path = CAST('A/one.mp3' AS BLOB)"
        )
        .await,
        0
    );
    kit.close().await;
}

#[tokio::test]
async fn replaced_by_onto_a_row_a_pass_just_inserted_merges_it() {
    let (kit, ingest) = rig().await;
    kit.fs.write("A/one.mp3", &body("One"), 1_000);
    let song = ingest.ingest(&p("A/one.mp3")).await.expect("ingests");
    let pending = ingest
        .begin_replace(&p("A/one.mp3"), &p("A/one.flac"))
        .await
        .expect("records");
    kit.fs.write("A/one.flac", &body("One (lossless)"), 3_000);
    // A pass runs before the old file is removed and indexes the new one as a song of its own.
    kit.whole_pass().await;
    let young_id: String = kit
        .store
        .read(|conn| {
            conn.query_row(
                "SELECT id FROM song WHERE rel_path = CAST('A/one.flac' AS BLOB)",
                [],
                |row| row.get(0),
            )
        })
        .await
        .expect("the pass's row");
    assert_ne!(young_id, song.id);
    kit.fs.remove("A/one.mp3");
    ingest.replaced_by(pending).await.expect("settles");
    let row = row_of(&kit, &young_id).await.expect("the young id resolves");
    assert_eq!(row.sk, row_of(&kit, &song.id).await.expect("row").sk);
    assert_eq!(row.rel_path.as_deref(), Some("A/one.flac"));
    assert_eq!(count(&kit, "SELECT count(*) FROM song").await, 1);
    kit.close().await;
}

#[tokio::test]
async fn put_back_runs_replaced_by_in_reverse() {
    let (kit, ingest) = rig().await;
    kit.fs.write("A/one.mp3", &body("One"), 1_000);
    let song = ingest.ingest(&p("A/one.mp3")).await.expect("ingests");
    let up = ingest
        .begin_replace(&p("A/one.mp3"), &p("A/one.flac"))
        .await
        .expect("records");
    kit.fs.write("A/one.flac", &body("One (lossless)"), 3_000);
    kit.fs.remove("A/one.mp3");
    ingest.replaced_by(up).await.expect("settles");
    let back = ingest
        .begin_replace(&p("A/one.flac"), &p("A/one.mp3"))
        .await
        .expect("records");
    kit.fs.write("A/one.mp3", &body("One"), 1_000);
    kit.fs.remove("A/one.flac");
    let settled = ingest.replaced_by(back).await.expect("settles");
    assert_eq!(settled.moved[0].id, song.id);
    let row = row_of(&kit, &song.id).await.expect("row");
    assert_eq!(row.rel_path.as_deref(), Some("A/one.mp3"));
    assert_eq!(row.title, "One");
    kit.close().await;
}

#[tokio::test]
async fn a_move_onto_a_missing_rows_path_releases_its_claim() {
    let (kit, ingest) = rig().await;
    add_missing(&kit, "0000000000000000000009", "B/one.flac").await;
    kit.fs.write("A/one.flac", &body("One"), 1_000);
    let song = ingest.ingest(&p("A/one.flac")).await.expect("ingests");
    let first = ingest
        .begin_move(&p("A/one.flac"), &p("B/one.flac"))
        .await
        .expect("records");
    kit.fs.rename("A/one.flac", "B/one.flac");
    ingest.moved(first).await.expect("settles");
    let claimed = row_of(&kit, "0000000000000000000009").await.expect("row");
    assert!(claimed.missing);
    assert!(claimed.claim_released);
    assert_eq!(claimed.last_rel_path, "B/one.flac");
    let second = ingest
        .begin_move(&p("B/one.flac"), &p("C/one.flac"))
        .await
        .expect("records");
    kit.fs.rename("B/one.flac", "C/one.flac");
    ingest.moved(second).await.expect("settles");
    kit.fs.write("B/one.flac", &body("Another"), 4_000);
    let another = ingest.ingest(&p("B/one.flac")).await.expect("ingests");
    assert_ne!(
        another.id, "0000000000000000000009",
        "a released claim never revives"
    );
    assert_ne!(another.id, song.id);
    assert!(row_of(&kit, "0000000000000000000009").await.expect("row").missing);
    kit.close().await;
}

#[tokio::test]
async fn removed_marks_the_row_missing_and_restored_revives_it() {
    let (kit, ingest) = rig().await;
    kit.fs.write("A/one.flac", &body("One"), 1_000);
    let song = ingest.ingest(&p("A/one.flac")).await.expect("ingests");
    assert!(matches!(
        ingest.removed(&p("A/one.flac")).await,
        Err(IngestError::StillThere { .. })
    ));
    kit.fs.remove("A/one.flac");
    let gone = ingest
        .removed(&p("A/one.flac"))
        .await
        .expect("marks")
        .expect("a row");
    assert_eq!(gone.rel_path, None);
    let row = row_of(&kit, &song.id).await.expect("row");
    assert!(row.missing);
    assert_eq!(row.last_rel_path, "A/one.flac");
    kit.fs.write("A/one.flac", &body("One"), 1_000);
    let back = ingest.restored(&p("A/one.flac")).await.expect("restores");
    assert_eq!(back.id, song.id);
    let row = row_of(&kit, &song.id).await.expect("row");
    assert!(!row.missing);
    assert_eq!(
        row.taint.as_deref(),
        Some("seen"),
        "the row's taint before removal is kept"
    );
    kit.close().await;
}

#[tokio::test]
async fn purge_deletes_a_missing_row_with_its_aliases() {
    let (kit, ingest) = rig().await;
    kit.fs.write("A/one.flac", &body("One"), 1_000);
    let song = ingest.ingest(&p("A/one.flac")).await.expect("ingests");
    assert!(matches!(
        ingest.purge(&song.id).await,
        Err(IngestError::NotMissing { .. })
    ));
    kit.fs.remove("A/one.flac");
    ingest.removed(&p("A/one.flac")).await.expect("marks");
    let lib_sk = row_of(&kit, &song.id).await.expect("row").sk;
    let sk = lib_sk;
    kit.store
        .write(move |ctx| {
            ctx.execute(
                "INSERT INTO song_alias (id, sk) VALUES ('0000000000000000000008', ?1)",
                [sk],
            )?;
            Ok(())
        })
        .await
        .expect("writes");
    assert!(ingest.purge("0000000000000000000008").await.expect("purges"));
    assert!(row_of(&kit, &song.id).await.is_none());
    assert_eq!(count(&kit, "SELECT count(*) FROM song_alias").await, 0);
    assert!(!ingest.purge(&song.id).await.expect("answers"));
    kit.close().await;
}

#[tokio::test]
async fn begin_refuses_an_occupied_target_and_records_nothing() {
    let (kit, ingest) = rig().await;
    kit.fs.write("A/one.flac", &body("One"), 1_000);
    kit.fs.write("B/two.flac", &body("Two"), 1_000);
    ingest.ingest(&p("A/one.flac")).await.expect("ingests");
    ingest.ingest(&p("B/two.flac")).await.expect("ingests");
    assert!(matches!(
        ingest.begin_move(&p("A/one.flac"), &p("B/two.flac")).await,
        Err(IngestError::Refused(BeginRefused::Occupied))
    ));
    assert!(matches!(
        ingest.begin_replace(&p("A/none.mp3"), &p("A/none.flac")).await,
        Err(IngestError::Refused(BeginRefused::NoRow))
    ));
    assert_eq!(count(&kit, "SELECT count(*) FROM pending_move").await, 0);
    kit.close().await;
}

#[tokio::test]
async fn a_tag_write_keeps_the_taint_and_moves_a_witness_only_for_the_file_the_store_knew() {
    let (kit, ingest) = rig().await;
    kit.fs.write("A/one.flac", &body("One"), 1_000);
    let song = ingest.ingest(&p("A/one.flac")).await.expect("ingests");
    sql(
        &kit,
        "UPDATE song SET taint = NULL, taint_pass = NULL WHERE id = ?1",
        &song.id,
    )
    .await;
    let lib = kit.lib;
    let known = kit.fs.stat_of("A/one.flac");
    kit.store
        .write(move |ctx| {
            meta::set_witnesses(
                ctx,
                lib,
                &WitnessSet::List(vec![meta::Witness {
                    path: LibPath::from_text("A/one.flac"),
                    size: pending_move::stored_size(&known),
                    mtime_ns: known.mtime_ns,
                }]),
            )
            .map_err(|error| StoreError::Refused(error.to_string()))
        })
        .await
        .expect("writes");
    kit.fs.write("A/one.flac", &body("One (tagged)"), 2_000);
    ingest.replaced(&p("A/one.flac"), known).await.expect("re-reads");
    let row = row_of(&kit, &song.id).await.expect("row");
    assert_eq!(row.title, "One (tagged)");
    assert_eq!(row.taint, None, "tag writes never taint");
    let witnesses = kit
        .store
        .read(move |conn| Ok(meta::witnesses(conn, lib)))
        .await
        .expect("reads")
        .expect("parses");
    let Some(WitnessSet::List(list)) = witnesses else {
        panic!("a witness list");
    };
    assert_eq!(list.len(), 1);
    assert_eq!(
        list[0].mtime_ns, 2_000,
        "the witness follows the file the store knew"
    );
    // A second write whose `before` is not the stored stat drops the witness.
    kit.fs.write("A/one.flac", &body("One (tagged twice)"), 3_000);
    ingest.replaced(&p("A/one.flac"), known).await.expect("re-reads");
    let witnesses = kit
        .store
        .read(move |conn| Ok(meta::witnesses(conn, lib)))
        .await
        .expect("reads")
        .expect("parses");
    assert_eq!(witnesses, Some(WitnessSet::List(Vec::new())));
    kit.close().await;
}

#[tokio::test]
async fn moves_replacements_retags_and_revives_record_pairings_under_the_songs_library() {
    let (kit, ingest) = rig().await;
    let lib = kit.lib;
    let at = |from: &str, to: &str| (Some(from.to_owned()), to.to_owned(), lib);
    kit.fs.write("A/one.mp3", &body("One"), 1_000);
    let song = ingest.ingest(&p("A/one.mp3")).await.expect("ingests");
    assert!(
        pairings_of(&kit, &song.id).await.is_empty(),
        "a new song is no pairing"
    );

    let pending = ingest
        .begin_move(&p("A/one.mp3"), &p("B/one.mp3"))
        .await
        .expect("records");
    kit.fs.rename("A/one.mp3", "B/one.mp3");
    ingest.moved(pending).await.expect("settles");
    let mut expected = vec![at("A/one.mp3", "B/one.mp3")];
    assert_eq!(
        pairings_of(&kit, &song.id).await,
        expected,
        "the move is recorded"
    );

    let pending = ingest
        .begin_replace(&p("B/one.mp3"), &p("B/one.flac"))
        .await
        .expect("records");
    kit.fs.write("B/one.flac", &body("One"), 2_000);
    kit.fs.remove("B/one.mp3");
    ingest.replaced_by(pending).await.expect("settles");
    expected.push(at("B/one.mp3", "B/one.flac"));
    assert_eq!(
        pairings_of(&kit, &song.id).await,
        expected,
        "the replacement is recorded"
    );

    let known = kit.fs.stat_of("B/one.flac");
    kit.fs.write("B/one.flac", &body("One"), 3_000);
    ingest.replaced(&p("B/one.flac"), known).await.expect("re-reads");
    assert_eq!(
        pairings_of(&kit, &song.id).await,
        expected,
        "a tag write under the same track PID is not"
    );
    let known = kit.fs.stat_of("B/one.flac");
    kit.fs.write("B/one.flac", &body("One (retitled)"), 4_000);
    ingest.replaced(&p("B/one.flac"), known).await.expect("re-reads");
    expected.push(at("B/one.flac", "B/one.flac"));
    assert_eq!(
        pairings_of(&kit, &song.id).await,
        expected,
        "a tag write that moves the track PID is"
    );

    kit.fs.remove("B/one.flac");
    ingest.removed(&p("B/one.flac")).await.expect("goes missing");
    kit.fs.write("B/one.flac", &body("One (retitled)"), 4_000);
    let back = ingest.restored(&p("B/one.flac")).await.expect("revives");
    assert_eq!(back.id, song.id);
    expected.push(at("B/one.flac", "B/one.flac"));
    assert_eq!(
        pairings_of(&kit, &song.id).await,
        expected,
        "the revive is recorded"
    );
    kit.close().await;
}

#[tokio::test]
async fn new_readers_reach_the_same_ingest_and_its_next_read() {
    let (kit, ingest) = rig().await;
    let handle = ingest.clone();
    assert!(handle.ptr_eq(&ingest), "a clone is the same ingest");
    assert!(!ingest_for(&kit).ptr_eq(&ingest), "another ingest is another one");
    kit.fs.write("A/one.flac", &body("One"), 1_000);
    let song = ingest.ingest(&p("A/one.flac")).await.expect("ingests");
    let mut options = kit.options.clone();
    options.settings.artist_joiner = " + ".to_owned();
    let next = Arc::new(test_kit::readers_for(
        Arc::clone(&kit.extractor),
        &options,
        kit.readers.navidrome_library_id,
    ));
    assert_ne!(
        next.derive_key, kit.readers.derive_key,
        "the joiner is part of the derive key"
    );
    handle.set_readers(Arc::clone(&next));
    kit.fs.write("A/one.flac", &body("One"), 2_000);
    ingest.ingest(&p("A/one.flac")).await.expect("ingests again");
    let id = song.id.clone();
    let key: String = kit
        .store
        .read(move |conn| {
            conn.query_row("SELECT derive_key FROM song WHERE id = ?1", [&id], |row| {
                row.get(0)
            })
        })
        .await
        .expect("reads");
    assert_eq!(
        key, next.derive_key,
        "the next read derives under the new readers"
    );
    kit.close().await;
}
