//! Takes out of a report's text anything that could name the person, their server or their
//! music: addresses, emails, the known values (when given), paths, IP numbers, JWTs, then any
//! long token. The Kotlin and Swift scrubs run the same steps; the cases every port passes are
//! `details_scrub/scrub-cases.txt`, and the server's own are `details_scrub/server-scrub-cases.txt`.
//!
//! The entry is [`text`]: it splits the text on every line break kind, scrubs each line alone
//! and joins the lines with `\n`, so a path at the end of an inner line never reaches past it.
//! A pattern that cannot finish (the backtracking limit) never panics: its line becomes
//! [`REMOVED`].

#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::string_slice
)]

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};

use fancy_regex::Regex as Fancy;
use parking_lot::Mutex;
use regex::Regex as Plain;
use unicode_general_category::{GeneralCategory, get_general_category};

/// What a line becomes when a pattern could not finish on it.
pub const REMOVED: &str = "<line removed>";

/// The mark for a known server name or host.
const SERVER_MARK: &str = "<server>";
/// The mark for a known user, device or computer name.
const USER_MARK: &str = "<user>";

/// The words inside the scrub's own `<...>` marks, which a known value equal to one of them
/// leaves alone. `text` and `query` are the server tail rules' marks.
const MARKS: &[&str] = &[
    "address", "email", "server", "user", "path", "ip", "token", "text", "query",
];

/// Words that appear in Octo's own code, paths and frames: never a known value.
const CODE_WORDS: &[&str] = &[
    "app",
    "winters",
    "octo",
    "octo_audio",
    "octo_core",
    "navidrome",
    "localhost",
    "iphone",
    "ipad",
    "android",
    "ubuntu",
    "debian",
    "server",
    "user",
    "owner",
    "admin",
    "root",
    "home",
    "music",
    "slskd",
    "lidarr",
    "windows",
    "linux",
    "macos",
    "mac",
];

/// A known value shorter than this many UTF-16 units is never used: it would hit ordinary words.
const NEEDLE_MIN: usize = 3;

/// A run is a token when one of its pieces between `_` is this long (and it holds a digit).
const PIECE_MIN: usize = 16;

/// The folders of the server's own text that are not configured: always path prefixes in
/// [`Mode::Server`].
const SERVER_FOLDERS: &[&str] = &["/music", "/app/downloads", "/downloads", "/data", "/home", "/mnt"];

/// The section headings of the server's own details text: a line equal to one skips the known
/// values.
pub const SERVER_HEADINGS: &[&str] = &["Server:", "Panic:", "Log (newest last):"];

/// How many WARN and ERROR lines [`server_tail`] keeps.
pub const TAIL_LINES: usize = 300;

/// What the scrub runs for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    /// An app's own text: the pattern rules, the known values and the device's own folders.
    #[default]
    App,
    /// An app's upload, read again by the server: the pattern rules and only the server's own
    /// configured folders; the known values are never used.
    Upload,
    /// The server's own text: the pattern rules, the known values, the configured folders and the
    /// generic server folders, and a path also stops before the last `: ` on its line.
    Server,
}

/// Everything one scrub of a text depends on.
#[derive(Clone, Debug, Default)]
pub struct Config {
    /// The known values, each `server:<value>`, `user:<value>` or a bare value (a user).
    pub needles: Vec<String>,
    /// Folders that are path prefixes: in [`Mode::App`] the device's own (home, temp, install and
    /// kept-songs), in the other modes the server's configured folders. Folders that are not
    /// rooted, or are only `/`, are ignored ([`clean_folder`]).
    pub folders: Vec<String>,
    /// Lines that are section headings: a line equal to one skips the known values.
    pub headings: Vec<String>,
    pub mode: Mode,
    /// The server's current recovery code. In [`Mode::Upload`] and [`Mode::Server`] every code
    /// in its printed form is masked, and this one too, as it is, when it has at least 16
    /// characters.
    pub recovery: Option<String>,
}

/// The values a report's needles come from, before [`needles_from`] filters them.
#[derive(Clone, Debug, Default)]
pub struct Candidates {
    /// Server hosts and labels.
    pub servers: Vec<String>,
    /// User names, display names, account names.
    pub users: Vec<String>,
    /// Device names.
    pub devices: Vec<String>,
    /// Computer names.
    pub computers: Vec<String>,
}

/// The text with every line scrubbed, for an app: the pattern rules and the known values.
/// `needles` entries are `server:<value>`, `user:<value>` or a bare value (a user).
pub fn text(s: &str, needles: &[String]) -> String {
    text_with(
        s,
        &Config {
            needles: needles.to_vec(),
            ..Config::default()
        },
    )
}

/// The server's own text (panic notes and tails): the pattern rules, the known values and the
/// generic server folders.
pub fn server_text(s: &str, needles: &[String]) -> String {
    server_text_in(s, needles, &[], None)
}

/// [`server_text`] with the server's configured library and download folders as path prefixes.
pub fn server_text_in(s: &str, needles: &[String], folders: &[String], recovery: Option<&str>) -> String {
    text_with(
        s,
        &Config {
            needles: needles.to_vec(),
            folders: folders.to_vec(),
            headings: SERVER_HEADINGS.iter().map(|h| (*h).to_string()).collect(),
            mode: Mode::Server,
            recovery: recovery.map(str::to_string),
        },
    )
}

/// An app's upload scrubbed again by the server: the pattern rules and only `folders` (the
/// server's configured library and download folders) as path prefixes; no known values.
pub fn upload_text(s: &str, folders: &[String], recovery: Option<&str>) -> String {
    text_with(
        s,
        &Config {
            folders: folders.to_vec(),
            mode: Mode::Upload,
            recovery: recovery.map(str::to_string),
            ..Config::default()
        },
    )
}

/// The server log's last [`TAIL_LINES`] WARN and ERROR lines, with quoted text turned into
/// `<text>` and query strings into `?<query>`, then scrubbed as [`server_text_in`].
pub fn server_tail(log: &str, needles: &[String], folders: &[String], recovery: Option<&str>) -> String {
    let level = LEVEL.as_ref();
    let kept: Vec<&str> = split_lines(log)
        .into_iter()
        .filter(|line| level.is_some_and(|rule| rule.is_match(line)))
        .collect();
    let skip = kept.len().saturating_sub(TAIL_LINES);
    let cleaned: Vec<String> = kept
        .into_iter()
        .skip(skip)
        .map(|line| strip_query(&strip_quotes(line)))
        .collect();
    server_text_in(&cleaned.join("\n"), needles, folders, recovery)
}

/// The text with every line scrubbed under `config`.
pub fn text_with(s: &str, config: &Config) -> String {
    let masked = if config.mode == Mode::App {
        Cow::Borrowed(s)
    } else {
        Cow::Owned(mask_recovery_codes(s, config.recovery.as_deref()))
    };
    let compiled = compiled(config);
    split_lines(&masked)
        .into_iter()
        .map(|line| finish(scrub_line(line, &compiled)))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The known values a report uses: the candidates through the filter, each as `server:<value>`
/// or `user:<value>`. Servers come first, each host followed by its parent domain when it has
/// one (`music.example.com` also gives `example.com`); then users, device names and computer
/// names, which all take the `user` mark. Dropped: a value under 3 UTF-16 units, a code word (any
/// case), a device name that equals or is contained in `model` (any case) or is a generic
/// fallback (`Octo device`, `Android phone`, `iPhone`, `iPad`, `Octo for <OS>`), and a computer
/// name equal to `os_release_id`. A value already kept (any case) is not kept twice.
pub fn needles_from(candidates: &Candidates, model: &str, os_release_id: Option<&str>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut add = |mark: &str, value: &str| {
        let value = value.trim();
        if usable(value) && seen.insert(value.to_lowercase()) {
            out.push(format!("{mark}{value}"));
        }
    };
    for host in &candidates.servers {
        add("server:", host);
        if let Some(parent) = parent_domain(host.trim()) {
            add("server:", &parent);
        }
    }
    for user in &candidates.users {
        add("user:", user);
    }
    let model = model.to_lowercase();
    for device in &candidates.devices {
        let name = device.trim().to_lowercase();
        let generic = matches!(name.as_str(), "octo device" | "android phone" | "iphone" | "ipad")
            || name.starts_with("octo for ");
        if name.is_empty() || generic || model.contains(&name) {
            continue;
        }
        add("user:", device);
    }
    for computer in &candidates.computers {
        let same = os_release_id.is_some_and(|id| id.trim().eq_ignore_ascii_case(computer.trim()));
        if !same {
            add("user:", computer);
        }
    }
    out
}

/// Whether a known value is usable at all: 3 or more UTF-16 units and not a code word.
pub fn usable(value: &str) -> bool {
    let value = value.trim();
    utf16_len(value) >= NEEDLE_MIN && !CODE_WORDS.iter().any(|word| word.eq_ignore_ascii_case(value))
}

/// A configured folder as a path prefix: trimmed, without trailing separators, and rooted (`/`,
/// a drive letter with a separator, or `\\`) with at least one level below the root. Anything
/// else (a relative path, only `/`, a bare drive) is `None`.
pub fn clean_folder(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches(['/', '\\']);
    let mut chars = trimmed.chars();
    let first = chars.next()?;
    let second = chars.next();
    let third = chars.next();
    let unix = first == '/';
    let drive = first.is_ascii_alphabetic() && second == Some(':') && matches!(third, Some('/' | '\\'));
    let unc = trimmed.starts_with("\\\\");
    let levels = trimmed.chars().count();
    let rooted = (unix && levels > 1) || (drive && levels > 3) || (unc && levels > 2);
    rooted.then(|| trimmed.to_string())
}

/// What a pattern that could not finish leaves behind: the line goes.
#[derive(Clone, Copy, Debug)]
struct Gone;

fn finish(line: Result<String, Gone>) -> String {
    line.unwrap_or_else(|_| REMOVED.to_string())
}

fn fancy(pattern: &str) -> Option<Fancy> {
    Fancy::new(pattern).ok()
}

fn plain(pattern: &str) -> Option<Plain> {
    Plain::new(pattern).ok()
}

/// A character that is not a space, tab, line feed, vertical tab, form feed or carriage return.
const NOT_SPACE: &str = r"[^ \t\n\x0B\x0C\r]";

static FRAME: LazyLock<Option<Plain>> = LazyLock::new(|| {
    let s = NOT_SPACE;
    plain(&format!(
        r"^[ \t\n\x0B\x0C\r]*(?:at {s}+\(.*\)$|at {s}+\.rs:[0-9]+(?::[0-9]+)?$|at {s}+!{s}.*\+0x[0-9A-Fa-f]+$|at {s}+\+0x[0-9A-Fa-f]+$|at {s}+(?: .*)? \+ 0x[0-9A-Fa-f]+$|[0-9]+: (?:0x[0-9A-Fa-f]+ - )?(?:<.+>|[^ \t\n\x0B\x0C\r:<]+)::{s}+(?:<.*>{s}*)?$)"
    ))
});

static ADDRESS_START: LazyLock<Option<Plain>> =
    LazyLock::new(|| plain(r"(?i)(?:https?|wss?|content|file)(?:://|%3A%2F%2F|:\\/\\/)"));

static EMAIL: LazyLock<Option<Plain>> =
    LazyLock::new(|| plain(r"[A-Za-z0-9._%+-]+@[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)+"));

/// A line with none of these has no path in it.
static PATH_HINT: LazyLock<Option<Plain>> = LazyLock::new(|| plain(r"(?i)[/\\]|%2F|%5C"));

/// The folders every device holds people's files under (each separator plain, JSON-escaped or
/// percent-encoded), a drive letter, and a UNC share.
static FIXED_PATH: LazyLock<Option<Fancy>> = LazyLock::new(|| {
    let sep = r"(?:/|\\/|%2F)";
    fancy(&format!(
        r"(?i)(?:{sep}(?:storage|sdcard|data{sep}user|data{sep}data|mnt|var{sep}mobile|private{sep}var|home|Users|root|media|srv|Volumes|var{sep}containers){sep}|(?<![A-Za-z0-9_])[A-Za-z](?::|%3A)(?:[\\/]|%5C|%2F)|\\\\[^\\ \t\n\x0B\x0C\r]+\\)"
    ))
});

static IPV4_HINT: LazyLock<Option<Plain>> =
    LazyLock::new(|| plain(r"[0-9]{1,3}\.[0-9]{1,3}\.[0-9]{1,3}\.[0-9]{1,3}"));

static IPV4: LazyLock<Option<Fancy>> =
    LazyLock::new(|| fancy(r"(?<![A-Za-z0-9_.])(?:[0-9]{1,3}\.){3}[0-9]{1,3}(?![A-Za-z0-9_]|\.[0-9])"));

/// Eight groups, or groups around one `::` with at least one group.
fn ipv6() -> String {
    let hex = "[0-9A-Fa-f]{1,4}";
    format!("(?:(?:{hex}:){{7}}{hex}|(?:{hex}(?::{hex})*)?::{hex}(?::{hex})*|{hex}(?::{hex})*::)")
}

static IPV6_HINT: LazyLock<Option<Plain>> = LazyLock::new(|| plain(r"::|(?:[0-9A-Fa-f]{1,4}:){7}"));

static IPV6_IN_BRACKETS: LazyLock<Option<Fancy>> =
    LazyLock::new(|| fancy(&format!(r"\[{}(?:%[A-Za-z0-9_]+)?\]", ipv6())));

static IPV6_BARE: LazyLock<Option<Fancy>> = LazyLock::new(|| {
    fancy(&format!(
        r"(?<![A-Za-z0-9_:]){}(?:%[A-Za-z0-9_]+)?(?![A-Za-z0-9_:])",
        ipv6()
    ))
});

static JWT: LazyLock<Option<Fancy>> =
    LazyLock::new(|| fancy(r"(?<![A-Za-z0-9_-])eyJ[A-Za-z0-9_-]*\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+"));

/// A run of 32 or more ASCII letters, digits and `_`.
static RUN: LazyLock<Option<Plain>> = LazyLock::new(|| plain(r"[A-Za-z0-9_]{32,}"));

/// A log line's level: the second word, after the time stamp.
static LEVEL: LazyLock<Option<Plain>> =
    LazyLock::new(|| plain(r"^[^ \t\n\x0B\x0C\r]+[ \t]+(?:WARN|ERROR)[ \t]"));

/// A query string with at least one `name=value`.
static QUERY: LazyLock<Option<Plain>> =
    LazyLock::new(|| plain(r#"\?[^ \t\n\x0B\x0C\r"'<>#=]*=[^ \t\n\x0B\x0C\r"'<>#]*"#));

/// What a recovery code becomes in an export.
pub const RECOVERY_MARK: &str = "[recovery code]";

/// The shortest current code that is also looked for as it is: a shorter one (a person's own
/// `music`, say) would blank that word everywhere.
const RECOVERY_NEEDLE_MIN: usize = 16;

/// A dashboard recovery code as Octo prints it: four groups of five from its alphabet (no I,
/// O, 0 or 1), joined by dashes.
static RECOVERY_CODE: LazyLock<Option<Plain>> =
    LazyLock::new(|| plain(r"\b[A-HJ-NP-Z2-9]{5}(?:-[A-HJ-NP-Z2-9]{5}){3}\b"));

/// `text` with every recovery code in its printed form, and `current` as it is when it has at
/// least [`RECOVERY_NEEDLE_MIN`] characters, replaced by [`RECOVERY_MARK`].
pub fn mask_recovery_codes(text: &str, current: Option<&str>) -> String {
    let printed = match RECOVERY_CODE.as_ref() {
        Some(rule) => rule.replace_all(text, regex::NoExpand(RECOVERY_MARK)),
        None => Cow::Borrowed(text),
    };
    match current
        .map(str::trim)
        .filter(|code| code.chars().count() >= RECOVERY_NEEDLE_MIN)
    {
        Some(code) => printed.replace(code, RECOVERY_MARK),
        None => printed.into_owned(),
    }
}

/// The names of the module's own patterns that did not compile (none, or the scrub would leave
/// text in); read by the tests.
#[cfg(test)]
fn broken_patterns() -> Vec<&'static str> {
    let mut broken = Vec::new();
    let plains: [(&'static str, bool); 9] = [
        ("FRAME", FRAME.is_some()),
        ("ADDRESS_START", ADDRESS_START.is_some()),
        ("EMAIL", EMAIL.is_some()),
        ("PATH_HINT", PATH_HINT.is_some()),
        ("IPV4_HINT", IPV4_HINT.is_some()),
        ("IPV6_HINT", IPV6_HINT.is_some()),
        ("RUN", RUN.is_some()),
        ("LEVEL", LEVEL.is_some()),
        ("RECOVERY_CODE", RECOVERY_CODE.is_some()),
    ];
    let fancies: [(&'static str, bool); 6] = [
        ("FIXED_PATH", FIXED_PATH.is_some()),
        ("IPV4", IPV4.is_some()),
        ("IPV6_IN_BRACKETS", IPV6_IN_BRACKETS.is_some()),
        ("IPV6_BARE", IPV6_BARE.is_some()),
        ("JWT", JWT.is_some()),
        ("QUERY", QUERY.is_some()),
    ];
    for (name, ok) in plains.into_iter().chain(fancies) {
        if !ok {
            broken.push(name);
        }
    }
    broken
}

/// A rule that always hits its backtracking limit, for the tests.
#[cfg(test)]
fn limited_rule() -> Option<Fancy> {
    fancy_regex::RegexBuilder::new("(x+x+)+(?>y)")
        .backtrack_limit(1)
        .build()
        .ok()
}

/// Splits on CRLF, CR, LF, U+0085, U+2028 and U+2029 (never on a form feed). The lines are the
/// pieces between breaks, with the empty piece after a final break kept.
fn split_lines(s: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0usize;
    let mut chars = s.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        if !matches!(ch, '\n' | '\r' | '\u{85}' | '\u{2028}' | '\u{2029}') {
            continue;
        }
        lines.push(s.get(start..index).unwrap_or(""));
        let mut next = index + ch.len_utf8();
        if ch == '\r' && chars.peek().is_some_and(|&(_, after)| after == '\n') {
            chars.next();
            next += 1;
        }
        start = next;
    }
    lines.push(s.get(start..).unwrap_or(""));
    lines
}

fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

fn is_ascii_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\x0B' | '\x0C' | '\r')
}

/// A letter or a digit in any script (Unicode categories L and N).
fn is_letter_or_digit(c: char) -> bool {
    use GeneralCategory::{
        DecimalNumber, LetterNumber, LowercaseLetter, ModifierLetter, OtherLetter, OtherNumber,
        TitlecaseLetter, UppercaseLetter,
    };
    matches!(
        get_general_category(c),
        UppercaseLetter
            | LowercaseLetter
            | TitlecaseLetter
            | ModifierLetter
            | OtherLetter
            | DecimalNumber
            | LetterNumber
            | OtherNumber
    )
}

/// Punctuation in any script (Unicode category P).
fn is_punctuation(c: char) -> bool {
    use GeneralCategory::{
        ClosePunctuation, ConnectorPunctuation, DashPunctuation, FinalPunctuation, InitialPunctuation,
        OpenPunctuation, OtherPunctuation,
    };
    matches!(
        get_general_category(c),
        ConnectorPunctuation
            | DashPunctuation
            | OpenPunctuation
            | ClosePunctuation
            | InitialPunctuation
            | FinalPunctuation
            | OtherPunctuation
    )
}

/// A replacement by a pattern with look-around, which can fail at its backtracking limit.
fn swap(rule: Option<&Fancy>, line: String, with: &str) -> Result<String, Gone> {
    let Some(rule) = rule else {
        return Ok(line);
    };
    let replaced = match rule.try_replacen(&line, 0, with) {
        Ok(Cow::Borrowed(_)) => None,
        Ok(Cow::Owned(out)) => Some(out),
        Err(_) => return Err(Gone),
    };
    Ok(replaced.unwrap_or(line))
}

fn hinted(hint: Option<&Plain>, line: &str) -> bool {
    hint.is_some_and(|rule| rule.is_match(line))
}

/// Whether the character right before `start` is a quote.
fn opened_after_quote(line: &str, start: usize) -> bool {
    line.get(..start).and_then(|before| before.chars().next_back()) == Some('\'')
}

/// The last `'` at or after `from` that is followed by the end of the line, a space or
/// punctuation.
fn closing_quote(line: &str, from: usize) -> Option<usize> {
    let rest = line.get(from..)?;
    let mut found = None;
    let mut chars = rest.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        if ch != '\'' {
            continue;
        }
        let closes = chars
            .peek()
            .is_none_or(|&(_, next)| next.is_whitespace() || is_punctuation(next));
        if closes {
            found = Some(from + index);
        }
    }
    found
}

/// Where an address that began at `start` and whose scheme ends at `from` ends: just before an
/// ASCII space, a double quote, `<` or `>`; when it began right after a quote, spaces go with it
/// and it ends at the last quote that closes it.
fn address_end(line: &str, start: usize, from: usize) -> usize {
    let after_quote = opened_after_quote(line, start);
    let rest = line.get(from..).unwrap_or("");
    let mut end = rest
        .char_indices()
        .find(|&(_, c)| matches!(c, '"' | '<' | '>') || (!after_quote && is_ascii_space(c)))
        .map_or(line.len(), |(index, _)| from + index);
    if after_quote {
        end = end.min(closing_quote(line, from).unwrap_or(line.len()));
    }
    end.max(from)
}

/// The first `"`, or the first `)`, `,` or `]` followed by a space or the end of the line, at or
/// after `from`; else the end of the line.
fn lazy_stop(line: &str, from: usize) -> usize {
    let rest = line.get(from..).unwrap_or("");
    let mut chars = rest.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        if ch == '"' {
            return from + index;
        }
        if matches!(ch, ')' | ',' | ']') && chars.peek().is_none_or(|&(_, next)| next == ' ') {
            return from + index;
        }
    }
    line.len()
}

/// Where a path that began at `start` and whose prefix ends at `from` ends. Spaces inside it go
/// with it. A path that began right after a quote ends at the last quote that closes it (else at
/// the end of the line) or at a double quote; any other path ends at [`lazy_stop`]. On the
/// server's own text a path also ends before the last `: ` on its line.
fn path_end(line: &str, start: usize, from: usize, server: bool) -> usize {
    let mut end = if opened_after_quote(line, start) {
        let closing = closing_quote(line, from).unwrap_or(line.len());
        let double = line
            .get(from..)
            .and_then(|rest| rest.find('"'))
            .map(|index| from + index);
        double.map_or(closing, |index| closing.min(index))
    } else {
        lazy_stop(line, from)
    };
    if server
        && let Some(colon) = line.rfind(": ")
        && colon > start
        && colon < end
    {
        end = colon;
    }
    end.max(from)
}

fn scan_addresses(line: &str) -> String {
    let Some(rule) = ADDRESS_START.as_ref() else {
        return line.to_string();
    };
    let mut out = String::with_capacity(line.len());
    let mut last = 0usize;
    let mut pos = 0usize;
    while pos <= line.len() {
        let Some(found) = rule.find_at(line, pos) else {
            break;
        };
        let end = address_end(line, found.start(), found.end());
        out.push_str(line.get(last..found.start()).unwrap_or(""));
        out.push_str("<address>");
        last = end;
        pos = end;
    }
    out.push_str(line.get(last..).unwrap_or(""));
    out
}

fn mask_emails(line: String) -> String {
    let Some(rule) = EMAIL.as_ref() else {
        return line;
    };
    rule.replace_all(&line, regex::NoExpand("<email>")).into_owned()
}

fn scan_paths(line: String, compiled: &Compiled) -> Result<String, Gone> {
    if !hinted(PATH_HINT.as_ref(), &line) {
        return Ok(line);
    }
    let server = compiled.mode == Mode::Server;
    let mut out = String::with_capacity(line.len());
    let mut last = 0usize;
    let mut pos = 0usize;
    while pos <= line.len() {
        let mut best: Option<(usize, usize)> = None;
        for rule in compiled.folders.iter().chain(FIXED_PATH.as_ref()) {
            let found = rule.find_from_pos(line.as_str(), pos).map_err(|_| Gone)?;
            if let Some(found) = found
                && best.is_none_or(|(start, _)| found.start() < start)
            {
                best = Some((found.start(), found.end()));
            }
        }
        let Some((start, from)) = best else {
            break;
        };
        let end = path_end(&line, start, from, server);
        out.push_str(line.get(last..start).unwrap_or(""));
        out.push_str("<path>");
        last = end;
        pos = end;
    }
    out.push_str(line.get(last..).unwrap_or(""));
    Ok(out)
}

fn mask_ips(mut line: String) -> Result<String, Gone> {
    if hinted(IPV4_HINT.as_ref(), &line) {
        line = swap(IPV4.as_ref(), line, "<ip>")?;
    }
    if hinted(IPV6_HINT.as_ref(), &line) {
        line = swap(IPV6_IN_BRACKETS.as_ref(), line, "<ip>")?;
        line = swap(IPV6_BARE.as_ref(), line, "<ip>")?;
    }
    Ok(line)
}

fn mask_tokens(line: String) -> Result<String, Gone> {
    let mut line = line;
    if line.contains("eyJ") {
        line = swap(JWT.as_ref(), line, "<token>")?;
    }
    let Some(rule) = RUN.as_ref() else {
        return Ok(line);
    };
    let masked = rule.replace_all(&line, |caps: &regex::Captures<'_>| {
        let run = caps.get(0).map_or("", |found| found.as_str());
        if is_token(run) {
            "<token>".to_string()
        } else {
            run.to_string()
        }
    });
    Ok(masked.into_owned())
}

/// Words joined by `_`, such as a launch verdict, and long class names are not tokens: a token
/// holds a digit and one unbroken piece of [`PIECE_MIN`] or more.
fn is_token(run: &str) -> bool {
    run.bytes().any(|b| b.is_ascii_digit()) && run.split('_').any(|piece| piece.len() >= PIECE_MIN)
}

fn scrub_line(line: &str, compiled: &Compiled) -> Result<String, Gone> {
    let frame = hinted(FRAME.as_ref(), line);
    let skip_known = frame || compiled.headings.contains(line);
    let mut out = mask_emails(scan_addresses(line));
    if !skip_known && let Some(set) = &compiled.needles {
        out = replace_known(&out, set);
    }
    out = scan_paths(out, compiled)?;
    out = mask_ips(out)?;
    mask_tokens(out)
}

/// One form a known value is written in: the value, percent-encoded, or JSON-escaped.
struct Form {
    text: String,
    mark: &'static str,
    /// The known value itself holds a `.` (a host): the dot rule never keeps it.
    dotted: bool,
}

/// The known values, compiled: one pattern that finds any form, and one anchored pattern per
/// form to tell which form (and so which mark) a hit is. Longest form first.
struct NeedleSet {
    any: Plain,
    forms: Vec<(Form, Plain)>,
    by_lower: HashMap<String, usize>,
}

fn parse_needle(entry: &str) -> (&'static str, &str) {
    if let Some(value) = entry.strip_prefix("server:") {
        (SERVER_MARK, value)
    } else if let Some(value) = entry.strip_prefix("user:") {
        (USER_MARK, value)
    } else {
        (USER_MARK, entry)
    }
}

/// Every UTF-8 byte outside `A-Z a-z 0-9 - . _ ~` as `%XX`.
fn percent(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// The value as it sits inside a JSON string: `\` as `\\`, `"` as `\"` and `/` as `\/`.
fn json_escaped(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('/', "\\/")
}

impl NeedleSet {
    fn build(needles: &[String]) -> Option<NeedleSet> {
        let mut forms: Vec<Form> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for entry in needles {
            let (mark, raw) = parse_needle(entry);
            let value = raw.trim();
            if !usable(value) {
                continue;
            }
            for text in [value.to_string(), percent(value), json_escaped(value)] {
                if seen.insert(text.to_lowercase()) {
                    forms.push(Form {
                        text,
                        mark,
                        dotted: value.contains('.'),
                    });
                }
            }
        }
        forms.sort_by_key(|form| std::cmp::Reverse(utf16_len(&form.text)));
        let mut kept: Vec<(Form, Plain)> = Vec::new();
        for form in forms {
            if let Some(rule) = plain(&format!("(?i)^(?:{})", regex::escape(&form.text))) {
                kept.push((form, rule));
            }
        }
        if kept.is_empty() {
            return None;
        }
        let alternation = kept
            .iter()
            .map(|(form, _)| regex::escape(&form.text))
            .collect::<Vec<_>>()
            .join("|");
        let any = plain(&format!("(?i)(?:{alternation})"))?;
        let mut by_lower = HashMap::new();
        for (index, (form, _)) in kept.iter().enumerate() {
            by_lower.entry(form.text.to_lowercase()).or_insert(index);
        }
        Some(NeedleSet {
            any,
            forms: kept,
            by_lower,
        })
    }

    /// The form that matches at `start`, where `found_end` ends the match the pattern for any
    /// form gave: that form when its right boundary holds, else the first longer-or-equal form
    /// in order that matches with its right boundary holding.
    fn hit_at(&self, line: &str, start: usize, found_end: usize) -> Option<(usize, &Form)> {
        let matched = line.get(start..found_end).unwrap_or("");
        if let Some(&index) = self.by_lower.get(&matched.to_lowercase())
            && right_ok(line, found_end)
            && let Some((form, _)) = self.forms.get(index)
        {
            return Some((found_end, form));
        }
        let rest = line.get(start..)?;
        for (form, rule) in &self.forms {
            let Some(found) = rule.find(rest) else {
                continue;
            };
            let end = start + found.end();
            if right_ok(line, end) {
                return Some((end, form));
            }
        }
        None
    }
}

/// The character before `start` is not a letter or digit, or the text before it ends in a
/// percent escape (`%2F`).
fn left_ok(line: &str, start: usize) -> bool {
    let before = line.get(..start).unwrap_or("");
    match before.chars().next_back() {
        None => true,
        Some(c) if !is_letter_or_digit(c) => true,
        Some(_) => {
            let mut back = before.chars().rev();
            matches!(
                (back.next(), back.next(), back.next()),
                (Some(b), Some(a), Some('%')) if a.is_ascii_hexdigit() && b.is_ascii_hexdigit()
            )
        }
    }
}

/// The character at `end` is not a letter or digit.
fn right_ok(line: &str, end: usize) -> bool {
    line.get(end..)
        .and_then(|rest| rest.chars().next())
        .is_none_or(|c| !is_letter_or_digit(c))
}

/// A hit sitting inside the scrub's own `<...>` mark, whose word equals a known value.
fn in_mark(line: &str, start: usize, end: usize, matched: &str) -> bool {
    let before = line.get(..start).and_then(|text| text.chars().next_back());
    let after = line.get(end..).and_then(|text| text.chars().next());
    let lower = matched.to_lowercase();
    before == Some('<') && after == Some('>') && MARKS.contains(&lower.as_str())
}

fn is_run_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '$' | '-' | '.')
}

/// The dot rule: a hit with `.` right before and after it is a package segment of a class name,
/// and stays, only when every segment before it starts with a lowercase ASCII letter and the one
/// after it starts with an uppercase ASCII letter. In a host or a file name (`nas.name.lan`,
/// `Playlists.name.Favorites.m3u8`) it goes. A known value that itself holds a `.` never stays.
fn dot_rule_keeps(line: &str, start: usize, end: usize, dotted: bool) -> bool {
    if dotted {
        return false;
    }
    let Some(before) = line.get(..start).and_then(|text| text.strip_suffix('.')) else {
        return false;
    };
    let Some(after) = line.get(end..).and_then(|text| text.strip_prefix('.')) else {
        return false;
    };
    let run_start = before
        .char_indices()
        .rev()
        .take_while(|&(_, c)| is_run_char(c))
        .last()
        .map_or(before.len(), |(index, _)| index);
    let left = before.get(run_start..).unwrap_or("");
    if left.is_empty() {
        return false;
    }
    let lowercase_before = left
        .split('.')
        .all(|segment| segment.chars().next().is_some_and(|c| c.is_ascii_lowercase()));
    let run_len = after
        .char_indices()
        .find(|&(_, c)| !is_run_char(c))
        .map_or(after.len(), |(index, _)| index);
    let right = after.get(..run_len).unwrap_or("");
    let uppercase_after = right
        .split('.')
        .next()
        .and_then(|segment| segment.chars().next())
        .is_some_and(|c| c.is_ascii_uppercase());
    lowercase_before && uppercase_after
}

/// Each known value, longest first, case-blind, plain, percent-encoded and JSON-escaped, only
/// where the character before and after it is not a letter or digit (a percent escape before it
/// also counts as a boundary). One pass: a replacement is never scanned again.
fn replace_known(line: &str, set: &NeedleSet) -> String {
    let mut out = String::with_capacity(line.len());
    let mut last = 0usize;
    let mut pos = 0usize;
    while pos <= line.len() {
        let Some(found) = set.any.find_at(line, pos) else {
            break;
        };
        let start = found.start();
        let step = line
            .get(start..)
            .and_then(|rest| rest.chars().next())
            .map_or(1, char::len_utf8);
        let hit = if left_ok(line, start) {
            set.hit_at(line, start, found.end())
        } else {
            None
        };
        let Some((end, form)) = hit else {
            pos = start + step;
            continue;
        };
        let matched = line.get(start..end).unwrap_or("");
        out.push_str(line.get(last..start).unwrap_or(""));
        let keep = in_mark(line, start, end, matched) || dot_rule_keeps(line, start, end, form.dotted);
        out.push_str(if keep { matched } else { form.mark });
        last = end;
        pos = end;
    }
    out.push_str(line.get(last..).unwrap_or(""));
    out
}

fn parent_domain(host: &str) -> Option<String> {
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() < 3 || labels.iter().any(|label| label.is_empty()) {
        return None;
    }
    if labels
        .last()
        .is_some_and(|label| label.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    labels.get(1..).map(|rest| rest.join("."))
}

/// A folder as a path prefix: its separators in any form (plain, JSON-escaped, percent-encoded,
/// either slash), a letter, digit or nothing before it, case-blind. In the modes that read
/// another device's or the server's text, never when `app/` follows (a library at `/data` must
/// leave Android's `/data/app/...` alone).
fn folder_regex(folder: &str, guard: bool) -> Option<Fancy> {
    let sep = r"(?:\\\\|\\/|\\|/|%2F|%5C)";
    let mut segments: Vec<String> = Vec::new();
    for (index, segment) in folder.split(['/', '\\']).enumerate() {
        if index == 0 || !segment.is_empty() {
            segments.push(regex::escape(segment));
        }
    }
    let body = segments.join(sep);
    let tail = if guard { "(?!app/)" } else { "" };
    fancy(&format!(r"(?i)(?<![A-Za-z0-9_.-]){body}{sep}{tail}"))
}

/// The path prefix patterns for the configured folders and, on the server, the generic folders.
/// A folder that is not usable, or whose pattern does not compile, is skipped.
fn build_folders(mode: Mode, folders: &[String], make: impl Fn(&str, bool) -> Option<Fancy>) -> Vec<Fancy> {
    let guard = mode != Mode::App;
    let mut out = Vec::new();
    for folder in folders.iter().filter_map(|raw| clean_folder(raw)) {
        if let Some(rule) = make(&folder, guard) {
            out.push(rule);
        }
    }
    if mode == Mode::Server {
        for folder in SERVER_FOLDERS {
            if let Some(rule) = make(folder, true) {
                out.push(rule);
            }
        }
    }
    out
}

/// A config's patterns, built once and shared.
struct Compiled {
    needles: Option<NeedleSet>,
    folders: Vec<Fancy>,
    headings: HashSet<String>,
    mode: Mode,
}

impl Compiled {
    fn build(config: &Config) -> Compiled {
        let needles = if config.mode == Mode::Upload {
            None
        } else {
            NeedleSet::build(&config.needles)
        };
        Compiled {
            needles,
            folders: build_folders(config.mode, &config.folders, folder_regex),
            headings: config.headings.iter().cloned().collect(),
            mode: config.mode,
        }
    }
}

#[derive(PartialEq, Eq)]
struct CacheKey {
    mode: Mode,
    needles: Vec<String>,
    folders: Vec<String>,
    headings: Vec<String>,
}

type CacheEntry = (CacheKey, Arc<Compiled>);

/// The last few configs' patterns, newest first.
static CACHE: LazyLock<Mutex<Vec<CacheEntry>>> = LazyLock::new(|| Mutex::new(Vec::new()));

const CACHE_SIZE: usize = 4;

fn compiled(config: &Config) -> Arc<Compiled> {
    let key = CacheKey {
        mode: config.mode,
        needles: config.needles.clone(),
        folders: config.folders.clone(),
        headings: config.headings.clone(),
    };
    {
        let mut cache = CACHE.lock();
        if let Some(index) = cache.iter().position(|(known, _)| *known == key) {
            let entry = cache.remove(index);
            let shared = Arc::clone(&entry.1);
            cache.insert(0, entry);
            return shared;
        }
    }
    let built = Arc::new(Compiled::build(config));
    let mut cache = CACHE.lock();
    cache.insert(0, (key, Arc::clone(&built)));
    cache.truncate(CACHE_SIZE);
    built
}

const QUOTE_OPENERS: &[char] = &[' ', '=', '(', '[', '{', ',', ':'];

/// The end of the quote opened at `open`: for `"` the next one with an even number of
/// backslashes before it; for `'` the last one on the line that is followed by the end, a space
/// or punctuation (so `Guns N' Roses` and `Brandon's Mix` leave no fragment).
fn quote_close(chars: &[char], open: usize, quote: char) -> Option<usize> {
    let mut found = None;
    for index in (open + 1)..chars.len() {
        if chars.get(index) != Some(&quote) {
            continue;
        }
        if quote == '"' {
            let mut backslashes = 0usize;
            let mut back = index;
            while back > open + 1 && chars.get(back - 1) == Some(&'\\') {
                backslashes += 1;
                back -= 1;
            }
            if backslashes.is_multiple_of(2) {
                return Some(index);
            }
        } else if chars
            .get(index + 1)
            .is_none_or(|next| next.is_whitespace() || is_punctuation(*next))
        {
            found = Some(index);
        }
    }
    found
}

/// Quoted text becomes `<text>`: a quote opens only at the start of the line or after a space,
/// `=`, `(`, `[`, `{`, `,` or `:`; one with no close takes the rest of the line.
fn strip_quotes(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::with_capacity(line.len());
    let mut index = 0usize;
    while let Some(&ch) = chars.get(index) {
        let previous = index.checked_sub(1).and_then(|back| chars.get(back)).copied();
        let opens = (ch == '"' || ch == '\'') && previous.is_none_or(|p| QUOTE_OPENERS.contains(&p));
        if !opens {
            out.push(ch);
            index += 1;
            continue;
        }
        out.push_str("<text>");
        index = quote_close(&chars, index, ch).map_or(chars.len(), |close| close + 1);
    }
    out
}

fn strip_query(line: &str) -> String {
    let Some(rule) = QUERY.as_ref() else {
        return line.to_string();
    };
    rule.replace_all(line, regex::NoExpand("?<query>")).into_owned()
}

#[cfg(test)]
#[allow(clippy::string_slice)]
#[path = "details_scrub_tests.rs"]
mod tests;
