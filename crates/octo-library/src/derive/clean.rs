//! Navidrome's cleaning of a read (`metadata.New` in `model/metadata/metadata.go`): each tag
//! renamed to its mapping, split, paired, deduplicated and checked by type.

use std::collections::{BTreeMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;

use super::mappings::{Mappings, TagConf};
use super::text::{go_atoi, go_parse_float, parse_date, parse_uuid};
use crate::ids::go_lower;

/// Tags by name, values in order.
pub(super) type Tags = BTreeMap<String, Vec<String>>;

/// Navidrome's `consts.Zwsp`, between a pair's key and value.
pub(super) const ZWSP: char = '\u{200b}';

const DEFAULT_MAX_TAG_LENGTH: usize = 1024;

/// Navidrome's `NewPair`.
pub(super) fn pair(key: &str, value: &str) -> String {
    format!("{key}{ZWSP}{value}")
}

/// Navidrome's `Pair.Key` and `Pair.Value`.
pub(super) fn pair_parts(pair: &str) -> (&str, &str) {
    pair.split_once(ZWSP).unwrap_or((pair, ""))
}

/// A tag's values; none when the tag is absent.
pub(super) fn values<'a>(tags: &'a Tags, name: &str) -> &'a [String] {
    tags.get(name).map(Vec::as_slice).unwrap_or(&[])
}

/// Navidrome's `clean`. Keys that lowercase alike keep the values of the last in byte order.
pub(super) fn clean(raw: &Tags, mappings: &Mappings) -> Tags {
    let mut lowered = Tags::new();
    for (key, values) in raw {
        lowered.insert(go_lower(key), values.clone());
    }
    let mut cleaned = Tags::new();
    for (name, conf) in &mappings.all {
        let conf = mappings.with_exceptions(name, conf);
        let found = if conf.kind == "pair" {
            pair_values(name, &conf, &lowered)
        } else {
            regular_values(&conf, &lowered)
        };
        let sanitized: Vec<String> = dedupe_non_empty(found)
            .iter()
            .map(|value| sanitize(&conf, value))
            .filter(|value| !value.is_empty())
            .collect();
        if !sanitized.is_empty() {
            cleaned.insert(name.clone(), sanitized);
        }
    }
    cleaned
}

/// Navidrome's `processRegularMapping`: each alias's values, split.
fn regular_values(conf: &TagConf, lowered: &Tags) -> Vec<String> {
    let mut found = Vec::new();
    for alias in &conf.aliases {
        if let Some(values) = lowered.get(alias) {
            found.extend(conf.split_values(values));
        }
    }
    found
}

/// Navidrome's `processPairMapping`: `<name>:<key>` tags as pairs, then the aliases' values,
/// which are `xxx` pairs for lyrics and `value (key)` pairs for the rest.
fn pair_values(name: &str, conf: &TagConf, lowered: &Tags) -> Vec<String> {
    let mut alias_values = Vec::new();
    for alias in &conf.aliases {
        if let Some(values) = lowered.get(alias) {
            alias_values.extend(values.iter().cloned());
        }
    }
    let mut pairs = id3_pairs(name, lowered);
    if !alias_values.is_empty() {
        if name == "lyrics" {
            pairs.extend(alias_values.iter().map(|value| pair("xxx", value)));
        } else {
            pairs.extend(vorbis_pairs(&alias_values));
        }
    }
    pairs
}

/// Navidrome's `parseID3Pairs`, keys in byte order.
fn id3_pairs(name: &str, lowered: &Tags) -> Vec<String> {
    let prefix = format!("{name}:");
    let mut pairs = Vec::new();
    for (key, values) in lowered {
        if let Some(after) = key.strip_prefix(&prefix) {
            let key_part = if after == name { "" } else { after };
            pairs.extend(values.iter().map(|value| pair(key_part, value)));
        }
    }
    pairs
}

/// Navidrome's `parseVorbisPairs`: `Name (key)` becomes the pair `key`, `Name`, the key
/// lowercased; a value with no parentheses has an empty key.
pub(super) fn vorbis_pairs(values: &[String]) -> Vec<String> {
    static PAIR_RX: OnceLock<Regex> = OnceLock::new();
    let rx = PAIR_RX
        .get_or_init(|| Regex::new(r"\(([^()]+(?:\([^()]*\)[^()]*)*)\)").expect("the pair pattern compiles"));
    values
        .iter()
        .map(|value| match rx.captures(value) {
            Some(found) => {
                let inner = &found[1];
                let key = go_lower(inner.trim());
                let rest = value.replacen(&format!("({inner})"), "", 1);
                pair(&key, rest.trim())
            }
            None => pair("", value),
        })
        .collect()
}

/// Navidrome's `filterDuplicatedOrEmptyValues`.
pub(super) fn dedupe_non_empty(values: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    values
        .into_iter()
        .filter(|value| !value.is_empty() && seen.insert(value.clone()))
        .collect()
}

/// Navidrome's `sanitize`: cut to the mapping's length at a character boundary, then checked by
/// type; empty when the check fails.
pub(super) fn sanitize(conf: &TagConf, value: &str) -> String {
    let max_length = if conf.max_length == 0 {
        DEFAULT_MAX_TAG_LENGTH
    } else {
        conf.max_length
    };
    let mut value = value;
    if value.len() > max_length {
        let mut end = max_length;
        while !value.is_char_boundary(end) {
            end -= 1;
        }
        value = &value[..end];
    }
    match conf.kind.as_str() {
        "date" => parse_date(value),
        "int" if go_atoi(value).is_none() => String::new(),
        "float" if go_parse_float(value).is_none() => String::new(),
        "uuid" => parse_uuid(value).unwrap_or_default(),
        _ => value.to_owned(),
    }
}
