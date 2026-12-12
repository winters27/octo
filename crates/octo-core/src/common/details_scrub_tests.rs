use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use super::*;

const SHARED_CASES: &str = include_str!("details_scrub/scrub-cases.txt");
const SHARED_PIN: &str = include_str!("details_scrub/scrub-cases.txt.sha256");
const SERVER_CASES: &str = include_str!("details_scrub/server-scrub-cases.txt");

/// Decodes the case files' escapes: `\n`, `\r`, `\\` and `\u{X}`.
fn decode(raw: &str) -> String {
    let mut out = String::new();
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            Some('u') => {
                assert_eq!(chars.next(), Some('{'), "bad escape in {raw}");
                let hex: String = chars.by_ref().take_while(|&h| h != '}').collect();
                let code = u32::from_str_radix(&hex, 16).expect("hex code point");
                out.push(char::from_u32(code).expect("scalar value"));
            }
            other => panic!("bad escape {other:?} in {raw}"),
        }
    }
    out
}

fn value<'a>(line: &'a str, key: &str) -> &'a str {
    line.strip_prefix(key)
        .and_then(|rest| rest.strip_prefix(": "))
        .unwrap_or_else(|| panic!("wanted `{key}: ` in `{line}`"))
}

fn blocks(file: &str) -> Vec<Vec<&str>> {
    let mut out: Vec<Vec<&str>> = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    for line in file.split('\n') {
        if line.starts_with('#') {
            continue;
        }
        if line.is_empty() {
            if !current.is_empty() {
                out.push(std::mem::take(&mut current));
            }
        } else {
            current.push(line);
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

fn profile(block: &[&str]) -> Config {
    let mut config = Config::default();
    for line in block.iter().skip(1) {
        let key = line.split(": ").next().unwrap_or("");
        let v = value(line, key).to_string();
        match key {
            "server" => config.needles.push(format!("server:{v}")),
            "user" => config.needles.push(format!("user:{v}")),
            "folder" => config.folders.push(v),
            "heading" => config.headings.push(v),
            "mode" => {
                config.mode = match v.as_str() {
                    "app" => Mode::App,
                    "upload" => Mode::Upload,
                    "server" => Mode::Server,
                    other => panic!("mode {other}"),
                }
            }
            other => panic!("profile line {other}"),
        }
    }
    config
}

fn filter_case(block: &[&str]) -> Option<String> {
    let mut candidates = Candidates::default();
    let mut model = String::new();
    let mut os_id: Option<String> = None;
    let mut keep: Vec<String> = Vec::new();
    for line in block {
        let key = line.split(": ").next().unwrap_or("");
        let v = value(line, key).to_string();
        match key {
            "filter-server" => candidates.servers.push(v),
            "filter-user" => candidates.users.push(v),
            "filter-device" => candidates.devices.push(v),
            "filter-computer" => candidates.computers.push(v),
            "filter-model" => model = v,
            "filter-os-id" => os_id = Some(v),
            "keep-server" => keep.push(format!("server:{v}")),
            "keep-user" => keep.push(format!("user:{v}")),
            other => panic!("filter line {other}"),
        }
    }
    let got = needles_from(&candidates, &model, os_id.as_deref());
    (got != keep).then(|| format!("filter\n want {keep:?}\n got  {got:?}"))
}

/// Runs a case file; returns how many cases ran and a description of each that failed.
fn run_cases(file: &str) -> (usize, Vec<String>) {
    let mut config = Config::default();
    let mut ran = 0usize;
    let mut failed: Vec<String> = Vec::new();
    for block in blocks(file) {
        let first = block.first().copied().unwrap_or("");
        if first.starts_with("profile:") {
            config = profile(&block);
            continue;
        }
        ran += 1;
        if first.starts_with("filter-") {
            failed.extend(filter_case(&block));
            continue;
        }
        let kind = first.split(": ").next().unwrap_or("");
        let second = block.get(1).copied().unwrap_or("");
        let (input, want, got) = match kind {
            "in" => {
                let input = value(first, "in").to_string();
                (
                    input.clone(),
                    value(second, "out").to_string(),
                    text_with(&input, &config),
                )
            }
            "in-lines" => {
                let input = decode(value(first, "in-lines"));
                let want = decode(value(second, "out-lines"));
                let got = text_with(&input, &config);
                (input, want, got)
            }
            "tail-in-lines" => {
                let input = decode(value(first, "tail-in-lines"));
                let want = decode(value(second, "tail-out-lines"));
                let got = server_tail(&input, &config.needles, &config.folders, None);
                (input, want, got)
            }
            other => panic!("case kind {other}"),
        };
        if got != want {
            failed.push(format!("in:   {input:?}\n want {want:?}\n got  {got:?}"));
        }
    }
    (ran, failed)
}

#[test]
fn shared_cases_pass() {
    let (ran, failed) = run_cases(SHARED_CASES);
    assert!(ran >= 140, "only {ran} shared cases ran");
    assert!(
        failed.is_empty(),
        "{} failed:\n{}",
        failed.len(),
        failed.join("\n")
    );
}

#[test]
fn server_cases_pass() {
    let (ran, failed) = run_cases(SERVER_CASES);
    assert!(ran >= 45, "only {ran} server cases ran");
    assert!(
        failed.is_empty(),
        "{} failed:\n{}",
        failed.len(),
        failed.join("\n")
    );
}

#[test]
fn shared_cases_match_their_pin() {
    let digest = hex::encode(Sha256::digest(SHARED_CASES.as_bytes()));
    assert!(!SHARED_CASES.contains('\r'), "scrub-cases.txt must be LF only");
    assert_eq!(SHARED_PIN.split_whitespace().next(), Some(digest.as_str()));
}

#[test]
fn every_pattern_compiles() {
    assert_eq!(broken_patterns(), Vec::<&str>::new());
}

#[test]
fn a_pattern_that_cannot_finish_removes_the_line() {
    let rule = limited_rule();
    assert!(rule.is_some(), "the limited rule must build");
    let line = "xxxxxxxxxxy".to_string();
    assert!(swap(rule.as_ref(), line.clone(), "<ip>").is_err());
    assert_eq!(finish(Err(Gone)), REMOVED);
    assert_eq!(finish(Ok(line.clone())), line);
}

#[test]
fn source_never_calls_the_panicking_replacements() {
    let source = include_str!("details_scrub.rs");
    for call in [
        concat!(".replace", "n("),
        concat!(".unwrap", "()"),
        concat!(".expect", "("),
    ] {
        let bare = source
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .any(|line| {
                // try_replacen is the one allowed spelling
                line.contains(call) && !line.contains("try_replacen")
            });
        assert!(!bare, "details_scrub.rs calls {call}");
    }
}

fn rust_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn only_the_scrub_uses_fancy_regex_and_calls_it_safely() {
    let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    for entry in std::fs::read_dir(&crates).expect("crates folder").flatten() {
        rust_files(&entry.path().join("src"), &mut files);
    }
    assert!(
        files.len() > 100,
        "only {} .rs files found; wrong root?",
        files.len()
    );
    let needle = concat!("fancy", "_regex::");
    let mut users: Vec<String> = Vec::new();
    for file in &files {
        let source = std::fs::read_to_string(file).expect("readable source");
        if !source.contains(needle) {
            continue;
        }
        let name = file
            .strip_prefix(&crates)
            .expect("under crates")
            .to_string_lossy()
            .replace('\\', "/");
        for call in [
            concat!(".replace", "n("),
            concat!(".unwrap", "()"),
            concat!(".expect", "("),
        ] {
            let bare = source
                .lines()
                .filter(|line| !line.trim_start().starts_with("//"))
                .any(|line| line.contains(call) && !line.contains("try_replacen"));
            assert!(!bare, "{name} calls {call}");
        }
        users.push(format!("crates/{name}"));
    }
    users.sort();
    assert_eq!(
        users,
        ["crates/octo-core/src/common/details_scrub.rs"],
        "a new fancy-regex user must add itself here and get its own bare-call check"
    );
}

#[test]
fn lines_split_on_every_break_kind() {
    assert_eq!(
        split_lines("a\r\nb\rc\nd\u{85}e\u{2028}f\u{2029}g"),
        ["a", "b", "c", "d", "e", "f", "g"]
    );
    assert_eq!(split_lines("a\n"), ["a", ""]);
    assert_eq!(split_lines(""), [""]);
    assert_eq!(split_lines("a\u{0C}b"), ["a\u{0C}b"]);
    assert_eq!(text("a\r\nb\u{2028}c", &[]), "a\nb\nc");
}

#[test]
fn clean_folder_wants_a_rooted_folder_with_a_level() {
    assert_eq!(clean_folder(" /srv/media/ ").as_deref(), Some("/srv/media"));
    assert_eq!(
        clean_folder("D:\\Kept Songs\\").as_deref(),
        Some("D:\\Kept Songs")
    );
    assert_eq!(clean_folder("\\\\nas\\music").as_deref(), Some("\\\\nas\\music"));
    for bad in ["/", "", "relative/path", "C:\\", "C:", "\\\\"] {
        assert_eq!(clean_folder(bad), None, "{bad}");
    }
}

#[test]
fn known_values_filter_by_length_and_code_words() {
    assert!(usable("Zoë"));
    assert!(!usable("bw"));
    assert!(!usable("Octo"));
    assert!(!usable("  SERVER "));
    let c = Candidates {
        servers: vec!["music.example.com".into(), "10.0.0.5".into()],
        users: vec!["Brandon".into(), "bw".into(), "brandon".into()],
        devices: vec![
            "Pixel 8 Pro".into(),
            "Pixel".into(),
            "iPhone".into(),
            "Octo for Windows".into(),
        ],
        computers: vec!["DESKTOP-1".into(), "ubuntu-box".into()],
    };
    assert_eq!(
        needles_from(&c, "Pixel 8 Pro", Some("ubuntu-box")),
        [
            "server:music.example.com",
            "server:example.com",
            "server:10.0.0.5",
            "user:Brandon",
            "user:DESKTOP-1"
        ]
    );
}

#[test]
fn a_huge_line_with_many_known_values_is_quick() {
    let needles: Vec<String> = (0..60).map(|i| format!("user:person{i:02}name")).collect();
    let mut line = String::new();
    while line.len() < 400_000 {
        line.push_str("word person07name /storage/emulated/0/Music/a.flac 10.0.0.1 and more text ");
    }
    let start = Instant::now();
    let out = text(&line, &needles);
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "took {:?}",
        start.elapsed()
    );
    assert!(!out.contains("person07name"));
    assert!(!out.contains("10.0.0.1"));
}

#[test]
fn no_hit_leaves_the_text_alone() {
    let plain = "nothing to see here: a 4 b";
    assert_eq!(text(plain, &["user:Zoë".to_string()]), plain);
}

const CODE: &str = "ABCDE-FGHJK-LMNPQ-RSTUV";

/// T-R6h. Fails without the change because `mask_recovery_codes` does not exist.
#[test]
fn the_printed_code_and_a_long_current_one_are_masked() {
    assert_eq!(
        mask_recovery_codes(&format!("sign in with {CODE} now"), None),
        "sign in with [recovery code] now"
    );
    let long = "ABCDEFGHJKLMNPQRSTUV";
    assert_eq!(long.len(), 20);
    assert_eq!(
        mask_recovery_codes(&format!("typed {long} here"), Some(long)),
        "typed [recovery code] here"
    );
    assert_eq!(
        mask_recovery_codes("the music folder is empty", Some("music")),
        "the music folder is empty"
    );
    for kept in [
        "commit 3f786850e387550fdab836ed7e6dc881de23001b",
        "id 550E8400-E29B-41D4-A716-446655440000",
        "lower abcde-fghjk-lmnpq-rstuv",
        "spaced ABCDE FGHJK LMNPQ RSTUV",
        "WARN skipped peer: these peers never share files",
        "Never Watch Every Track",
    ] {
        assert_eq!(mask_recovery_codes(kept, Some(CODE)), kept);
    }
}

/// T-R6f, the builders. Fails without the change because they take no code and leave it in.
#[test]
fn every_server_builder_masks_the_code_and_the_app_scrub_does_not() {
    let line = format!("2026-12-03T10:00:01Z WARN octo::a: opened with {CODE}");
    for out in [
        server_tail(&line, &[], &[], None),
        server_text_in(&line, &[], &[], None),
        server_text(&line, &[]),
        upload_text(&line, &[], None),
    ] {
        assert!(!out.contains(CODE), "{out}");
        assert!(out.contains(RECOVERY_MARK), "{out}");
    }
    let long = "ABCDEFGHJKLMNPQRSTUV";
    let typed = format!("2026-12-03T10:00:01Z WARN octo::a: typed {long}");
    let out = server_tail(&typed, &[], &[], Some(long));
    assert!(!out.contains(long), "{out}");
    assert!(out.contains(RECOVERY_MARK), "{out}");
    // The apps' own scrub runs the shared cases, which know nothing of the server's code.
    assert!(text(&line, &[]).contains(CODE));
}
