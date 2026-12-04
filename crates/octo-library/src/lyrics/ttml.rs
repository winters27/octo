//! Navidrome's TTML parser (`model/lyrics_ttml.go`, v0.65.0): `<p>` lines with `<span>` word
//! timing, `<br/>` breaks, `ttm:agent` voices and `x-bg` background layers, `<translation>` and
//! `<transliteration>` tracks keyed to the main lines, and TTML's clock, offset and frame times.
//!
//! Go walks the document with mutually recursive functions; this port keeps the same walk on an
//! explicit stack of frames, one per open element, so no document can overflow the Rust stack.
//! Each frame holds what its Go function holds in locals, and a frame's end hands its result to
//! the frame below it as the Go function returns it to its caller.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::{Captures, Regex};

use super::go::{
    equal_fold, float_to_int, is_space, parse_float, parse_int, to_lower, trim_space, trim_space_bytes,
};
use super::normalize::{normalize_line_timing, normalize_lyric_lang, normalize_lyrics};
use super::sanitize::sanitize_text;
use super::xml::{Attr, Decoder, StartElement, Token};
use super::{
    Agent, BACKGROUND_AGENT_PREFIX, Cue, LYRIC_KIND_MAIN, LYRIC_KIND_PRONUNCIATION, LYRIC_KIND_TRANSLATION,
    Line, Lyrics, background_agent_id,
};

const DEFAULT_FRAME_RATE: f64 = 30.0;
const DEFAULT_SUB_FRAME_RATE: f64 = 1.0;
const DEFAULT_TICK_RATE: f64 = 1.0;

/// The deepest element nesting read as TTML. Go has no limit, but its walk does work in
/// proportion to the depth for every piece of text (pieces are handed up, and every timed span
/// sanitizes its whole text again), so a crafted document of a few megabytes nested a million
/// deep would take hours. Real TTML lyrics nest well under 16 deep; a deeper document is not
/// read as TTML and falls through to the next format, as any other non-TTML text does.
const MAX_DEPTH: usize = 256;

/// Navidrome's `offsetTimeRegex`.
static OFFSET_TIME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([0-9]+(?:\.[0-9]+)?)(h|m|s|ms|f|t)$").expect("the TTML offset time pattern is valid")
});
/// Navidrome's `xmlEncodingRegex`, with Go's `\s` spelled out.
static XML_ENCODING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)<\?xml([^>]*?)encoding[\t\n\f\r ]*=[\t\n\f\r ]*["'][^"']+["']([^>]*)\?>"#)
        .expect("the XML declaration pattern is valid")
});

/// Navidrome's `ttmlTimeKind`.
#[derive(Clone, Copy)]
enum TimeKind {
    Absolute,
    Offset,
    Ambiguous,
}

/// Navidrome's `ttmlTimingParams`.
#[derive(Clone, Copy)]
struct Params {
    frame_rate: f64,
    sub_frame_rate: f64,
    tick_rate: f64,
}

/// Navidrome's `ttmlTimingContext`.
#[derive(Clone, Default)]
struct Ctx {
    lang: String,
    role: String,
    agent_id: String,
    begin: i64,
    has_begin: bool,
    end: i64,
    has_end: bool,
    invalid: bool,
}

/// Navidrome's `ttmlPiece`.
#[derive(Clone)]
struct Piece {
    raw: String,
    cue: Option<Cue>,
    is_break: bool,
}

impl Piece {
    fn text(raw: String) -> Self {
        Piece {
            raw,
            cue: None,
            is_break: false,
        }
    }

    fn line_break() -> Self {
        Piece {
            raw: String::new(),
            cue: None,
            is_break: true,
        }
    }
}

/// Navidrome's `ttmlMetadataEntry`.
struct MetadataEntry {
    key: String,
    line: Line,
    seq: usize,
}

/// Navidrome's `ttmlLineRef`.
struct LineRef {
    order: usize,
    line: Line,
}

/// Navidrome's `ttmlDefinedAgent` (its id is the key it is stored under).
struct DefinedAgent {
    typ: String,
    name: String,
}

/// One of Navidrome's translation or pronunciation track maps, with its language order.
#[derive(Default)]
struct Track {
    lang_order: Vec<String>,
    entries_by_lang: HashMap<String, Vec<MetadataEntry>>,
}

#[derive(Clone, Copy)]
enum MetaKind {
    Translation,
    Pronunciation,
}

/// Where an inline element's pieces go when it ends.
enum Owner {
    /// Back to the enclosing paragraph or inline element (`parseInlineElement`'s callers).
    Pieces,
    /// To a `<text>` entry of a metadata track (`parseMetadataText`).
    MetadataText {
        has_for: bool,
        for_key: String,
        kind: MetaKind,
        lang: String,
    },
}

/// One open element and the Go function reading it.
enum Frame {
    /// `parseElement`'s loop over a container's children.
    Element { local: String, ctx: Ctx, parent: Ctx },
    /// `parseMetadataTrack`.
    Track {
        local: String,
        ctx: Ctx,
        parent: Ctx,
        kind: MetaKind,
        lang: String,
    },
    /// `parseParagraph`, then `parseElement`'s handling of the finished `<p>`.
    Paragraph {
        ctx: Ctx,
        key: String,
        pieces: Vec<Piece>,
    },
    /// `parseInlineElement`.
    Inline {
        local: String,
        lower: String,
        ctx: Ctx,
        own_timing: bool,
        pieces: Vec<Piece>,
        owner: Owner,
    },
    /// `parseAgentDefinition`.
    Agent {
        local: String,
        id: String,
        agent: DefinedAgent,
    },
    /// `collectElementText`.
    Collect { local: String, text: String },
    /// `skipElement`.
    Skip { depth: usize },
}

/// Navidrome's `ttmlParser`.
struct Parser<'a> {
    decoder: Decoder<'a>,
    params: Params,
    main_lang_order: Vec<String>,
    main_lines_by_lang: HashMap<String, Vec<Line>>,
    main_line_refs_by_key: HashMap<String, LineRef>,
    main_line_order: usize,
    translation: Track,
    pronunciation: Track,
    defined_agents: HashMap<Vec<u8>, DefinedAgent>,
    metadata_seq: usize,
}

/// Navidrome's `parseTTML`. An empty list stands for Go's "not TTML" result and its errors
/// alike, which `ParseLyrics` treats the same way.
pub(super) fn parse(default_lang: &str, contents: &str) -> Vec<Lyrics> {
    // Go's replacement template is `<?xml$1encoding="UTF-8"$2?>`, and Go reads `$1encoding` as
    // the (missing) group named `1encoding`: the declaration loses its first group and the word
    // `encoding`, keeping `="UTF-8"`. The closure writes exactly what Go writes.
    let contents = XML_ENCODING.replace_all(contents, |caps: &Captures<'_>| {
        format!("<?xml=\"UTF-8\"{}?>", caps.get(2).map_or("", |m| m.as_str()))
    });
    if !is_ttml_document(&contents) {
        return Vec::new();
    }
    let mut parser = Parser {
        decoder: Decoder::new(&contents),
        params: Params {
            frame_rate: DEFAULT_FRAME_RATE,
            sub_frame_rate: DEFAULT_SUB_FRAME_RATE,
            tick_rate: DEFAULT_TICK_RATE,
        },
        main_lang_order: Vec::new(),
        main_lines_by_lang: HashMap::new(),
        main_line_refs_by_key: HashMap::new(),
        main_line_order: 0,
        translation: Track::default(),
        pronunciation: Track::default(),
        defined_agents: HashMap::new(),
        metadata_seq: 0,
    };
    let root = Ctx {
        lang: normalize_lyric_lang(default_lang),
        ..Ctx::default()
    };
    match parser.read(&root) {
        Ok(()) => parser.to_lyric_list(),
        Err(()) => Vec::new(),
    }
}

/// Navidrome's `isTTMLDocument`: the first element is `<tt>`.
fn is_ttml_document(contents: &str) -> bool {
    let mut decoder = Decoder::new(trim_space(contents));
    loop {
        match decoder.token() {
            Ok(Some(Token::Start(start))) => return equal_fold(&start.name.local, "tt"),
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => return false,
        }
    }
}

impl Parser<'_> {
    /// `parseTTML`'s token loop and every function it calls, on the frame stack.
    fn read(&mut self, root: &Ctx) -> Result<(), ()> {
        let mut stack: Vec<Frame> = Vec::new();
        loop {
            let token = match self.decoder.token() {
                Ok(Some(token)) => token,
                Ok(None) if stack.is_empty() => return Ok(()),
                Ok(None) | Err(_) => return Err(()),
            };
            match stack.pop() {
                None => {
                    if let Token::Start(start) = token {
                        let frame = self.open_element(start, root.clone());
                        stack.push(frame);
                    }
                }
                Some(frame) => self.step(&mut stack, frame, token),
            }
            if stack.len() > MAX_DEPTH {
                return Err(());
            }
        }
    }

    /// Feeds one token to the innermost open frame (already popped off `stack`): the frame goes
    /// back on the stack unless the token ends it, and a child frame goes on top of it.
    fn step(&mut self, stack: &mut Vec<Frame>, frame: Frame, token: Token) {
        match frame {
            Frame::Element { local, ctx, parent } => match token {
                Token::Start(start) => {
                    let next_parent = if ctx.invalid { parent.clone() } else { ctx.clone() };
                    stack.push(Frame::Element { local, ctx, parent });
                    let child = self.open_element(start, next_parent);
                    stack.push(child);
                }
                Token::End(name) if equal_fold(&name.local, &local) => {}
                _ => stack.push(Frame::Element { local, ctx, parent }),
            },
            Frame::Track {
                local,
                ctx,
                parent,
                kind,
                lang,
            } => match token {
                Token::Start(start) if equal_fold(&start.name.local, "text") => {
                    let for_key = attr_value(&start.attrs, "for");
                    let owner = Owner::MetadataText {
                        has_for: for_key.is_some(),
                        for_key: trim_space(for_key.as_deref().unwrap_or("")).to_owned(),
                        kind,
                        lang: lang.clone(),
                    };
                    let child = self.open_inline(start, ctx.clone(), owner);
                    stack.push(Frame::Track {
                        local,
                        ctx,
                        parent,
                        kind,
                        lang,
                    });
                    // A `<text>` element is never `<br>`, so it always opens a frame.
                    if let Some(child) = child {
                        stack.push(child);
                    }
                }
                Token::Start(start) => {
                    let next_parent = if ctx.invalid { parent.clone() } else { ctx.clone() };
                    stack.push(Frame::Track {
                        local,
                        ctx,
                        parent,
                        kind,
                        lang,
                    });
                    let child = self.open_element(start, next_parent);
                    stack.push(child);
                }
                Token::End(name) if equal_fold(&name.local, &local) => {}
                _ => stack.push(Frame::Track {
                    local,
                    ctx,
                    parent,
                    kind,
                    lang,
                }),
            },
            Frame::Paragraph { ctx, key, mut pieces } => match token {
                Token::Start(start) => match self.open_inline(start, ctx.clone(), Owner::Pieces) {
                    None => {
                        pieces.push(Piece::line_break());
                        stack.push(Frame::Paragraph { ctx, key, pieces });
                    }
                    Some(child) => {
                        stack.push(Frame::Paragraph { ctx, key, pieces });
                        stack.push(child);
                    }
                },
                Token::End(name) if equal_fold(&name.local, "p") => {
                    self.finish_paragraph(&ctx, &key, &pieces)
                }
                Token::CharData(text) => {
                    pieces.push(Piece::text(text));
                    stack.push(Frame::Paragraph { ctx, key, pieces });
                }
                _ => stack.push(Frame::Paragraph { ctx, key, pieces }),
            },
            Frame::Inline {
                local,
                lower,
                ctx,
                own_timing,
                mut pieces,
                owner,
            } => match token {
                Token::Start(start) => {
                    let child = self.open_inline(start, ctx.clone(), Owner::Pieces);
                    if child.is_none() {
                        pieces.push(Piece::line_break());
                    }
                    stack.push(Frame::Inline {
                        local,
                        lower,
                        ctx,
                        own_timing,
                        pieces,
                        owner,
                    });
                    if let Some(child) = child {
                        stack.push(child);
                    }
                }
                Token::End(name) if equal_fold(&name.local, &local) => {
                    let result = finish_inline(&lower, &ctx, own_timing, pieces);
                    match owner {
                        Owner::Pieces => {
                            if let Some(
                                Frame::Paragraph { pieces: outer, .. } | Frame::Inline { pieces: outer, .. },
                            ) = stack.last_mut()
                            {
                                outer.extend(result);
                            }
                        }
                        Owner::MetadataText {
                            has_for,
                            for_key,
                            kind,
                            lang,
                        } => self.finish_metadata_text(has_for, for_key, &ctx, kind, &lang, &result),
                    }
                }
                Token::CharData(text) => {
                    pieces.push(Piece::text(text));
                    stack.push(Frame::Inline {
                        local,
                        lower,
                        ctx,
                        own_timing,
                        pieces,
                        owner,
                    });
                }
                _ => stack.push(Frame::Inline {
                    local,
                    lower,
                    ctx,
                    own_timing,
                    pieces,
                    owner,
                }),
            },
            Frame::Agent { local, id, agent } => match token {
                Token::Start(start) => {
                    let child = if equal_fold(&start.name.local, "name") {
                        Frame::Collect {
                            local: start.name.local,
                            text: String::new(),
                        }
                    } else {
                        Frame::Skip { depth: 1 }
                    };
                    stack.push(Frame::Agent { local, id, agent });
                    stack.push(child);
                }
                Token::End(name) if equal_fold(&name.local, &local) => {
                    self.defined_agents.insert(id.into_bytes(), agent);
                }
                _ => stack.push(Frame::Agent { local, id, agent }),
            },
            Frame::Collect { local, mut text } => match token {
                Token::Start(start) => {
                    stack.push(Frame::Collect { local, text });
                    stack.push(Frame::Collect {
                        local: start.name.local,
                        text: String::new(),
                    });
                }
                Token::End(name) if equal_fold(&name.local, &local) => match stack.last_mut() {
                    Some(Frame::Collect { text: outer, .. }) => outer.push_str(&text),
                    Some(Frame::Agent { agent, .. }) => {
                        let name = sanitize_ttml_text(&text);
                        if !name.is_empty() && agent.name.is_empty() {
                            agent.name = name;
                        }
                    }
                    _ => {}
                },
                Token::CharData(data) => {
                    text.push_str(&data);
                    stack.push(Frame::Collect { local, text });
                }
                _ => stack.push(Frame::Collect { local, text }),
            },
            Frame::Skip { depth } => {
                let depth = match token {
                    Token::Start(_) => depth + 1,
                    Token::End(_) => depth - 1,
                    _ => depth,
                };
                if depth > 0 {
                    stack.push(Frame::Skip { depth });
                }
            }
        }
    }

    /// The start of Navidrome's `parseElement` (and the start of `parseMetadataTrack` and
    /// `parseAgentDefinition`, which it hands its special elements to): the frame that reads
    /// the element's content.
    fn open_element(&mut self, start: StartElement, parent: Ctx) -> Frame {
        let lower = to_lower(&start.name.local);
        if lower == "tt" {
            self.update_timing_params(&start.attrs);
        }
        match lower.as_str() {
            "translation" | "transliteration" => {
                let kind = if lower == "translation" {
                    MetaKind::Translation
                } else {
                    MetaKind::Pronunciation
                };
                let ctx = self.child_context(&start.attrs, &parent);
                let lang = normalize_lyric_lang(&ctx.lang);
                Frame::Track {
                    local: start.name.local,
                    ctx,
                    parent,
                    kind,
                    lang,
                }
            }
            "agent" => {
                let id = trim_space(&attr_value(&start.attrs, "id").unwrap_or_default()).to_owned();
                if id.is_empty() {
                    return Frame::Skip { depth: 1 };
                }
                let typ = to_lower(trim_space(&attr_value(&start.attrs, "type").unwrap_or_default()));
                Frame::Agent {
                    local: start.name.local,
                    id,
                    agent: DefinedAgent {
                        typ,
                        name: String::new(),
                    },
                }
            }
            _ => {
                let ctx = self.child_context(&start.attrs, &parent);
                if lower == "p" {
                    Frame::Paragraph {
                        ctx,
                        key: attr_value(&start.attrs, "key").unwrap_or_default(),
                        pieces: Vec::new(),
                    }
                } else {
                    Frame::Element {
                        local: start.name.local,
                        ctx,
                        parent,
                    }
                }
            }
        }
    }

    /// The start of Navidrome's `parseInlineElement`: `None` for `<br>`, which Go turns into a
    /// break piece at once (its end tag then reaches the enclosing element, which ignores it).
    fn open_inline(&self, start: StartElement, parent: Ctx, owner: Owner) -> Option<Frame> {
        let lower = to_lower(&start.name.local);
        if lower == "br" {
            return None;
        }
        let ctx = self.child_context(&start.attrs, &parent);
        let own_timing = ["begin", "end", "dur"]
            .iter()
            .any(|key| attr_value(&start.attrs, key).is_some());
        Some(Frame::Inline {
            local: start.name.local,
            lower,
            ctx,
            own_timing,
            pieces: Vec::new(),
            owner,
        })
    }

    /// The end of Navidrome's `parseElement` for a `<p>`: a line in the main track.
    fn finish_paragraph(&mut self, ctx: &Ctx, key: &str, pieces: &[Piece]) {
        let (value, cues) = build_line_from_pieces(pieces);
        if ctx.invalid || value.is_empty() {
            return;
        }
        let line = normalize_line_timing(Line {
            start: ctx.has_begin.then_some(ctx.begin),
            end: ctx.has_end.then_some(ctx.end),
            value: value.into_bytes(),
            cue: cues,
        });
        self.add_main_line(&ctx.lang, key, line);
    }

    /// The end of Navidrome's `parseMetadataText` and its caller's `addMetadataEntry`. Go
    /// computes the `<text>` element's context a second time here from the same attributes and
    /// parent; only `<tt>` changes the timing parameters it reads, and inline content never
    /// opens one, so it equals the context the element was read with.
    fn finish_metadata_text(
        &mut self,
        has_for: bool,
        for_key: String,
        ctx: &Ctx,
        kind: MetaKind,
        lang: &str,
        pieces: &[Piece],
    ) {
        if !has_for || for_key.is_empty() || ctx.invalid {
            return;
        }
        let (value, cues) = build_line_from_pieces(pieces);
        let line = normalize_line_timing(Line {
            start: ctx.has_begin.then_some(ctx.begin),
            end: ctx.has_end.then_some(ctx.end),
            value: value.into_bytes(),
            cue: cues,
        });
        if line.value.is_empty() && line.cue.is_empty() {
            return;
        }
        self.add_metadata_entry(kind, lang, for_key, line);
    }

    /// Navidrome's `addMainLine`.
    fn add_main_line(&mut self, lang: &str, key: &str, line: Line) {
        let lang = normalize_lyric_lang(lang);
        let key = trim_space(key);
        if !key.is_empty() && !self.main_line_refs_by_key.contains_key(key) {
            self.main_line_refs_by_key.insert(
                key.to_owned(),
                LineRef {
                    order: self.main_line_order,
                    line: line.clone(),
                },
            );
        }
        match self.main_lines_by_lang.get_mut(&lang) {
            Some(lines) => lines.push(line),
            None => {
                self.main_lang_order.push(lang.clone());
                self.main_lines_by_lang.insert(lang, vec![line]);
            }
        }
        self.main_line_order += 1;
    }

    /// Navidrome's `addMetadataEntry`.
    fn add_metadata_entry(&mut self, kind: MetaKind, lang: &str, key: String, line: Line) {
        let lang = normalize_lyric_lang(lang);
        let seq = self.metadata_seq;
        self.metadata_seq += 1;
        let track = match kind {
            MetaKind::Translation => &mut self.translation,
            MetaKind::Pronunciation => &mut self.pronunciation,
        };
        let entry = MetadataEntry { key, line, seq };
        match track.entries_by_lang.get_mut(&lang) {
            Some(entries) => entries.push(entry),
            None => {
                track.lang_order.push(lang.clone());
                track.entries_by_lang.insert(lang, vec![entry]);
            }
        }
    }

    /// Navidrome's `childContext`: an element's language, agent, roles and resolved timing,
    /// inherited from its parent where it has none; `invalid` when a time does not parse.
    fn child_context(&self, attrs: &[Attr], parent: &Ctx) -> Ctx {
        let mut ctx = parent.clone();
        if let Some(lang) = attr_value(attrs, "lang") {
            ctx.lang = normalize_lyric_lang(&lang);
        }
        if let Some(agent) = attr_value(attrs, "agent") {
            ctx.agent_id = trim_space(&agent).to_owned();
        }
        if let Some(role) = attr_value(attrs, "role") {
            let role = trim_space(&role);
            if !role.is_empty() {
                ctx.role = append_roles(&ctx.role, role);
            }
        }
        if let Some(expr) = attr_value(attrs, "begin") {
            let Some((begin, kind)) = parse_time_expression(&expr, self.params) else {
                ctx.invalid = true;
                return ctx;
            };
            let base = if parent.has_begin { parent.begin } else { 0 };
            ctx.begin = resolve_time(begin, kind, base, parent);
            ctx.has_begin = true;
        } else {
            ctx.begin = parent.begin;
            ctx.has_begin = parent.has_begin;
        }
        let mut end: Option<i64> = None;
        if let Some(expr) = attr_value(attrs, "end") {
            let Some((value, kind)) = parse_time_expression(&expr, self.params) else {
                ctx.invalid = true;
                return ctx;
            };
            let base = if ctx.has_begin { ctx.begin } else { parent.begin };
            end = Some(resolve_time(value, kind, base, parent));
        }
        if let Some(expr) = attr_value(attrs, "dur") {
            let Some((dur, _)) = parse_time_expression(&expr, self.params) else {
                ctx.invalid = true;
                return ctx;
            };
            if ctx.has_begin {
                let dur_end = ctx.begin.wrapping_add(dur);
                if end.is_none_or(|end| dur_end < end) {
                    end = Some(dur_end);
                }
            }
        }
        if end.is_none() && parent.has_end {
            end = Some(parent.end);
        }
        ctx.end = end.unwrap_or(0);
        ctx.has_end = end.is_some();
        ctx
    }

    /// Navidrome's `updateTimingParams`, for the `<tt>` element.
    fn update_timing_params(&mut self, attrs: &[Attr]) {
        let positive = |value: Option<String>| value.and_then(|v| parse_float(&v)).filter(|v| *v > 0.0);
        let mut frame_rate = positive(attr_value(attrs, "frameRate")).unwrap_or(self.params.frame_rate);
        if let Some(value) = attr_value(attrs, "frameRateMultiplier") {
            let parts: Vec<&str> = fields(&value).collect();
            if let [numerator, denominator] = parts.as_slice()
                && let (Some(numerator), Some(denominator)) =
                    (parse_float(numerator), parse_float(denominator))
                && denominator > 0.0
            {
                frame_rate *= numerator / denominator;
            }
        }
        let sub_frame_rate =
            positive(attr_value(attrs, "subFrameRate")).unwrap_or(self.params.sub_frame_rate);
        let tick_rate = positive(attr_value(attrs, "tickRate")).unwrap_or(self.params.tick_rate);
        self.params = Params {
            frame_rate: if frame_rate > 0.0 {
                frame_rate
            } else {
                DEFAULT_FRAME_RATE
            },
            sub_frame_rate: if sub_frame_rate > 0.0 {
                sub_frame_rate
            } else {
                DEFAULT_SUB_FRAME_RATE
            },
            tick_rate: if tick_rate > 0.0 {
                tick_rate
            } else {
                DEFAULT_TICK_RATE
            },
        };
    }

    /// Navidrome's `toLyricList`: the main tracks in language order, then translations, then
    /// pronunciations.
    fn to_lyric_list(&self) -> Vec<Lyrics> {
        let mut res = Vec::new();
        for lang in &self.main_lang_order {
            let Some(lines) = self.main_lines_by_lang.get(lang) else {
                continue;
            };
            if lines.is_empty() {
                continue;
            }
            res.push(self.finalize_lyrics(Lyrics {
                kind: LYRIC_KIND_MAIN.as_bytes().to_vec(),
                lang: lang.as_bytes().to_vec(),
                synced: lines_are_synced(lines),
                line: Some(lines.clone()),
                ..Lyrics::default()
            }));
        }
        res.extend(self.build_metadata_lyrics(LYRIC_KIND_TRANSLATION, &self.translation));
        res.extend(self.build_metadata_lyrics(LYRIC_KIND_PRONUNCIATION, &self.pronunciation));
        res
    }

    /// Navidrome's `buildMetadataLyrics`: per language, the first entry for each key whose main
    /// line exists, timed from that line where it has no timing of its own, in main-line order.
    fn build_metadata_lyrics(&self, kind: &str, track: &Track) -> Vec<Lyrics> {
        let mut res = Vec::new();
        for lang in &track.lang_order {
            let Some(entries) = track.entries_by_lang.get(lang) else {
                continue;
            };
            let mut seen: HashSet<&str> = HashSet::new();
            let mut resolved: Vec<(usize, usize, Line)> = Vec::new();
            for entry in entries {
                if !seen.insert(entry.key.as_str()) {
                    continue;
                }
                let Some(reference) = self.main_line_refs_by_key.get(&entry.key) else {
                    continue;
                };
                let mut line = entry.line.clone();
                if line.start.is_none() {
                    line.start = reference.line.start;
                }
                if line.end.is_none() {
                    line.end = reference.line.end;
                }
                let line = normalize_line_timing(line);
                if line.value.is_empty() && line.cue.is_empty() {
                    continue;
                }
                resolved.push((reference.order, entry.seq, line));
            }
            if resolved.is_empty() {
                continue;
            }
            resolved.sort_by_key(|&(order, seq, _)| (order, seq));
            let lines: Vec<Line> = resolved.into_iter().map(|(_, _, line)| line).collect();
            res.push(self.finalize_lyrics(Lyrics {
                kind: kind.as_bytes().to_vec(),
                lang: lang.as_bytes().to_vec(),
                synced: lines_are_synced(&lines),
                line: Some(lines),
                ..Lyrics::default()
            }));
        }
        res
    }

    /// Navidrome's `finalizeLyrics`.
    fn finalize_lyrics(&self, mut lyrics: Lyrics) -> Lyrics {
        let (lines, agents) = self.resolve_agents(lyrics.line.take().unwrap_or_default());
        lyrics.line = Some(lines);
        lyrics.agents = agents;
        normalize_lyrics(lyrics)
    }

    /// Navidrome's `resolveAgents`: the agents the cues name, in order of first use, with a
    /// main agent (the first that is neither a background layer nor a group, else `main` when
    /// some cue has no agent, else the first that is not a background layer, else the first)
    /// that cues without an agent are given.
    fn resolve_agents(&self, mut lines: Vec<Line>) -> (Vec<Line>, Vec<Agent>) {
        let mut used: Vec<Vec<u8>> = Vec::new();
        let mut used_set: HashSet<Vec<u8>> = HashSet::new();
        let mut saw_empty = false;
        for cue in lines.iter().flat_map(|line| &line.cue) {
            let id = trim_space_bytes(&cue.agent_id);
            if id.is_empty() {
                saw_empty = true;
            } else if used_set.insert(id.to_vec()) {
                used.push(id.to_vec());
            }
        }
        let Some(first) = used.first() else {
            return (lines, Vec::new());
        };
        let main_id = used
            .iter()
            .find(|id| !matches!(self.base_role(id), "bg" | "group"))
            .cloned()
            .or_else(|| saw_empty.then(|| b"main".to_vec()))
            .or_else(|| used.iter().find(|id| self.base_role(id) != "bg").cloned())
            .unwrap_or_else(|| first.clone());
        if used_set.insert(main_id.clone()) {
            used.insert(0, main_id.clone());
        }
        for cue in lines.iter_mut().flat_map(|line| &mut line.cue) {
            if trim_space_bytes(&cue.agent_id).is_empty() {
                cue.agent_id = main_id.clone();
            }
        }
        let agents = used
            .iter()
            .map(|id| Agent {
                id: id.clone(),
                role: if *id == main_id {
                    b"main".to_vec()
                } else {
                    self.base_role(id).as_bytes().to_vec()
                },
                name: self.agent_name(id),
            })
            .collect();
        (lines, agents)
    }

    /// Navidrome's `baseRoleForAgent`.
    fn base_role(&self, agent_id: &[u8]) -> &'static str {
        if agent_id.starts_with(BACKGROUND_AGENT_PREFIX) {
            return "bg";
        }
        match self.defined_agents.get(agent_id) {
            Some(agent) if agent.typ == "group" => "group",
            _ => "voice",
        }
    }

    /// Navidrome's `agentNameForID`.
    fn agent_name(&self, agent_id: &[u8]) -> Vec<u8> {
        let id = match agent_id.strip_prefix(BACKGROUND_AGENT_PREFIX) {
            Some(b"main") => return Vec::new(),
            Some(base) => base,
            None => agent_id,
        };
        self.defined_agents
            .get(id)
            .map(|agent| agent.name.as_bytes().to_vec())
            .unwrap_or_default()
    }
}

/// The end of Navidrome's `parseInlineElement`: a timed `<span>` with text and no timed spans
/// inside becomes one cue piece; any other element hands its pieces up as they are.
fn finish_inline(lower: &str, ctx: &Ctx, own_timing: bool, pieces: Vec<Piece>) -> Vec<Piece> {
    if lower == "span" && own_timing && !ctx.invalid && pieces.iter().all(|piece| piece.cue.is_none()) {
        let raw = concat_piece_raw(&pieces);
        if !sanitize_ttml_text(&raw).is_empty() {
            let cue = Cue {
                start: ctx.has_begin.then_some(ctx.begin),
                end: ctx.has_end.then_some(ctx.end),
                agent_id: resolve_cue_agent_id(ctx),
                ..Cue::default()
            };
            return vec![Piece {
                raw,
                cue: Some(cue),
                is_break: false,
            }];
        }
    }
    pieces
}

/// Navidrome's `resolveCueAgentID`: an `x-bg` role makes the cue its agent's background layer.
fn resolve_cue_agent_id(ctx: &Ctx) -> Vec<u8> {
    let agent = trim_space(&ctx.agent_id);
    if context_has_role(&ctx.role, "x-bg") {
        let base = if agent.is_empty() { "main" } else { agent };
        return background_agent_id(base.as_bytes());
    }
    agent.as_bytes().to_vec()
}

/// Go's `strings.Fields`.
fn fields(s: &str) -> impl Iterator<Item = &str> {
    s.split(is_space).filter(|field| !field.is_empty())
}

/// Navidrome's `contextHasRole`.
fn context_has_role(roles: &str, role: &str) -> bool {
    let role = to_lower(role);
    fields(&to_lower(roles)).any(|field| field == role)
}

/// Navidrome's `appendTTMLRoles`.
fn append_roles(existing: &str, roles: &str) -> String {
    let mut out = existing.to_owned();
    for role in fields(roles) {
        if context_has_role(&out, role) {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(role);
    }
    out
}

/// Navidrome's `attrValue`: the first attribute whose local name folds to `key`, trimmed.
fn attr_value(attrs: &[Attr], key: &str) -> Option<String> {
    attrs
        .iter()
        .find(|attr| equal_fold(&attr.name.local, key))
        .map(|attr| trim_space(&attr.value).to_owned())
}

/// Navidrome's `buildTTMLLineFromPieces`: the logical lines between breaks, blank ones dropped
/// at both ends, joined with `\n`, the cue offsets moved to match.
fn build_line_from_pieces(pieces: &[Piece]) -> (String, Vec<Cue>) {
    let finalized: Vec<(String, Vec<Cue>)> = split_pieces_by_break(pieces)
        .iter()
        .map(|line| finalize_logical_line(line))
        .collect();
    let keep = |line: &(String, Vec<Cue>)| !line.0.is_empty() || !line.1.is_empty();
    let first = finalized.iter().position(keep).unwrap_or(finalized.len());
    let last = finalized.iter().rposition(keep).map_or(first, |i| i + 1);
    let mut value = String::new();
    let mut cues = Vec::new();
    let mut byte_offset: i64 = 0;
    for (i, (text, line_cues)) in finalized[first..last].iter().enumerate() {
        if i > 0 {
            value.push('\n');
            byte_offset += 1;
        }
        value.push_str(text);
        for cue in line_cues {
            let mut cue = cue.clone();
            cue.byte_start = cue.byte_start.wrapping_add(byte_offset);
            cue.byte_end = cue.byte_end.wrapping_add(byte_offset);
            cues.push(cue);
        }
        byte_offset += text.len() as i64;
    }
    (value, cues)
}

/// Navidrome's `splitTTMLPiecesByBreak`: pieces normalized and grouped between breaks, a
/// leading space dropped where the text so far already ends with one.
fn split_pieces_by_break(pieces: &[Piece]) -> Vec<Vec<Piece>> {
    let mut lines: Vec<Vec<Piece>> = vec![Vec::new()];
    let mut prev_ended_with_space = true;
    for piece in pieces {
        if piece.is_break {
            lines.push(Vec::new());
            prev_ended_with_space = true;
            continue;
        }
        let mut raw = normalize_piece_raw(&piece.raw);
        if prev_ended_with_space && let Some(rest) = raw.strip_prefix(' ') {
            raw = rest.to_owned();
        }
        if raw.is_empty() {
            continue;
        }
        prev_ended_with_space = raw.ends_with(' ');
        if let Some(line) = lines.last_mut() {
            line.push(Piece {
                raw,
                cue: piece.cue.clone(),
                is_break: false,
            });
        }
    }
    lines
}

/// Navidrome's `finalizeTTMLLogicalLine`: the trimmed text and its cues with offsets into it.
/// Go normalizes every piece again here while it measures pieces by their stored text, so a
/// cue's range can cut a character; the byte slice keeps exactly the bytes Go's does.
fn finalize_logical_line(line: &[Piece]) -> (String, Vec<Cue>) {
    let raw_line = concat_piece_raw(line);
    if raw_line.is_empty() {
        return (String::new(), Vec::new());
    }
    let left_trim = raw_line.len() - raw_line.trim_start_matches(is_space).len();
    let right_trim = raw_line.len() - raw_line.trim_end_matches(is_space).len();
    let trimmed_end = (raw_line.len() - right_trim).max(left_trim);
    let mut cues = Vec::new();
    let mut cursor = 0usize;
    for piece in line {
        let piece_end = cursor + piece.raw.len();
        if let Some(cue) = &piece.cue {
            let byte_start = cursor.max(left_trim);
            let byte_end = piece_end.min(trimmed_end);
            if byte_start < byte_end {
                let mut cue = cue.clone();
                cue.value = raw_line.as_bytes()[byte_start..byte_end].to_vec();
                cue.byte_start = (byte_start - left_trim) as i64;
                cue.byte_end = (byte_end - left_trim) as i64 - 1;
                cues.push(cue);
            }
        }
        cursor = piece_end;
    }
    (trim_space(&raw_line).to_owned(), cues)
}

/// Navidrome's `normalizeTTMLPieceRaw`.
fn normalize_piece_raw(raw: &str) -> String {
    collapse_whitespace(&sanitize_text(raw))
}

/// Navidrome's `collapseTTMLWhitespace`: runs of space, tab, CR and LF become one space.
fn collapse_whitespace(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_space = false;
    for c in raw.chars() {
        if matches!(c, ' ' | '\t' | '\n' | '\r') {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
            continue;
        }
        out.push(c);
        prev_space = false;
    }
    out
}

/// Navidrome's `concatTTMLPieceRaw`.
fn concat_piece_raw(pieces: &[Piece]) -> String {
    pieces
        .iter()
        .map(|piece| normalize_piece_raw(&piece.raw))
        .collect()
}

/// Navidrome's `sanitizeTTMLText`.
fn sanitize_ttml_text(raw: &str) -> String {
    let text = sanitize_text(raw).replace("\r\n", "\n").replace('\r', "\n");
    let joined = text.split('\n').map(trim_space).collect::<Vec<_>>().join("\n");
    trim_space(&joined).to_owned()
}

/// Navidrome's `linesAreSynced`.
fn lines_are_synced(lines: &[Line]) -> bool {
    lines
        .iter()
        .any(|line| line.start.is_some() || line.cue.iter().any(|cue| cue.start.is_some()))
}

/// Navidrome's `resolveTTMLTime`: an ambiguous bare number is read as absolute or as an offset
/// from `base`, whichever lands inside the parent's span.
fn resolve_time(value: i64, kind: TimeKind, base: i64, parent: &Ctx) -> i64 {
    match kind {
        TimeKind::Absolute => value,
        TimeKind::Offset => base.wrapping_add(value),
        TimeKind::Ambiguous => {
            let absolute = value;
            let offset = base.wrapping_add(value);
            if !parent.has_begin && !parent.has_end && base != 0 {
                return absolute;
            }
            if parent.has_begin && parent.has_end {
                let span = parent.begin..=parent.end;
                let absolute_in = span.contains(&absolute);
                let offset_in = span.contains(&offset);
                if absolute_in && !offset_in {
                    return absolute;
                }
                if offset_in && !absolute_in {
                    return offset;
                }
            }
            if parent.has_begin {
                if absolute < parent.begin && offset >= parent.begin {
                    return offset;
                }
                if absolute >= parent.begin && offset > absolute {
                    return absolute;
                }
            }
            offset
        }
    }
}

/// Navidrome's `parseTTMLTimeExpression`: a bare non-negative number of seconds (ambiguous), an
/// offset time with a unit, a clock time or a clock time with frames; `None` where Go's `ok` is
/// false.
fn parse_time_expression(expr: &str, params: Params) -> Option<(i64, TimeKind)> {
    let expr = trim_space(expr);
    if expr.is_empty() {
        return None;
    }
    let lower = to_lower(expr);
    if lower.contains("wallclock(") || lower.contains(".begin") || lower.contains(".end") {
        return None;
    }
    if let Some(value) = parse_float(&lower)
        && value >= 0.0
    {
        return Some((float_to_int((value * 1000.0).round()), TimeKind::Ambiguous));
    }
    if let Some(caps) = OFFSET_TIME.captures(&lower) {
        let value = parse_float(caps.get(1).map_or("", |m| m.as_str()))?;
        let seconds = match caps.get(2).map_or("", |m| m.as_str()) {
            "h" => value * 60.0 * 60.0,
            "m" => value * 60.0,
            "s" => value,
            "ms" => value / 1000.0,
            "f" => value / params.frame_rate,
            "t" => value / params.tick_rate,
            _ => return None,
        };
        return Some((float_to_int((seconds * 1000.0).round()), TimeKind::Offset));
    }
    match expr.matches(':').count() {
        1 | 2 => parse_clock_time(expr).map(|ms| (ms, TimeKind::Absolute)),
        3 => parse_frame_time(expr, params).map(|ms| (ms, TimeKind::Absolute)),
        _ => None,
    }
}

/// Navidrome's `parseTTMLClockTime`: `mm:ss.fff` or `hh:mm:ss.fff`.
fn parse_clock_time(value: &str) -> Option<i64> {
    let parts: Vec<&str> = value.split(':').collect();
    let (hours, minutes_index) = match parts.len() {
        3 => (parse_int(parts[0], 10)?, 1),
        2 => (0, 0),
        _ => return None,
    };
    let minutes = parse_int(parts[minutes_index], 10)?;
    let seconds = parse_float(parts[minutes_index + 1])?;
    let whole = hours
        .wrapping_mul(60)
        .wrapping_mul(60)
        .wrapping_add(minutes.wrapping_mul(60));
    let total = whole as f64 + seconds;
    Some(float_to_int((total * 1000.0).round()))
}

/// Navidrome's `parseTTMLFrameTime`: `hh:mm:ss:ff` or `hh:mm:ss:ff.sub`.
fn parse_frame_time(value: &str, params: Params) -> Option<i64> {
    let parts: Vec<&str> = value.split(':').collect();
    let [hours, minutes, seconds, frames] = parts.as_slice() else {
        return None;
    };
    let hours = parse_int(hours, 10)?;
    let minutes = parse_int(minutes, 10)?;
    let seconds = parse_int(seconds, 10)?;
    let mut frame_parts = frames.splitn(2, '.');
    let frames = parse_float(frame_parts.next().unwrap_or(""))?;
    let sub_frames = match frame_parts.next() {
        Some(sub) => parse_float(sub)?,
        None => 0.0,
    };
    let whole = hours
        .wrapping_mul(60)
        .wrapping_mul(60)
        .wrapping_add(minutes.wrapping_mul(60))
        .wrapping_add(seconds);
    let mut total = whole as f64;
    total += frames / params.frame_rate;
    total += sub_frames / (params.sub_frame_rate * params.frame_rate);
    Some(float_to_int((total * 1000.0).round()))
}
