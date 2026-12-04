//! Navidrome's LRC and plain-text parser (`model/lyrics_lrc.go` and `plainLRC` in
//! `model/lyrics_parse.go`, v0.65.0): synced LRC with ID tags, repeated timestamps, Enhanced
//! LRC word timing and `[bg:]` background-vocal lines; anything without a timestamp at the
//! start of a line is plain text.

use std::sync::LazyLock;

use regex::{Captures, Regex};

use super::go::{is_space, parse_int, sort_func, trim_space};
use super::normalize::normalize_cue_lines;
use super::sanitize::sanitize_text;
use super::{Agent, Cue, Line, Lyrics, background_agent_id};

/// Navidrome's `timeRegexString`: `[mm:ss]`, with optional hours and up to three fraction
/// digits. Go's `\s` is `[\t\n\f\r ]`, spelled out below.
const TIME: &str = r"\[([0-9]{1,2}:)?([0-9]{1,2}):([0-9]{1,2})(\.[0-9]{1,3})?\]";

fn compile(pattern: &str) -> Regex {
    Regex::new(pattern).expect("the LRC patterns are valid")
}

/// Navidrome's `syncRegex`: a timestamp at the start of the text or of a line.
static SYNC: LazyLock<Regex> = LazyLock::new(|| compile(&format!(r"(^|\n)[\t\n\f\r ]*{TIME}")));
/// Navidrome's `timeRegex`.
static TIME_TAG: LazyLock<Regex> = LazyLock::new(|| compile(TIME));
/// Navidrome's `lrcIdRegex`.
static ID_TAG: LazyLock<Regex> = LazyLock::new(|| compile(r"\[(ar|ti|offset|lang):([^\]]+)\]"));
/// Navidrome's `bgTagRegex`.
static BG_TAG: LazyLock<Regex> = LazyLock::new(|| compile(r"^\[bg:(.*)\]$"));
/// Navidrome's `unknownTagRegex`.
static UNKNOWN_TAG: LazyLock<Regex> = LazyLock::new(|| compile(r"^\[[A-Za-z][^\]:]*:[^\]]*\]"));
/// Navidrome's `enhancedLRCRegex`: an inline `<mm:ss.xx>` word marker.
static ENHANCED: LazyLock<Regex> =
    LazyLock::new(|| compile(r"<([0-9]{1,2}:)?([0-9]{1,2}):([0-9]{1,2})(\.[0-9]{1,3})?>"));

/// Navidrome's `plainLRC`: the LRC parse as a list, empty when it has no lines.
pub(super) fn plain(lang: &str, contents: &str) -> Vec<Lyrics> {
    let lyrics = parse(lang, contents);
    if lyrics.is_empty() {
        Vec::new()
    } else {
        vec![lyrics]
    }
}

/// The text a timestamp's digits stand for. The patterns only let ASCII digits through, at
/// most three, so Go's `strconv.ParseInt` there cannot fail.
fn digits(s: &str) -> i64 {
    s.bytes().fold(0, |acc, b| acc * 10 + i64::from(b - b'0'))
}

/// Navidrome's `parseTime` over a match of `TIME_TAG` or `ENHANCED` (Navidrome rewrites an
/// Enhanced marker to `[...]` and reparses it; the groups are the same, so the value is too).
fn parse_time(caps: &Captures<'_>) -> i64 {
    let hours = caps
        .get(1)
        .map_or(0, |m| digits(m.as_str().trim_end_matches(':')));
    let minutes = caps.get(2).map_or(0, |m| digits(m.as_str()));
    let seconds = caps.get(3).map_or(0, |m| digits(m.as_str()));
    let millis = caps.get(4).map_or(0, |m| {
        let fraction = m.as_str();
        let value = digits(&fraction[1..]);
        match fraction.len() {
            3 => value * 10,
            2 => value * 100,
            _ => value,
        }
    });
    (((hours * 60 + minutes) * 60 + seconds) * 1000) + millis
}

/// The state Navidrome's `parseLRC` keeps between lines, with its `flushLine` closure.
#[derive(Default)]
struct Builder {
    lines: Vec<Line>,
    prior_line: String,
    timestamps: Vec<i64>,
    pending_bg: Vec<String>,
    has_bg: bool,
}

impl Builder {
    /// Navidrome's `flushLine`: the pending text (with its `[bg:]` layers) becomes one line per
    /// timestamp, its word cues shifted to each repeat.
    fn flush(&mut self) {
        let (value, cues) = parse_enhanced_line(&self.prior_line);
        let (value, cues, merged) = merge_bg_layers(value, cues, &self.pending_bg);
        self.has_bg = self.has_bg || merged;
        if let Some(&first) = self.timestamps.first() {
            for &timestamp in &self.timestamps {
                self.lines.push(Line {
                    start: Some(timestamp),
                    end: None,
                    value: value.clone().into_bytes(),
                    cue: shift_cues(&cues, timestamp.wrapping_sub(first)),
                });
            }
        }
        self.timestamps.clear();
        self.pending_bg.clear();
    }
}

/// Navidrome's `parseLRC`. Its only error comes from `parseTime`, which the patterns make
/// infallible, so this returns the lyrics directly.
pub(super) fn parse(language: &str, text: &str) -> Lyrics {
    let text = sanitize_text(text);
    let mut language = language.to_owned();
    let mut artist = String::new();
    let mut title = String::new();
    let mut offset: Option<i64> = None;
    let synced = SYNC.is_match(&text);
    let mut valid_line = false;
    let mut repeated = false;
    let mut b = Builder::default();

    for raw in text.split('\n') {
        let line = trim_space(raw);
        if line.is_empty() {
            if valid_line {
                b.prior_line.push('\n');
            }
            continue;
        }
        if !synced {
            b.lines.push(Line {
                value: line.as_bytes().to_vec(),
                ..Line::default()
            });
            continue;
        }
        if let Some(tag) = ID_TAG.captures(line) {
            let value = trim_space(tag.get(2).map_or("", |m| m.as_str()));
            match tag.get(1).map_or("", |m| m.as_str()) {
                "ar" => artist = sanitize_text(value),
                "lang" => language = sanitize_text(value),
                "offset" => {
                    if let Some(parsed) = parse_int(value, 10) {
                        offset = Some(parsed);
                    }
                }
                "ti" => title = sanitize_text(value),
                _ => {}
            }
            continue;
        }
        if let Some(bg) = BG_TAG.captures(line) {
            if valid_line {
                b.pending_bg.push(bg.get(1).map_or("", |m| m.as_str()).to_owned());
            }
            continue;
        }
        if UNKNOWN_TAG.is_match(line) {
            continue;
        }
        let times: Vec<Captures<'_>> = TIME_TAG.captures_iter(line).collect();
        if times.len() > 1 {
            repeated = true;
        }
        let starts_line = times
            .first()
            .and_then(|caps| caps.get(0))
            .is_some_and(|m| m.start() == 0);
        if !starts_line {
            // A line without a timestamp, or with one after some text, continues the last line.
            if valid_line {
                b.prior_line.push('\n');
                b.prior_line.push_str(line);
            }
            continue;
        }
        if valid_line {
            b.flush();
        }
        let mut end = 0;
        for caps in &times {
            let Some(whole) = caps.get(0) else { continue };
            // Later timestamps count only while nothing but space separates them.
            if end != 0 && !trim_space(&line[end..whole.start()]).is_empty() {
                break;
            }
            end = whole.end();
            b.timestamps.push(parse_time(caps));
        }
        b.prior_line = if end >= line.len() {
            String::new()
        } else {
            trim_space(&line[end..]).to_owned()
        };
        valid_line = true;
    }
    if valid_line {
        b.flush();
    }
    if b.has_bg {
        fill_main_agent_id(&mut b.lines);
    }
    // Repeated timestamps can leave lines out of order; Go sorts them with its unstable
    // `slices.SortFunc`, whose order for equal starts the port keeps.
    if repeated {
        sort_func(&mut b.lines, |a, c| a.start.cmp(&c.start));
    }
    let agents = if b.has_bg {
        vec![
            Agent {
                id: b"main".to_vec(),
                role: b"main".to_vec(),
                name: Vec::new(),
            },
            Agent {
                id: background_agent_id(b"main"),
                role: b"bg".to_vec(),
                name: Vec::new(),
            },
        ]
    } else {
        Vec::new()
    };
    Lyrics {
        display_artist: artist.into_bytes(),
        display_title: title.into_bytes(),
        kind: Vec::new(),
        lang: language.into_bytes(),
        agents,
        line: Some(normalize_cue_lines(b.lines)),
        offset,
        synced,
    }
}

/// Navidrome's `mergeBgLayers`: each `[bg:]` line with word cues is appended to the line's
/// value (after a space) and its cues join as the background agent's.
fn merge_bg_layers(mut value: String, mut cues: Vec<Cue>, bg_lines: &[String]) -> (String, Vec<Cue>, bool) {
    let mut merged = false;
    for bg in bg_lines {
        let (bg_value, bg_cues) = parse_enhanced_line(bg);
        if bg_cues.is_empty() {
            continue;
        }
        let mut offset = 0;
        if !value.is_empty() {
            offset = value.len() as i64 + 1;
            value.push(' ');
        }
        value.push_str(&bg_value);
        for mut cue in bg_cues {
            cue.byte_start = cue.byte_start.wrapping_add(offset);
            cue.byte_end = cue.byte_end.wrapping_add(offset);
            cue.agent_id = background_agent_id(b"main");
            cues.push(cue);
        }
        merged = true;
    }
    (value, cues, merged)
}

/// Navidrome's `fillMainAgentID`.
fn fill_main_agent_id(lines: &mut [Line]) {
    for line in lines {
        for cue in &mut line.cue {
            if cue.agent_id.is_empty() {
                cue.agent_id = b"main".to_vec();
            }
        }
    }
}

/// Navidrome's `parseEnhancedLine`: the line's text without its `<mm:ss.xx>` markers, and one
/// cue per marker that has text after it, with inclusive byte offsets into the trimmed text.
/// A marker at the very end gives the last cue its end.
fn parse_enhanced_line(text: &str) -> (String, Vec<Cue>) {
    let matches: Vec<Captures<'_>> = ENHANCED.captures_iter(text).collect();
    if matches.is_empty() {
        return (trim_space(text).to_owned(), Vec::new());
    }
    struct Segment {
        start: i64,
        raw_start: usize,
        raw_end: usize,
    }
    let mut segments: Vec<Segment> = Vec::with_capacity(matches.len());
    let mut raw = String::new();
    let mut trailing_end: Option<i64> = None;
    for (i, caps) in matches.iter().enumerate() {
        let Some(whole) = caps.get(0) else { continue };
        let time = parse_time(caps);
        let text_end = matches
            .get(i + 1)
            .and_then(|next| next.get(0))
            .map_or(text.len(), |next| next.start());
        let word = &text[whole.end()..text_end];
        if word.is_empty() {
            if i == matches.len() - 1 {
                trailing_end = Some(time);
            }
            continue;
        }
        let raw_start = raw.len();
        raw.push_str(word);
        segments.push(Segment {
            start: time,
            raw_start,
            raw_end: raw.len(),
        });
    }
    if segments.is_empty() {
        let stripped = ENHANCED.replace_all(text, "");
        return (trim_space(&stripped).to_owned(), Vec::new());
    }
    let left_trim = raw.len() - raw.trim_start_matches(is_space).len();
    let right_trim = raw.len() - raw.trim_end_matches(is_space).len();
    let trimmed_end = (raw.len() - right_trim).max(left_trim);
    let mut cues = Vec::with_capacity(segments.len());
    for segment in &segments {
        let byte_start = segment.raw_start.max(left_trim);
        let byte_end = segment.raw_end.min(trimmed_end);
        if byte_start >= byte_end {
            continue;
        }
        cues.push(Cue {
            start: Some(segment.start),
            end: None,
            value: raw.as_bytes()[byte_start..byte_end].to_vec(),
            byte_start: (byte_start - left_trim) as i64,
            byte_end: (byte_end - left_trim) as i64 - 1,
            agent_id: Vec::new(),
        });
    }
    if let (Some(end), Some(last)) = (trailing_end, cues.last_mut()) {
        last.end = Some(end);
    }
    (trim_space(&raw).to_owned(), cues)
}

/// Navidrome's `shiftELRCCues`: copies of the cues moved by `offset` milliseconds.
fn shift_cues(cues: &[Cue], offset: i64) -> Vec<Cue> {
    cues.iter()
        .map(|cue| Cue {
            start: cue.start.map(|start| start.wrapping_add(offset)),
            end: cue.end.map(|end| end.wrapping_add(offset)),
            ..cue.clone()
        })
        .collect()
}
