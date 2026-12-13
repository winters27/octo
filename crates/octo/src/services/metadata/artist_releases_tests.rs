//! Tests of reading an artist's Apple albums beside Deezer's list, on titles and dates the two
//! catalogs gave on 2026-12-13.

use octo_core::metadata::apple_as_deezer::{album_object, code_apple_id};
use serde_json::json;

use super::*;

const TODAY: &str = "2026-12-13";
const THEM: u64 = 932_599_553;

fn listed(rows: &[(&str, &str, &str)]) -> Vec<AlbumHit> {
    rows.iter()
        .enumerate()
        .map(|(at, (title, kind, day))| AlbumHit {
            deezer_id: (at + 1).to_string(),
            title: title.to_string(),
            year: year_of(day),
            record_type: Some(kind.to_string()),
            release_date: Some(day.to_string()),
            ..Default::default()
        })
        .collect()
}

fn apple_by(artist: u64, credit: &str, rows: &[(&str, i64, &str)]) -> Vec<AppleRelease> {
    rows.iter()
        .enumerate()
        .map(|(at, (name, tracks, day))| {
            let album = album_object(&json!({
                "wrapperType": "collection",
                "collectionId": 100 + at,
                "collectionName": name,
                "artistId": artist,
                "artistName": credit,
                "trackCount": tracks,
                "releaseDate": format!("{day}T07:00:00Z"),
                "artworkUrl100": "https://is1-ssl.mzstatic.com/image/thumb/Music/cover/100x100bb.jpg",
            }))
            .expect("an album");
            apple_release(&album, THEM).expect("a release")
        })
        .collect()
}

fn apple(rows: &[(&str, i64, &str)]) -> Vec<AppleRelease> {
    apple_by(THEM, "Fame on Fire", rows)
}

fn titles(releases: &[AppleRelease]) -> Vec<&str> {
    releases
        .iter()
        .map(|release| release.hit.title.as_str())
        .collect()
}

fn missing(name: &str, listed: &[AlbumHit], theirs: Vec<AppleRelease>) -> Vec<AppleRelease> {
    missing_releases(name, listed, theirs, TODAY)
}

#[test]
fn the_covers_ep_deezer_lacks_is_missing_with_its_year_type_and_songs() {
    let deezer = listed(&[
        ("LEVELS", "album", "2020-09-25"),
        ("Don't Let Me Down", "single", "2016-07-12"),
    ]);
    let found = missing(
        "Fame on Fire",
        &deezer,
        apple(&[
            ("LEVELS", 11, "2020-09-25"),
            ("2020 Covers - EP", 4, "2020-01-21"),
            ("2021 Covers - Single", 3, "2021-07-16"),
            ("Don't Let Me Down (feat. Arcaeus) - Single", 1, "2016-07-12"),
        ]),
    );

    assert_eq!(titles(&found), ["2020 Covers", "2021 Covers"]);
    let covers = &found[0].hit;
    assert_eq!(covers.year, Some(2020));
    assert_eq!(covers.record_type.as_deref(), Some("ep"));
    assert_eq!(covers.track_count, 4);
    assert_eq!(covers.deezer_id, code_apple_id(101).to_string());
}

#[test]
fn a_record_named_dated_or_bracketed_another_way_is_not_missing() {
    let cases = [
        (
            "At San Quentin",
            "1969-06-04",
            "At San Quentin (Live)",
            "1969-06-04",
        ),
        (
            "The Survivors",
            "2014-02-18",
            "The Survivors (Live)",
            "1982-04-01",
        ),
        (
            "Get Rhythm",
            "2021-08-01",
            "Get Rhythm (feat. The Tennessee Two)",
            "1969-01-01",
        ),
        (
            "Carryin' On With Johnny Cash And June Carter",
            "1967-08-01",
            "Carryin' On With Johnny Cash & June Carter",
            "1967-08-01",
        ),
        (
            "Johnny Cash Sings The Ballads Of The True West",
            "1965-09-01",
            "Sings the Ballads of the True West",
            "1965-09-01",
        ),
        (
            "The Lone Ranger",
            "2013-07-02",
            "The Lone Ranger (Original Motion Picture Score)",
            "2013-01-01",
        ),
        ("LIVE", "2023-03-03", "JOHNNY CASH LIVE", "2023-03-03"),
        (
            "Nevermind (Remastered)",
            "2011-09-27",
            "Nevermind (Deluxe) [Remastered]",
            "1991-09-24",
        ),
    ];
    for (deezer, day, theirs, their_day) in cases {
        let found = missing(
            "Johnny Cash",
            &listed(&[(deezer, "album", day)]),
            apple(&[(theirs, 12, their_day)]),
        );
        assert_eq!(titles(&found), Vec::<&str>::new(), "{theirs}");
    }
}

#[test]
fn another_record_of_a_like_name_or_day_is_missing() {
    let cases = [
        (
            "Use Your Illusion I",
            "1991-09-17",
            "Use Your Illusion II",
            "1991-09-17",
        ),
        (
            "Greatest Hits",
            "1995-03-01",
            "Greatest Hits (Live)",
            "2010-05-04",
        ),
        ("HABIBTI", "2026-02-01", "HABIBTI (FOMO)", "2026-05-01"),
        (
            "Invisible Touch",
            "1986-06-09",
            "Invisible Touch (2025 Mix)",
            "2025-03-07",
        ),
        ("Polygondwanaland", "2017-11-17", "Gumboot Soup", "2017-11-17"),
    ];
    for (deezer, day, theirs, their_day) in cases {
        let found = missing(
            "Somebody",
            &listed(&[(deezer, "album", day)]),
            apple(&[(theirs, 12, their_day)]),
        );
        assert_eq!(found.len(), 1, "{theirs}");
    }
}

#[test]
fn a_long_classical_title_said_another_way_is_not_missing() {
    let deezer = listed(&[
        (
            "Bach: The Three Sonatas for Viola da Gamba and Harpsichord, BWV 1027-1029 (Gould Remastered)",
            "album",
            "2015-09-11",
        ),
        (
            "Bach: The Goldberg Variations, BWV 988 (1981 Gould Remaster)",
            "album",
            "2007-08-24",
        ),
        (
            "Johnny Cash Sings the Songs That Made Him Famous",
            "album",
            "2011-08-01",
        ),
    ]);
    let theirs = apple(&[
        (
            "Bach: The Three Sonatas for Viola da Gamba and Keyboard, BWV 1027-1029 - Gould Remastered",
            12,
            "1974-01-01",
        ),
        (
            "Bach: Goldberg Variations, BWV 988 (1981 Recording)",
            33,
            "1982-01-01",
        ),
        ("Sings: The Songs That Made Him Famous", 17, "1958-11-13"),
        ("Bach: Toccatas, BWV 910-916", 9, "1980-01-01"),
        ("Bach: The Goldberg Variations, BWV 988 Remixes", 9, "1999-01-01"),
    ]);
    assert_eq!(
        titles(&missing("Glenn Gould", &deezer, theirs)),
        [
            "Bach: Toccatas, BWV 910-916",
            "Bach: The Goldberg Variations, BWV 988 Remixes"
        ]
    );
}

#[test]
fn one_record_apple_lists_twice_is_added_once_and_a_digital_45_is_a_single() {
    let releases = apple(&[
        ("Diamonds (Remix) - Single", 1, "2005-06-01"),
        ("Diamonds (Remix) [feat. JAY-Z] - Single", 1, "2005-06-01"),
        ("Paranoid", 5, "2009-01-01"),
        ("Paranoid (Deluxe)", 9, "2009-01-01"),
        (
            "That's All / Second Home By the Sea [Digital 45]",
            2,
            "1983-08-01",
        ),
    ]);
    let kept = one_of_each("Somebody", releases);
    assert_eq!(
        titles(&kept),
        [
            "Paranoid (Deluxe)",
            "That's All / Second Home By the Sea [Digital 45]",
            "Diamonds (Remix)"
        ]
    );
    assert_eq!(kept[1].hit.record_type.as_deref(), Some("single"));
}

#[test]
fn a_translated_catalog_adds_no_record_twice() {
    let deezer = listed(&[
        ("Jay", "album", "2009-01-23"),
        ("Fantasy", "album", "2008-03-03"),
        ("Mojito", "single", "2024-01-05"),
        ("Rice Field", "single", "2024-07-02"),
    ]);
    let theirs = apple_by(
        THEM,
        "Jay Chou",
        &[
            ("杰倫", 10, "2000-11-16"),
            ("范特西", 10, "2001-09-14"),
            ("稻香 - Single", 1, "2024-07-03"),
            ("Mojito - Single", 1, "2020-06-12"),
        ],
    );
    assert_eq!(titles(&missing("Jay Chou", &deezer, theirs)), Vec::<&str>::new());

    let one_script = listed(&[
        ("Группа крови", "album", "1988-01-05"),
        ("12_22", "album", "2022-12-22"),
    ]);
    let theirs = apple(&[
        ("Группа крови", 11, "1988-01-05"),
        ("Кино в Севкабеле (Live)", 15, "2021-05-28"),
    ]);
    assert_eq!(
        titles(&missing("Кино", &one_script, theirs)),
        ["Кино в Севкабеле (Live)"]
    );
}

#[test]
fn an_album_not_out_yet_and_a_cover_by_someone_else_are_left_out() {
    let deezer = listed(&[("The Dark Knight", "album", "2008-07-15")]);
    let mut theirs = apple(&[("The Next Level", 36, "2027-02-19")]);
    theirs.extend(apple_by(
        7,
        "Eliott Tordo Erhu & Hans Zimmer",
        &[("Now we are free - Single", 1, "2026-06-06")],
    ));
    theirs.extend(apple_by(
        8,
        "Lil Toe",
        &[("Pieces [feat. Hans Zimmer]", 9, "2018-02-23")],
    ));
    theirs.extend(apple_by(
        9,
        "Elton John, Tim Rice & Hans Zimmer",
        &[("The Lion King", 12, "1994-05-31")],
    ));
    assert_eq!(
        titles(&missing("Hans Zimmer", &deezer, theirs)),
        ["The Lion King"]
    );
}

#[test]
fn only_shared_releases_prove_an_artist_never_the_name() {
    let deezer = listed(&[
        ("Nevermind", "album", "1991-09-24"),
        ("Bleach", "album", "1989-06-15"),
        ("Greatest Hits", "compile", "2002-10-29"),
        ("Nirvana", "album", "2002-01-01"),
    ]);
    let score = |rows: &[(&str, i64, &str)]| shared_releases("Nirvana", &deezer, &apple(rows));

    assert!(score(&[("Nevermind", 12, "1991-09-24")]) >= PROVEN);
    assert!(
        score(&[
            ("Nevermind (Deluxe)", 12, "1991-01-01"),
            ("Bleach", 13, "1989-01-01")
        ]) >= PROVEN
    );
    assert!(score(&[("Local Anaesthetic", 2, "1971-01-01")]) < PROVEN);
    assert!(score(&[("Nirvana", 9, "2002-03-01"), ("Greatest Hits", 9, "2002-01-01")]) < PROVEN);
    assert!(score(&[("Bleach", 9, "2019-01-01")]) < PROVEN);

    let by_others = apple_by(5, "Somebody", &[("Nevermind", 12, "1991-09-24")]);
    assert_eq!(shared_releases("Nirvana", &deezer, &by_others), 0);
}

#[test]
fn a_search_lacks_an_album_only_when_no_row_carries_every_word() {
    let row = |title: &str, artist: &str| AlbumHit {
        title: title.into(),
        artist: artist.into(),
        ..Default::default()
    };
    let rows = [row("LEVELS", "Fame on Fire"), row("Café Covers", "Others")];
    assert!(!lacks_the_album("fame on fi", &rows));
    assert!(!lacks_the_album("cafe cov", &rows));
    assert!(!lacks_the_album("covers", &[]));
    assert!(lacks_the_album("fame on fire 2020 covers", &rows));

    let lacking = vec![
        row("2020 Covers", "Fame on Fire"),
        row("Levels (Deluxe)", "Fame on Fire"),
        row("Unrelated", "Fame"),
    ];
    let names = |rows: Vec<AlbumHit>| rows.into_iter().map(|row| row.title).collect::<Vec<_>>();
    assert_eq!(
        names(with_lacking_albums(
            "fame on fire 2020 cov",
            lacking,
            rows.to_vec(),
            2
        )),
        ["2020 Covers", "LEVELS"]
    );
}
