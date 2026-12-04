//! Navidrome v0.65.0's `str.SanitizeText`: bluemonday v1.0.27's `UGCPolicy().Sanitize` over
//! x/net/html v0.63.0's tokenizer, then Go's `html.UnescapeString`. Text is handled as Go string
//! bytes, so bytes that are not valid UTF-8 pass through the way they do in Go.

mod entity_table;
mod token;
mod url;

#[cfg(test)]
mod tests;

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::Regex;

use self::entity_table::LONGEST_NAME;
use self::token::{
    Attribute, TokenType, Tokenizer, digit_value, lookup_entity, lookup_single_char_entity, numeric_char,
    push_char,
};
use super::go;
use super::go_tables::LETTER_OR_NUMBER;

/// Navidrome's `str.SanitizeText` over Go string bytes: `policy.Sanitize(text)` with
/// bluemonday's `UGCPolicy`, then Go's `html.UnescapeString`.
pub(super) fn sanitize_bytes(text: &[u8]) -> Vec<u8> {
    unescape_string(&ugc_sanitize(text))
}

/// Navidrome's `str.SanitizeText` for UTF-8 text.
pub(super) fn sanitize_text(text: &str) -> String {
    match String::from_utf8(sanitize_bytes(text.as_bytes())) {
        Ok(clean) => clean,
        // Every byte the sanitizer writes is ASCII or a whole UTF-8 sequence, so UTF-8 input
        // gives UTF-8 output; the lossy branch keeps this total without a panic path.
        Err(error) => String::from_utf8_lossy(error.as_bytes()).into_owned(),
    }
}

/// bluemonday's `Policy.Sanitize` with the `UGCPolicy` settings: comments and doctypes dropped,
/// no unsafe elements, no styles, no data attributes, no spaces added for removed tags.
fn ugc_sanitize(input: &[u8]) -> Vec<u8> {
    if go::trim_space_bytes(input).is_empty() {
        return input.to_vec();
    }
    let mut out = Vec::with_capacity(input.len());
    let mut skip_element_content = false;
    let mut skipping_elements_count: i64 = 0;
    let mut skip_closing_tag = false;
    let mut closing_tag_to_skip_stack: Vec<Vec<u8>> = Vec::new();
    // bluemonday stores `normaliseElementName(token.Data)` here. That function quotes non-ASCII
    // and control bytes with a leading backslash, and tag data is already ASCII-lowercased, so it
    // is one to one and equals "script" or "style" only for that exact data; comparing the data
    // itself gives the same answers.
    let mut most_recently_started_token: Vec<u8> = Vec::new();
    let mut tokenizer = Tokenizer::new(input);
    // The tokenizer reads a byte slice, so its only error is the end of input, where bluemonday
    // returns what it has written.
    while tokenizer.next_token() != TokenType::Error {
        let mut token = tokenizer.token();
        match token.kind {
            TokenType::Error | TokenType::Doctype | TokenType::Comment => {}
            TokenType::StartTag => {
                most_recently_started_token.clone_from(&token.data);
                if is_script_or_style(&token.data) {
                    continue;
                }
                let Some(rules) = element_rules(&token.data) else {
                    if skips_content(&token.data) {
                        skip_element_content = true;
                        skipping_elements_count = skipping_elements_count.wrapping_add(1);
                    }
                    continue;
                };
                if !token.attr.is_empty() {
                    token.attr = sanitize_attrs(&token.data, std::mem::take(&mut token.attr), rules);
                }
                if token.attr.is_empty() && !allowed_without_attrs(&token.data) {
                    skip_closing_tag = true;
                    closing_tag_to_skip_stack.push(token.data);
                    continue;
                }
                if !skip_element_content {
                    token.write_go_string(&mut out);
                }
            }
            TokenType::EndTag => {
                if most_recently_started_token == token.data {
                    most_recently_started_token.clear();
                }
                if is_script_or_style(&token.data) {
                    continue;
                }
                if skip_closing_tag && closing_tag_to_skip_stack.last() == Some(&token.data) {
                    closing_tag_to_skip_stack.pop();
                    if closing_tag_to_skip_stack.is_empty() {
                        skip_closing_tag = false;
                    }
                    continue;
                }
                if element_rules(&token.data).is_none() {
                    if skips_content(&token.data) {
                        skipping_elements_count = skipping_elements_count.wrapping_sub(1);
                        if skipping_elements_count == 0 {
                            skip_element_content = false;
                        }
                    }
                    continue;
                }
                if !skip_element_content {
                    token.write_go_string(&mut out);
                }
            }
            TokenType::SelfClosingTag => {
                if is_script_or_style(&token.data) {
                    continue;
                }
                let Some(rules) = element_rules(&token.data) else {
                    continue;
                };
                if !token.attr.is_empty() {
                    token.attr = sanitize_attrs(&token.data, std::mem::take(&mut token.attr), rules);
                }
                if token.attr.is_empty() && !allowed_without_attrs(&token.data) {
                    continue;
                }
                if !skip_element_content {
                    token.write_go_string(&mut out);
                }
            }
            TokenType::Text => {
                if !skip_element_content && !is_script_or_style(&most_recently_started_token) {
                    token.write_go_string(&mut out);
                }
            }
        }
    }
    out
}

fn is_script_or_style(element: &[u8]) -> bool {
    element == b"script" || element == b"style"
}

/// bluemonday's `Policy.sanitizeAttrs` with the `UGCPolicy` settings. `attrs` is not empty.
fn sanitize_attrs(element: &[u8], attrs: Vec<Attribute>, rules: &[AttrRule]) -> Vec<Attribute> {
    let mut clean: Vec<Attribute> = attrs
        .into_iter()
        .filter(|attr| allows(rules, attr) || allows(GLOBAL_RULES, attr))
        .collect();
    if clean.is_empty() {
        return clean;
    }
    // bluemonday's `linkable` elements, with the attribute `RequireParseableURLs` checks on each.
    // `input` is linkable but has no URL attribute, and `source` has one but is not linkable.
    let url_key: &[u8] = match element {
        b"a" | b"area" | b"base" | b"link" => b"href",
        b"blockquote" | b"del" | b"ins" | b"q" => b"cite",
        b"audio" | b"embed" | b"iframe" | b"img" | b"script" | b"track" | b"video" => b"src",
        _ => return clean,
    };
    clean = clean
        .into_iter()
        .filter_map(|mut attr| {
            if attr.key.as_slice() == url_key {
                attr.val = valid_url(&attr.val)?;
            }
            Some(attr)
        })
        .collect();
    // `RequireNoFollowOnLinks`: a link element with an `href` gets "nofollow" in its `rel`. Go
    // also parses each `href` to find external links; only the fully qualified nofollow,
    // noreferrer and target blank switches read that, and this policy leaves them off.
    if url_key == b"href" && clean.iter().any(|attr| attr.key == b"href") {
        let mut no_follow_found = false;
        for attr in clean.iter_mut().filter(|attr| attr.key == b"rel") {
            if !contains(&attr.val, b"nofollow") {
                attr.val.extend_from_slice(b" nofollow");
            }
            no_follow_found = true;
        }
        if !no_follow_found {
            clean.push(Attribute {
                key: b"rel".to_vec(),
                val: b"nofollow".to_vec(),
            });
        }
    }
    clean
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|window| window == needle)
}

/// bluemonday's `Policy.validURL` with `RequireParseableURLs`, `AllowRelativeURLs` and the
/// `mailto`, `http` and `https` schemes.
fn valid_url(raw: &[u8]) -> Option<Vec<u8>> {
    let raw = go::trim_space_bytes(raw);
    if raw.iter().any(|&b| matches!(b, b' ' | b'\t' | b'\n')) {
        // bluemonday parses a `data:` URL that holds white space (after dropping CR and LF that
        // follow a `;base64,` prefix), but Go's `url.Parse` reads its scheme as `data`, which is
        // not allowed, so every URL with white space is refused.
        return None;
    }
    let parsed = url::parse(raw)?;
    if parsed.scheme.is_empty() {
        let relative = parsed.to_go_string();
        return (!relative.is_empty()).then_some(relative);
    }
    matches!(parsed.scheme.as_slice(), b"mailto" | b"http" | b"https").then(|| parsed.to_go_string())
}

/// An attribute rule: the attribute is kept when its value passes.
struct AttrRule {
    key: &'static [u8],
    rule: Rule,
}

#[derive(Clone, Copy)]
enum Rule {
    /// Any value.
    Any,
    /// Values in which Go's `regexp.MatchString` finds the pattern.
    Matching(Pattern),
}

const fn any(key: &'static [u8]) -> AttrRule {
    AttrRule { key, rule: Rule::Any }
}

const fn matching(key: &'static [u8], pattern: Pattern) -> AttrRule {
    AttrRule {
        key,
        rule: Rule::Matching(pattern),
    }
}

/// bluemonday's `Policy.sanitizeAttrs` check of one attribute against one rule list.
fn allows(rules: &[AttrRule], attr: &Attribute) -> bool {
    rules
        .iter()
        .filter(|rule| rule.key == attr.key.as_slice())
        .any(|rule| match rule.rule {
            Rule::Any => true,
            Rule::Matching(pattern) => pattern.regex().is_match(&go_runes(&attr.val)),
        })
}

/// Go string bytes as the runes Go's `regexp` reads: each byte that does not start a valid
/// UTF-8 sequence is one U+FFFD.
fn go_runes(bytes: &[u8]) -> Cow<'_, str> {
    if let Ok(text) = std::str::from_utf8(bytes) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(bytes.len() + 8);
    let mut rest = bytes;
    while !rest.is_empty() {
        let (rune, width) = go::decode_rune(rest);
        out.push(rune);
        rest = rest.get(width.max(1)..).unwrap_or_default();
    }
    Cow::Owned(out)
}

/// `AllowStandardAttributes`: the attributes allowed on every element.
const GLOBAL_RULES: &[AttrRule] = &[
    matching(b"dir", Pattern::Direction),
    matching(b"lang", Pattern::Lang),
    matching(b"id", Pattern::Id),
    matching(b"title", Pattern::Paragraph),
];

const NO_RULES: &[AttrRule] = &[];
const DETAILS_RULES: &[AttrRule] = &[matching(b"open", Pattern::DetailsOpen)];
const CITE_RULES: &[AttrRule] = &[any(b"cite")];
const A_RULES: &[AttrRule] = &[any(b"href")];
const MAP_RULES: &[AttrRule] = &[matching(b"name", Pattern::MapName)];
const AREA_RULES: &[AttrRule] = &[
    matching(b"alt", Pattern::Paragraph),
    matching(b"coords", Pattern::AreaCoords),
    any(b"href"),
    matching(b"rel", Pattern::SpaceSeparatedTokens),
    matching(b"shape", Pattern::AreaShape),
];
const IMG_RULES: &[AttrRule] = &[
    matching(b"usemap", Pattern::ImgUsemap),
    matching(b"align", Pattern::ImageAlign),
    matching(b"alt", Pattern::Paragraph),
    matching(b"height", Pattern::NumberOrPercent),
    matching(b"width", Pattern::NumberOrPercent),
    any(b"src"),
];
const TIME_RULES: &[AttrRule] = &[matching(b"datetime", Pattern::Iso8601)];
const DIR_RULES: &[AttrRule] = &[matching(b"dir", Pattern::Direction)];
const EDIT_RULES: &[AttrRule] = &[
    matching(b"cite", Pattern::Paragraph),
    matching(b"datetime", Pattern::Iso8601),
];
const LIST_RULES: &[AttrRule] = &[matching(b"type", Pattern::ListType)];
const LI_RULES: &[AttrRule] = &[
    matching(b"type", Pattern::ListType),
    matching(b"value", Pattern::Integer),
];
const TABLE_RULES: &[AttrRule] = &[
    matching(b"height", Pattern::NumberOrPercent),
    matching(b"width", Pattern::NumberOrPercent),
    matching(b"summary", Pattern::Paragraph),
];
const COL_RULES: &[AttrRule] = &[
    matching(b"align", Pattern::CellAlign),
    matching(b"height", Pattern::NumberOrPercent),
    matching(b"width", Pattern::NumberOrPercent),
    matching(b"span", Pattern::Integer),
    matching(b"valign", Pattern::CellVerticalAlign),
];
const ROW_RULES: &[AttrRule] = &[
    matching(b"align", Pattern::CellAlign),
    matching(b"valign", Pattern::CellVerticalAlign),
];
const CELL_RULES: &[AttrRule] = &[
    matching(b"abbr", Pattern::Paragraph),
    matching(b"align", Pattern::CellAlign),
    matching(b"colspan", Pattern::Integer),
    matching(b"rowspan", Pattern::Integer),
    matching(b"headers", Pattern::SpaceSeparatedTokens),
    matching(b"height", Pattern::NumberOrPercent),
    matching(b"width", Pattern::NumberOrPercent),
    matching(b"scope", Pattern::CellScope),
    matching(b"valign", Pattern::CellVerticalAlign),
    // bluemonday's pattern for `nowrap` is `(?i)|nowrap`, whose empty branch matches every value.
    any(b"nowrap"),
];
const METER_RULES: &[AttrRule] = &[
    matching(b"value", Pattern::Number),
    matching(b"min", Pattern::Number),
    matching(b"max", Pattern::Number),
    matching(b"low", Pattern::Number),
    matching(b"high", Pattern::Number),
    matching(b"optimum", Pattern::Number),
];
const PROGRESS_RULES: &[AttrRule] = &[
    matching(b"value", Pattern::Number),
    matching(b"max", Pattern::Number),
];

/// The `UGCPolicy` element table (bluemonday's `elsAndAttrs`): `None` for an element the
/// policy does not allow.
fn element_rules(element: &[u8]) -> Option<&'static [AttrRule]> {
    let rules = match element {
        b"article" | b"aside" | b"figure" | b"section" | b"summary" | b"h1" | b"h2" | b"h3" | b"h4"
        | b"h5" | b"h6" | b"hgroup" | b"br" | b"div" | b"hr" | b"p" | b"span" | b"wbr" | b"abbr"
        | b"acronym" | b"cite" | b"code" | b"dfn" | b"em" | b"figcaption" | b"mark" | b"s" | b"samp"
        | b"strong" | b"sub" | b"sup" | b"var" | b"b" | b"i" | b"pre" | b"small" | b"strike" | b"tt"
        | b"u" | b"rp" | b"rt" | b"ruby" | b"dl" | b"dt" | b"dd" | b"caption" => NO_RULES,
        b"details" => DETAILS_RULES,
        b"blockquote" | b"q" => CITE_RULES,
        b"a" => A_RULES,
        b"map" => MAP_RULES,
        b"area" => AREA_RULES,
        b"img" => IMG_RULES,
        b"time" => TIME_RULES,
        b"bdi" | b"bdo" => DIR_RULES,
        b"del" | b"ins" => EDIT_RULES,
        b"ol" | b"ul" => LIST_RULES,
        b"li" => LI_RULES,
        b"table" => TABLE_RULES,
        b"col" | b"colgroup" => COL_RULES,
        b"thead" | b"tr" | b"tbody" | b"tfoot" => ROW_RULES,
        b"td" | b"th" => CELL_RULES,
        b"meter" => METER_RULES,
        b"progress" => PROGRESS_RULES,
        _ => return None,
    };
    Some(rules)
}

/// bluemonday's `addDefaultElementsWithoutAttrs`.
fn allowed_without_attrs(element: &[u8]) -> bool {
    matches!(
        element,
        b"abbr"
            | b"acronym"
            | b"address"
            | b"article"
            | b"aside"
            | b"audio"
            | b"b"
            | b"bdi"
            | b"blockquote"
            | b"body"
            | b"br"
            | b"button"
            | b"canvas"
            | b"caption"
            | b"center"
            | b"cite"
            | b"code"
            | b"col"
            | b"colgroup"
            | b"datalist"
            | b"dd"
            | b"del"
            | b"details"
            | b"dfn"
            | b"div"
            | b"dl"
            | b"dt"
            | b"em"
            | b"fieldset"
            | b"figcaption"
            | b"figure"
            | b"footer"
            | b"h1"
            | b"h2"
            | b"h3"
            | b"h4"
            | b"h5"
            | b"h6"
            | b"head"
            | b"header"
            | b"hgroup"
            | b"hr"
            | b"html"
            | b"i"
            | b"ins"
            | b"kbd"
            | b"li"
            | b"mark"
            | b"marquee"
            | b"nav"
            | b"ol"
            | b"optgroup"
            | b"option"
            | b"p"
            | b"picture"
            | b"pre"
            | b"q"
            | b"rp"
            | b"rt"
            | b"ruby"
            | b"s"
            | b"samp"
            | b"script"
            | b"section"
            | b"select"
            | b"small"
            | b"span"
            | b"strike"
            | b"strong"
            | b"style"
            | b"sub"
            | b"summary"
            | b"sup"
            | b"svg"
            | b"table"
            | b"tbody"
            | b"td"
            | b"textarea"
            | b"tfoot"
            | b"th"
            | b"thead"
            | b"title"
            | b"time"
            | b"tr"
            | b"tt"
            | b"u"
            | b"ul"
            | b"var"
            | b"video"
            | b"wbr"
    )
}

/// bluemonday's `addDefaultSkipElementContent`.
fn skips_content(element: &[u8]) -> bool {
    matches!(
        element,
        b"frame"
            | b"frameset"
            | b"iframe"
            | b"noembed"
            | b"noframes"
            | b"noscript"
            | b"nostyle"
            | b"object"
            | b"script"
            | b"style"
            | b"title"
    )
}

/// The attribute patterns `UGCPolicy` uses, spelled for Rust's `regex`: Go's `\s` is
/// `[\t\n\f\r ]` and Go's `\p{L}\p{N}` is `LETTER_OR_NUMBER` (Go 1.27's tables).
#[derive(Clone, Copy)]
enum Pattern {
    Direction,
    Lang,
    Id,
    Paragraph,
    DetailsOpen,
    MapName,
    AreaCoords,
    SpaceSeparatedTokens,
    AreaShape,
    ImgUsemap,
    ImageAlign,
    NumberOrPercent,
    Iso8601,
    ListType,
    Integer,
    CellAlign,
    CellVerticalAlign,
    CellScope,
    Number,
}

impl Pattern {
    fn regex(self) -> &'static Regex {
        let pattern: &'static LazyLock<Regex> = match self {
            Pattern::Direction => &DIRECTION,
            Pattern::Lang => &LANG,
            Pattern::Id => &ID,
            Pattern::Paragraph => &PARAGRAPH,
            Pattern::DetailsOpen => &DETAILS_OPEN,
            Pattern::MapName => &MAP_NAME,
            Pattern::AreaCoords => &AREA_COORDS,
            Pattern::SpaceSeparatedTokens => &SPACE_SEPARATED_TOKENS,
            Pattern::AreaShape => &AREA_SHAPE,
            Pattern::ImgUsemap => &IMG_USEMAP,
            Pattern::ImageAlign => &IMAGE_ALIGN,
            Pattern::NumberOrPercent => &NUMBER_OR_PERCENT,
            Pattern::Iso8601 => &ISO8601,
            Pattern::ListType => &LIST_TYPE,
            Pattern::Integer => &INTEGER,
            Pattern::CellAlign => &CELL_ALIGN,
            Pattern::CellVerticalAlign => &CELL_VERTICAL_ALIGN,
            Pattern::CellScope => &CELL_SCOPE,
            Pattern::Number => &NUMBER,
        };
        LazyLock::force(pattern)
    }
}

fn compile(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a sanitizer attribute pattern is a fixed, valid regex")
}

/// bluemonday's `Direction`: `(?i)^(rtl|ltr)$`.
static DIRECTION: LazyLock<Regex> = LazyLock::new(|| compile(r"(?i)^(rtl|ltr)$"));
/// The global `lang` pattern, unanchored as bluemonday writes it: `[a-zA-Z]{2,20}`.
static LANG: LazyLock<Regex> = LazyLock::new(|| compile(r"[a-zA-Z]{2,20}"));
/// The global `id` pattern, unanchored: `[a-zA-Z0-9\:\-_\.]+`.
static ID: LazyLock<Regex> = LazyLock::new(|| compile(r"[a-zA-Z0-9:_.\-]+"));
/// bluemonday's `Paragraph`: `^[\p{L}\p{N}\s\-_',\[\]!\./\\\(\)]*$`.
static PARAGRAPH: LazyLock<Regex> =
    LazyLock::new(|| compile(&format!(r"^[{LETTER_OR_NUMBER}\t\n\x0C\r \-_',\[\]!./\\()]*$")));
/// `details.open`: `(?i)^(|open)$`.
static DETAILS_OPEN: LazyLock<Regex> = LazyLock::new(|| compile(r"(?i)^(?:open)?$"));
/// `map.name`: `^([\p{L}\p{N}_-]+)$`.
static MAP_NAME: LazyLock<Regex> = LazyLock::new(|| compile(&format!(r"^[{LETTER_OR_NUMBER}_\-]+$")));
/// `area.coords`: `^([0-9]+,)+[0-9]+$`.
static AREA_COORDS: LazyLock<Regex> = LazyLock::new(|| compile(r"^([0-9]+,)+[0-9]+$"));
/// bluemonday's `SpaceSeparatedTokens`: `^([\s\p{L}\p{N}_-]+)$`.
static SPACE_SEPARATED_TOKENS: LazyLock<Regex> =
    LazyLock::new(|| compile(&format!(r"^[\t\n\x0C\r {LETTER_OR_NUMBER}_\-]+$")));
/// `area.shape`: `(?i)^(default|circle|rect|poly)$`.
static AREA_SHAPE: LazyLock<Regex> = LazyLock::new(|| compile(r"(?i)^(default|circle|rect|poly)$"));
/// `img.usemap`: `(?i)^#[\p{L}\p{N}_-]+$`. Go's case folding adds to that class only U+0345,
/// the one character outside `\p{L}` that folds to a letter (Go 1.27's `foldL`), so the class
/// is written out with it and needs no case folding of its own.
static IMG_USEMAP: LazyLock<Regex> =
    LazyLock::new(|| compile(&format!(r"^#[{LETTER_OR_NUMBER}\x{{345}}_\-]+$")));
/// bluemonday's `ImageAlign`.
static IMAGE_ALIGN: LazyLock<Regex> =
    LazyLock::new(|| compile(r"(?i)^(left|right|top|texttop|middle|absmiddle|baseline|bottom|absbottom)$"));
/// bluemonday's `NumberOrPercent`: `^[0-9]+[%]?$`.
static NUMBER_OR_PERCENT: LazyLock<Regex> = LazyLock::new(|| compile(r"^[0-9]+%?$"));
/// bluemonday's `ISO8601`.
static ISO8601: LazyLock<Regex> = LazyLock::new(|| {
    compile(
        r"^[0-9]{4}(-[0-9]{2}(-[0-9]{2}([ T][0-9]{2}(:[0-9]{2}){1,2}(.[0-9]{1,6})?Z?([+\-][0-9]{2}:[0-9]{2})?)?)?)?$",
    )
});
/// bluemonday's `ListType`.
static LIST_TYPE: LazyLock<Regex> = LazyLock::new(|| compile(r"(?i)^(circle|disc|square|a|A|i|I|1)$"));
/// bluemonday's `Integer`.
static INTEGER: LazyLock<Regex> = LazyLock::new(|| compile(r"^[0-9]+$"));
/// bluemonday's `CellAlign`.
static CELL_ALIGN: LazyLock<Regex> = LazyLock::new(|| compile(r"(?i)^(center|justify|left|right|char)$"));
/// bluemonday's `CellVerticalAlign`.
static CELL_VERTICAL_ALIGN: LazyLock<Regex> =
    LazyLock::new(|| compile(r"(?i)^(baseline|bottom|middle|top)$"));
/// `td.scope` and `th.scope`, unanchored: `(?i)(?:row|col)(?:group)?`.
static CELL_SCOPE: LazyLock<Regex> = LazyLock::new(|| compile(r"(?i)(?:row|col)(?:group)?"));
/// bluemonday's `Number`.
static NUMBER: LazyLock<Regex> = LazyLock::new(|| compile(r"^[-+]?[0-9]*\.?[0-9]+([eE][-+]?[0-9]+)?$"));

/// Go's `html.UnescapeString` (std `html`, Go 1.27). It reads `s` and writes a new buffer,
/// where Go rewrites a copy of `s` in place; the two agree whenever no replacement is longer
/// than its reference, which holds for every input the sanitizer hands it (its only `&` bytes
/// start `&amp;`, `&#39;`, `&lt;`, `&gt;`, `&#34;` or `&#13;`).
fn unescape_string(s: &[u8]) -> Vec<u8> {
    let Some(first) = s.iter().position(|&b| b == b'&') else {
        return s.to_vec();
    };
    let mut out = Vec::with_capacity(s.len());
    out.extend_from_slice(&s[..first]);
    let mut src = first;
    while src < s.len() {
        let rest = &s[src..];
        match rest.iter().position(|&b| b == b'&') {
            Some(0) => src += unescape_std_entity(rest, &mut out),
            Some(at) => {
                out.extend_from_slice(&rest[..at]);
                src += at;
            }
            None => {
                out.extend_from_slice(rest);
                break;
            }
        }
    }
    out
}

/// Go's std `html` `unescapeEntity`: reads the reference that starts `s` (whose first byte is
/// `&`), writes its replacement (or the bytes themselves) and returns the bytes read.
fn unescape_std_entity(s: &[u8], out: &mut Vec<u8>) -> usize {
    if s.len() <= 1 {
        out.push(b'&');
        return 1;
    }
    if s[1] == b'#' {
        if s.len() <= 3 {
            out.push(b'&');
            return 1;
        }
        let mut i = 2;
        let hex = matches!(s[i], b'x' | b'X');
        if hex {
            i += 1;
        }
        let radix = if hex { 16 } else { 10 };
        // Go accumulates into a `rune` (int32) with no bound, so it wraps.
        let mut x: i32 = 0;
        while let Some(&c) = s.get(i) {
            i += 1;
            if let Some(d) = digit_value(c, hex) {
                x = x.wrapping_mul(radix).wrapping_add(d);
                continue;
            }
            if c != b';' {
                i -= 1;
            }
            break;
        }
        if i <= 3 {
            out.push(b'&');
            return 1;
        }
        push_char(out, numeric_char(x));
        return i;
    }
    let mut i = 1;
    while let Some(&c) = s.get(i) {
        i += 1;
        if c.is_ascii_alphanumeric() {
            continue;
        }
        if c != b';' {
            i -= 1;
        }
        break;
    }
    let name = &s[1..i];
    if !name.is_empty() {
        if let Some(value) = lookup_entity(name) {
            out.extend_from_slice(value.as_bytes());
            return i;
        }
        let max_len = (name.len() - 1).min(LONGEST_NAME);
        for j in (2..=max_len).rev() {
            if let Some(value) = lookup_single_char_entity(&name[..j]) {
                out.extend_from_slice(value.as_bytes());
                return j + 1;
            }
        }
    }
    out.extend_from_slice(&s[..i]);
    i
}
