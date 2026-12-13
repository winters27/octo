//! Local lyrics reading for Octo's own library (`getLyricsBySongId` and `getLyrics`).
//!
//! Reads sidecar `.lrc` / `.txt` files beside the audio file first (matching Octo's
//! `song_lyrics` precedence), then the tag lyrics `library.db` holds (`lyrics`, the JSON list
//! Navidrome's parser makes, else `raw_lyrics`, the JSON of the tags themselves), and finally
//! falls back to reading tags directly from disk.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use octo_core::common::dotnet::is_null_or_white_space;
use octo_core::lyrics::lyrics_models::LyricsResult;
use octo_core::lyrics::lyrics_text::{LyricLine, LyricWord, LyricsText};
use serde::Deserialize;

use crate::services::lyrics::song_lyrics;
use crate::services::state_file;

use super::query::ResolvedSongFile;

/// One entry of the stored `lyrics` list, as `octo_library::lyrics::list_json` writes it.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct StoredLyrics {
    kind: String,
    line: Option<Vec<StoredLine>>,
    offset: Option<i64>,
    synced: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct StoredLine {
    start: Option<i64>,
    end: Option<i64>,
    value: String,
    cue: Vec<StoredCue>,
}

/// A timed word: `byte_start` and `byte_end` are inclusive byte offsets into the line's value.
#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct StoredCue {
    start: Option<i64>,
    end: Option<i64>,
    byte_start: usize,
    byte_end: usize,
}

impl StoredLyrics {
    fn lines(&self) -> &[StoredLine] {
        self.line.as_deref().unwrap_or_default()
    }

    fn is_main(&self) -> bool {
        self.kind.is_empty() || self.kind == octo_library::lyrics::LYRIC_KIND_MAIN
    }

    fn has_words(&self) -> bool {
        self.lines().iter().any(|line| !line.value.trim().is_empty())
    }

    /// The lines with a time, moved by the list's offset (a positive one shows them sooner).
    fn timed_lines(&self) -> Vec<LyricLine> {
        let offset = self.offset.unwrap_or(0);
        let moved = |ms: i64| ms.saturating_sub(offset).max(0);
        self.lines()
            .iter()
            .filter_map(|line| {
                let mut timed = LyricLine::new(moved(line.start?), line.value.replace(['\r', '\n'], " "));
                timed.end_ms = line.end.map(moved);
                let mut from = 0;
                for cue in &line.cue {
                    let (Some(start), to) = (cue.start, cue.byte_end.saturating_add(1)) else {
                        continue;
                    };
                    if cue.byte_start >= from && timed.text.get(cue.byte_start..to).is_some() {
                        let end = cue.end.map(moved);
                        timed
                            .words
                            .push(LyricWord::new(moved(start), end, cue.byte_start, to));
                        from = to;
                    }
                }
                Some(timed)
            })
            .collect()
    }

    fn result(&self) -> Option<LyricsResult> {
        if self.synced {
            let timed = self.timed_lines();
            if !timed.is_empty() {
                let lrc = LyricsText::write_lrc(&timed);
                return Some(LyricsResult::new("song", Some(lrc), None, false));
            }
        }
        let plain: Vec<&str> = self.lines().iter().map(|line| line.value.as_str()).collect();
        let plain = plain.join("\n");
        (!plain.trim().is_empty()).then(|| LyricsResult::new("song", None, Some(plain), false))
    }
}

/// Reads local lyrics for `resolved` on Tokio's blocking pool.
pub async fn read_local_lyrics(resolved: ResolvedSongFile) -> Option<LyricsResult> {
    tokio::task::spawn_blocking(move || read_local_lyrics_sync(&resolved))
        .await
        .ok()
        .flatten()
}

fn read_local_lyrics_sync(resolved: &ResolvedSongFile) -> Option<LyricsResult> {
    let stem = song_lyrics::stem(&resolved.path);
    let lrc = with_suffix(&stem, ".lrc");
    if lrc.is_file()
        && let Ok(text) = state_file::read_all_text(&lrc)
        && let Some(result) = classify_text(text)
    {
        return Some(result);
    }

    let txt = with_suffix(&stem, ".txt");
    if txt.is_file()
        && let Ok(text) = state_file::read_all_text(&txt)
        && let Some(result) = classify_text(text)
    {
        return Some(result);
    }

    if let Some(result) = stored_lyrics(&resolved.lyrics) {
        return Some(result);
    }
    if let Some(result) = resolved.raw_lyrics.as_deref().and_then(raw_tag_lyrics) {
        return Some(result);
    }

    if resolved.path.is_file()
        && let Ok(Some(tag_text)) = tag_lyrics(&resolved.path)
        && let Some(result) = classify_text(tag_text)
    {
        return Some(result);
    }

    None
}

/// The lyrics a song row's `lyrics` column holds: the main ones with words, timed ones first;
/// none for the empty list a song without lyrics is stored with.
fn stored_lyrics(column: &str) -> Option<LyricsResult> {
    let list: Vec<StoredLyrics> = serde_json::from_str(column).ok()?;
    let with_words = || list.iter().filter(|lyrics| lyrics.has_words());
    let best = with_words()
        .find(|lyrics| lyrics.is_main() && lyrics.synced)
        .or_else(|| with_words().find(|lyrics| lyrics.is_main()))
        .or_else(|| with_words().next())?;
    best.result()
}

/// The first lyrics text among the tags a song row's `raw_lyrics` column holds.
fn raw_tag_lyrics(column: &str) -> Option<LyricsResult> {
    let tags: BTreeMap<String, Vec<String>> = serde_json::from_str(column).ok()?;
    tags.into_values().flatten().find_map(classify_text)
}

/// The lyrics in a file's tags; `read_tag_lyrics` reads them under the file's shared lock.
pub(crate) fn tag_lyrics(path: &Path) -> std::io::Result<Option<String>> {
    song_lyrics::read_tag_lyrics(path)
}

fn classify_text(text: String) -> Option<LyricsResult> {
    let cleaned = text.trim_start_matches('\u{FEFF}').to_string();
    if is_null_or_white_space(Some(&cleaned)) {
        return None;
    }
    if LyricsText::has_timestamps(Some(&cleaned)) {
        Some(LyricsResult::new("song", Some(cleaned), None, false))
    } else {
        Some(LyricsResult::new("song", None, Some(cleaned), false))
    }
}

fn with_suffix(stem: &Path, suffix: &str) -> PathBuf {
    let mut path: OsString = stem.as_os_str().to_owned();
    path.push(suffix);
    PathBuf::from(path)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use octo_library::lyrics::{list_json, parse_embedded};

    use super::*;

    fn column(text: &str) -> String {
        list_json(&parse_embedded("eng", text).expect("parses"))
    }

    #[test]
    fn a_song_without_lyrics_has_none() {
        assert_eq!(list_json(&[]), "[]");
        assert!(stored_lyrics("[]").is_none());
        assert!(stored_lyrics("").is_none());
        assert!(raw_tag_lyrics("{}").is_none());
    }

    #[test]
    fn timed_tag_lyrics_come_out_as_timed_lines() {
        let found = stored_lyrics(&column("[00:01.50]First line\n[00:04.00]Second line")).expect("lyrics");
        assert_eq!(
            found.synced.as_deref(),
            Some("[00:01.50]First line\n[00:04.00]Second line")
        );
        assert!(found.plain.is_none());
    }

    #[test]
    fn word_times_are_kept() {
        let found = stored_lyrics(&column(
            "[00:01.00]<00:01.00>Hello <00:01.50>there<00:02.00>\n[00:03.00]Plain",
        ))
        .expect("lyrics");
        let lines = LyricsText::parse_lrc(found.synced.as_deref().unwrap_or(""));
        assert_eq!(lines[0].text, "Hello there");
        assert_eq!(
            lines[0]
                .words
                .iter()
                .map(|word| word.start_ms)
                .collect::<Vec<_>>(),
            [1_000, 1_500]
        );
        assert!(lines[1].words.is_empty());
    }

    #[test]
    fn an_offset_moves_the_lines() {
        let found = stored_lyrics(&column("[offset:500]\n[00:02.00]Sooner")).expect("lyrics");
        assert_eq!(found.synced.as_deref(), Some("[00:01.50]Sooner"));
    }

    #[test]
    fn plain_tag_lyrics_come_out_as_their_text() {
        let found = stored_lyrics(&column("First line\nSecond line")).expect("lyrics");
        assert!(found.synced.is_none());
        assert_eq!(found.plain.as_deref(), Some("First line\nSecond line"));
    }

    #[test]
    fn the_main_lyrics_win_over_a_translation() {
        let list = r#"[{"kind":"translation","lang":"deu","line":[{"start":1000,"value":"Hallo"}],"synced":true},
            {"kind":"main","lang":"eng","line":[{"start":1000,"value":"Hello"}],"synced":true}]"#;
        let found = stored_lyrics(list).expect("lyrics");
        assert_eq!(found.synced.as_deref(), Some("[00:01.00]Hello"));
    }

    #[test]
    fn raw_tags_are_read_when_the_parsed_list_is_missing() {
        let tags = BTreeMap::from([("raw:lyrics:eng".to_string(), vec!["Just words".to_string()])]);
        let found = raw_tag_lyrics(&serde_json::to_string(&tags).expect("json")).expect("lyrics");
        assert_eq!(found.plain.as_deref(), Some("Just words"));
    }
}
