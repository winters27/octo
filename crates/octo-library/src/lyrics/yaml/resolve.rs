//! Port of gopkg.in/yaml.v3 v3.0.1 `resolve.go`: short tags, plain scalar resolution and the
//! timestamp check (Go's `time.Parse` for yaml.v3's four layouts), plus Go's
//! `base64.StdEncoding.DecodeString` for `!!binary` values.

use std::sync::LazyLock;

use regex::Regex;

use crate::lyrics::go::{parse_float, parse_int, parse_uint};

pub(super) const NULL_TAG: &[u8] = b"!!null";
const BOOL_TAG: &[u8] = b"!!bool";
pub(super) const STR_TAG: &[u8] = b"!!str";
const INT_TAG: &[u8] = b"!!int";
const FLOAT_TAG: &[u8] = b"!!float";
const TIMESTAMP_TAG: &[u8] = b"!!timestamp";
pub(super) const SEQ_TAG: &[u8] = b"!!seq";
pub(super) const MAP_TAG: &[u8] = b"!!map";
pub(super) const BINARY_TAG: &[u8] = b"!!binary";
pub(super) const MERGE_TAG: &[u8] = b"!!merge";

/// Go's `longTagPrefix`.
const LONG_TAG_PREFIX: &[u8] = b"tag:yaml.org,2002:";

/// Go's `yamlStyleFloat`.
static YAML_STYLE_FLOAT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[-+]?(\.[0-9]+|[0-9]+(\.[0-9]*)?)([eE][-+]?[0-9]+)?$")
        .expect("the YAML float pattern compiles")
});

/// The value `resolve` gives: Go's `nil`, `bool`, `int`, `uint64`, `float64`, `string` and
/// `time.Time`, whose value the document never reads.
#[derive(Debug, PartialEq)]
pub(super) enum Resolved {
    Nil,
    Bool(bool),
    Int(i64),
    Uint(u64),
    Float(f64),
    Str(Vec<u8>),
    Time,
}

/// Go's `shortTag`.
pub(super) fn short_tag(tag: &[u8]) -> Vec<u8> {
    match tag.strip_prefix(LONG_TAG_PREFIX) {
        Some(rest) => [b"!!".as_slice(), rest].concat(),
        None => tag.to_vec(),
    }
}

/// Go's `resolvableTag`.
fn resolvable(tag: &[u8]) -> bool {
    [
        b"".as_slice(),
        STR_TAG,
        BOOL_TAG,
        INT_TAG,
        FLOAT_TAG,
        NULL_TAG,
        TIMESTAMP_TAG,
    ]
    .contains(&tag)
}

/// Go's `resolveTable`.
fn resolve_hint(first: u8) -> u8 {
    match first {
        b'+' | b'-' => b'S',
        b'0'..=b'9' => b'D',
        b'y' | b'Y' | b'n' | b'N' | b't' | b'T' | b'f' | b'F' | b'o' | b'O' | b'~' => b'M',
        b'.' => b'.',
        _ => 0,
    }
}

/// Go's `resolveMap`.
fn resolve_map(input: &[u8]) -> Option<(&'static [u8], Resolved)> {
    Some(match input {
        b"true" | b"True" | b"TRUE" => (BOOL_TAG, Resolved::Bool(true)),
        b"false" | b"False" | b"FALSE" => (BOOL_TAG, Resolved::Bool(false)),
        b"" | b"~" | b"null" | b"Null" | b"NULL" => (NULL_TAG, Resolved::Nil),
        b".nan" | b".NaN" | b".NAN" => (FLOAT_TAG, Resolved::Float(f64::NAN)),
        b".inf" | b".Inf" | b".INF" | b"+.inf" | b"+.Inf" | b"+.INF" => {
            (FLOAT_TAG, Resolved::Float(f64::INFINITY))
        }
        b"-.inf" | b"-.Inf" | b"-.INF" => (FLOAT_TAG, Resolved::Float(f64::NEG_INFINITY)),
        b"<<" => (MERGE_TAG, Resolved::Str(b"<<".to_vec())),
        _ => return None,
    })
}

/// Go's `resolve`, with its deferred tag check: an explicit resolvable tag must match what the
/// value resolves to, except that an integer is accepted as a `!!float`.
pub(super) fn resolve(tag: &[u8], input: &[u8]) -> Result<(Vec<u8>, Resolved), String> {
    let tag = short_tag(tag);
    if !resolvable(&tag) {
        return Ok((tag, Resolved::Str(input.to_vec())));
    }
    let (rtag, out) = resolve_untyped(&tag, input);
    if tag.is_empty() || tag == rtag || tag == STR_TAG || tag == BINARY_TAG {
        return Ok((rtag, out));
    }
    if tag == FLOAT_TAG
        && rtag == INT_TAG
        && let Resolved::Int(value) = out
    {
        return Ok((FLOAT_TAG.to_vec(), Resolved::Float(value as f64)));
    }
    Err(format!(
        "yaml: cannot decode {} `{}` as a {}",
        String::from_utf8_lossy(&rtag),
        String::from_utf8_lossy(input),
        String::from_utf8_lossy(&tag)
    ))
}

/// The body of Go's `resolve` before its deferred check.
fn resolve_untyped(tag: &[u8], input: &[u8]) -> (Vec<u8>, Resolved) {
    let hint = input.first().map_or(b'N', |&first| resolve_hint(first));
    if hint != 0 && tag != STR_TAG && tag != BINARY_TAG {
        if let Some((rtag, value)) = resolve_map(input) {
            return (rtag.to_vec(), value);
        }
        match hint {
            b'.' => {
                if let Ok(text) = std::str::from_utf8(input)
                    && let Some(value) = parse_float(text)
                {
                    return (FLOAT_TAG.to_vec(), Resolved::Float(value));
                }
            }
            b'D' | b'S' => {
                if (tag.is_empty() || tag == TIMESTAMP_TAG) && parse_timestamp(input) {
                    return (TIMESTAMP_TAG.to_vec(), Resolved::Time);
                }
                let plain: Vec<u8> = input.iter().copied().filter(|&c| c != b'_').collect();
                if let Ok(plain) = std::str::from_utf8(&plain)
                    && let Some(resolved) = resolve_number(plain)
                {
                    return resolved;
                }
            }
            _ => {}
        }
    }
    (STR_TAG.to_vec(), Resolved::Str(input.to_vec()))
}

/// The number forms of Go's `resolve` for a value with its underscores removed.
fn resolve_number(plain: &str) -> Option<(Vec<u8>, Resolved)> {
    let int = |value: i64| Some((INT_TAG.to_vec(), Resolved::Int(value)));
    let uint = |value: u64| Some((INT_TAG.to_vec(), Resolved::Uint(value)));
    if let Some(value) = parse_int(plain, 0) {
        return int(value);
    }
    if let Some(value) = parse_uint(plain, 0) {
        return uint(value);
    }
    if YAML_STYLE_FLOAT.is_match(plain)
        && let Some(value) = parse_float(plain)
    {
        return Some((FLOAT_TAG.to_vec(), Resolved::Float(value)));
    }
    for (prefix, negative, base) in [("0b", "-0b", 2), ("0o", "-0o", 8)] {
        if let Some(rest) = plain.strip_prefix(prefix) {
            if let Some(value) = parse_int(rest, base) {
                return int(value);
            }
            if let Some(value) = parse_uint(rest, base) {
                return uint(value);
            }
        } else if let Some(rest) = plain.strip_prefix(negative)
            && let Some(value) = parse_int(&format!("-{rest}"), base)
        {
            return int(value);
        }
    }
    None
}

/// yaml.v3's `allowedTimestampFormats`.
#[derive(Clone, Copy)]
enum TimestampLayout {
    /// `2006-1-2T15:4:5.999999999Z07:00`, with `T` or `t` between date and time.
    Zoned(u8),
    /// `2006-1-2 15:4:5.999999999`.
    Spaced,
    /// `2006-1-2`.
    DateOnly,
}

const TIMESTAMP_LAYOUTS: [TimestampLayout; 4] = [
    TimestampLayout::Zoned(b'T'),
    TimestampLayout::Zoned(b't'),
    TimestampLayout::Spaced,
    TimestampLayout::DateOnly,
];

/// Go's `parseTimestamp`: whether `time.Parse` takes the value with one of the layouts.
fn parse_timestamp(s: &[u8]) -> bool {
    let year_digits = s.iter().take_while(|c| c.is_ascii_digit()).count();
    if year_digits != 4 || s.get(4) != Some(&b'-') {
        return false;
    }
    TIMESTAMP_LAYOUTS
        .iter()
        .any(|&layout| parse_time(s, layout).is_some())
}

/// Go's `time.Parse(layout, s)` for one of yaml.v3's layouts, without building the time.
fn parse_time(s: &[u8], layout: TimestampLayout) -> Option<()> {
    let year = s
        .get(..4)?
        .iter()
        .fold(0_i64, |year, &c| year * 10 + i64::from(c - b'0'));
    let (month, rest) = number(literal(s.get(4..)?, b'-')?)?;
    if !(1..=12).contains(&month) {
        return None;
    }
    let (day, rest) = number(literal(rest, b'-')?)?;
    let rest = match layout {
        TimestampLayout::DateOnly => rest,
        TimestampLayout::Spaced => clock(spaces(rest)?)?,
        TimestampLayout::Zoned(separator) => zone(clock(literal(rest, separator)?)?)?,
    };
    (rest.is_empty() && day >= 1 && day <= days_in(month, year)).then_some(())
}

/// Go's `skip` for one literal layout byte.
fn literal(value: &[u8], expected: u8) -> Option<&[u8]> {
    value.strip_prefix(&[expected])
}

/// Go's `skip` for a layout space: the value needs a space unless it is empty, and every
/// leading space goes.
fn spaces(value: &[u8]) -> Option<&[u8]> {
    if value.first().is_some_and(|&c| c != b' ') {
        return None;
    }
    let count = value.iter().take_while(|&&c| c == b' ').count();
    value.get(count..)
}

/// Go's `getnum(value, false)`: one or two digits.
fn number(value: &[u8]) -> Option<(i64, &[u8])> {
    let first = value.first().filter(|c| c.is_ascii_digit())?;
    let first = i64::from(first - b'0');
    match value.get(1) {
        Some(second) if second.is_ascii_digit() => {
            Some((first * 10 + i64::from(second - b'0'), value.get(2..)?))
        }
        _ => Some((first, value.get(1..)?)),
    }
}

/// `15:4:5.999999999`: hour below 24, minute and second below 60, and an optional fraction
/// (a `.` or `,` and every digit after it).
fn clock(value: &[u8]) -> Option<&[u8]> {
    let (hour, rest) = number(value)?;
    let (minute, rest) = number(literal(rest, b':')?)?;
    let (second, rest) = number(literal(rest, b':')?)?;
    if hour >= 24 || minute >= 60 || second >= 60 {
        return None;
    }
    match rest {
        [b'.' | b',', digit, ..] if digit.is_ascii_digit() => {
            let digits = rest[1..].iter().take_while(|c| c.is_ascii_digit()).count();
            rest.get(1 + digits..)
        }
        _ => Some(rest),
    }
}

/// Go's `stdISO8601ColonTZ`: `Z`, or a sign, two hour digits, `:` and two minute digits, with
/// the hour at most 24 and the minute at most 60.
fn zone(value: &[u8]) -> Option<&[u8]> {
    if let Some(rest) = value.strip_prefix(b"Z") {
        return Some(rest);
    }
    let [sign, h1, h2, b':', m1, m2, rest @ ..] = value else {
        return None;
    };
    if ![h1, h2, m1, m2].iter().all(|c| c.is_ascii_digit()) || !matches!(sign, b'+' | b'-') {
        return None;
    }
    let hour = (h1 - b'0') * 10 + (h2 - b'0');
    let minute = (m1 - b'0') * 10 + (m2 - b'0');
    (hour <= 24 && minute <= 60).then_some(rest)
}

/// Go's `daysIn`.
fn days_in(month: i64, year: i64) -> i64 {
    match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Go's `base64.StdEncoding.DecodeString`: line breaks are dropped, the rest must be whole
/// four-character groups, and `=` may only pad the last group by one or two characters.
pub(super) fn base64_std_decode(input: &[u8]) -> Option<Vec<u8>> {
    let clean: Vec<u8> = input
        .iter()
        .copied()
        .filter(|&c| c != b'\r' && c != b'\n')
        .collect();
    if !clean.len().is_multiple_of(4) {
        return None;
    }
    let groups = clean.len() / 4;
    let mut out = Vec::with_capacity(groups * 3);
    for (index, group) in clean.as_chunks::<4>().0.iter().enumerate() {
        let padding = group.iter().rev().take_while(|&&c| c == b'=').count();
        if padding > 2 || (padding > 0 && index + 1 != groups) {
            return None;
        }
        let mut bits = 0_u32;
        for &c in &group[..4 - padding] {
            bits = (bits << 6) | u32::from(base64_value(c)?);
        }
        bits <<= 6 * padding;
        out.extend_from_slice(&bits.to_be_bytes()[1..4 - padding]);
    }
    Some(out)
}

/// Go's `StdEncoding` alphabet.
fn base64_value(c: u8) -> Option<u8> {
    match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}
