//! The signature of a server panic: which file panicked and what the message said, with every
//! detail that changes from one occurrence to the next folded away, so one bug is one group.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::string_slice
)]

use sha2::{Digest, Sha256};

const FOLDED: &str = "#";
const TEXT: &str = "<text>";

fn is_word(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

fn is_uuid_at(chars: &[char], start: usize) -> bool {
    const SHAPE: [usize; 5] = [8, 4, 4, 4, 12];
    let mut at = start;
    for (position, width) in SHAPE.iter().enumerate() {
        if position > 0 {
            if chars.get(at) != Some(&'-') {
                return false;
            }
            at += 1;
        }
        for _ in 0..*width {
            if !chars.get(at).is_some_and(char::is_ascii_hexdigit) {
                return false;
            }
            at += 1;
        }
    }
    let before_ok = start == 0 || chars.get(start - 1).is_none_or(|ch| !is_word(*ch));
    let after_ok = chars.get(at).is_none_or(|ch| !is_word(*ch));
    before_ok && after_ok
}

/// Every UUID shape (8-4-4-4-12 hex digits, set apart from other word characters) as `#`.
fn fold_uuids(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::with_capacity(line.len());
    let mut at = 0usize;
    while let Some(ch) = chars.get(at) {
        if is_uuid_at(&chars, at) {
            out.push_str(FOLDED);
            at += 36;
        } else {
            out.push(*ch);
            at += 1;
        }
    }
    out
}

/// The text from the first backtick to the last backtick on the line as `<text>`: an apostrophe
/// inside (`Don't`) never ends it. A line with one backtick keeps it.
fn fold_backticks(line: &str) -> String {
    let first = line.find('`');
    let last = line.rfind('`');
    match (first, last) {
        (Some(first), Some(last)) if last > first => {
            let head = line.get(..first).unwrap_or_default();
            let tail = line.get(last + 1..).unwrap_or_default();
            format!("{head}{TEXT}{tail}")
        }
        _ => line.to_string(),
    }
}

/// Quoted text as `<text>`: a double-quoted span, and a single-quoted span whose quotes are not
/// inside a word (so `Don't` is not a quote).
fn fold_quotes(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::with_capacity(line.len());
    let mut at = 0usize;
    while let Some(&ch) = chars.get(at) {
        let opens = match ch {
            '"' => true,
            '\'' => at == 0 || chars.get(at - 1).is_none_or(|before| !is_word(*before)),
            _ => false,
        };
        if opens {
            let close = chars
                .iter()
                .enumerate()
                .skip(at + 1)
                .find_map(|(index, candidate)| {
                    let closes = *candidate == ch
                        && (ch == '"' || chars.get(index + 1).is_none_or(|after| !is_word(*after)));
                    closes.then_some(index)
                });
            if let Some(close) = close {
                out.push_str(TEXT);
                at = close + 1;
                continue;
            }
        }
        out.push(ch);
        at += 1;
    }
    out
}

/// `0x` followed by hex digits, or 8 or more hex digits, as a whole word: `#`. Digit runs inside
/// any other word: `#`.
fn fold_numbers(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut word = String::new();
    let flush = |word: &mut String, out: &mut String| {
        if word.is_empty() {
            return;
        }
        let hex_prefixed = word
            .strip_prefix("0x")
            .or_else(|| word.strip_prefix("0X"))
            .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_hexdigit()));
        let long_hex = word.chars().count() >= 8 && word.chars().all(|c| c.is_ascii_hexdigit());
        if hex_prefixed || long_hex {
            out.push_str(FOLDED);
        } else {
            let mut in_digits = false;
            for ch in word.chars() {
                if ch.is_ascii_digit() {
                    if !in_digits {
                        out.push_str(FOLDED);
                    }
                    in_digits = true;
                } else {
                    in_digits = false;
                    out.push(ch);
                }
            }
        }
        word.clear();
    };
    for ch in line.chars() {
        if is_word(ch) {
            word.push(ch);
        } else {
            flush(&mut word, &mut out);
            out.push(ch);
        }
    }
    flush(&mut word, &mut out);
    out
}

/// The first line of a panic message with everything that varies folded, in this order: UUID
/// shapes, backtick spans, quoted text, then hex and digit runs.
pub fn fold_panic_message(message: &str) -> String {
    let first = message.split(['\n', '\r']).next().unwrap_or_default().trim();
    fold_numbers(&fold_quotes(&fold_backticks(&fold_uuids(first))))
}

fn crate_without_version(segment: &str) -> &str {
    let mut best = segment;
    for (index, ch) in segment.char_indices().rev() {
        if ch != '-' {
            continue;
        }
        let rest = segment.get(index + 1..).unwrap_or_default();
        if rest.starts_with(|c: char| c.is_ascii_digit()) && rest.contains('.') {
            best = segment.get(..index).unwrap_or(segment);
        }
    }
    best
}

/// The panic's file without what differs between machines and builds: forward slashes, no line
/// or column, a compiler path (`/rustc/<hash>/library/core/...`) cut to `library/core/...`, and
/// a cargo registry path cut to `<crate>/src/<file>.rs` with the version removed.
pub fn normalize_panic_file(file: &str) -> String {
    let slashed = file.trim().replace('\\', "/");
    let mut parts: Vec<&str> = slashed.split(':').collect();
    while parts.len() > 1
        && parts
            .last()
            .is_some_and(|last| !last.is_empty() && last.bytes().all(|b| b.is_ascii_digit()))
    {
        parts.pop();
    }
    let path = parts.join(":");
    let segments: Vec<&str> = path.split('/').collect();
    if let Some(position) = segments.iter().position(|segment| *segment == "rustc")
        && segments.get(position + 2).is_some()
    {
        return segments.get(position + 2..).unwrap_or_default().join("/");
    }
    if let Some(position) = segments.windows(2).position(|pair| pair == ["registry", "src"])
        && let Some(versioned) = segments.get(position + 3)
    {
        let mut kept: Vec<&str> = vec![crate_without_version(versioned)];
        kept.extend(segments.get(position + 4..).unwrap_or_default().iter().copied());
        return kept.join("/");
    }
    path
}

/// The signature of a server panic: the first 16 hex characters of SHA-256 over `server`,
/// `panic`, the normalized file and the folded first line of the message, joined by `\n`.
pub fn server_panic_signature(file: &str, message: &str) -> String {
    let lines = [
        "server".to_string(),
        "panic".to_string(),
        normalize_panic_file(file),
        fold_panic_message(message),
    ];
    let digest = Sha256::digest(lines.join("\n").as_bytes());
    hex::encode(digest).chars().take(16).collect()
}
