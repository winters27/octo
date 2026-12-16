//! The saving path keeps its gates. The two waits and the two saves checks stay the first thing
//! their functions do, and every call that moves, copies or links a file in the services that
//! save songs found online sits in a function this test names: a new one fails until someone
//! looks at whether it needs the saves check and adds it. Test-only files and items are left out
//! by the outside switch guard's rules, except that only a `cfg(test)` on an item cuts code, so
//! a test-only field or statement never hides the function after it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

static MOD_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*;").expect("a pattern"));
static PATH_ATTRIBUTE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^#\[\s*path\s*=\s*"([^"]+)"\s*\]"#).expect("a pattern"));

/// A file's code with comments and literals blanked (line breaks kept).
struct Lexed {
    code: String,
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

static MOVE_CALL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:\bfs::(?:rename|copy|hard_link)|\bgated_fs::(?:rename|copy|copy_atomic|copy_for_edit|hard_link|commit_rename|commit_hard_link|persist|write_atomic|undo_move|unrooted_rename(?:_async)?|unrooted_copy)|\bsymlink(?:_file|_dir)?|\bmove_file|\bcopy_file|\bmove_new)\s*\(",
    )
    .expect("a pattern")
});
static FN_ITEM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bfn\s+([A-Za-z_][A-Za-z0-9_]*)").expect("a pattern"));
static ITEM_HEAD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\s*(?:#\[[^\]]*\]\s*)*(?:pub(?:\s*\([^)]*\))?\s+)?(?:(?:async|unsafe|extern)\s+)*(?:fn|mod|impl|struct|enum|trait|type|use|static|const)\b",
    )
    .expect("a pattern")
});

const FOLDERS: [&str; 7] = [
    "services/common/",
    "services/lidarr/",
    "services/soulseek/",
    "services/family/",
    "services/imports/",
    "services/prefetch/",
    "services/you_tube/",
];

const SAVES_CHECK: &str = "if !self.settings.current().subsonic.outside_music.saves_outside() {";
const LIDARR_WAIT: &str = "if origin != AcquisitionOrigin::Replacement && !until_saves(";
const DOWNLOAD_WAIT: &str = "let mut point_one = Some(point_one); if !options.prefetch { if outside_saves(&self.settings.current()).is_err() { point_one = None; } if !until_saves(";

const FIRST: [(&str, &str, &str); 6] = [
    (
        "services/common/base_download_service/mod.rs",
        "download_song_internal",
        DOWNLOAD_WAIT,
    ),
    (
        "services/common/base_download_service/mod.rs",
        "walk_album_once",
        "if !until_saves(",
    ),
    (
        "services/lidarr/lidarr_heart_acquisition_service.rs",
        "acquire_track",
        LIDARR_WAIT,
    ),
    (
        "services/lidarr/lidarr_heart_acquisition_service.rs",
        "acquire_album",
        LIDARR_WAIT,
    ),
    (
        "services/common/base_download_service/placement.rs",
        "place_held_file_unlocked",
        SAVES_CHECK,
    ),
    (
        "services/lidarr/lidarr_hold_folder.rs",
        "settle_told",
        SAVES_CHECK,
    ),
];

const MOVERS: [(&str, &str); 43] = [
    (
        "services/common/base_download_service/placement.rs",
        "claim_and_rename_gated",
    ),
    (
        "services/common/base_download_service/placement.rs",
        "copy_into_place_gated",
    ),
    (
        "services/common/base_download_service/placement.rs",
        "copy_new_with_pass",
    ),
    ("services/common/base_download_service/placement.rs", "link_gated"),
    (
        "services/common/base_download_service/placement.rs",
        "move_unrecorded_with_access",
    ),
    (
        "services/common/base_download_service/placement.rs",
        "name_the_only_copy_gated",
    ),
    (
        "services/common/base_download_service/placement.rs",
        "place_new_gated",
    ),
    (
        "services/common/base_download_service/placement.rs",
        "recover_replacements",
    ),
    (
        "services/common/base_download_service/placement.rs",
        "replace_same_song_commit",
    ),
    (
        "services/common/base_download_service/placement.rs",
        "write_cover_sidecar_with_pass",
    ),
    (
        "services/common/base_download_service/placement.rs",
        "write_record_gated",
    ),
    (
        "services/common/base_download_service/tagging.rs",
        "fix_landed_extension",
    ),
    ("services/common/folder_token.rs", "place_marker_now"),
    ("services/common/folder_token.rs", "place_marker_with_pass"),
    ("services/common/gate_parked_store.rs", "copy_aside"),
    ("services/common/heart_keep_anyway.rs", "copies_for_unlocked"),
    ("services/family/members_place.rs", "ensure_ndignore_with_pass"),
    ("services/family/pool.rs", "carry_companions_with_pass"),
    ("services/family/pool.rs", "copy_file_with_pass"),
    ("services/family/pool.rs", "copy_with_companions_with_pass"),
    ("services/family/pool.rs", "make_link_with_pass"),
    ("services/family/pool.rs", "move_file_with_pass"),
    ("services/family/pool.rs", "move_in_pool_with_pass"),
    ("services/family/pool.rs", "move_pool_file_commit_with_pass"),
    ("services/family/pool.rs", "move_pool_file_with_pass"),
    ("services/family/pool.rs", "probe_with_pass"),
    ("services/family/pool.rs", "relayout_claimed_in_part"),
    ("services/family/pool.rs", "stage_copy_with_pass"),
    ("services/family/store_file.rs", "load_in"),
    ("services/family/vault.rs", "write_private"),
    ("services/imports/mod.rs", "load_or_default"),
    (
        "services/lidarr/lidarr_heart_acquisition_service.rs",
        "move_into_dir_gated",
    ),
    (
        "services/lidarr/lidarr_hold_folder.rs",
        "move_new_into_hold_gated",
    ),
    ("services/prefetch/converted_copies.rs", "run"),
    ("services/prefetch/heard_samples.rs", "persist"),
    ("services/prefetch/keep_ready.rs", "set"),
    ("services/prefetch/preview_copies.rs", "fill"),
    ("services/prefetch/preview_copies.rs", "flac_stand_in_with"),
    ("services/prefetch/preview_copies.rs", "heard_copy"),
    ("services/prefetch/preview_copies.rs", "persist"),
    ("services/prefetch/store.rs", "move_file_with_pass"),
    ("services/prefetch/store.rs", "take_with_pass"),
    (
        "services/soulseek/soulseek_download_service.rs",
        "rename_or_copy_remove_with_pass",
    ),
];

fn item_cuts(code: &str) -> Vec<(usize, usize)> {
    let bytes = code.as_bytes();
    let mut cuts = Vec::new();
    let mut from = 0;
    while let Some(at) = find(bytes, from, b"#[") {
        from = at + 2;
        let end = bracket_end(bytes, at);
        if !is_test_cfg(&String::from_utf8_lossy(&bytes[at..end])) || !ITEM_HEAD.is_match(&code[end..]) {
            continue;
        }
        let mut j = end;
        while j < bytes.len() && bytes[j] != b'{' && bytes[j] != b';' {
            j += 1;
        }
        if j >= bytes.len() {
            continue;
        }
        if bytes[j] == b';' {
            cuts.push((at, j + 1));
            continue;
        }
        let mut depth = 0;
        while j < bytes.len() {
            match bytes[j] {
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

fn fn_bodies(code: &str) -> Vec<(usize, usize, String)> {
    let bytes = code.as_bytes();
    let mut bodies = Vec::new();
    for found in FN_ITEM.captures_iter(code) {
        let mut j = found.get(0).expect("the match").end();
        let mut depth = 0i32;
        while j < bytes.len() {
            match bytes[j] {
                b'(' | b'[' => depth += 1,
                b')' | b']' => depth -= 1,
                b'{' | b';' if depth == 0 => break,
                _ => {}
            }
            j += 1;
        }
        if j >= bytes.len() || bytes[j] == b';' {
            continue;
        }
        let start = j;
        let mut depth = 0;
        while j < bytes.len() {
            match bytes[j] {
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
        bodies.push((start, j, found[1].to_string()));
    }
    bodies
}

fn production(sources: &BTreeMap<String, String>) -> BTreeMap<String, String> {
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
    lexed
        .into_iter()
        .filter(|(file, _)| !test_only.contains(*file))
        .map(|(file, lexed)| {
            let cuts = item_cuts(&lexed.code);
            let mut code = lexed.code.into_bytes();
            for (from, to) in cuts {
                let to = to.min(code.len());
                for byte in &mut code[from..to] {
                    if *byte != b'\n' {
                        *byte = b' ';
                    }
                }
            }
            (file.clone(), String::from_utf8(code).expect("still text"))
        })
        .collect()
}

fn first_statement_problems(sources: &BTreeMap<String, String>) -> Vec<String> {
    let code = production(sources);
    let mut problems = Vec::new();
    for (file, name, first) in FIRST {
        let Some(text) = code.get(file) else {
            problems.push(format!("{file} is gone"));
            continue;
        };
        let bodies: Vec<_> = fn_bodies(text)
            .into_iter()
            .filter(|(_, _, found)| found == name)
            .collect();
        let [(start, end, _)] = bodies.as_slice() else {
            problems.push(format!("{file}: {} fn {name}", bodies.len()));
            continue;
        };
        let body = text[start + 1..*end]
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if !body.starts_with(first) {
            problems.push(format!("{file}: {name} does not start with `{first}`"));
        }
    }
    problems
}

fn movers(sources: &BTreeMap<String, String>) -> BTreeSet<(String, String)> {
    let mut found = BTreeSet::new();
    for (file, code) in production(sources) {
        if !FOLDERS.iter().any(|folder| file.starts_with(folder)) {
            continue;
        }
        let bodies = fn_bodies(&code);
        for call in MOVE_CALL.find_iter(&code) {
            if code[..call.start()].trim_end().ends_with("fn") {
                continue;
            }
            let name = bodies
                .iter()
                .filter(|(start, end, _)| *start < call.start() && call.start() < *end)
                .max_by_key(|(start, _, _)| *start)
                .map_or("<top>", |(_, _, name)| name.as_str());
            found.insert((file.clone(), name.to_string()));
        }
    }
    found
}

fn octo_sources() -> BTreeMap<String, String> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&root, &root, &mut files);
    files
        .into_iter()
        .map(|file| {
            let text = std::fs::read_to_string(root.join(&file)).expect("a readable source");
            (file, text)
        })
        .collect()
}

fn seeded(files: &[(&str, &str)]) -> BTreeMap<String, String> {
    files
        .iter()
        .map(|(file, text)| (file.to_string(), text.to_string()))
        .collect()
}

#[test]
fn the_guard_finds_a_gate_moved_or_gone_and_a_new_mover() {
    let sources = seeded(&[
        ("lib.rs", "mod services;\n"),
        (
            "services/mod.rs",
            "pub mod common;\npub mod lidarr;\npub mod radio;\n",
        ),
        (
            "services/common/mod.rs",
            "pub mod base_download_service;\npub mod sneaky;\n#[cfg(test)]\nmod sneaky_checks;\n",
        ),
        (
            "services/common/base_download_service/mod.rs",
            "mod placement;\nimpl S {\n    async fn download_song_internal(&self) -> R {\n        let mut point_one = Some(point_one);\n        if !options.prefetch {\n            if outside_saves(&self.settings.current()).is_err() {\n                point_one = None;\n            }\n            if !until_saves(&self.settings, token, None).await {\n                return Err(OperationCanceled.into());\n            }\n        }\n    }\n    async fn walk_album_once(&self) -> R {\n        let provider = 1;\n        if !until_saves(&self.settings, token, None).await {\n            return Ok(false);\n        }\n    }\n}\n",
        ),
        (
            "services/common/base_download_service/placement.rs",
            "impl S {\n    pub async fn place_held_file_unlocked(&self) -> HeldEnd {\n        // a comment first is fine\n        if !self.settings.current().subsonic.outside_music.saves_outside() {\n            return HeldEnd::Later;\n        }\n    }\n}\n",
        ),
        (
            "services/lidarr/mod.rs",
            "mod lidarr_heart_acquisition_service;\nmod lidarr_hold_folder;\n",
        ),
        (
            "services/lidarr/lidarr_heart_acquisition_service.rs",
            "impl Inner {\n    async fn acquire_track(&self) -> R {\n        if origin != AcquisitionOrigin::Replacement && !until_saves(&self.settings, &self.stopping, None).await {\n            return Ok(false);\n        }\n    }\n}\n",
        ),
        (
            "services/lidarr/lidarr_hold_folder.rs",
            "impl Inner {\n    async fn settle_told(&self) -> bool {\n        let _turn = job.settling.lock().await;\n    }\n}\n",
        ),
        (
            "services/common/sneaky.rs",
            "struct S {\n    #[cfg(test)]\n    waits: u8,\n}\nfn hidden_after_a_field() {\n    std::fs::rename(a, b);\n}\n#[cfg(test)]\nfn helper() {\n    std::fs::copy(a, b);\n}\nfn move_file(a: &Path) {\n    let _ = tokio::fs::hard_link(a, b);\n}\nfn gated_move(passes: &P) {\n    let _ = gated_fs::commit_rename(passes, a, b);\n}\nfn gated_copy() {\n    let _ = gated_fs::unrooted_copy(a, b);\n}\nasync fn renamed_off_thread() {\n    let _ = gated_fs::unrooted_rename_async(a, b).await;\n}\nfn persisted(passes: &P) {\n    let _ = gated_fs::persist(passes, a, b);\n}\nfn written_whole(passes: &P) {\n    let _ = gated_fs::write_atomic(passes, a, b);\n}\nfn moved_back(made: &M) {\n    let _ = gated_fs::undo_move(made);\n}\nfn persists_its_own_state(&self) {\n    self.persist();\n}\n",
        ),
        (
            "services/common/sneaky_checks.rs",
            "fn check() { std::fs::rename(a, b); }\n",
        ),
        (
            "services/common/thing_tests.rs",
            "fn check() { std::fs::rename(a, b); }\n",
        ),
        (
            "services/radio/mod.rs",
            "fn elsewhere() { std::fs::rename(a, b); }\n",
        ),
    ]);

    assert_eq!(
        first_statement_problems(&sources),
        vec![
            "services/common/base_download_service/mod.rs: walk_album_once does not start with `if !until_saves(`".to_string(),
            "services/lidarr/lidarr_heart_acquisition_service.rs: 0 fn acquire_album".to_string(),
            format!("services/lidarr/lidarr_hold_folder.rs: settle_told does not start with `{SAVES_CHECK}`"),
        ]
    );
    let expected: BTreeSet<(String, String)> = [
        ("services/common/sneaky.rs", "gated_copy"),
        ("services/common/sneaky.rs", "gated_move"),
        ("services/common/sneaky.rs", "hidden_after_a_field"),
        ("services/common/sneaky.rs", "move_file"),
        ("services/common/sneaky.rs", "moved_back"),
        ("services/common/sneaky.rs", "persisted"),
        ("services/common/sneaky.rs", "renamed_off_thread"),
        ("services/common/sneaky.rs", "written_whole"),
    ]
    .into_iter()
    .map(|(file, name)| (file.to_string(), name.to_string()))
    .collect();
    assert_eq!(movers(&sources), expected);
}

#[test]
fn the_saving_path_keeps_its_gates_and_its_movers_are_the_known_ones() {
    let sources = octo_sources();
    assert!(
        sources.len() > 400,
        "the walk found the sources ({})",
        sources.len()
    );

    let problems = first_statement_problems(&sources);
    assert!(
        problems.is_empty(),
        "the saving path lost a gate:\n{}",
        problems.join("\n")
    );

    let found = movers(&sources);
    let known: BTreeSet<(String, String)> = MOVERS
        .iter()
        .map(|(file, name)| (file.to_string(), name.to_string()))
        .collect();
    let new: Vec<String> = found
        .difference(&known)
        .map(|(file, name)| format!("{file}: {name}"))
        .collect();
    let gone: Vec<String> = known
        .difference(&found)
        .map(|(file, name)| format!("{file}: {name}"))
        .collect();
    assert!(
        new.is_empty() && gone.is_empty(),
        "moves a file and is not on the list (check it needs the saves check, then add it):\n{}\nno longer moves a file (take it off the list):\n{}",
        new.join("\n"),
        gone.join("\n")
    );
}
