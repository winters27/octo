//! Reading a Navidrome `.nsp` smart playlist file into Octo's rules, the way Navidrome's
//! `parseNSP` and its criteria reader take it: at most 100 KB, `//` and `/* */` comments
//! stripped, `name`, `comment` and `public` read beside the rules, one top-level `all` or `any`,
//! operator and field names in any case, several operators in one object each a rule of the
//! group, several fields in one operator all holding, yes/no values given as `true`, `"1"` or
//! `0`, `sort` with `+`/`-` keys and `order: desc` flipping them, unknown sort keys skipped,
//! `limit`, `limitPercent` (used only without a limit) and `offset`.
//!
//! Every Navidrome field reads as the Octo field over the same data. A rule naming another
//! playlist (by id or by the path of its file) is bound to that playlist when the owner may use
//! it; a playlist that is not there leaves the rule matching nothing (`notInPlaylist`: every
//! song), as Navidrome's empty sub-query does. A rule on `missing` matches nothing when it asks
//! for missing songs and every song otherwise, since a playlist never shows a missing song.

use serde_json::{Map, Value, json};

use crate::services::manage::rules::{
    Field, FieldClass, Op, ROLES, RuleUse, Rules, TAG_NAME_MAX, check_use, sorts_songs, validate,
};

/// The most of a `.nsp` file read, as Navidrome's `io.LimitReader`.
pub const NSP_MAX_BYTES: usize = 100 * 1024;

/// What a `.nsp` file holds.
#[derive(Debug, Clone, PartialEq)]
pub struct Nsp {
    pub name: Option<String>,
    pub comment: Option<String>,
    pub public: Option<bool>,
    pub rules: Rules,
}

/// The playlist a playlist rule names, as the importing owner may use it: its Octo id, or
/// `None` when there is no such playlist the owner can use.
pub trait PlaylistRefs {
    fn by_id(&self, id: &str) -> Option<String>;
    fn by_path(&self, path: &str) -> Option<String>;
}

/// Why a `.nsp` file was not imported, in words for the scan log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NspError(pub String);

impl std::fmt::Display for NspError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn fail<T>(message: impl Into<String>) -> Result<T, NspError> {
    Err(NspError(message.into()))
}

/// A group node that holds for every song, and one that holds for none.
enum Node {
    Rule(Value),
    Group(&'static str, Vec<Node>),
    Always,
    Never,
}

impl Node {
    /// Folds constants away: `Always` drops out of an `all` and decides an `any`, `Never` drops
    /// out of an `any` and decides an `all`. An empty `all` is `Always`, an empty `any` `Never`.
    fn simplify(self) -> Node {
        let Node::Group(mode, children) = self else {
            return self;
        };
        let mut kept = Vec::with_capacity(children.len());
        for child in children.into_iter().map(Node::simplify) {
            match (mode, child) {
                ("all", Node::Always) | ("any", Node::Never) => {}
                ("all", Node::Never) => return Node::Never,
                ("any", Node::Always) => return Node::Always,
                (_, other) => kept.push(other),
            }
        }
        match (mode, kept.is_empty()) {
            ("all", true) => Node::Always,
            (_, true) => Node::Never,
            _ => Node::Group(mode, kept),
        }
    }

    fn value(self) -> Value {
        match self {
            Node::Rule(rule) => rule,
            Node::Group(mode, children) => {
                json!({ "matchMode": mode, "rules": children.into_iter().map(Node::value).collect::<Vec<_>>() })
            }
            Node::Always => json!({ "matchMode": "all", "rules": [] }),
            Node::Never => never_rule(),
        }
    }
}

/// A rule no song meets: no song plays for less than no time.
fn never_rule() -> Value {
    json!({ "field": "duration", "op": "lt", "value": 0 })
}

/// Reads a `.nsp` file's text into Octo's rules, checked by the one checker. `owner_admin` lets a
/// file path rule stand, which only an admin's rules may use.
pub fn parse(text: &str, refs: &dyn PlaylistRefs, owner_admin: bool) -> Result<Nsp, NspError> {
    let cut = cut_at(text, NSP_MAX_BYTES);
    let stripped = strip_comments(cut);
    let parsed: Value = match serde_json::from_str(&stripped) {
        Ok(value) => value,
        Err(error) => {
            return fail(format!(
                "JSON error in the smart playlist at line {}, column {}: {error}",
                error.line(),
                error.column()
            ));
        }
    };
    let Value::Object(top) = parsed else {
        return fail("A smart playlist file holds one JSON object.");
    };
    let name = key(&top, "name").and_then(Value::as_str).map(str::to_string);
    let comment = key(&top, "comment").and_then(Value::as_str).map(str::to_string);
    let public = key(&top, "public").and_then(Value::as_bool);
    let all = key(&top, "all");
    let any = key(&top, "any");
    if all.is_some() && any.is_some() {
        return fail(
            "'all' and 'any' cannot both be used at the top level; nest one inside the other instead.",
        );
    }
    let (mode, list) = match (any, all) {
        (Some(Value::Array(list)), _) if !list.is_empty() => ("any", list),
        (_, Some(Value::Array(list))) if !list.is_empty() => ("all", list),
        _ => return fail("The smart playlist has no rules (key 'all' or 'any')."),
    };
    let top_node = Node::Group(mode, group_items(list, refs)?).simplify();
    let mut out = match top_node {
        Node::Group(mode, children) => {
            let mut map = Map::new();
            map.insert("matchMode".to_string(), json!(mode));
            map.insert(
                "rules".to_string(),
                Value::Array(children.into_iter().map(Node::value).collect()),
            );
            map
        }
        Node::Always => {
            let mut map = Map::new();
            map.insert("matchMode".to_string(), json!("all"));
            map.insert("rules".to_string(), json!([]));
            map
        }
        Node::Never => {
            let mut map = Map::new();
            map.insert("matchMode".to_string(), json!("all"));
            map.insert("rules".to_string(), json!([never_rule()]));
            map
        }
        Node::Rule(rule) => {
            let mut map = Map::new();
            map.insert("matchMode".to_string(), json!("all"));
            map.insert("rules".to_string(), json!([rule]));
            map
        }
    };
    let sort = sort_keys(&top);
    if !sort.is_empty() {
        out.insert("sort".to_string(), Value::Array(sort));
    }
    let limit = number(&top, "limit").filter(|limit| *limit > 0);
    match limit {
        Some(limit) => {
            let most = crate::services::user_data::MAX_SMART_LIMIT as i64;
            out.insert("limit".to_string(), json!(limit.min(most)));
        }
        None => {
            if let Some(percent) = number(&top, "limitPercent").filter(|percent| *percent > 0) {
                out.insert("limitPercent".to_string(), json!(percent.min(100)));
            }
        }
    }
    if let Some(offset) = number(&top, "offset").filter(|offset| *offset > 0) {
        out.insert("offset".to_string(), json!(offset));
    }
    let rules = Rules::from_value(&Value::Object(out)).map_err(|error| NspError(error.message))?;
    validate(&rules).map_err(|error| NspError(error.message))?;
    let used = if owner_admin {
        RuleUse::ManageList { admin: true }
    } else {
        RuleUse::Saved
    };
    check_use(&rules, used).map_err(|error| NspError(error.message))?;
    Ok(Nsp {
        name,
        comment,
        public,
        rules,
    })
}

fn cut_at(text: &str, most: usize) -> &str {
    if text.len() <= most {
        return text;
    }
    let mut end = most;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Drops `//` line comments and `/* */` block comments outside strings.
pub fn strip_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_string = false;
    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            match c {
                '\\' => {
                    if let Some(escaped) = chars.next() {
                        out.push(escaped);
                    }
                }
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match (c, chars.peek()) {
            ('"', _) => {
                in_string = true;
                out.push(c);
            }
            ('/', Some('/')) => {
                for skipped in chars.by_ref() {
                    if skipped == '\n' {
                        out.push('\n');
                        break;
                    }
                }
            }
            ('/', Some('*')) => {
                chars.next();
                let mut last = '\0';
                for skipped in chars.by_ref() {
                    if skipped == '\n' {
                        out.push('\n');
                    }
                    if last == '*' && skipped == '/' {
                        break;
                    }
                    last = skipped;
                }
            }
            _ => out.push(c),
        }
    }
    out
}

fn key<'v>(object: &'v Map<String, Value>, name: &str) -> Option<&'v Value> {
    object
        .iter()
        .find(|(found, _)| found.eq_ignore_ascii_case(name))
        .map(|(_, value)| value)
}

fn number(object: &Map<String, Value>, name: &str) -> Option<i64> {
    match key(object, name)? {
        Value::Number(value) => value
            .as_i64()
            .or_else(|| value.as_f64().map(|float| float as i64)),
        _ => None,
    }
}

fn group_items(list: &[Value], refs: &dyn PlaylistRefs) -> Result<Vec<Node>, NspError> {
    let mut nodes = Vec::new();
    for item in list {
        let Value::Object(entry) = item else {
            return fail("Each rule in a smart playlist is a JSON object.");
        };
        for (name, body) in entry {
            let lower = name.to_ascii_lowercase();
            if let Some(node) = expression(&lower, body, refs)? {
                nodes.push(node);
                continue;
            }
            match (lower.as_str(), body) {
                ("all" | "any", Value::Array(inner)) => {
                    let mode = if lower == "all" { "all" } else { "any" };
                    nodes.push(Node::Group(mode, group_items(inner, refs)?));
                }
                _ => return fail(format!("Octo doesn't know the rule '{lower}'.")),
            }
        }
    }
    Ok(nodes)
}

/// One operator and its fields; `None` when the name is not an operator (it may be a group).
fn expression(op: &str, body: &Value, refs: &dyn PlaylistRefs) -> Result<Option<Node>, NspError> {
    const OPERATORS: [&str; 17] = [
        "is",
        "isnot",
        "gt",
        "lt",
        "contains",
        "notcontains",
        "startswith",
        "endswith",
        "intherange",
        "before",
        "after",
        "inthelast",
        "notinthelast",
        "inplaylist",
        "notinplaylist",
        "ismissing",
        "ispresent",
    ];
    if !OPERATORS.contains(&op) {
        return Ok(None);
    }
    let Value::Object(fields) = body else {
        return Ok(None);
    };
    if op == "inplaylist" || op == "notinplaylist" {
        return playlist_rule(op, fields, refs).map(Some);
    }
    if fields.is_empty() {
        return fail(format!("The rule '{op}' names no field."));
    }
    let mut rules = Vec::with_capacity(fields.len());
    for (field, value) in fields {
        rules.push(field_rule(op, field, value)?);
    }
    Ok(Some(if rules.len() == 1 {
        rules.remove(0)
    } else {
        Node::Group("all", rules)
    }))
}

fn playlist_rule(op: &str, fields: &Map<String, Value>, refs: &dyn PlaylistRefs) -> Result<Node, NspError> {
    let text = |name: &str| {
        key(fields, name)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
    };
    let found = if let Some(id) = text("id") {
        refs.by_id(id)
    } else if let Some(path) = text("path") {
        refs.by_path(path)
    } else {
        return fail("A playlist rule needs a playlist id or path.");
    };
    Ok(match (found, op == "inplaylist") {
        (Some(id), _) => Node::Rule(json!({ "field": "playlist", "op": op, "value": id })),
        (None, true) => Node::Never,
        (None, false) => Node::Always,
    })
}

/// Navidrome's field name as Octo's; `None` for a name Octo has no data for.
pub fn octo_field(name: &str) -> Option<String> {
    let lower = name.trim().to_ascii_lowercase();
    let renamed = match lower.as_str() {
        "hascoverart" => "hascover",
        "tracknumber" => "track",
        "discnumber" => "disc",
        "dateadded" => "added",
        "albumdateadded" => "albumadded",
        "filepath" => "path",
        "filetype" => "suffix",
        "mbz_recording_id" => "mbid",
        "replaygain_album_gain" => "rgalbumgain",
        "replaygain_album_peak" => "rgalbumpeak",
        "replaygain_track_gain" => "rgtrackgain",
        "replaygain_track_peak" => "rgtrackpeak",
        "albumtype" => "tag:releasetype",
        "genre" => "genre",
        "path" | "added" | "albumadded" | "hascover" | "track" | "disc" | "suffix" | "mbid" | "playlist"
        | "trashed" | "readerror" | "haslyrics" | "created" => return None,
        other if ROLES.contains(&other) => {
            return Some(format!("role:{other}"));
        }
        other => other,
    };
    if Field::parse(renamed).is_some_and(|field| !matches!(field, Field::Tag(_)))
        || renamed.starts_with("tag:")
    {
        return Some(renamed.to_string());
    }
    let tag_name = !lower.is_empty()
        && lower.len() <= TAG_NAME_MAX
        && lower
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_');
    tag_name.then(|| format!("tag:{lower}"))
}

/// One Navidrome condition on a field, as an Octo rule (or the group that stands for it). `op` is
/// in lower case.
pub fn rule(op: &str, field_name: &str, value: &Value) -> Result<Value, NspError> {
    field_rule(op, field_name, value).map(Node::value)
}

fn field_rule(op: &str, field_name: &str, value: &Value) -> Result<Node, NspError> {
    let lower = field_name.trim().to_ascii_lowercase();
    if lower == "missing" {
        return missing_rule(op, value);
    }
    if lower == "random" {
        return fail("The field 'random' only sorts a smart playlist.");
    }
    let Some(octo) = octo_field(&lower) else {
        return fail(format!("Octo doesn't know the field '{lower}'."));
    };
    let field =
        Field::parse(&octo).ok_or_else(|| NspError(format!("Octo doesn't know the field '{lower}'.")))?;
    let class = field.class();
    let time_like = matches!(class, FieldClass::Time | FieldClass::Date);
    let (octo_op, octo_value) = match op {
        "ismissing" | "ispresent" => {
            let wanted = yes_no(value)
                .ok_or_else(|| NspError(format!("'{op}' needs true or false for the field '{lower}'.")))?;
            let missing = (op == "ismissing") == wanted;
            (if missing { "ismissing" } else { "ispresent" }, Value::Null)
        }
        "gt" if time_like => ("after", date_value(value)),
        "lt" if time_like => ("before", date_value(value)),
        "before" | "after" => (op, date_value(value)),
        "intherange" => {
            let pair = value
                .as_array()
                .filter(|pair| pair.len() == 2)
                .ok_or_else(|| NspError(format!("'inTheRange' needs two values for the field '{lower}'.")))?;
            let pair = if time_like {
                vec![date_value(&pair[0]), date_value(&pair[1])]
            } else {
                pair.clone()
            };
            ("between", Value::Array(pair))
        }
        "inthelast" | "notinthelast" => (op, value.clone()),
        "is" | "isnot" if class == FieldClass::Bool => {
            let wanted =
                yes_no(value).ok_or_else(|| NspError(format!("The field '{lower}' needs true or false.")))?;
            (op, Value::Bool(wanted))
        }
        _ => (op, value.clone()),
    };
    let parsed_op =
        Op::parse(octo_op).ok_or_else(|| NspError(format!("Octo doesn't know the rule '{op}'.")))?;
    if !field.allows(parsed_op) {
        return fail(format!("Octo can't compare the field '{lower}' with '{op}'."));
    }
    Ok(Node::Rule(
        json!({ "field": octo, "op": octo_op, "value": octo_value }),
    ))
}

/// `missing`: a playlist never shows a missing song, so asking for missing songs matches none.
fn missing_rule(op: &str, value: &Value) -> Result<Node, NspError> {
    let wanted =
        yes_no(value).ok_or_else(|| NspError("The field 'missing' needs true or false.".to_string()))?;
    let asks_missing = match op {
        "is" => wanted,
        "isnot" => !wanted,
        _ => return fail(format!("Octo can't compare the field 'missing' with '{op}'.")),
    };
    Ok(if asks_missing { Node::Never } else { Node::Always })
}

/// A yes/no value as Navidrome's `ToBool` reads it: a bool, `"true"`/`"1"`/`"t"` and their
/// opposites, or exactly 1 or 0.
fn yes_no(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(flag) => Some(*flag),
        Value::String(text) => match text.as_str() {
            "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
            "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
            _ => None,
        },
        Value::Number(number) => match number.as_f64() {
            Some(1.0) => Some(true),
            Some(0.0) => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// A date value: a full timestamp keeps its `YYYY-MM-DD` day.
fn date_value(value: &Value) -> Value {
    match value.as_str() {
        Some(text) if text.len() > 10 && text.is_char_boundary(10) => {
            let day = &text[..10];
            if chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d").is_ok() {
                Value::String(day.to_string())
            } else {
                value.clone()
            }
        }
        _ => value.clone(),
    }
}

/// Navidrome's sort: comma-separated keys, `-` descending and `+` ascending, `order: desc`
/// flipping every key, unknown keys skipped, `title` when none is left.
fn sort_keys(top: &Map<String, Value>) -> Vec<Value> {
    let text = key(top, "sort").and_then(Value::as_str).unwrap_or("");
    let text = if text.trim().is_empty() { "title" } else { text };
    let flip = key(top, "order")
        .and_then(Value::as_str)
        .is_some_and(|order| order.trim().eq_ignore_ascii_case("desc"));
    let mut keys = Vec::new();
    for part in text.split(',').map(str::trim).filter(|part| !part.is_empty()) {
        let (desc, name) = match part.strip_prefix('-') {
            Some(rest) => (true, rest.trim()),
            None => (false, part.strip_prefix('+').unwrap_or(part).trim()),
        };
        let lower = name.to_ascii_lowercase();
        let octo = match lower.as_str() {
            "random" => Some("random".to_string()),
            "missing" => None,
            _ => octo_field(&lower),
        };
        let Some(octo) = octo.filter(|octo| Field::parse(octo).is_some_and(|field| sorts_songs(&field)))
        else {
            continue;
        };
        let order = if desc != flip { "desc" } else { "asc" };
        keys.push(json!({ "field": octo, "order": order }));
    }
    let only_tags = keys
        .iter()
        .all(|key| key["field"].as_str().is_some_and(|name| name.starts_with("tag:")));
    if only_tags {
        keys.push(json!({ "field": "title", "order": "asc" }));
    }
    keys
}

#[cfg(test)]
#[path = "nsp_tests.rs"]
mod tests;
