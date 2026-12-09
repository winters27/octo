//! Several tag writes committed through the door as one commit, with the run's own rows inside it.

use std::sync::Arc;

use octo_library::LibPath;
use octo_library::ids::OsRandom;

use super::*;
use crate::services::own_library::test_kit::{Kit, song};

fn p(text: &str) -> LibPath {
    LibPath::from_text(text)
}

fn door(kit: &Kit) -> Ingest {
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

async fn title_of(kit: &Kit, path: &str) -> Option<String> {
    let id = kit.id_at(path).await.expect("a song");
    kit.store
        .read(move |conn| conn.query_row("SELECT title FROM song WHERE id = ?1", [&id], |row| row.get(0)))
        .await
        .expect("reads")
}

async fn probe_exists(kit: &Kit) -> bool {
    kit.store
        .read(|conn| {
            conn.query_row(
                "SELECT count(*) FROM sqlite_schema WHERE name = 'batch_probe'",
                [],
                |row| row.get::<_, i64>(0),
            )
        })
        .await
        .expect("reads")
        > 0
}

/// Three songs on disk and in the library, each then rewritten to a new title; answers each
/// path with its stat before the rewrite.
async fn rewritten(kit: &Kit) -> Vec<(LibPath, FsStat)> {
    for n in 1..=3 {
        kit.fs.put(
            &format!("A/{n:02}.flac"),
            &song(&format!("Song {n}"), "Alpha", "Band", n),
        );
    }
    kit.whole_pass().await;
    let mut items = Vec::new();
    for n in 1..=3 {
        let path = format!("A/{n:02}.flac");
        let before = kit.fs.stat_of(&path);
        kit.fs
            .put(&path, &song(&format!("Song {n} (Live)"), "Alpha", "Band", n));
        items.push((p(&path), before));
    }
    items
}

#[tokio::test]
async fn three_writes_and_the_run_rows_are_one_commit() {
    let kit = Kit::new().await;
    let items = rewritten(&kit).await;
    let ingest = door(&kit);
    let commits = kit.state.get().commits;
    let answers = ingest
        .replaced_batch(
            items,
            Origin::run("run-1"),
            Box::new(|conn: &Connection| {
                conn.execute_batch(
                    "CREATE TABLE batch_probe (n INTEGER); INSERT INTO batch_probe VALUES (1);",
                )
            }),
        )
        .await
        .expect("commits");
    assert!(answers.iter().all(Result::is_ok));
    assert_eq!(kit.state.get().commits, commits + 1, "one commit for the batch");
    assert!(probe_exists(&kit).await, "`also` ran in the commit");
    for n in 1..=3 {
        assert_eq!(
            title_of(&kit, &format!("A/{n:02}.flac")).await,
            Some(format!("Song {n} (Live)"))
        );
    }
    kit.close().await;
}

#[tokio::test]
async fn a_path_with_no_row_answers_alone_and_the_rest_commit() {
    let kit = Kit::new().await;
    let mut items = rewritten(&kit).await;
    // A file placed a moment ago: on disk, no row yet.
    kit.fs.put("A/09.flac", &song("New", "Alpha", "Band", 9));
    items.insert(1, (p("A/09.flac"), kit.fs.stat_of("A/09.flac")));
    let ingest = door(&kit);
    let commits = kit.state.get().commits;
    let answers = ingest
        .replaced_batch(items, Origin::run("run-1"), Box::new(|_: &Connection| Ok(())))
        .await
        .expect("commits");
    assert_eq!(answers.len(), 4);
    assert!(matches!(answers[1], Err(IngestError::NoRow { .. })));
    assert!(answers[0].is_ok() && answers[2].is_ok() && answers[3].is_ok());
    assert_eq!(kit.state.get().commits, commits + 1);
    assert_eq!(
        title_of(&kit, "A/03.flac").await,
        Some("Song 3 (Live)".to_string())
    );
    kit.close().await;
}

#[tokio::test]
async fn a_missed_file_commits_alone_and_one_with_no_row_names_its_folder() {
    let kit = Kit::new().await;
    let items = rewritten(&kit).await;
    kit.fs.put("B/09.flac", &song("New", "Beta", "Band", 9));
    let ingest = door(&kit);
    let misses = vec![items[0].clone(), (p("B/09.flac"), kit.fs.stat_of("B/09.flac"))];
    let folders = ingest.settle_batch_misses(misses, Origin::run("run-1")).await;
    assert_eq!(
        title_of(&kit, "A/01.flac").await,
        Some("Song 1 (Live)".to_string())
    );
    assert_eq!(folders.into_iter().collect::<Vec<_>>(), vec![p("B")]);
    kit.close().await;
}

#[tokio::test]
async fn a_failing_also_rolls_the_whole_commit_back() {
    let kit = Kit::new().await;
    let items = rewritten(&kit).await;
    let ingest = door(&kit);
    let commits = kit.state.get().commits;
    let answer = ingest
        .replaced_batch(
            items,
            Origin::run("run-1"),
            Box::new(|conn: &Connection| {
                conn.execute_batch("CREATE TABLE batch_probe (n INTEGER);")?;
                Err(rusqlite::Error::InvalidQuery)
            }),
        )
        .await;
    assert!(answer.is_err());
    assert_eq!(kit.state.get().commits, commits, "nothing committed");
    assert!(!probe_exists(&kit).await, "the run rows rolled back too");
    assert_eq!(title_of(&kit, "A/01.flac").await, Some("Song 1".to_string()));
    kit.close().await;
}
