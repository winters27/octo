use octo_library::LibPath;

use super::*;
use crate::services::own_library::test_kit::{Kit, KitOptions, song};

#[tokio::test]
async fn album_dates_are_set_once_and_a_song_leaving_keeps_them() {
    let kit = Kit::with(KitOptions {
        birth_times: true,
        ..KitOptions::default()
    })
    .await;
    kit.fs.write("A/1.flac", &song("One", "Al", "Ar", 1), 10);
    kit.fs.write("A/2.flac", &song("Two", "Al", "Ar", 2), 11);
    kit.whole_pass().await;
    let before: (i64, Option<i64>) = kit
        .query("SELECT created_utc, birth_utc FROM album", |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .await;
    kit.fs.remove("A/1.flac");
    kit.clock.advance(60_000);
    kit.whole_pass().await;
    let after: (i64, Option<i64>) = kit
        .query("SELECT created_utc, birth_utc FROM album", |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .await;
    assert_eq!(before, after, "deleting the oldest song keeps the album's dates");
    kit.close().await;
}

#[tokio::test]
async fn a_song_moving_to_a_new_album_carries_its_dates_and_records_the_move() {
    let kit = Kit::new().await;
    kit.fs.write("A/1.flac", &song("One", "Old Name", "Ar", 1), 10);
    kit.whole_pass().await;
    let (old_id, created): (String, i64) = kit
        .query("SELECT id, created_utc FROM album", |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .await;
    kit.clock.advance(3_600_000);
    kit.fs.write("A/1.flac", &song("One", "New Name", "Ar", 1), 20);
    kit.whole_pass().await;
    let (to_id, moved_created): (String, i64) = kit
        .query(
            "SELECT to_id, created_utc FROM album_moved WHERE from_id = (
                 SELECT id FROM album WHERE missing_since IS NOT NULL)",
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .await;
    assert_ne!(to_id, old_id);
    assert_eq!(moved_created, created);
    let new_created: i64 = kit
        .query_with("SELECT created_utc FROM album WHERE id = ?1", to_id, |row| {
            row.get(0)
        })
        .await;
    assert_eq!(new_created, created, "the new album carries the old album's date");
    kit.close().await;
}

#[tokio::test]
async fn revive_candidate_takes_the_latest_gone_and_skips_released_claims() {
    let kit = Kit::new().await;
    let lib = kit.lib;
    let (a, b, c) = kit
        .store
        .write(move |ctx| {
            let conn: &rusqlite::Connection = ctx;
            let a = schema_song(conn, lib, "A", "x.flac", 100);
            let b = schema_song(conn, lib, "B", "x.flac", 300);
            let c = schema_song(conn, lib, "C", "x.flac", 300);
            Ok((a, b, c))
        })
        .await
        .unwrap();
    let path = LibPath::from_text("x.flac");
    let found = kit
        .store
        .read(move |conn| Ok(revive_candidate(conn, lib, &path).unwrap()))
        .await
        .unwrap();
    assert_eq!(found, Some(b), "latest gone first, then the lowest key");
    let _ = (a, c);
    kit.store
        .write(move |ctx| {
            ctx.execute("UPDATE song SET claim_released = 1 WHERE sk = ?1", [b])?;
            Ok(())
        })
        .await
        .unwrap();
    let path = LibPath::from_text("x.flac");
    let found = kit
        .store
        .read(move |conn| Ok(revive_candidate(conn, lib, &path).unwrap()))
        .await
        .unwrap();
    assert_eq!(found, Some(c), "a released claim is skipped");
    kit.close().await;
}

/// The unchecked `pairing` rows: library, from path, to path, oldest first.
async fn pairings(kit: &Kit) -> Vec<(i64, Option<Vec<u8>>, Vec<u8>)> {
    kit.store
        .read(|conn| {
            let mut statement = conn
                .prepare("SELECT lib, from_path, to_path FROM pairing WHERE outcome IS NULL ORDER BY pk")?;
            let rows = statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn a_revive_and_a_retag_in_place_record_pairings_under_the_songs_library() {
    let kit = Kit::new().await;
    for n in 0..10u32 {
        kit.fs.put(
            &format!("A/{n}.flac"),
            &song(&format!("Song {n}"), "Al", "Ar", n + 1),
        );
    }
    kit.whole_pass().await;
    assert!(pairings(&kit).await.is_empty());
    kit.fs.remove("A/0.flac");
    kit.whole_pass().await;
    assert_eq!(kit.missing_ids().await.len(), 1);
    kit.fs.put("A/0.flac", &song("Song 0", "Al", "Ar", 1));
    kit.whole_pass().await;
    let at = |path: &str| (kit.lib, Some(path.as_bytes().to_vec()), path.as_bytes().to_vec());
    assert_eq!(
        pairings(&kit).await,
        vec![at("A/0.flac")],
        "the revive is recorded"
    );
    kit.fs.put("A/1.flac", &song("Retitled", "Al", "Ar", 2));
    kit.whole_pass().await;
    assert_eq!(
        pairings(&kit).await,
        vec![at("A/0.flac"), at("A/1.flac")],
        "a retag that moves the track PID is recorded"
    );
    kit.fs.put("A/2.flac", &song("Song 2", "Al", "Ar", 3));
    kit.whole_pass().await;
    assert_eq!(
        pairings(&kit).await.len(),
        2,
        "a rewrite with the same track PID is not"
    );
    kit.close().await;
}

#[tokio::test]
async fn record_pairing_for_a_gone_song_writes_nothing() {
    let kit = Kit::new().await;
    let refused = kit
        .store
        .write(move |ctx| {
            let conn: &rusqlite::Connection = ctx;
            Ok(matches!(
                record_pairing(conn, 9_999, None, &LibPath::from_text("x.flac"), "gone", 1, 1),
                Err(LibraryError::Changed)
            ))
        })
        .await
        .unwrap();
    assert!(refused);
    assert!(pairings(&kit).await.is_empty());
    kit.close().await;
}

#[tokio::test]
async fn record_pairing_writes_nothing_while_pairing_is_off() {
    let kit = Kit::new().await;
    let lib = kit.lib;
    let written = kit
        .store
        .write(move |ctx| {
            let conn: &rusqlite::Connection = ctx;
            let sk = schema_song(conn, lib, "A", "x.flac", 100);
            meta::set_pairing_followed(conn, false)?;
            for pass in 1..=50 {
                let to = LibPath::from_text(&format!("{pass}.flac"));
                record_pairing(conn, sk, None, &to, "A", pass, pass).unwrap();
            }
            let gone = record_pairing(conn, 9_999, None, &LibPath::from_text("x.flac"), "gone", 1, 1);
            meta::set_pairing_followed(conn, true)?;
            record_pairing(conn, sk, None, &LibPath::from_text("back.flac"), "A", 51, 51).unwrap();
            Ok(matches!(gone, Err(LibraryError::Changed)))
        })
        .await
        .unwrap();
    assert!(written, "a gone song is still refused while pairing is off");
    assert_eq!(
        pairings(&kit).await.len(),
        1,
        "fifty changes while off wrote no row"
    );
    kit.close().await;
}

fn schema_song(conn: &rusqlite::Connection, lib: i64, id: &str, path: &str, missing_since: i64) -> i64 {
    conn.execute(
        "INSERT INTO song (id, id_source, lib, last_rel_path, missing_since, birth_utc,
             created_utc, created_source, updated_utc)
         VALUES (?1, 'minted', ?2, ?3, ?4, 1000, 1000, 'first-sight', 1000)",
        rusqlite::params![id, lib, path.as_bytes(), missing_since],
    )
    .unwrap();
    conn.last_insert_rowid()
}
