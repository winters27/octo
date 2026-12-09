//! Merge, split and match plans, and the merge preview's counts over a hidden library.

use std::collections::BTreeMap;

use rusqlite::{Connection, params};
use serde_json::{Value, json};

use super::inspect::{lib_clause, song_by_id};
use super::merge::{
    ArtistRow, MatchPlan, MatchTrack, Plan, artist_by_id, crediting_songs, file_set, fold, name_counts,
    plan_value,
};
use super::run_store::RunKind;
use super::tag_write::TagValues;
use crate::services::own_library::schema::test_db;

fn values(pairs: &[(&str, Value)]) -> TagValues {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_string(), value.clone()))
        .collect()
}

fn db() -> Connection {
    let conn = Connection::open_in_memory().expect("memory db");
    test_db::apply(&conn);
    conn
}

fn library(conn: &Connection, lib: i64, root: &str) {
    conn.execute(
        "INSERT INTO library (lib, name, root, created_utc) VALUES (?1, ?2, ?3, 0)",
        params![lib, format!("Library {lib}"), root.as_bytes()],
    )
    .expect("library");
}

fn artist(conn: &Connection, rk: i64, id: &str, name: &str) {
    conn.execute(
        "INSERT INTO artist (rk, id, name_key, name, created_utc, updated_utc) VALUES (?1, ?2, ?3, ?4, 0, 0)",
        params![rk, id, fold(name), name],
    )
    .expect("artist");
}

fn song(conn: &Connection, sk: i64, lib: i64, rk: i64, role: &str) {
    let path = format!("a/{sk}.flac");
    conn.execute(
        "INSERT INTO song (sk, id, id_source, lib, rel_path, last_rel_path, birth_utc, created_utc, \
         created_source, updated_utc, suffix) VALUES (?1, ?2, 'minted', ?3, ?4, ?4, 0, 0, 'birth', 0, 'flac')",
        params![sk, format!("so-{sk}"), lib, path.as_bytes()],
    )
    .expect("song");
    conn.execute(
        "INSERT INTO song_artist (sk, rk, role, position) VALUES (?1, ?2, ?3, 0)",
        params![sk, rk, role],
    )
    .expect("credit");
}

#[test]
fn a_merge_renames_whole_values_in_every_role_and_keeps_the_rest_in_place() {
    let plan = plan_value(&Plan::Merge {
        from: vec!["Beyonce".into()],
        into: "Beyoncé".into(),
    });
    let current = values(&[
        ("artist", json!(["Jay-Z", "beyonce "])),
        ("composer", json!(["Beyonce", "Beyonce Knowles"])),
        ("albumartist", json!(["Destiny's Child"])),
    ]);
    let set = file_set(RunKind::Merge, &plan, Some(1), &current).expect("a change");
    assert_eq!(set["artist"], json!(["Jay-Z", "Beyoncé"]));
    assert_eq!(
        set["composer"],
        json!(["Beyoncé", "Beyonce Knowles"]),
        "substrings never change"
    );
    assert!(
        set.get("albumartist").is_none(),
        "a role without the name is not written"
    );
}

#[test]
fn a_merge_writes_nothing_to_a_file_that_no_longer_holds_the_name() {
    let plan = plan_value(&Plan::Merge {
        from: vec!["Beyonce".into()],
        into: "Beyoncé".into(),
    });
    let current = values(&[("artist", json!(["Beyoncé"]))]);
    assert_eq!(file_set(RunKind::Merge, &plan, Some(1), &current), None);
}

#[test]
fn a_merge_leaves_one_credit_when_both_names_were_on_the_file() {
    let plan = plan_value(&Plan::Merge {
        from: vec!["Beyonce".into()],
        into: "Beyoncé".into(),
    });
    let current = values(&[("artist", json!(["Beyoncé", "Beyonce"]))]);
    let set = file_set(RunKind::Merge, &plan, Some(1), &current).expect("a change");
    assert_eq!(set["artist"], json!(["Beyoncé"]));
}

#[test]
fn a_split_moves_the_album_artist_only_for_songs_of_whole_albums() {
    let plan = plan_value(&Plan::Split {
        name: "Future".into(),
        album_artist_sks: vec![7],
    });
    let current = values(&[("artist", json!(["Drake"])), ("albumartist", json!(["Drake"]))]);
    let whole = file_set(RunKind::Split, &plan, Some(7), &current).expect("a change");
    assert_eq!(whole["artist"], json!(["Future"]));
    assert_eq!(whole["albumartist"], json!(["Future"]));
    let part = file_set(RunKind::Split, &plan, Some(8), &current).expect("a change");
    assert_eq!(part["artist"], json!(["Future"]));
    assert!(part.get("albumartist").is_none());
}

#[test]
fn a_match_writes_the_release_names_by_disc_and_track() {
    let plan = plan_value(&Plan::Match(MatchPlan {
        release_id: "r1".into(),
        album: "Lemonade".into(),
        album_artist: "Beyoncé".into(),
        year: Some(2016),
        original_date: "2016-04-23".into(),
        label: "Parkwood".into(),
        tracks: vec![
            MatchTrack {
                disc: 1,
                track: 1,
                title: "Pray You Catch Me".into(),
            },
            MatchTrack {
                disc: 2,
                track: 1,
                title: "Formation (video)".into(),
            },
        ],
    }));
    let current = values(&[
        ("album", json!("lemonade")),
        ("disc", json!(2)),
        ("track", json!("1/12")),
        ("year", json!(2016)),
        ("title", json!("Formation")),
    ]);
    let set = file_set(RunKind::Match, &plan, Some(1), &current).expect("a change");
    assert_eq!(set["album"], json!("Lemonade"));
    assert_eq!(set["title"], json!("Formation (video)"));
    assert_eq!(set["albumartist"], json!(["Beyoncé"]));
    assert!(set.get("year").is_none(), "an equal year is not written again");
}

#[test]
fn a_plan_of_another_kind_writes_nothing() {
    let plan = plan_value(&Plan::Merge {
        from: vec!["A".into()],
        into: "B".into(),
    });
    assert_eq!(
        file_set(
            RunKind::Split,
            &plan,
            Some(1),
            &values(&[("artist", json!(["A"]))])
        ),
        None
    );
}

#[test]
fn the_preview_counts_visible_and_hidden_songs_and_the_run_takes_only_the_visible() {
    let conn = db();
    library(&conn, 1, "/music");
    library(&conn, 2, "/members/kim");
    artist(&conn, 10, "ar-beyonce", "Beyonce");
    for sk in 1..=3 {
        song(&conn, sk, 1, 10, "artist");
    }
    song(&conn, 4, 1, 10, "composer");
    for sk in 20..32 {
        song(&conn, sk, 2, 10, "artist");
    }
    let row: ArtistRow = artist_by_id(&conn, "ar-beyonce").expect("read").expect("found");
    let admin_libs = Some(vec![1]);
    let counts = name_counts(&conn, &row, &admin_libs).expect("counts");
    assert_eq!(counts.visible, 4);
    assert_eq!(counts.hidden, 12, "the member's private library counts as hidden");
    let roles: BTreeMap<String, i64> = [("artist".to_string(), 3), ("composer".to_string(), 1)].into();
    assert_eq!(counts.roles, roles);
    let songs = crediting_songs(&conn, &[10], &admin_libs).expect("songs");
    assert_eq!(songs.len(), 4, "the run never touches a hidden library");
    assert!(songs.iter().all(|song| song.lib == 1));
    let every = crediting_songs(&conn, &[10], &None).expect("songs");
    assert_eq!(every.len(), 16);
}

#[test]
fn a_song_outside_the_admins_libraries_is_not_found() {
    let conn = db();
    library(&conn, 1, "/music");
    library(&conn, 2, "/members/kim");
    artist(&conn, 10, "ar-x", "X");
    song(&conn, 5, 2, 10, "artist");
    assert!(song_by_id(&conn, "so-5", &Some(vec![1])).expect("read").is_none());
    assert!(song_by_id(&conn, "so-5", &None).expect("read").is_some());
    assert_eq!(lib_clause("s", &Some(Vec::new())), "0 = 1");
}
