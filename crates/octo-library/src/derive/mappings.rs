//! Navidrome's tag mappings (`resources/mappings.yaml` and `model/tag_mappings.go` of v0.65.0)
//! with the `Tags`, `Scanner.GenreSeparators` and `Scanner.ArtistSplitExceptions` settings applied.
//!
//! `mappings_table.rs` is generated from v0.65.0's yaml: `python3 tools/gen_mappings.py
//! <navidrome>/resources/mappings.yaml <dir>` writes it and `mappings.expected.json` into `<dir>`.

use std::collections::BTreeMap;

use regex::Regex;
use serde_json::{Value, json};
use unicode_general_category::{GeneralCategory, get_general_category};

use super::canonical_json;
use crate::ids::go_lower;
use crate::rules::NavidromeSettings;

#[path = "mappings_table.rs"]
mod table;

/// One mapping as the yaml gives it.
#[derive(Clone, Copy, Debug)]
pub(super) struct MappingRow {
    pub(super) name: &'static str,
    pub(super) aliases: &'static [&'static str],
    pub(super) kind: &'static str,
    pub(super) max_length: usize,
    pub(super) split: Option<&'static [&'static str]>,
    pub(super) album: bool,
}

pub(super) const MAIN_ROWS: &[MappingRow] = table::MAIN;
pub(super) const ADDITIONAL_ROWS: &[MappingRow] = table::ADDITIONAL;
pub(super) const ARTISTS_SPLIT: &[&str] = table::ARTISTS_SPLIT;
pub(super) const ROLES_SPLIT: &[&str] = table::ROLES_SPLIT;

/// Navidrome's `TagConf`.
#[derive(Clone, Debug, Default)]
pub(super) struct TagConf {
    pub(super) aliases: Vec<String>,
    /// `string`, `int`, `float`, `date`, `uuid`, `pair`, or empty for a string.
    pub(super) kind: String,
    pub(super) max_length: usize,
    /// `None` when the mapping has no `split` (Navidrome's nil slice), apart from an empty list.
    pub(super) split: Option<Vec<String>>,
    pub(super) split_rx: Option<Regex>,
    pub(super) exceptions_rx: Option<Regex>,
    pub(super) album: bool,
}

impl TagConf {
    fn from_row(row: &MappingRow) -> TagConf {
        TagConf {
            aliases: row.aliases.iter().map(|alias| (*alias).to_owned()).collect(),
            kind: row.kind.to_owned(),
            max_length: row.max_length,
            split: row
                .split
                .map(|split| split.iter().map(|s| (*s).to_owned()).collect()),
            split_rx: None,
            exceptions_rx: None,
            album: row.album,
        }
    }

    fn separators(split: &[&str]) -> TagConf {
        let split: Vec<String> = split.iter().map(|s| (*s).to_owned()).collect();
        TagConf {
            split_rx: compile_split(&split),
            split: Some(split),
            ..TagConf::default()
        }
    }

    /// Navidrome's `SplitTagValue`: each value split and trimmed; unchanged with no separators.
    pub(super) fn split_values(&self, values: &[String]) -> Vec<String> {
        match &self.split_rx {
            Some(rx) if !values.is_empty() => values
                .iter()
                .flat_map(|value| self.split_value(rx, value))
                .collect(),
            _ => values.to_vec(),
        }
    }

    /// Navidrome's `splitValue`: a separator inside a word-bounded exception does not split.
    fn split_value(&self, rx: &Regex, tag: &str) -> Vec<String> {
        let protected: Vec<(usize, usize)> = match &self.exceptions_rx {
            Some(exceptions) => exceptions
                .find_iter(tag)
                .map(|m| (m.start(), m.end()))
                .filter(|(start, end)| is_word_bounded(tag, *start, *end))
                .collect(),
            None => Vec::new(),
        };
        let mut parts = Vec::new();
        let mut start = 0;
        for sep in rx.find_iter(tag) {
            if protected
                .iter()
                .any(|(from, to)| sep.start() < *to && *from < sep.end())
            {
                continue;
            }
            parts.push(tag[start..sep.start()].trim().to_owned());
            start = sep.end();
        }
        parts.push(tag[start..].trim().to_owned());
        parts
    }
}

/// Navidrome's `isWordBounded`: no letter or decimal digit just before or after the span.
fn is_word_bounded(text: &str, start: usize, end: usize) -> bool {
    let before = text[..start].chars().next_back();
    let after = text[end..].chars().next();
    !before.is_some_and(is_word_char) && !after.is_some_and(is_word_char)
}

/// Go's `unicode.IsLetter || unicode.IsDigit`.
pub(super) fn is_word_char(c: char) -> bool {
    matches!(
        get_general_category(c),
        GeneralCategory::UppercaseLetter
            | GeneralCategory::LowercaseLetter
            | GeneralCategory::TitlecaseLetter
            | GeneralCategory::ModifierLetter
            | GeneralCategory::OtherLetter
            | GeneralCategory::DecimalNumber
    )
}

/// One entry of Navidrome's `Tags` setting.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct TagOverride {
    pub(super) ignore: bool,
    pub(super) aliases: Vec<String>,
    pub(super) kind: String,
    pub(super) max_length: usize,
    pub(super) split: Option<Vec<String>>,
    pub(super) album: bool,
}

/// The `Tags` setting by lowercased tag name (Navidrome's config reader lowercases keys). An entry
/// that is not an object, and a field of the wrong type, are left out.
pub(super) fn parse_overrides(tags: &Value) -> BTreeMap<String, TagOverride> {
    let mut overrides = BTreeMap::new();
    let Some(entries) = tags.as_object() else {
        return overrides;
    };
    for (name, entry) in entries {
        let Some(fields) = entry.as_object() else {
            continue;
        };
        let mut found = TagOverride::default();
        for (field, value) in fields {
            match go_lower(field).as_str() {
                "ignore" => found.ignore = value.as_bool().unwrap_or(false),
                "aliases" => found.aliases = strings_of(value).unwrap_or_default(),
                "type" => found.kind = value.as_str().unwrap_or("").to_owned(),
                "maxlength" => {
                    found.max_length = value.as_u64().and_then(|n| usize::try_from(n).ok()).unwrap_or(0);
                }
                "split" => found.split = strings_of(value),
                "album" => found.album = value.as_bool().unwrap_or(false),
                _ => {}
            }
        }
        overrides.insert(go_lower(name), found);
    }
    overrides
}

/// A JSON list of strings; `None` for anything else (`null` included), other items skipped.
fn strings_of(value: &Value) -> Option<Vec<String>> {
    value.as_array().map(|items| {
        items
            .iter()
            .filter_map(|item| item.as_str().map(str::to_owned))
            .collect()
    })
}

/// Navidrome's `compileSplitRegex`: one case-insensitive pattern over the non-empty separators.
pub(super) fn compile_split(split: &[String]) -> Option<Regex> {
    let escaped: Vec<String> = split
        .iter()
        .filter(|s| !s.is_empty())
        .map(|s| regex::escape(s))
        .collect();
    if escaped.is_empty() {
        return None;
    }
    Regex::new(&format!("(?i)({})", escaped.join("|"))).ok()
}

/// Navidrome's `compileExceptionsRegex`: the trimmed names, longest first then in byte order.
pub(super) fn compile_exceptions(exceptions: &[String]) -> Option<Regex> {
    let mut names: Vec<&str> = exceptions
        .iter()
        .map(|e| e.trim())
        .filter(|e| !e.is_empty())
        .collect();
    if names.is_empty() {
        return None;
    }
    names.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    let escaped: Vec<String> = names.iter().map(|name| regex::escape(name)).collect();
    Regex::new(&format!("(?i)({})", escaped.join("|"))).ok()
}

/// Navidrome's role names (`model.AllRoles`).
pub(super) const ALL_ROLES: [&str; 14] = [
    "artist",
    "albumartist",
    "composer",
    "conductor",
    "lyricist",
    "arranger",
    "producer",
    "director",
    "engineer",
    "mixer",
    "remixer",
    "djmixer",
    "performer",
    "maincredit",
];

/// Navidrome's `participantTagNames`: where the artist split exceptions apply.
pub(super) fn is_participant_tag(name: &str) -> bool {
    matches!(
        name,
        "artist"
            | "artists"
            | "artistsort"
            | "artistssort"
            | "albumartist"
            | "albumartists"
            | "albumartistsort"
            | "albumartistssort"
    ) || ALL_ROLES
        .iter()
        .any(|role| name == *role || name.strip_suffix("sort") == Some(*role))
}

/// Navidrome's mappings under one set of settings.
#[derive(Debug)]
pub struct Mappings {
    /// `TagMainMappings()`.
    pub(super) main: BTreeMap<String, TagConf>,
    /// `TagMappings()`: the additional mappings, then the main ones over them.
    pub(super) all: BTreeMap<String, TagConf>,
    /// `TagArtistsConf()`.
    pub(super) artists: TagConf,
    /// `TagRolesConf()`.
    pub(super) roles: TagConf,
    /// `Scanner.ArtistSplitExceptions` compiled.
    pub(super) exceptions: Option<Regex>,
}

impl Mappings {
    /// Navidrome's `loadTagMappings` and `parseMappings` under `settings`.
    pub fn build(settings: &NavidromeSettings) -> Mappings {
        let mut main: BTreeMap<String, TagConf> = MAIN_ROWS
            .iter()
            .map(|row| (row.name.to_owned(), TagConf::from_row(row)))
            .collect();
        let mut additional: BTreeMap<String, TagConf> = ADDITIONAL_ROWS
            .iter()
            .map(|row| (row.name.to_owned(), TagConf::from_row(row)))
            .collect();
        let overrides = parse_overrides(&settings.tags);

        let genre_has_aliases = overrides
            .get("genre")
            .is_some_and(|genre| !genre.aliases.is_empty());
        if !settings.genre_separators.is_empty() && !genre_has_aliases {
            let genre = main.entry("genre".to_owned()).or_default();
            let split: Vec<String> = settings.genre_separators.chars().map(String::from).collect();
            genre.split_rx = compile_split(&split);
            genre.split = Some(split);
        }

        for (name, entry) in &overrides {
            if entry.ignore {
                main.remove(name);
                additional.remove(name);
                continue;
            }
            let old = main
                .get(name)
                .or_else(|| additional.get(name))
                .cloned()
                .unwrap_or_default();
            let split = entry.split.clone().or(old.split);
            let conf = TagConf {
                aliases: if entry.aliases.is_empty() {
                    old.aliases
                } else {
                    entry.aliases.clone()
                },
                kind: if entry.kind.is_empty() {
                    old.kind
                } else {
                    entry.kind.clone()
                },
                max_length: if entry.max_length == 0 {
                    old.max_length
                } else {
                    entry.max_length
                },
                split_rx: split.as_deref().and_then(compile_split),
                split,
                exceptions_rx: None,
                album: entry.album || old.album,
            };
            if main.contains_key(name) {
                main.insert(name.clone(), conf);
            } else {
                additional.insert(name.clone(), conf);
            }
        }

        let main = collect(main);
        let mut all = collect(additional);
        for (name, conf) in &main {
            all.insert(name.clone(), conf.clone());
        }
        Mappings {
            main,
            all,
            artists: TagConf::separators(ARTISTS_SPLIT),
            roles: TagConf::separators(ROLES_SPLIT),
            exceptions: compile_exceptions(&settings.artist_split_exceptions),
        }
    }

    /// Navidrome's `WithParticipantExceptions`.
    pub(super) fn with_exceptions(&self, name: &str, conf: &TagConf) -> TagConf {
        let mut conf = conf.clone();
        if is_participant_tag(name) {
            conf.exceptions_rx = self.exceptions.clone();
        }
        conf
    }

    /// Navidrome's `AlbumLevelTags()`.
    pub(super) fn is_album_level(&self, name: &str) -> bool {
        self.all.get(name).is_some_and(|conf| conf.album)
    }
}

/// Navidrome's `collectTags`: names and aliases lowercased; a split kept only on a string tag,
/// whose pattern is compiled again. A non-string tag keeps a pattern an override compiled, as
/// Navidrome's does.
fn collect(mappings: BTreeMap<String, TagConf>) -> BTreeMap<String, TagConf> {
    let mut collected = BTreeMap::new();
    for (name, mut conf) in mappings {
        if let Some(split) = &conf.split {
            if !conf.kind.is_empty() && conf.kind != "string" {
                conf.split = None;
            } else {
                conf.split_rx = compile_split(split);
            }
        }
        conf.aliases = conf.aliases.iter().map(|alias| go_lower(alias)).collect();
        collected.insert(go_lower(&name), conf);
    }
    collected
}

/// The settings the mappings are built from, as one key.
#[allow(dead_code)]
pub(super) fn fingerprint(settings: &NavidromeSettings) -> String {
    canonical_json(&json!({
        "artist_split_exceptions": settings.artist_split_exceptions,
        "genre_separators": settings.genre_separators,
        "tags": settings.tags,
    }))
}
