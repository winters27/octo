use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use serde_json::{Value, json};

use super::clean::{Tags, clean, pair};
use super::go_layer::{GoLayer, round_to_10ms};
use super::mappings::{ADDITIONAL_ROWS, ARTISTS_SPLIT, MAIN_ROWS, Mappings, ROLES_SPLIT};
use super::participants::{VARIOUS_ARTISTS_ID, VARIOUS_ARTISTS_MBID};
use super::text::{
    accents, for_sorting, for_sorting_no_article, go_atoi, go_parse_float, nullable_float, parse_date,
    parse_uuid, tag_number, title_case,
};
use super::{NavidromeDeriver, derive_key};
use crate::facts::{ArtistCredit, SongFacts};
use crate::ids::{VARIOUS_ARTISTS, artist_id, is_id_shape};
use crate::path::LibPath;
use crate::read::{AlbumSong, AudioProperties, Container, DeriveInput, Deriver, ExtractSource, RawRead};
use crate::rules::{LibraryRules, NavidromeSettings, newest_table};

const ARTICLES: &str = "The El La Los Las Le Les Os As O A";

fn rules() -> LibraryRules {
    LibraryRules::defaults(newest_table())
}

fn tags_of(entries: &[(&str, &[&str])]) -> Tags {
    entries
        .iter()
        .map(|(key, values)| {
            (
                (*key).to_owned(),
                values.iter().map(|value| (*value).to_owned()).collect(),
            )
        })
        .collect()
}

fn read_of(container: Container, entries: &[(&str, &[&str])]) -> RawRead {
    RawRead {
        container,
        source: ExtractSource::Rust,
        tags: tags_of(entries),
        audio: AudioProperties {
            duration_ms: 1005,
            bit_rate: 900,
            sample_rate: 44_100,
            bit_depth: Some(16),
            channels: 2,
            codec: String::new(),
        },
        has_picture: false,
        lyrics: BTreeMap::new(),
        picture_marks: None,
    }
}

fn derive(settings: &NavidromeSettings, path: &str, entries: &[(&str, &[&str])]) -> SongFacts {
    let raw = read_of(Container::Flac, entries);
    let path = LibPath::from_text(path);
    let input = DeriveInput {
        raw: &raw,
        navidrome_path: &path,
        navidrome_library_id: 1,
    };
    NavidromeDeriver::new()
        .derive(&input, settings, &rules())
        .expect("derives")
}

fn names(credits: &[ArtistCredit], role: &str) -> Vec<String> {
    credits
        .iter()
        .filter(|credit| credit.role == role)
        .map(|credit| credit.name.clone())
        .collect()
}

#[test]
fn accents_are_sanitizes_85_transliterations() {
    let changed = (0..=0x2ffff_u32)
        .filter_map(char::from_u32)
        .filter(|c| accents(&c.to_string()) != c.to_string())
        .count();
    assert_eq!(changed, 85);
    assert_eq!(accents("Ærøskøbing Straße"), "AEroskobing Strasse");
}

#[test]
fn sort_fields_drop_accents_case_quotes_and_articles() {
    assert_eq!(for_sorting("  Élan Vital "), "elan vital");
    assert_eq!(for_sorting("Guns \u{2018}N\u{2019} Roses"), "guns 'n' roses");
    assert_eq!(for_sorting_no_article("The Beatles", ARTICLES), "beatles");
    assert_eq!(for_sorting_no_article("Los Lobos", ARTICLES), "lobos");
    assert_eq!(
        for_sorting_no_article("A Tribe Called Quest", ARTICLES),
        "tribe called quest"
    );
    assert_eq!(for_sorting_no_article("Theater", ARTICLES), "theater");
    assert_eq!(for_sorting_no_article("The", ARTICLES), "the");
}

#[test]
fn title_case_gives_x_texts_answers() {
    let cases = [
        ("lead vocals", "Lead Vocals"),
        ("GUITAR", "Guitar"),
        ("1st violin", "1St Violin"),
        ("rock'n'roll", "Rock'n'roll"),
        ("a..b", "A..B"),
        ("a.b", "A.b"),
        ("drums (drum set)", "Drums (Drum Set)"),
        ("\u{df}tra\u{df}e", "Sstra\u{df}e"),
        ("\u{1c6}ungla", "\u{1c5}ungla"),
        (
            "\u{3a3}\u{391}\u{3a3} \u{3c3}\u{3b1}\u{3c2}",
            "\u{3a3}\u{3b1}\u{3c2} \u{3a3}\u{3b1}\u{3c2}",
        ),
        ("x-ray", "X-Ray"),
        ("o\u{2019}neil", "O\u{2019}neil"),
        ("\u{65e5}\u{672c}a", "\u{65e5}\u{672c}A"),
        ("a:b", "A:b"),
        ("\u{fb01}re", "Fire"),
        ("\u{e9}lan vital", "\u{c9}lan Vital"),
        ("a_b", "A_b"),
        ("a1b", "A1b"),
        ("", ""),
    ];
    for (input, expected) in cases {
        assert_eq!(title_case(input), expected, "{input:?}");
    }
}

#[test]
fn floats_parse_as_strconv_does() {
    let cases: [(&str, Option<f64>); 24] = [
        ("1_000", Some(1000.0)),
        ("1_000.5", Some(1000.5)),
        ("0x1p-2", Some(0.25)),
        ("0x_1p0", Some(1.0)),
        ("0x1.8p1", Some(3.0)),
        ("0x1", None),
        ("+nan", None),
        ("nan", Some(f64::NAN)),
        ("NaN", Some(f64::NAN)),
        ("-Inf", Some(f64::NEG_INFINITY)),
        ("infinity", Some(f64::INFINITY)),
        ("+Infinity", Some(f64::INFINITY)),
        ("infin", None),
        (".5", Some(0.5)),
        ("5.", Some(5.0)),
        ("1e", None),
        ("1e+5", Some(100_000.0)),
        (" 1", None),
        ("1e400", None),
        ("-0", Some(0.0)),
        ("1E5", Some(100_000.0)),
        ("0X1P4", Some(16.0)),
        ("1__0", None),
        ("_1", None),
    ];
    for (input, expected) in cases {
        let found = go_parse_float(input);
        let same = match (found, expected) {
            (None, None) => true,
            (Some(a), Some(b)) => a == b || (a.is_nan() && b.is_nan()),
            _ => false,
        };
        assert!(same, "{input:?}: {found:?}, expected {expected:?}");
    }
    assert_eq!(nullable_float("inf"), None);
    assert_eq!(nullable_float("nan"), None);
    assert_eq!(nullable_float("-6.5"), Some(-6.5));
}

#[test]
fn integers_parse_as_strconv_and_navidrome_do() {
    assert_eq!(go_atoi("+5"), Some(5));
    assert_eq!(go_atoi("-5"), Some(-5));
    assert_eq!(go_atoi("1_000"), None);
    assert_eq!(go_atoi(""), None);
    assert_eq!(tag_number("07"), 7);
    assert_eq!(tag_number("-1"), 0);
    assert_eq!(tag_number("2147483648"), 0);
    assert_eq!(tag_number("x"), 0);
}

#[test]
fn dates_keep_a_whole_date_or_the_first_year() {
    let cases = [
        ("", ""),
        ("199", ""),
        ("2020", "2020"),
        ("1999 remaster", "1999"),
        ("2020-05-17", "2020-05-17"),
        ("2020-05", "2020-05"),
        ("2020-02-30", "2020"),
        ("2024-02-29", "2024-02-29"),
        ("2023-02-29", "2023"),
        ("2020-13", "2020"),
        ("2020-00-10", "2020"),
        ("2021-05-17T10:00:00Z", "2021-05-17"),
        ("abcd", ""),
        ("x1234", "1234"),
        ("3000", ""),
        ("0999-01-01", ""),
    ];
    for (input, expected) in cases {
        assert_eq!(parse_date(input), expected, "{input:?}");
    }
}

#[test]
fn uuids_take_their_canonical_form() {
    let canonical = "c2404208-9e35-458b-b0b6-40f5337f7ed1";
    for input in [
        "C2404208-9E35-458B-B0B6-40F5337F7ED1",
        "{c2404208-9e35-458b-b0b6-40f5337f7ed1}",
        "(c2404208-9e35-458b-b0b6-40f5337f7ed1]",
        "urn:uuid:c2404208-9e35-458b-b0b6-40f5337f7ed1",
        "URN:UUID:c2404208-9e35-458b-b0b6-40f5337f7ed1",
        "c24042089e35458bb0b640f5337f7ed1",
    ] {
        assert_eq!(parse_uuid(input).as_deref(), Some(canonical), "{input}");
    }
    for input in [
        "c2404208-9e35-458b-b0b6-40f5337f7ed",
        "g2404208-9e35-458b-b0b6-40f5337f7ed1",
        "c2404208x9e35-458b-b0b6-40f5337f7ed1",
        "urx:uuid:c2404208-9e35-458b-b0b6-40f5337f7ed1",
    ] {
        assert_eq!(parse_uuid(input), None, "{input}");
    }
}

#[test]
fn the_mappings_table_is_navidromes_yaml() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/derive/mappings.expected.json");
    let expected: Value = serde_json::from_str(&std::fs::read_to_string(path).expect("reads")).expect("JSON");
    let strings = |value: Option<&Value>| -> Option<Vec<String>> {
        value.and_then(Value::as_array).map(|items| {
            items
                .iter()
                .map(|item| item.as_str().expect("a string").to_owned())
                .collect()
        })
    };
    let owned = |items: &[&str]| -> Vec<String> { items.iter().map(|s| (*s).to_owned()).collect() };
    for (section, rows, count) in [("main", MAIN_ROWS, 66), ("additional", ADDITIONAL_ROWS, 23)] {
        let table = expected[section].as_object().expect("a section");
        assert_eq!((table.len(), rows.len()), (count, count), "{section}");
        for row in rows {
            let conf = table.get(row.name).expect("the row is in the yaml");
            assert_eq!(
                strings(conf.get("aliases")),
                Some(owned(row.aliases)),
                "{}",
                row.name
            );
            assert_eq!(conf["type"].as_str().unwrap_or(""), row.kind, "{}", row.name);
            assert_eq!(
                conf["maxLength"].as_u64().unwrap_or(0),
                row.max_length as u64,
                "{}",
                row.name
            );
            assert_eq!(strings(conf.get("split")), row.split.map(owned), "{}", row.name);
            assert_eq!(
                conf["album"].as_bool().unwrap_or(false),
                row.album,
                "{}",
                row.name
            );
        }
    }
    assert_eq!(
        strings(expected["artists"].get("split")),
        Some(owned(ARTISTS_SPLIT))
    );
    assert_eq!(strings(expected["roles"].get("split")), Some(owned(ROLES_SPLIT)));
}

#[test]
fn split_exceptions_protect_word_bounded_names_longest_first() {
    let settings = NavidromeSettings {
        artist_split_exceptions: vec![
            "AC/DC".to_owned(),
            " ".to_owned(),
            "Simon / Garfunkel".to_owned(),
            "Simon / Garfunkel / Duo".to_owned(),
        ],
        ..NavidromeSettings::default()
    };
    let mappings = Mappings::build(&settings);
    let composer = mappings.with_exceptions("composer", &mappings.roles);
    let split = |conf: &super::mappings::TagConf, value: &str| conf.split_values(&[value.to_owned()]);
    assert_eq!(split(&composer, "AC/DC/Queen"), ["AC/DC", "Queen"]);
    assert_eq!(split(&composer, "ac/dc; Queen"), ["ac/dc", "Queen"]);
    assert_eq!(split(&composer, "XAC/DC/Queen"), ["XAC", "DC", "Queen"]);
    let artist = mappings.with_exceptions("artist", &mappings.artists);
    assert_eq!(
        split(&artist, "Simon / Garfunkel / Duo / Queen"),
        ["Simon / Garfunkel / Duo", "Queen"]
    );
    let genre = mappings.with_exceptions("genre", &mappings.all["genre"]);
    assert_eq!(split(&genre, "AC/DC"), ["AC", "DC"]);
    let plain = Mappings::build(&NavidromeSettings::default());
    let composer = plain.with_exceptions("composer", &plain.roles);
    assert_eq!(split(&composer, "AC/DC/Queen"), ["AC", "DC", "Queen"]);
}

#[test]
fn tags_settings_and_genre_separators_change_the_mappings() {
    let entries: &[(&str, &[&str])] = &[
        ("GENRE", &["Rock|Pop/Jazz"]),
        ("COMMENT", &["note"]),
        ("MYTAG", &["v"]),
        ("MOOD", &["1,2,x"]),
    ];
    let with = |separators: &str, tags: Value| -> SongFacts {
        let settings = NavidromeSettings {
            genre_separators: separators.to_owned(),
            tags,
            ..NavidromeSettings::default()
        };
        derive(&settings, "a.flac", entries)
    };
    assert_eq!(with("|", json!({})).genres, ["Rock", "Pop/Jazz"]);
    assert_eq!(
        with("|", json!({"genre": {"aliases": ["genre"]}})).genres,
        ["Rock|Pop", "Jazz"]
    );
    assert_eq!(
        with("|", json!({"genre": {"split": []}})).genres,
        ["Rock|Pop/Jazz"]
    );
    let changed = with(
        "",
        json!({
            "comment": {"ignore": true},
            "mytag": {"Aliases": ["MYTAG"], "album": true},
            "mood": {"type": "int", "split": [","]},
        }),
    );
    assert_eq!(changed.comment, "");
    assert_eq!(changed.tags["mytag"], ["v"]);
    // Navidrome drops the split of a non-string tag but keeps the pattern its setting compiled.
    assert_eq!(changed.tags["mood"], ["1", "2"]);
    let mappings = Mappings::build(&NavidromeSettings {
        tags: json!({"mood": {"type": "int", "split": [","]}, "mytag": {"album": true}}),
        ..NavidromeSettings::default()
    });
    assert!(mappings.main["mood"].split.is_none());
    assert!(mappings.is_album_level("mytag"));
}

#[test]
fn cleaning_pairs_dedupes_and_checks_types() {
    let mappings = Mappings::build(&NavidromeSettings::default());
    let long_comment = format!("a{}", "\u{e9}".repeat(2048));
    let raw = tags_of(&[
        ("performer:guitar", &["Ann"]),
        ("PERFORMER", &["Bob (drums (drum set) and organ)", "Cy"]),
        ("lyrics:eng", &["la"]),
        ("unsyncedlyrics", &["(intro) words"]),
        ("musicbrainz_albumid", &["{C2404208-9E35-458B-B0B6-40F5337F7ED1}"]),
        ("artist", &["A", "", "A", "B"]),
        ("date", &["2020-02-30"]),
        ("comment", &[long_comment.as_str()]),
        ("not_mapped", &["x"]),
    ]);
    let tags = clean(&raw, &mappings);
    assert_eq!(
        tags["performer"],
        [
            pair("guitar", "Ann"),
            pair("drums (drum set) and organ", "Bob"),
            pair("", "Cy"),
        ]
    );
    assert_eq!(tags["lyrics"], [pair("eng", "la"), pair("xxx", "(intro) words")]);
    assert_eq!(
        tags["musicbrainz_albumid"],
        ["c2404208-9e35-458b-b0b6-40f5337f7ed1"]
    );
    assert_eq!(tags["artist"], ["A", "B"]);
    assert_eq!(tags["recordingdate"], ["2020"]);
    assert_eq!(tags["comment"][0].len(), 4095);
    assert!(!tags.contains_key("not_mapped"));
}

#[test]
fn the_go_layer_folds_raw_tags_tuples_lyrics_and_tipl() {
    let mut mp3 = read_of(
        Container::Mpeg,
        &[
            ("TRACKNUMBER", &["3/12"]),
            ("DISCNUMBER", &["1"]),
            ("LYRICS", &["plain"]),
            (
                "TIPL",
                &["arranger Andrew Powell engineer Chris Blair engineer Pat Stapley producer Eric Woolfson"],
            ),
            ("TMCL", &["x"]),
            ("raw\tTIT2", &["t"]),
        ],
    );
    mp3.lyrics
        .insert("raw\tUSLT:eng".to_owned(), vec!["sung".to_owned()]);
    let layer = GoLayer::from_raw(&mp3);
    let expected = tags_of(&[
        ("tracknumber", &["3"]),
        ("tracktotal", &["12"]),
        ("discnumber", &["1"]),
        ("lyrics:eng", &["sung"]),
        ("arranger", &["Andrew Powell"]),
        ("engineer", &["Chris Blair", "Pat Stapley"]),
        ("producer", &["Eric Woolfson"]),
    ]);
    assert_eq!(layer.tags, expected);
    assert_eq!(layer.duration_ms, 1010);

    let mp4 = read_of(
        Container::Mp4,
        &[
            ("TITLE", &["a"]),
            ("LYRICS", &["words"]),
            ("raw\t----:com.apple.iTunes:MOOD", &["calm"]),
            ("raw\t----:com.apple.iTunes:TITLE", &["b"]),
            ("raw\t\u{a9}nam", &["c"]),
        ],
    );
    let layer = GoLayer::from_raw(&mp4);
    let expected = tags_of(&[
        ("title", &["a"]),
        ("lyrics:xxx", &["words"]),
        ("mood", &["calm"]),
        ("\u{a9}nam", &["c"]),
    ]);
    assert_eq!(layer.tags, expected);

    let flac = read_of(Container::Flac, &[("raw\tTITLE", &["ignored"])]);
    assert!(GoLayer::from_raw(&flac).tags.is_empty());
    assert_eq!(
        [0, 4, 5, 24, 25, 1004, 1005].map(round_to_10ms),
        [0, 0, 10, 20, 30, 1000, 1010]
    );
}

#[test]
fn a_song_derives_navidromes_fields() {
    let entries: &[(&str, &[&str])] = &[
        ("ALBUM", &["The Album"]),
        ("ALBUMVERSION", &["Deluxe"]),
        ("ARTIST", &["Ann feat. Bob"]),
        ("BPM", &["120.5"]),
        ("COMPILATION", &["1"]),
        ("COMPOSER", &["Dee/Eve"]),
        ("DATE", &["2001-03-04"]),
        ("DISCNUMBER", &["2"]),
        ("GENRE", &["Rock; Pop"]),
        ("ITUNESADVISORY", &["4"]),
        ("ORIGINALDATE", &["1999"]),
        ("PERFORMER", &["Cy (guitar)"]),
        ("R128_ALBUM_GAIN", &["-512"]),
        ("REPLAYGAIN_TRACK_GAIN", &["-6.5 dB"]),
        ("TRACKNUMBER", &["3/12"]),
    ];
    let settings = NavidromeSettings::default();
    let song = derive(&settings, "Music/Artist/01 - Song.flac", entries);
    assert_eq!(song.title, "01 - Song");
    assert_eq!(song.order_title, "01 - song");
    assert_eq!(song.album, "The Album");
    assert_eq!(song.order_album_name, "album");
    assert_eq!(song.artist, "Ann feat. Bob");
    assert_eq!(names(&song.credits, "artist"), ["Ann", "Bob"]);
    assert_eq!(song.artist_id, artist_id("Ann"));
    assert_eq!(song.album_artist, VARIOUS_ARTISTS);
    assert_eq!(song.album_artist_id, artist_id(VARIOUS_ARTISTS));
    let album_artist = song
        .credits
        .iter()
        .find(|c| c.role == "albumartist")
        .expect("credited");
    assert_eq!(album_artist.mbz_artist_id, VARIOUS_ARTISTS_MBID);
    assert_eq!(names(&song.credits, "composer"), ["Dee", "Eve"]);
    let performer = song
        .credits
        .iter()
        .find(|c| c.role == "performer")
        .expect("credited");
    assert_eq!(
        (performer.name.as_str(), performer.sub_role.as_str()),
        ("Cy", "Guitar")
    );
    let roles: Vec<&str> = song.credits.iter().map(|c| c.role.as_str()).collect();
    assert_eq!(
        roles,
        [
            "albumartist",
            "artist",
            "artist",
            "composer",
            "composer",
            "performer"
        ]
    );
    assert_eq!((song.year, song.date.as_str()), (1999, "1999"));
    assert_eq!((song.original_year, song.original_date.as_str()), (1999, "1999"));
    assert_eq!(
        (song.release_year, song.release_date.as_str()),
        (2001, "2001-03-04")
    );
    assert_eq!((song.track_number, song.disc_number), (3, 2));
    assert_eq!(song.bpm, Some(121));
    assert_eq!(song.rg_track_gain, Some(-6.5));
    assert_eq!(song.rg_album_gain, Some(3.0));
    assert_eq!(song.explicit_status, "e");
    assert_eq!(song.genres, ["Rock", "Pop"]);
    assert_eq!(song.genre, "Rock");
    assert!(song.compilation);
    assert_eq!(song.suffix, "flac");
    assert_eq!(song.duration, 1.01_f32);
    assert_eq!(song.bit_depth, Some(16));
    assert_eq!(song.lyrics, "[]");
    assert_eq!(song.tags["tracktotal"], ["12"]);
    assert_eq!(song.tags["albumversion"], ["Deluxe"]);
    assert!(!song.tags.contains_key("artist") && !song.tags.contains_key("title"));
    assert!(is_id_shape(&song.track_pid) && is_id_shape(&song.album_id));

    let mut other_version = entries.to_vec();
    other_version[1] = ("ALBUMVERSION", &["Remaster"]);
    let other = derive(&settings, "Music/Artist/01 - Song.flac", &other_version);
    assert_ne!(other.album_id, song.album_id);

    let bare = derive(&settings, "a/Track.MP3", &[]);
    assert_eq!(bare.title, "Track");
    assert_eq!(bare.suffix, "mp3");
    assert_eq!(bare.album, "[Unknown Album]");
    assert_eq!(
        (bare.artist.as_str(), bare.album_artist.as_str()),
        ("[Unknown Artist]", "[Unknown Artist]")
    );
    assert_eq!(names(&bare.credits, "albumartist"), ["[Unknown Artist]"]);
}

#[test]
fn derive_key_holds_what_derivation_reads() {
    let settings = NavidromeSettings::default();
    let rules = rules();
    let base = derive_key(&settings, &rules);
    assert!(base.starts_with("1:"));
    let changed = |change: fn(&mut NavidromeSettings)| {
        let mut changed = settings.clone();
        change(&mut changed);
        derive_key(&changed, &rules)
    };
    assert_ne!(changed(|s| s.artist_joiner = " / ".to_owned()), base);
    assert_ne!(changed(|s| s.ignored_articles = "The".to_owned()), base);
    assert_ne!(changed(|s| s.genre_separators = ";".to_owned()), base);
    assert_ne!(
        changed(|s| s.artist_split_exceptions = vec!["AC/DC".to_owned()]),
        base
    );
    assert_ne!(changed(|s| s.tags = json!({"genre": {"split": []}})), base);
    assert_eq!(changed(|s| s.prefer_sort_tags = true), base);
    assert_eq!(changed(|s| s.append_subtitle = false), base);
    let mut grouped = rules.clone();
    grouped.group_album_releases = true;
    assert_ne!(derive_key(&settings, &grouped), base);
    let mut legacy = rules.clone();
    legacy.album = "album_legacy".to_owned();
    assert_ne!(derive_key(&settings, &legacy), base);
    let one: Value = serde_json::from_str(r#"{"genre": {"split": [";"], "album": true}}"#).expect("JSON");
    let two: Value = serde_json::from_str(r#"{"genre": {"album": true, "split": [";"]}}"#).expect("JSON");
    let with = |tags: Value| {
        derive_key(
            &NavidromeSettings {
                tags,
                ..NavidromeSettings::default()
            },
            &rules,
        )
    };
    assert_eq!(with(one), with(two));
}

#[test]
fn the_deriver_keeps_its_mappings_until_their_settings_change() {
    let deriver = NavidromeDeriver::new();
    let settings = NavidromeSettings::default();
    let first = deriver.mappings(&settings);
    assert!(Arc::ptr_eq(&first, &deriver.mappings(&settings)));
    let joiner = NavidromeSettings {
        artist_joiner: " / ".to_owned(),
        ..NavidromeSettings::default()
    };
    assert!(Arc::ptr_eq(&first, &deriver.mappings(&joiner)));
    let tags = NavidromeSettings {
        tags: json!({"comment": {"ignore": true}}),
        ..NavidromeSettings::default()
    };
    assert!(!Arc::ptr_eq(&first, &deriver.mappings(&tags)));
}

fn credit(role: &str, name: &str, id: &str) -> ArtistCredit {
    ArtistCredit {
        role: role.to_owned(),
        name: name.to_owned(),
        artist_id: id.to_owned(),
        ..ArtistCredit::default()
    }
}

fn album_songs() -> [SongFacts; 3] {
    let a = SongFacts {
        album: "Name".to_owned(),
        album_artist: "AB".to_owned(),
        album_artist_id: "id-ab".to_owned(),
        year: 1999,
        date: "1999".to_owned(),
        comment: "c".to_owned(),
        mbz_album_id: "m2".to_owned(),
        rg_album_gain: Some(1.0),
        disc_number: 2,
        has_cover_art: true,
        duration: 2.25,
        tags: tags_of(&[("genre", &["Pop", "Jazz"])]),
        credits: vec![
            credit("albumartist", "AB", "id-ab"),
            credit("artist", "A1", "id-a1"),
        ],
        ..SongFacts::default()
    };
    let b = SongFacts {
        album: "Old Name".to_owned(),
        album_artist: "AA".to_owned(),
        album_artist_id: "id-aa".to_owned(),
        year: 2001,
        date: "2001".to_owned(),
        comment: "c".to_owned(),
        mbz_album_id: "m1".to_owned(),
        rg_album_gain: Some(1.0),
        disc_number: 1,
        has_cover_art: true,
        explicit_status: "c".to_owned(),
        duration: 1.5,
        tags: tags_of(&[
            ("genre", &["Rock", "pop"]),
            ("media", &["CD"]),
            ("title", &["no"]),
        ]),
        credits: vec![
            credit("albumartist", "AA", "id-aa"),
            credit("artist", "A1", "id-a1"),
        ],
        ..SongFacts::default()
    };
    let c = SongFacts {
        album: "Name C".to_owned(),
        album_artist: "AC".to_owned(),
        album_artist_id: "id-ac".to_owned(),
        comment: "c".to_owned(),
        mbz_album_id: "m1".to_owned(),
        disc_number: 1,
        has_cover_art: true,
        explicit_status: "e".to_owned(),
        duration: 0.25,
        tags: tags_of(&[("genre", &["Jazz"])]),
        credits: vec![credit("artist", "A2", "id-a2")],
        ..SongFacts::default()
    };
    [a, b, c]
}

#[test]
fn an_album_aggregates_its_songs_as_navidrome_does() {
    let [a, b, c] = album_songs();
    let paths = [
        LibPath::from_text("x/a.flac"),
        LibPath::from_text("x/b.flac"),
        LibPath::from_text("y/c.flac"),
    ];
    let songs = [
        AlbumSong {
            facts: &c,
            navidrome_path: &paths[2],
            folder_id: "f2",
            size: 30,
        },
        AlbumSong {
            facts: &b,
            navidrome_path: &paths[1],
            folder_id: "f1",
            size: 20,
        },
        AlbumSong {
            facts: &a,
            navidrome_path: &paths[0],
            folder_id: "f1",
            size: 10,
        },
    ];
    let deriver = NavidromeDeriver::new();
    let settings = NavidromeSettings::default();
    let album = deriver.album_of(&songs, &settings);
    assert_eq!(album.name, "Name C");
    assert_eq!(
        (album.album_artist.as_str(), album.album_artist_id.as_str()),
        ("AC", "id-ac")
    );
    assert_eq!(album.song_count, 3);
    assert_eq!(album.duration, 4.0);
    assert_eq!(album.size, 60);
    assert_eq!(
        album.discs,
        BTreeMap::from([(1, String::new()), (2, String::new())])
    );
    assert_eq!((album.min_year, album.max_year), (1999, 2001));
    assert_eq!(album.date, "");
    assert_eq!(album.comment, "c");
    assert_eq!(album.mbz_album_id, "m1");
    assert_eq!(album.rg_album_gain, Some(1.0));
    assert_eq!(album.explicit_status, "e");
    assert_eq!(album.embed_art_path, Some(LibPath::from_text("x/b.flac")));
    assert_eq!(album.folder_ids, ["f1", "f2"]);
    assert_eq!(album.genres, ["pop", "Jazz", "Rock"]);
    assert_eq!(album.genre, "pop");
    assert_eq!(
        album.tags,
        tags_of(&[("genre", &["pop", "Jazz", "Rock"]), ("media", &["CD"])])
    );
    assert_eq!(names(&album.credits, "albumartist"), ["AB", "AA"]);
    assert_eq!(names(&album.credits, "artist"), ["A1", "A2"]);
    assert!(!album.compilation);

    let compiled = SongFacts {
        compilation: true,
        ..b.clone()
    };
    let songs = [
        AlbumSong {
            facts: &a,
            navidrome_path: &paths[0],
            folder_id: "f1",
            size: 10,
        },
        AlbumSong {
            facts: &compiled,
            navidrome_path: &paths[1],
            folder_id: "f1",
            size: 20,
        },
    ];
    let album = deriver.album_of(&songs, &settings);
    assert!(album.compilation);
    assert_eq!(
        (album.album_artist.as_str(), album.album_artist_id.as_str()),
        (VARIOUS_ARTISTS, VARIOUS_ARTISTS_ID)
    );

    let no_album_artist = SongFacts {
        album_artist_id: String::new(),
        ..c.clone()
    };
    let songs = [AlbumSong {
        facts: &no_album_artist,
        navidrome_path: &paths[2],
        folder_id: "f2",
        size: 1,
    }];
    let album = deriver.album_of(&songs, &settings);
    assert_eq!(
        (album.album_artist.as_str(), album.album_artist_id.as_str()),
        ("A2", "id-a2")
    );
    assert_eq!(album.discs, BTreeMap::from([(1, String::new())]));
    assert_eq!(deriver.album_of(&[], &settings), Default::default());
}
