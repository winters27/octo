//! Door commits as id units: retags one per commit, an origin per run, trash, purge and a whole
//! folder in one commit.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use octo_library::LibPath;
use octo_library::ids::OsRandom;

use super::*;
use crate::services::own_library::scanner::WindowMark;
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

fn tags(title: &str, album: &str, n: u32) -> String {
    format!("{};albumartist=Crew", song(title, album, "Band", n))
}

async fn merges(kit: &Kit) -> Vec<(String, String)> {
    kit.store
        .read(|conn| {
            conn.prepare("SELECT kind, origin FROM id_merge ORDER BY seq")?
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<_>>()
        })
        .await
        .expect("reads")
}

async fn count(kit: &Kit, sql: &str) -> i64 {
    kit.query(sql, |row| row.get(0)).await
}

/// Retags the file at `path` to `album` and tells the door.
async fn retag(kit: &Kit, ingest: &Ingest, path: &str, title: &str, album: &str, n: u32, origin: &str) {
    let before = kit.fs.stat_of(path);
    kit.fs.put(path, &tags(title, album, n));
    ingest
        .replaced_as(&p(path), before, Origin::run(origin))
        .await
        .expect("the door commits");
}

#[tokio::test]
async fn doors_moving_one_song_each_merge_once_at_the_last() {
    let kit = Kit::new().await;
    for i in 1..=12 {
        kit.fs
            .put(&format!("A/{i:02}.flac"), &tags(&format!("Song {i}"), "Alpha", i));
    }
    kit.whole_pass().await;
    let ingest = door(&kit);
    for i in 1..=12 {
        retag(
            &kit,
            &ingest,
            &format!("A/{i:02}.flac"),
            &format!("Song {i}"),
            "Beta",
            i,
            "run-1",
        )
        .await;
        let merged = merges(&kit).await;
        if i < 12 {
            assert!(merged.is_empty(), "song {i} of 12 merges nothing");
        } else {
            assert_eq!(merged, vec![("album".to_owned(), "run-1".to_owned())]);
        }
    }
    kit.close().await;
}

#[tokio::test]
async fn a_run_after_another_writers_finish_leaves_the_merge_to_scan() {
    let kit = Kit::new().await;
    for i in 1..=12 {
        kit.fs
            .put(&format!("A/{i:02}.flac"), &tags(&format!("Song {i}"), "Alpha", i));
    }
    kit.whole_pass().await;
    let ingest = door(&kit);
    // Run 1 moves 11 songs.
    for i in 1..=11 {
        retag(
            &kit,
            &ingest,
            &format!("A/{i:02}.flac"),
            &format!("Song {i}"),
            "Beta",
            i,
            "run-1",
        )
        .await;
    }
    assert!(merges(&kit).await.is_empty());
    // Picard moves the 12th; the scan finishes the emptying.
    kit.fs.put("A/12.flac", &tags("Song 12", "Beta", 12));
    kit.watcher_pass(&["A"], WindowMark::Closes).await;
    assert_eq!(merges(&kit).await, vec![("album".to_owned(), "scan".to_owned())]);
    kit.close().await;
}

#[tokio::test]
async fn a_merge_belongs_to_the_run_whose_commit_empties_the_album() {
    let kit = Kit::new().await;
    for i in 1..=3 {
        kit.fs
            .put(&format!("A/{i:02}.flac"), &tags(&format!("Song {i}"), "Alpha", i));
    }
    kit.whole_pass().await;
    let ingest = door(&kit);
    for i in 1..=2 {
        retag(
            &kit,
            &ingest,
            &format!("A/{i:02}.flac"),
            &format!("Song {i}"),
            "Beta",
            i,
            "run-1",
        )
        .await;
    }
    assert!(merges(&kit).await.is_empty(), "Alpha still holds a song");
    retag(&kit, &ingest, "A/03.flac", "Song 3", "Beta", 3, "run-2").await;
    assert_eq!(
        merges(&kit).await,
        vec![("album".to_owned(), "run-2".to_owned())],
        "the run whose commit emptied Alpha owns the merge"
    );
    kit.close().await;
}

#[tokio::test]
async fn a_trash_marks_the_row_trashed_and_ends_episodes() {
    let kit = Kit::new().await;
    for i in 1..=3 {
        kit.fs
            .put(&format!("A/{i:02}.flac"), &tags(&format!("Song {i}"), "Alpha", i));
    }
    kit.fs.put("B/01.flac", &tags("Other", "Beta", 1));
    kit.whole_pass().await;
    let ingest = door(&kit);
    retag(&kit, &ingest, "A/01.flac", "Song 1", "Beta", 1, "run-1").await;
    assert_eq!(count(&kit, "SELECT COUNT(*) FROM id_leaving").await, 1);
    for i in 2..=3 {
        let path = format!("A/{i:02}.flac");
        kit.fs.remove(&path);
        ingest.removed(&p(&path)).await.expect("trashed");
    }
    assert_eq!(
        count(&kit, "SELECT COUNT(*) FROM song WHERE missing_kind = 'trashed'").await,
        2
    );
    assert_eq!(
        count(&kit, "SELECT COUNT(*) FROM id_leaving").await,
        0,
        "the trash ended Alpha's episode"
    );
    assert!(merges(&kit).await.is_empty(), "stars stay on Alpha");
    kit.close().await;
}

#[tokio::test]
async fn a_purge_through_the_door_logs_its_ids() {
    let kit = Kit::new().await;
    kit.fs.put("A/01.flac", &tags("Song", "Alpha", 1));
    kit.whole_pass().await;
    let id = kit.id_at("A/01.flac").await.expect("row");
    let ingest = door(&kit);
    kit.fs.remove("A/01.flac");
    ingest.removed(&p("A/01.flac")).await.expect("trashed");
    assert!(ingest.purge(&id).await.expect("purges"));
    assert_eq!(
        kit.query_with(
            "SELECT COUNT(*) FROM purge_log WHERE song_id = ?1 AND cleaned = 0",
            id,
            |row| { row.get::<_, i64>(0) }
        )
        .await,
        1
    );
    kit.close().await;
}

#[tokio::test]
async fn a_folder_change_is_one_commit_and_witnesses_follow() {
    let kit = Kit::new().await;
    for i in 1..=8 {
        kit.fs
            .put(&format!("A/{i:02}.flac"), &tags(&format!("Song {i}"), "Alpha", i));
    }
    kit.whole_pass().await;
    let ingest = door(&kit);
    for i in 1..=8 {
        kit.fs.put(
            &format!("A/{i:02}.flac"),
            &tags(&format!("Song {i}"), "Alpha Deluxe", i),
        );
    }
    let commits = kit.state.get().commits;
    let changed = ingest.folder_changed(&p("A")).await.expect("commits");
    assert_eq!(changed.read, 8);
    assert_eq!(kit.state.get().commits, commits + 1, "one commit for the folder");
    assert_eq!(merges(&kit).await, vec![("album".to_owned(), "octo".to_owned())]);
    let scoped = kit.watcher_pass(&["A"], WindowMark::Closes).await;
    assert_eq!(scoped.proof, "Proven", "the witnesses took the new stats");
    assert_eq!(scoped.read, 0, "nothing left to read");
    kit.close().await;
}

#[tokio::test]
async fn a_folder_change_refreshes_the_folder_row_with_no_song_read() {
    let kit = Kit::new().await;
    kit.fs.put("A/01.flac", &tags("Song", "Alpha", 1));
    kit.whole_pass().await;
    let ingest = door(&kit);
    kit.fs.remove("A/01.flac");
    kit.fs.write("A/cover.jpg", "jpeg", 2_000);
    kit.fs.write("A/01.lrc", "[00:01.00]Song", 2_000);
    kit.fs.write("A/01.txt", "Song", 2_000);
    kit.fs.write("A/notes.md", "not a sidecar", 2_000);
    let changed = ingest.folder_changed(&p("A")).await.expect("commits");
    assert_eq!(changed, FolderChanged::default(), "no song row was re-read");
    let folder: (String, Option<String>) = kit
        .query_with(
            "SELECT images, lyrics FROM folder WHERE rel_path = ?1",
            b"A".to_vec(),
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .await;
    assert_eq!(
        folder,
        (r#"["cover.jpg"]"#.to_owned(), Some(r#"["01"]"#.to_owned())),
        "the image by name, the two sidecars as one stem, the other file left out"
    );
    kit.close().await;
}

#[tokio::test]
async fn a_cover_replaced_through_the_door_moves_the_folder_cover_version() {
    let kit = Kit::new().await;
    kit.fs.put("A/01.flac", &tags("Song", "Alpha", 1));
    kit.fs.write("A/cover.jpg", "jpeg", 2_000);
    kit.whole_pass().await;
    let before: Option<String> = kit
        .query_with(
            "SELECT cover_v FROM folder WHERE rel_path = ?1",
            b"A".to_vec(),
            |row| row.get(0),
        )
        .await;
    assert!(before.is_some(), "the pass versioned the sidecar");
    let ingest = door(&kit);
    kit.fs.write("A/cover.jpg", "a larger jpeg", 3_000);
    ingest.folder_changed(&p("A")).await.expect("commits");
    let after: Option<String> = kit
        .query_with(
            "SELECT cover_v FROM folder WHERE rel_path = ?1",
            b"A".to_vec(),
            |row| row.get(0),
        )
        .await;
    assert!(after.is_some());
    assert_ne!(after, before, "the new cover's version, before the next pass");
    kit.close().await;
}

#[tokio::test]
async fn every_commit_wakes_the_hook() {
    let kit = Kit::new().await;
    let woken = Arc::new(AtomicUsize::new(0));
    let ingest = door(&kit);
    let hook: Arc<dyn Fn() + Send + Sync> = {
        let woken = Arc::clone(&woken);
        Arc::new(move || {
            woken.fetch_add(1, Ordering::SeqCst);
        })
    };
    ingest.set_after_commit(Arc::clone(&hook));
    kit.scanner.set_after_commit(hook);
    kit.fs.put("A/01.flac", &tags("Song", "Alpha", 1));
    kit.whole_pass().await;
    let after_pass = woken.load(Ordering::SeqCst);
    assert!(
        after_pass >= 3,
        "begin, the batch's two commits and the reconcile: {after_pass}"
    );
    ingest.ingest(&p("A/01.flac")).await.expect("ingests");
    assert_eq!(woken.load(Ordering::SeqCst), after_pass + 1);
    kit.close().await;
}
