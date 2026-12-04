//! go-taglib's Go side in Navidrome (`adapters/gotaglib/gotaglib.go`): TagLib's keys lowercased,
//! the format's raw tags folded in, track and disc tuples split, lyrics given a language, the
//! TIPL frame read as roles, and the length rounded to 10 ms.

use super::clean::Tags;
use crate::extract::split_stored;
use crate::ids::go_lower;
use crate::read::{Container, RawRead};

const ITUNES_KEY_PREFIX: &str = "----:com.apple.iTunes:";

/// Navidrome's `metadata.Info` for one read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct GoLayer {
    pub(super) tags: Tags,
    /// Rounded to 10 ms, halves up.
    pub(super) duration_ms: i64,
    pub(super) bit_rate: i64,
    pub(super) sample_rate: i64,
    pub(super) bit_depth: i64,
    pub(super) channels: i64,
    pub(super) codec: String,
    pub(super) has_picture: bool,
}

impl GoLayer {
    /// Navidrome's `extractMetadata` over a stored read. Keys that lowercase alike keep the
    /// value of the last in byte order; the format's raw tags that would fill a taken key keep
    /// the first.
    pub(super) fn from_raw(raw: &RawRead) -> GoLayer {
        let (property_map, raw_tags) = split_stored(raw);
        let mut tags = Tags::new();
        for (key, values) in property_map {
            tags.insert(go_lower(&key), values);
        }
        match raw.container {
            Container::Mpeg | Container::Wav | Container::Aiff => id3_frames(&raw_tags, &mut tags),
            Container::Mp4 => fill_absent(&raw_tags, &mut tags, |key| {
                go_lower(key.strip_prefix(ITUNES_KEY_PREFIX).unwrap_or(key))
            }),
            Container::Asf => fill_absent(&raw_tags, &mut tags, go_lower),
            _ => {}
        }
        parse_tuple(&mut tags, "track");
        parse_tuple(&mut tags, "disc");
        parse_lyrics(&mut tags);
        parse_tipl(&mut tags);
        tags.remove("tmcl");
        let audio = &raw.audio;
        GoLayer {
            tags,
            duration_ms: round_to_10ms(audio.duration_ms),
            bit_rate: audio.bit_rate,
            sample_rate: audio.sample_rate,
            bit_depth: audio.bit_depth.unwrap_or(0),
            channels: audio.channels,
            codec: audio.codec.clone(),
            has_picture: raw.has_picture,
        }
    }
}

/// Go's `Duration.Round(10 * time.Millisecond)` on a whole number of milliseconds.
pub(super) fn round_to_10ms(ms: i64) -> i64 {
    let rest = ms.rem_euclid(10);
    if rest * 2 < 10 {
        ms - rest
    } else {
        ms + (10 - rest)
    }
}

/// `parseID3v2Frames`: `USLT:<lang>` and `SYLT:<lang>` frames as `lyrics:<lang>`, then no plain
/// `lyrics` once any `lyrics:` key is there.
fn id3_frames(raw: &Tags, tags: &mut Tags) {
    for (key, values) in raw {
        let lower = go_lower(key);
        if (lower.starts_with("uslt:") || lower.starts_with("sylt:"))
            && let Some((_, lang)) = lower.split_once(':')
            && !lang.is_empty()
        {
            tags.entry(format!("lyrics:{lang}"))
                .or_default()
                .extend(values.iter().cloned());
        }
    }
    if tags.keys().any(|key| key.starts_with("lyrics:")) {
        tags.remove("lyrics");
    }
}

/// `parseMP4Atoms` and `parseASFAttributes`: each raw tag under its normalized key, when free.
fn fill_absent(raw: &Tags, tags: &mut Tags, normalize: impl Fn(&str) -> String) {
    for (key, values) in raw {
        let key = normalize(key);
        tags.entry(key).or_insert_with(|| values.clone());
    }
}

/// `parseTuple`: `<prop>number` of `N/Total` becomes `N`, and `<prop>total` the total.
fn parse_tuple(tags: &mut Tags, prop: &str) {
    let name = format!("{prop}number");
    let Some(first) = tags.get(&name).and_then(|values| values.first()).cloned() else {
        return;
    };
    let parts: Vec<&str> = first.split('/').collect();
    tags.insert(name, vec![parts[0].to_owned()]);
    if parts.len() == 2 {
        tags.insert(format!("{prop}total"), vec![parts[1].to_owned()]);
    }
}

/// `parseLyrics`: plain `lyrics` becomes `lyrics:xxx`, over any `lyrics:xxx` there.
fn parse_lyrics(tags: &mut Tags) {
    if tags.get("lyrics").is_some_and(|lyrics| !lyrics.is_empty())
        && let Some(lyrics) = tags.remove("lyrics")
    {
        tags.insert("lyrics:xxx".to_owned(), lyrics);
    }
}

/// The TIPL roles Navidrome reads, by TIPL word.
fn tipl_role(word: &str) -> Option<&'static str> {
    match word {
        "arranger" => Some("arranger"),
        "engineer" => Some("engineer"),
        "producer" => Some("producer"),
        "mix" => Some("mixer"),
        "DJ-mix" => Some("djmixer"),
        _ => None,
    }
}

/// `parseTIPL`: `arranger A B engineer C` becomes `arranger: [A B]`, `engineer: [C]`.
fn parse_tipl(tags: &mut Tags) {
    let Some(tipl) = tags.get("tipl").and_then(|values| values.first()).cloned() else {
        return;
    };
    let mut role: Option<&'static str> = None;
    let mut words: Vec<&str> = Vec::new();
    for part in tipl.split(' ') {
        if let Some(next) = tipl_role(part) {
            add_tipl_role(tags, role, &words);
            role = Some(next);
            words.clear();
            continue;
        }
        words.push(part);
    }
    add_tipl_role(tags, role, &words);
    tags.remove("tipl");
}

fn add_tipl_role(tags: &mut Tags, role: Option<&'static str>, words: &[&str]) {
    if let Some(role) = role
        && !words.is_empty()
    {
        tags.entry(role.to_owned()).or_default().push(words.join(" "));
    }
}
