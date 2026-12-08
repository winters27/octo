//! Picture marks: the extractor marks each embedded picture it counts by its length and its two
//! ends, the same for a reader that seeks past the picture as for one that holds it whole; a tag
//! edit leaves the marks as they were and a picture edit at either end changes them.

use std::io::Cursor;
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

use super::tag::Tag;
use super::xiph::XiphComment;
use super::*;
use crate::read::{ParseBudget, PictureMark, RawRead};

fn test_file(name: &str) -> Vec<u8> {
    std::fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("testdata")
            .join("taglib-tests")
            .join(name),
    )
    .expect("the test file reads")
}

/// Reads `bytes` through the extractor as a file named `name`.
fn extract(name: &str, bytes: Vec<u8>) -> RawRead {
    let len = bytes.len() as u64;
    RustExtractor::new(None)
        .extract(
            &mut Cursor::new(bytes),
            &LibPath::from_text(name),
            len,
            &ParseBudget::new(),
        )
        .expect("the extractor reads it")
}

/// `len` bytes of picture whose content follows `seed`.
fn picture(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

/// A FLAC metadata block of `kind`, the last one when `last`.
fn flac_block(kind: u8, last: bool, body: &[u8]) -> Vec<u8> {
    let mut block = vec![if last { kind | 0x80 } else { kind }];
    block.extend_from_slice(&(body.len() as u32).to_be_bytes()[1..]);
    block.extend_from_slice(body);
    block
}

/// The body of a FLAC PICTURE block holding a front cover of `data`.
fn picture_block_body(data: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&3u32.to_be_bytes());
    body.extend_from_slice(&10u32.to_be_bytes());
    body.extend_from_slice(b"image/jpeg");
    body.extend_from_slice(&0u32.to_be_bytes());
    for _ in 0..4 {
        body.extend_from_slice(&0u32.to_be_bytes());
    }
    body.extend_from_slice(&(data.len() as u32).to_be_bytes());
    body.extend_from_slice(data);
    body
}

/// A FLAC file: the test file's STREAMINFO, a PICTURE block of `data`, then a comment with `title`.
fn flac_with(title: &str, data: &[u8]) -> Vec<u8> {
    let mut bytes = test_file("no-tags.flac")[..42].to_vec();
    bytes[4] &= 0x7f;
    bytes.extend(flac_block(6, false, &picture_block_body(data)));
    let field = format!("TITLE={title}");
    let mut comment = Vec::new();
    comment.extend_from_slice(&0u32.to_le_bytes());
    comment.extend_from_slice(&1u32.to_le_bytes());
    comment.extend_from_slice(&(field.len() as u32).to_le_bytes());
    comment.extend_from_slice(field.as_bytes());
    bytes.extend(flac_block(4, true, &comment));
    bytes
}

/// The body of an ID3v2.3 APIC frame holding a front cover of `data`.
fn apic_body(data: &[u8]) -> Vec<u8> {
    let mut body = vec![0u8];
    body.extend_from_slice(b"image/jpeg\0");
    body.extend_from_slice(&[3, 0]);
    body.extend_from_slice(data);
    body
}

/// An MP3 file: an ID3v2.3 tag with `title` and a front cover of `data`, then the test file.
fn mp3_with(title: &str, data: &[u8]) -> Vec<u8> {
    let frame = |id: &[u8; 4], body: &[u8]| {
        let mut out = id.to_vec();
        out.extend_from_slice(&(body.len() as u32).to_be_bytes());
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(body);
        out
    };
    let mut title_body = vec![0u8];
    title_body.extend_from_slice(title.as_bytes());
    let mut frames = frame(b"TIT2", &title_body);
    frames.extend(frame(b"APIC", &apic_body(data)));
    let size = frames.len();
    let mut bytes = b"ID3\x03\x00\x00".to_vec();
    bytes.extend([21, 14, 7, 0].map(|shift| ((size >> shift) & 0x7f) as u8));
    bytes.extend(frames);
    bytes.extend(test_file("lame_cbr.mp3"));
    bytes
}

#[test]
fn a_flac_picture_is_marked_by_its_block_and_a_title_edit_keeps_the_mark() {
    let art = picture(20_000, 1);
    let read = extract("a.flac", flac_with("One", &art));
    assert!(read.has_picture);
    assert_eq!(
        read.picture_marks,
        Some(vec![PictureMark::of(&picture_block_body(&art))]),
        "seeking past the block marks it as a whole read would"
    );
    let retitled = extract("a.flac", flac_with("One (Live)", &art));
    assert_eq!(retitled.tags.get("TITLE"), Some(&vec!["One (Live)".to_owned()]));
    assert_eq!(
        retitled.picture_marks, read.picture_marks,
        "a title edit keeps the mark"
    );
    let mut repainted = art.clone();
    repainted[100] ^= 0xff;
    assert_ne!(
        extract("a.flac", flac_with("One", &repainted)).picture_marks,
        read.picture_marks,
        "a new picture, a new mark"
    );
    assert_ne!(
        extract("a.flac", flac_with("One", &picture(20_001, 1))).picture_marks,
        read.picture_marks,
        "a new length, a new mark"
    );
}

#[test]
fn a_file_without_pictures_has_an_empty_set_of_marks() {
    let read = extract("a.flac", test_file("no-tags.flac"));
    assert!(!read.has_picture);
    assert_eq!(read.picture_marks, Some(Vec::new()));
}

#[test]
fn an_id3v2_picture_is_marked_the_same_read_whole_or_by_its_ends() {
    // 1 000 bytes is read whole; 20 000 takes the seeking path for APIC frames over 2048 bytes.
    for len in [1_000, 20_000] {
        let art = picture(len, 2);
        let read = extract("a.mp3", mp3_with("One", &art));
        assert!(read.has_picture, "{len}");
        assert_eq!(
            read.picture_marks,
            Some(vec![PictureMark::of(&apic_body(&art))]),
            "{len}"
        );
        assert_eq!(
            extract("a.mp3", mp3_with("Two", &art)).picture_marks,
            read.picture_marks,
            "{len}: a title edit keeps the mark"
        );
        let mut repainted = art.clone();
        repainted[0] ^= 0xff;
        assert_ne!(
            extract("a.mp3", mp3_with("One", &repainted)).picture_marks,
            read.picture_marks,
            "{len}: a new picture, a new mark"
        );
    }
}

#[test]
fn mp4_cover_atoms_are_marked_and_a_changed_cover_changes_only_its_mark() {
    let bytes = test_file("has-tags.m4a");
    let read = extract("a.m4a", bytes.clone());
    assert!(read.has_picture);
    let marks = read.picture_marks.expect("every covr picture is marked");
    let covr = bytes.windows(4).position(|w| w == b"covr").expect("a covr atom");
    let first = covr + 4;
    let size = u32::from_be_bytes(bytes[first..first + 4].try_into().expect("4 bytes")) as usize;
    assert_eq!(&bytes[first + 4..first + 8], b"data");
    assert_eq!(
        marks[0],
        PictureMark::of(&bytes[first + 8..first + size]),
        "the data atom after its header"
    );
    let mut changed = bytes.clone();
    changed[first + 16] ^= 0xff;
    let after = extract("a.m4a", changed).picture_marks.expect("still marked");
    assert_ne!(after[0], marks[0]);
    assert_eq!(after[1..], marks[1..], "the other covers keep their marks");
}

#[test]
fn xiph_comment_pictures_are_marked_from_their_decoded_bytes() {
    let block = picture_block_body(&picture(5_000, 3));
    let cover = picture(700, 4);
    let entry = |text: String| {
        let mut out = (text.len() as u32).to_le_bytes().to_vec();
        out.extend_from_slice(text.as_bytes());
        out
    };
    let mut data = 0u32.to_le_bytes().to_vec();
    data.extend_from_slice(&3u32.to_le_bytes());
    data.extend(entry("TITLE=One".to_owned()));
    data.extend(entry(format!(
        "METADATA_BLOCK_PICTURE={}",
        STANDARD.encode(&block)
    )));
    data.extend(entry(format!("COVERART={}", STANDARD.encode(&cover))));
    let comment = XiphComment::parse(&data);
    assert_eq!(comment.pictures(), 2);
    assert_eq!(
        comment.picture_marks().to_vec(),
        vec![PictureMark::of(&block), PictureMark::of(&cover)],
        "a FLAC picture in a comment marks as the same block in a FLAC file does"
    );
}
