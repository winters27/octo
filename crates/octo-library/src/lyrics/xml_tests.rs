//! The decoder against Go 1.27.4's `encoding/xml`: Go's own test documents, Navidrome's TTML
//! inputs and seeded mutations of both (`testdata/lyrics/xml-go1.27.json`), and two of Go's own
//! `xml_test.go` checks.

use serde_json::{Value, json};

use super::{Attr, Decoder, Name, StartElement, Token};

/// The oracle stops a document after this many tokens.
const CAP: usize = 20_000;

/// The tokens of a document as the oracle writes them.
fn tokens_of(input: &str) -> Value {
    let mut decoder = Decoder::new(input);
    let mut out = Vec::new();
    for _ in 0..CAP {
        match decoder.token() {
            Ok(Some(token)) => out.push(match token {
                Token::Start(start) => {
                    let attrs: Vec<Value> = start
                        .attrs
                        .iter()
                        .map(|attr| json!([attr.name.space, attr.name.local, attr.value]))
                        .collect();
                    json!(["start", start.name.space, start.name.local, attrs])
                }
                Token::End(name) => json!(["end", name.space, name.local]),
                Token::CharData(data) => json!(["text", data]),
                Token::Comment(data) => json!(["comment", data]),
                Token::ProcInst { target, inst } => json!(["procinst", target, inst]),
                Token::Directive(data) => json!(["directive", data]),
            }),
            Ok(None) => {
                out.push(json!(["eof"]));
                return Value::Array(out);
            }
            Err(_) => {
                out.push(json!(["error"]));
                return Value::Array(out);
            }
        }
    }
    out.push(json!(["cap"]));
    Value::Array(out)
}

#[test]
fn the_decoder_reads_every_golden_document_as_go_does() {
    let text = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/testdata/lyrics/xml-go1.27.json"
    ))
    .expect("the xml golden reads");
    let cases: Vec<Value> = serde_json::from_str(&text).expect("the xml golden is JSON");
    assert!(
        cases.len() >= 100,
        "the xml golden holds only {} cases",
        cases.len()
    );
    let mut failures = Vec::new();
    for case in &cases {
        assert!(case.get("panic").is_none(), "Go panicked on {case}");
        let input = case["in"].as_str().expect("each case has an input");
        let actual = tokens_of(input);
        if actual != case["tokens"] {
            failures.push(format!(
                "input {input:?}\n  expected {}\n  actual   {actual}",
                case["tokens"]
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} documents differ from Go; the first:\n{}",
        failures.len(),
        cases.len(),
        failures[..failures.len().min(5)].join("\n")
    );
}

fn name(space: &str, local: &str) -> Name {
    Name {
        space: space.to_owned(),
        local: local.to_owned(),
    }
}

fn start(space: &str, local: &str, attrs: &[(&str, &str, &str)]) -> Token {
    Token::Start(StartElement {
        name: name(space, local),
        attrs: attrs
            .iter()
            .map(|(space, local, value)| Attr {
                name: name(space, local),
                value: (*value).to_owned(),
            })
            .collect(),
    })
}

fn text(data: &str) -> Token {
    Token::CharData(data.to_owned())
}

/// Go's `testInput` and `cookedTokens` (`xml_test.go`), without the `<query>` line, whose
/// entities need an entity map the default decoder lacks.
#[test]
fn name_spaces_translate_and_self_closing_elements_pair_as_in_gos_own_test() {
    let input = concat!(
        "\n<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
        "<!DOCTYPE html PUBLIC \"-//W3C//DTD XHTML 1.0 Transitional//EN\"\n",
        "  \"http://www.w3.org/TR/xhtml1/DTD/xhtml1-transitional.dtd\">\n",
        "<body xmlns:foo=\"ns1\" xmlns=\"ns2\" xmlns:tag=\"ns3\" \r\n\t  >\n",
        "  <hello lang=\"en\">World &lt;&gt;&apos;&quot; &#x767d;&#40300;\u{7fd4}</hello>\n",
        "  <goodbye />\n",
        "  <outer foo:attr=\"value\" xmlns:tag=\"ns4\">\n",
        "    <inner/>\n",
        "  </outer>\n",
        "  <tag:name>\n",
        "    <![CDATA[Some text here.]]>\n",
        "  </tag:name>\n",
        "</body><!-- missing final newline -->",
    );
    let expected = vec![
        text("\n"),
        Token::ProcInst {
            target: "xml".to_owned(),
            inst: "version=\"1.0\" encoding=\"UTF-8\"".to_owned(),
        },
        text("\n"),
        Token::Directive(
            "DOCTYPE html PUBLIC \"-//W3C//DTD XHTML 1.0 Transitional//EN\"\n  \"http://www.w3.org/TR/xhtml1/DTD/xhtml1-transitional.dtd\""
                .to_owned(),
        ),
        text("\n"),
        start(
            "ns2",
            "body",
            &[("xmlns", "foo", "ns1"), ("", "xmlns", "ns2"), ("xmlns", "tag", "ns3")],
        ),
        text("\n  "),
        start("ns2", "hello", &[("", "lang", "en")]),
        text("World <>'\" \u{767d}\u{9d6c}\u{7fd4}"),
        Token::End(name("ns2", "hello")),
        text("\n  "),
        start("ns2", "goodbye", &[]),
        Token::End(name("ns2", "goodbye")),
        text("\n  "),
        start("ns2", "outer", &[("ns1", "attr", "value"), ("xmlns", "tag", "ns4")]),
        text("\n    "),
        start("ns2", "inner", &[]),
        Token::End(name("ns2", "inner")),
        text("\n  "),
        Token::End(name("ns2", "outer")),
        text("\n  "),
        start("ns3", "name", &[]),
        text("\n    "),
        text("Some text here."),
        text("\n  "),
        Token::End(name("ns3", "name")),
        text("\n"),
        Token::End(name("ns2", "body")),
        Token::Comment(" missing final newline ".to_owned()),
    ];
    let mut decoder = Decoder::new(input);
    let mut actual = Vec::new();
    while let Some(token) = decoder.token().expect("the document is well formed") {
        actual.push(token);
    }
    assert_eq!(actual, expected);
}

/// Go's `xmlInput` (`xml_test.go`): each document ends in an error, never a clean end.
#[test]
fn every_malformed_document_of_gos_own_test_is_an_error() {
    let inputs = [
        "<",
        "<t",
        "<t ",
        "<t/",
        "<!",
        "<!-",
        "<!--",
        "<!--c-",
        "<!--c--",
        "<!d",
        "<t></",
        "<t></t",
        "<?",
        "<?p",
        "<t a",
        "<t a=",
        "<t a='",
        "<t a=''",
        "<t/><![",
        "<t/><![C",
        "<t/><![CDATA[d",
        "<t/><![CDATA[d]",
        "<t/><![CDATA[d]]",
        "<>",
        "<t/a",
        "<0 />",
        "<?0 >",
        "</0>",
        "<t 0=''>",
        "<t a='&'>",
        "<t a='<'>",
        "<t>&nbspc;</t>",
        "<t a>",
        "<t a=>",
        "<t a=v>",
        "<t></e>",
        "<t></>",
        "<t></t!",
        "<t>cdata]]></t>",
    ];
    for input in inputs {
        let mut decoder = Decoder::new(input);
        let outcome = loop {
            match decoder.token() {
                Ok(Some(_)) => {}
                Ok(None) => break None,
                Err(error) => break Some(error),
            }
        };
        assert!(outcome.is_some(), "{input:?} ended without an error");
    }
}
