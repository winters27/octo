//! The lyrics port against Navidrome v0.65.0 under Go 1.27.4: goldens the lyrics oracle
//! (`tools/octo_lyrics_oracle_test.go`) wrote, and the cases a golden cannot carry.

use serde_json::Value;

use super::go::{
    decode_rune, equal_fold, float_to_int, is_space, parse_float, parse_int, parse_uint, sort_func, to_lower,
    to_lower_bytes, trim_space_bytes,
};
use super::go_tables::{IS_SPACE, SIMPLE_FOLD, TO_LOWER};
use super::json::push_string;
use super::{Agent, Cue, Line, Lyrics, list_json, lrc, parse_embedded};

/// A golden file's cases; every golden has at least 100.
fn golden(name: &str) -> Vec<Value> {
    let path = format!("{}/testdata/lyrics/{name}", env!("CARGO_MANIFEST_DIR"));
    let body = std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("reading {path}: {err}"));
    let cases: Vec<Value> = serde_json::from_str(&body).unwrap_or_else(|err| panic!("parsing {path}: {err}"));
    assert!(
        cases.len() >= 100,
        "{name} has {} cases, fewer than 100",
        cases.len()
    );
    cases
}

fn text<'a>(case: &'a Value, key: &str) -> &'a str {
    case[key]
        .as_str()
        .unwrap_or_else(|| panic!("case without a string {key:?}: {case}"))
}

/// Collects a golden's mismatches and fails with their count and the first five.
struct Mismatches {
    name: &'static str,
    count: usize,
    first: Vec<String>,
}

impl Mismatches {
    fn new(name: &'static str) -> Self {
        Mismatches {
            name,
            count: 0,
            first: Vec::new(),
        }
    }

    fn add(&mut self, input: &str, expected: &str, actual: &str) {
        self.count += 1;
        if self.first.len() < 5 {
            self.first.push(format!(
                "input:    {input:?}\nexpected: {expected}\nactual:   {actual}"
            ));
        }
    }

    fn finish(self, total: usize) {
        assert!(
            self.count == 0,
            "{}: {} of {total} cases differ; the first {}:\n\n{}",
            self.name,
            self.count,
            self.first.len(),
            self.first.join("\n\n")
        );
    }
}

#[test]
fn parse_embedded_matches_navidrome() {
    let cases = golden("parse-v0.65.0.json");
    let mut mismatches = Mismatches::new("parse-v0.65.0.json");
    for case in &cases {
        let input = text(case, "text");
        if let Some(panic) = case.get("panic") {
            mismatches.add(input, "a result", &format!("Go panicked: {panic}"));
            continue;
        }
        let expected = format!(
            "err={} {}",
            case["err"].as_bool().unwrap_or(false),
            text(case, "json")
        );
        let actual = match parse_embedded(text(case, "lang"), input) {
            Ok(list) => format!("err=false {}", list_json(&list)),
            Err(_) => "err=true []".to_owned(),
        };
        if actual != expected {
            mismatches.add(input, &expected, &actual);
        }
    }
    mismatches.finish(cases.len());
}

#[test]
fn strconv_helpers_match_go() {
    let cases = golden("strconv-go1.27.json");
    let mut mismatches = Mismatches::new("strconv-go1.27.json");
    for case in &cases {
        let input = text(case, "in");
        let want = |key: &str| case[key].as_str().map(str::to_owned);
        for base in [0, 2, 8, 10, 16] {
            let got = parse_int(input, base).map(|v| v.to_string());
            if got != want(&format!("int{base}")) {
                mismatches.add(
                    input,
                    &format!("int{base} {:?}", want(&format!("int{base}"))),
                    &format!("{got:?}"),
                );
            }
            let got = parse_uint(input, base).map(|v| v.to_string());
            if got != want(&format!("uint{base}")) {
                mismatches.add(
                    input,
                    &format!("uint{base} {:?}", want(&format!("uint{base}"))),
                    &format!("{got:?}"),
                );
            }
        }
        let got = parse_float(input).map(|f| format!("{:x}", f.to_bits()));
        if got != want("float") {
            mismatches.add(
                input,
                &format!("float bits {:?}", want("float")),
                &format!("{got:?}"),
            );
        }
        let got = parse_float(input).map(|f| float_to_int(f).to_string());
        if got != want("trunc") {
            mismatches.add(
                input,
                &format!("int64(f) {:?}", want("trunc")),
                &format!("{got:?}"),
            );
        }
    }
    mismatches.finish(cases.len());
}

#[test]
fn sort_func_leaves_equal_keys_where_go_does() {
    let cases = golden("sort-go1.27.json");
    let mut mismatches = Mismatches::new("sort-go1.27.json");
    for case in &cases {
        let keys: Vec<i64> = serde_json::from_value(case["keys"].clone()).expect("keys are integers");
        let order: Vec<usize> = serde_json::from_value(case["order"].clone()).expect("order is indexes");
        let mut items: Vec<(i64, usize)> = keys.iter().enumerate().map(|(i, &key)| (key, i)).collect();
        sort_func(&mut items, |a, b| a.0.cmp(&b.0));
        let got: Vec<usize> = items.iter().map(|item| item.1).collect();
        if got != order {
            mismatches.add(&format!("{keys:?}"), &format!("{order:?}"), &format!("{got:?}"));
        }
    }
    mismatches.finish(cases.len());
}

#[test]
fn is_space_matches_gos_table() {
    for c in (0..=0x10_ffff).filter_map(char::from_u32) {
        assert_eq!(is_space(c), IS_SPACE.binary_search(&c).is_ok(), "{c:?}");
    }
}

#[test]
fn unicode_tables_are_ordered_for_binary_search() {
    assert!(TO_LOWER.windows(2).all(|pair| pair[0].0 < pair[1].0));
    assert!(SIMPLE_FOLD.windows(2).all(|pair| pair[0].0 < pair[1].0));
    assert!(IS_SPACE.windows(2).all(|pair| pair[0] < pair[1]));
}

#[test]
fn string_helpers_keep_gos_unicode_rules() {
    // Go's ToLower maps U+0130 to a plain `i` (Rust's adds a combining dot) and leaves U+212A's
    // fold partner alone; invalid bytes become U+FFFD and are never space.
    assert_eq!(to_lower("\u{130}X\u{3a3}"), "ix\u{3c3}");
    assert_eq!(to_lower_bytes(b"A\xffB"), "a\u{fffd}b".as_bytes());
    assert_eq!(trim_space_bytes(b" \xff\xc2\xa0"), b"\xff");
    assert_eq!(trim_space_bytes(b"\x0b a \x0b"), b"a");
    assert!(equal_fold("k", "\u{212a}"));
    assert!(equal_fold("\u{17f}", "S"));
    assert!(!equal_fold("stra\u{df}e", "STRASSE"));
    assert_eq!(decode_rune(b""), ('\u{fffd}', 0));
    assert_eq!(decode_rune(b"\xff"), ('\u{fffd}', 1));
    assert_eq!(decode_rune(b"\xe2\x82"), ('\u{fffd}', 1));
    assert_eq!(decode_rune(b"\xed\xa0\x80"), ('\u{fffd}', 1));
    assert_eq!(decode_rune("\u{20ac}x".as_bytes()), ('\u{20ac}', 3));
    assert_eq!(float_to_int(f64::NAN), i64::MIN);
    assert_eq!(float_to_int(1e19), i64::MIN);
    assert_eq!(float_to_int(-1.9), -1);
}

#[test]
fn strings_are_escaped_as_go_marshals_them() {
    // Go 1.27 writes each invalid byte as a raw U+FFFD (a cut 4-byte sequence and an encoded
    // surrogate are three each), not as an escape; `bs` keeps the escapes readable here.
    let mut out = String::new();
    push_string(
        &mut out,
        b"<a>&\x7f\xff\x08\x0c\x01\"\\\xe2\x80\xa8\xe2\x80\xa9\xc3\xa9\xf0\x9f\x98\xed\xa0\x80\n\r\t\x1f",
    );
    let expected = format!(
        "\"{bs}u003ca{bs}u003e{bs}u0026\x7f\u{fffd}{bs}b{bs}f{bs}u0001{bs}\"{bs}{bs}{bs}u2028{bs}u2029\u{e9}{six}{bs}n{bs}r{bs}t{bs}u001f\"",
        bs = '\\',
        six = "\u{fffd}".repeat(6),
    );
    assert_eq!(out, expected);
}

#[test]
fn list_json_writes_every_field_in_gos_order() {
    assert_eq!(list_json(&[]), "[]");
    let lyrics = Lyrics {
        display_artist: b"A".to_vec(),
        display_title: b"T".to_vec(),
        kind: b"main".to_vec(),
        lang: b"eng".to_vec(),
        agents: vec![Agent {
            id: b"v1".to_vec(),
            role: b"main".to_vec(),
            name: Vec::new(),
        }],
        line: Some(vec![Line {
            start: Some(1),
            end: None,
            value: b"x".to_vec(),
            cue: vec![Cue {
                start: Some(1),
                end: Some(2),
                value: b"x".to_vec(),
                byte_start: 0,
                byte_end: 0,
                agent_id: b"v1".to_vec(),
            }],
        }]),
        offset: Some(-5),
        synced: true,
    };
    assert_eq!(
        list_json(&[lyrics]),
        concat!(
            r#"[{"displayArtist":"A","displayTitle":"T","kind":"main","lang":"eng","agents":[{"id":"v1","role":"main"}],"#,
            r#""line":[{"start":1,"value":"x","cue":[{"start":1,"end":2,"value":"x","byteStart":0,"byteEnd":0,"agentId":"v1"}]}],"#,
            r#""offset":-5,"synced":true}]"#
        )
    );
    let bare = Lyrics::default();
    assert!(bare.is_empty());
    assert_eq!(list_json(&[bare]), r#"[{"lang":"","line":null,"synced":false}]"#);
    let empty_lines = Lyrics {
        line: Some(Vec::new()),
        ..Lyrics::default()
    };
    assert!(empty_lines.is_empty());
    assert_eq!(
        list_json(&[empty_lines]),
        r#"[{"lang":"","line":[],"synced":false}]"#
    );
}

/// A TTML document with `spans` nested `<span>` elements inside its `<p>`.
fn nested_ttml(spans: usize) -> String {
    format!(
        "<tt><body><p begin=\"1s\">{}x{}</p></body></tt>",
        "<span>".repeat(spans),
        "</span>".repeat(spans)
    )
}

#[test]
fn ttml_reads_nesting_up_to_its_depth_limit() {
    // `<tt>`, `<body>` and `<p>` plus 253 spans are 256 open elements: still TTML.
    let list = parse_embedded("eng", &nested_ttml(253)).expect("parse_embedded never fails");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].kind, b"main");
    assert_eq!(
        list_json(&list),
        r#"[{"kind":"main","lang":"eng","line":[{"start":1000,"value":"x"}],"synced":true}]"#
    );
    // One more is past the limit: the text falls through to the next formats, as non-TTML does.
    let deeper = nested_ttml(254);
    let list = parse_embedded("eng", &deeper).expect("parse_embedded never fails");
    assert_eq!(list, lrc::plain("eng", &deeper));
}

#[test]
fn ttml_nested_far_past_the_limit_returns_without_overflowing() {
    let deep = nested_ttml(200_000);
    let list = parse_embedded("eng", &deep).expect("parse_embedded never fails");
    assert_eq!(list, lrc::plain("eng", &deep));
}
