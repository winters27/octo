//! Known replacements through the running library: a better copy with another name keeps its
//! song's id across a pass, a promote from two member libraries keeps the older song's id and
//! merges the other into it, and a replacement at the same path records nothing.

use std::path::{Path, PathBuf};

use rusqlite::params;

use super::service_kit::{MUSIC, ServiceKit, Setup};
use super::*;
use crate::services::own_library::id_authority::{self, IdKind};
use crate::services::own_library::kinds::PassKind;
use crate::services::own_library::scanner::{AcceptMode, PassRequest};
use crate::services::own_library::test_kit::song;

fn whole() -> PassRequest {
    PassRequest::Whole {
        full: false,
        accept: AcceptMode::No,
    }
}

async fn open_intents(kit: &ServiceKit) -> i64 {
    kit.store()
        .read(|conn| conn.query_row("SELECT count(*) FROM pending_move", [], |row| row.get(0)))
        .await
        .expect("the intents count")
}

#[tokio::test]
async fn a_better_copy_with_another_name_keeps_the_songs_id_across_a_pass() {
    let kit = ServiceKit::start(Setup::default()).await;
    let fs = kit.fs(MUSIC);
    fs.put("A/s.mp3", &song("Song", "Album", "Artist", 1));
    kit.apply().await;
    kit.wholes(1).await;
    let before = kit.ids().await;
    assert_eq!(before.len(), 1);
    let id = before[0].0.clone();

    let begun = kit
        .service
        .begin(&[PathBuf::from("/music/A/s.mp3")], Path::new("/music/A/s.flac"))
        .await
        .expect("the replacement is recorded");
    fs.remove("A/s.mp3");
    fs.put("A/s.flac", &song("Song (Remastered)", "Album", "Artist", 1));
    kit.run_whole(whole()).await;
    assert_eq!(
        kit.ids().await,
        before,
        "a pass before the settle leaves the held song as it was and mints nothing"
    );

    begun.landed().await;
    assert_eq!(kit.ids().await, vec![(id.clone(), Some("A/s.flac".to_owned()))]);
    assert_eq!(open_intents(&kit).await, 0);
    kit.run_whole(whole()).await;
    assert_eq!(kit.ids().await, vec![(id, Some("A/s.flac".to_owned()))]);
    kit.stop().await;
}

#[tokio::test]
async fn a_replacement_at_the_same_path_records_nothing() {
    let kit = ServiceKit::start(Setup::default()).await;
    kit.fs(MUSIC).put("A/s.flac", &song("Song", "Album", "Artist", 1));
    kit.apply().await;
    kit.wholes(1).await;

    let commits = kit.service.total_commits();
    assert!(
        kit.service
            .begin(&[PathBuf::from("/music/A/s.flac")], Path::new("/music/A/s.flac"))
            .await
            .is_none()
    );
    assert_eq!(
        kit.service.total_commits(),
        commits,
        "a replacement at the same path writes nothing to the library"
    );
    assert!(
        kit.service
            .begin(
                &[PathBuf::from("/elsewhere/s.flac")],
                Path::new("/music/A/t.flac")
            )
            .await
            .is_none(),
        "a path under no library is no song"
    );
    assert!(
        kit.service
            .begin(
                &[PathBuf::from("/music/A/s.flac")],
                Path::new("/elsewhere/t.flac")
            )
            .await
            .is_none(),
        "no library holds the new path"
    );
    assert_eq!(open_intents(&kit).await, 0);
    kit.stop().await;
}

async fn add_member_library(kit: &ServiceKit, lib: i64, root: &str) {
    let root = root.to_owned();
    kit.store()
        .write(move |tx| {
            tx.execute(
                "INSERT INTO library (lib, navidrome_library_id, navidrome_prefix, name, root, created_utc)
                 VALUES (?1, ?1, x'', ?2, ?3, 0)",
                params![lib, format!("member {lib}"), root.as_bytes()],
            )?;
            Ok(())
        })
        .await
        .expect("the member library row");
}

async fn member_whole(kit: &ServiceKit, lib: i64) {
    kit.service
        .member_state(lib)
        .expect("the member library runs")
        .wait_for(|state| {
            state
                .last_pass
                .as_ref()
                .is_some_and(|pass| pass.kind == PassKind::Whole)
        })
        .await;
}

/// The present songs of `lib`: key and id, in key order.
async fn songs_of(kit: &ServiceKit, lib: i64) -> Vec<(i64, String)> {
    kit.store()
        .read(move |conn| {
            let mut statement =
                conn.prepare("SELECT sk, id FROM song WHERE lib = ?1 AND rel_path IS NOT NULL ORDER BY sk")?;
            statement
                .query_map([lib], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect()
        })
        .await
        .expect("the songs read")
}

#[tokio::test]
async fn a_promote_from_two_member_libraries_keeps_the_older_songs_id_and_merges_the_other() {
    let kit = ServiceKit::start(Setup::default()).await;
    kit.fs(MUSIC)
        .put("Other/o.flac", &song("Other", "Album", "Artist", 1));
    kit.apply().await;
    kit.wholes(1).await;
    assert_eq!(kit.main_row().await.lib, 1);
    for (lib, root) in [(2, "/members/alex"), (3, "/members/sam")] {
        kit.fs(root).put("A/s.mp3", &song("Song", "Album", "Artist", 1));
        add_member_library(&kit, lib, root).await;
    }
    kit.service.sync_secondary_libraries().await;
    member_whole(&kit, 2).await;
    member_whole(&kit, 3).await;
    let (alex, sam) = (songs_of(&kit, 2).await, songs_of(&kit, 3).await);
    assert_eq!((alex.len(), sam.len()), (1, 1));
    // Every row was made at the kit's one clock time, so the oldest is the smallest key.
    let (kept, merged) = if alex[0].0 < sam[0].0 {
        (alex[0].clone(), sam[0].clone())
    } else {
        (sam[0].clone(), alex[0].clone())
    };

    let begun = kit
        .service
        .begin(
            &[
                PathBuf::from("/members/alex/A/s.mp3"),
                PathBuf::from("/members/sam/A/s.mp3"),
            ],
            Path::new("/music/A/s.flac"),
        )
        .await
        .expect("one replacement for both members");
    kit.fs(MUSIC).put("A/s.flac", &song("Song", "Album", "Artist", 1));
    kit.fs("/members/alex").remove("A/s.mp3");
    kit.fs("/members/sam").remove("A/s.mp3");
    begun.landed().await;

    let shared: Vec<(i64, String)> = songs_of(&kit, 1)
        .await
        .into_iter()
        .filter(|(sk, _)| *sk == kept.0)
        .collect();
    assert_eq!(
        shared,
        vec![kept.clone()],
        "the older song moved into the shared library with its id"
    );
    let (kept_sk, merged_id) = (kept.0, merged.1.clone());
    let (path, resolved, merges) = kit
        .store()
        .read(move |conn| {
            let path: Option<Vec<u8>> =
                conn.query_row("SELECT rel_path FROM song WHERE sk = ?1", [kept_sk], |row| {
                    row.get(0)
                })?;
            let resolved = id_authority::resolve(conn, IdKind::Song, &merged_id)?.map(|found| found.key);
            let merges: i64 = conn.query_row(
                "SELECT count(*) FROM id_merge WHERE kind = 'song' AND old_id = ?1",
                [&merged_id],
                |row| row.get(0),
            )?;
            Ok((path, resolved, merges))
        })
        .await
        .expect("the settle read");
    assert_eq!(path.as_deref(), Some(&b"A/s.flac"[..]));
    assert_eq!(
        resolved,
        Some(kept.0),
        "the other member's id leads to the kept song"
    );
    assert_eq!(merges, 1);
    assert!(songs_of(&kit, 2).await.is_empty() && songs_of(&kit, 3).await.is_empty());
    assert_eq!(open_intents(&kit).await, 0);
    kit.stop().await;
}

#[tokio::test]
async fn total_commits_counts_every_member_librarys_commits() {
    let kit = ServiceKit::start(Setup::default()).await;
    kit.fs(MUSIC).put("A/a.flac", &song("Main", "Album", "Artist", 1));
    kit.apply().await;
    kit.wholes(1).await;
    assert_eq!(
        kit.service.total_commits(),
        kit.service.state().get().commits,
        "no member library yet"
    );
    let before = kit.service.total_commits();

    kit.fs("/members/alex")
        .put("B/m.flac", &song("Member", "Tapes", "Alex", 1));
    add_member_library(&kit, 2, "/members/alex").await;
    kit.service.sync_secondary_libraries().await;
    member_whole(&kit, 2).await;

    let member = kit
        .service
        .member_state(2)
        .expect("the member library runs")
        .get()
        .commits;
    assert!(member > 0, "the member's pass committed");
    assert_eq!(
        kit.service.total_commits(),
        kit.service.state().get().commits + member
    );
    assert!(kit.service.total_commits() > before);
}
