//! Smart playlist rule schema, validation, and in-memory evaluator over `library.db` songs
//! joined with the caller's live annotations from `userdata.db`.

use std::cmp::Ordering;
use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::services::library_server::query::SongItem;

use super::error::UserDataError;
use super::store::UserAnnotation;

/// The limit the admin editor fills in for a new smart playlist. A playlist without a limit
/// holds [`MAX_SMART_LIMIT`].
pub const DEFAULT_SMART_LIMIT: usize = 200;
/// Hard ceiling on tracks returned by a single smart playlist evaluation.
pub const MAX_SMART_LIMIT: usize = 2000;

fn default_match_mode() -> String {
    "all".to_string()
}

/// Persisted JSON definition for a smart playlist (`playlist.rules_json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SmartPlaylistRules {
    #[serde(default = "default_match_mode")]
    pub match_mode: String,
    #[serde(default)]
    pub rules: Vec<SmartRule>,
    #[serde(default)]
    pub sort: Option<String>,
    #[serde(default)]
    pub order: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

impl Default for SmartPlaylistRules {
    fn default() -> Self {
        Self {
            match_mode: default_match_mode(),
            rules: Vec::new(),
            sort: None,
            order: None,
            limit: None,
        }
    }
}

/// One predicate inside a [`SmartPlaylistRules`] list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SmartRule {
    pub field: String,
    pub op: String,
    pub value: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RuleField {
    Title,
    Artist,
    Album,
    Genre,
    Year,
    Loved,
    Rating,
    PlayCount,
    BitRate,
    Suffix,
    Compilation,
}

impl RuleField {
    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "title" => Some(Self::Title),
            "artist" => Some(Self::Artist),
            "album" => Some(Self::Album),
            "genre" => Some(Self::Genre),
            "year" => Some(Self::Year),
            "loved" => Some(Self::Loved),
            "rating" => Some(Self::Rating),
            "playcount" => Some(Self::PlayCount),
            "bitrate" => Some(Self::BitRate),
            "suffix" => Some(Self::Suffix),
            "compilation" => Some(Self::Compilation),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RuleOp {
    Is,
    IsNot,
    Contains,
    NotContains,
    StartsWith,
    Gt,
    Gte,
    Lt,
    Lte,
}

impl RuleOp {
    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "is" => Some(Self::Is),
            "isnot" => Some(Self::IsNot),
            "contains" => Some(Self::Contains),
            "notcontains" => Some(Self::NotContains),
            "startswith" => Some(Self::StartsWith),
            "gt" => Some(Self::Gt),
            "gte" => Some(Self::Gte),
            "lt" => Some(Self::Lt),
            "lte" => Some(Self::Lte),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SortField {
    Title,
    Artist,
    Album,
    Year,
    Created,
    Rating,
    PlayCount,
    LastPlayed,
    Random,
}

impl SortField {
    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "title" => Some(Self::Title),
            "artist" => Some(Self::Artist),
            "album" => Some(Self::Album),
            "year" => Some(Self::Year),
            "created" => Some(Self::Created),
            "rating" => Some(Self::Rating),
            "playcount" => Some(Self::PlayCount),
            "lastplayed" => Some(Self::LastPlayed),
            "random" => Some(Self::Random),
            _ => None,
        }
    }
}

/// Validates a smart playlist rule set before saving or previewing.
pub fn validate_rules(rules: &SmartPlaylistRules) -> Result<(), UserDataError> {
    let mode = rules.match_mode.trim().to_ascii_lowercase();
    if mode != "all" && mode != "any" {
        return Err(UserDataError::InvalidInput(format!(
            "Invalid matchMode '{}': expected 'all' or 'any'.",
            rules.match_mode
        )));
    }
    for (idx, rule) in rules.rules.iter().enumerate() {
        let Some(field) = RuleField::parse(&rule.field) else {
            return Err(UserDataError::InvalidInput(format!(
                "Rule {} has unsupported field '{}'.",
                idx + 1,
                rule.field
            )));
        };
        let Some(op) = RuleOp::parse(&rule.op) else {
            return Err(UserDataError::InvalidInput(format!(
                "Rule {} has unsupported operator '{}'.",
                idx + 1,
                rule.op
            )));
        };
        match field {
            RuleField::Year | RuleField::Rating | RuleField::PlayCount | RuleField::BitRate => {
                if !matches!(
                    op,
                    RuleOp::Is | RuleOp::IsNot | RuleOp::Gt | RuleOp::Gte | RuleOp::Lt | RuleOp::Lte
                ) {
                    return Err(UserDataError::InvalidInput(format!(
                        "Rule {} operator '{}' is not valid for numeric field '{}'.",
                        idx + 1,
                        rule.op,
                        rule.field
                    )));
                }
                if value_as_i64(&rule.value).is_none() {
                    return Err(UserDataError::InvalidInput(format!(
                        "Rule {} expects an integer value for field '{}'.",
                        idx + 1,
                        rule.field
                    )));
                }
            }
            RuleField::Loved | RuleField::Compilation => {
                if !matches!(op, RuleOp::Is | RuleOp::IsNot) {
                    return Err(UserDataError::InvalidInput(format!(
                        "Rule {} operator '{}' is not valid for boolean field '{}'.",
                        idx + 1,
                        rule.op,
                        rule.field
                    )));
                }
                if value_as_bool(&rule.value).is_none() {
                    return Err(UserDataError::InvalidInput(format!(
                        "Rule {} expects a boolean value for field '{}'.",
                        idx + 1,
                        rule.field
                    )));
                }
            }
            RuleField::Title
            | RuleField::Artist
            | RuleField::Album
            | RuleField::Genre
            | RuleField::Suffix => {
                if !matches!(
                    op,
                    RuleOp::Is | RuleOp::IsNot | RuleOp::Contains | RuleOp::NotContains | RuleOp::StartsWith
                ) {
                    return Err(UserDataError::InvalidInput(format!(
                        "Rule {} operator '{}' is not valid for text field '{}'.",
                        idx + 1,
                        rule.op,
                        rule.field
                    )));
                }
                if !matches!(rule.value, Value::String(_) | Value::Number(_) | Value::Bool(_)) {
                    return Err(UserDataError::InvalidInput(format!(
                        "Rule {} expects a text value for field '{}'.",
                        idx + 1,
                        rule.field
                    )));
                }
            }
        }
    }
    if let Some(sort) = rules.sort.as_deref().map(str::trim).filter(|s| !s.is_empty())
        && SortField::parse(sort).is_none()
    {
        return Err(UserDataError::InvalidInput(format!(
            "Unsupported sort field '{sort}'."
        )));
    }
    if let Some(order) = rules.order.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let lower = order.to_ascii_lowercase();
        if lower != "asc" && lower != "desc" {
            return Err(UserDataError::InvalidInput(format!(
                "Unsupported sort order '{order}': expected 'asc' or 'desc'."
            )));
        }
    }
    if let Some(limit) = rules.limit
        && limit == 0
    {
        return Err(UserDataError::InvalidInput(
            "Smart playlist limit must be at least 1.".to_string(),
        ));
    }
    Ok(())
}

/// Evaluates `rules` over all candidate `songs`, enriching matched tracks with live user
/// annotations, sorting, and capping at `limit` (2000 when unset, max 2000).
pub fn evaluate_smart_playlist(
    rules: &SmartPlaylistRules,
    songs: &[SongItem],
    annotations: &HashMap<String, UserAnnotation>,
) -> Vec<SongItem> {
    let match_any = rules.match_mode.trim().eq_ignore_ascii_case("any");
    let mut matched: Vec<SongItem> = songs
        .iter()
        .filter(|song| {
            let ann = annotations.get(&song.id);
            if rules.rules.is_empty() {
                return true;
            }
            if match_any {
                rules.rules.iter().any(|r| eval_rule(r, song, ann))
            } else {
                rules.rules.iter().all(|r| eval_rule(r, song, ann))
            }
        })
        .cloned()
        .collect();

    for song in &mut matched {
        if let Some(ann) = annotations.get(&song.id) {
            song.apply_annotation(ann);
        }
    }

    let sort_field = rules
        .sort
        .as_deref()
        .and_then(SortField::parse)
        .unwrap_or(SortField::Title);
    let descending = rules
        .order
        .as_deref()
        .is_some_and(|o| o.trim().eq_ignore_ascii_case("desc"));

    if sort_field == SortField::Random {
        shuffle_slice(&mut matched);
    } else {
        matched.sort_by(|a, b| {
            let ord = match sort_field {
                SortField::Title => a.title.to_ascii_lowercase().cmp(&b.title.to_ascii_lowercase()),
                SortField::Artist => a.artist.to_ascii_lowercase().cmp(&b.artist.to_ascii_lowercase()),
                SortField::Album => a.album.to_ascii_lowercase().cmp(&b.album.to_ascii_lowercase()),
                SortField::Year => a.year.cmp(&b.year),
                SortField::Created => a.created.cmp(&b.created),
                SortField::Rating => a.user_rating.cmp(&b.user_rating),
                SortField::PlayCount => a.play_count.cmp(&b.play_count),
                SortField::LastPlayed => a.played.cmp(&b.played),
                SortField::Random => Ordering::Equal,
            };
            let directed = if descending { ord.reverse() } else { ord };
            directed.then_with(|| a.id.cmp(&b.id))
        });
    }

    let limit = rules
        .limit
        .unwrap_or(MAX_SMART_LIMIT)
        .clamp(1, MAX_SMART_LIMIT);
    matched.truncate(limit);
    matched
}

fn eval_rule(rule: &SmartRule, song: &SongItem, ann: Option<&UserAnnotation>) -> bool {
    let Some(field) = RuleField::parse(&rule.field) else {
        return false;
    };
    let Some(op) = RuleOp::parse(&rule.op) else {
        return false;
    };
    match field {
        RuleField::Title => eval_text(op, &song.title, &value_as_string(&rule.value)),
        RuleField::Artist => {
            let needle = value_as_string(&rule.value);
            let mut candidates = vec![song.artist.as_str()];
            if !song.album_artist.is_empty() && !song.album_artist.eq_ignore_ascii_case(&song.artist) {
                candidates.push(song.album_artist.as_str());
            }
            eval_multi_text(op, &candidates, &needle)
        }
        RuleField::Album => eval_text(op, &song.album, &value_as_string(&rule.value)),
        RuleField::Genre => {
            let needle = value_as_string(&rule.value);
            let mut candidates: Vec<&str> = Vec::new();
            if !song.genre.is_empty() {
                candidates.push(song.genre.as_str());
            }
            for g in &song.genres {
                if !g.is_empty() {
                    candidates.push(g.as_str());
                }
            }
            if candidates.is_empty() {
                candidates.push("");
            }
            eval_multi_text(op, &candidates, &needle)
        }
        RuleField::Suffix => eval_text(op, &song.suffix, &value_as_string(&rule.value)),
        RuleField::Year => eval_i64(op, song.year, value_as_i64(&rule.value)),
        RuleField::BitRate => eval_i64(op, song.bit_rate, value_as_i64(&rule.value)),
        RuleField::Rating => eval_i64(
            op,
            ann.map_or(0, |a| i64::from(a.rating)),
            value_as_i64(&rule.value),
        ),
        RuleField::PlayCount => eval_i64(op, ann.map_or(0, |a| a.play_count), value_as_i64(&rule.value)),
        RuleField::Loved => eval_bool(op, ann.is_some_and(|a| a.starred), value_as_bool(&rule.value)),
        RuleField::Compilation => eval_bool(op, song.compilation, value_as_bool(&rule.value)),
    }
}

fn eval_text(op: RuleOp, actual: &str, expected: &str) -> bool {
    let a = actual.trim().to_lowercase();
    let e = expected.trim().to_lowercase();
    match op {
        RuleOp::Is => a == e,
        RuleOp::IsNot => a != e,
        RuleOp::Contains => a.contains(&e),
        RuleOp::NotContains => !a.contains(&e),
        RuleOp::StartsWith => a.starts_with(&e),
        _ => false,
    }
}

fn eval_multi_text(op: RuleOp, values: &[&str], expected: &str) -> bool {
    match op {
        RuleOp::Is | RuleOp::Contains | RuleOp::StartsWith => {
            values.iter().any(|v| eval_text(op, v, expected))
        }
        RuleOp::IsNot | RuleOp::NotContains => values.iter().all(|v| eval_text(op, v, expected)),
        _ => false,
    }
}

fn eval_i64(op: RuleOp, actual: i64, expected: Option<i64>) -> bool {
    let Some(expected) = expected else {
        return false;
    };
    match op {
        RuleOp::Is => actual == expected,
        RuleOp::IsNot => actual != expected,
        RuleOp::Gt => actual > expected,
        RuleOp::Gte => actual >= expected,
        RuleOp::Lt => actual < expected,
        RuleOp::Lte => actual <= expected,
        _ => false,
    }
}

fn eval_bool(op: RuleOp, actual: bool, expected: Option<bool>) -> bool {
    let Some(expected) = expected else {
        return false;
    };
    match op {
        RuleOp::Is => actual == expected,
        RuleOp::IsNot => actual != expected,
        _ => false,
    }
}

fn value_as_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        _ => String::new(),
    }
}

fn value_as_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f.round() as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn value_as_bool(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => n.as_i64().map(|i| i != 0),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.eq_ignore_ascii_case("true") || trimmed == "1" {
                Some(true)
            } else if trimmed.eq_ignore_ascii_case("false") || trimmed == "0" {
                Some(false)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn shuffle_slice<T>(items: &mut [T]) {
    if items.len() <= 1 {
        return;
    }
    for i in (1..items.len()).rev() {
        let j = rand::random_range(0..=i);
        items.swap(i, j);
    }
}
