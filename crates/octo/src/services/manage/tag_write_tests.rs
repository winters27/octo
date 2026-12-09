//! The field table: what `set` accepts, what each field writes, and what reads back through the
//! scanner's own extractor.

use std::io::Cursor;
use std::path::Path;

use octo_media::tags::TagFile;
use serde_json::{Value, json};

use super::rules_sql::ListKind;
use super::tag_write::{
    ALBUM_KEYS, SetValue, TAG_KEYS, TagValues, apply_set, editable_suffix, parse_restore, parse_set,
    read_values, set_to_value, spare_extractor, year_only_fields,
};

fn fixture(name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../octo-library/testdata/taglib")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// The bytes after a leading ID3v2 tag.
fn without_id3v2(bytes: Vec<u8>) -> Vec<u8> {
    if bytes.len() >= 10 && &bytes[..3] == b"ID3" {
        let size = bytes[6..10]
            .iter()
            .fold(0usize, |sum, byte| (sum << 7) | usize::from(*byte));
        let footer = if bytes[5] & 0x10 != 0 { 10 } else { 0 };
        bytes[10 + size + footer..].to_vec()
    } else {
        bytes
    }
}

/// An ID3v2.3 tag holding a title, with 1 KiB of padding, in front of `audio`.
fn with_id3v23(audio: Vec<u8>) -> Vec<u8> {
    let title = b"Old";
    let mut frames = b"TIT2".to_vec();
    frames.extend_from_slice(&((title.len() + 1) as u32).to_be_bytes());
    frames.extend_from_slice(&[0, 0, 0]);
    frames.extend_from_slice(title);
    frames.resize(frames.len() + 1024, 0);
    let size = frames.len() as u32;
    let mut out = b"ID3\x03\x00\x00".to_vec();
    out.extend_from_slice(&[
        ((size >> 21) & 0x7f) as u8,
        ((size >> 14) & 0x7f) as u8,
        ((size >> 7) & 0x7f) as u8,
        (size & 0x7f) as u8,
    ]);
    out.extend_from_slice(&frames);
    out.extend_from_slice(&audio);
    out
}

/// `set` applied to a copy of the file in memory and saved.
fn edited(name: &str, bytes: Vec<u8>, set: &Value) -> Vec<u8> {
    let fields = parse_set(ListKind::Song, set).expect("the set is valid");
    let mut cursor = Cursor::new(bytes);
    let mut file = TagFile::open_handle(Path::new(name), &mut cursor).expect("tags open");
    apply_set(&mut file, &fields).expect("applies");
    file.save_to_handle(&mut cursor).expect("saves");
    cursor.into_inner()
}

fn read(name: &str, bytes: Vec<u8>) -> TagValues {
    let mut cursor = Cursor::new(bytes);
    read_values(&*spare_extractor(), &mut cursor, Path::new(name)).expect("reads back")
}

fn every_field() -> Value {
    json!({
        "title": "Octo Title",
        "artist": ["Artist A", "Artist B"],
        "albumartist": ["Album Artist"],
        "album": "Octo Album",
        "track": 3,
        "disc": 2,
        "year": 1999,
        "originaldate": "1998-04-05",
        "genre": ["Octo Test Genre", "Second Test Genre"],
        "composer": ["Composer One"],
        "lyricist": ["Lyricist One"],
        "bpm": 128,
        "explicitstatus": "explicit",
        "compilation": true,
        "label": "Octo Label",
        "isrc": "USRC17607839",
        "comment": "Edited in Octo"
    })
}

#[test]
fn every_field_reads_back_on_flac_ogg_opus_and_mp3() {
    let files = [
        ("a.flac", fixture("eg.flac")),
        ("a.ogg", fixture("eg.ogg")),
        ("a.opus", fixture("eg.opus")),
        ("a.mp3", without_id3v2(fixture("eg.mp3"))),
    ];
    let set = every_field();
    for (name, bytes) in files {
        let back = read(name, edited(name, bytes, &set));
        for key in TAG_KEYS {
            assert_eq!(back.get(key), set.get(key), "{name}: {key} reads back as written");
        }
    }
}

#[test]
fn bpm_on_vorbis_comments_reads_back() {
    for name in ["eg.flac", "eg.ogg", "eg.opus"] {
        let back = read(name, edited(name, fixture(name), &json!({ "bpm": 140 })));
        assert_eq!(
            back["bpm"],
            json!(140),
            "{name}: BPM is the field the scanner reads"
        );
    }
}

#[test]
fn two_artists_on_id3v2_3_read_back_as_two_credits() {
    let bytes = with_id3v23(without_id3v2(fixture("eg.mp3")));
    let set = json!({ "artist": ["Artist A", "Artist B"], "albumartist": ["One", "Two"] });
    let back = read("a.mp3", edited("a.mp3", bytes, &set));
    assert_eq!(back["artist"], json!(["Artist A", "Artist B"]));
    assert_eq!(back["albumartist"], json!(["One", "Two"]));
}

#[test]
fn an_original_date_on_id3v2_3_keeps_the_year_and_says_so() {
    let bytes = with_id3v23(without_id3v2(fixture("eg.mp3")));
    let mut cursor = Cursor::new(bytes.clone());
    let file = TagFile::open_handle(Path::new("a.mp3"), &mut cursor).expect("tags open");
    assert_eq!(year_only_fields(&file), vec!["originaldate"]);
    let back = read(
        "a.mp3",
        edited("a.mp3", bytes, &json!({ "originaldate": "1998-04-05" })),
    );
    assert_eq!(back["originaldate"], json!("1998"));
    let mut flac = Cursor::new(fixture("eg.flac"));
    let file = TagFile::open_handle(Path::new("a.flac"), &mut flac).expect("tags open");
    assert!(
        year_only_fields(&file).is_empty(),
        "a Vorbis comment keeps the whole date"
    );
}

#[test]
fn empty_values_clear_each_field() {
    let set = every_field();
    let cleared = json!({
        "title": "", "artist": [], "albumartist": "", "album": "", "track": "", "disc": null,
        "year": "", "originaldate": "", "genre": [], "composer": [], "lyricist": "", "bpm": "",
        "explicitstatus": "", "compilation": false, "label": "", "isrc": "", "comment": ""
    });
    for name in ["eg.flac", "eg.ogg"] {
        let full = edited(name, fixture(name), &set);
        let back = read(name, edited(name, full, &cleared));
        for key in ["artist", "albumartist", "genre", "composer", "lyricist"] {
            assert_eq!(back[key], json!([]), "{name}: {key} is cleared");
        }
        for key in ["track", "disc", "year", "bpm"] {
            assert_eq!(back[key], Value::Null, "{name}: {key} is cleared");
        }
        for key in [
            "title",
            "album",
            "originaldate",
            "explicitstatus",
            "label",
            "isrc",
            "comment",
        ] {
            assert_eq!(back[key], json!(""), "{name}: {key} is cleared");
        }
        assert_eq!(back["compilation"], json!(false));
    }
}

#[test]
fn a_set_is_checked_with_words() {
    let words = |kind: ListKind, set: Value| parse_set(kind, &set).expect_err("refused").message;
    assert_eq!(
        words(ListKind::Song, json!({})),
        "Choose at least one field to change."
    );
    assert_eq!(
        words(ListKind::Song, json!(["title"])),
        "The changes must be a JSON object of tag names and values."
    );
    assert_eq!(
        words(ListKind::Song, json!({ "mood": "x" })),
        "Octo can't change a tag named \"mood\"."
    );
    assert_eq!(
        words(ListKind::Album, json!({ "title": "x" })),
        "Title can't be changed for a whole album. Open its songs to change it."
    );
    assert_eq!(
        words(ListKind::Artist, json!({ "artist": "x" })),
        "Artists are changed by merging, splitting or their picture, not by tags."
    );
    assert_eq!(
        words(ListKind::Song, json!({ "track": -1 })),
        "Track must be a whole number from 0 to 999."
    );
    assert_eq!(
        words(ListKind::Song, json!({ "year": "19x9" })),
        "Year must be a whole number from 0 to 9999."
    );
    assert_eq!(
        words(ListKind::Song, json!({ "originaldate": "1998-13-01" })),
        "Original date must look like 2001, 2001-05 or 2001-05-03."
    );
    assert_eq!(
        words(ListKind::Song, json!({ "explicitstatus": "yes" })),
        "Explicit must be Explicit, Clean or Not set."
    );
    assert_eq!(
        words(ListKind::Song, json!({ "compilation": 2 })),
        "Part of a compilation must be on or off."
    );
    assert_eq!(
        words(ListKind::Song, json!({ "title": 5 })),
        "Title must be text."
    );
    assert_eq!(
        words(ListKind::Song, json!({ "genre": [1] })),
        "Genre must be text or a list of text."
    );
    let error = parse_set(ListKind::Song, &json!({ "title": 5 })).expect_err("refused");
    assert_eq!((error.code, error.octo_code), (10, "set_invalid"));
}

#[test]
fn a_set_keeps_the_table_order_trims_and_round_trips() {
    let fields = parse_set(
        ListKind::Song,
        &json!({ "comment": " hi ", "artist": [" A ", "A", "", "B"], "title": "T", "track": "07" }),
    )
    .expect("valid");
    let keys: Vec<&str> = fields.iter().map(|field| field.key).collect();
    assert_eq!(keys, vec!["title", "artist", "track", "comment"]);
    assert_eq!(
        fields[1].value,
        SetValue::Many(vec!["A".to_string(), "B".to_string()])
    );
    assert_eq!(fields[2].value, SetValue::Number(7));
    assert_eq!(
        parse_set(ListKind::Song, &set_to_value(&fields)).expect("valid"),
        fields
    );
    let album = parse_set(ListKind::Album, &json!({ "album": "X", "label": "" })).expect("album keys");
    assert!(album.iter().all(|field| ALBUM_KEYS.contains(&field.key)));
}

#[test]
fn tag_keys_are_lower_case_from_the_table_through_read_back() {
    for key in TAG_KEYS.iter().chain(ALBUM_KEYS.iter()) {
        assert_eq!(
            *key,
            key.to_ascii_lowercase().as_str(),
            "the table's {key} is lower-case"
        );
    }
    let fields = parse_set(
        ListKind::Song,
        &json!({ "AlbumArtist": ["Band"], " Title ": "T", "BPM": 90 }),
    )
    .expect("keys match the table whatever their case");
    let keys: Vec<&str> = fields.iter().map(|field| field.key).collect();
    assert_eq!(keys, vec!["title", "albumartist", "bpm"]);
    let stored = set_to_value(&fields);
    let stored = stored.as_object().expect("an object");
    assert!(
        stored.keys().all(|key| *key == key.to_ascii_lowercase()),
        "the stored set is lower-case"
    );
    assert_eq!(
        parse_set(
            ListKind::Song,
            &json!({ "albumartist": ["A"], "AlbumArtist": ["B"] })
        )
        .expect_err("refused")
        .message,
        "Album artist is named twice in the changes."
    );
    let back = read(
        "a.flac",
        edited("a.flac", fixture("eg.flac"), &json!({ "AlbumArtist": ["Band"] })),
    );
    let mut back_keys: Vec<&str> = back.keys().map(String::as_str).collect();
    back_keys.sort_unstable();
    let mut table = TAG_KEYS.to_vec();
    table.sort_unstable();
    assert_eq!(
        back_keys, table,
        "the read-back answers the table's keys and no others"
    );
    assert_eq!(back["albumartist"], json!(["Band"]));
}

#[test]
fn a_put_back_takes_values_past_the_tables_limits() {
    let was = json!({ "track": 1200, "bpm": "1500", "originaldate": "2001-05-03T10:00", "title": "x".repeat(1_200) });
    assert!(
        parse_set(ListKind::Song, &was).is_err(),
        "an edit stays inside the table's limits"
    );
    let fields = parse_restore(ListKind::Song, &was).expect("a put back takes what the file held");
    let keys: Vec<&str> = fields.iter().map(|field| field.key).collect();
    assert_eq!(keys, vec!["title", "track", "originaldate", "bpm"]);
    assert_eq!(fields[1].value, SetValue::Number(1200));
    assert_eq!(fields[3].value, SetValue::Number(1500));
    assert_eq!(
        fields[2].value,
        SetValue::Text(Some("2001-05-03T10:00".to_string()))
    );
    assert_eq!(
        parse_restore(ListKind::Song, &json!({ "mood": "x" }))
            .expect_err("refused")
            .message,
        "Octo can't change a tag named \"mood\".",
        "a put back still writes only the table's fields"
    );
}

#[test]
fn types_octo_cannot_write_are_known_up_front() {
    for suffix in ["mp3", "FLAC", "opus", "m4a", "aiff", "wav"] {
        assert!(editable_suffix(suffix), "{suffix}");
    }
    for suffix in ["wv", "ape", "mpc", "aac", "wma", "dsf"] {
        assert!(!editable_suffix(suffix), "{suffix}");
    }
}
