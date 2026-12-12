//! The rule fields and the offset Navidrome's `.nsp` files use, through the rules compiler and the
//! smart playlist read over a small library.

use serde_json::json;

use crate::services::accounts::{CreateUserInput, UserRoles};
use crate::services::manage::rules_sql::{ListKind, PlaylistBindings, SqlScope};
use crate::services::manage::smart::{SmartRead, matching_ids};
use crate::services::manage::test_lib::{
    CREATED_MS, NOW_MS, OWNER, TestLib, TestSong, ann, compile_for, rules,
};
use crate::services::user_data::ItemType;

async fn library() -> TestLib {
    let lib = TestLib::new().await;
    lib.add_album(1, "al-1", "Blue", "Ann Band", 2001, CREATED_MS, 100.0)
        .await;
    lib.add_album(2, "al-2", "Red", "Zed", 1999, CREATED_MS, 50.0)
        .await;
    lib.add_artist(1, "ar-1", "Johann Bach", CREATED_MS).await;
    lib.add_artist(2, "ar-2", "Clara Schumann", CREATED_MS).await;
    lib.add_songs(vec![
        TestSong {
            album_fk: Some(1),
            album_id: "al-1".into(),
            artist_id: "ar-1".into(),
            path: "Rock/one.flac".into(),
            ..TestSong::new("s1", "One")
        },
        TestSong {
            album_fk: Some(2),
            album_id: "al-2".into(),
            artist_id: "ar-2".into(),
            path: "Jazz/two.flac".into(),
            ..TestSong::new("s2", "Two")
        },
        TestSong {
            album_fk: Some(2),
            album_id: "al-2".into(),
            path: "Jazz/three.flac".into(),
            ..TestSong::new("s3", "Three")
        },
    ])
    .await;
    lib.library
        .write(|tx| {
            tx.execute_batch(
                "UPDATE song SET original_year = 1970, release_date = '2001-05', size = 1000, codec = 'FLAC',
                     sort_title = 'One, The', mbz_album_id = 'mb-al-1', rg_track_gain = -6.5,
                     updated_utc = 1767139200000, catalog_num = 'CAT-1', disc_subtitle = 'Live'
                 WHERE id = 's1';
                 UPDATE song SET original_year = 1999, release_date = '1999', size = 5000, codec = 'MP3',
                     rg_track_gain = 0.0, lib = 2
                 WHERE id = 's2';
                 UPDATE album SET song_count = 2, size = 9000 WHERE ak = 2;
                 UPDATE album SET song_count = 1, size = 1000 WHERE ak = 1;",
            )?;
            Ok(())
        })
        .await
        .expect("facts");
    lib.link_artist("s1", 1, "composer").await;
    lib.link_artist("s2", 2, "composer").await;
    lib.link_artist("s2", 1, "performer").await;
    lib
}

async fn ids(lib: &TestLib, value: serde_json::Value) -> Vec<String> {
    let compiled = compile_for(
        ListKind::Song,
        &rules(value),
        &SqlScope::everything(),
        &PlaylistBindings::default(),
        0,
    )
    .expect("compiles");
    let mut found = lib.ids(&compiled, 100).await;
    found.sort();
    found
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn navidrome_fields_compare_their_columns() {
    let lib = library().await;
    let one = |field: &str, op: &str, value: serde_json::Value| json!({"rules": [{"field": field, "op": op, "value": value}]});
    assert_eq!(
        ids(&lib, one("originalyear", "lt", json!(1980))).await,
        ["s1", "s3"],
        "an unknown year reads 0, as Navidrome's original_year"
    );
    assert_eq!(
        ids(&lib, one("originalyear", "between", json!([1960, 1980]))).await,
        ["s1"]
    );
    assert_eq!(
        ids(&lib, one("releasedate", "after", json!("2000-12-31"))).await,
        ["s1"]
    );
    assert_eq!(
        ids(&lib, one("releasedate", "ismissing", json!(null))).await,
        ["s3"]
    );
    assert_eq!(ids(&lib, one("size", "gt", json!(2000))).await, ["s2"]);
    assert_eq!(ids(&lib, one("codec", "is", json!("flac"))).await, ["s1"]);
    assert_eq!(
        ids(&lib, one("sorttitle", "startswith", json!("one,"))).await,
        ["s1"]
    );
    assert_eq!(
        ids(&lib, one("mbz_album_id", "ispresent", json!(null))).await,
        ["s1"]
    );
    assert_eq!(
        ids(&lib, one("catalognumber", "is", json!("cat-1"))).await,
        ["s1"]
    );
    assert_eq!(
        ids(&lib, one("discsubtitle", "contains", json!("liv"))).await,
        ["s1"]
    );
    assert_eq!(ids(&lib, one("library_id", "is", json!(2))).await, ["s2"]);
    assert_eq!(
        ids(&lib, one("albumsongcount", "is", json!(2))).await,
        ["s2", "s3"]
    );
    assert_eq!(ids(&lib, one("albumsize", "lt", json!(5000))).await, ["s1"]);
    assert_eq!(
        ids(&lib, one("datemodified", "after", json!("2025-12-30"))).await,
        ["s1"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gain_of_zero_is_present_and_an_unset_gain_is_missing() {
    let lib = library().await;
    let rule = |op: &str, value: serde_json::Value| json!({"rules": [{"field": "rgtrackgain", "op": op, "value": value}]});
    assert_eq!(ids(&lib, rule("ispresent", json!(null))).await, ["s1", "s2"]);
    assert_eq!(ids(&lib, rule("ismissing", json!(null))).await, ["s3"]);
    assert_eq!(ids(&lib, rule("lt", json!(-1.5))).await, ["s1"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_role_field_reads_the_credited_artists_in_that_role() {
    let lib = library().await;
    let rule =
        |op: &str, value: &str| json!({"rules": [{"field": "role:composer", "op": op, "value": value}]});
    assert_eq!(ids(&lib, rule("contains", "bach")).await, ["s1"]);
    assert_eq!(ids(&lib, rule("isnot", "Johann Bach")).await, ["s2", "s3"]);
    assert_eq!(
        ids(
            &lib,
            json!({"rules": [{"field": "role:composer", "op": "ismissing"}]})
        )
        .await,
        ["s3"]
    );
    assert_eq!(
        ids(
            &lib,
            json!({"rules": [{"field": "role:performer", "op": "is", "value": "johann bach"}]})
        )
        .await,
        ["s2"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn album_and_artist_plays_and_star_times_read_the_owners_marks() {
    let lib = library().await;
    lib.annotate(
        OWNER,
        ItemType::Album,
        vec![ann("al-2", 0, 7, false, Some("2025-12-30T10:00:00Z"))],
    )
    .await;
    lib.annotate(OWNER, ItemType::Song, vec![ann("s1", 0, 0, true, None)])
        .await;
    lib.annotate(OWNER, ItemType::Artist, vec![ann("ar-1", 0, 3, false, None)])
        .await;
    let one = |field: &str, op: &str, value: serde_json::Value| json!({"rules": [{"field": field, "op": op, "value": value}]});
    assert_eq!(
        ids(&lib, one("albumplaycount", "gt", json!(5))).await,
        ["s2", "s3"]
    );
    assert_eq!(
        ids(&lib, one("albumlastplayed", "inthelast", json!(7))).await,
        ["s2", "s3"]
    );
    assert_eq!(
        ids(&lib, one("dateloved", "before", json!("2025-06-01"))).await,
        ["s1"]
    );
    assert_eq!(
        ids(&lib, one("dateloved", "ismissing", json!(null))).await,
        ["s2", "s3"]
    );
    assert_eq!(ids(&lib, one("artistplaycount", "is", json!(3))).await, ["s1"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_fields_sort_a_list() {
    let lib = library().await;
    let compiled = compile_for(
        ListKind::Song,
        &rules(json!({"rules": [], "sort": [{"field": "size", "order": "desc"}]})),
        &SqlScope::everything(),
        &PlaylistBindings::default(),
        0,
    )
    .expect("compiles");
    assert_eq!(lib.ids(&compiled, 10).await, ["s2", "s1", "s3"]);
    let by_role = compile_for(
        ListKind::Song,
        &rules(json!({"rules": [], "sort": [{"field": "role:composer", "order": "asc"}, {"field": "title", "order": "asc"}]})),
        &SqlScope::everything(),
        &PlaylistBindings::default(),
        0,
    )
    .expect("compiles");
    assert_eq!(lib.ids(&by_role, 10).await, ["s3", "s2", "s1"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rating_times_and_everyones_average_rating_read() {
    let lib = library().await;
    lib.add_account("bea", &[1, 2]).await;
    lib.user_data
        .set_rating(OWNER, ItemType::Song, "s1", 4)
        .await
        .expect("rates");
    lib.user_data
        .set_rating("bea", ItemType::Song, "s1", 2)
        .await
        .expect("rates");
    lib.user_data
        .set_rating("bea", ItemType::Song, "s2", 5)
        .await
        .expect("rates");
    let read = SmartRead {
        library: &lib.library,
        user_data: &lib.user_data,
        accounts: &lib.accounts,
        owner: OWNER,
        viewer_libs: None,
        clean_only: false,
        unrated_is_explicit: false,
        now_ms: NOW_MS,
    };
    let found = |value: serde_json::Value| {
        let rules = rules(value);
        let read = &read;
        async move {
            let mut ids = matching_ids(read, &rules, None).await.expect("reads");
            ids.sort();
            ids
        }
    };
    let one = |field: &str, op: &str, value: serde_json::Value| json!({"rules": [{"field": field, "op": op, "value": value}]});
    assert_eq!(found(one("averagerating", "gte", json!(3))).await, ["s1", "s2"]);
    assert_eq!(found(one("averagerating", "is", json!(3))).await, ["s1"]);
    assert_eq!(found(one("averagerating", "lt", json!(1))).await, ["s3"]);
    assert_eq!(
        found(one("averagerating", "ismissing", json!(null))).await,
        ["s3"]
    );
    assert_eq!(
        found(one("averagerating", "between", json!([4, 5]))).await,
        ["s2"]
    );
    assert_eq!(found(one("daterated", "ispresent", json!(null))).await, ["s1"]);
    assert_eq!(
        found(one("daterated", "notinthelast", json!(30))).await,
        ["s2", "s3"]
    );
}

async fn add_admin(lib: &TestLib, name: &str) {
    lib.accounts
        .create_user(CreateUserInput {
            username: name.to_string(),
            password: "Password123!".to_string(),
            display_name: name.to_string(),
            email: format!("{name}@octo.local"),
            is_admin: true,
            roles: UserRoles::default(),
            library_ids: vec![1, 2],
        })
        .await
        .expect("the admin");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_offset_skips_the_front_of_a_limited_smart_playlist_and_an_admins_path_rule_reads() {
    let lib = library().await;
    add_admin(&lib, "root").await;
    let read = |owner: &'static str| SmartRead {
        library: &lib.library,
        user_data: &lib.user_data,
        accounts: &lib.accounts,
        owner,
        viewer_libs: None,
        clean_only: false,
        unrated_is_explicit: false,
        now_ms: NOW_MS,
    };
    let titled =
        rules(json!({"rules": [], "sort": [{"field": "title", "order": "asc"}], "limit": 2, "offset": 1}));
    assert_eq!(
        matching_ids(&read(OWNER), &titled, None).await.expect("reads"),
        ["s3", "s2"]
    );
    let unlimited = rules(json!({"rules": [], "sort": [{"field": "title", "order": "asc"}], "offset": 1}));
    assert_eq!(
        matching_ids(&read(OWNER), &unlimited, None).await.expect("reads"),
        ["s1", "s3", "s2"]
    );
    let by_path = rules(json!({"rules": [{"field": "path", "op": "startswith", "value": "Jazz/"}]}));
    let mut jazz = matching_ids(&read("root"), &by_path, None)
        .await
        .expect("an admin's path rule reads");
    jazz.sort();
    assert_eq!(jazz, ["s2", "s3"]);
    assert!(matching_ids(&read(OWNER), &by_path, None).await.is_err());
}
