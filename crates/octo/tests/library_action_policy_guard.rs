//! The Library actions gates (the on switch, the allowed list, rehearsal and each action's switch)
//! are read only through a run's `LibraryActionPolicy`. This test reads the source tree under
//! `crates/` and fails on any other read, and on any change that would unseal the two files that
//! hold the policy and its dashboard token. A seeded tree proves each rule can fail.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

const POLICY_MODULE: &str = "services/library/library_action_policy.rs";
const RUN_CALLER: &str = "controllers/admin/run_caller.rs";
const TYPE_FILE: &str = "settings/library_action.rs";
const JOURNAL: &str = "services/library/library_action_journal.rs";
const UPGRADE_QUEUE: &str = "services/library/upgrade_queue.rs";
const VIEW_FILE: &str = "subsonic_response_builder/library_actions.rs";

/// The files that resolve a run's policy (`for_run(`).
const RESOLVERS: [&str; 26] = [
    "controllers/admin/health.rs",
    "controllers/admin/health_versions.rs",
    "controllers/admin/trash.rs",
    "controllers/admin/downloads.rs",
    "controllers/admin/upgrades.rs",
    "controllers/admin/library_actions.rs",
    "controllers/admin/settings.rs",
    "controllers/subsonic/stars.rs",
    "controllers/subsonic/extensions.rs",
    "controllers/subsonic/downloads.rs",
    "services/library/upgrade_queue.rs",
    "services/library/heart_ownership.rs",
    "services/library/library_action_rating_worker.rs",
    "services/library/library_action_playlist_worker.rs",
    "services/library/library_action_playlist_provisioner.rs",
    "services/library/library_review_sweep_worker.rs",
    "services/library/library_identity_sweep.rs",
    "services/library/library_youtube_check.rs",
    "services/library/quality_upgrade_worker.rs",
    "services/library/duplicate_scan_worker.rs",
    "services/library/notice_playlist_worker.rs",
    "services/library/song_fix_service.rs",
    "services/manage/attention/app_host.rs",
    "services/common/base_download_service/mod.rs",
    "services/lidarr/lidarr_heart_acquisition_service.rs",
    "services/health/keep_marks.rs",
];

/// The files that may name a Library actions settings key as a string.
const RAW_KEY_FILES: [&str; 4] = [
    "controllers/admin/raw_config.rs",
    "settings/restart_tracker.rs",
    "octo-core/src/settings/mod.rs",
    "controllers/admin/settings.rs",
];

/// Files that only a test-only `mod` declaration makes test-only.
const DECLARED_TEST_ONLY: [&str; 4] = [
    "octo/src/controllers/admin/test_app.rs",
    "octo-subsonic/src/subsonic_response_builder/tests.rs",
    "octo/src/controllers/family/tests.rs",
    "octo/src/controllers/subsonic/route_tests/mod.rs",
];

/// Half the files scanned at the base, so a scan that stops seeing most of the tree fails.
const SCANNED_FLOOR: usize = 360;

const RUN_CALLER_FNS: [&str; 4] = ["user", "queued_job_caller", "via_of", "from_request_parts"];

const POLICY_FNS: [&str; 21] = [
    "for_run",
    "may_run",
    "rehearse",
    "why",
    "may",
    "acts_for_real",
    "on",
    "listed",
    "action_on",
    "user",
    "from_dashboard",
    "actions_on",
    "rating_action",
    "mapped_ratings",
    "apps_view",
    "roster",
    "shown",
    "people",
    "first",
    "lists",
    "keeper",
];

/// The type's own methods that may read its gate fields.
const GATE_METHODS: [&str; 4] = [
    "effective_actions",
    "action_for_rating",
    "mapped_ratings",
    "is_allowed",
];

/// The words an item can start with, after an optional `pub`.
const ITEM_WORDS: [&str; 15] = [
    "mod",
    "fn",
    "impl",
    "struct",
    "enum",
    "trait",
    "union",
    "const",
    "static",
    "type",
    "use",
    "extern",
    "macro_rules",
    "async",
    "unsafe",
];

/// A gate field (whole word) or gate method call, after a `.` and an optional `.clone()`.
const GATE_MEMBER: &str = concat!(
    r"\.(?:clone\(\)\.)?(?:(?:enabled|dry_run|allowed_users|actions)\b",
    r"|(?:effective_actions|action_for_rating|mapped_ratings|is_allowed)\()"
);

const PUBLIC_FIELD: &str = "a sealed struct has a public field";
const DERIVE: &str = "a sealed struct derives Default or Deserialize";
const PUBLIC_FNS: &str = "the public fns are not the fixed set";
const PUBLIC_RUN_CALLER: &str = "run_caller is public";
const TRAIT_IMPL: &str = "a trait is implemented for DashboardAdmin by hand";
const SELF_BUILT: &str = "an impl DashboardAdmin block builds Self";
const MADE_ELSEWHERE: &str = "DashboardAdmin is built outside run_caller and queued_job_caller";
const MISSING: &str = "a sealed struct is missing";

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap_or_else(|e| panic!("{pattern}: {e}"))
}

struct Patterns {
    gate_read: Regex,
    let_value: Regex,
    ends_in_gates: Regex,
    deleted_helper: Regex,
    for_run: Regex,
    queued_job_caller: Regex,
    via_dashboard: Regex,
    settings_brace: Regex,
    settings_word: Regex,
    stamp_word: Regex,
    fn_name: Regex,
    where_word: Regex,
    word_end: Regex,
    type_alias: Regex,
    use_alias: Regex,
    inherent_impl: Regex,
    trait_impl: Regex,
    raw_key: Regex,
    view_brace: Regex,
    entry_brace: Regex,
    cfg_attr: Regex,
    mod_decl: Regex,
    inline_mod: Regex,
    path_attr: Regex,
    derive_attr: Regex,
    settings_impl_block: Regex,
    self_gate: Regex,
    pub_fn: Regex,
    pub_word: Regex,
    trait_impl_block: Regex,
    pub_run_caller: Regex,
    trait_for_admin: Regex,
    admin_impl_block: Regex,
    admin_brace: Regex,
    self_brace: Regex,
}

static PATTERNS: LazyLock<Patterns> = LazyLock::new(|| Patterns {
    gate_read: re(&format!(r"\blibrary_actions{GATE_MEMBER}")),
    let_value: re(r"\blet\s+(?:mut\s+)?(\w+)\b[^=;]*=([^;]*);"),
    ends_in_gates: re(r"\blibrary_actions$"),
    deleted_helper: re(r"\b(?:upgrade_allowed|better_quality_on)\("),
    for_run: re(r"\bfor_run\("),
    queued_job_caller: re(r"\bqueued_job_caller\("),
    via_dashboard: re(r"\bVia::Dashboard\b"),
    settings_brace: re(r"\bLibraryActionSettings\s*\{"),
    settings_word: re(r"\bLibraryActionSettings\b"),
    stamp_word: re(r"\bJournalStamp\b"),
    fn_name: re(r"\bfn\s+(\w+)"),
    where_word: re(r"\bwhere\b"),
    word_end: re(r"\w+$"),
    type_alias: re(r"\btype\s+\w+(?:<[^=;]*>)?\s*=[^;]*\bLibraryActionSettings\b"),
    use_alias: re(r"\bLibraryActionSettings\s+as\b"),
    inherent_impl: re(r"\bimpl\b(?:\s*<[^{;]*?>)?\s*(?:\w+::)*LibraryActionSettings\b"),
    trait_impl: re(r"\bimpl\b[^{;]*?\bfor\s+(?:\w+::)*LibraryActionSettings\b"),
    raw_key: re(r"(?i)^LibraryActions(?::|__)(?:Enabled|DryRun|AllowedUsers|Actions)$"),
    view_brace: re(r"\bLibraryActionsView\s*\{"),
    entry_brace: re(r"\bLibraryActionEntry\s*\{"),
    cfg_attr: re(r"#\s*\[\s*cfg\s*\("),
    mod_decl: re(r"(?:\bpub\b(?:\s*\([^)]*\))?\s+)?\bmod\s+(\w+)\s*;"),
    inline_mod: re(r"\bmod\s+(\w+)\s*\{"),
    path_attr: re(r#"^\s*path\s*=\s*"([^"]*)"\s*$"#),
    derive_attr: re(r"(?s)^\s*derive\s*\((.*)\)\s*$"),
    settings_impl_block: re(r"\bimpl\s+LibraryActionSettings\s*\{"),
    self_gate: re(r"\bself\.(?:enabled|dry_run|allowed_users|actions)\b"),
    pub_fn: re(r"\bpub\b(?:\s*\([^)]*\))?\s+(?:\w+\s+)*?fn\s+(\w+)"),
    pub_word: re(r"\bpub\b"),
    trait_impl_block: re(r"\bimpl\b[^{;]*\bfor\b[^{;]*\{"),
    pub_run_caller: re(r"\bpub\b(?:\s*\([^)]*\))?\s+fn\s+run_caller\b"),
    trait_for_admin: re(r"\bimpl\b[^{;]*\bfor\s+DashboardAdmin\b"),
    admin_impl_block: re(r"\bimpl\s+DashboardAdmin\s*\{"),
    admin_brace: re(r"\bDashboardAdmin\s*\{"),
    self_brace: re(r"\bSelf\s*\{"),
});

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Hit {
    file: String,
    line: usize,
    rule: u8,
}

// ---- Reading a file ---------------------------------------------------------------------------

fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// Spaces over `start..end`, keeping line breaks so line numbers hold.
fn blank(bytes: &mut [u8], start: usize, end: usize) {
    for byte in &mut bytes[start..end] {
        if *byte != b'\n' {
            *byte = b' ';
        }
    }
}

fn line_end(bytes: &[u8], from: usize) -> usize {
    (from..bytes.len())
        .find(|at| bytes[*at] == b'\n')
        .unwrap_or(bytes.len())
}

fn block_comment_end(bytes: &[u8], from: usize) -> usize {
    let mut depth = 0usize;
    let mut at = from;
    while at < bytes.len() {
        if bytes[at..].starts_with(b"/*") {
            depth += 1;
            at += 2;
        } else if bytes[at..].starts_with(b"*/") {
            depth -= 1;
            at += 2;
            if depth == 0 {
                return at;
            }
        } else {
            at += 1;
        }
    }
    bytes.len()
}

fn find(bytes: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    let tail = bytes.get(from..)?;
    tail.windows(needle.len())
        .position(|window| window == needle)
        .map(|at| from + at)
}

/// The quote that closes a normal string whose contents start at `from`.
fn string_close(bytes: &[u8], from: usize) -> usize {
    let mut at = from;
    while at < bytes.len() {
        match bytes[at] {
            b'\\' => at += 2,
            b'"' => return at,
            _ => at += 1,
        }
    }
    bytes.len()
}

/// A raw string (`r".."`, `r#".."#`, `br".."`, `cr".."`) starting at `at`: the byte past it and
/// its contents' span.
fn raw_string(bytes: &[u8], at: usize) -> Option<(usize, Option<(usize, usize)>)> {
    let mut quote = at;
    if bytes[quote] != b'r' {
        quote += 1;
        if bytes.get(quote) != Some(&b'r') {
            return None;
        }
    }
    quote += 1;
    let hashes = bytes[quote..].iter().take_while(|byte| **byte == b'#').count();
    quote += hashes;
    if bytes.get(quote) != Some(&b'"') {
        return None;
    }
    let mut closer = vec![b'"'];
    closer.extend(std::iter::repeat_n(b'#', hashes));
    let close = find(bytes, quote + 1, &closer).unwrap_or(bytes.len());
    let end = (close + closer.len()).min(bytes.len());
    Some((end, Some((quote + 1, close))))
}

/// The byte past a char literal opening at `quote`, or None for a lifetime: a char literal is one
/// character, or one escape, then a closing `'`.
fn char_end(bytes: &[u8], quote: usize) -> Option<usize> {
    let body = quote + 1;
    let first = *bytes.get(body)?;
    if first == b'\\' {
        let close = (body + 2..(body + 12).min(bytes.len())).find(|at| bytes[*at] == b'\'')?;
        return Some(close + 1);
    }
    let width = match first {
        0xF0..=0xFF => 4,
        0xE0..=0xEF => 3,
        0xC0..=0xDF => 2,
        _ => 1,
    };
    (bytes.get(body + width) == Some(&b'\'')).then_some(body + width + 1)
}

/// A string or char literal starting at `at`: the byte past it, and a string's contents span.
fn literal_at(bytes: &[u8], at: usize) -> Option<(usize, Option<(usize, usize)>)> {
    match bytes[at] {
        b'"' => {
            let close = string_close(bytes, at + 1);
            Some(((close + 1).min(bytes.len()), Some((at + 1, close))))
        }
        b'\'' => char_end(bytes, at).map(|end| (end, None)),
        b'r' | b'b' | b'c' if at == 0 || !is_word(bytes[at - 1]) => raw_string(bytes, at),
        _ => None,
    }
}

/// The text with comments blanked, the same with string and char literals blanked too, and each
/// string literal's contents as byte spans.
fn literals(text: &str) -> (String, String, Vec<(usize, usize)>) {
    let bytes = text.as_bytes();
    let mut commented = bytes.to_vec();
    let mut bare = bytes.to_vec();
    let mut strings = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at..].starts_with(b"//") {
            let end = line_end(bytes, at);
            blank(&mut commented, at, end);
            blank(&mut bare, at, end);
            at = end;
        } else if bytes[at..].starts_with(b"/*") {
            let end = block_comment_end(bytes, at);
            blank(&mut commented, at, end);
            blank(&mut bare, at, end);
            at = end;
        } else if let Some((end, contents)) = literal_at(bytes, at) {
            strings.extend(contents);
            blank(&mut bare, at, end);
            at = end;
        } else {
            at += 1;
        }
    }
    let text_of = |bytes: Vec<u8>| String::from_utf8(bytes).expect("blanking keeps whole characters");
    (text_of(commented), text_of(bare), strings)
}

/// The index of the bracket that closes the one at `open`, counting all three kinds alike.
fn closing(bytes: &[u8], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (at, byte) in bytes.iter().enumerate().skip(open) {
        match byte {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(at);
                }
            }
            _ => {}
        }
    }
    None
}

/// The index of the bracket that opens the one closing at `close`.
fn opening(bytes: &[u8], close: usize) -> Option<usize> {
    let mut depth = 0usize;
    for at in (0..=close).rev() {
        match bytes[at] {
            b')' | b']' | b'}' => depth += 1,
            b'(' | b'[' | b'{' => {
                depth -= 1;
                if depth == 0 {
                    return Some(at);
                }
            }
            _ => {}
        }
    }
    None
}

/// The parts of `text` between its top-level commas, each with its offset in `text`.
fn split_top(text: &str) -> Vec<(usize, &str)> {
    let mut parts = Vec::new();
    let mut depth = 0i32;
    let mut start = 0;
    for (at, byte) in text.bytes().enumerate() {
        match byte {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            b',' if depth == 0 => {
                parts.push((start, &text[start..at]));
                start = at + 1;
            }
            _ => {}
        }
    }
    parts.push((start, &text[start..]));
    parts
}

// ---- Test-only code ---------------------------------------------------------------------------

/// `test`, or `all(..)` with `test` as one of its direct parts. `not(..)` and `any(..)` never are.
fn is_test_cfg(predicate: &str) -> bool {
    let predicate = predicate.trim();
    if predicate == "test" {
        return true;
    }
    let Some(rest) = predicate.strip_prefix("all") else {
        return false;
    };
    let Some(inner) = rest
        .trim()
        .strip_prefix('(')
        .and_then(|rest| rest.strip_suffix(')'))
    else {
        return false;
    };
    split_top(inner).iter().any(|(_, part)| part.trim() == "test")
}

/// Whether an attribute's text (between `#[` and `]`) is a test-only cfg.
fn is_test_attr(attr: &str) -> bool {
    let Some(rest) = attr.trim().strip_prefix("cfg") else {
        return false;
    };
    let rest = rest.trim();
    rest.strip_prefix('(')
        .and_then(|rest| rest.strip_suffix(')'))
        .is_some_and(is_test_cfg)
}

fn skip_blank(bytes: &[u8], from: usize) -> usize {
    (from..bytes.len())
        .find(|at| !bytes[*at].is_ascii_whitespace())
        .unwrap_or(bytes.len())
}

fn skip_attributes(bytes: &[u8], from: usize) -> usize {
    let mut at = skip_blank(bytes, from);
    while bytes.get(at) == Some(&b'#') {
        let bracket = skip_blank(bytes, at + 1);
        if bytes.get(bracket) != Some(&b'[') {
            break;
        }
        let Some(close) = closing(bytes, bracket) else {
            break;
        };
        at = skip_blank(bytes, close + 1);
    }
    at
}

fn starts_item(bytes: &[u8], from: usize) -> bool {
    let mut at = skip_blank(bytes, from);
    if bytes[at..].starts_with(b"pub") && !bytes.get(at + 3).is_some_and(|byte| is_word(*byte)) {
        at = skip_blank(bytes, at + 3);
        if bytes.get(at) == Some(&b'(') {
            at = closing(bytes, at).map_or(bytes.len(), |close| close + 1);
            at = skip_blank(bytes, at);
        }
    }
    let word_end = (at..bytes.len())
        .find(|end| !is_word(bytes[*end]))
        .unwrap_or(bytes.len());
    let word = std::str::from_utf8(&bytes[at..word_end]).unwrap_or("");
    ITEM_WORDS.contains(&word)
}

/// The end of the item under an attribute that ends at `from`: past the `}` matching its first
/// `{`, or past its `;` when a `;` comes first. Something that is not an item (a field, an
/// expression) ends at a top-level `,` or before the bracket that closes around it.
fn item_end(bytes: &[u8], from: usize) -> usize {
    let start = skip_attributes(bytes, from);
    let item = starts_item(bytes, start);
    let mut depth = 0usize;
    for (at, byte) in bytes.iter().enumerate().skip(start) {
        match byte {
            b'{' if depth == 0 => {
                return closing(bytes, at).map_or(bytes.len(), |close| close + 1);
            }
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                if depth == 0 {
                    return at;
                }
                depth -= 1;
            }
            b';' if depth == 0 => return at + 1,
            b',' if depth == 0 && !item => return at,
            _ => {}
        }
    }
    bytes.len()
}

/// The spans of the items carrying a test-only cfg, from the attribute's `#` to the item's end.
fn test_items(bare: &str) -> Vec<(usize, usize)> {
    let bytes = bare.as_bytes();
    let mut cuts: Vec<(usize, usize)> = Vec::new();
    for found in PATTERNS.cfg_attr.find_iter(bare) {
        let hash = found.start();
        if cuts.iter().any(|(start, end)| (*start..*end).contains(&hash)) {
            continue;
        }
        let Some(bracket) = bare[hash..].find('[').map(|at| hash + at) else {
            continue;
        };
        let Some(close) = closing(bytes, bracket) else {
            continue;
        };
        if is_test_attr(&bare[bracket + 1..close]) {
            cuts.push((hash, item_end(bytes, close + 1)));
        }
    }
    cuts
}

/// The code with the whitespace around every `.` and `::` taken out, and for each byte kept its
/// offset in `code`.
fn squeeze(code: &str) -> (String, Vec<usize>) {
    let bytes = code.as_bytes();
    let mut kept: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut origin = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at].is_ascii_whitespace() {
            let end = skip_blank(bytes, at);
            let after_path = kept.ends_with(b".") || kept.ends_with(b"::");
            let before_path = bytes[end..].starts_with(b".") || bytes[end..].starts_with(b"::");
            if !(after_path || before_path) {
                kept.extend_from_slice(&bytes[at..end]);
                origin.extend(at..end);
            }
            at = end;
        } else {
            kept.push(bytes[at]);
            origin.push(at);
            at += 1;
        }
    }
    (String::from_utf8(kept).expect("whole characters kept"), origin)
}

struct Source {
    rel: String,
    path: PathBuf,
    /// The file with comments blanked.
    commented: String,
    /// The file with comments and literals blanked.
    bare: String,
    /// Each string literal's contents, as byte spans of the file.
    strings: Vec<(usize, usize)>,
    /// The items under a test-only cfg, as byte spans of the file.
    cuts: Vec<(usize, usize)>,
    /// `bare` with the cuts blanked and the paths joined.
    squeezed: String,
    /// For each byte of `squeezed`, its offset in the file.
    origin: Vec<usize>,
    line_starts: Vec<usize>,
}

impl Source {
    fn read(root: &Path, path: &Path) -> Source {
        let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let (commented, bare, strings) = literals(&text);
        let cuts = test_items(&bare);
        let mut code = bare.clone().into_bytes();
        for (start, end) in &cuts {
            blank(&mut code, *start, *end);
        }
        let code = String::from_utf8(code).expect("blanking keeps whole characters");
        let (squeezed, origin) = squeeze(&code);
        let line_starts = std::iter::once(0)
            .chain(text.match_indices('\n').map(|(at, _)| at + 1))
            .collect();
        Source {
            rel: relative(root, path),
            path: path.to_path_buf(),
            commented,
            bare,
            strings,
            cuts,
            squeezed,
            origin,
            line_starts,
        }
    }

    /// The line, from 1, of an offset in the file.
    fn line(&self, offset: usize) -> usize {
        self.line_starts.partition_point(|start| *start <= offset)
    }

    fn hit(&self, squeezed_at: usize, rule: u8) -> Hit {
        Hit {
            file: self.rel.clone(),
            line: self.line(self.origin[squeezed_at]),
            rule,
        }
    }

    fn is_cut(&self, offset: usize) -> bool {
        self.cuts
            .iter()
            .any(|(start, end)| (*start..*end).contains(&offset))
    }

    /// Whether this is the file `name`, matched as a path suffix.
    fn is(&self, name: &str) -> bool {
        self.rel == name || self.rel.ends_with(&format!("/{name}"))
    }
}

fn relative(root: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    let parts: Vec<String> = rel
        .components()
        .map(|part| part.as_os_str().to_string_lossy().into_owned())
        .collect();
    parts.join("/")
}

// ---- The hit rules ----------------------------------------------------------------------------

fn matches_of(source: &Source, pattern: &Regex, rule: u8) -> Vec<Hit> {
    pattern
        .find_iter(&source.squeezed)
        .map(|found| source.hit(found.start(), rule))
        .collect()
}

/// Whether the type name at `at` declares rather than builds: it follows `struct`, `impl`, `for`,
/// `enum`, `union` or `trait`, or it is in a return type.
fn declares(code: &str, at: usize) -> bool {
    let head = code[..at].trim_end();
    let word = PATTERNS.word_end.find(head).map_or("", |word| word.as_str());
    if ["struct", "impl", "for", "enum", "union", "trait"].contains(&word) {
        return true;
    }
    head.rfind("->")
        .is_some_and(|arrow| !head[arrow..].contains(['{', '}', ';', '=']))
}

/// Matches of `pattern` that build or destructure rather than declare.
fn literals_of(source: &Source, pattern: &Regex, rule: u8) -> Vec<Hit> {
    let code = source.squeezed.as_str();
    pattern
        .find_iter(code)
        .filter(|found| !declares(code, found.start()))
        .map(|found| source.hit(found.start(), rule))
        .collect()
}

/// The names declared with a type naming `word`: parameters, closure arguments, fields and typed
/// `let`s (`name: &Type`, `name: Option<&Type>`, `name: Arc<Type>`, `name: &'a path::Type`).
fn typed_names(code: &str, word: &Regex) -> BTreeSet<String> {
    let bytes = code.as_bytes();
    let mut names = BTreeSet::new();
    for found in word.find_iter(code) {
        let mut at = found.start();
        loop {
            if at >= 2 && &bytes[at - 2..at] == b"::" {
                at -= 2;
            } else if at >= 1 && (is_word(bytes[at - 1]) || b" \t\r\n&<'".contains(&bytes[at - 1])) {
                at -= 1;
            } else {
                break;
            }
        }
        let single_colon = at >= 1 && bytes[at - 1] == b':' && !(at >= 2 && bytes[at - 2] == b':');
        if single_colon && let Some(name) = PATTERNS.word_end.find(code[..at - 1].trim_end()) {
            names.insert(name.as_str().to_string());
        }
    }
    names
}

/// Rule 2's names: typed `LibraryActionSettings`, or bound by `let` to the gates.
fn gate_names(code: &str) -> BTreeSet<String> {
    let mut names = typed_names(code, &PATTERNS.settings_word);
    for bound in PATTERNS.let_value.captures_iter(code) {
        let value = bound[2].trim();
        let value = value.strip_suffix(".clone()").unwrap_or(value);
        if PATTERNS.ends_in_gates.is_match(value) {
            names.insert(bound[1].to_string());
        }
    }
    names.remove("library_actions");
    names
}

/// The names bound to a `JournalStamp`.
fn stamp_names(code: &str) -> BTreeSet<String> {
    let mut names = typed_names(code, &PATTERNS.stamp_word);
    for bound in PATTERNS.let_value.captures_iter(code) {
        if bound[2]
            .trim()
            .trim_start_matches('&')
            .starts_with("JournalStamp::")
        {
            names.insert(bound[1].to_string());
        }
    }
    names
}

/// Where a signature starting at `from` ends: its body's `{` or its `;`.
fn signature_end(bytes: &[u8], from: usize) -> usize {
    let mut depth = 0usize;
    for (at, byte) in bytes.iter().enumerate().skip(from) {
        match byte {
            b'(' | b'[' => depth += 1,
            b')' | b']' => depth = depth.saturating_sub(1),
            b'{' | b';' if depth == 0 => return at,
            _ => {}
        }
    }
    bytes.len()
}

/// The first `->` of a signature outside its brackets and generics: where its return type starts.
fn top_level_arrow(signature: &str) -> Option<usize> {
    let bytes = signature.as_bytes();
    let mut depth = 0usize;
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at..].starts_with(b"->") {
            if depth == 0 {
                return Some(at);
            }
            at += 2;
            continue;
        }
        match bytes[at] {
            b'(' | b'[' | b'<' => depth += 1,
            b')' | b']' | b'>' => depth = depth.saturating_sub(1),
            _ => {}
        }
        at += 1;
    }
    None
}

/// Each `fn` between `from` and `to` that has a body: its name and its body's braces.
fn fn_bodies(code: &str, from: usize, to: usize) -> Vec<(String, usize, usize)> {
    let bytes = code.as_bytes();
    let mut bodies = Vec::new();
    for found in PATTERNS.fn_name.captures_iter(&code[from..to]) {
        let name_end = from + found.get(0).expect("the match").end();
        let open = signature_end(bytes, name_end);
        if bytes.get(open) != Some(&b'{') {
            continue;
        }
        if let Some(close) = closing(bytes, open) {
            bodies.push((found[1].to_string(), open, close));
        }
    }
    bodies
}

/// Rule 7: a `fn` whose return type names `LibraryActionSettings`.
fn getters(source: &Source) -> Vec<Hit> {
    let code = source.squeezed.as_str();
    let mut hits = Vec::new();
    for found in PATTERNS.fn_name.find_iter(code) {
        let end = signature_end(code.as_bytes(), found.end());
        let signature = &code[found.end()..end];
        let Some(arrow) = top_level_arrow(signature) else {
            continue;
        };
        let returns = &signature[arrow + 2..];
        let returns = PATTERNS
            .where_word
            .find(returns)
            .map_or(returns, |word| &returns[..word.start()]);
        if PATTERNS.settings_word.is_match(returns) {
            hits.push(source.hit(found.start(), 7));
        }
    }
    hits
}

/// Rule 9: a string literal naming a Library actions gate key, outside the cut items.
fn raw_keys(source: &Source) -> Vec<Hit> {
    let mut hits = Vec::new();
    for (start, end) in &source.strings {
        let text = &source.commented[*start..*end];
        let key = text == "LibraryActions" || PATTERNS.raw_key.is_match(text);
        if key && !source.is_cut(*start) {
            hits.push(Hit {
                file: source.rel.clone(),
                line: source.line(*start),
                rule: 9,
            });
        }
    }
    hits
}

/// Rule 11: a `dry_run` or `via` field of a `LibraryActionEntry` literal not set from a stamp.
fn unstamped_fields(source: &Source) -> Vec<Hit> {
    let code = source.squeezed.as_str();
    let stamps = stamp_names(code);
    let from_stamp =
        |field: &str| -> BTreeSet<String> { stamps.iter().map(|stamp| format!("{stamp}.{field}")).collect() };
    let rehearsed = from_stamp("rehearsed");
    let via = from_stamp("via");
    let mut hits = Vec::new();
    for entry in PATTERNS.entry_brace.find_iter(code) {
        if declares(code, entry.start()) {
            continue;
        }
        let open = entry.end() - 1;
        let Some(close) = closing(code.as_bytes(), open) else {
            continue;
        };
        for (offset, part) in split_top(&code[open + 1..close]) {
            let field = part.trim();
            let field_at = open + 1 + offset + (part.len() - part.trim_start().len());
            let (name, value) = match field.split_once(':') {
                Some((name, value)) => (name.trim(), Some(value.trim())),
                None => (field, None),
            };
            let stamped = match name {
                "dry_run" => value.is_some_and(|value| rehearsed.contains(value)),
                "via" => value.is_some_and(|value| via.contains(value)),
                _ => true,
            };
            if !stamped {
                hits.push(source.hit(field_at, 11));
            }
        }
    }
    hits
}

/// The type file's narrowed rule 2: a gate field read inside `impl LibraryActionSettings`, outside
/// the four methods that own it.
fn type_file_hits(source: &Source) -> Vec<Hit> {
    let code = source.squeezed.as_str();
    let mut hits = Vec::new();
    for block in PATTERNS.settings_impl_block.find_iter(code) {
        let open = block.end() - 1;
        let close = closing(code.as_bytes(), open).unwrap_or(code.len());
        let owners: Vec<(usize, usize)> = fn_bodies(code, open, close)
            .into_iter()
            .filter(|(name, _, _)| GATE_METHODS.contains(&name.as_str()))
            .map(|(_, start, end)| (start, end))
            .collect();
        for read in PATTERNS.self_gate.find_iter(&code[open..close]) {
            let at = open + read.start();
            if !owners.iter().any(|(start, end)| (*start..*end).contains(&at)) {
                hits.push(source.hit(at, 2));
            }
        }
    }
    hits
}

fn hits_in(source: &Source) -> Vec<Hit> {
    let p = &*PATTERNS;
    let code = source.squeezed.as_str();
    let mut hits = matches_of(source, &p.gate_read, 1);
    if source.is(POLICY_MODULE) {
        return hits;
    }
    if source.is(TYPE_FILE) {
        hits.extend(type_file_hits(source));
        return hits;
    }
    for name in gate_names(code) {
        let read = re(&format!(r"\b{}{GATE_MEMBER}", regex::escape(&name)));
        hits.extend(matches_of(source, &read, 2));
    }
    hits.extend(matches_of(source, &p.deleted_helper, 3));
    if !RESOLVERS.iter().any(|file| source.is(file)) {
        hits.extend(matches_of(source, &p.for_run, 4));
    }
    if !source.is(RUN_CALLER) && !source.is(UPGRADE_QUEUE) {
        hits.extend(matches_of(source, &p.queued_job_caller, 5));
    }
    if !source.is(RUN_CALLER) && !source.is(JOURNAL) {
        hits.extend(matches_of(source, &p.via_dashboard, 5));
    }
    hits.extend(literals_of(source, &p.settings_brace, 6));
    hits.extend(getters(source));
    for alias in [&p.type_alias, &p.use_alias, &p.inherent_impl, &p.trait_impl] {
        hits.extend(matches_of(source, alias, 8));
    }
    if !RAW_KEY_FILES.iter().any(|file| source.is(file)) {
        hits.extend(raw_keys(source));
    }
    if !source.is(VIEW_FILE) {
        hits.extend(literals_of(source, &p.view_brace, 10));
    }
    if !source.is(JOURNAL) {
        hits.extend(unstamped_fields(source));
    }
    hits
}

// ---- Which files are scanned ------------------------------------------------------------------

fn test_only_by_name(rel: &str) -> bool {
    let mut parts: Vec<&str> = rel.split('/').collect();
    let file = parts.pop().unwrap_or("");
    parts.contains(&"tests") || file.ends_with("_tests.rs")
}

/// The attribute texts written directly above the offset `at`, nearest first.
fn attrs_before(source: &Source, at: usize) -> Vec<String> {
    let bytes = source.bare.as_bytes();
    let mut attrs = Vec::new();
    let mut end = at;
    loop {
        let close = match bytes[..end].iter().rposition(|byte| !byte.is_ascii_whitespace()) {
            Some(close) if bytes[close] == b']' => close,
            _ => break,
        };
        let Some(open) = opening(bytes, close) else {
            break;
        };
        let hash = bytes[..open].iter().rposition(|byte| !byte.is_ascii_whitespace());
        let Some(hash) = hash.filter(|hash| bytes[*hash] == b'#') else {
            break;
        };
        attrs.push(source.commented[open + 1..close].to_string());
        end = hash;
    }
    attrs
}

/// The inline `mod name {` blocks around the offset `at`, outermost first.
fn inline_modules(bare: &str, at: usize) -> Vec<String> {
    let bytes = bare.as_bytes();
    PATTERNS
        .inline_mod
        .captures_iter(&bare[..at])
        .filter(|module| {
            let open = module.get(0).expect("the match").end() - 1;
            closing(bytes, open).is_some_and(|close| close > at)
        })
        .map(|module| module[1].to_string())
        .collect()
}

/// Where Rust looks for the file of `mod name;` declared in `file`.
fn module_files(file: &Path, name: &str, path: Option<&str>, inline: &[String]) -> Vec<PathBuf> {
    let folder = file.parent().unwrap_or(Path::new(""));
    let stem = file.file_stem().and_then(|stem| stem.to_str()).unwrap_or("");
    let mut base = if matches!(stem, "mod" | "lib" | "main") {
        folder.to_path_buf()
    } else {
        folder.join(stem)
    };
    if let Some(path) = path
        && inline.is_empty()
    {
        return vec![folder.join(path)];
    }
    for module in inline {
        base.push(module);
    }
    match path {
        Some(path) => vec![base.join(path)],
        None => vec![base.join(format!("{name}.rs")), base.join(name).join("mod.rs")],
    }
}

/// Each `mod name;` the file declares: the declared file, and whether the declaration is
/// test-only.
fn declared_modules(root: &Path, source: &Source) -> Vec<(String, bool)> {
    let mut modules = Vec::new();
    for found in PATTERNS.mod_decl.captures_iter(&source.bare) {
        let at = found.get(0).expect("the match").start();
        let attrs = attrs_before(source, at);
        let test_only = source.is_cut(at) || attrs.iter().any(|attr| is_test_attr(attr));
        let path = attrs
            .iter()
            .find_map(|attr| PATTERNS.path_attr.captures(attr).map(|path| path[1].to_string()));
        let inline = inline_modules(&source.bare, at);
        let candidates = module_files(&source.path, &found[1], path.as_deref(), &inline);
        if let Some(file) = candidates.iter().find(|file| file.is_file()) {
            let file = file.canonicalize().unwrap_or_else(|_| file.clone());
            modules.push((relative(root, &file), test_only));
        }
    }
    modules
}

/// Test-only files: by folder or name, then every file a test-only declaration or a test-only
/// file declares, until nothing more is added.
fn test_only_files(root: &Path, sources: &[Source]) -> BTreeSet<String> {
    let declared: Vec<(&str, Vec<(String, bool)>)> = sources
        .iter()
        .map(|source| (source.rel.as_str(), declared_modules(root, source)))
        .collect();
    let mut test_only: BTreeSet<String> = sources
        .iter()
        .map(|source| source.rel.clone())
        .filter(|rel| test_only_by_name(rel))
        .collect();
    loop {
        let before = test_only.len();
        for (parent, modules) in &declared {
            let parent_test_only = test_only.contains(*parent);
            for (module, declared_test_only) in modules {
                if *declared_test_only || parent_test_only {
                    test_only.insert(module.clone());
                }
            }
        }
        if test_only.len() == before {
            return test_only;
        }
    }
}

fn rust_files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut folders = vec![root.to_path_buf()];
    while let Some(folder) = folders.pop() {
        let entries = std::fs::read_dir(&folder).unwrap_or_else(|e| panic!("{}: {e}", folder.display()));
        for entry in entries {
            let path = entry.expect("a folder entry").path();
            let name = path.file_name().and_then(|name| name.to_str()).unwrap_or("");
            if path.is_dir() {
                if name != "target" && !name.starts_with('.') {
                    folders.push(path);
                }
            } else if name.ends_with(".rs") {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

struct Scan {
    hits: BTreeSet<Hit>,
    scanned: usize,
    test_only: BTreeSet<String>,
    sources: Vec<Source>,
}

fn scan(root: &Path) -> Scan {
    let root = root
        .canonicalize()
        .unwrap_or_else(|e| panic!("{}: {e}", root.display()));
    let sources: Vec<Source> = rust_files(&root)
        .iter()
        .map(|path| Source::read(&root, path))
        .collect();
    let test_only = test_only_files(&root, &sources);
    let mut hits = BTreeSet::new();
    let mut scanned = 0;
    for source in sources.iter().filter(|source| !test_only.contains(&source.rel)) {
        scanned += 1;
        hits.extend(hits_in(source));
    }
    Scan {
        hits,
        scanned,
        test_only,
        sources,
    }
}

// ---- The two sealed files ---------------------------------------------------------------------

#[derive(Clone, Copy)]
enum Sealed {
    RunCaller,
    Policy,
}

/// A struct's offset in the squeezed code and its body.
fn struct_body<'a>(source: &'a Source, name: &str) -> Option<(usize, &'a str)> {
    let code = source.squeezed.as_str();
    let pattern = re(&format!(
        r"(?:\bpub\b(?:\s*\([^)]*\))?\s+)?\bstruct\s+{name}\b[^{{;]*\{{"
    ));
    let found = pattern.find(code)?;
    let open = found.end() - 1;
    let close = closing(code.as_bytes(), open)?;
    Some((found.start(), &code[open + 1..close]))
}

/// The last path segment of each name in the derive lists above the struct at `at`.
fn derives(source: &Source, at: usize) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for attr in attrs_before(source, source.origin[at]) {
        let Some(list) = PATTERNS.derive_attr.captures(&attr) else {
            continue;
        };
        for (_, name) in split_top(&list[1]) {
            names.insert(name.trim().rsplit("::").next().unwrap_or("").to_string());
        }
    }
    names
}

/// The `pub` fns of the file, and the fns of its trait impls.
fn public_fns(source: &Source) -> BTreeSet<String> {
    let code = source.squeezed.as_str();
    let mut names: BTreeSet<String> = PATTERNS
        .pub_fn
        .captures_iter(code)
        .map(|found| found[1].to_string())
        .collect();
    for block in PATTERNS.trait_impl_block.find_iter(code) {
        let open = block.end() - 1;
        let close = closing(code.as_bytes(), open).unwrap_or(code.len());
        for (name, _, _) in fn_bodies(code, open, close) {
            names.insert(name);
        }
    }
    names
}

/// Whether `DashboardAdmin {` is built exactly twice, once each inside `run_caller` and
/// `queued_job_caller`.
fn admin_made_in_its_fns(source: &Source) -> bool {
    let code = source.squeezed.as_str();
    let makers: Vec<(usize, usize)> = fn_bodies(code, 0, code.len())
        .into_iter()
        .filter(|(name, _, _)| name == "run_caller" || name == "queued_job_caller")
        .map(|(_, open, close)| (open, close))
        .collect();
    let made: Vec<usize> = PATTERNS
        .admin_brace
        .find_iter(code)
        .map(|found| found.start())
        .filter(|at| !declares(code, *at))
        .collect();
    made.len() == 2
        && made
            .iter()
            .all(|at| makers.iter().any(|(open, close)| (*open..*close).contains(at)))
}

/// What breaks the sealed file's shape; empty when it holds.
fn shape(path: &Path, sealed: Sealed) -> BTreeSet<&'static str> {
    let root = path.parent().expect("a folder");
    let source = Source::read(root, path);
    let code = source.squeezed.as_str();
    let (structs, wanted): (&[&str], &[&str]) = match sealed {
        Sealed::RunCaller => (&["DashboardAdmin"], &RUN_CALLER_FNS),
        Sealed::Policy => (&["LibraryActionPolicy", "Roster"], &POLICY_FNS),
    };
    let mut found = BTreeSet::new();
    for name in structs {
        let Some((at, body)) = struct_body(&source, name) else {
            found.insert(MISSING);
            continue;
        };
        if PATTERNS.pub_word.is_match(body) {
            found.insert(PUBLIC_FIELD);
        }
        let derived = derives(&source, at);
        if derived.contains("Default") || derived.contains("Deserialize") {
            found.insert(DERIVE);
        }
    }
    let wanted: BTreeSet<String> = wanted.iter().map(|name| name.to_string()).collect();
    if public_fns(&source) != wanted {
        found.insert(PUBLIC_FNS);
    }
    if let Sealed::RunCaller = sealed {
        if PATTERNS.pub_run_caller.is_match(code) {
            found.insert(PUBLIC_RUN_CALLER);
        }
        if PATTERNS.trait_for_admin.is_match(code) {
            found.insert(TRAIT_IMPL);
        }
        for block in PATTERNS.admin_impl_block.find_iter(code) {
            let open = block.end() - 1;
            let close = closing(code.as_bytes(), open).unwrap_or(code.len());
            if PATTERNS.self_brace.is_match(&code[open..close]) {
                found.insert(SELF_BUILT);
            }
        }
        if !admin_made_in_its_fns(&source) {
            found.insert(MADE_ELSEWHERE);
        }
    }
    found
}

// ---- The tests --------------------------------------------------------------------------------

static TREE: LazyLock<Scan> = LazyLock::new(|| scan(&Path::new(env!("CARGO_MANIFEST_DIR")).join("..")));

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/policy_guard")
}

/// T-R2y. No scanned file under `crates/` reads a Library actions gate, resolves a run, rebuilds
/// a dashboard caller or writes a journal entry's rehearsal or path except where the rules allow.
/// Fails without the change because the base reads the gates in about 30 files (CONTRACTS 1.7.5),
/// and on any later read that skips the policy.
#[test]
fn nothing_but_a_runs_policy_reads_the_library_actions_gates() {
    let hits: Vec<&Hit> = TREE.hits.iter().collect();
    assert!(hits.is_empty(), "{hits:#?}");
}

/// T-R2y floors. The scan still sees most of the tree, the four files only a declaration makes
/// test-only are found, and every file on the resolver list exists once and still resolves a run,
/// so a stale list fails. Fails without the change because the resolvers hold no `for_run(` at
/// the base.
#[test]
fn the_guard_still_sees_the_tree_it_guards() {
    assert!(TREE.scanned >= SCANNED_FLOOR, "scanned {}", TREE.scanned);
    for file in DECLARED_TEST_ONLY {
        assert!(TREE.test_only.contains(file), "{file} is not test-only");
    }
    for file in RESOLVERS {
        let found: Vec<&Source> = TREE.sources.iter().filter(|source| source.is(file)).collect();
        assert_eq!(found.len(), 1, "{file}");
        assert!(
            PATTERNS.for_run.is_match(&found[0].squeezed),
            "{file} resolves no run"
        );
    }
}

/// T-R2y proves it can fail. The seeded tree holds one file per rule case and must give exactly
/// these 19 hits, and none from its comments, strings, token reads, near-miss names and test-only
/// code. Fails if any rule, pass or test-only rule stops working.
#[test]
fn the_guard_finds_every_seeded_case_and_nothing_else() {
    let seeded = scan(&fixtures().join("scan"));
    let want: BTreeSet<Hit> = [
        ("src/any_cfg.rs", 3, 1),
        ("src/apps_view.rs", 3, 10),
        ("src/deleted_helper.rs", 3, 3),
        ("src/destructure.rs", 3, 6),
        ("src/for_run.rs", 3, 4),
        ("src/getter.rs", 3, 7),
        ("src/impl_for.rs", 2, 8),
        ("src/let_clone.rs", 4, 2),
        ("src/matches.rs", 3, 6),
        ("src/not_test_cfg.rs", 3, 1),
        ("src/param.rs", 2, 2),
        ("src/queued_job.rs", 3, 5),
        ("src/raw_key.rs", 3, 9),
        ("src/raw_section.rs", 3, 9),
        ("src/split_chain.rs", 4, 1),
        ("src/type_alias.rs", 2, 8),
        ("src/unstamped_entry.rs", 3, 11),
        ("src/use_alias.rs", 2, 8),
        ("src/via_dashboard.rs", 3, 5),
    ]
    .into_iter()
    .map(|(file, line, rule)| Hit {
        file: file.to_string(),
        line,
        rule,
    })
    .collect();
    assert_eq!(seeded.hits, want);
    let test_only: BTreeSet<&str> = seeded.test_only.iter().map(String::as_str).collect();
    assert_eq!(
        test_only,
        BTreeSet::from(["src/t.rs", "src/x_tests.rs", "tests/it.rs"])
    );
}

/// T-R2y shape rules. The two sealed files hold their shape, and each seeded copy breaks it: a
/// public field, a `Default` derive, a public constructor that builds `Self`, a public helper.
/// Fails if a shape rule stops seeing its case.
#[test]
fn the_two_sealed_files_keep_their_shape_and_each_seeded_copy_fails() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    assert_eq!(shape(&src.join(RUN_CALLER), Sealed::RunCaller), BTreeSet::new());
    assert_eq!(shape(&src.join(POLICY_MODULE), Sealed::Policy), BTreeSet::new());
    let copies = fixtures().join("shape");
    let copy = |name: &str, file: &str, sealed: Sealed| shape(&copies.join(name).join(file), sealed);
    assert_eq!(
        copy("pub_field", RUN_CALLER, Sealed::RunCaller),
        BTreeSet::from([PUBLIC_FIELD])
    );
    assert_eq!(
        copy("default_derive", RUN_CALLER, Sealed::RunCaller),
        BTreeSet::from([DERIVE])
    );
    assert_eq!(
        copy("self_constructor", RUN_CALLER, Sealed::RunCaller),
        BTreeSet::from([PUBLIC_FNS, SELF_BUILT])
    );
    assert_eq!(
        copy("public_helper", POLICY_MODULE, Sealed::Policy),
        BTreeSet::from([PUBLIC_FNS])
    );
}
