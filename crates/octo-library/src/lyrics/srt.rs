//! Navidrome's SRT parser (`model/lyrics_srt.go`, v0.65.0): numbered cue blocks with
//! `hh:mm:ss,mmm --> hh:mm:ss,mmm` timings.

use std::sync::LazyLock;

use regex::Regex;

use super::go::trim_space;
use super::normalize::{normalize_lyric_lang, normalize_lyrics};
use super::sanitize::sanitize_text;
use super::{Line, Lyrics};

/// Navidrome's `srtTimeRegex`, with Go's `\s` and `\d` spelled out.
static TIME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[\t\n\f\r ]*([0-9]{1,2}):([0-9]{2}):([0-9]{2})[,.]([0-9]{1,3})[\t\n\f\r ]*$")
        .expect("the SRT time pattern is valid")
});
/// Navidrome's `srtBlockSeparatorRegex`: a blank line.
static SEPARATOR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\n[\t\n\f\r ]*\n").expect("the SRT separator pattern is valid"));

/// Navidrome's `parseSRT`. An empty list stands for both of Go's "not SRT" results (no lines,
/// or a block whose timing does not parse), which `ParseLyrics` treats alike.
pub(super) fn parse(language: &str, contents: &str) -> Vec<Lyrics> {
    let raw = contents.replace("\r\n", "\n").replace('\r', "\n");
    let mut lines = Vec::new();
    for block in split_blocks(&raw) {
        match parse_block(block) {
            Ok(Some(line)) => lines.push(line),
            Ok(None) => {}
            Err(()) => return Vec::new(),
        }
    }
    if lines.is_empty() {
        return Vec::new();
    }
    vec![normalize_lyrics(Lyrics {
        lang: normalize_lyric_lang(language).into_bytes(),
        line: Some(lines),
        synced: true,
        ..Lyrics::default()
    })]
}

/// Navidrome's `splitSRTBlocks`.
fn split_blocks(raw: &str) -> Vec<&str> {
    let raw = trim_space(raw);
    if raw.is_empty() {
        return Vec::new();
    }
    SEPARATOR
        .split(raw)
        .map(trim_space)
        .filter(|part| !part.is_empty())
        .collect()
}

/// Navidrome's `parseSRTBlock`: `Ok(None)` for a block that is not a cue, `Err` for a cue
/// whose timing does not parse.
fn parse_block(block: &str) -> Result<Option<Line>, ()> {
    let lines: Vec<&str> = block.split('\n').map(trim_space).collect();
    let start_index = usize::from(lines.first().is_some_and(|first| digits_only(first)));
    let Some(timing_line) = lines.get(start_index) else {
        return Ok(None);
    };
    let timing: Vec<&str> = timing_line.split("-->").collect();
    let [start, end] = timing.as_slice() else {
        return Ok(None);
    };
    let start = parse_time(start)?;
    let end = parse_time(end)?;
    let text: Vec<&str> = lines[start_index + 1..]
        .iter()
        .copied()
        .filter(|line| !line.is_empty())
        .collect();
    let value = sanitize_text(&text.join("\n"));
    if value.is_empty() {
        return Ok(None);
    }
    Ok(Some(Line {
        start: Some(start),
        end: Some(end),
        value: value.into_bytes(),
        cue: Vec::new(),
    }))
}

/// Navidrome's `parseSRTTime`. The pattern only lets ASCII digits through, so the integer
/// parses cannot fail.
fn parse_time(value: &str) -> Result<i64, ()> {
    let caps = TIME.captures(trim_space(value)).ok_or(())?;
    let field = |i: usize| {
        caps.get(i).map_or(0, |m| {
            m.as_str()
                .bytes()
                .fold(0i64, |acc, b| acc * 10 + i64::from(b - b'0'))
        })
    };
    let millis = match caps.get(4).map_or(0, |m| m.len()) {
        1 => field(4) * 100,
        2 => field(4) * 10,
        _ => field(4),
    };
    Ok(((field(1) * 60 + field(2)) * 60 + field(3)) * 1000 + millis)
}

/// Navidrome's `digitsOnly`.
fn digits_only(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit())
}
