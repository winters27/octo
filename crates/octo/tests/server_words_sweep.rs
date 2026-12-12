//! T-R10f: no shown server string names the old place "Soulseek, Verify downloads", says "dry
//! run", or puts a raw `HTTP {` status in front of a person. Test-only files and items are left
//! out by the test-only rules of the Library actions guard; the allow list holds log-only lines,
//! internal texts and the shown strings still owed words, each with its reason.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

const LOG: &str = "log only";
const INTERNAL: &str = "internal: mapped to words before it is shown";

/// (file under `src`, the literal as written, how many times, why).
const ALLOWED: &[(&str, &str, usize, &str)] = &[
    (
        "services/apple/apple_catalog.rs",
        "Apple {} {} answered HTTP {}",
        1,
        LOG,
    ),
    (
        "services/library/library_action_executor.rs",
        "Library action {} by {} (DRY RUN): would {} {}",
        1,
        LOG,
    ),
    (
        "services/library/navidrome_playlist_api.rs",
        "Could not move track {position} of playlist {playlist_id}: HTTP {}",
        1,
        LOG,
    ),
    (
        "services/library/navidrome_playlist_api.rs",
        "Could not remove {} track(s) from playlist {playlist_id}: HTTP {}",
        1,
        LOG,
    ),
    (
        "services/library/navidrome_playlist_api.rs",
        "Could not add {} track(s) to playlist {playlist_id}: HTTP {}",
        1,
        LOG,
    ),
    (
        "services/library/navidrome_playlist_api.rs",
        "Could not create playlist '{name}': HTTP {}",
        1,
        LOG,
    ),
    (
        "services/library/navidrome_song_walk.rs",
        "HTTP {status} at start {start}, sorted by {sort}: {line}",
        1,
        LOG,
    ),
    (
        "services/library/navidrome_song_walk.rs",
        "Navidrome refused its song list at start {start}: HTTP {} {line}",
        1,
        LOG,
    ),
    (
        "services/lidarr/lidarr_client.rs",
        "Lidarr returned HTTP {status}: {}",
        1,
        INTERNAL,
    ),
    (
        "services/listen_brainz/listen_brainz_service.rs",
        "ListenBrainz rejected a {kind} for {username} with HTTP {}: {}",
        1,
        LOG,
    ),
    ("services/lyrics/kugou_lyrics_source.rs", "HTTP {}", 1, LOG),
    (
        "services/soulseek/soulseek_client.rs",
        "slskd auth failed: HTTP {}",
        1,
        LOG,
    ),
    (
        "services/soulseek/soulseek_client.rs",
        "slskd could not list {}'s folder {directory}: HTTP {}",
        1,
        LOG,
    ),
    (
        "services/soulseek/soulseek_client.rs",
        "slskd does not take batch downloads (HTTP {}); downloads go one at a time, the old way",
        1,
        LOG,
    ),
    (
        "services/soulseek/soulseek_client.rs",
        "slskd refused to cancel {filename}: HTTP {}",
        1,
        LOG,
    ),
    (
        "services/soulseek/soulseek_client.rs",
        "slskd refused to remove {filename}: HTTP {}",
        1,
        LOG,
    ),
    (
        "services/subsonic/navidrome_identity_service.rs",
        "Navidrome admin login failed: HTTP {}",
        1,
        LOG,
    ),
    (
        "services/validation/subsonic_startup_validator.rs",
        "HTTP {}",
        1,
        LOG,
    ),
    ("services/you_tube/you_tube_resolver.rs", "HTTP {}", 1, INTERNAL),
    (
        "services/you_tube/you_tube_resolver.rs",
        "shim /search HTTP {status} for '{query}'",
        1,
        LOG,
    ),
    (
        "services/you_tube/you_tube_resolver.rs",
        "shim ranked /search HTTP {} for '{query}'",
        1,
        LOG,
    ),
    (
        "services/you_tube/you_tube_resolver.rs",
        "shim /candidates HTTP {status} for '{query}'",
        1,
        LOG,
    ),
    (
        "services/you_tube/you_tube_resolver.rs",
        "shim /facts HTTP {status} for {video_id}",
        1,
        LOG,
    ),
    (
        "services/you_tube/you_tube_resolver.rs",
        "shim /loudness/set HTTP {status}",
        1,
        LOG,
    ),
    (
        "services/you_tube/you_tube_resolver.rs",
        "shim /stream HTTP {status} for {video_id}",
        1,
        LOG,
    ),
    (
        "services/you_tube/you_tube_resolver.rs",
        "shim fresh /facts HTTP {status} for {video_id}",
        1,
        LOG,
    ),
    (
        "services/you_tube/you_tube_resolver.rs",
        "shim fresh /stream HTTP {status} for {video_id}",
        1,
        LOG,
    ),
    (
        "services/you_tube/you_tube_resolver.rs",
        "shim /download HTTP {} for vid={video_id}",
        1,
        LOG,
    ),
];

/// The needles, and whether each ignores case.
const NEEDLES: [(&str, bool); 4] = [
    ("HTTP {", false),
    ("dry run", true),
    ("Soulseek, Verify downloads", false),
    ("under Soulseek, Verify", false),
];

static MOD_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*;").expect("a pattern"));
static PATH_ATTRIBUTE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^#\[\s*path\s*=\s*"([^"]+)"\s*\]"#).expect("a pattern"));

/// A file's code with comments and literals blanked (line breaks kept), and its string literals
/// as written, each with the byte where it starts.
struct Lexed {
    code: String,
    literals: Vec<(usize, String)>,
}

fn find(hay: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    if from > hay.len() {
        return None;
    }
    hay[from..]
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|at| at + from)
}

/// The bytes a UTF-8 character starting with `lead` takes.
fn char_width(lead: u8) -> usize {
    match lead {
        0..0x80 => 1,
        0x80..0xE0 => 2,
        0xE0..0xF0 => 3,
        _ => 4,
    }
}

fn lex(source: &str) -> Lexed {
    let s = source.as_bytes();
    let n = s.len();
    let mut code = s.to_vec();
    let mut literals = Vec::new();
    let blank = |code: &mut Vec<u8>, from: usize, to: usize| {
        for byte in &mut code[from..to.min(n)] {
            if *byte != b'\n' {
                *byte = b' ';
            }
        }
    };
    // Whether the byte before `at` belongs to an identifier.
    let after_identifier = |at: usize| at > 0 && (s[at - 1].is_ascii_alphanumeric() || s[at - 1] == b'_');
    let mut i = 0;
    while i < n {
        let c = s[i];
        let next = if i + 1 < n { s[i + 1] } else { 0 };
        if c == b'/' && next == b'/' {
            let end = find(s, i, b"\n").unwrap_or(n);
            blank(&mut code, i, end);
            i = end;
        } else if c == b'/' && next == b'*' {
            let mut depth = 0;
            let mut j = i;
            while j < n {
                if s[j..].starts_with(b"/*") {
                    depth += 1;
                    j += 2;
                } else if s[j..].starts_with(b"*/") {
                    depth -= 1;
                    j += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    j += 1;
                }
            }
            blank(&mut code, i, j);
            i = j;
        } else if (c == b'r' || (c == b'b' && next == b'r')) && !after_identifier(i) {
            let mut k = i + if c == b'b' { 2 } else { 1 };
            let mut hashes = 0;
            while k < n && s[k] == b'#' {
                hashes += 1;
                k += 1;
            }
            if k < n && s[k] == b'"' {
                let mut close = vec![b'"'];
                close.extend(std::iter::repeat_n(b'#', hashes));
                let end = find(s, k + 1, &close).expect("a closed raw string");
                literals.push((i, String::from_utf8_lossy(&s[k + 1..end]).into_owned()));
                blank(&mut code, i, end + close.len());
                i = end + close.len();
            } else {
                i += 1;
            }
        } else if c == b'"' || (c == b'b' && next == b'"' && !after_identifier(i)) {
            let start = i + if c == b'b' { 2 } else { 1 };
            let mut j = start;
            while s[j] != b'"' {
                j += if s[j] == b'\\' { 2 } else { 1 };
            }
            literals.push((i, String::from_utf8_lossy(&s[start..j]).into_owned()));
            blank(&mut code, i, j + 1);
            i = j + 1;
        } else if c == b'\'' {
            if next == b'\\' {
                let end = find(s, i + 3, b"'").expect("a closed character");
                blank(&mut code, i, end + 1);
                i = end + 1;
            } else if i + 1 < n && i + 1 + char_width(next) < n && s[i + 1 + char_width(next)] == b'\'' {
                let end = i + 1 + char_width(next);
                blank(&mut code, i, end + 1);
                i = end + 1;
            } else {
                // A lifetime or a label.
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    Lexed {
        code: String::from_utf8(code).expect("blanking keeps UTF-8"),
        literals,
    }
}

/// The parts of a comma list at its top level.
fn top_level_parts(list: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut depth = 0;
    let mut part = String::new();
    for c in list.chars() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            _ => {}
        }
        if c == ',' && depth == 0 {
            parts.push(std::mem::take(&mut part));
        } else {
            part.push(c);
        }
    }
    parts.push(part);
    parts
}

/// `#[cfg(test)]`, or `#[cfg(all(..., test, ...))]`.
fn is_test_cfg(attribute: &str) -> bool {
    let Some(inner) = attribute
        .trim()
        .strip_prefix("#[")
        .and_then(|a| a.strip_suffix(']'))
        .map(str::trim)
        .and_then(|a| a.strip_prefix("cfg"))
        .map(str::trim_start)
        .and_then(|a| a.strip_prefix('('))
        .map(str::trim_end)
        .and_then(|a| a.strip_suffix(')'))
        .map(str::trim)
    else {
        return false;
    };
    if inner == "test" {
        return true;
    }
    let Some(list) = inner
        .strip_prefix("all")
        .map(str::trim_start)
        .and_then(|a| a.strip_prefix('('))
        .and_then(|a| a.strip_suffix(')'))
    else {
        return false;
    };
    top_level_parts(list).iter().any(|part| part.trim() == "test")
}

fn normalize(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    parts.join("/")
}

/// The files a file's `mod name;` lines load, each with whether its line is test-only.
fn mounts(file: &str, source: &str, code: &str, files: &BTreeSet<String>) -> Vec<(bool, Vec<String>)> {
    let folder = file.rsplit_once('/').map_or("", |(folder, _)| folder);
    let name = file.rsplit('/').next().unwrap_or(file);
    let stem = name.strip_suffix(".rs").unwrap_or(name);
    let join = |rest: &str| normalize(&format!("{folder}/{rest}"));
    let source_lines: Vec<&str> = source.split('\n').collect();
    let mut out = Vec::new();
    for (index, line) in code.split('\n').enumerate() {
        let Some(found) = MOD_LINE.captures(line) else {
            continue;
        };
        let module = &found[1];
        let mut attributes = Vec::new();
        let mut k = index;
        while k > 0 && source_lines[k - 1].trim().starts_with("#[") {
            attributes.push(source_lines[k - 1].trim());
            k -= 1;
        }
        let test = attributes.iter().any(|a| is_test_cfg(a));
        let path = attributes
            .iter()
            .find_map(|a| PATH_ATTRIBUTE.captures(a).map(|c| c[1].to_string()));
        let mut candidates = match &path {
            Some(path) => vec![join(path)],
            None => vec![join(&format!("{module}.rs")), join(&format!("{module}/mod.rs"))],
        };
        if path.is_none() && !matches!(stem, "mod" | "lib" | "main") {
            candidates.push(join(&format!("{stem}/{module}.rs")));
            candidates.push(join(&format!("{stem}/{module}/mod.rs")));
        }
        candidates.retain(|candidate| files.contains(candidate));
        out.push((test, candidates));
    }
    out
}

/// The end of the `#[...]` that starts at `at`.
fn bracket_end(code: &[u8], at: usize) -> usize {
    let mut depth = 0;
    let mut j = at + 1;
    while j < code.len() {
        match code[j] {
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return j + 1;
                }
            }
            _ => {}
        }
        j += 1;
    }
    code.len()
}

/// The byte ranges of items under a test-only `cfg`.
fn test_cuts(code: &str) -> Vec<(usize, usize)> {
    let code = code.as_bytes();
    let mut cuts = Vec::new();
    let mut from = 0;
    while let Some(at) = find(code, from, b"#[") {
        from = at + 2;
        let end = bracket_end(code, at);
        if !is_test_cfg(&String::from_utf8_lossy(&code[at..end])) {
            continue;
        }
        let mut j = end;
        while j < code.len() && code[j] != b'{' && code[j] != b';' {
            j += 1;
        }
        if j >= code.len() {
            continue;
        }
        if code[j] == b';' {
            cuts.push((at, j + 1));
            continue;
        }
        let mut depth = 0;
        while j < code.len() {
            match code[j] {
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
            j += 1;
        }
        cuts.push((at, j + 1));
    }
    cuts
}

/// Every `.rs` file under `dir`, relative to `root`, with `/`.
fn rust_files(root: &Path, dir: &Path, out: &mut Vec<String>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .expect("a source folder")
        .map(|entry| entry.expect("an entry").path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            rust_files(root, &path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            let relative = path.strip_prefix(root).expect("under the root");
            let parts: Vec<String> = relative
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect();
            out.push(parts.join("/"));
        }
    }
}

/// The literals that hold a needle, outside test-only files and items, as (file, text) with
/// their counts, and one `file:line: text` line each for the failure message.
fn hits(sources: &BTreeMap<String, String>) -> (BTreeMap<(String, String), usize>, Vec<String>) {
    let files: BTreeSet<String> = sources.keys().cloned().collect();
    let lexed: BTreeMap<&String, Lexed> = sources.iter().map(|(file, text)| (file, lex(text))).collect();
    let mut test_only: BTreeSet<String> = files
        .iter()
        .filter(|file| {
            file.ends_with("_tests.rs") || file.split('/').rev().skip(1).any(|part| part == "tests")
        })
        .cloned()
        .collect();
    loop {
        let mut added = false;
        for file in &files {
            for (test, targets) in mounts(file, &sources[file], &lexed[file].code, &files) {
                if test || test_only.contains(file) {
                    for target in targets {
                        added |= test_only.insert(target);
                    }
                }
            }
        }
        if !added {
            break;
        }
    }
    let mut found = BTreeMap::new();
    let mut lines = Vec::new();
    for file in &files {
        if test_only.contains(file) {
            continue;
        }
        let cuts = test_cuts(&lexed[file].code);
        for (at, text) in &lexed[file].literals {
            if cuts.iter().any(|(from, to)| (*from..*to).contains(at)) {
                continue;
            }
            let lowered = text.to_lowercase();
            let hit = NEEDLES.iter().any(|(needle, any_case)| {
                if *any_case {
                    lowered.contains(needle)
                } else {
                    text.contains(needle)
                }
            });
            if hit {
                *found.entry((file.clone(), text.clone())).or_insert(0) += 1;
                let line = sources[file][..*at].matches('\n').count() + 1;
                lines.push(format!("{file}:{line}: {text}"));
            }
        }
    }
    (found, lines)
}

/// The sweep's rules on a made-up crate: comments, test modules, test-only files and
/// `cfg(all(test, ...))` items are skipped; a raw string, a character holding a quote and a
/// lifetime do not throw the reader off.
#[test]
fn the_sweep_skips_tests_and_comments_and_reads_every_string_kind() {
    let sources: BTreeMap<String, String> = [
        (
            "lib.rs",
            "mod shown;\n#[cfg(test)]\nmod checks;\n// \"HTTP {}\" in a comment\nfn f<'a>(x: &'a str) -> char { '\"' }\nconst A: &str = r#\"Dry run: a\"#;\n#[cfg(all(test, unix))]\nfn t() { let _ = \"HTTP {} in a test fn\"; }\n",
        ),
        ("shown.rs", "pub fn g() -> String { format!(\"HTTP {}\", 1) }\n"),
        ("checks.rs", "const B: &str = \"under Soulseek, Verify downloads\";\n"),
        ("thing_tests.rs", "const C: &str = \"dry run\";\n"),
    ]
    .into_iter()
    .map(|(file, text)| (file.to_string(), text.to_string()))
    .collect();

    let (found, _) = hits(&sources);

    let expected: BTreeMap<(String, String), usize> = [
        (("lib.rs".to_string(), "Dry run: a".to_string()), 1),
        (("shown.rs".to_string(), "HTTP {}".to_string()), 1),
    ]
    .into_iter()
    .collect();
    assert_eq!(found, expected);
}

/// T-R10f. Fails without the round's changes because "Dry run: would ..." and the old place
/// names are shown strings.
#[test]
fn no_shown_server_string_says_dry_run_an_old_place_or_a_raw_status() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&root, &root, &mut files);
    assert!(files.len() > 300, "the walk found the sources ({})", files.len());
    let sources: BTreeMap<String, String> = files
        .into_iter()
        .map(|file| {
            let text = std::fs::read_to_string(root.join(&file)).expect("a readable source");
            (file, text)
        })
        .collect();

    let (found, lines) = hits(&sources);

    let allowed: BTreeMap<(String, String), usize> = ALLOWED
        .iter()
        .map(|(file, text, count, _)| ((file.to_string(), text.to_string()), *count))
        .collect();
    let unlisted: Vec<String> = lines
        .iter()
        .filter(|line| {
            let (file, rest) = line.split_once(':').expect("file:line: text");
            let text = rest.split_once(": ").map_or("", |(_, text)| text);
            let key = (file.to_string(), text.to_string());
            allowed.get(&key) != found.get(&key)
        })
        .cloned()
        .collect();
    let stale: Vec<String> = allowed
        .iter()
        .filter(|(key, count)| found.get(*key) != Some(*count))
        .map(|((file, text), count)| format!("{file}: {text} (allowed {count})"))
        .collect();
    assert!(
        unlisted.is_empty() && stale.is_empty(),
        "shown strings to reword:\n{}\nallow list entries that no longer match:\n{}",
        unlisted.join("\n"),
        stale.join("\n")
    );
}
