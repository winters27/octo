use std::fs;
use std::path::{Path, PathBuf};

const SCANNED_FILES: &[&str] = &[
    "octo/src/services/library/song_fix_service.rs",
    "octo/src/controllers/subsonic/song_fix.rs",
    "octo/src/services/library/bad_copy_registry.rs",
    "octo-subsonic/src/subsonic_response_builder/song_fix.rs",
    "octo-media/src/audio/vocal_detector.rs",
    "octo-media/src/audio/integrity.rs",
];

const BANNED_LOWER: &[&str] = &[
    "preview",
    "dry run",
    "quarantine",
    "slskd",
    "lossless",
    "colour",
    "favourite",
    "catalogue",
];

const BANNED_EXACT: &[&str] = &["HTTP {"];

fn crates_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates directory")
        .to_path_buf()
}

fn production_slice(source: &str) -> &str {
    match source.find("#[cfg(test)]") {
        Some(index) => &source[..index],
        None => source,
    }
}

fn extract_string_literals(source: &str) -> Vec<(usize, String)> {
    let bytes = source.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    let mut line = 1usize;

    while i < bytes.len() {
        let ch = bytes[i];
        if ch == b'\n' {
            line += 1;
            i += 1;
            continue;
        }
        if ch == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if ch == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            let mut depth = 1usize;
            while i + 1 < bytes.len() && depth > 0 {
                if bytes[i] == b'\n' {
                    line += 1;
                }
                if bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        if ch == b'\'' {
            if i + 2 < bytes.len() && bytes[i + 1] == b'\\' {
                let mut j = i + 2;
                while j < bytes.len() && bytes[j] != b'\'' && bytes[j] != b'\n' {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b'\'' {
                    i = j + 1;
                    continue;
                }
            } else if i + 2 < bytes.len() && bytes[i + 2] == b'\'' {
                i += 3;
                continue;
            }
            i += 1;
            continue;
        }
        if ch == b'r' {
            let mut j = i + 1;
            let mut hashes = 0usize;
            while j < bytes.len() && bytes[j] == b'#' {
                hashes += 1;
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'"' {
                let start_line = line;
                j += 1;
                let content_start = j;
                let mut found_end = None;
                while j < bytes.len() {
                    if bytes[j] == b'\n' {
                        line += 1;
                    }
                    if bytes[j] == b'"' {
                        let mut k = j + 1;
                        let mut matched = 0usize;
                        while matched < hashes && k < bytes.len() && bytes[k] == b'#' {
                            matched += 1;
                            k += 1;
                        }
                        if matched == hashes {
                            found_end = Some((j, k));
                            break;
                        }
                    }
                    j += 1;
                }
                if let Some((content_end, next_i)) = found_end {
                    let literal = source[content_start..content_end].to_string();
                    out.push((start_line, literal));
                    i = next_i;
                    continue;
                }
            }
        }
        if ch == b'"' {
            let start_line = line;
            let mut j = i + 1;
            let mut literal = String::new();
            while j < bytes.len() {
                let b = bytes[j];
                if b == b'\n' {
                    line += 1;
                }
                if b == b'\\' && j + 1 < bytes.len() {
                    let next = bytes[j + 1];
                    match next {
                        b'n' => literal.push('\n'),
                        b'r' => literal.push('\r'),
                        b't' => literal.push('\t'),
                        b'\\' => literal.push('\\'),
                        b'"' => literal.push('"'),
                        other => literal.push(other as char),
                    }
                    j += 2;
                    continue;
                }
                if b == b'"' {
                    j += 1;
                    break;
                }
                if let Some(c) = source[j..].chars().next() {
                    literal.push(c);
                    j += c.len_utf8();
                } else {
                    break;
                }
            }
            out.push((start_line, literal));
            i = j;
            continue;
        }
        i += 1;
    }

    out
}

fn scan_source(rel_path: &str, source: &str) -> Vec<String> {
    let mut violations = Vec::new();
    for (idx, line_text) in source.lines().enumerate() {
        if line_text.contains('\u{2014}') || line_text.contains('\u{2013}') {
            violations.push(format!(
                "{rel_path}:{}: contains em or en dash",
                idx + 1
            ));
        }
    }
    let prod = production_slice(source);
    for (line_no, literal) in extract_string_literals(prod) {
        let lower = literal.to_ascii_lowercase();
        for banned in BANNED_LOWER {
            if lower.contains(banned) {
                violations.push(format!(
                    "{rel_path}:{line_no}: string literal {:?} contains banned word {:?}",
                    literal, banned
                ));
            }
        }
        for banned in BANNED_EXACT {
            if literal.contains(banned) {
                violations.push(format!(
                    "{rel_path}:{line_no}: string literal {:?} contains banned phrase {:?}",
                    literal, banned
                ));
            }
        }
    }
    violations
}

#[test]
fn song_fix_words_sweep() {
    let root = crates_dir();
    let mut violations = Vec::new();
    for rel in SCANNED_FILES {
        let full = root.join(rel);
        let source = fs::read_to_string(&full)
            .unwrap_or_else(|err| panic!("failed to read {}: {err}", full.display()));
        violations.extend(scan_source(rel, &source));
    }
    assert!(
        violations.is_empty(),
        "banned user-facing wording found:\n{}",
        violations.join("\n")
    );
}

#[test]
fn sweep_detects_banned_terms_and_dashes() {
    let bad = format!(
        "const A: &str = \"{};\";\nconst B: &str = r#\"{}\"#;\nconst C: &str = \"{}\";\nconst D: &str = \"{}\";\n",
        "Check preview now",
        "Moved to quarantine",
        "Status HTTP {code}",
        "favourite colour \u{2014} nice"
    );
    let hits = scan_source("virtual.rs", &bad);
    assert!(hits.iter().any(|h| h.contains("preview")), "{hits:?}");
    assert!(hits.iter().any(|h| h.contains("quarantine")), "{hits:?}");
    assert!(hits.iter().any(|h| h.contains("HTTP {")), "{hits:?}");
    assert!(hits.iter().any(|h| h.contains("favourite")), "{hits:?}");
    assert!(hits.iter().any(|h| h.contains("colour")), "{hits:?}");
    assert!(hits.iter().any(|h| h.contains("em or en dash")), "{hits:?}");
}
