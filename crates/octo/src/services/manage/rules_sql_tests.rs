//! The compiler against a small library: each field and comparison, the scopes, the album and
//! artist lists, the sort refusals, the text fold, and playlist rules.

use serde_json::{Value, json};

use super::paging::{self, ListError};
use super::rules::{Field, Rules, parse_sort, words};
use super::rules_sql::{self, CompileInput, ListKind, PlaylistBindings, SqlScope};
use super::smart::{SmartRead, matching_ids};
use super::test_lib::{
    CREATED_MS, DAY_MS, NOW_MS, OWNER, TestLib, TestSong, ann, compile_for, compile_sorted, rules,
};
use crate::services::user_data::ItemType;

const PRESENT: [&str; 6] = ["s01", "s02", "s03", "s04", "s07", "s08"];

/// Nine songs: four with facts, one gone, one trashed, one unreadable, one in library 2, one
/// outside its library root.
async fn fields_lib() -> TestLib {
    let lib = TestLib::new().await;
    lib.add_folder(1, r#"["cover.jpg"]"#, Some(r#"["s03"]"#)).await;
    lib.add_folder(2, "[]", Some("[]")).await;
    lib.add_folder(3, "[]", None).await;
    lib.add_album(1, "al-1", "Blue Album", "Ann Band", 2001, CREATED_MS, 100.0)
        .await;
    lib.add_album(2, "al-2", "Red", "Zed", 1999, CREATED_MS + 100 * DAY_MS, 50.0)
        .await;
    lib.add_artist(1, "ar-1", "Ann Band", CREATED_MS).await;
    lib.add_artist(2, "ar-2", "Zed", CREATED_MS + DAY_MS).await;
    lib.add_songs(vec![
        TestSong {
            folder_fk: Some(1),
            album_fk: Some(1),
            album_id: "al-1".into(),
            artist_id: "ar-1".into(),
            artist: "Ann Band".into(),
            album: "Blue Album".into(),
            genre: "Rock".into(),
            year: 2001,
            date: "2001-05-31".into(),
            bit_rate: 320,
            sample_rate: 44100,
            bit_depth: Some(16),
            channels: 2,
            duration: 200.5,
            track: 1,
            disc: 1,
            bpm: Some(120),
            comment: "first".into(),
            mbid: "mb-1".into(),
            explicit: "e".into(),
            tags: r#"{"mood":["Happy","Calm"]}"#.into(),
            ..TestSong::new("s01", "Hello World")
        },
        TestSong {
            folder_fk: Some(2),
            album_fk: Some(2),
            album_id: "al-2".into(),
            artist_id: "ar-2".into(),
            artist: "Zed".into(),
            album_artist: "Various".into(),
            album: "Red".into(),
            genres: vec!["Jazz".into(), "Blues".into()],
            year: 1999,
            date: "1999".into(),
            bit_rate: 128,
            sample_rate: 48000,
            channels: 1,
            suffix: "mp3".into(),
            duration: 99.0,
            track: 2,
            disc: 1,
            explicit: "c".into(),
            compilation: true,
            has_cover_art: true,
            lyrics: "[]".into(),
            created_ms: CREATED_MS + 10 * DAY_MS,
            ..TestSong::new("s02", "hello there")
        },
        TestSong {
            folder_fk: Some(1),
            album_fk: Some(2),
            album_id: "al-2".into(),
            artist: "zed".into(),
            album_artist: "ZED".into(),
            album: "Red".into(),
            tags: r#"{"mood":[""]}"#.into(),
            created_ms: CREATED_MS + 20 * DAY_MS,
            ..TestSong::new("s03", "50% Off_Sale")
        },
        TestSong {
            folder_fk: Some(3),
            artist: "Bjørk".into(),
            genre: "Électro".into(),
            genres: vec!["Électro".into()],
            year: 2010,
            date: "2010-01-02".into(),
            duration: 300.0,
            explicit: "explicit".into(),
            lyrics:
                r#"[{"lang":"xxx","line":[{"value":"Embedded words"},{"value":"last line"}],"synced":false}]"#
                    .into(),
            tags: r#"{"mood":["sad"]}"#.into(),
            created_ms: CREATED_MS + 30 * DAY_MS,
            ..TestSong::new("s04", "Ünïcode Title")
        },
        TestSong {
            missing_since: Some(CREATED_MS),
            missing_kind: Some("gone"),
            ..TestSong::new("s05", "Gone Song")
        },
        TestSong {
            missing_since: Some(CREATED_MS),
            missing_kind: Some("trashed"),
            ..TestSong::new("s06", "Trashed Song")
        },
        TestSong {
            read_error: Some("bad header"),
            created_ms: CREATED_MS + 40 * DAY_MS,
            ..TestSong::new("s07", "Broken")
        },
        TestSong {
            lib: 2,
            created_ms: CREATED_MS + 50 * DAY_MS,
            ..TestSong::new("s08", "Other Lib")
        },
        TestSong {
            outside_root: true,
            ..TestSong::new("s09", "Outside")
        },
    ])
    .await;
    lib.link_artist("s01", 1, "artist").await;
    lib.link_artist("s02", 2, "artist").await;
    lib.link_artist("s03", 2, "artist").await;
    lib.annotate(
        OWNER,
        ItemType::Song,
        vec![
            ann("s01", 5, 7, true, Some("2025-12-30T10:00:00Z")),
            ann("s02", 3, 2, false, Some("2025-06-01T00:00:00Z")),
            ann("s04", 1, 0, true, None),
        ],
    )
    .await;
    lib.annotate(OWNER, ItemType::Album, vec![ann("al-1", 4, 0, true, None)])
        .await;
    lib.annotate(OWNER, ItemType::Artist, vec![ann("ar-2", 2, 0, true, None)])
        .await;
    lib.annotate("bob", ItemType::Song, vec![ann("s03", 5, 9, true, None)])
        .await;
    lib
}

fn one(field: &str, op: &str, value: Value) -> Value {
    json!({"rules": [{"field": field, "op": op, "value": value}]})
}

fn ids(list: &[&str]) -> Vec<String> {
    list.iter().map(|id| id.to_string()).collect()
}

async fn matching_in(lib: &TestLib, kind: ListKind, value: Value, scope: &SqlScope) -> Vec<String> {
    let compiled =
        compile_for(kind, &rules(value), scope, &PlaylistBindings::default(), 1).expect("compiles");
    let mut found = lib.ids(&compiled, usize::MAX).await;
    found.sort();
    found
}

async fn matching(lib: &TestLib, value: Value) -> Vec<String> {
    matching_in(lib, ListKind::Song, value, &SqlScope::saved()).await
}

fn refused(value: Value, scope: &SqlScope) -> String {
    compile_for(
        ListKind::Song,
        &rules(value),
        scope,
        &PlaylistBindings::default(),
        1,
    )
    .expect_err("the compiler refuses")
    .message
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_field_and_comparison_matches_its_songs() {
    let lib = fields_lib().await;
    let cases: Vec<(Value, Vec<&str>)> = vec![
        (one("title", "contains", json!("hello")), vec!["s01", "s02"]),
        (one("title", "is", json!("  HELLO WORLD ")), vec!["s01"]),
        (one("title", "startswith", json!("50%")), vec!["s03"]),
        (one("title", "contains", json!("_")), vec!["s03"]),
        (one("title", "endswith", json!("SALE")), vec!["s03"]),
        (
            one("title", "notcontains", json!("hello")),
            vec!["s03", "s04", "s07", "s08"],
        ),
        (
            one("title", "isnot", json!("broken")),
            vec!["s01", "s02", "s03", "s04", "s08"],
        ),
        (one("title", "contains", json!("ÜNÏ")), vec!["s04"]),
        (one("title", "gt", json!(3)), vec![]),
        (one("artist", "is", json!("various")), vec!["s02"]),
        (one("artist", "is", json!("ZED")), vec!["s02", "s03"]),
        (
            one("artist", "isnot", json!("zed")),
            vec!["s01", "s04", "s07", "s08"],
        ),
        (
            one("artist", "notcontains", json!("various")),
            vec!["s01", "s03", "s04", "s07", "s08"],
        ),
        (one("artist", "ismissing", json!("")), vec!["s07", "s08"]),
        (one("genre", "is", json!("jazz")), vec!["s02"]),
        (one("genre", "is", json!("rock")), vec!["s01"]),
        (
            one("genre", "isnot", json!("jazz")),
            vec!["s01", "s03", "s04", "s07", "s08"],
        ),
        (one("genre", "ismissing", json!("")), vec!["s03", "s07", "s08"]),
        (one("genre", "contains", json!("ÉLEC")), vec!["s04"]),
        (one("tag:mood", "is", json!("happy")), vec!["s01"]),
        (
            one("tag:mood", "isnot", json!("happy")),
            vec!["s02", "s03", "s04", "s07", "s08"],
        ),
        (one("tag:mood", "ispresent", json!("")), vec!["s01", "s04"]),
        (one("tag:mood", "contains", json!("a")), vec!["s01", "s04"]),
        (one("year", "gt", json!(2000)), vec!["s01", "s04"]),
        (one("year", "between", json!([2005, 2000])), vec!["s01"]),
        (one("year", "ismissing", json!(0)), vec!["s03", "s07", "s08"]),
        (one("year", "gt", json!("abc")), vec![]),
        (one("bitrate", "gte", json!(128)), vec!["s01", "s02"]),
        (one("duration", "gt", json!(200.4)), vec!["s01", "s04"]),
        (
            one("bpm", "ismissing", json!(0)),
            vec!["s02", "s03", "s04", "s07", "s08"],
        ),
        (one("bitdepth", "is", json!(16)), vec!["s01"]),
        (one("rating", "gte", json!(3)), vec!["s01", "s02"]),
        (one("rating", "is", json!(0)), vec!["s03", "s07", "s08"]),
        (one("playcount", "gt", json!(0)), vec!["s01", "s02"]),
        (one("albumrating", "is", json!(4)), vec!["s01"]),
        (one("artistrating", "gt", json!(0)), vec!["s02"]),
        (one("loved", "is", json!(true)), vec!["s01", "s04"]),
        (
            one("loved", "isnot", json!(true)),
            vec!["s02", "s03", "s07", "s08"],
        ),
        (one("albumloved", "is", json!(true)), vec!["s01"]),
        (one("artistloved", "is", json!("true")), vec!["s02"]),
        (one("compilation", "is", json!(1)), vec!["s02"]),
        (one("hascover", "is", json!(true)), vec!["s01", "s02", "s03"]),
        (one("hascover", "is", json!(false)), vec!["s04", "s07", "s08"]),
        (one("haslyrics", "is", json!(true)), vec!["s03", "s04"]),
        (one("haslyrics", "is", json!(false)), vec!["s01", "s02"]),
        (one("lyrics", "contains", json!("embedded WORDS")), vec!["s04"]),
        (one("lyrics", "contains", json!("value")), vec![]),
        (one("lyrics", "ispresent", json!("")), vec!["s04"]),
        (one("explicitstatus", "is", json!("explicit")), vec!["s01", "s04"]),
        (one("explicitstatus", "is", json!("clean")), vec!["s02"]),
        (
            one("explicitstatus", "ismissing", json!("")),
            vec!["s03", "s07", "s08"],
        ),
        (one("date", "before", json!("2001-01-01")), vec!["s02"]),
        (one("date", "after", json!("2001-05-30")), vec!["s01", "s04"]),
        (one("date", "startswith", json!("2010")), vec!["s04"]),
        (one("added", "inthelast", json!(340)), vec!["s04", "s07", "s08"]),
        (
            one("added", "notinthelast", json!(340)),
            vec!["s01", "s02", "s03"],
        ),
        (one("added", "before", json!("2025-01-11")), vec!["s01"]),
        (
            one("added", "after", json!("2025-01-10")),
            vec!["s02", "s03", "s04", "s07", "s08"],
        ),
        (
            one("added", "between", json!(["2025-01-21", "2025-01-11"])),
            vec!["s02", "s03"],
        ),
        (one("lastplayed", "inthelast", json!(7)), vec!["s01"]),
        (
            one("lastplayed", "notinthelast", json!(7)),
            vec!["s02", "s03", "s04", "s07", "s08"],
        ),
        (
            one("lastplayed", "ismissing", json!("")),
            vec!["s03", "s04", "s07", "s08"],
        ),
        (one("lastplayed", "before", json!("2025-07-01")), vec!["s02"]),
        (
            one("albumadded", "after", json!("2025-03-01")),
            vec!["s02", "s03"],
        ),
        (one("suffix", "is", json!("MP3")), vec!["s02"]),
        (one("mbid", "ispresent", json!("")), vec!["s01"]),
        (one("comment", "contains", json!("irs")), vec!["s01"]),
        (one("albumartist", "is", json!("various")), vec!["s02"]),
        (one("album", "is", json!("red")), vec!["s02", "s03"]),
        (
            json!({"matchMode": "any", "rules": [
                {"field": "title", "op": "contains", "value": "hello"},
                {"field": "year", "op": "gt", "value": 2005}
            ]}),
            vec!["s01", "s02", "s04"],
        ),
        (
            json!({"rules": [
                {"matchMode": "any", "rules": [
                    {"field": "genre", "op": "is", "value": "jazz"},
                    {"field": "genre", "op": "is", "value": "rock"}
                ]},
                {"field": "loved", "op": "is", "value": true}
            ]}),
            vec!["s01"],
        ),
        (json!({"rules": []}), PRESENT.to_vec()),
    ];
    for (value, expected) in cases {
        let label = value.to_string();
        assert_eq!(matching(&lib, value).await, ids(&expected), "{label}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_year_or_a_month_date_matches_a_rule_its_period_overlaps() {
    let lib = TestLib::new().await;
    lib.add_songs(vec![
        TestSong {
            date: "2020".into(),
            ..TestSong::new("y20", "Year")
        },
        TestSong {
            date: "2024-05".into(),
            ..TestSong::new("m05", "May")
        },
        TestSong {
            date: "2024-02".into(),
            ..TestSong::new("m02", "February")
        },
        TestSong {
            date: "2024-05-31".into(),
            ..TestSong::new("d31", "Day")
        },
        TestSong::new("nd", "No Date"),
    ])
    .await;
    let cases: Vec<(Value, Vec<&str>)> = vec![
        (
            one("date", "between", json!(["2020-01-01", "2020-12-31"])),
            vec!["y20"],
        ),
        (
            one("date", "between", json!(["2020-06-01", "2020-06-30"])),
            vec!["y20"],
        ),
        (
            one("date", "between", json!(["2020-12-31", "2021-03-01"])),
            vec!["y20"],
        ),
        (
            one("date", "between", json!(["2021-01-01", "2021-12-31"])),
            vec![],
        ),
        (
            one("date", "between", json!(["2024-05-15", "2024-05-20"])),
            vec!["m05"],
        ),
        (
            one("date", "between", json!(["2024-06-01", "2024-07-01"])),
            vec![],
        ),
        (one("date", "after", json!("2024-05-15")), vec!["d31", "m05"]),
        (one("date", "after", json!("2024-06-01")), vec![]),
        (
            one("date", "after", json!("2024-02-28")),
            vec!["d31", "m02", "m05"],
        ),
        (one("date", "after", json!("2024-02-29")), vec!["d31", "m05"]),
        (
            one("date", "after", json!("2020-12-30")),
            vec!["d31", "m02", "m05", "y20"],
        ),
        (
            one("date", "after", json!("2020-12-31")),
            vec!["d31", "m02", "m05"],
        ),
        (one("date", "before", json!("2020-01-01")), vec![]),
        (one("date", "before", json!("2020-01-02")), vec!["y20"]),
        (one("date", "before", json!("2024-05-01")), vec!["m02", "y20"]),
        (
            one("date", "before", json!("2024-05-02")),
            vec!["m02", "m05", "y20"],
        ),
    ];
    for (value, expected) in cases {
        let label = value.to_string();
        assert_eq!(matching(&lib, value).await, ids(&expected), "{label}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scopes_keep_libraries_kids_and_hidden_songs_apart() {
    let lib = fields_lib().await;
    let every = json!({"rules": []});
    let only = |libs: Vec<i64>| SqlScope {
        libs: Some(libs),
        ..SqlScope::saved()
    };
    let kid = |unrated_is_explicit: bool| SqlScope {
        clean_only: true,
        unrated_is_explicit,
        ..SqlScope::saved()
    };
    let song = ListKind::Song;
    assert_eq!(
        matching_in(&lib, song, every.clone(), &only(vec![2])).await,
        ids(&["s08"])
    );
    assert_eq!(
        matching_in(&lib, song, every.clone(), &only(Vec::new())).await,
        ids(&[])
    );
    assert_eq!(
        matching_in(&lib, song, every.clone(), &kid(false)).await,
        ids(&["s02", "s03", "s07", "s08"])
    );
    assert_eq!(matching_in(&lib, song, every, &kid(true)).await, ids(&["s02"]));

    let admin = SqlScope::everything();
    assert_eq!(
        matching_in(&lib, song, one("missing", "is", json!(true)), &admin).await,
        ids(&["s05"])
    );
    assert_eq!(
        matching_in(&lib, song, one("trashed", "is", json!(true)), &admin).await,
        ids(&["s06"])
    );
    assert_eq!(
        matching_in(&lib, song, one("missing", "is", json!(false)), &admin).await,
        ids(&["s01", "s02", "s03", "s04", "s06", "s07", "s08"])
    );
    assert_eq!(
        matching_in(&lib, song, one("path", "contains", json!("s04.")), &admin).await,
        ids(&["s04"])
    );
    assert_eq!(
        refused(one("missing", "is", json!(true)), &SqlScope::saved()),
        words::MISSING_ADMIN
    );
    assert_eq!(
        refused(one("path", "contains", json!("s0")), &SqlScope::saved()),
        words::PATH_ADMIN
    );
    // The compiler itself keeps unreadable songs to admins, whatever the caller checked first
    // (the `readerror` row of the field table runs here, in an admin's scope).
    assert_eq!(
        refused(one("readerror", "is", json!(true)), &SqlScope::saved()),
        words::MISSING_ADMIN
    );
    assert_eq!(
        matching_in(&lib, song, one("readerror", "is", json!(true)), &admin).await,
        ids(&["s07"])
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_artist_list_reads_each_artists_own_star_and_rating() {
    let lib = TestLib::new().await;
    lib.add_songs(vec![TestSong {
        artist: "Main".to_string(),
        artist_id: "ar-main".to_string(),
        ..TestSong::new("f1", "Duet")
    }])
    .await;
    lib.add_artist(1, "ar-main", "Main", CREATED_MS).await;
    lib.add_artist(2, "ar-guest", "Guest", CREATED_MS).await;
    lib.link_artist("f1", 1, "artist").await;
    lib.link_artist("f1", 2, "artist").await;
    lib.annotate(OWNER, ItemType::Artist, vec![ann("ar-guest", 4, 0, true, None)])
        .await;
    let saved = SqlScope::saved();
    assert_eq!(
        matching_in(
            &lib,
            ListKind::Artist,
            one("artistloved", "is", json!(true)),
            &saved
        )
        .await,
        ids(&["ar-guest"]),
        "the featured artist's own star"
    );
    assert_eq!(
        matching_in(
            &lib,
            ListKind::Artist,
            one("artistrating", "gt", json!(3)),
            &saved
        )
        .await,
        ids(&["ar-guest"]),
        "the featured artist's own rating"
    );
    assert_eq!(
        matching_in(
            &lib,
            ListKind::Song,
            one("artistloved", "is", json!(true)),
            &saved
        )
        .await,
        ids(&[]),
        "a song list still reads the song's own artist"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn album_and_artist_lists_hold_what_their_songs_match() {
    let lib = fields_lib().await;
    let saved = SqlScope::saved();
    let album = ListKind::Album;
    let artist = ListKind::Artist;
    assert_eq!(
        matching_in(&lib, album, json!({"rules": []}), &saved).await,
        ids(&["al-1", "al-2"])
    );
    assert_eq!(
        matching_in(&lib, album, one("genre", "is", json!("jazz")), &saved).await,
        ids(&["al-2"])
    );
    assert_eq!(
        matching_in(&lib, album, one("year", "gt", json!(2000)), &saved).await,
        ids(&["al-1"])
    );
    assert_eq!(
        matching_in(&lib, artist, json!({"rules": []}), &saved).await,
        ids(&["ar-1", "ar-2"])
    );
    assert_eq!(
        matching_in(&lib, artist, one("genre", "is", json!("rock")), &saved).await,
        ids(&["ar-1"])
    );
    assert_eq!(
        matching_in(&lib, artist, one("album", "is", json!("red")), &saved).await,
        ids(&["ar-2"])
    );

    let none = Rules::default();
    assert_eq!(
        lib.ids(&compile_sorted(album, &none, "-year", 1), 10).await,
        ids(&["al-1", "al-2"])
    );
    assert_eq!(
        lib.ids(&compile_sorted(album, &none, "year", 1), 10).await,
        ids(&["al-2", "al-1"])
    );
    assert_eq!(
        lib.ids(&compile_sorted(artist, &none, "-added", 1), 10).await,
        ids(&["ar-2", "ar-1"])
    );
    assert_eq!(
        lib.ids(&compile_sorted(ListKind::Song, &none, "title", 1), 10)
            .await,
        ids(&["s03", "s07", "s02", "s01", "s08", "s04"])
    );
    assert_eq!(
        lib.ids(&compile_sorted(ListKind::Song, &none, "-year,title", 1), 10)
            .await,
        ids(&["s04", "s01", "s02", "s03", "s07", "s08"])
    );
}

#[test]
fn each_list_refuses_the_sorts_it_cannot_walk() {
    let none = Rules::default();
    let refused_sort = |kind: ListKind, sort: &str| {
        let sort = parse_sort(sort).expect("the sort reads");
        rules_sql::compile(&CompileInput {
            kind,
            rules: &none,
            sort: &sort,
            scope: &SqlScope::saved(),
            owner: OWNER,
            now_ms: NOW_MS,
            playlists: &PlaylistBindings::default(),
            seed: 1,
        })
        .expect_err("the sort is refused")
        .message
    };
    assert_eq!(refused_sort(ListKind::Song, "averagerating"), words::SORT_SONGS);
    assert_eq!(refused_sort(ListKind::Album, "track"), words::SORT_ALBUMS);
    assert_eq!(refused_sort(ListKind::Artist, "year"), words::SORT_ARTISTS);
    // Annotation and random keys follow each kind's own list, not the song list.
    for sort in ["lastplayed", "random", "title"] {
        assert_eq!(
            refused_sort(ListKind::Album, sort),
            words::SORT_ALBUMS,
            "{sort} on albums"
        );
    }
    for sort in ["playcount", "lastplayed", "random", "title", "duration"] {
        assert_eq!(
            refused_sort(ListKind::Artist, sort),
            words::SORT_ARTISTS,
            "{sort} on artists"
        );
    }
    let sorted = |kind: ListKind, sort: &str| {
        let sort = parse_sort(sort).expect("the sort reads");
        rules_sql::compile(&CompileInput {
            kind,
            rules: &none,
            sort: &sort,
            scope: &SqlScope::saved(),
            owner: OWNER,
            now_ms: NOW_MS,
            playlists: &PlaylistBindings::default(),
            seed: 1,
        })
        .is_ok()
    };
    for sort in ["albumrating", "-albumloved", "rating", "loved", "playcount"] {
        assert!(sorted(ListKind::Album, sort), "{sort} sorts albums");
    }
    for sort in ["artistrating", "-artistloved", "rating", "loved", "added"] {
        assert!(sorted(ListKind::Artist, sort), "{sort} sorts artists");
    }
    for (kind, field) in [
        (ListKind::Album, Field::AlbumRating),
        (ListKind::Artist, Field::ArtistLoved),
        (ListKind::Song, Field::Random),
        (ListKind::Song, Field::BitRate),
    ] {
        assert!(rules_sql::sorts(kind, &field));
    }
    assert!(!rules_sql::sorts(ListKind::Artist, &Field::PlayCount));
}

/// Folds text the way the first evaluator does: trimmed, then lower case.
fn fold(text: &str) -> String {
    text.trim().to_lowercase()
}

fn text_holds(op: &str, title: &str, needle: &str) -> bool {
    let (title, needle) = (fold(title), fold(needle));
    match op {
        "is" => title == needle,
        "isnot" => title != needle,
        "contains" => title.contains(&needle),
        "notcontains" => !title.contains(&needle),
        "startswith" => title.starts_with(&needle),
        "endswith" => title.ends_with(&needle),
        "ispresent" => !title.is_empty(),
        "ismissing" => title.is_empty(),
        _ => false,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_folds_and_wildcards_match_the_rust_fold() {
    let lib = TestLib::new().await;
    let titles = [
        "  Straße ",
        "STRASSE",
        "İstanbul",
        "ΣΊΣΥΦΟΣ",
        "ǅungla",
        "ﬁle",
        "e\u{301}cole",
        "École",
        "",
        "100%",
        "a_b",
        "back\\slash",
    ];
    let songs = titles
        .iter()
        .enumerate()
        .map(|(index, title)| TestSong::new(&format!("f{:02}", index + 1), title))
        .collect();
    lib.add_songs(songs).await;
    let needles = [
        "straße",
        " STRASSE ",
        "ss",
        "i\u{307}",
        "σ",
        "ǆ",
        "fi",
        "é",
        "%",
        "_",
        "\\",
        "",
    ];
    let ops = [
        "is",
        "isnot",
        "contains",
        "notcontains",
        "startswith",
        "endswith",
        "ispresent",
        "ismissing",
    ];
    for op in ops {
        for needle in needles {
            let mut expected: Vec<String> = titles
                .iter()
                .enumerate()
                .filter(|(_, title)| text_holds(op, title, needle))
                .map(|(index, _)| format!("f{:02}", index + 1))
                .collect();
            expected.sort();
            let found = matching(&lib, one("title", op, json!(needle))).await;
            assert_eq!(found, expected, "title {op} {needle:?}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn playlist_rules_bind_each_playlist_as_its_owner_sees_it() {
    let lib = fields_lib().await;
    lib.add_alias("old-s04", "s04").await;
    let svc = &lib.user_data;
    let mine = svc
        .create_manual_playlist(OWNER, "Mine", "", false, ids(&["s02", "old-s04", "s05"]))
        .await
        .expect("mine");
    let open = svc
        .create_manual_playlist("bob", "Open", "", true, ids(&["s01"]))
        .await
        .expect("open");
    let closed = svc
        .create_manual_playlist("bob", "Closed", "", false, ids(&["s03"]))
        .await
        .expect("closed");
    let smart_a = svc
        .create_smart_playlist_rules(
            OWNER,
            "A",
            "",
            false,
            &rules(one("playlist", "inplaylist", json!(mine.id))),
        )
        .await
        .expect("smart a");
    let smart_b = svc
        .create_smart_playlist_rules(
            OWNER,
            "B",
            "",
            false,
            &rules(one("playlist", "inplaylist", json!(smart_a.id))),
        )
        .await
        .expect("smart b");

    let songs = |value: Value, self_id: Option<String>| {
        let lib = &lib;
        async move {
            paging::smart_playlist_songs(lib.ctx(), OWNER, &rules(value), self_id.as_deref(), NOW_MS)
                .await
                .map(|mut found| {
                    found.sort();
                    found
                })
        }
    };
    let message = |result: Result<Vec<String>, ListError>| match result {
        Err(ListError::Rule(error)) => error.message,
        other => panic!("expected a rule refusal, got {other:?}"),
    };

    assert_eq!(
        songs(one("playlist", "inplaylist", json!(mine.id)), None)
            .await
            .expect("binds"),
        ids(&["s02", "s04"])
    );
    assert_eq!(
        songs(one("playlist", "notinplaylist", json!(mine.id)), None)
            .await
            .expect("binds"),
        ids(&["s01", "s03", "s07", "s08"])
    );
    assert_eq!(
        songs(one("playlist", "inplaylist", json!(open.id)), None)
            .await
            .expect("binds"),
        ids(&["s01"])
    );
    assert_eq!(
        songs(one("playlist", "inplaylist", json!(smart_a.id)), None)
            .await
            .expect("binds"),
        ids(&["s02", "s04"])
    );
    assert_eq!(
        message(songs(one("playlist", "inplaylist", json!(closed.id)), None).await),
        words::PLAYLIST_REFUSED
    );
    assert_eq!(
        message(songs(one("playlist", "inplaylist", json!(smart_b.id)), None).await),
        words::PLAYLIST_LOOP
    );
    assert_eq!(
        message(
            songs(
                one("playlist", "inplaylist", json!(smart_a.id)),
                Some(smart_a.id.clone())
            )
            .await
        ),
        words::PLAYLIST_LOOP
    );
    assert_eq!(
        refused(one("playlist", "inplaylist", json!("nope")), &SqlScope::saved()),
        words::PLAYLIST_REFUSED
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_smart_playlist_a_rule_names_holds_the_songs_its_owner_sees() {
    let lib = TestLib::new().await;
    lib.add_account("cam", &[1]).await;
    lib.add_songs(vec![
        TestSong::new("n1", "Alpha"),
        TestSong {
            lib: 2,
            ..TestSong::new("n2", "Bravo")
        },
        TestSong::new("n3", "Charlie"),
        TestSong {
            lib: 2,
            ..TestSong::new("n4", "Delta")
        },
        TestSong::new("n5", "Echo"),
    ])
    .await;
    let inner_rules = rules(json!({"rules": [], "limit": 2}));
    let inner = lib
        .user_data
        .create_smart_playlist_rules("cam", "First two", "", true, &inner_rules)
        .await
        .expect("cam's playlist");
    let read = SmartRead {
        library: &lib.library,
        user_data: &lib.user_data,
        accounts: &lib.accounts,
        owner: "cam",
        viewer_libs: None,
        clean_only: false,
        unrated_is_explicit: false,
        now_ms: NOW_MS,
    };
    let shown = matching_ids(&read, &inner_rules, Some(&inner.id))
        .await
        .expect("the playlist reads");
    assert_eq!(shown, ids(&["n1", "n3"]), "cam sees library 1 only");
    let mut held = paging::smart_playlist_songs(
        lib.ctx(),
        OWNER,
        &rules(one("playlist", "inplaylist", json!(inner.id))),
        None,
        NOW_MS,
    )
    .await
    .expect("binds");
    held.sort();
    assert_eq!(held, shown, "the rule sees exactly the songs the playlist shows");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_public_smart_playlist_a_rule_names_holds_what_it_shows_the_viewer() {
    let lib = TestLib::new().await;
    lib.add_account("amy", &[1, 2]).await;
    lib.add_account("sam", &[1]).await;
    lib.add_songs(vec![
        TestSong::new("n1", "Alpha"),
        TestSong {
            lib: 2,
            ..TestSong::new("n2", "Bravo")
        },
        TestSong::new("n3", "Charlie"),
        TestSong {
            lib: 2,
            ..TestSong::new("n4", "Delta")
        },
        TestSong::new("n5", "Echo"),
    ])
    .await;
    let inner_rules = rules(json!({"rules": [], "limit": 2}));
    let inner = lib
        .user_data
        .create_smart_playlist_rules("amy", "First two", "", true, &inner_rules)
        .await
        .expect("amy's playlist");
    let seen: &[i64] = &[1];
    let as_sam = SmartRead {
        library: &lib.library,
        user_data: &lib.user_data,
        accounts: &lib.accounts,
        owner: "amy",
        viewer_libs: Some(seen),
        clean_only: false,
        unrated_is_explicit: false,
        now_ms: NOW_MS,
    };
    let shown = matching_ids(&as_sam, &inner_rules, Some(&inner.id))
        .await
        .expect("the playlist reads");
    assert_eq!(
        shown,
        ids(&["n1", "n3"]),
        "sam sees amy's playlist in library 1 only"
    );
    let sams_own = SmartRead {
        owner: "sam",
        ..as_sam
    };
    let mut held = matching_ids(
        &sams_own,
        &rules(one("playlist", "inplaylist", json!(inner.id))),
        None,
    )
    .await
    .expect("binds");
    held.sort();
    assert_eq!(
        held, shown,
        "the rule sees exactly the songs the playlist shows sam"
    );
}
