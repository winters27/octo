//! Navidrome's text helpers: deluan/sanitize's `Accents` and the sort fields of `utils/str`, Go's
//! `strconv` number parsing, the date and UUID checks of `model/metadata`, and x/text's
//! `cases.Title`.

use unicode_general_category::{GeneralCategory, get_general_category};

use crate::ids::{clear, go_lower};

/// deluan/sanitize's `transliterations` (85 letters).
fn transliteration(c: char) -> Option<&'static str> {
    Some(match c {
        'À' | 'Á' | 'Â' | 'Ã' | 'Ä' | 'Å' | 'Ă' => "A",
        'Æ' => "AE",
        'Ç' => "C",
        'È' | 'É' | 'Ê' | 'Ë' => "E",
        'Ì' | 'Í' | 'Î' | 'Ï' => "I",
        'Ð' => "D",
        'Ł' => "L",
        'Ñ' => "N",
        'Ò' | 'Ó' | 'Ô' | 'Õ' | 'Ö' | 'Ø' => "O",
        'Œ' => "OE",
        'Ř' => "R",
        'Ś' | 'Ș' | 'Ş' | 'Š' => "S",
        'Ț' => "T",
        'Ù' | 'Ú' | 'Ü' | 'Û' => "U",
        'Ý' => "Y",
        'Þ' => "TH",
        'ẞ' => "SS",
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ă' => "a",
        'æ' => "ae",
        'ç' => "c",
        'è' | 'é' | 'ê' | 'ë' => "e",
        'ì' | 'í' | 'î' | 'ï' => "i",
        'ð' => "d",
        'ł' => "l",
        'ñ' | 'ń' => "n",
        'ò' | 'ó' | 'ô' | 'õ' | 'ō' | 'ö' | 'ø' => "o",
        'œ' => "oe",
        'ř' => "r",
        'ś' | 'ș' | 'ş' | 'š' => "s",
        'ț' => "t",
        'ù' | 'ú' | 'û' | 'ū' | 'ü' => "u",
        'ý' | 'ÿ' => "y",
        'ż' => "z",
        'þ' => "th",
        'ß' => "ss",
        _ => return None,
    })
}

/// deluan/sanitize's `Accents`.
pub(super) fn accents(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match transliteration(c) {
            Some(ascii) => out.push_str(ascii),
            None => out.push(c),
        }
    }
    out
}

/// Navidrome's `SanitizeFieldForSorting`.
pub(super) fn for_sorting(value: &str) -> String {
    clear(&go_lower(accents(value).trim()))
}

/// Navidrome's `SanitizeFieldForSortingNoArticle` under `IgnoredArticles`.
pub(super) fn for_sorting_no_article(value: &str, ignored_articles: &str) -> String {
    let value = accents(value);
    clear(&go_lower(remove_article(value.trim(), ignored_articles).trim()))
}

/// Navidrome's `RemoveArticle`: the first article (split on single spaces) the name starts with,
/// followed by a space, taken off.
pub(super) fn remove_article<'a>(name: &'a str, ignored_articles: &str) -> &'a str {
    for article in ignored_articles.split(' ') {
        if let Some(rest) = name.strip_prefix(&format!("{article} ")) {
            return rest;
        }
    }
    name
}

/// x/text's `cases.Title(language.Und)`: a cased letter starting a word takes its title case,
/// the rest of the word lower case. Words break as x/text's approximation of Unicode word
/// breaking does: letters, digits, marks, format and connector characters join a word, one
/// mid-word punctuation mark (`'`, `.`, `:`, `·`, `’` and their kin) between them does too, and
/// anything else breaks it. Two marks in a row break it.
pub(super) fn title_case(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut mid_word = false;
    for (at, &c) in chars.iter().enumerate() {
        let was_mid = is_mid(c);
        if is_cased(c) {
            if mid_word {
                push_lower(&mut out, c, &chars[at + 1..]);
            } else {
                push_title(&mut out, c);
                mid_word = true;
            }
        } else {
            out.push(c);
            if is_title_break(c) {
                mid_word = false;
            }
        }
        if was_mid && chars.get(at + 1).is_some_and(|next| is_mid(*next)) {
            mid_word = false;
        }
    }
    out
}

fn is_cased(c: char) -> bool {
    c.is_lowercase() || c.is_uppercase() || get_general_category(c) == GeneralCategory::TitlecaseLetter
}

/// Word-break classes MidLetter, MidNumLet and Single_Quote.
fn is_mid(c: char) -> bool {
    matches!(
        c,
        '\'' | '.'
            | ':'
            | '\u{b7}'
            | '\u{387}'
            | '\u{55f}'
            | '\u{5f4}'
            | '\u{2018}'
            | '\u{2019}'
            | '\u{2024}'
            | '\u{2027}'
            | '\u{fe13}'
            | '\u{fe52}'
            | '\u{fe55}'
            | '\u{ff07}'
            | '\u{ff0e}'
            | '\u{ff1a}'
    )
}

/// Ideographs, Hiragana and Katakana, which word breaking keeps out of words.
fn is_ideographic(c: char) -> bool {
    matches!(
        c,
        '\u{3040}'..='\u{30ff}'
            | '\u{3400}'..='\u{4dbf}'
            | '\u{4e00}'..='\u{9fff}'
            | '\u{f900}'..='\u{faff}'
            | '\u{ff66}'..='\u{ff9f}'
            | '\u{20000}'..='\u{3ffff}'
    )
}

fn is_title_break(c: char) -> bool {
    if is_mid(c) {
        return false;
    }
    if c.is_alphabetic() {
        return is_ideographic(c);
    }
    !matches!(
        get_general_category(c),
        GeneralCategory::DecimalNumber
            | GeneralCategory::NonspacingMark
            | GeneralCategory::EnclosingMark
            | GeneralCategory::SpacingMark
            | GeneralCategory::Format
            | GeneralCategory::ConnectorPunctuation
    )
}

fn is_case_ignorable(c: char) -> bool {
    is_mid(c)
        || matches!(
            get_general_category(c),
            GeneralCategory::NonspacingMark
                | GeneralCategory::EnclosingMark
                | GeneralCategory::Format
                | GeneralCategory::ModifierLetter
                | GeneralCategory::ModifierSymbol
        )
}

/// Title cases that differ from the upper case.
fn title_special(c: char) -> Option<&'static str> {
    Some(match c {
        'ß' => "Ss",
        '\u{1c4}' | '\u{1c5}' | '\u{1c6}' => "\u{1c5}",
        '\u{1c7}' | '\u{1c8}' | '\u{1c9}' => "\u{1c8}",
        '\u{1ca}' | '\u{1cb}' | '\u{1cc}' => "\u{1cb}",
        '\u{1f1}' | '\u{1f2}' | '\u{1f3}' => "\u{1f2}",
        '\u{587}' => "\u{535}\u{582}",
        '\u{fb00}' => "Ff",
        '\u{fb01}' => "Fi",
        '\u{fb02}' => "Fl",
        '\u{fb03}' => "Ffi",
        '\u{fb04}' => "Ffl",
        '\u{fb05}' | '\u{fb06}' => "St",
        '\u{fb13}' => "\u{544}\u{576}",
        '\u{fb14}' => "\u{544}\u{565}",
        '\u{fb15}' => "\u{544}\u{56b}",
        '\u{fb16}' => "\u{54e}\u{576}",
        '\u{fb17}' => "\u{544}\u{56d}",
        _ => return None,
    })
}

fn push_title(out: &mut String, c: char) {
    match title_special(c) {
        Some(title) => out.push_str(title),
        None => out.extend(c.to_uppercase()),
    }
}

/// Lower case, with a capital sigma that ends its word as the final form.
fn push_lower(out: &mut String, c: char, rest: &[char]) {
    let ends_word = rest
        .iter()
        .find(|next| !is_case_ignorable(**next))
        .is_none_or(|next| !is_cased(*next));
    if c == '\u{3a3}' && ends_word {
        out.push('\u{3c2}');
    } else {
        out.extend(c.to_lowercase());
    }
}

/// Go's `strconv.ParseFloat(text, 64)`: `None` where it returns an error, a range error
/// included. Infinities and NaN in Go's spellings are values.
pub(super) fn go_parse_float(text: &str) -> Option<f64> {
    if let Some(special) = go_special_float(text) {
        return Some(special);
    }
    let bytes = text.as_bytes();
    let (negative, mut at) = match bytes.first() {
        Some(b'-') => (true, 1),
        Some(b'+') => (false, 1),
        _ => (false, 0),
    };
    let hex = bytes.len() > at + 2 && bytes[at] == b'0' && bytes[at + 1].eq_ignore_ascii_case(&b'x');
    if hex {
        at += 2;
    }
    let mut mantissa = String::new();
    let (mut saw_dot, mut saw_digits, mut underscores) = (false, false, false);
    while let Some(&c) = bytes.get(at) {
        if c == b'_' {
            underscores = true;
        } else if c == b'.' {
            if saw_dot {
                break;
            }
            saw_dot = true;
            mantissa.push('.');
        } else if c.is_ascii_digit() || (hex && c.is_ascii_hexdigit()) {
            saw_digits = true;
            mantissa.push(char::from(c));
        } else {
            break;
        }
        at += 1;
    }
    if !saw_digits {
        return None;
    }
    let exponent_mark = if hex { b'p' } else { b'e' };
    let mut exponent = String::new();
    if bytes
        .get(at)
        .is_some_and(|c| c.eq_ignore_ascii_case(&exponent_mark))
    {
        at += 1;
        if let Some(&sign @ (b'+' | b'-')) = bytes.get(at) {
            exponent.push(char::from(sign));
            at += 1;
        }
        let mut digits = false;
        while let Some(&c) = bytes.get(at) {
            if c == b'_' {
                underscores = true;
            } else if c.is_ascii_digit() {
                digits = true;
                exponent.push(char::from(c));
            } else {
                break;
            }
            at += 1;
        }
        if !digits {
            return None;
        }
    } else if hex {
        return None;
    }
    if at != bytes.len() || (underscores && !underscore_ok(bytes)) {
        return None;
    }
    let magnitude = if hex {
        hex_float(&mantissa, &exponent)?
    } else if exponent.is_empty() {
        mantissa.parse::<f64>().ok()?
    } else {
        format!("{mantissa}e{exponent}").parse::<f64>().ok()?
    };
    if magnitude.is_infinite() {
        return None;
    }
    Some(if negative { -magnitude } else { magnitude })
}

/// Go's `special`: `inf`, `infinity` (signed or not) and `nan` (unsigned), any case, whole.
fn go_special_float(text: &str) -> Option<f64> {
    let bytes = text.as_bytes();
    let (sign, rest) = match bytes.first()? {
        b'+' => (1.0, &bytes[1..]),
        b'-' => (-1.0, &bytes[1..]),
        _ => (1.0, bytes),
    };
    let common = rest
        .iter()
        .zip(b"infinity")
        .take_while(|(a, b)| a.eq_ignore_ascii_case(b))
        .count();
    let matched = if 3 < common && common < 8 { 3 } else { common };
    if (matched == 3 || matched == 8) && matched == rest.len() {
        return Some(sign * f64::INFINITY);
    }
    if rest.len() == bytes.len() && bytes.eq_ignore_ascii_case(b"nan") {
        return Some(f64::NAN);
    }
    None
}

/// Go's `underscoreOK`: underscores only between digits, or between a base prefix and a digit.
fn underscore_ok(bytes: &[u8]) -> bool {
    let body = match bytes.first() {
        Some(b'-' | b'+') => &bytes[1..],
        _ => bytes,
    };
    let mut saw = b'^';
    let mut at = 0;
    let mut hex = false;
    if body.len() >= 2 && body[0] == b'0' && matches!(body[1] | 0x20, b'b' | b'o' | b'x') {
        at = 2;
        saw = b'0';
        hex = (body[1] | 0x20) == b'x';
    }
    while let Some(&c) = body.get(at) {
        at += 1;
        if c.is_ascii_digit() || (hex && c.is_ascii_hexdigit()) {
            saw = b'0';
            continue;
        }
        if c == b'_' {
            if saw != b'0' {
                return false;
            }
            saw = b'_';
            continue;
        }
        if saw == b'_' {
            return false;
        }
        saw = b'!';
    }
    saw != b'_'
}

/// A hexadecimal mantissa scaled by a power of two, in `f64` arithmetic.
fn hex_float(mantissa: &str, exponent: &str) -> Option<f64> {
    let mut value = 0f64;
    let mut scale: i64 = 0;
    let mut after_dot = false;
    for c in mantissa.chars() {
        if c == '.' {
            after_dot = true;
            continue;
        }
        value = value * 16.0 + f64::from(c.to_digit(16)?);
        if after_dot {
            scale -= 4;
        }
    }
    let exp: i64 = exponent.parse().unwrap_or(if exponent.starts_with('-') {
        i64::MIN / 2
    } else {
        i64::MAX / 2
    });
    let power = exp.saturating_add(scale).clamp(-2200, 2200);
    let power = i32::try_from(power).ok()?;
    Some(value * 2f64.powi(power))
}

/// Navidrome's `nullableFloat`: a finite float, else `None`.
pub(super) fn nullable_float(text: &str) -> Option<f64> {
    go_parse_float(text).filter(|value| value.is_finite())
}

/// Go's `strconv.Atoi` on a 64-bit build.
pub(super) fn go_atoi(text: &str) -> Option<i64> {
    text.parse().ok()
}

/// Navidrome's `tagNumber`: a 32-bit number that is not negative, else 0.
pub(super) fn tag_number(text: &str) -> i64 {
    text.parse::<i32>()
        .ok()
        .filter(|value| *value >= 0)
        .map_or(0, i64::from)
}

/// Navidrome's `Date.Year`: the number in the first four bytes, 0 when there is none.
pub(super) fn date_year(date: &str) -> i64 {
    date.get(..4)
        .and_then(|year| year.parse::<i64>().ok())
        .unwrap_or(0)
}

/// Navidrome's `parseDate`: the first year in the value, or the value cut to 10 bytes when that
/// is a whole `YYYY-MM-DD` or `YYYY-MM` date.
pub(super) fn parse_date(value: &str) -> String {
    let bytes = value.as_bytes();
    if bytes.len() < 4 {
        return String::new();
    }
    let Some(year) = (0..=bytes.len() - 4)
        .find(|at| matches!(bytes[*at], b'1' | b'2') && bytes[at + 1..at + 4].iter().all(u8::is_ascii_digit))
    else {
        return String::new();
    };
    let year = String::from_utf8_lossy(&bytes[year..year + 4]).into_owned();
    if bytes.len() < 5 {
        return year;
    }
    let head = &bytes[..bytes.len().min(10)];
    if go_date_ok(head) {
        return String::from_utf8_lossy(head).into_owned();
    }
    year
}

/// Go's `time.Parse` with layout `2006-01-02`, then `2006-01`.
fn go_date_ok(head: &[u8]) -> bool {
    let number = |range: std::ops::Range<usize>| -> Option<u32> {
        let digits = head.get(range)?;
        if !digits.iter().all(u8::is_ascii_digit) {
            return None;
        }
        Some(
            digits
                .iter()
                .fold(0, |sum, digit| sum * 10 + u32::from(digit - b'0')),
        )
    };
    let (Some(year), Some(month)) = (number(0..4), number(5..7)) else {
        return false;
    };
    if head[4] != b'-' || !(1..=12).contains(&month) {
        return false;
    }
    match head.len() {
        7 => true,
        10 => head[7] == b'-' && number(8..10).is_some_and(|day| (1..=days_in(month, year)).contains(&day)),
        _ => false,
    }
}

fn days_in(month: u32, year: u32) -> u32 {
    match month {
        2 if year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400)) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// google/uuid's `Parse` then `String`: a UUID in any accepted spelling, in its canonical form.
pub(super) fn parse_uuid(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut uuid = [0u8; 16];
    match bytes.len() {
        32 => {
            for (at, byte) in uuid.iter_mut().enumerate() {
                *byte = hex_pair(bytes[at * 2], bytes[at * 2 + 1])?;
            }
        }
        36 | 38 | 45 => {
            let body = match bytes.len() {
                45 if bytes[..9].eq_ignore_ascii_case(b"urn:uuid:") => &bytes[9..],
                45 => return None,
                38 => &bytes[1..],
                _ => bytes,
            };
            if body[8] != b'-' || body[13] != b'-' || body[18] != b'-' || body[23] != b'-' {
                return None;
            }
            let starts = [0, 2, 4, 6, 9, 11, 14, 16, 19, 21, 24, 26, 28, 30, 32, 34];
            for (byte, start) in uuid.iter_mut().zip(starts) {
                *byte = hex_pair(body[start], body[start + 1])?;
            }
        }
        _ => return None,
    }
    let hex: String = uuid.iter().map(|b| format!("{b:02x}")).collect();
    Some(format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
}

fn hex_pair(high: u8, low: u8) -> Option<u8> {
    let digit = |c: u8| char::from(c).to_digit(16);
    u8::try_from(digit(high)? * 16 + digit(low)?).ok()
}
