use serde_json::Value;

use super::resolve::{Resolved, base64_std_decode, resolve};
use super::{Document, LineEntry, Metadata, WordEntry, decode_lyricsfile};
use crate::lyrics::json::{push_int, push_string};

fn push_optional_int(out: &mut String, value: Option<i64>) {
    match value {
        Some(value) => push_int(out, value),
        None => out.push_str("null"),
    }
}

/// Go's `json.Marshal` of the oracle's `octoYAMLDoc` mirror of a document.
fn document_json(doc: &Document) -> String {
    let mut out = String::from("{\"version\":");
    push_string(&mut out, &doc.version);
    out.push_str(",\"metadata\":{\"title\":");
    push_string(&mut out, &doc.metadata.title);
    out.push_str(",\"artist\":");
    push_string(&mut out, &doc.metadata.artist);
    out.push_str(",\"album\":");
    push_string(&mut out, &doc.metadata.album);
    out.push_str(",\"duration_ms\":");
    push_int(&mut out, doc.metadata.duration_ms);
    out.push_str(",\"offset_ms\":");
    push_int(&mut out, doc.metadata.offset_ms);
    out.push_str(",\"language\":");
    push_string(&mut out, &doc.metadata.language);
    out.push_str(",\"instrumental\":");
    out.push_str(if doc.metadata.instrumental {
        "true"
    } else {
        "false"
    });
    out.push_str("},\"lines\":[");
    for (index, line) in doc.lines.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str("{\"text\":");
        push_string(&mut out, &line.text);
        out.push_str(",\"start_ms\":");
        push_int(&mut out, line.start_ms);
        out.push_str(",\"end_ms\":");
        push_optional_int(&mut out, line.end_ms);
        out.push_str(",\"words\":[");
        for (index, word) in line.words.iter().enumerate() {
            if index > 0 {
                out.push(',');
            }
            out.push_str("{\"text\":");
            push_string(&mut out, &word.text);
            out.push_str(",\"start_ms\":");
            push_int(&mut out, word.start_ms);
            out.push_str(",\"end_ms\":");
            push_optional_int(&mut out, word.end_ms);
            out.push('}');
        }
        out.push_str("]}");
    }
    out.push_str("],\"plain\":");
    push_string(&mut out, &doc.plain);
    out.push('}');
    out
}

fn describe(result: Option<&str>) -> String {
    result.map_or_else(|| "error".to_string(), str::to_string)
}

#[test]
fn yaml_v3_golden() {
    let text = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/testdata/lyrics/yaml-v3.0.1.json"
    ))
    .expect("the yaml.v3 golden file is readable");
    let cases: Vec<Value> = serde_json::from_str(&text).expect("the yaml.v3 golden file is JSON");
    assert!(
        cases.len() >= 100,
        "expected at least 100 yaml.v3 cases, found {}",
        cases.len()
    );
    let mut failures = Vec::new();
    for case in &cases {
        let input = case["in"].as_str().expect("every case has an input");
        if let Some(panic) = case.get("panic") {
            failures.push((input.to_string(), format!("Go panicked: {panic}"), String::new()));
            continue;
        }
        let expected = if case["err"].as_bool() == Some(true) {
            None
        } else {
            Some(
                case["doc"]
                    .as_str()
                    .expect("a decoded case has a doc")
                    .to_string(),
            )
        };
        let actual = decode_lyricsfile(input).ok().map(|doc| document_json(&doc));
        if actual != expected {
            failures.push((
                input.to_string(),
                describe(expected.as_deref()),
                describe(actual.as_deref()),
            ));
        }
    }
    if !failures.is_empty() {
        let shown: Vec<String> = failures
            .iter()
            .take(5)
            .map(|(input, expected, actual)| {
                format!("input {input:?}\n  expected {expected}\n  actual   {actual}")
            })
            .collect();
        panic!(
            "{} of {} yaml.v3 cases differ:\n{}",
            failures.len(),
            cases.len(),
            shown.join("\n")
        );
    }
}

#[test]
fn decodes_a_full_document_and_ignores_unknown_keys() {
    let doc = decode_lyricsfile(concat!(
        "version: \"1.0\"\n",
        "extra: [1, {a: b}]\n",
        "metadata:\n",
        "  title: Song\n",
        "  artist: Someone\n",
        "  album: Record\n",
        "  duration_ms: 180000\n",
        "  offset_ms: -250\n",
        "  language: eng\n",
        "  instrumental: false\n",
        "lines:\n",
        "  - text: Hello there\n",
        "    start_ms: 1000\n",
        "    end_ms: 2000\n",
        "    words:\n",
        "      - text: Hello\n",
        "        start_ms: 1000\n",
        "        end_ms: 1500\n",
        "      - {text: there, start_ms: 1500}\n",
        "plain: |\n",
        "  Hello there\n",
    ))
    .expect("the document decodes");
    let expected = Document {
        version: b"1.0".to_vec(),
        metadata: Metadata {
            title: b"Song".to_vec(),
            artist: b"Someone".to_vec(),
            album: b"Record".to_vec(),
            duration_ms: 180_000,
            offset_ms: -250,
            language: b"eng".to_vec(),
            instrumental: false,
        },
        lines: vec![LineEntry {
            text: b"Hello there".to_vec(),
            start_ms: 1000,
            end_ms: Some(2000),
            words: vec![
                WordEntry {
                    text: b"Hello".to_vec(),
                    start_ms: 1000,
                    end_ms: Some(1500),
                },
                WordEntry {
                    text: b"there".to_vec(),
                    start_ms: 1500,
                    end_ms: None,
                },
            ],
        }],
        plain: b"Hello there\n".to_vec(),
    };
    assert_eq!(doc, expected);
}

#[test]
fn binary_values_decode_to_their_bytes() {
    let doc = decode_lyricsfile("metadata:\n  title: !!binary /w==\n").expect("decodes");
    assert_eq!(doc.metadata.title, vec![0xFF]);
    assert!(decode_lyricsfile("metadata:\n  title: !!binary /w=\n").is_err());
}

#[test]
fn duplicate_keys_fail() {
    assert!(decode_lyricsfile("version: a\nversion: b\n").is_err());
    assert!(decode_lyricsfile("metadata: {title: a, title: b}\n").is_err());
}

#[test]
fn empty_streams_fail_and_empty_documents_decode() {
    assert!(decode_lyricsfile("").is_err());
    assert!(decode_lyricsfile("# only a comment\n").is_err());
    assert_eq!(decode_lyricsfile("---\n"), Ok(Document::default()));
}

#[test]
fn only_the_first_document_is_read() {
    let doc = decode_lyricsfile("version: a\n---\nversion: b\n").expect("decodes");
    assert_eq!(doc.version, b"a".to_vec());
}

#[test]
fn merges_fill_fields_the_mapping_does_not_set() {
    let doc = decode_lyricsfile("metadata:\n  <<: {title: a, artist: b}\n  title: c\n").expect("decodes");
    assert_eq!(doc.metadata.title, b"c".to_vec());
    assert_eq!(doc.metadata.artist, b"b".to_vec());

    let doc = decode_lyricsfile(concat!(
        "defaults: &d {title: base, artist: base}\n",
        "metadata:\n",
        "  <<: [*d, {artist: later, language: eng}]\n",
        "  title: own\n",
    ))
    .expect("decodes");
    assert_eq!(doc.metadata.title, b"own".to_vec());
    assert_eq!(doc.metadata.artist, b"base".to_vec());
    assert_eq!(doc.metadata.language, b"eng".to_vec());
}

#[test]
fn bad_merges_fail() {
    assert!(decode_lyricsfile("metadata: &m {<<: *m}\n").is_err());
    assert!(decode_lyricsfile("metadata: {<<: x}\n").is_err());
    assert!(decode_lyricsfile("metadata: {<<: [{title: a}, x]}\n").is_err());
    assert!(decode_lyricsfile("metadata: {<<: {title: a}, [k]: v}\n").is_err());
}

#[test]
fn deep_merge_chains_decode_without_deep_recursion() {
    let depth = 5000;
    let input = format!(
        "metadata: {}{{title: x}}{}\n",
        "{<<: ".repeat(depth),
        "}".repeat(depth)
    );
    let doc = decode_lyricsfile(&input).expect("decodes");
    assert_eq!(doc.metadata.title, b"x".to_vec());
}

#[test]
fn flow_nesting_past_the_limit_fails() {
    let input = format!("lines: {}\n", "[".repeat(20_000));
    assert!(decode_lyricsfile(&input).is_err());
}

#[test]
fn excessive_aliasing_fails() {
    let words = vec!["*w"; 100].join(", ");
    let lines = vec!["*l"; 100].join(", ");
    let input = format!(
        "defs:\n  - &w {{text: x, start_ms: 1}}\n  - &ws [{words}]\n  - &l {{words: *ws}}\nlines: [{lines}]\n"
    );
    assert!(decode_lyricsfile(&input).is_err());
}

#[test]
fn null_list_items_are_dropped() {
    let doc = decode_lyricsfile("lines: [~, {text: a}]\n").expect("decodes");
    assert_eq!(doc.lines.len(), 1);
    assert_eq!(doc.lines[0].text, b"a".to_vec());
}

#[test]
fn bools_take_yaml_1_1_words_only_untagged() {
    let instrumental = |input: &str| decode_lyricsfile(input).map(|doc| doc.metadata.instrumental);
    assert_eq!(instrumental("metadata: {instrumental: yes}\n"), Ok(true));
    assert_eq!(instrumental("metadata: {instrumental: \"on\"}\n"), Ok(true));
    assert_eq!(instrumental("metadata: {instrumental: Off}\n"), Ok(false));
    assert!(instrumental("metadata: {instrumental: !!bool yes}\n").is_err());
    assert!(instrumental("metadata: {instrumental: 1}\n").is_err());
}

#[test]
fn end_times_are_optional() {
    let doc = decode_lyricsfile("lines:\n  - end_ms: ~\n  - {}\n  - end_ms: 5\n").expect("decodes");
    let ends: Vec<Option<i64>> = doc.lines.iter().map(|line| line.end_ms).collect();
    assert_eq!(ends, vec![None, None, Some(5)]);
    assert!(decode_lyricsfile("lines:\n  - end_ms: \"5\"\n").is_err());
}

#[test]
fn numbers_follow_yaml_v3() {
    let metadata = |input: &str| decode_lyricsfile(input).map(|doc| doc.metadata);
    let parsed = metadata("metadata: {duration_ms: 1_000, offset_ms: 0x10, title: 12}\n").expect("decodes");
    assert_eq!(parsed.duration_ms, 1000);
    assert_eq!(parsed.offset_ms, 16);
    assert_eq!(parsed.title, b"12".to_vec());
    assert_eq!(
        metadata("metadata: {duration_ms: 1.9}\n").map(|m| m.duration_ms),
        Ok(1)
    );
    assert!(metadata("metadata: {duration_ms: 9223372036854775808}\n").is_err());
    assert!(metadata("metadata: {duration_ms: abc}\n").is_err());
}

#[test]
fn only_yaml_1_1_directives_are_accepted() {
    assert!(decode_lyricsfile("%YAML 1.2\n---\nversion: x\n").is_err());
    let doc = decode_lyricsfile("%YAML 1.1\n---\nversion: x\n").expect("decodes");
    assert_eq!(doc.version, b"x".to_vec());
}

#[test]
fn control_characters_fail() {
    assert!(decode_lyricsfile("version: \u{1}\n").is_err());
}

#[test]
fn plain_scalars_resolve_like_yaml_v3() {
    let tag = |input: &[u8]| resolve(b"", input).map(|(tag, _)| String::from_utf8_lossy(&tag).into_owned());
    for timestamp in [
        "2001-12-14t21:59:43.10-05:00",
        "2001-12-14T21:59:43Z",
        "2001-12-14 21:59:43.10",
        "2001-12-14   21:59:43",
        "2002-12-14",
        "2000-02-29",
        "2001-1-2T3:4:5+24:00",
    ] {
        assert_eq!(
            tag(timestamp.as_bytes()),
            Ok("!!timestamp".to_string()),
            "{timestamp}"
        );
    }
    for text in [
        "1900-02-29",
        "2001-12-14 21:59:43.10 -5",
        "2001-13-01",
        "20011-12-14",
        "2001-1-2T3:4:5+25:00",
        "yes",
    ] {
        assert_eq!(tag(text.as_bytes()), Ok("!!str".to_string()), "{text}");
    }
    let int =
        |value: i64| -> Result<(Vec<u8>, Resolved), String> { Ok((b"!!int".to_vec(), Resolved::Int(value))) };
    let float = |value: f64| -> Result<(Vec<u8>, Resolved), String> {
        Ok((b"!!float".to_vec(), Resolved::Float(value)))
    };
    assert_eq!(resolve(b"", b"0b101"), int(5));
    assert_eq!(resolve(b"", b"0o17"), int(15));
    assert_eq!(resolve(b"", b"0777"), int(511));
    assert_eq!(resolve(b"", b"1_000"), int(1000));
    assert_eq!(resolve(b"", b"0b-1"), int(-1));
    assert_eq!(
        resolve(b"", b"18446744073709551615"),
        Ok((b"!!int".to_vec(), Resolved::Uint(u64::MAX)))
    );
    assert_eq!(resolve(b"", b"1e3"), float(1000.0));
    assert_eq!(resolve(b"", b"1."), float(1.0));
    assert_eq!(resolve(b"", b".5"), float(0.5));
    assert_eq!(resolve(b"", b"+.inf"), float(f64::INFINITY));
    assert_eq!(resolve(b"", b"~"), Ok((b"!!null".to_vec(), Resolved::Nil)));
    assert_eq!(resolve(b"!!float", b"3"), float(3.0));
    assert!(resolve(b"!!int", b"1.5").is_err());
    assert_eq!(
        resolve(b"tag:yaml.org,2002:str", b"12"),
        Ok((b"!!str".to_vec(), Resolved::Str(b"12".to_vec())))
    );
    assert_eq!(
        resolve(b"!custom", b"12"),
        Ok((b"!custom".to_vec(), Resolved::Str(b"12".to_vec())))
    );
}

#[test]
fn base64_follows_go_std_encoding() {
    assert_eq!(base64_std_decode(b"/w=="), Some(vec![0xFF]));
    assert_eq!(base64_std_decode(b"QUJD\r\nREVG"), Some(b"ABCDEF".to_vec()));
    assert_eq!(base64_std_decode(b"QR=="), Some(b"A".to_vec()));
    assert_eq!(base64_std_decode(b""), Some(Vec::new()));
    assert_eq!(base64_std_decode(b"QQ"), None);
    assert_eq!(base64_std_decode(b"QQ=a"), None);
    assert_eq!(base64_std_decode(b"Q==="), None);
    assert_eq!(base64_std_decode(b"QQ==QUJD"), None);
    assert_eq!(base64_std_decode(b"QU JD"), None);
}
