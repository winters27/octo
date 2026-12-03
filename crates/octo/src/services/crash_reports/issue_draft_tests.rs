//! The issue draft against the shared fixtures, the log cut, the heading table and its pins, and
//! the issue forms pin.

use std::path::Path;

use serde_json::Value;
use sha2::{Digest, Sha256};

use super::issue_draft::{
    DraftInput, app_words, build_draft, cut_log, draft_input_for_group, encode_component, looks_like_line,
    looks_like_url,
};
use super::model::{DetailsHeading, Group, HeadingTable, ReportRow, Role, heading_shaped_lines, units};

const CASES_FILE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/src/services/crash_reports/cases.json"
);
const HEADINGS_FILE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/src/services/crash_reports/headings.json"
);
const MODULE_FOLDER: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/src/services/crash_reports");
const DETAILS_BUILDER_FILES: [&str; 1] = ["server_panic.rs"];

fn file_text(path: &str) -> String {
    std::fs::read_to_string(path).expect("a fixture file")
}

fn lf(text: &str) -> String {
    text.strip_prefix('\u{feff}')
        .unwrap_or(text)
        .replace("\r\n", "\n")
}

fn assert_pin(path: &str) {
    let text = lf(&file_text(path));
    let pin = std::fs::read_to_string(format!("{path}.sha256")).expect("the pin");
    assert_eq!(
        hex::encode(Sha256::digest(text.as_bytes())),
        pin.trim(),
        "{path} changed: pin its new hash in its .sha256 file, and copy both files to the apps"
    );
}

/// The fixture generators: a string is itself; `{"repeat", "count", "join"}` is `count` copies of
/// `repeat` with `{i}` as 1..=count, joined (default `\n`); `{"concat": [...]}` is the parts
/// joined with nothing; arrays and other objects expand their members.
fn expand(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(expand).collect()),
        Value::Object(map) => {
            if let Some(Value::String(unit)) = map.get("repeat") {
                let count = map.get("count").and_then(Value::as_u64).unwrap_or(0);
                let join = map.get("join").and_then(Value::as_str).unwrap_or("\n");
                let copies: Vec<String> = (1..=count).map(|i| unit.replace("{i}", &i.to_string())).collect();
                Value::String(copies.join(join))
            } else if let Some(Value::Array(parts)) = map.get("concat") {
                let mut joined = String::new();
                for part in parts {
                    if let Value::String(text) = expand(part) {
                        joined.push_str(&text);
                    }
                }
                Value::String(joined)
            } else {
                Value::Object(
                    map.iter()
                        .map(|(key, member)| (key.clone(), expand(member)))
                        .collect(),
                )
            }
        }
        other => other.clone(),
    }
}

fn login_cost(url: &str) -> usize {
    57 + url.len() + 2 * url.matches('%').count()
}

fn assert_caps(name: &str, url: &str) {
    assert!(url.len() <= 2_000, "{name}: {} characters", url.len());
    assert!(login_cost(url) <= 3_000, "{name}: login cost {}", login_cost(url));
}

fn cases() -> Vec<Value> {
    let document: Value = serde_json::from_str(&lf(&file_text(CASES_FILE))).expect("cases.json is JSON");
    document["cases"].as_array().expect("cases").clone()
}

fn case_input(name: &str) -> DraftInput {
    let case = cases()
        .into_iter()
        .find(|case| case["name"] == name)
        .expect("a case of that name");
    serde_json::from_value(expand(&case["input"])).expect("an input view")
}

#[test]
fn crash_reports_issue_draft_cases() {
    assert_pin(CASES_FILE);
    let document: Value = serde_json::from_str(&lf(&file_text(CASES_FILE))).expect("cases.json is JSON");
    assert_eq!(document["version"], 1);
    for entry in document["appWords"].as_array().expect("appWords") {
        let platform = entry["platform"].as_str().expect("a platform");
        assert_eq!(
            app_words(platform, entry["os"].as_str()),
            entry["words"].as_str().expect("words")
        );
    }
    let all = cases();
    assert!(all.len() >= 28, "{} cases", all.len());
    for case in &all {
        let name = case["name"].as_str().expect("a name");
        let input: DraftInput = serde_json::from_value(expand(&case["input"])).expect("an input view");
        let draft = build_draft(&input);
        let produced = serde_json::to_value(&draft).expect("the draft as JSON");
        let expected = case["output"].as_object().expect("an output");
        assert_eq!(expected.len(), 8, "{name}: every output key");
        for (key, want) in expected {
            let got = &produced[key.as_str()];
            match want {
                Value::String(text) => assert_eq!(got, text, "{name}: {key}"),
                Value::Object(size) => {
                    let text = got.as_str().expect("a string");
                    assert_eq!(
                        size["len"].as_u64().expect("a length"),
                        u64::try_from(units(text)).expect("a length"),
                        "{name}: {key} length"
                    );
                    assert_eq!(
                        size["sha256"].as_str().expect("a hash"),
                        hex::encode(Sha256::digest(text.as_bytes())),
                        "{name}: {key} hash"
                    );
                }
                other => panic!("{name}: {key} is {other}"),
            }
        }
        assert!(units(&draft.clipboard) <= 58_000, "{name}: clipboard");
        assert_eq!(
            format!("{}{}", draft.url_prefix, draft.encoded_body),
            draft.url,
            "{name}: prefix and body make the address"
        );
        assert!(
            draft.clipboard.starts_with('\n'),
            "{name}: starts with a line break"
        );
        if case["maximum"] == true {
            assert_caps(name, &draft.url);
            assert_caps(name, &draft.url_no_copy);
            assert_caps(name, &looks_like_url(&draft, "9999999999", false));
            assert_caps(name, &looks_like_url(&draft, "9999999999", true));
        }
    }
}

#[test]
fn crash_reports_issue_draft_phone_log_budget() {
    let draft = build_draft(&case_input("phone_big_memory_log"));
    let lines: Vec<&str> = draft.clipboard.split('\n').collect();
    let heading = lines
        .iter()
        .position(|line| *line == "Memory log (newest last):")
        .expect("the memory log heading");
    assert_eq!(lines[heading + 1], HeadingTable::embedded().cut_older());
    let crash = lines
        .iter()
        .position(|line| *line == "Last crash (raw):")
        .expect("the crash heading");
    let kept: usize = lines[heading + 2..crash - 1]
        .iter()
        .map(|line| units(line) + 1)
        .sum();
    assert!(kept > 30_000, "{kept} units of log kept");
    assert!(units(&draft.clipboard) <= 58_000);
}

#[test]
fn crash_reports_issue_draft_words_and_cells() {
    let plain = build_draft(&case_input("plain"));
    assert_eq!(plain.repo, "winters27/octo-player");
    assert!(
        plain
            .body
            .ends_with("**Crash details:** Octo copied them to your clipboard. Paste them below.\n")
    );
    assert!(!plain.clipboard.contains("<details>"));
    let with_log = build_draft(&case_input("single_report_with_log"));
    assert!(
        with_log
            .body
            .contains("The whole log is also a .txt file on this crash's page in Octo")
    );
    assert!(with_log.clipboard.ends_with("\n\n</details>"));
    let url_no_copy_body = with_log.url_no_copy.replacen(&with_log.url_prefix, "", 1);
    assert!(url_no_copy_body.contains(&encode_component(
        "Copy them from this crash's page in Octo and paste them below. The whole log is also a .txt file there, if you want to attach it."
    )));
    let server = build_draft(&case_input("server_panic"));
    assert_eq!(server.repo, "winters27/octo");
    let cells = build_draft(&case_input("markup_and_pipes_in_cells"));
    assert!(cells.clipboard.contains("| App | `Android 1.14.0\\|beta` |"));
    assert!(
        cells
            .clipboard
            .contains("| Device | `<b>Pixel & \"Co\"</b> \\| model X second line` |")
    );
    assert!(cells.clipboard.contains("| Versions | `1.14.0\\|beta, 1.13.0` |"));
    let unknown = build_draft(&case_input("unknown_cells"));
    assert!(unknown.clipboard.contains("| App | `Android unknown` |"));
    assert!(unknown.clipboard.contains("| Versions | `unknown` |"));
    let group = build_draft(&case_input("group_over_days"));
    assert!(
        group
            .clipboard
            .contains("| Seen | 12 times, 2026-11-20 to 2026-12-03 |")
    );
    assert!(
        group
            .clipboard
            .contains("| Versions | `1.14.0, 1.13.2, 1.13.1` |")
    );
    let same_day = build_draft(&case_input("same_day_group"));
    assert!(same_day.clipboard.contains("| Seen | 3 times, 2026-12-03 |"));
    assert_eq!(looks_like_line("31"), "This looks like #31 again.\n\n");
    let looks = looks_like_url(&plain, "31", false);
    assert!(looks.starts_with(&plain.url_prefix));
    assert!(looks.contains(&encode_component("This looks like #31 again.\n\n")));
    assert!(looks.ends_with(&plain.encoded_body));
}

#[test]
fn crash_reports_encode_component() {
    assert_eq!(encode_component("a b/\u{e9}~-._*"), "a%20b%2F%C3%A9~-._%2A");
    assert_eq!(encode_component("\u{1F3B5}"), "%F0%9F%8E%B5");
    assert_eq!(encode_component(""), "");
}

#[test]
fn crash_reports_draft_input_for_group() {
    let row = ReportRow {
        id: "id".into(),
        received_at: 1_796_299_200_000,
        happened_at: "2026-12-03T11:00:00Z".into(),
        app_version: "1.14.1".into(),
        build: "1141".into(),
        system: "Android 15, Pixel 8".into(),
        user: "alex".into(),
        bytes: 5,
        text: true,
    };
    let group = Group {
        signature: "a1b2c3d4e5f60718".into(),
        platform: "android".into(),
        os: None,
        kind: "crash".into(),
        title: "Android 1.14.1: X in Y.z".into(),
        problem: "X".into(),
        place: "Y.z".into(),
        message: None,
        top: vec!["X".into()],
        first_seen: 1_796_299_200_000 - 86_400_000,
        last_seen: 1_796_299_200_000,
        count: 4,
        versions: vec!["1.14.1".into(), "1.14.0".into()],
        systems: vec![],
        people: vec![],
        reports: vec![row],
        issue: None,
        opened_on_github_at: None,
    };
    let input = draft_input_for_group(&group, Some("log".into()));
    assert_eq!(input.first_seen, "2026-12-02");
    assert_eq!(input.last_seen, "2026-12-03");
    assert_eq!(input.app_version, "1.14.1");
    assert_eq!(input.build, "1141");
    assert_eq!(input.system, "Android 15, Pixel 8");
    assert_eq!(input.count, 4);
    assert_eq!(input.log.as_deref(), Some("log"));
}

// ---------------------------------------------------------------------------------------------
// The log cut
// ---------------------------------------------------------------------------------------------

fn small_table() -> HeadingTable {
    HeadingTable::parse(
        r#"{"version":1,"total":58000,"budgets":{"head":60,"crash":100,"history":80},
        "cut":{"rest":"(cut rest)","older":"(older cut)"},
        "headings":{"Server:":"head","Crash:":"crash","Other threads:":"crash","Last launches (newest last):":"history","Log (newest last):":"log"}}"#,
    )
    .expect("a small table")
}

fn cost(line: &str) -> i64 {
    i64::try_from(units(line)).expect("a length") + 1
}

#[test]
fn crash_reports_cut_log_keeps_a_text_that_fits_in_document_order() {
    let table = small_table();
    let text = "h1\nh2\n\nCrash:\nc1\nc2\n\nLog (newest last):\nm1\nm2\nm3";
    assert_eq!(cut_log(text, 1_000, &table), text);
    let trailing = format!("{text}\n\n");
    assert_eq!(cut_log(&trailing, 1_000, &table), text);
}

#[test]
fn crash_reports_cut_log_sections_by_exact_headings_only() {
    let table = small_table();
    let text = "Crash:\nCaused by: x\nBacktrace:\nLog (newest last):\nL:\nm1";
    let out = cut_log(text, 1_000, &table);
    assert_eq!(out, text);
    let sections_text = "Crash: \nnot a heading\nCrash:\nreal";
    assert_eq!(cut_log(sections_text, 1_000, &table), sections_text);
}

#[test]
fn crash_reports_cut_log_without_a_heading_gets_the_whole_budget() {
    let table = small_table();
    let lines: Vec<String> = (1..=40).map(|i| format!("plain line {i}")).collect();
    let text = lines.join("\n");
    let out = cut_log(&text, 300, &table);
    let used: i64 = out.split('\n').map(cost).sum();
    assert!(used <= 301, "{used}");
    assert!(out.ends_with("\n(cut rest)"));
    assert!(out.starts_with("plain line 1\nplain line 2\n"));
    assert!(
        out.split('\n').count() > 10,
        "more than the head budget of 60 units"
    );
}

#[test]
fn crash_reports_cut_log_cuts_an_overlong_first_line_inside_it() {
    let table = small_table();
    let text = "x".repeat(500);
    let out = cut_log(&text, 100, &table);
    let lines: Vec<&str> = out.split('\n').collect();
    assert_eq!(lines.last().copied(), Some("(cut rest)"));
    assert_eq!(lines.len(), 2);
    assert_eq!(units(lines[0]), 100 - 11 - 1);
    let wide = "\u{1F3B5}".repeat(100);
    let out = cut_log(&wide, 41, &table);
    let first = out.split('\n').next().expect("a first line");
    assert!(units(first).is_multiple_of(2), "never inside a surrogate pair");
    assert!(first.chars().all(|c| c == '\u{1F3B5}'));
}

#[test]
fn crash_reports_cut_log_each_role_by_its_budget() {
    let table = small_table();
    let head: Vec<String> = (1..=10).map(|i| format!("head line {i:02}")).collect();
    let text = format!(
        "{}\n\nCrash:\nboom\n\nLog (newest last):\nm1\nm2",
        head.join("\n")
    );
    let out = cut_log(&text, 10_000, &table);
    let head_part: Vec<&str> = out
        .split("\nCrash:")
        .next()
        .expect("the head")
        .split('\n')
        .collect();
    let head_used: i64 = head_part.iter().map(|line| cost(line)).sum();
    assert!(head_used <= 60, "head used {head_used}");
    assert_eq!(head_part.last().copied(), Some("(cut rest)"));
    assert!(out.contains("\nCrash:\nboom\n"));
    assert!(out.ends_with("Log (newest last):\nm1\nm2"));

    let crash: Vec<String> = (1..=30).map(|i| format!("frame {i:02}")).collect();
    let text = format!(
        "Crash:\n{}\nOther threads:\nt1\n\nLog (newest last):\nm1",
        crash.join("\n")
    );
    let out = cut_log(&text, 10_000, &table);
    let crash_part: Vec<&str> = out
        .split("\nLog (newest last):")
        .next()
        .expect("the crash")
        .split('\n')
        .collect();
    let crash_used: i64 = crash_part.iter().map(|line| cost(line)).sum();
    assert!(crash_used <= 100, "crash used {crash_used}");
    assert!(
        !out.contains("Other threads:"),
        "the shared budget is spent before the second heading"
    );
    assert!(out.contains("(cut rest)"));

    let launches: Vec<String> = (1..=12).map(|i| format!("launch number {i:02}")).collect();
    let text = format!(
        "Last launches (newest last):\n{}\n\nLog (newest last):\nm1",
        launches.join("\n")
    );
    let out = cut_log(&text, 10_000, &table);
    let history_part: Vec<&str> = out
        .split("\nLog (newest last):")
        .next()
        .expect("the history")
        .split('\n')
        .collect();
    let history_used: i64 = history_part.iter().map(|line| cost(line)).sum();
    assert!(history_used <= 80, "history used {history_used}");
    assert!(out.starts_with("Last launches (newest last):\nlaunch number 01\n"));
}

#[test]
fn crash_reports_cut_log_keeps_the_newest_log_lines_after_a_cut_line() {
    let table = small_table();
    let body: Vec<String> = (1..=6).map(|i| format!("line{i}")).collect();
    let text = format!("Log (newest last):\n{}", body.join("\n"));
    let budget = cost("Log (newest last):") + cost("(older cut)") + 3 * cost("line1");
    let out = cut_log(&text, budget, &table);
    assert_eq!(out, "Log (newest last):\n(older cut)\nline4\nline5\nline6");

    let single = "Log (newest last):\nabcdefghijklmnopqrst".to_string();
    let budget = cost("Log (newest last):") + cost("(older cut)") + 6;
    let out = cut_log(&single, budget, &table);
    assert_eq!(out, "Log (newest last):\n(older cut)\npqrst");

    let fits = cut_log(&text, 10_000, &table);
    assert_eq!(fits, text);
    let tiny = cut_log(&text, cost("Log (newest last):") + 3, &table);
    assert_eq!(tiny, "Log (newest last):");
    assert_eq!(cut_log(&text, 5, &table), "");
}

#[test]
fn crash_reports_cut_log_gives_the_log_what_the_other_roles_leave() {
    let table = small_table();
    let crash: Vec<String> = (1..=40).map(|i| format!("frame {i:02}")).collect();
    let log: Vec<String> = (1..=40).map(|i| format!("memory {i:02}")).collect();
    let text = format!(
        "Log (newest last):\n{}\n\nCrash:\n{}",
        log.join("\n"),
        crash.join("\n")
    );
    let out = cut_log(&text, 300, &table);
    let used: i64 = out.split('\n').map(cost).sum();
    assert!(used <= 301, "{used}");
    let log_at = out.find("Log (newest last):").expect("the log heading");
    let crash_at = out.find("\nCrash:").expect("the crash heading");
    assert!(log_at < crash_at, "document order");
    assert!(out.contains("memory 40"), "the newest log line is kept");
    assert!(!out.contains("memory 01"));
}

// ---------------------------------------------------------------------------------------------
// The heading table
// ---------------------------------------------------------------------------------------------

#[test]
fn crash_reports_headings_json_matches_pin() {
    assert_pin(HEADINGS_FILE);
}

#[test]
fn crash_reports_headings_table_parses() {
    let table = HeadingTable::embedded();
    assert_eq!(table.total(), 58_000);
    assert_eq!(table.budget(Role::Head), Some(2_000));
    assert_eq!(table.budget(Role::Crash), Some(30_000));
    assert_eq!(table.budget(Role::History), Some(6_000));
    assert_eq!(table.budget(Role::Log), None);
    assert_eq!(table.cut_rest(), "(cut, the .txt file has the rest)");
    assert_eq!(table.cut_older(), "(older lines cut, the .txt file has them)");
    let expected = [
        ("Octo desktop:", Role::Head),
        ("Server:", Role::Head),
        ("Last crash (raw):", Role::Crash),
        ("Crash:", Role::Crash),
        ("Panic:", Role::Crash),
        ("Other threads:", Role::Crash),
        ("Last launches (newest last):", Role::History),
        ("Exits (last report):", Role::History),
        ("Memory log (newest last):", Role::Log),
        ("Log (newest last):", Role::Log),
    ];
    assert_eq!(table.headings().count(), expected.len());
    for (heading, role) in expected {
        assert_eq!(table.role_of(heading), Some(role), "{heading}");
    }
    assert_eq!(table.role_of("Crash"), None);
    assert_eq!(table.role_of("crash:"), None);
    assert_eq!(table.role_of(" Crash:"), None);
    assert!(HeadingTable::parse("{}").is_none());
    assert!(
        HeadingTable::parse(
            r#"{"version":1,"total":1,"budgets":{"head":1,"crash":1,"history":1},"cut":{"rest":"a","older":"b"},"headings":{"X:":"nonsense"}}"#
        )
        .is_none()
    );
    assert!(
        HeadingTable::parse(
            r#"{"version":2,"total":1,"budgets":{"head":1,"crash":1,"history":1},"cut":{"rest":"a","older":"b"},"headings":{}}"#
        )
        .is_none()
    );
}

#[test]
fn crash_reports_headings_cover_server_details() {
    let table = HeadingTable::embedded();
    let expected = [
        (DetailsHeading::Server, Role::Head),
        (DetailsHeading::Panic, Role::Crash),
        (DetailsHeading::ServerLog, Role::Log),
    ];
    assert_eq!(DetailsHeading::ALL.len(), expected.len());
    let mut text = String::new();
    for (heading, role) in expected {
        assert_eq!(table.role_of(heading.line()), Some(role), "{}", heading.line());
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(heading.line());
        text.push_str("\nsome line\n");
    }
    let found = heading_shaped_lines(&text);
    assert_eq!(found.len(), expected.len());
    for line in found {
        assert!(table.role_of(line).is_some(), "{line} is not in headings.json");
    }
}

#[test]
fn crash_reports_heading_shaped_lines() {
    let text =
        "Server:\nOcto 1\nup 2:\n\nPanic:\nthread x: boom:\nPanic message:\n\nLog (newest last):\nWARN a: b";
    assert_eq!(
        heading_shaped_lines(text),
        vec!["Server:", "Panic:", "Log (newest last):"]
    );
    assert!(heading_shaped_lines("no heading here").is_empty());
    assert_eq!(heading_shaped_lines("Only:"), vec!["Only:"]);
}

fn literal_heading_lines(source: &str) -> Vec<String> {
    let production = source.split("#[cfg(test)]").next().unwrap_or_default();
    production
        .lines()
        .filter(|line| line.contains(":\""))
        .map(str::to_string)
        .collect()
}

#[test]
fn crash_reports_headings_only_through_the_enum() {
    assert_eq!(
        literal_heading_lines("let h = \"Panic:\";"),
        vec!["let h = \"Panic:\";".to_string()]
    );
    assert!(literal_heading_lines("let h = DetailsHeading::Panic.line();").is_empty());
    assert!(literal_heading_lines("// \"Panic:\"\n#[cfg(test)]\nlet t = \"Panic:\";").len() == 1);
    assert!(Path::new(MODULE_FOLDER).join("model.rs").is_file());
    for file in DETAILS_BUILDER_FILES {
        if let Ok(source) = std::fs::read_to_string(Path::new(MODULE_FOLDER).join(file)) {
            let hits = literal_heading_lines(&source);
            assert!(hits.is_empty(), "{file} writes a heading as a literal: {hits:?}");
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The issue forms pin
// ---------------------------------------------------------------------------------------------

fn disables_blank_issues(yaml: &str) -> bool {
    yaml.lines().any(|line| {
        let content = line.split('#').next().unwrap_or_default();
        let squeezed: String = content
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '"' && *c != '\'')
            .collect::<String>()
            .to_ascii_lowercase();
        matches!(
            squeezed.as_str(),
            "blank_issues_enabled:false" | "blank_issues_enabled:no" | "blank_issues_enabled:off"
        )
    })
}

#[test]
fn crash_reports_blank_issues_allowed() {
    assert!(disables_blank_issues("blank_issues_enabled: false\n"));
    assert!(disables_blank_issues(
        "contact_links: []\nblank_issues_enabled: \"False\" # no forms\n"
    ));
    assert!(disables_blank_issues("  blank_issues_enabled: no"));
    assert!(!disables_blank_issues("blank_issues_enabled: true\n"));
    assert!(!disables_blank_issues("# blank_issues_enabled: false\n"));
    assert!(!disables_blank_issues("contact_links: []\n"));

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    assert!(
        root.join("Cargo.toml").is_file() && root.join(".github").join("workflows").is_dir(),
        "the repository root was not found from the crate folder, so the pin would pass for nothing"
    );
    let config = root.join(".github").join("ISSUE_TEMPLATE").join("config.yml");
    match std::fs::read_to_string(&config) {
        Ok(text) => assert!(
            !disables_blank_issues(&text),
            "{} sets blank_issues_enabled: false, which drops the prefilled new-issue link",
            config.display()
        ),
        Err(error) => assert_eq!(error.kind(), std::io::ErrorKind::NotFound, "{error}"),
    }
}
