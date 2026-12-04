use serde::Deserialize;

use super::entity_table::{ENTITIES, LONGEST_NAME};
use super::token::unescape;
use super::{sanitize_bytes, sanitize_text, ugc_sanitize, unescape_string, valid_url};

#[derive(Deserialize)]
struct Case {
    #[serde(rename = "in")]
    input: String,
    out: Option<String>,
    panic: Option<serde_json::Value>,
}

fn golden_cases() -> Vec<Case> {
    let text = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/testdata/lyrics/sanitize-v0.65.0.json"
    ))
    .expect("testdata/lyrics/sanitize-v0.65.0.json is readable");
    serde_json::from_str(&text).expect("sanitize-v0.65.0.json is a JSON array of cases")
}

#[test]
fn sanitize_text_matches_navidrome_v0_65_0() {
    let cases = golden_cases();
    assert!(
        cases.len() >= 100,
        "sanitize-v0.65.0.json holds {} cases, expected at least 100",
        cases.len()
    );
    let mut failures = Vec::new();
    for case in &cases {
        let actual = sanitize_text(&case.input);
        match (&case.out, &case.panic) {
            (Some(expected), None) if *expected == actual => {}
            (Some(expected), None) => failures.push(format!(
                "input    {:?}\n  expected {expected:?}\n  actual   {actual:?}",
                case.input
            )),
            _ => failures.push(format!(
                "input    {:?}\n  expected a Go panic ({:?})\n  actual   {actual:?}",
                case.input, case.panic
            )),
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} sanitize cases differ; the first 5:\n{}",
        failures.len(),
        cases.len(),
        failures
            .iter()
            .take(5)
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[test]
fn utf8_input_gives_utf8_output() {
    for case in golden_cases() {
        let out = sanitize_bytes(case.input.as_bytes());
        assert!(
            std::str::from_utf8(&out).is_ok(),
            "the output for {:?} is not UTF-8: {out:?}",
            case.input
        );
    }
}

#[test]
fn policy_output_holds_ampersands_only_in_escapes() {
    const ESCAPES: [&[u8]; 6] = [b"&amp;", b"&#39;", b"&lt;", b"&gt;", b"&#34;", b"&#13;"];
    for case in golden_cases() {
        let policed = ugc_sanitize(case.input.as_bytes());
        for (at, _) in policed.iter().enumerate().filter(|&(_, &b)| b == b'&') {
            assert!(
                ESCAPES.iter().any(|escape| policed[at..].starts_with(escape)),
                "the policy output for {:?} holds a bare &: {:?}",
                case.input,
                String::from_utf8_lossy(&policed)
            );
        }
    }
}

#[test]
fn bytes_that_are_not_utf8_pass_through() {
    assert_eq!(sanitize_bytes(b"a\xffb"), b"a\xffb");
    assert_eq!(
        sanitize_bytes(b"<span lang=\"\xffen\">x</span>"),
        b"<span lang=\"\xffen\">x</span>"
    );
    // Go's regexp reads the invalid byte as U+FFFD, which `Paragraph` does not allow.
    assert_eq!(sanitize_bytes(b"<p title=\"a\xffb\">x</p>"), b"<p>x</p>");
}

#[test]
fn blank_input_is_returned_as_is() {
    assert_eq!(sanitize_text(" \t\n"), " \t\n");
    assert_eq!(sanitize_text("\u{a0}"), "\u{a0}");
}

#[test]
fn usemap_allows_the_character_go_case_folds_into_letters() {
    assert_eq!(
        sanitize_text("<img src=\"a.png\" usemap=\"#\u{345}x\">"),
        "<img src=\"a.png\" usemap=\"#\u{345}x\">"
    );
}

#[test]
fn urls_with_white_space_other_schemes_or_nothing_are_refused() {
    assert_eq!(valid_url(b"data:image/png;base64,iVBO Rw0K"), None);
    assert_eq!(valid_url(b"javascript:alert(1)"), None);
    assert_eq!(valid_url(b"   "), None);
    assert_eq!(
        valid_url(b" https://example.com/a "),
        Some(b"https://example.com/a".to_vec())
    );
}

#[test]
fn std_and_x_net_unescape_keep_their_own_numeric_rules() {
    // Go's std `html` reads "&#x;" as a reference to 0, so U+FFFD; x/net/html needs a digit.
    assert_eq!(unescape_string(b"&#x;"), "\u{FFFD}".as_bytes());
    assert_eq!(unescape(b"&#x;", false), b"&#x;");
    // Go's std `html` wraps the value in an int32, so 2^32 + 65 is "A".
    assert_eq!(unescape_string(b"&#4294967361;"), b"A");
    // x/net/html stops growing the value past U+10FFFF, so U+FFFD.
    assert_eq!(unescape(b"&#4294967361;", false), "\u{FFFD}".as_bytes());
}

#[test]
fn entity_table_is_sorted_and_matches_go_constants() {
    assert_eq!(ENTITIES.len(), 2231);
    assert!(
        ENTITIES
            .windows(2)
            .all(|pair| pair[0].0.as_bytes() < pair[1].0.as_bytes()),
        "ENTITIES must be ordered by name bytes with no repeats"
    );
    assert!(
        ENTITIES
            .iter()
            .all(|(_, value)| matches!(value.chars().count(), 1 | 2))
    );
    let longest_without_semicolon = ENTITIES
        .iter()
        .filter(|(name, _)| !name.ends_with(';'))
        .map(|(name, _)| name.len())
        .max();
    assert_eq!(longest_without_semicolon, Some(LONGEST_NAME));
    assert_eq!(LONGEST_NAME, 6);
}
