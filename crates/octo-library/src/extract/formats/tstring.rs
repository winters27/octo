//! TagLib's `String` as Navidrome's build has it: UTF-16 code units, made from Latin-1, UTF-8
//! (invalid bytes replaced) or UTF-16, and turned into the UTF-8 bytes go-taglib hands over
//! without checking surrogates.

use std::cmp::Ordering;

/// One TagLib string: its UTF-16 code units.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct TStr(pub(crate) Vec<u16>);

/// The text encodings TagLib reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Enc {
    Latin1,
    /// UTF-16 with a byte-order mark.
    Utf16,
    Utf16Be,
    Utf8,
    Utf16Le,
}

const REPLACEMENT: [u8; 3] = [0xef, 0xbf, 0xbd];

fn is_trail(b: u8) -> bool {
    b & 0xc0 == 0x80
}

enum Utf8Step {
    Ok(usize),
    NotEnoughRoom,
    InvalidLead,
    Invalid,
}

/// utfcpp's `validate_next` at `at`.
fn validate_next(s: &[u8], at: usize) -> Utf8Step {
    let lead = s[at];
    let length = if lead < 0x80 {
        1
    } else if lead >> 5 == 0x6 {
        2
    } else if lead >> 4 == 0xe {
        3
    } else if lead >> 3 == 0x1e {
        4
    } else {
        return Utf8Step::InvalidLead;
    };
    let mut cp: u32 = match length {
        1 => u32::from(lead),
        2 => u32::from(lead & 0x1f),
        3 => u32::from(lead & 0x0f),
        _ => u32::from(lead & 0x07),
    };
    for i in 1..length {
        let Some(&b) = s.get(at + i) else {
            return Utf8Step::NotEnoughRoom;
        };
        if !is_trail(b) {
            return Utf8Step::Invalid;
        }
        cp = (cp << 6) | u32::from(b & 0x3f);
    }
    if cp > 0x10ffff || (0xd800..=0xdfff).contains(&cp) {
        return Utf8Step::Invalid;
    }
    let overlong = match length {
        2 => cp < 0x80,
        3 => cp < 0x800,
        4 => cp < 0x10000,
        _ => false,
    };
    if overlong {
        return Utf8Step::Invalid;
    }
    Utf8Step::Ok(length)
}

/// UTF-8 with each invalid sequence replaced by U+FFFD, as go-taglib's build of TagLib does.
fn sanitize_utf8(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    let mut at = 0;
    while at < s.len() {
        match validate_next(s, at) {
            Utf8Step::Ok(length) => {
                out.extend_from_slice(&s[at..at + length]);
                at += length;
            }
            Utf8Step::NotEnoughRoom => {
                out.extend_from_slice(&REPLACEMENT);
                at = s.len();
            }
            Utf8Step::InvalidLead => {
                out.extend_from_slice(&REPLACEMENT);
                at += 1;
            }
            Utf8Step::Invalid => {
                out.extend_from_slice(&REPLACEMENT);
                at += 1;
                while at < s.len() && is_trail(s[at]) {
                    at += 1;
                }
            }
        }
    }
    out
}

/// Valid UTF-8 to UTF-16 code units.
fn utf8_units(s: &[u8]) -> Vec<u16> {
    let text = std::str::from_utf8(s).expect("sanitized UTF-8");
    text.encode_utf16().collect()
}

impl TStr {
    pub(crate) fn new() -> TStr {
        TStr(Vec::new())
    }

    /// An ASCII literal.
    pub(crate) fn lit(text: &str) -> TStr {
        TStr(text.bytes().map(u16::from).collect())
    }

    /// `String(const char *, Latin1)` and `String(std::string, Latin1)`: each byte one unit.
    pub(crate) fn latin1(bytes: &[u8]) -> TStr {
        TStr(bytes.iter().map(|b| u16::from(*b)).collect())
    }

    /// `String(std::string, UTF8)`: invalid sequences become U+FFFD.
    pub(crate) fn utf8(bytes: &[u8]) -> TStr {
        if std::str::from_utf8(bytes).is_ok() {
            TStr(utf8_units(bytes))
        } else {
            TStr(utf8_units(&sanitize_utf8(bytes)))
        }
    }

    /// UTF-16 units from bytes; `None` for a `Utf16` string whose byte-order mark is missing
    /// or broken (TagLib leaves such a string empty).
    fn utf16_units(bytes: &[u8], enc: Enc) -> Vec<u16> {
        let count = bytes.len() / 2;
        let unit = |i: usize, big: bool| {
            let pair = [bytes[2 * i], bytes[2 * i + 1]];
            if big {
                u16::from_be_bytes(pair)
            } else {
                u16::from_le_bytes(pair)
            }
        };
        match enc {
            Enc::Utf16 => {
                if count < 1 {
                    return Vec::new();
                }
                let big = match (bytes[0], bytes[1]) {
                    (0xff, 0xfe) => false,
                    (0xfe, 0xff) => true,
                    _ => return Vec::new(),
                };
                (1..count).map(|i| unit(i, big)).collect()
            }
            Enc::Utf16Be => (0..count).map(|i| unit(i, true)).collect(),
            _ => (0..count).map(|i| unit(i, false)).collect(),
        }
    }

    /// `String(const ByteVector &, Type)`: the text up to its first NUL unit.
    pub(crate) fn from_bytes(bytes: &[u8], enc: Enc) -> TStr {
        if bytes.is_empty() {
            return TStr::new();
        }
        let mut units = match enc {
            Enc::Latin1 => bytes.iter().map(|b| u16::from(*b)).collect(),
            Enc::Utf8 => TStr::utf8(bytes).0,
            other => TStr::utf16_units(bytes, other),
        };
        if let Some(nul) = units.iter().position(|u| *u == 0) {
            units.truncate(nul);
        }
        TStr(units)
    }

    /// `String::number` and `std::to_string`.
    pub(crate) fn number(n: i64) -> TStr {
        TStr::lit(&n.to_string())
    }

    pub(crate) fn number_u(n: u64) -> TStr {
        TStr::lit(&n.to_string())
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    /// `+` and `append`.
    pub(crate) fn plus(&self, other: &TStr) -> TStr {
        let mut units = self.0.clone();
        units.extend_from_slice(&other.0);
        TStr(units)
    }

    pub(crate) fn plus_lit(&self, text: &str) -> TStr {
        self.plus(&TStr::lit(text))
    }

    pub(crate) fn push_str(&mut self, other: &TStr) {
        self.0.extend_from_slice(&other.0);
    }

    /// `upper`: ASCII letters only.
    pub(crate) fn upper(&self) -> TStr {
        TStr(
            self.0
                .iter()
                .map(|c| {
                    if (u16::from(b'a')..=u16::from(b'z')).contains(c) {
                        c - 32
                    } else {
                        *c
                    }
                })
                .collect(),
        )
    }

    /// Compares with an ASCII or Latin-1 literal (`operator==(const char *)`).
    pub(crate) fn eq_lit(&self, text: &str) -> bool {
        self.0.len() == text.len() && self.0.iter().zip(text.bytes()).all(|(a, b)| *a == u16::from(b))
    }

    /// `find(s, offset)`: the first unit index of `needle` at or after `offset`, or -1.
    pub(crate) fn find(&self, needle: &TStr, offset: usize) -> i32 {
        if offset > self.0.len() {
            return -1;
        }
        if needle.0.is_empty() {
            return offset as i32;
        }
        if needle.0.len() > self.0.len() {
            return -1;
        }
        (offset..=self.0.len() - needle.0.len())
            .find(|i| self.0[*i..*i + needle.0.len()] == needle.0[..])
            .map_or(-1, |i| i as i32)
    }

    /// `substr(position, n)`.
    pub(crate) fn substr(&self, position: usize, n: usize) -> TStr {
        let start = position.min(self.0.len());
        let end = start + n.min(self.0.len() - start);
        TStr(self.0[start..end].to_vec())
    }

    /// `split(separator)`.
    pub(crate) fn split(&self, separator: &TStr) -> Vec<TStr> {
        let mut list = Vec::new();
        let mut index = 0;
        loop {
            let sep = self.find(separator, index);
            if sep < 0 {
                list.push(self.substr(index, self.0.len().saturating_sub(index)));
                break;
            }
            let sep = sep as usize;
            list.push(self.substr(index, sep - index));
            index = sep + separator.0.len();
        }
        list
    }

    pub(crate) fn starts_with(&self, prefix: &TStr) -> bool {
        self.0.starts_with(&prefix.0)
    }

    /// `stripWhiteSpace`: tab, newline, form feed, carriage return and space off both ends.
    pub(crate) fn strip_white_space(&self) -> TStr {
        let white = |c: &u16| matches!(*c, 0x09 | 0x0a | 0x0c | 0x0d | 0x20);
        let Some(first) = self.0.iter().position(|c| !white(c)) else {
            return TStr::new();
        };
        let last = self
            .0
            .iter()
            .rposition(|c| !white(c))
            .expect("a unit that is not white");
        TStr(self.0[first..=last].to_vec())
    }

    /// `toInt(&ok)`: C's `wcstol` in base 10 on a 32-bit `long`, then TagLib's range check.
    pub(crate) fn to_int(&self) -> (i32, bool) {
        let (value, end, overflow) = wcstol(&self.0);
        let ok = !overflow
            && end > 0
            && end == self.0.len()
            && value > i64::from(i32::MIN)
            && value < i64::from(i32::MAX);
        (value as i32, ok)
    }

    /// `toInt()` without the check.
    pub(crate) fn to_int_value(&self) -> i32 {
        self.to_int().0
    }

    /// `data(Latin1)`: each unit's low byte.
    pub(crate) fn latin1_bytes(&self) -> Vec<u8> {
        self.0.iter().map(|c| *c as u8).collect()
    }

    /// `data(UTF8)` as go-taglib's build has it: surrogates are paired without checking.
    pub(crate) fn utf8_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.0.len() * 3);
        let mut i = 0;
        while i < self.0.len() {
            let mut cp = u32::from(self.0[i]);
            i += 1;
            if (0xd800..=0xdbff).contains(&cp) {
                if i == self.0.len() {
                    break;
                }
                let trail = u32::from(self.0[i]);
                i += 1;
                cp = (cp << 10)
                    .wrapping_add(trail)
                    .wrapping_add(0x10000u32.wrapping_sub(0xd800 << 10).wrapping_sub(0xdc00));
            }
            append_utf8(&mut out, cp);
        }
        out
    }

    /// The row go-taglib hands Navidrome for this string: its UTF-8 bytes up to the first NUL,
    /// read as Rust text with invalid bytes replaced.
    pub(crate) fn c_string(&self) -> String {
        let mut bytes = self.utf8_bytes();
        if let Some(nul) = bytes.iter().position(|b| *b == 0) {
            bytes.truncate(nul);
        }
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

/// utfcpp's unchecked `append`.
fn append_utf8(out: &mut Vec<u8>, cp: u32) {
    if cp < 0x80 {
        out.push(cp as u8);
    } else if cp < 0x800 {
        out.push(((cp >> 6) | 0xc0) as u8);
        out.push(((cp & 0x3f) | 0x80) as u8);
    } else if cp < 0x10000 {
        out.push(((cp >> 12) | 0xe0) as u8);
        out.push((((cp >> 6) & 0x3f) | 0x80) as u8);
        out.push(((cp & 0x3f) | 0x80) as u8);
    } else {
        out.push(((cp >> 18) | 0xf0) as u8);
        out.push((((cp >> 12) & 0x3f) | 0x80) as u8);
        out.push((((cp >> 6) & 0x3f) | 0x80) as u8);
        out.push(((cp & 0x3f) | 0x80) as u8);
    }
}

/// musl's `iswspace`.
fn is_wide_space(c: u16) -> bool {
    matches!(
        c,
        0x20 | 0x09
            | 0x0a
            | 0x0d
            | 0x0b
            | 0x0c
            | 0x85
            | 0x2000..=0x2006
            | 0x2008..=0x200a
            | 0x2028
            | 0x2029
            | 0x205f
            | 0x3000
    )
}

/// `wcstol(s, &end, 10)` with a 32-bit `long`: the value, the units it took (0 when none),
/// and whether it overflowed.
fn wcstol(s: &[u16]) -> (i64, usize, bool) {
    let mut i = 0;
    while i < s.len() && is_wide_space(s[i]) {
        i += 1;
    }
    let mut negative = false;
    if i < s.len() && (s[i] == u16::from(b'+') || s[i] == u16::from(b'-')) {
        negative = s[i] == u16::from(b'-');
        i += 1;
    }
    let digits_start = i;
    let mut value: i64 = 0;
    let mut overflow = false;
    while i < s.len() && (u16::from(b'0')..=u16::from(b'9')).contains(&s[i]) {
        let digit = i64::from(s[i] - u16::from(b'0'));
        if !overflow {
            value = value * 10 + digit;
            if value > i64::from(i32::MAX) + 1 {
                overflow = true;
            }
        }
        i += 1;
    }
    if i == digits_start {
        return (0, 0, false);
    }
    let signed = if negative { -value } else { value };
    if overflow || signed > i64::from(i32::MAX) || signed < i64::from(i32::MIN) {
        let clamped = if negative {
            i64::from(i32::MIN)
        } else {
            i64::from(i32::MAX)
        };
        return (clamped, i, true);
    }
    (signed, i, false)
}

impl PartialOrd<str> for TStr {
    fn partial_cmp(&self, other: &str) -> Option<Ordering> {
        Some(self.0.iter().copied().cmp(other.bytes().map(u16::from)))
    }
}

impl PartialEq<str> for TStr {
    fn eq(&self, other: &str) -> bool {
        self.eq_lit(other)
    }
}

/// `StringList::toString(separator)`.
pub(crate) fn join(list: &[TStr], separator: &str) -> TStr {
    let separator = TStr::lit(separator);
    let mut out = TStr::new();
    for (i, item) in list.iter().enumerate() {
        if i > 0 {
            out.push_str(&separator);
        }
        out.push_str(item);
    }
    out
}
