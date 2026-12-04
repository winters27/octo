use std::collections::HashSet;

use octo_library::ids::{MAX_REROLLS, OsRandom, ScriptedIds, encode, is_id_shape};

use super::*;
use crate::services::own_library::schema::test_db;

fn bytes(n: u8) -> [u8; 16] {
    let mut bytes = [0u8; 16];
    bytes[15] = n;
    bytes
}

fn id(n: u8) -> String {
    encode(bytes(n))
}

/// Aliases equal to a live id of their kind; always zero.
fn aliases_on_live_ids(conn: &Connection) -> i64 {
    IdKind::ALL
        .iter()
        .map(|kind| {
            test_db::count(
                conn,
                &format!(
                    "SELECT COUNT(*) FROM {} a JOIN {} r ON r.id = a.id",
                    kind.alias_table(),
                    kind.table()
                ),
            )
        })
        .sum()
}

#[test]
fn a_minted_id_is_never_one_already_held() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let song = test_db::add_song(&conn, lib, &id(2), "a.flac");
    assert_eq!(
        add_alias(&conn, IdKind::Song, song, &id(3)).expect("aliases"),
        AliasWrite::Written
    );
    let album = test_db::add_album(&conn, lib, &id(4));
    add_alias(&conn, IdKind::Album, album, &id(5)).expect("aliases");
    let artist = test_db::add_artist(&conn, &id(6), "Artist");
    add_alias(&conn, IdKind::Artist, artist, &id(7)).expect("aliases");
    test_db::add_folder(&conn, lib, &id(8), "Artist");
    let reserved: HashSet<String> = HashSet::from([id(1)]);
    let mut source = ScriptedIds::new((1..=9).map(bytes));
    let minted = mint_song_id(&conn, &|candidate| reserved.contains(candidate), &mut source).expect("mints");
    assert_eq!(minted, id(9));
    assert_eq!(source.remaining(), 0);
}

#[test]
fn a_mint_with_every_draw_taken_says_no_free_id() {
    let conn = test_db::conn();
    let mut source = ScriptedIds::new((0..MAX_REROLLS).map(|_| bytes(1)));
    let result = mint_song_id(&conn, &|_| true, &mut source);
    assert!(matches!(result, Err(LibraryError::NoFreeId)), "{result:?}");
    let minted = mint_song_id(&conn, &|_| false, &mut OsRandom).expect("mints");
    assert!(is_id_shape(&minted));
}

#[test]
fn giving_up_an_id_keeps_it_and_taking_one_removes_its_alias() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let a = test_db::add_song(&conn, lib, &id(10), "a.flac");
    let b = test_db::add_song(&conn, lib, &id(11), "b.flac");
    assert_eq!(
        set_id(&conn, IdKind::Song, a, &id(12)).expect("sets"),
        Some(AliasWrite::Written)
    );
    let found = resolve(&conn, IdKind::Song, &id(10))
        .expect("resolves")
        .expect("found");
    assert_eq!(
        (found.key, found.live_id.as_str(), found.via_alias),
        (a, id(12).as_str(), true)
    );
    assert_eq!(
        set_id(&conn, IdKind::Song, b, &id(10)).expect("sets"),
        Some(AliasWrite::Written)
    );
    let found = resolve(&conn, IdKind::Song, &id(10))
        .expect("resolves")
        .expect("found");
    assert_eq!((found.key, found.via_alias), (b, false));
    let found = resolve(&conn, IdKind::Song, &id(11))
        .expect("resolves")
        .expect("found");
    assert_eq!((found.key, found.via_alias), (b, true));
    assert_eq!(set_id(&conn, IdKind::Song, b, &id(10)).expect("same id"), None);
    assert_eq!(resolve(&conn, IdKind::Song, &id(99)).expect("resolves"), None);
    assert_eq!(aliases_on_live_ids(&conn), 0);
}

#[test]
fn swaps_and_cycles_leave_no_alias_on_a_live_id() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let a = test_db::add_song(&conn, lib, &id(20), "a.flac");
    let b = test_db::add_song(&conn, lib, &id(21), "b.flac");
    let c = test_db::add_song(&conn, lib, &id(22), "c.flac");
    let swapped = assign_ids(&conn, IdKind::Song, &[(a, id(21)), (b, id(20))]).expect("swaps");
    assert!(swapped.iter().all(|(_, write)| *write == AliasWrite::SkippedLive));
    assert_eq!(test_db::count(&conn, "SELECT COUNT(*) FROM song_alias"), 0);
    let cycled = assign_ids(&conn, IdKind::Song, &[(a, id(22)), (b, id(21)), (c, id(20))]).expect("cycles");
    assert_eq!(cycled.len(), 3);
    assert_eq!(test_db::count(&conn, "SELECT COUNT(*) FROM song_alias"), 0);
    assert_eq!(current_id(&conn, IdKind::Song, a).expect("reads"), Some(id(22)));
    assert_eq!(current_id(&conn, IdKind::Song, c).expect("reads"), Some(id(20)));
    // A cycle with a new id: the one id no row holds after is kept as an alias.
    assign_ids(&conn, IdKind::Song, &[(a, id(23)), (b, id(22))]).expect("moves");
    let found = resolve(&conn, IdKind::Song, &id(21))
        .expect("resolves")
        .expect("found");
    assert_eq!((found.key, found.via_alias), (b, true));
    assert_eq!(aliases_on_live_ids(&conn), 0);
}

#[test]
fn an_id_live_on_another_row_is_refused_and_nothing_changes() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let a = test_db::add_song(&conn, lib, &id(30), "a.flac");
    test_db::add_song(&conn, lib, &id(31), "b.flac");
    let taken = id(31);
    let error = set_id(&conn, IdKind::Song, a, &taken).expect_err("refused");
    assert!(matches!(error, LibraryError::IdLiveElsewhere { id: ref held } if *held == taken));
    assert_eq!(current_id(&conn, IdKind::Song, a).expect("reads"), Some(id(30)));
    let error = assign_ids(&conn, IdKind::Song, &[(a, id(32)), (a, id(32))]).expect_err("twice");
    assert!(matches!(error, LibraryError::IdLiveElsewhere { .. }));
}

#[test]
fn merging_repoints_aliases_and_links_with_no_chains() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let from = test_db::add_album(&conn, lib, &id(40));
    let into = test_db::add_album(&conn, lib, &id(41));
    add_alias(&conn, IdKind::Album, from, &id(42)).expect("aliases");
    let song = test_db::add_song(&conn, lib, &id(43), "a.flac");
    conn.execute("UPDATE song SET album_fk = ?1 WHERE sk = ?2", params![from, song])
        .expect("links");
    assert_eq!(
        merge_into(&conn, IdKind::Album, from, into).expect("merges"),
        AliasWrite::Written
    );
    for old in [id(40), id(42)] {
        let found = resolve(&conn, IdKind::Album, &old)
            .expect("resolves")
            .expect("found");
        assert_eq!((found.key, found.via_alias), (into, true));
    }
    let album_fk: i64 = conn
        .query_row("SELECT album_fk FROM song WHERE sk = ?1", [song], |row| {
            row.get(0)
        })
        .expect("reads");
    assert_eq!(album_fk, into);

    let artist_from = test_db::add_artist(&conn, &id(44), "A");
    let artist_into = test_db::add_artist(&conn, &id(45), "A");
    for rk in [artist_from, artist_into] {
        conn.execute(
            "INSERT INTO song_artist (sk, rk, role, position) VALUES (?1, ?2, 'artist', 0)",
            params![song, rk],
        )
        .expect("credits");
    }
    merge_into(&conn, IdKind::Artist, artist_from, artist_into).expect("merges");
    assert_eq!(test_db::count(&conn, "SELECT COUNT(*) FROM song_artist"), 1);
    assert_eq!(aliases_on_live_ids(&conn), 0);
}

#[test]
fn a_missing_row_keeps_its_aliases_until_a_purge() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let song = test_db::add_song(&conn, lib, &id(50), "a.flac");
    add_alias(&conn, IdKind::Song, song, &id(51)).expect("aliases");
    conn.execute(
        "UPDATE song SET rel_path = NULL, missing_since = 5000 WHERE sk = ?1",
        [song],
    )
    .expect("goes missing");
    assert_eq!(test_db::count(&conn, "SELECT COUNT(*) FROM song_alias"), 1);
    assert!(purge(&conn, IdKind::Song, song).expect("purges"));
    assert_eq!(test_db::count(&conn, "SELECT COUNT(*) FROM song_alias"), 0);
    assert!(!purge(&conn, IdKind::Song, song).expect("purges nothing"));
}

#[test]
fn an_alias_is_never_written_for_a_live_or_temporary_id() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let a = test_db::add_song(&conn, lib, &id(60), "a.flac");
    test_db::add_song(&conn, lib, &id(61), "b.flac");
    assert_eq!(
        add_alias(&conn, IdKind::Song, a, &id(61)).expect("checks"),
        AliasWrite::SkippedLive
    );
    assert_eq!(
        add_alias(&conn, IdKind::Song, a, &id(60)).expect("checks"),
        AliasWrite::SkippedLive
    );
    assert_eq!(
        add_alias(&conn, IdKind::Song, a, &temporary_id(a)).expect("checks"),
        AliasWrite::SkippedTemporary
    );
    let error = conn
        .execute(
            "INSERT INTO song_alias (id, sk) VALUES (?1, ?2)",
            params![id(61), a],
        )
        .expect_err("the schema refuses it");
    assert!(error.to_string().contains("live song id"), "{error}");
    // A row taking an id removes the alias even when written without these functions.
    add_alias(&conn, IdKind::Song, a, &id(62)).expect("aliases");
    test_db::add_song(&conn, lib, &id(62), "c.flac");
    assert_eq!(test_db::count(&conn, "SELECT COUNT(*) FROM song_alias"), 0);
}
