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
    // Looked up by the old id: in Octo mode the emptied old album merges into the new one at
    // the pass's end, so no missing album row is left to name it.
    let (to_id, moved_created): (String, i64) = kit
        .query_with(
            "SELECT to_id, created_utc FROM album_moved WHERE from_id = ?1",
            old_id.clone(),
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

#[tokio::test]
async fn a_listed_folder_records_its_lyrics_and_a_cleared_record_is_filled_again() {
    let kit = Kit::new().await;
    kit.fs.write("A/1.flac", &song("One", "Al", "Ar", 1), 10);
    kit.fs.write("A/1.lrc", "[00:01.00]One", 10);
    kit.fs.write("B/2.flac", &song("Two", "Bl", "Ar", 1), 10);
    kit.whole_pass().await;
    let lyrics_of = |dir: &'static [u8]| {
        kit.query_with(
            "SELECT lyrics FROM folder WHERE rel_path = ?1",
            dir.to_vec(),
            |row| row.get::<_, Option<String>>(0),
        )
    };
    assert_eq!(lyrics_of(b"A").await.as_deref(), Some(r#"["1"]"#));
    assert_eq!(
        lyrics_of(b"B").await.as_deref(),
        Some("[]"),
        "listed with none: known empty"
    );
    kit.store
        .write(|tx| {
            tx.execute("UPDATE folder SET lyrics = NULL", [])?;
            Ok(())
        })
        .await
        .expect("cleared");
    kit.whole_pass().await;
    assert_eq!(
        lyrics_of(b"A").await.as_deref(),
        Some(r#"["1"]"#),
        "a NULL record is filled by the next listing though nothing on disk changed"
    );
    kit.close().await;
}

#[tokio::test]
async fn a_songs_cover_version_follows_its_picture_and_not_its_tags() {
    let kit = Kit::new().await;
    let body = |title: &str, picture: &str| format!("{};pic={picture}", song(title, "Al", "Ar", 1));
    let cover = || {
        kit.query_with(
            "SELECT cover_v FROM song WHERE rel_path = ?1",
            b"A/1.flac".to_vec(),
            |row| row.get::<_, Option<String>>(0),
        )
    };
    kit.fs.write("A/1.flac", &body("One", "front-1"), 10);
    kit.whole_pass().await;
    let first = cover().await;
    assert_eq!(
        first,
        cover_v::embedded(&[cover_v::PictureMark::of(b"front-1")]),
        "its one picture's marks"
    );
    kit.fs.write("A/1.flac", &body("One (Live)", "front-1"), 20);
    kit.whole_pass().await;
    assert_eq!(cover().await, first, "a title edit keeps the version");
    kit.fs.write("A/1.flac", &body("One (Live)", "front-2"), 30);
    kit.whole_pass().await;
    let second = cover().await;
    assert!(second.is_some());
    assert_ne!(second, first, "a new picture, a new version");
    kit.fs.write("A/1.flac", &body("One (Live)", "unmarked"), 40);
    kit.whole_pass().await;
    let (size, mtime_ns): (i64, i64) = kit
        .query_with(
            "SELECT size, mtime_ns FROM song WHERE rel_path = ?1",
            b"A/1.flac".to_vec(),
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .await;
    assert_eq!(
        cover().await,
        Some(cover_v::whole_file(
            u64::try_from(size).expect("a size"),
            mtime_ns
        )),
        "a picture the reader did not mark: the file's own size and time"
    );
    kit.fs.write("A/1.flac", &song("One (Live)", "Al", "Ar", 1), 50);
    kit.whole_pass().await;
    assert_eq!(cover().await, None, "no picture and no folder image: no version");
    kit.close().await;
}

#[tokio::test]
async fn of_two_images_whose_names_differ_only_in_case_the_first_listed_is_the_sidecar() {
    let kit = Kit::new().await;
    kit.fs.write("A/1.flac", &song("One", "Al", "Ar", 1), 10);
    kit.fs.write("A/Cover.jpg", "jpeg-upper", 20);
    kit.fs.write("A/cover.jpg", "jpeg-lower-and-longer", 30);
    kit.whole_pass().await;
    let folder = || {
        kit.query_with(
            "SELECT cover_v FROM folder WHERE rel_path = ?1",
            b"A".to_vec(),
            |row| row.get::<_, Option<String>>(0),
        )
    };
    let upper = kit.fs.stat_of("A/Cover.jpg");
    let shown = cover_v::sidecar("Cover.jpg", upper.size, upper.mtime_ns);
    assert_eq!(
        folder().await.as_deref(),
        Some(shown.as_str()),
        "the name listed first wins a tie, as the cover server's stable sort picks it"
    );
    kit.fs.write("A/cover.jpg", "jpeg-lower-changed-again", 40);
    kit.whole_pass().await;
    assert_eq!(
        folder().await.as_deref(),
        Some(shown.as_str()),
        "a change to the image the server does not show keeps the version"
    );
    kit.fs.write("A/Cover.jpg", "jpeg-upper-new", 50);
    kit.whole_pass().await;
    let upper = kit.fs.stat_of("A/Cover.jpg");
    assert_eq!(
        folder().await,
        Some(cover_v::sidecar("Cover.jpg", upper.size, upper.mtime_ns)),
        "a new shown image, a new version"
    );
    kit.close().await;
}

#[tokio::test]
async fn an_album_version_follows_its_sidecar_and_its_pictures_but_not_their_tags() {
    let kit = Kit::new().await;
    kit.fs.write("A/1.flac", &song("One", "Al", "Ar", 1), 10);
    kit.fs.write("A/2.flac", &song("Two", "Al", "Ar", 2), 10);
    kit.fs.write("A/cover.jpg", "jpeg-a", 10);
    kit.fs.write(
        "B/1.flac",
        &format!("{};pic=front-b", song("Uno", "Bl", "Ar", 1)),
        10,
    );
    kit.whole_pass().await;
    let folder_of = |dir: &'static [u8]| {
        kit.query_with(
            "SELECT cover_v FROM folder WHERE rel_path = ?1",
            dir.to_vec(),
            |row| row.get::<_, Option<String>>(0),
        )
    };
    let song_of = |path: &'static [u8]| {
        kit.query_with(
            "SELECT cover_v FROM song WHERE rel_path = ?1",
            path.to_vec(),
            |row| row.get::<_, Option<String>>(0),
        )
    };
    let album_of = |path: &'static [u8]| {
        kit.query_with(
            "SELECT a.cover_v FROM album a JOIN song s ON s.album_fk = a.ak WHERE s.rel_path = ?1",
            path.to_vec(),
            |row| row.get::<_, Option<String>>(0),
        )
    };
    let a = folder_of(b"A")
        .await
        .expect("a folder with an image has a version");
    assert_eq!(
        song_of(b"A/1.flac").await.as_deref(),
        Some(a.as_str()),
        "a song without a picture shows its folder's"
    );
    assert_eq!(folder_of(b"B").await, None, "no image, no sidecar version");
    let album_a = album_of(b"A/1.flac")
        .await
        .expect("an album with a sidecar has a version");
    assert_eq!(Some(album_a.clone()), cover_v::album([a.as_str()]));
    let embedded_b = cover_v::embedded(&[cover_v::PictureMark::of(b"front-b")]).expect("a picture");
    let album_b = album_of(b"B/1.flac")
        .await
        .expect("an album of embedded pictures has a version");
    assert_eq!(Some(album_b.clone()), cover_v::album([embedded_b.as_str()]));

    let reads = kit.extractor.reads();
    kit.fs.write("A/folder.jpg", "jpeg-other", 20);
    kit.whole_pass().await;
    assert_eq!(
        folder_of(b"A").await.as_deref(),
        Some(a.as_str()),
        "cover.jpg still ranks first"
    );
    kit.fs.write("A/cover.jpg", "jpeg-a2", 30);
    kit.whole_pass().await;
    let a2 = folder_of(b"A").await.expect("still an image");
    assert_ne!(a2, a, "a new cover.jpg, a new sidecar version");
    assert_eq!(song_of(b"A/2.flac").await.as_deref(), Some(a2.as_str()));
    assert_eq!(album_of(b"A/1.flac").await, cover_v::album([a2.as_str()]));
    assert_eq!(kit.extractor.reads(), reads, "a sidecar change reads no song");

    kit.fs.write(
        "B/1.flac",
        &format!("{};pic=front-b", song("Uno (Live)", "Bl", "Ar", 1)),
        40,
    );
    kit.whole_pass().await;
    assert_eq!(
        album_of(b"B/1.flac").await.as_deref(),
        Some(album_b.as_str()),
        "a title edit keeps it"
    );
    kit.fs.write(
        "B/1.flac",
        &format!("{};pic=front-b2", song("Uno (Live)", "Bl", "Ar", 1)),
        50,
    );
    kit.whole_pass().await;
    assert_ne!(
        album_of(b"B/1.flac").await.as_deref(),
        Some(album_b.as_str()),
        "a new picture changes it"
    );
    kit.close().await;
}

#[tokio::test]
async fn versions_an_older_store_left_empty_are_filled_by_the_next_pass_without_a_read() {
    let kit = Kit::new().await;
    kit.fs.write(
        "A/1.flac",
        &format!("{};pic=front-1", song("One", "Al", "Ar", 1)),
        10,
    );
    kit.fs.write("A/2.flac", &song("Two", "Al", "Ar", 2), 10);
    kit.fs.write("A/cover.jpg", "jpeg-a", 10);
    kit.whole_pass().await;
    let version_of = |sql: &'static str, key: &'static [u8]| {
        kit.query_with(sql, key.to_vec(), |row| row.get::<_, Option<String>>(0))
    };
    let song_sql = "SELECT cover_v FROM song WHERE rel_path = ?1";
    let sidecar = version_of("SELECT cover_v FROM folder WHERE rel_path = ?1", b"A")
        .await
        .expect("a sidecar version");
    kit.store
        .write(|tx| {
            tx.execute_batch(
                "UPDATE song SET cover_v = NULL; UPDATE album SET cover_v = NULL; UPDATE folder SET cover_v = NULL;",
            )?;
            Ok(())
        })
        .await
        .expect("emptied as a store from before the column");
    let reads = kit.extractor.reads();
    kit.whole_pass().await;
    assert_eq!(kit.extractor.reads(), reads, "no file is read again");
    assert_eq!(
        version_of(song_sql, b"A/2.flac").await.as_deref(),
        Some(sidecar.as_str())
    );
    let (size, mtime_ns): (i64, i64) = kit
        .query_with(
            "SELECT size, mtime_ns FROM song WHERE rel_path = ?1",
            b"A/1.flac".to_vec(),
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .await;
    let whole = cover_v::whole_file(u64::try_from(size).expect("a size"), mtime_ns);
    assert_eq!(
        version_of(song_sql, b"A/1.flac").await.as_deref(),
        Some(whole.as_str()),
        "a song with a picture is versioned from its stored stat until its file is read again"
    );
    assert_eq!(
        version_of(
            "SELECT a.cover_v FROM album a JOIN song s ON s.album_fk = a.ak WHERE s.rel_path = ?1",
            b"A/1.flac",
        )
        .await,
        cover_v::album([sidecar.as_str(), whole.as_str()]),
        "the album is versioned again from its filled parts"
    );
    kit.close().await;
}
