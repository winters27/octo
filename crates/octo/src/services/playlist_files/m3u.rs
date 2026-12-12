//! Reading an `.m3u` / `.m3u8` file the way Navidrome's `parseM3U` reads it: the text decoded
//! from UTF-8 (a UTF-8 byte order mark dropped, UTF-16 with a mark converted, bad bytes replaced),
//! lines split on `\n`, `\r\n` or `\r` and trimmed, `#PLAYLIST:` naming the playlist,
//! `#EXTALBUMARTURL:` read for its picture, every other `#` line (`#EXTM3U`, `#EXTINF`) and every
//! blank line skipped, a `file://` entry percent-decoded, and only entries with an audio file's
//! extension kept, in file order with repeats kept.

use percent_encoding::percent_decode_str;

/// What a playlist file says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct M3u {
    /// The last `#PLAYLIST:` line's name; `Some("")` when that line names nothing.
    pub name: Option<String>,
    /// The `#EXTALBUMARTURL:` value, as written.
    pub picture: Option<String>,
    /// The audio entries, as written after `file://` decoding.
    pub entries: Vec<String>,
}

/// The text of a playlist file: UTF-16 with a byte order mark converted, a UTF-8 byte order mark
/// dropped, anything else read as UTF-8 with bad bytes replaced.
pub fn decode(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(rest).into_owned();
    }
    let utf16 = |rest: &[u8], big: bool| {
        let units: Vec<u16> = rest
            .chunks(2)
            .map(|pair| match (pair, big) {
                ([high, low], true) => u16::from_be_bytes([*high, *low]),
                ([low, high], false) => u16::from_le_bytes([*low, *high]),
                _ => 0xFFFD,
            })
            .collect();
        String::from_utf16_lossy(&units)
    };
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return utf16(rest, false);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return utf16(rest, true);
    }
    String::from_utf8_lossy(bytes).into_owned()
}

/// Navidrome's line split: `\n`, `\r\n` and a lone `\r` each end a line.
fn lines(text: &str) -> impl Iterator<Item = &str> {
    let mut rest = text;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        match rest.find(['\r', '\n']) {
            Some(at) => {
                let line = &rest[..at];
                let skip = if rest[at..].starts_with("\r\n") { 2 } else { 1 };
                rest = &rest[at + skip..];
                Some(line)
            }
            None => {
                let line = rest;
                rest = "";
                Some(line)
            }
        }
    })
}

/// Reads a playlist file's text. `is_audio` answers whether an entry names an audio file by its
/// extension.
pub fn parse(text: &str, is_audio: &dyn Fn(&str) -> bool) -> M3u {
    let mut out = M3u::default();
    for raw in lines(text) {
        let line = raw.trim();
        if let Some(name) = line.strip_prefix("#PLAYLIST:") {
            out.name = Some(name.to_string());
            continue;
        }
        if let Some(picture) = line.strip_prefix("#EXTALBUMARTURL:") {
            out.picture = Some(picture.trim().to_string());
            continue;
        }
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let entry = match line.strip_prefix("file://") {
            Some(encoded) => path_unescape(encoded).unwrap_or_default(),
            None => line.to_string(),
        };
        if is_audio(&entry) {
            out.entries.push(entry);
        }
    }
    out
}

/// Go's `url.PathUnescape`: every `%` must start two hex digits, `+` stays a plus; `None` for a
/// malformed escape (Navidrome then reads the entry as empty and skips it).
fn path_unescape(encoded: &str) -> Option<String> {
    let bytes = encoded.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%' {
            let pair = bytes.get(at + 1..at + 3)?;
            if !pair.iter().all(u8::is_ascii_hexdigit) {
                return None;
            }
            at += 3;
        } else {
            at += 1;
        }
    }
    Some(percent_decode_str(encoded).decode_utf8_lossy().into_owned())
}

/// The lower-case extension of an entry's last name, without its dot (Go's `filepath.Ext`).
pub fn extension(entry: &str) -> Option<String> {
    let name = entry.rsplit('/').next().unwrap_or(entry);
    name.rfind('.').map(|dot| name[dot + 1..].to_ascii_lowercase())
}

#[cfg(test)]
#[path = "m3u_tests.rs"]
mod tests;
