//! The contract fixtures the dashboard's tests read, compared with the answers the server really
//! sends. In a fixture, `"<any>"` stands for any string, and `"<any number>"`, `"<any bool>"`,
//! `"<any object>"` and `"<any array>"` for any value of that kind; everything else matches
//! exactly, objects key for key and arrays item for item.

use std::path::PathBuf;

use serde_json::Value;

/// The folder the fixtures live in.
fn folder() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../octo/wwwroot/admin/tests/fixtures/contract")
}

/// The fixture `name`, read.
pub(crate) fn fixture(name: &str) -> Value {
    let path = folder().join(name);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{} reads: {e}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{} is JSON: {e}", path.display()))
}

/// Fails the test, naming the first difference and showing the whole answer, unless `actual`
/// matches the fixture `name`.
#[track_caller]
pub(crate) fn assert_matches_fixture(name: &str, actual: &Value) {
    if let Some(difference) = difference("$", &fixture(name), actual) {
        panic!("{name} does not match the answer at {difference}\nThe answer: {actual:#}");
    }
}

/// Where `actual` first differs from `expected`, as the path from `at` and both values, or None
/// when it matches.
pub(crate) fn difference(at: &str, expected: &Value, actual: &Value) -> Option<String> {
    let kind_matches = match expected.as_str() {
        Some("<any>") => Some(actual.is_string()),
        Some("<any number>") => Some(actual.is_number()),
        Some("<any bool>") => Some(actual.is_boolean()),
        Some("<any object>") => Some(actual.is_object()),
        Some("<any array>") => Some(actual.is_array()),
        _ => None,
    };
    if let Some(matches) = kind_matches {
        return (!matches).then(|| format!("{at}: {expected} against {actual}"));
    }
    match (expected, actual) {
        (Value::Object(want), Value::Object(got)) => {
            if let Some(key) = want.keys().find(|key| !got.contains_key(*key)) {
                return Some(format!("{at}.{key}: missing"));
            }
            if let Some(key) = got.keys().find(|key| !want.contains_key(*key)) {
                return Some(format!("{at}.{key}: not in the fixture"));
            }
            want.iter()
                .find_map(|(key, value)| difference(&format!("{at}.{key}"), value, &got[key]))
        }
        (Value::Array(want), Value::Array(got)) if want.len() == got.len() => want
            .iter()
            .zip(got)
            .enumerate()
            .find_map(|(index, (value, item))| difference(&format!("{at}[{index}]"), value, item)),
        _ => (expected != actual).then(|| format!("{at}: {expected} against {actual}")),
    }
}

/// The wildcards match by kind, objects match key for key both ways, and arrays item for item.
// Fails without the change because there is no comparison (the module does not exist).
#[test]
fn contract_fixtures_match_wildcards_by_kind_and_objects_key_for_key() {
    use serde_json::json;

    let wild = json!({"a": "<any>", "b": "<any number>", "c": "<any bool>", "d": "<any object>", "e": "<any array>"});
    assert_eq!(
        difference(
            "$",
            &wild,
            &json!({"a": "x", "b": 2, "c": false, "d": {}, "e": []})
        ),
        None
    );
    assert!(
        difference("$", &wild, &json!({"a": 1, "b": 2, "c": false, "d": {}, "e": []})).is_some(),
        "a number is no string"
    );
    assert_eq!(
        difference("$", &json!({"a": 1}), &json!({"a": 1, "b": 2})),
        Some("$.b: not in the fixture".to_string())
    );
    assert_eq!(
        difference("$", &json!({"a": 1, "b": 2}), &json!({"a": 1})),
        Some("$.b: missing".to_string())
    );
    assert!(
        difference("$", &json!([1, 2]), &json!([1])).is_some(),
        "arrays match item for item"
    );
    assert_eq!(
        difference("$", &json!({"a": ["x", "y"]}), &json!({"a": ["x", "z"]})),
        Some("$.a[1]: \"y\" against \"z\"".to_string())
    );
}
