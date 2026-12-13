use super::*;
use crate::services::own_library::schema::test_db;

fn library(songs: &[(&str, &str, &str)]) -> Connection {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    for (n, (title, artist, album)) in songs.iter().enumerate() {
        let sk = test_db::add_song(&conn, lib, &format!("s{n}"), &format!("{n}.flac"));
        conn.execute(
            "UPDATE song SET title = ?1, artist = ?2, album = ?3, album_artist = ?2 WHERE sk = ?4",
            params![title, artist, album, sk],
        )
        .expect("titled");
        let ak = test_db::add_album(&conn, lib, &format!("al{n}"));
        conn.execute(
            "UPDATE album SET name = ?1, album_artist = ?2 WHERE ak = ?3",
            params![album, artist, ak],
        )
        .expect("named");
        let rk = test_db::add_artist(&conn, &format!("ar{n}"), artist);
        conn.execute(
            "INSERT INTO song_artist (sk, rk, role, position) VALUES (?1, ?2, 'artist', 0)",
            [sk, rk],
        )
        .expect("credited");
    }
    conn
}

fn names(conn: &Connection, wanted: Wanted, text: &str) -> Vec<String> {
    let table = wanted.table();
    find(conn, wanted, text, &LibraryScope::All, 50, 0)
        .expect("searches")
        .into_iter()
        .map(|key| {
            conn.query_row(
                &format!(
                    "SELECT {} FROM {} WHERE {} = ?1",
                    table.names[0], table.name, table.key
                ),
                [key],
                |row| row.get(0),
            )
            .expect("the row")
        })
        .collect()
}

const MUSIC: &[(&str, &str, &str)] = &[
    ("Crazy in Love", "Beyoncé", "Dangerously in Love"),
    ("Thunderstruck", "AC/DC", "The Razors Edge"),
    ("99 Problems", "Jay-Z", "The Black Album"),
    ("Don't Stop Believin'", "Journey", "Escape"),
    ("Human Behaviour", "Björk", "Debut"),
    ("Final Song", "MØ", "When I Was Young"),
    ("Paper Planes", "M.I.A.", "Kala"),
    ("Island in the Sun", "Weezer", "Green Album"),
    ("So What", "P!nk", "Funhouse"),
    ("Chaiyya Chaiyya", "東京事変", "大人"),
    ("Let It Be", "The Beatles", "Let It Be"),
    ("Chk", "!!!", "Louden Up Now"),
];

#[test]
fn artists_are_found_without_their_accents_and_punctuation() {
    let conn = library(MUSIC);
    for (asked, found) in [
        ("beyonce", "Beyoncé"),
        ("BEYONCÉ", "Beyoncé"),
        ("acdc", "AC/DC"),
        ("ac dc", "AC/DC"),
        ("ac/dc", "AC/DC"),
        ("jayz", "Jay-Z"),
        ("jay z", "Jay-Z"),
        ("Jay-Z", "Jay-Z"),
        ("bjork", "Björk"),
        ("mo", "MØ"),
        ("mø", "MØ"),
        ("mia", "M.I.A."),
        ("M.I.A.", "M.I.A."),
        ("pink", "P!nk"),
        ("p!nk", "P!nk"),
        ("beatles", "The Beatles"),
        ("!!!", "!!!"),
        ("東京", "東京事変"),
        ("事変", "東京事変"),
        ("eyonc", "Beyoncé"),
    ] {
        assert_eq!(
            names(&conn, Wanted::Artist, asked).first().map(String::as_str),
            Some(found),
            "{asked}"
        );
    }
    assert!(names(&conn, Wanted::Artist, "zzz").is_empty());
}

#[test]
fn words_are_found_in_any_order_and_across_the_names_of_a_song() {
    let conn = library(MUSIC);
    for (asked, found) in [
        ("love crazy", "Crazy in Love"),
        ("beyonce crazy", "Crazy in Love"),
        ("dont stop", "Don't Stop Believin'"),
        ("don\u{2019}t stop", "Don't Stop Believin'"),
        ("believin journey", "Don't Stop Believin'"),
        ("black 99", "99 Problems"),
        ("thunder ac/dc", "Thunderstruck"),
    ] {
        assert_eq!(names(&conn, Wanted::Song, asked), [found], "{asked}");
    }
    assert_eq!(
        names(&conn, Wanted::Album, "album black jay"),
        ["The Black Album"]
    );
    assert!(
        names(&conn, Wanted::Song, "crazy weezer").is_empty(),
        "every word must be there"
    );
}

#[test]
fn an_exact_name_comes_first_then_names_that_start_with_it_then_the_rest() {
    let conn = library(&[
        ("Songs for Halo", "A", "One"),
        ("Halo Effect", "B", "Two"),
        ("Walking", "Halo", "Halo"),
        ("Halo", "Beyoncé", "Three"),
        ("The Halo", "C", "Four"),
    ]);
    let found = names(&conn, Wanted::Song, "halo");
    assert_eq!(found.len(), 5);
    let sorted = |part: &[String]| {
        let mut part = part.to_vec();
        part.sort();
        part
    };
    assert_eq!(sorted(&found[..2]), ["Halo", "The Halo"]);
    assert_eq!(found[2], "Halo Effect");
    assert_eq!(sorted(&found[3..]), ["Songs for Halo", "Walking"]);

    let page =
        |limit, offset| find(&conn, Wanted::Song, "halo", &LibraryScope::All, limit, offset).expect("a page");
    let whole = page(10, 0);
    for size in [1, 2, 4] {
        let pages: Vec<i64> = (0..5)
            .step_by(size as usize)
            .flat_map(|offset| page(size, offset))
            .collect();
        assert_eq!(pages, whole, "pages of {size}");
    }
}

#[test]
fn pages_follow_each_other_and_text_never_breaks_the_search() {
    let songs: Vec<(String, &str, &str)> = (0..30).map(|n| (format!("Love {n:02}"), "A", "B")).collect();
    let songs: Vec<(&str, &str, &str)> = songs.iter().map(|(t, a, b)| (t.as_str(), *a, *b)).collect();
    let conn = library(&songs);
    let page = |offset| find(&conn, Wanted::Song, "love", &LibraryScope::All, 10, offset).expect("a page");
    let mut all: Vec<i64> = [0, 10, 20].into_iter().flat_map(page).collect();
    assert_eq!(all.len(), 30);
    all.sort_unstable();
    all.dedup();
    assert_eq!(all.len(), 30, "no song twice");
    assert!(page(30).is_empty());
    for odd in [
        "\"",
        "'",
        "love\"",
        "NEAR(",
        "a AND",
        "*",
        "^love",
        "title:love",
        "-",
        "%",
        "_",
        "()",
        "\\",
    ] {
        for wanted in [Wanted::Song, Wanted::Album, Wanted::Artist] {
            find(&conn, wanted, odd, &LibraryScope::All, 10, 0)
                .unwrap_or_else(|error| panic!("{odd:?}: {error}"));
        }
    }
}

#[test]
fn a_library_that_still_fills_its_search_tables_is_searched_in_its_rows() {
    let conn = library(MUSIC);
    conn.execute_batch(&format!(
        "DELETE FROM meta WHERE key = '{}'; DELETE FROM song_fts; DELETE FROM artist_fts;",
        crate::services::own_library::schema::SEARCH_FILLED
    ))
    .expect("as just after the upgrade");
    assert_eq!(names(&conn, Wanted::Artist, "journ"), ["Journey"]);
    assert_eq!(names(&conn, Wanted::Song, "love crazy"), ["Crazy in Love"]);
}

#[test]
fn a_search_stays_in_the_callers_libraries() {
    let conn = library(MUSIC);
    conn.execute(
        "INSERT INTO library (lib, name, root, created_utc) VALUES (2, 'Other', x'2f6f', 1)",
        [],
    )
    .expect("another library");
    let own = LibraryScope::Only(vec![1]);
    let other = LibraryScope::Only(vec![2]);
    for wanted in [Wanted::Song, Wanted::Album, Wanted::Artist] {
        for text in ["beyonce", "eyonc"] {
            assert_eq!(
                find(&conn, wanted, text, &own, 10, 0).expect("searches").len(),
                1,
                "{wanted:?} {text}"
            );
            assert!(
                find(&conn, wanted, text, &other, 10, 0)
                    .expect("searches")
                    .is_empty(),
                "{wanted:?} {text}"
            );
        }
    }
}

#[test]
fn a_renamed_or_missing_row_leaves_the_search() {
    let conn = library(MUSIC);
    conn.execute("UPDATE artist SET missing_since = 5 WHERE name = 'Journey'", [])
        .expect("gone");
    conn.execute(
        "UPDATE song SET title = 'Single Ladies' WHERE title = 'Crazy in Love'",
        [],
    )
    .expect("renamed");
    assert!(names(&conn, Wanted::Artist, "journey").is_empty());
    assert!(names(&conn, Wanted::Song, "crazy").is_empty());
    assert_eq!(names(&conn, Wanted::Song, "single"), ["Single Ladies"]);
}

#[test]
fn a_lists_filter_finds_what_a_search_does() {
    let conn = library(MUSIC);
    for (text, count) in [
        ("beyonce", 1),
        ("love crazy", 1),
        ("eyonc", 1),
        ("zzz", 0),
        ("東京", 1),
    ] {
        let (condition, binds) = condition(
            Wanted::Song,
            "s.sk",
            "(s.title || ' ' || s.artist || ' ' || s.album)",
            text,
        );
        let found: i64 = conn
            .query_row(
                &format!("SELECT COUNT(*) FROM song s WHERE {condition}"),
                params_from_iter(binds),
                |row| row.get(0),
            )
            .expect("counts");
        assert_eq!(found, count, "{text}");
    }
}
