//! The comment and lyricist writers, and the year-only check, on tags built in memory.

use std::io::Cursor;
use std::path::Path;

use lofty::id3::v2::Frame;

use super::edit_fields::{comment, original_date_year_only, set_comment, set_lyricists};
use super::tag_file::TagFile;
use super::tag_writer_extras::{TagField, read_values};

/// MPEG-1 layer III frames, 128 kbit/s at 44.1 kHz, with no tag.
fn mp3_audio(frames: usize) -> Vec<u8> {
    let mut bytes = vec![0u8; 417 * frames];
    for f in 0..frames {
        bytes[f * 417..f * 417 + 4].copy_from_slice(&[0xFF, 0xFB, 0x90, 0x64]);
    }
    bytes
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

fn open(name: &str, bytes: Vec<u8>) -> (TagFile, Cursor<Vec<u8>>) {
    let mut cursor = Cursor::new(bytes);
    let file = TagFile::open_handle(Path::new(name), &mut cursor).expect("tags open");
    (file, cursor)
}

#[test]
fn a_version_3_tag_keeps_the_year_only_and_a_new_tag_does_not() {
    let (old, _) = open("a.mp3", with_id3v23(mp3_audio(8)));
    assert!(
        original_date_year_only(&old),
        "an MP3 that arrived with ID3v2.3 keeps the year only"
    );
    let (fresh, _) = open("b.mp3", mp3_audio(8));
    assert!(
        !original_date_year_only(&fresh),
        "a tag Octo creates on an MP3 is version 4"
    );
}

#[test]
fn the_comment_is_set_replaced_and_cleared_and_survives_a_save() {
    let (mut file, mut cursor) = open("a.mp3", mp3_audio(8));
    set_comment(&mut file, Some("first"));
    set_comment(&mut file, Some("  second  "));
    let undescribed = file
        .id3v2
        .as_ref()
        .expect("an ID3v2 tag")
        .frames
        .iter()
        .filter(|frame| matches!(frame, Frame::Comment(found) if found.description.is_empty()))
        .count();
    assert_eq!(undescribed, 1, "one comment frame, replaced in place");
    file.save_to_handle(&mut cursor).expect("saves");
    let (mut again, _) = open("a.mp3", cursor.into_inner());
    assert_eq!(comment(&again).as_deref(), Some("second"));
    set_comment(&mut again, Some(""));
    assert_eq!(comment(&again), None, "an empty comment takes it off");
}

/// `audio` with an ID3v1 tag at the end whose comment is `text`.
fn with_id3v1_comment(mut audio: Vec<u8>, text: &str) -> Vec<u8> {
    let mut tag = [0u8; 128];
    tag[..3].copy_from_slice(b"TAG");
    tag[3..6].copy_from_slice(b"Old");
    tag[97..97 + text.len()].copy_from_slice(text.as_bytes());
    tag[127] = 255;
    audio.extend_from_slice(&tag);
    audio
}

#[test]
fn an_id3v1_comment_reads_back_and_clearing_the_comment_clears_it() {
    let (mut file, mut cursor) = open("a.mp3", with_id3v1_comment(mp3_audio(8), "from v1"));
    assert_eq!(
        comment(&file).as_deref(),
        Some("from v1"),
        "the ID3v1 comment is the comment"
    );
    set_comment(&mut file, None);
    file.save_to_handle(&mut cursor).expect("saves");
    let (again, _) = open("a.mp3", cursor.into_inner());
    assert_eq!(
        comment(&again),
        None,
        "a cleared comment does not come back from the ID3v1 tag"
    );
    assert_eq!(
        again.id3v1.as_ref().and_then(|v1| v1.comment.clone()),
        None,
        "the ID3v1 comment is gone from the file"
    );
}

#[test]
fn lyricists_replace_a_text_frame_with_one_list() {
    let (mut file, _) = open("a.mp3", mp3_audio(8));
    let field = TagField {
        id3_frame: None,
        id3_description: Some("LYRICIST"),
        vorbis: "LYRICIST",
        mp4: "LYRICIST",
    };
    set_lyricists(&mut file, &["A".to_string(), "B".to_string()]);
    assert_eq!(read_values(&file, field), vec!["A".to_string(), "B".to_string()]);
    set_lyricists(&mut file, &[]);
    assert!(read_values(&file, field).is_empty(), "no lyricists left");
}
