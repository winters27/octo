//! Navidrome's LRCLIB Lyricsfile parser (`model/lyrics_lyricsfile.go`, v0.65.0): a YAML
//! document with `version: "1.0"`, metadata, and lines with optional per-word timing.
//! Overlapping lines are given voices, the lowest free voice first.

use std::cmp::Reverse;
use std::collections::{BTreeSet, BinaryHeap};

use super::go::trim_space_bytes;
use super::normalize::{normalize_lyric_lang_bytes, normalize_lyrics};
use super::sanitize::sanitize_bytes;
use super::yaml::{LineEntry, decode_lyricsfile};
use super::{Agent, Cue, LYRIC_KIND_MAIN, Line, Lyrics};

/// Navidrome's `parseLyricsfile`. An empty list stands for Go's error (not YAML) and its "not a
/// Lyricsfile" result alike, which `ParseLyrics` treats the same way.
pub(super) fn parse(lang: &str, contents: &str) -> Vec<Lyrics> {
    let Ok(doc) = decode_lyricsfile(contents) else {
        return Vec::new();
    };
    if trim_space_bytes(&doc.version) != b"1.0" {
        return Vec::new();
    }
    // The document's language, else the caller's.
    let doc_lang: &[u8] = if trim_space_bytes(&doc.metadata.language).is_empty() {
        lang.as_bytes()
    } else {
        &doc.metadata.language
    };
    let mut lyrics = Lyrics {
        display_artist: sanitize_bytes(&doc.metadata.artist),
        display_title: sanitize_bytes(&doc.metadata.title),
        lang: normalize_lyric_lang_bytes(doc_lang),
        kind: LYRIC_KIND_MAIN.as_bytes().to_vec(),
        ..Lyrics::default()
    };
    if doc.metadata.offset_ms != 0 {
        lyrics.offset = Some(doc.metadata.offset_ms);
    }
    if doc.metadata.instrumental {
        return vec![normalize_lyrics(lyrics)];
    }
    if doc.lines.is_empty() {
        let lines = build_plain_lines(&doc.plain);
        if lines.is_empty() {
            return Vec::new();
        }
        lyrics.line = Some(lines);
        return vec![normalize_lyrics(lyrics)];
    }
    let (lines, agents) = build_lines(&doc.lines);
    lyrics.line = Some(lines);
    lyrics.agents = agents;
    lyrics.synced = true;
    vec![normalize_lyrics(lyrics)]
}

/// Navidrome's `buildLyricsfileLines`: each line takes the lowest voice no earlier line still
/// holds at its start; voices are named only when there are cues and more than one voice.
///
/// Go scans every held voice for each line; the heap of held ends and the set of freed voices
/// pick the same voice (the lowest one not held) in logarithmic time.
fn build_lines(entries: &[LineEntry]) -> (Vec<Line>, Vec<Agent>) {
    let ends: Vec<Option<i64>> = entries
        .iter()
        .enumerate()
        .map(|(i, entry)| line_end(entry, entries.get(i + 1).map(|next| next.start_ms)))
        .collect();
    let mut held: BinaryHeap<Reverse<(i64, usize)>> = BinaryHeap::new();
    let mut freed: BTreeSet<usize> = BTreeSet::new();
    let mut voices = 0usize;
    let mut any_cues = false;
    let mut lines = Vec::with_capacity(entries.len());
    for (entry, end) in entries.iter().zip(&ends) {
        while let Some(&Reverse((held_end, voice))) = held.peek() {
            if held_end > entry.start_ms {
                break;
            }
            held.pop();
            freed.insert(voice);
        }
        let voice = freed.pop_first().unwrap_or_else(|| {
            voices += 1;
            voices - 1
        });
        let agent_id = format!("voice-{voice}").into_bytes();
        let (cues, value) = words_to_line_cues(entry, &agent_id);
        any_cues = any_cues || !cues.is_empty();
        lines.push(Line {
            start: Some(entry.start_ms),
            end: *end,
            value,
            cue: cues,
        });
        held.push(Reverse((end.unwrap_or(entry.start_ms), voice)));
    }
    if voices <= 1 || !any_cues {
        for line in &mut lines {
            for cue in &mut line.cue {
                cue.agent_id.clear();
            }
        }
        return (lines, Vec::new());
    }
    let agents = (0..voices)
        .map(|voice| Agent {
            id: format!("voice-{voice}").into_bytes(),
            role: if voice == 0 {
                b"main".to_vec()
            } else {
                b"voice".to_vec()
            },
            name: Vec::new(),
        })
        .collect();
    (lines, agents)
}

/// Navidrome's `lyricsfileLineEnd`: the line's own end, else its last word's, else the next
/// line's start.
fn line_end(entry: &LineEntry, next_start: Option<i64>) -> Option<i64> {
    entry
        .end_ms
        .or_else(|| entry.words.last().and_then(|word| word.end_ms))
        .or(next_start)
}

/// Navidrome's `buildPlainLyricsfileLines`: the sanitized `plain` text, one untimed line per
/// non-blank line.
fn build_plain_lines(plain: &[u8]) -> Vec<Line> {
    sanitize_bytes(plain)
        .split(|&b| b == b'\n')
        .map(trim_space_bytes)
        .filter(|value| !value.is_empty())
        .map(|value| Line {
            value: value.to_vec(),
            ..Line::default()
        })
        .collect()
}

/// Navidrome's `wordsToLineCues`: the line's value is its words joined (unsanitized, as Go
/// does, so the offsets land inside it), each word a cue with inclusive byte offsets; a cue
/// without an end takes the next word's start. Without words the value is the sanitized text.
fn words_to_line_cues(entry: &LineEntry, agent_id: &[u8]) -> (Vec<Cue>, Vec<u8>) {
    if entry.words.is_empty() {
        return (Vec::new(), sanitize_bytes(&entry.text));
    }
    let value: Vec<u8> = entry
        .words
        .iter()
        .flat_map(|word| word.text.iter().copied())
        .collect();
    let mut cursor: i64 = 0;
    let mut cues: Vec<Cue> = entry
        .words
        .iter()
        .map(|word| {
            let byte_start = cursor;
            let mut byte_end = byte_start;
            if !word.text.is_empty() {
                byte_end = byte_start + word.text.len() as i64 - 1;
                cursor = byte_end + 1;
            }
            Cue {
                start: Some(word.start_ms),
                end: word.end_ms,
                value: word.text.clone(),
                byte_start,
                byte_end,
                agent_id: agent_id.to_vec(),
            }
        })
        .collect();
    let mut next_start: Option<i64> = None;
    // Walked backward, `next_start` is the following word's start (`None` for the last word,
    // which Go leaves alone).
    for cue in cues.iter_mut().rev() {
        if cue.end.is_none() {
            cue.end = next_start;
        }
        next_start = cue.start;
    }
    (cues, value)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::super::yaml::{LineEntry, WordEntry};
    use super::{build_lines, line_end};

    /// Go's voice assignment as Navidrome writes it: drop every held voice that ended by the
    /// line's start, then scan up from voice 0 for one not held.
    fn go_voices(entries: &[LineEntry]) -> Vec<usize> {
        let mut active: HashMap<usize, i64> = HashMap::new();
        let mut voices = Vec::with_capacity(entries.len());
        for (i, entry) in entries.iter().enumerate() {
            let end = line_end(entry, entries.get(i + 1).map(|next| next.start_ms));
            active.retain(|_, held_end| *held_end > entry.start_ms);
            let mut voice = 0;
            while active.contains_key(&voice) {
                voice += 1;
            }
            voices.push(voice);
            active.insert(voice, end.unwrap_or(entry.start_ms));
        }
        voices
    }

    #[test]
    fn voices_match_gos_scan_over_overlapping_lines() {
        // A fixed xorshift sequence: unordered starts, missing ends, long and short overlaps.
        let mut state: u64 = 0x2026_1204;
        let mut next = |bound: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % bound) as i64
        };
        for round in 0..500u64 {
            let count = 1 + round % 40;
            let mut start = 0i64;
            let entries: Vec<LineEntry> = (0..count)
                .map(|_| {
                    start += next(400) - 50;
                    let end = (next(3) != 0).then(|| start + next(2000) - 100);
                    LineEntry {
                        text: b"w".to_vec(),
                        start_ms: start,
                        end_ms: end,
                        words: vec![WordEntry {
                            text: b"w".to_vec(),
                            start_ms: start,
                            end_ms: None,
                        }],
                    }
                })
                .collect();
            let want = go_voices(&entries);
            let (lines, agents) = build_lines(&entries);
            let max_voice = want.iter().copied().max().unwrap_or(0);
            if max_voice == 0 {
                assert!(agents.is_empty(), "round {round}");
                continue;
            }
            assert_eq!(agents.len(), max_voice + 1, "round {round}");
            let got: Vec<usize> = lines
                .iter()
                .map(|line| {
                    let id = String::from_utf8(line.cue[0].agent_id.clone()).expect("voice ids are ASCII");
                    id.trim_start_matches("voice-").parse().expect("a voice number")
                })
                .collect();
            assert_eq!(got, want, "round {round}");
        }
    }
}
