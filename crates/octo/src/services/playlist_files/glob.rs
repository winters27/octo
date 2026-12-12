//! Navidrome's `PlaylistsPath`: a list of doublestar patterns (`*`, `**`, `?`, `[...]`, `{a,b}`)
//! matched against a folder's path relative to its library root (`.` for the root itself).
//! Patterns are split on the operating system's list separator (`:` on Linux), as Navidrome's
//! `filepath.ListSeparator` splits them. An empty setting matches every folder.

/// The list separator Navidrome splits `PlaylistsPath` on.
pub const LIST_SEPARATOR: char = if cfg!(windows) { ';' } else { ':' };

/// Whether a folder (relative to its library root, `/` between names, empty for the root) is one
/// `PlaylistsPath` lets the scan import playlists from.
pub fn folder_allowed(playlists_path: &str, folder: &str) -> bool {
    if playlists_path.is_empty() {
        return true;
    }
    let rel = if folder.is_empty() { "." } else { folder };
    playlists_path
        .split(LIST_SEPARATOR)
        .any(|pattern| matches(pattern, rel))
}

/// Whether every pattern of a `PlaylistsPath` value is well formed, the check Navidrome runs on
/// start (`validatePlaylistsPath`).
pub fn valid(playlists_path: &str) -> bool {
    playlists_path.split(LIST_SEPARATOR).all(|pattern| {
        expand(pattern).is_some_and(|alternatives| alternatives.iter().all(|alt| class_ok(alt)))
    })
}

/// doublestar's `Match`: `**` as a whole path segment spans any number of segments, `*` and `?`
/// never cross a `/`.
pub fn matches(pattern: &str, path: &str) -> bool {
    let Some(alternatives) = expand(pattern) else {
        return false;
    };
    alternatives.iter().any(|alt| {
        let pattern_parts: Vec<&str> = alt.split('/').collect();
        let path_parts: Vec<&str> = path.split('/').collect();
        segments_match(&pattern_parts, &path_parts)
    })
}

fn segments_match(pattern: &[&str], path: &[&str]) -> bool {
    match pattern.split_first() {
        None => path.is_empty(),
        Some((&"**", rest)) => (0..=path.len()).any(|skip| segments_match(rest, &path[skip..])),
        Some((first, rest)) => match path.split_first() {
            Some((name, path_rest)) => segment_match(first, name) && segments_match(rest, path_rest),
            None => false,
        },
    }
}

fn segment_match(pattern: &str, name: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let name: Vec<char> = name.chars().collect();
    chars_match(&pattern, &name)
}

fn chars_match(pattern: &[char], name: &[char]) -> bool {
    match pattern.first() {
        None => name.is_empty(),
        Some('*') => (0..=name.len()).any(|skip| chars_match(&pattern[1..], &name[skip..])),
        Some('?') => !name.is_empty() && chars_match(&pattern[1..], &name[1..]),
        Some('[') => match (class_end(pattern), name.first()) {
            (Some(end), Some(&c)) => {
                class_contains(&pattern[1..end], c) && chars_match(&pattern[end + 1..], &name[1..])
            }
            _ => false,
        },
        Some('\\') if pattern.len() > 1 => {
            name.first() == Some(&pattern[1]) && chars_match(&pattern[2..], &name[1..])
        }
        Some(&literal) => name.first() == Some(&literal) && chars_match(&pattern[1..], &name[1..]),
    }
}

/// The index of the `]` closing the class opened at index 0.
fn class_end(pattern: &[char]) -> Option<usize> {
    let mut at = 1;
    if matches!(pattern.get(at), Some('!' | '^')) {
        at += 1;
    }
    if pattern.get(at) == Some(&']') {
        at += 1;
    }
    while at < pattern.len() {
        match pattern[at] {
            ']' => return Some(at),
            '\\' => at += 2,
            _ => at += 1,
        }
    }
    None
}

fn class_contains(body: &[char], c: char) -> bool {
    let (negated, body) = match body.first() {
        Some('!' | '^') => (true, &body[1..]),
        _ => (false, body),
    };
    let mut found = false;
    let mut at = 0;
    while at < body.len() {
        let low = if body[at] == '\\' && at + 1 < body.len() {
            at += 1;
            body[at]
        } else {
            body[at]
        };
        if at + 2 < body.len() && body[at + 1] == '-' {
            let high = body[at + 2];
            if low <= c && c <= high {
                found = true;
            }
            at += 3;
        } else {
            if low == c {
                found = true;
            }
            at += 1;
        }
    }
    found != negated
}

fn class_ok(pattern: &str) -> bool {
    let chars: Vec<char> = pattern.chars().collect();
    let mut at = 0;
    while at < chars.len() {
        match chars[at] {
            '[' => match class_end(&chars[at..]) {
                Some(end) => at += end + 1,
                None => return false,
            },
            '\\' => at += 2,
            _ => at += 1,
        }
    }
    true
}

/// Expands `{a,b}` alternatives (nested ones too) into plain patterns; `None` when a brace is
/// never closed.
fn expand(pattern: &str) -> Option<Vec<String>> {
    let chars: Vec<char> = pattern.chars().collect();
    let Some(open) = find_unescaped(&chars, '{', 0) else {
        return Some(vec![pattern.to_string()]);
    };
    let mut depth = 0usize;
    let mut close = None;
    let mut commas = Vec::new();
    let mut at = open;
    while at < chars.len() {
        match chars[at] {
            '\\' => at += 1,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    close = Some(at);
                    break;
                }
            }
            ',' if depth == 1 => commas.push(at),
            _ => {}
        }
        at += 1;
    }
    let close = close?;
    let head: String = chars[..open].iter().collect();
    let tail: String = chars[close + 1..].iter().collect();
    let mut bounds = vec![open];
    bounds.extend(commas);
    bounds.push(close);
    let mut out = Vec::new();
    for pair in bounds.windows(2) {
        let middle: String = chars[pair[0] + 1..pair[1]].iter().collect();
        for expanded in expand(&format!("{head}{middle}{tail}"))? {
            out.push(expanded);
        }
    }
    Some(out)
}

fn find_unescaped(chars: &[char], wanted: char, from: usize) -> Option<usize> {
    let mut at = from;
    while at < chars.len() {
        if chars[at] == '\\' {
            at += 2;
            continue;
        }
        if chars[at] == wanted {
            return Some(at);
        }
        at += 1;
    }
    None
}

#[cfg(test)]
#[path = "glob_tests.rs"]
mod tests;
