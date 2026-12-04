//! `url::parse` and `Url::to_go_string` against Go 1.27's `net/url` over its own test URLs and
//! seeded mutations of them (`testdata/lyrics/url-go1.27.json`).

use serde_json::Value;

use super::parse;
use crate::lyrics::go::decode_rune;

/// Go bytes as Go's JSON encoder hands them over: each invalid byte becomes U+FFFD.
fn go_text(bytes: &[u8]) -> String {
    let mut out = String::new();
    let mut rest = bytes;
    while !rest.is_empty() {
        let (c, size) = decode_rune(rest);
        out.push(c);
        rest = &rest[size..];
    }
    out
}

fn text(case: &Value, key: &str) -> String {
    case[key]
        .as_str()
        .unwrap_or_else(|| panic!("{key} is text in {case}"))
        .to_owned()
}

#[test]
fn parse_and_string_follow_go() {
    let golden = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/testdata/lyrics/url-go1.27.json"
    ))
    .expect("the url golden reads");
    let cases: Vec<Value> = serde_json::from_str(&golden).expect("the url golden is JSON");
    assert!(cases.len() >= 100, "the url golden holds {} cases", cases.len());

    let mut failures = Vec::new();
    for case in &cases {
        assert!(case.get("panic").is_none(), "Go panicked on {case}");
        let input = text(case, "in");
        let expected = if case["ok"].as_bool().expect("ok is a bool") {
            Some((text(case, "scheme"), text(case, "host"), text(case, "string")))
        } else {
            None
        };
        let actual = parse(input.as_bytes()).map(|url| {
            (
                go_text(&url.scheme),
                go_text(&url.host),
                go_text(&url.to_go_string()),
            )
        });
        if actual != expected {
            failures.push(format!("{input:?}: expected {expected:?}, got {actual:?}"));
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} cases differ from Go; the first: {:#?}",
        failures.len(),
        cases.len(),
        &failures[..failures.len().min(5)]
    );
}
