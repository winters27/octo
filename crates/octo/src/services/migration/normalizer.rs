//! Streaming title, artist, channel, and cross-OS file path normalizer for universal migration.
//!
//! Strips non-version streaming noise (Official Video, Lyrics, 4K, Remastered YYYY, Deluxe)
//! while strictly preserving version markers (Live, Acoustic, Remix, Instrumental, Sped Up,
//! Slowed, Demo, Radio Edit, Extended, Unplugged, Karaoke) so `version_gap` stays exact.

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::Regex;
use unicode_normalization::UnicodeNormalization;

static NOISE_PARENS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\s*[\(\[](?:official\s+(?:music\s+)?video|official\s+audio|official\s+visualizer|official\s+lyric\s+video|lyric\s+video|lyrics?|audio|music\s+video|full\s+video|hd|4k|hq|4k\s+remaster|remastered(?:\s+\d{4})?|\d{4}\s+remaster(?:ed)?|deluxe(?:\s+edition)?|explicit|clean|single\s+version|album\s+version|original\s+mix)[\)\]]",
    )
    .expect("noise parens regex")
});

static CHANNEL_SUFFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\s*(?:-\s*topic|vevo|official\s+channel|official\s+music|official)$")
        .expect("channel suffix regex")
});

static MULTI_SPACE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s{2,}").expect("multi space regex"));

/// Removes non-version streaming noise tags from a track title while keeping version markers
/// (Live, Acoustic, Remix, Instrumental, Demo, Sped Up, Slowed, etc.) completely intact.
pub fn clean_streaming_title(raw: &str) -> String {
    let mut cleaned = NOISE_PARENS_RE.replace_all(raw.trim(), "").into_owned();
    cleaned = MULTI_SPACE_RE.replace_all(&cleaned, " ").into_owned();
    cleaned.trim().trim_matches('-').trim().to_string()
}

/// Cleans YouTube/streaming channel names (`"Radiohead - Topic"` -> `"Radiohead"`,
/// `"DaftPunkVEVO"` -> `"DaftPunk"`).
pub fn clean_channel_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let stripped = CHANNEL_SUFFIX_RE.replace(trimmed, "").trim().to_string();
    if stripped.is_empty() {
        trimmed.to_string()
    } else {
        stripped
    }
}

/// When a YouTube or plain-text item combines `"Artist - Title"` in the title string and the
/// channel/artist is missing or looks like a generic uploader, splits cleanly into `(artist, title)`.
pub fn clean_youtube_track(raw_title: &str, raw_artist: &str) -> (String, String) {
    let artist_clean = clean_channel_name(raw_artist);
    let title_clean = clean_streaming_title(raw_title);

    // If raw_title has "Artist - Track" and either artist is empty or raw_title starts with
    // something different from artist_clean (typical of fan uploads / label channels).
    if let Some((left, right)) = split_dash_pair(&title_clean) {
        let left_trim = left.trim();
        let right_trim = right.trim();
        if !left_trim.is_empty()
            && !right_trim.is_empty()
            && (artist_clean.is_empty()
                || left_trim.eq_ignore_ascii_case(&artist_clean)
                || looks_like_label_or_fan_channel(&artist_clean))
        {
            return (left_trim.to_string(), clean_streaming_title(right_trim));
        }
    }
    (artist_clean, title_clean)
}

fn split_dash_pair(s: &str) -> Option<(&str, &str)> {
    for sep in [" - ", " \u{2013} ", " \u{2014} ", " | "] {
        if let Some(pos) = s.find(sep) {
            return Some((&s[..pos], &s[pos + sep.len()..]));
        }
    }
    None
}

fn looks_like_label_or_fan_channel(channel: &str) -> bool {
    let lower = channel.to_ascii_lowercase();
    lower.contains("records")
        || lower.contains("music")
        || lower.contains("lyrics")
        || lower.contains("uploads")
        || lower.contains("channel")
        || lower.contains("tv")
}

const KNOWN_AUDIO_EXTENSIONS: &[&str] = &[
    "flac", "mp3", "m4a", "aac", "ogg", "opus", "wav", "aiff", "aif", "wv", "ape", "alac", "wma",
    "dsf", "dff", "m4b", "mp4",
];

fn strip_prefix_ascii_ci<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
    input
        .get(..prefix.len())
        .filter(|head| head.eq_ignore_ascii_case(prefix))
        .map(|_| &input[prefix.len()..])
}

/// Normalizes Windows/Unix/file:// paths to lowercase NFC forward-slash paths for Pass 1 matching.
pub fn normalize_file_path(raw: &str) -> String {
    let trimmed = raw.trim();
    let is_file_uri = trimmed
        .get(..7)
        .is_some_and(|head| head.eq_ignore_ascii_case("file://"));
    let decoded: Cow<'_, str> = if is_file_uri {
        let without_scheme = strip_prefix_ascii_ci(trimmed, "file://localhost/")
            .or_else(|| strip_prefix_ascii_ci(trimmed, "file:///"))
            .or_else(|| strip_prefix_ascii_ci(trimmed, "file://"))
            .unwrap_or(trimmed);
        percent_encoding::percent_decode_str(without_scheme).decode_utf8_lossy()
    } else {
        Cow::Borrowed(trimmed)
    };
    let without_ext = strip_prefix_ascii_ci(&decoded, r"\\?\UNC\")
        .or_else(|| decoded.strip_prefix(r"\\?\"))
        .unwrap_or(&decoded);

    let mut collapsed = String::with_capacity(without_ext.len());
    let mut prev_slash = false;
    for ch in without_ext.chars() {
        let mapped = if ch == '\\' { '/' } else { ch };
        if mapped == '/' {
            if !prev_slash {
                collapsed.push('/');
            }
            prev_slash = true;
        } else {
            collapsed.push(mapped);
            prev_slash = false;
        }
    }

    let mut rel = collapsed.as_str();
    loop {
        if let Some(rest) = rel.strip_prefix('/') {
            rel = rest;
        } else if let Some(rest) = rel.strip_prefix("./") {
            rel = rest;
        } else {
            break;
        }
    }

    if rel.is_ascii() {
        rel.to_ascii_lowercase()
    } else {
        rel.nfc().collect::<String>().to_lowercase().nfc().collect()
    }
}

/// Extracts the lowercased filename (basename) from a Windows or Unix path.
pub fn path_basename(normalized_path: &str) -> &str {
    normalized_path.rsplit('/').next().unwrap_or(normalized_path)
}

/// Strips a known audio file extension from the last path segment while preserving dots in
/// folder names and non-extension dots in filenames.
pub fn path_without_extension(normalized_path: &str) -> &str {
    let seg_start = normalized_path.rfind('/').map(|idx| idx + 1).unwrap_or(0);
    let last_seg = &normalized_path[seg_start..];
    let Some(dot_rel) = last_seg.rfind('.') else {
        return normalized_path;
    };
    if dot_rel == 0 {
        return normalized_path;
    }
    let ext = &last_seg[dot_rel + 1..];
    if KNOWN_AUDIO_EXTENSIONS
        .iter()
        .any(|known| ext.eq_ignore_ascii_case(known))
    {
        &normalized_path[..seg_start + dot_rel]
    } else {
        normalized_path
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_title_strips_noise_but_preserves_versions() {
        assert_eq!(
            clean_streaming_title("Instant Crush (Official Video) [4K]"),
            "Instant Crush"
        );
        assert_eq!(
            clean_streaming_title("Everything In Its Right Place (2021 Remaster)"),
            "Everything In Its Right Place"
        );
        assert_eq!(
            clean_streaming_title("Creep (Acoustic) (Official Audio)"),
            "Creep (Acoustic)"
        );
        assert_eq!(
            clean_streaming_title("Midnight City (Eric Prydz Remix) [HD]"),
            "Midnight City (Eric Prydz Remix)"
        );
    }

    #[test]
    fn youtube_track_splits_uploader_and_cleans_topic_suffix() {
        assert_eq!(clean_channel_name("Radiohead - Topic"), "Radiohead");
        assert_eq!(
            clean_youtube_track("Daft Punk - Something About Us (Official Video)", "Daft Music TV"),
            ("Daft Punk".to_string(), "Something About Us".to_string())
        );
        assert_eq!(
            clean_youtube_track("Idioteque", "Radiohead - Topic"),
            ("Radiohead".to_string(), "Idioteque".to_string())
        );
    }

    #[test]
    fn file_path_normalization_handles_itunes_uri_and_windows_slashes() {
        assert_eq!(
            normalize_file_path("file://localhost/D:/Music/Radiohead/Kid%20A/01%20Track.flac"),
            "d:/music/radiohead/kid a/01 track.flac"
        );
        assert_eq!(
            path_basename(&normalize_file_path(r"D:\Music\Artist\Album\01 Song.flac")),
            "01 song.flac"
        );
    }

    #[test]
    fn file_path_normalization_handles_nfd_nfc_literal_percent_unc_and_extended_windows() {
        let nfd = "/music/Bjo\u{0308}rk/Cafe\u{0301}/01 Re\u{0301}sume\u{0301}.flac";
        let nfc = "/music/Bj\u{00f6}rk/Caf\u{00e9}/01 R\u{00e9}sum\u{00e9}.flac";
        assert_eq!(normalize_file_path(nfd), normalize_file_path(nfc));
        assert_eq!(
            normalize_file_path(nfd),
            "music/bj\u{00f6}rk/caf\u{00e9}/01 r\u{00e9}sum\u{00e9}.flac"
        );

        assert_eq!(
            normalize_file_path("FILE://LOCALHOST/Users/brandon/Music/Cafe%CC%81/01%20Song.flac"),
            "users/brandon/music/caf\u{00e9}/01 song.flac"
        );
        assert_eq!(
            normalize_file_path("file:///srv/music/Kid%20A/01.flac"),
            "srv/music/kid a/01.flac"
        );

        assert_eq!(
            normalize_file_path("/music/Artist/100% Pure.flac"),
            "music/artist/100% pure.flac"
        );
        assert_eq!(
            normalize_file_path(r"D:\Music\Mix%20Test.flac"),
            "d:/music/mix%20test.flac"
        );

        assert_eq!(
            normalize_file_path(r"\\?\D:\Music\Artist\01.flac"),
            "d:/music/artist/01.flac"
        );
        assert_eq!(
            normalize_file_path(r"\\?\UNC\NAS\Music\Artist\01.flac"),
            "nas/music/artist/01.flac"
        );
        assert_eq!(
            normalize_file_path(r"\\NAS\Music\Artist\01.flac"),
            "nas/music/artist/01.flac"
        );
        assert_eq!(
            normalize_file_path("///././music//Artist///01.flac"),
            "music/artist/01.flac"
        );
    }

    #[test]
    fn path_without_extension_strips_only_known_audio_extensions() {
        assert_eq!(
            path_without_extension("dr. dre/01. song.flac"),
            "dr. dre/01. song"
        );
        assert_eq!(
            path_without_extension("dr. dre/01. song"),
            "dr. dre/01. song"
        );
        assert_eq!(path_without_extension("dr. dre/track"), "dr. dre/track");
        assert_eq!(path_without_extension("artist/cover.jpg"), "artist/cover.jpg");
        assert_eq!(path_without_extension("artist/.flac"), "artist/.flac");
        for ext in KNOWN_AUDIO_EXTENSIONS {
            let sample = format!("artist/album/01. track.{ext}");
            assert_eq!(path_without_extension(&sample), "artist/album/01. track");
        }
    }
}
