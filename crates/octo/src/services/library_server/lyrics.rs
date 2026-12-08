//! Local lyrics reading for Octo's own library (`getLyricsBySongId` and `getLyrics`).
//!
//! Reads sidecar `.lrc` / `.txt` files beside the audio file first (matching Octo's
//! `song_lyrics` precedence), then indexed tag lyrics (`raw_lyrics` / `lyrics`) from
//! `library.db`, and finally falls back to reading tags directly from disk.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use octo_core::common::dotnet::is_null_or_white_space;
use octo_core::lyrics::lyrics_models::LyricsResult;
use octo_core::lyrics::lyrics_text::LyricsText;

use crate::services::gate::file_lock::with_header_lock;
use crate::services::lyrics::song_lyrics;
use crate::services::state_file;

use super::query::ResolvedSongFile;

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

    if let Some(raw) = resolved.raw_lyrics.as_deref()
        && let Some(result) = classify_text(raw.to_string())
    {
        return Some(result);
    }

    if !resolved.lyrics.is_empty()
        && let Some(result) = classify_text(resolved.lyrics.clone())
    {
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

/// The lyrics in a file's tags, read under the file's shared lock.
pub(crate) fn tag_lyrics(path: &Path) -> std::io::Result<Option<String>> {
    with_header_lock(path, || song_lyrics::read_tag_lyrics(path))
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
