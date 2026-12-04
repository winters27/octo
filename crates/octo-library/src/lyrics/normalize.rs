//! Navidrome's lyrics normalization (`model/lyrics_normalize.go`) and `normalizeLyricLang`
//! (`model/lyrics_ttml.go`), v0.65.0.

use std::collections::HashMap;

use super::go::{to_lower, to_lower_bytes, trim_space, trim_space_bytes};
use super::{Cue, Line, Lyrics};

/// Navidrome's `normalizeLyricLang`: trimmed and lowercased, `xxx` when empty.
pub(super) fn normalize_lyric_lang(lang: &str) -> String {
    let lang = to_lower(trim_space(lang));
    if lang.is_empty() { "xxx".to_owned() } else { lang }
}

/// `normalize_lyric_lang` over Go string bytes that may not be valid UTF-8.
pub(super) fn normalize_lyric_lang_bytes(lang: &[u8]) -> Vec<u8> {
    let lang = to_lower_bytes(trim_space_bytes(lang));
    if lang.is_empty() { b"xxx".to_vec() } else { lang }
}

/// Navidrome's `normalizeLyrics`. Go also turns an empty agent list into nil, which marshals
/// the same, so only the lines change here.
pub(super) fn normalize_lyrics(mut lyrics: Lyrics) -> Lyrics {
    lyrics.line = lyrics.line.map(normalize_cue_lines);
    lyrics
}

/// Navidrome's `normalizeCueLines`: each line's cues get their ends, falling back to the line's
/// own end and then to the next line's start.
pub(super) fn normalize_cue_lines(mut lines: Vec<Line>) -> Vec<Line> {
    for i in 0..lines.len() {
        let fallback_end = lines[i]
            .end
            .or_else(|| lines.get(i + 1).and_then(|next| next.start));
        let line = std::mem::take(&mut lines[i]);
        lines[i] = normalize_cue_line(line, fallback_end);
    }
    lines
}

/// Navidrome's `normalizeLineTiming`: a line without its own start or end takes the earliest
/// cue start and the latest cue end (or start).
pub(super) fn normalize_line_timing(mut line: Line) -> Line {
    if line.cue.is_empty() {
        return line;
    }
    let mut earliest_start: Option<i64> = None;
    let mut latest_end: Option<i64> = None;
    for cue in &line.cue {
        if let Some(start) = cue.start
            && earliest_start.is_none_or(|earliest| start < earliest)
        {
            earliest_start = Some(start);
        }
        if let Some(end) = cue.end.or(cue.start)
            && latest_end.is_none_or(|latest| end > latest)
        {
            latest_end = Some(end);
        }
    }
    if line.start.is_none() {
        line.start = earliest_start;
    }
    if line.end.is_none() {
        line.end = latest_end;
    }
    line
}

/// Navidrome's `normalizeCueLine`.
fn normalize_cue_line(mut line: Line, fallback_end: Option<i64>) -> Line {
    if line.cue.is_empty() {
        return line;
    }
    line.cue = normalize_cue_ends_by_agent(std::mem::take(&mut line.cue), fallback_end);
    normalize_line_timing(line)
}

/// Navidrome's `normalizeCueEndsByAgent`: each agent's cues, in document order, get their ends
/// on their own, then go back to their original positions.
fn normalize_cue_ends_by_agent(cues: Vec<Cue>, fallback_end: Option<i64>) -> Vec<Cue> {
    let mut group_of: HashMap<&[u8], usize> = HashMap::new();
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for (i, cue) in cues.iter().enumerate() {
        let next = groups.len();
        let group = *group_of.entry(cue.agent_id.as_slice()).or_insert(next);
        if group == next {
            groups.push(Vec::new());
        }
        groups[group].push(i);
    }
    drop(group_of);
    if groups.len() <= 1 {
        return normalize_cue_ends(cues, fallback_end);
    }
    let mut out = cues.clone();
    for positions in &groups {
        let group: Vec<Cue> = positions.iter().map(|&pos| cues[pos].clone()).collect();
        let group = normalize_cue_ends(group, fallback_end);
        for (cue, &pos) in group.into_iter().zip(positions) {
            out[pos] = cue;
        }
    }
    out
}

/// Navidrome's `NormalizeCueEnds`: a cue without an end takes the next cue's start, then the
/// fallback; an end never passes the next cue's start nor precedes the cue's own start; and if
/// any cue still has no end, no cue keeps one.
fn normalize_cue_ends(mut cues: Vec<Cue>, fallback_end: Option<i64>) -> Vec<Cue> {
    for i in 0..cues.len() {
        let next_start = cues.get(i + 1).and_then(|next| next.start);
        let mut end = cues[i].end.or(next_start).or(fallback_end);
        if let (Some(e), Some(next)) = (end, next_start)
            && e > next
        {
            end = Some(next);
        }
        if let (Some(e), Some(start)) = (end, cues[i].start)
            && e < start
        {
            end = Some(start);
        }
        cues[i].end = end;
    }
    if cues.iter().any(|cue| cue.end.is_none()) {
        for cue in &mut cues {
            cue.end = None;
        }
    }
    cues
}
