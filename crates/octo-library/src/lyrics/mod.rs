//! Navidrome's lyrics model and parsers (`model/lyrics*.go`, v0.65.0) and the Go libraries under
//! them, ported byte for byte. `parse_embedded` is `model.ParseLyrics` with content sniffing (the
//! call Navidrome makes for a lyrics tag) and `list_json` is `json.Marshal(model.LyricList)`.
//!
//! Go strings are bytes, so the model keeps them as `Vec<u8>`: every value is valid UTF-8 except
//! where a Lyricsfile `!!binary` value decodes to other bytes, or a TTML cue's byte range cuts a
//! character, exactly as Navidrome's strings would hold them.

mod go;
mod go_tables;
mod json;
mod lrc;
mod lyricsfile;
mod normalize;
mod sanitize;
mod srt;
mod ttml;
mod xml;
mod yaml;

#[cfg(test)]
mod tests;

/// The main lyrics of a track (OpenSubsonic songLyrics v2 `kind`).
pub const LYRIC_KIND_MAIN: &str = "main";
/// A translation of the main lyrics.
pub const LYRIC_KIND_TRANSLATION: &str = "translation";
/// A pronunciation (transliteration) of the main lyrics.
pub const LYRIC_KIND_PRONUNCIATION: &str = "pronunciation";

/// The prefix Navidrome gives the agent id of a background-vocal layer.
const BACKGROUND_AGENT_PREFIX: &[u8] = b"__nd_bg__|";

/// Navidrome's `backgroundAgentID`: the background layer of an agent.
fn background_agent_id(agent_id: &[u8]) -> Vec<u8> {
    [BACKGROUND_AGENT_PREFIX, agent_id].concat()
}

/// Navidrome's `model.Cue`: one timed word or syllable of a line. `byte_start` and `byte_end`
/// are inclusive byte offsets into the line's value.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Cue {
    pub start: Option<i64>,
    pub end: Option<i64>,
    pub value: Vec<u8>,
    pub byte_start: i64,
    pub byte_end: i64,
    pub agent_id: Vec<u8>,
}

/// Navidrome's `model.Agent`: a voice the cues are attributed to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Agent {
    pub id: Vec<u8>,
    pub role: Vec<u8>,
    pub name: Vec<u8>,
}

/// Navidrome's `model.Line`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Line {
    pub start: Option<i64>,
    pub end: Option<i64>,
    pub value: Vec<u8>,
    pub cue: Vec<Cue>,
}

/// Navidrome's `model.Lyrics`. `line` is `None` where Go's slice is nil (it marshals as `null`)
/// and `Some` where Go's slice is allocated, even empty (it marshals as `[]`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Lyrics {
    pub display_artist: Vec<u8>,
    pub display_title: Vec<u8>,
    pub kind: Vec<u8>,
    pub lang: Vec<u8>,
    pub agents: Vec<Agent>,
    pub line: Option<Vec<Line>>,
    pub offset: Option<i64>,
    pub synced: bool,
}

impl Lyrics {
    /// Navidrome's `Lyrics.IsEmpty`: no lines.
    pub fn is_empty(&self) -> bool {
        self.line.as_ref().is_none_or(Vec::is_empty)
    }
}

/// Navidrome's `ParseLyrics(ctx, "", lang, []byte(text))`: drops one leading byte order mark,
/// tries TTML, SRT and Lyricsfile in that order, takes the first that yields lyrics, and
/// otherwise parses the text as LRC or plain text. The list may hold entries without lines
/// (an instrumental Lyricsfile); callers drop them with `is_empty`, as Navidrome's do.
///
/// Navidrome's only error on this path is the LRC parser's, which cannot fail, so this never
/// returns `Err`; the `Result` keeps Go's signature for the callers.
pub fn parse_embedded(lang: &str, text: &str) -> Result<Vec<Lyrics>, String> {
    let contents = text.strip_prefix('\u{feff}').unwrap_or(text);
    let probes: [fn(&str, &str) -> Vec<Lyrics>; 3] = [ttml::parse, srt::parse, lyricsfile::parse];
    for probe in probes {
        let list = probe(lang, contents);
        if !list.is_empty() {
            return Ok(list);
        }
    }
    Ok(lrc::plain(lang, contents))
}

/// Go's `json.Marshal(model.LyricList(list))`, byte for byte: `[]` when the list is empty.
pub fn list_json(list: &[Lyrics]) -> String {
    let mut out = String::new();
    json::push_list(&mut out, list);
    out
}
