//! Edits the generic tag fields do not cover: the comment, the lyricists, and whether a file's
//! tag keeps only the year of an original date.

use lofty::TextEncoding;
use lofty::id3::v2::{CommentFrame, Frame};

use super::id3::LANGUAGE;
use super::tag_file::{Format, TagFile};
use super::tag_writer_extras::{TagField, native_tags, set_multi, set_or_clear_text};

/// The iTunes comment atom.
const CMT: [u8; 4] = *b"\xa9cmt";

/// The lyricists, in the user text field the role readers look for on every container
/// (`TXXX:LYRICIST`, `LYRICIST`, `----:com.apple.iTunes:LYRICIST`).
const LYRICIST: TagField = TagField {
    id3_frame: None,
    id3_description: Some("LYRICIST"),
    vorbis: "LYRICIST",
    mp4: "LYRICIST",
};

/// Sets the comment, or takes it off when `comment` is empty. Only the comment without a
/// description is replaced on ID3v2; described comments (iTunes' own notes) stay. An MP3's ID3v1
/// comment takes the same text, so a cleared comment does not read back from the ID3v1 tag.
pub fn set_comment(file: &mut TagFile, comment: Option<&str>) {
    let text = comment.map(str::trim).filter(|text| !text.is_empty());
    if let Some(id3) = file.id3v2.as_mut() {
        id3.frames
            .retain(|frame| !matches!(frame, Frame::Comment(found) if found.description.is_empty()));
    }
    if let Some(v1) = file.id3v1.as_mut() {
        v1.comment = text.map(str::to_string);
    }
    if let Some(xiph) = file.xiph.as_mut() {
        xiph.remove_field("COMMENT");
    }
    if let Some(apple) = file.apple.as_mut() {
        apple.clear_data(CMT);
    }
    let Some(text) = text else {
        return;
    };
    let tags = native_tags(file);
    if let Some(id3) = tags.id3 {
        id3.frames.push(Frame::Comment(CommentFrame::new(
            TextEncoding::UTF8,
            LANGUAGE,
            String::new(),
            text.to_string(),
        )));
    }
    if let Some(xiph) = tags.xiph {
        xiph.set_field("COMMENT", &[text]);
    }
    if let Some(apple) = tags.apple {
        apple.set_text(CMT, Some(text));
    }
}

/// The comment without a description (ID3v2), else the ID3v1 comment, else `COMMENT`, else the
/// iTunes comment atom.
pub fn comment(file: &TagFile) -> Option<String> {
    if let Some(id3) = file.id3v2.as_ref() {
        let found = id3.frames.iter().find_map(|frame| match frame {
            Frame::Comment(found) if found.description.is_empty() => Some(found.content.to_string()),
            _ => None,
        });
        if found.is_some() {
            return found;
        }
    }
    if let Some(v1) = file.id3v1.as_ref()
        && let Some(found) = v1.comment.as_ref().filter(|found| !found.is_empty())
    {
        return Some(found.clone());
    }
    if let Some(xiph) = file.xiph.as_ref()
        && let Some(first) = xiph.field("COMMENT").into_iter().next()
    {
        return Some(first);
    }
    file.apple.as_ref().and_then(|apple| apple.first_text(CMT))
}

/// Sets the lyricists, each its own value, or takes them off when none is left. An ID3v2 `TEXT`
/// frame is removed first, so the file holds one list of lyricists.
pub fn set_lyricists(file: &mut TagFile, lyricists: &[String]) {
    if let Some(id3) = file.id3v2.as_mut() {
        id3.remove_frames("TEXT");
    }
    if lyricists.iter().all(|value| value.trim().is_empty()) {
        set_or_clear_text(file, LYRICIST, None);
    } else {
        set_multi(file, LYRICIST, lyricists);
    }
}

/// Whether a full original date written to this file reads back as its year alone: the file's
/// ID3v2 tag is version 3 (which keeps the date in `TORY`, a year). A new tag on an MP3 is
/// version 4 (as the writers make it), so it keeps the full date.
pub fn original_date_year_only(file: &TagFile) -> bool {
    if !matches!(file.format(), Format::Mpeg | Format::Wav | Format::Aiff) {
        return false;
    }
    let Some(id3) = file.id3v2.as_ref() else {
        return false;
    };
    let version = if file.format() == Format::Mpeg && !file.id3v2_on_disk {
        4
    } else {
        id3.version
    };
    version < 4
}
