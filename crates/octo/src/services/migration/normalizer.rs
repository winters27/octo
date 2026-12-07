//! Streaming title, artist, channel, and cross-OS file path normalizer for universal migration.
//!
//! Strips non-version streaming noise (Official Video, Lyrics, 4K, Remastered YYYY, Deluxe)
//! while strictly preserving version markers (Live, Acoustic, Remix, Instrumental, Sped Up,
//! Slowed, Demo, Radio Edit, Extended, Unplugged, Karaoke) so `version_gap` stays exact.

use std::sync::LazyLock;

use regex::Regex;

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
        if !left_trim.is_empty() && !right_trim.is_empty() {
            if artist_clean.is_empty()
                || left_trim.eq_ignore_ascii_case(&artist_clean)
                || looks_like_label_or_fan_channel(&artist_clean)
            {
                return (left_trim.to_string(), clean_streaming_title(right_trim));
            }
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

/// Normalizes Windows/Unix/file:// paths to lowercase forward-slash paths for Pass 1 matching.
pub fn normalize_file_path(raw: &str) -> String {
    let trimmed = raw.trim();
    let without_scheme = trimmed
        .strip_prefix("file://localhost/")
        .or_else(|| trimmed.strip_prefix("file:///"))
        .or_else(|| trimmed.strip_prefix("file://"))
        .unwrap_or(trimmed);
    let decoded = percent_encoding::percent_decode_str(without_scheme)
        .decode_utf8_lossy()
        .into_owned();
    let slashed = decoded.replace('\\', "/");
    let collapsed = slashed.trim_start_matches('/');
    collapsed.to_lowercase()
}

/// Extracts the lowercased filename (basename) from a Windows or Unix path.
pub fn path_basename(normalized_path: &str) -> &str {
    normalized_path.rsplit('/').next().unwrap_or(normalized_path)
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
}
