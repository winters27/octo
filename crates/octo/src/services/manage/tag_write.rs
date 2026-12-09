//! What a Manage edit may change in a song's tags, how each value is checked, how it is written
//! into a file's tags, and how a file's tags read back through the scanner's own extractor.

use std::collections::BTreeMap;
use std::io::SeekFrom;
use std::path::Path;
use std::sync::{Arc, LazyLock, OnceLock};

use octo_library::derive::NavidromeDeriver;
use octo_library::extract::RustExtractor;
use octo_library::read::{DeriveInput, Deriver, Extractor, ParseBudget, ReadSeek};
use octo_library::rules::newest_table;
use octo_library::{LibPath, LibraryRules, NavidromeSettings, SongFacts};
use octo_media::tags::edit_fields;
use octo_media::tags::tag_writer_extras::{self as extras, TagField, TagFields};
use octo_media::tags::{Format, TagError, TagFile};
use serde_json::{Map, Value};

use crate::services::gate::gated_fs::{self, PassSet};
use crate::services::gate::library_read::{open_tags_handle, with_file_lock};
use crate::services::manage::errors::{ManageError, octo_code};
use crate::services::manage::rules_sql::ListKind;

/// The tag values of one file, keyed by the names in [`TAG_KEYS`]. Text is a string, numbers a
/// number (`null` when unset), multi-value tags an array of strings, `compilation` a bool,
/// `explicitstatus` one of `"explicit"`, `"clean"` or `""`.
pub type TagValues = BTreeMap<String, Value>;

/// The words for a file type whose tags Octo cannot write.
pub const NOT_EDITABLE: &str = "Octo can't edit tags in this file type yet.";

/// The song tags a Manage edit can change, in the inspector's order.
pub const TAG_KEYS: [&str; 17] = [
    "title",
    "artist",
    "albumartist",
    "album",
    "track",
    "disc",
    "year",
    "originaldate",
    "genre",
    "composer",
    "lyricist",
    "bpm",
    "explicitstatus",
    "compilation",
    "label",
    "isrc",
    "comment",
];

/// The tags an album edit can change; each is written to every song of the album.
pub const ALBUM_KEYS: [&str; 7] = [
    "album",
    "albumartist",
    "year",
    "originaldate",
    "genre",
    "compilation",
    "label",
];

/// The longest text value, and the comment's.
const MAX_TEXT: usize = 1_000;
const MAX_COMMENT: usize = 10_000;
/// The most values one multi-value tag takes.
const MAX_VALUES: usize = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FieldKind {
    Text { max_chars: usize },
    Many,
    Number { max: u32 },
    Date,
    Flag,
    Explicit,
}

struct FieldSpec {
    key: &'static str,
    label: &'static str,
    kind: FieldKind,
}

const FIELDS: [FieldSpec; 17] = [
    FieldSpec {
        key: "title",
        label: "Title",
        kind: FieldKind::Text { max_chars: MAX_TEXT },
    },
    FieldSpec {
        key: "artist",
        label: "Artist",
        kind: FieldKind::Many,
    },
    FieldSpec {
        key: "albumartist",
        label: "Album artist",
        kind: FieldKind::Many,
    },
    FieldSpec {
        key: "album",
        label: "Album",
        kind: FieldKind::Text { max_chars: MAX_TEXT },
    },
    FieldSpec {
        key: "track",
        label: "Track",
        kind: FieldKind::Number { max: 999 },
    },
    FieldSpec {
        key: "disc",
        label: "Disc",
        kind: FieldKind::Number { max: 999 },
    },
    FieldSpec {
        key: "year",
        label: "Year",
        kind: FieldKind::Number { max: 9999 },
    },
    FieldSpec {
        key: "originaldate",
        label: "Original date",
        kind: FieldKind::Date,
    },
    FieldSpec {
        key: "genre",
        label: "Genre",
        kind: FieldKind::Many,
    },
    FieldSpec {
        key: "composer",
        label: "Composer",
        kind: FieldKind::Many,
    },
    FieldSpec {
        key: "lyricist",
        label: "Lyricist",
        kind: FieldKind::Many,
    },
    FieldSpec {
        key: "bpm",
        label: "BPM",
        kind: FieldKind::Number { max: 999 },
    },
    FieldSpec {
        key: "explicitstatus",
        label: "Explicit",
        kind: FieldKind::Explicit,
    },
    FieldSpec {
        key: "compilation",
        label: "Part of a compilation",
        kind: FieldKind::Flag,
    },
    FieldSpec {
        key: "label",
        label: "Label",
        kind: FieldKind::Text { max_chars: MAX_TEXT },
    },
    FieldSpec {
        key: "isrc",
        label: "ISRC",
        kind: FieldKind::Text { max_chars: MAX_TEXT },
    },
    FieldSpec {
        key: "comment",
        label: "Comment",
        kind: FieldKind::Text {
            max_chars: MAX_COMMENT,
        },
    },
];

/// One checked value. Text `None`, an empty list, number 0, explicit `None` clear the field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SetValue {
    Text(Option<String>),
    Many(Vec<String>),
    Number(u32),
    Flag(bool),
    Explicit(Option<i32>),
}

/// One field of a Manage edit and its checked value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetField {
    pub key: &'static str,
    pub value: SetValue,
}

fn invalid(message: String) -> ManageError {
    ManageError::new(10, octo_code::SET_INVALID, message)
}

/// Checks an edit's `set` object for songs or albums and answers its fields in the table's
/// order. A key that is absent stays unchanged; `""`, `null` and `[]` clear. Keys match the
/// table without regard to case or surrounding spaces (`AlbumArtist` is `albumartist`), and
/// every answered key is the table's lower-case one.
pub fn parse_set(kind: ListKind, set: &Value) -> Result<Vec<SetField>, ManageError> {
    parse_checked(kind, set, true)
}

/// [`parse_set`] for a put back: the values a file held before an edit go back as they were, so a
/// number past the table's top, a long text, a long list or a date in another form is taken. The
/// keys and the value shapes are checked as for an edit.
pub fn parse_restore(kind: ListKind, set: &Value) -> Result<Vec<SetField>, ManageError> {
    parse_checked(kind, set, false)
}

fn parse_checked(kind: ListKind, set: &Value, limits: bool) -> Result<Vec<SetField>, ManageError> {
    if kind == ListKind::Artist {
        return Err(invalid(
            "Artists are changed by merging, splitting or their picture, not by tags.".to_string(),
        ));
    }
    let Some(object) = set.as_object() else {
        return Err(invalid(
            "The changes must be a JSON object of tag names and values.".to_string(),
        ));
    };
    if object.is_empty() {
        return Err(invalid("Choose at least one field to change.".to_string()));
    }
    let mut given: Vec<(&'static str, &Value)> = Vec::with_capacity(object.len());
    for (key, raw) in object {
        let lower = key.trim().to_ascii_lowercase();
        let Some(spec) = FIELDS.iter().find(|spec| spec.key == lower) else {
            return Err(invalid(format!("Octo can't change a tag named \"{key}\".")));
        };
        if kind == ListKind::Album && !ALBUM_KEYS.contains(&spec.key) {
            return Err(invalid(format!(
                "{} can't be changed for a whole album. Open its songs to change it.",
                spec.label
            )));
        }
        if given.iter().any(|(seen, _)| *seen == spec.key) {
            return Err(invalid(format!("{} is named twice in the changes.", spec.label)));
        }
        given.push((spec.key, raw));
    }
    let mut fields = Vec::with_capacity(given.len());
    for spec in &FIELDS {
        if let Some((_, raw)) = given.iter().find(|(seen, _)| *seen == spec.key) {
            fields.push(SetField {
                key: spec.key,
                value: parse_value(spec, raw, limits)?,
            });
        }
    }
    Ok(fields)
}

/// One value of `spec`; without `limits` the table's lengths, counts, top numbers and date form
/// are not applied.
fn parse_value(spec: &FieldSpec, raw: &Value, limits: bool) -> Result<SetValue, ManageError> {
    let label = spec.label;
    match spec.kind {
        FieldKind::Text { max_chars } => match raw {
            Value::Null => Ok(SetValue::Text(None)),
            Value::String(text) => {
                let text = text.trim();
                if limits && text.chars().count() > max_chars {
                    return Err(invalid(format!("{label} is too long.")));
                }
                Ok(SetValue::Text((!text.is_empty()).then(|| text.to_string())))
            }
            _ => Err(invalid(format!("{label} must be text."))),
        },
        FieldKind::Many => {
            let items: Vec<&str> = match raw {
                Value::Null => Vec::new(),
                Value::String(text) => vec![text.as_str()],
                Value::Array(values) => {
                    let mut items = Vec::with_capacity(values.len());
                    for value in values {
                        match value {
                            Value::String(text) => items.push(text.as_str()),
                            _ => return Err(invalid(format!("{label} must be text or a list of text."))),
                        }
                    }
                    items
                }
                _ => return Err(invalid(format!("{label} must be text or a list of text."))),
            };
            let mut values: Vec<String> = Vec::new();
            for item in items {
                let item = item.trim();
                if item.is_empty() {
                    continue;
                }
                if limits && item.chars().count() > MAX_TEXT {
                    return Err(invalid(format!("{label} is too long.")));
                }
                if !values.iter().any(|kept| kept == item) {
                    values.push(item.to_string());
                }
            }
            if limits && values.len() > MAX_VALUES {
                return Err(invalid(format!("{label} can hold at most 100 values.")));
            }
            Ok(SetValue::Many(values))
        }
        FieldKind::Number { max } => {
            let words = || invalid(format!("{label} must be a whole number from 0 to {max}."));
            let number = match raw {
                Value::Null => 0,
                Value::Number(number) => number
                    .as_u64()
                    .and_then(|number| u32::try_from(number).ok())
                    .ok_or_else(words)?,
                Value::String(text) if text.trim().is_empty() => 0,
                Value::String(text) => {
                    let text = text.trim();
                    if !text.bytes().all(|byte| byte.is_ascii_digit()) {
                        return Err(words());
                    }
                    text.parse::<u32>().map_err(|_| words())?
                }
                _ => return Err(words()),
            };
            if limits && number > max {
                return Err(words());
            }
            Ok(SetValue::Number(number))
        }
        FieldKind::Date => {
            let words = || invalid("Original date must look like 2001, 2001-05 or 2001-05-03.".to_string());
            match raw {
                Value::Null => Ok(SetValue::Text(None)),
                Value::String(text) if text.trim().is_empty() => Ok(SetValue::Text(None)),
                Value::String(text) => {
                    let text = text.trim();
                    if !limits || is_date(text) {
                        Ok(SetValue::Text(Some(text.to_string())))
                    } else {
                        Err(words())
                    }
                }
                _ => Err(words()),
            }
        }
        FieldKind::Flag => match raw {
            Value::Null => Ok(SetValue::Flag(false)),
            Value::Bool(flag) => Ok(SetValue::Flag(*flag)),
            Value::String(text) if text.trim().is_empty() || text.trim() == "false" => {
                Ok(SetValue::Flag(false))
            }
            Value::String(text) if text.trim() == "true" => Ok(SetValue::Flag(true)),
            _ => Err(invalid("Part of a compilation must be on or off.".to_string())),
        },
        FieldKind::Explicit => match raw {
            Value::Null => Ok(SetValue::Explicit(None)),
            Value::String(text) => match text.trim() {
                "" => Ok(SetValue::Explicit(None)),
                "explicit" => Ok(SetValue::Explicit(Some(1))),
                "clean" => Ok(SetValue::Explicit(Some(2))),
                _ => Err(invalid(
                    "Explicit must be Explicit, Clean or Not set.".to_string(),
                )),
            },
            _ => Err(invalid(
                "Explicit must be Explicit, Clean or Not set.".to_string(),
            )),
        },
    }
}

/// `YYYY`, `YYYY-MM` or `YYYY-MM-DD`, with a real month and day number.
fn is_date(text: &str) -> bool {
    let parts: Vec<&str> = text.split('-').collect();
    let digits = |part: &str, len: usize| part.len() == len && part.bytes().all(|byte| byte.is_ascii_digit());
    let in_range =
        |part: &str, low: u32, high: u32| part.parse::<u32>().is_ok_and(|n| (low..=high).contains(&n));
    match parts.as_slice() {
        [year] => digits(year, 4),
        [year, month] => digits(year, 4) && digits(month, 2) && in_range(month, 1, 12),
        [year, month, day] => {
            digits(year, 4)
                && digits(month, 2)
                && in_range(month, 1, 12)
                && digits(day, 2)
                && in_range(day, 1, 31)
        }
        _ => false,
    }
}

/// The checked fields as the JSON object [`parse_set`] reads, for the run's stored `set`.
pub fn set_to_value(fields: &[SetField]) -> Value {
    let mut object = Map::new();
    for field in fields {
        let value = match &field.value {
            // A put back of the year carries the whole date; the year field's value stays its
            // number.
            SetValue::Text(Some(date)) if field.key == "year" => {
                year_of(date).map_or(Value::Null, Value::from)
            }
            SetValue::Text(text) => Value::String(text.clone().unwrap_or_default()),
            SetValue::Many(values) => Value::Array(values.iter().cloned().map(Value::String).collect()),
            SetValue::Number(0) => Value::Null,
            SetValue::Number(number) => Value::from(*number),
            SetValue::Flag(flag) => Value::Bool(*flag),
            SetValue::Explicit(Some(1)) => Value::String("explicit".to_string()),
            SetValue::Explicit(Some(_)) => Value::String("clean".to_string()),
            SetValue::Explicit(None) => Value::String(String::new()),
        };
        object.insert(field.key.to_string(), value);
    }
    Value::Object(object)
}

/// Refuses a file type whose tags Octo cannot write.
pub fn check_format(format: Format) -> Result<(), ManageError> {
    if format == Format::Other {
        return Err(ManageError::new(10, octo_code::NOT_EDITABLE, NOT_EDITABLE));
    }
    Ok(())
}

/// Whether a file with this suffix is one Octo can write tags into (the tag layer's own list,
/// without the types it reads only).
pub fn editable_suffix(suffix: &str) -> bool {
    matches!(
        suffix.to_ascii_lowercase().as_str(),
        "mp3"
            | "mp2"
            | "mp1"
            | "mpa"
            | "flac"
            | "ogg"
            | "oga"
            | "opus"
            | "spx"
            | "m4a"
            | "m4b"
            | "m4p"
            | "m4r"
            | "m4v"
            | "mp4"
            | "3gp"
            | "aif"
            | "aiff"
            | "aifc"
            | "wav"
            | "wave"
    )
}

/// Writes every field into the file's tags. The file is saved by the caller (the tag funnel).
pub fn apply_set(file: &mut TagFile, fields: &[SetField]) -> Result<(), TagError> {
    if file.format() == Format::Other {
        return Err(TagError::Unsupported(NOT_EDITABLE.to_string()));
    }
    for field in fields {
        apply_one(file, field);
    }
    Ok(())
}

fn apply_one(file: &mut TagFile, field: &SetField) {
    match (field.key, &field.value) {
        ("title", SetValue::Text(text)) => file.set_title(text.as_deref()),
        ("album", SetValue::Text(text)) => file.set_album(text.as_deref()),
        ("artist", SetValue::Many(values)) => {
            extras::set_artists_with_multi(file, values);
            keep_list_in_step(file, TagFields::ARTISTS, values);
        }
        ("albumartist", SetValue::Many(values)) => {
            extras::set_album_artists_with_multi(file, values);
            keep_list_in_step(file, TagFields::ALBUM_ARTISTS, values);
        }
        ("genre", SetValue::Many(values)) => file.set_genres(values),
        ("composer", SetValue::Many(values)) => file.set_composers(values),
        ("lyricist", SetValue::Many(values)) => edit_fields::set_lyricists(file, values),
        ("track", SetValue::Number(number)) => file.set_track(*number),
        ("disc", SetValue::Number(number)) => file.set_disc(*number),
        ("year", SetValue::Number(number)) => file.set_year(*number),
        ("year", SetValue::Text(Some(date))) => extras::set_recording_date(file, date),
        ("bpm", SetValue::Number(number)) => file.set_bpm(*number),
        ("originaldate", SetValue::Text(Some(date))) => extras::set_original_date(file, Some(date)),
        ("originaldate", SetValue::Text(None)) => extras::clear_original_date(file),
        ("explicitstatus", SetValue::Explicit(Some(value))) => extras::set_advisory(file, Some(*value)),
        ("explicitstatus", SetValue::Explicit(None)) => extras::clear_advisory(file),
        ("compilation", SetValue::Flag(flag)) => extras::set_compilation(file, *flag),
        ("label", SetValue::Text(text)) => extras::set_or_clear_text(file, TagFields::LABEL, text.as_deref()),
        ("isrc", SetValue::Text(text)) => extras::set_or_clear_text(file, TagFields::ISRC, text.as_deref()),
        ("comment", SetValue::Text(text)) => edit_fields::set_comment(file, text.as_deref()),
        // `parse_set` pairs every key with its kind; nothing else reaches here.
        _ => {}
    }
}

/// A file that carries the multi-value field (`ARTISTS`, `ALBUMARTISTS`) on any tag version gets
/// it rewritten with the new list, because readers prefer it to the single-value frame; an
/// empty list takes it off.
fn keep_list_in_step(file: &mut TagFile, field: TagField, values: &[String]) {
    if values.is_empty() {
        extras::set_or_clear_text(file, field, None);
    } else if !extras::read_values(file, field).is_empty() {
        extras::set_multi(file, field, values);
    }
}

/// The tags whose full value this file keeps as a year only.
pub fn year_only_fields(file: &TagFile) -> Vec<&'static str> {
    if edit_fields::original_date_year_only(file) {
        vec!["originaldate"]
    } else {
        Vec::new()
    }
}

/// [`year_only_fields`] of the file at `path`, read through the gate under the file's shared
/// lock. Empty when the file cannot be read.
pub fn year_only_at(passes: &PassSet, path: &Path) -> Vec<&'static str> {
    let Ok(mut handle) = gated_fs::open_read(passes, path) else {
        return Vec::new();
    };
    open_tags_handle(path, &mut handle)
        .map(|file| year_only_fields(&file))
        .unwrap_or_default()
}

static DERIVER: LazyLock<NavidromeDeriver> = LazyLock::new(NavidromeDeriver::new);
static SETTINGS: LazyLock<NavidromeSettings> = LazyLock::new(NavidromeSettings::default);
static RULES: LazyLock<LibraryRules> = LazyLock::new(|| LibraryRules::defaults(newest_table()));

/// An extractor without `ffprobe`, for read-backs when the caller has none of its own. Every
/// format Octo writes tags into is read without `ffprobe`.
pub fn spare_extractor() -> Arc<dyn Extractor> {
    static SPARE: OnceLock<Arc<dyn Extractor>> = OnceLock::new();
    Arc::clone(SPARE.get_or_init(|| RustExtractor::new(None) as Arc<dyn Extractor>))
}

/// The key of a run item's `before` that keeps the file's whole recording date beside its year,
/// so a put back of the year writes the date the file held (`1999-04-05`, not `1999`). It is
/// never one of [`TAG_KEYS`].
pub const RECORDING_DATE: &str = "recordingdate";

/// The year a date text starts with.
fn year_of(date: &str) -> Option<u32> {
    date.trim()
        .get(..4)
        .filter(|head| head.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|head| head.parse().ok())
}

/// Reads one file's tags through `extractor` and the scanner's deriver, as [`TagValues`]. The
/// deriver's settings are its defaults, the same for every read, so two reads of one file
/// compare equal. A caller reading a library file holds its shared lock ([`read_back`] does).
pub fn read_values(
    extractor: &dyn Extractor,
    file: &mut dyn ReadSeek,
    path: &Path,
) -> Result<TagValues, String> {
    read_dated(extractor, file, path).map(|(values, _)| values)
}

/// [`read_values`] and the file's whole recording date as it reads (empty when it has none).
pub fn read_dated(
    extractor: &dyn Extractor,
    file: &mut dyn ReadSeek,
    path: &Path,
) -> Result<(TagValues, String), String> {
    let size = file.seek(SeekFrom::End(0)).map_err(|error| error.to_string())?;
    file.seek(SeekFrom::Start(0)).map_err(|error| error.to_string())?;
    let name = LibPath::from_os(path.file_name().unwrap_or_default());
    let raw = extractor
        .extract(file, &name, size, &ParseBudget::new())
        .map_err(|error| error.to_string())?;
    let input = DeriveInput {
        raw: &raw,
        navidrome_path: &name,
        navidrome_library_id: 1,
    };
    let facts = DERIVER
        .derive(&input, &SETTINGS, &RULES)
        .map_err(|error| error.to_string())?;
    let tags = DERIVER.mapped_tags(&raw, &SETTINGS);
    let recorded = tags
        .get("recordingdate")
        .and_then(|values| values.first())
        .cloned()
        .unwrap_or_default();
    Ok((values_of(&facts, &tags), recorded))
}

/// Reads the file at `path` back, through the gate and under the file's shared lock. Never call
/// it while holding that file's lock already: the lock is not reentrant.
pub fn read_back(passes: &PassSet, extractor: &dyn Extractor, path: &Path) -> Result<TagValues, String> {
    read_back_dated(passes, extractor, path).map(|(values, _)| values)
}

/// [`read_back`] and the file's whole recording date ([`read_dated`]).
pub fn read_back_dated(
    passes: &PassSet,
    extractor: &dyn Extractor,
    path: &Path,
) -> Result<(TagValues, String), String> {
    with_file_lock(path, || {
        let mut file = gated_fs::open_read(passes, path).map_err(|error| error.to_string())?;
        read_dated(extractor, &mut file, path)
    })
}

/// A run item's `before`: the values of `fields`' keys, and, when the year is written and the
/// file's recording date says more than its year, that whole date under [`RECORDING_DATE`].
pub fn before_of(values: &TagValues, fields: &[SetField], recorded: &str) -> TagValues {
    let mut before = pick(values, fields);
    let recorded = recorded.trim();
    if fields.iter().any(|field| field.key == "year") && recorded.len() > 4 && year_of(recorded).is_some() {
        before.insert(RECORDING_DATE.to_string(), Value::String(recorded.to_string()));
    }
    before
}

/// A put back's year field writes the whole recording date `before` kept for that year.
pub fn restore_recording_date(fields: &mut [SetField], before: &Map<String, Value>) {
    let Some(Value::String(date)) = before.get(RECORDING_DATE) else {
        return;
    };
    for field in fields.iter_mut().filter(|field| field.key == "year") {
        if let SetValue::Number(year) = field.value
            && year > 0
            && year_of(date) == Some(year)
        {
            field.value = SetValue::Text(Some(date.trim().to_string()));
        }
    }
}

/// The values of `fields`' keys only, for a run's `before` and `after`.
pub fn pick(values: &TagValues, fields: &[SetField]) -> TagValues {
    fields
        .iter()
        .filter_map(|field| {
            values
                .get(field.key)
                .map(|value| (field.key.to_string(), value.clone()))
        })
        .collect()
}

/// A song's derived facts as [`TagValues`], with `tags` the read's mapped tags
/// ([`NavidromeDeriver::mapped_tags`]). Names come from what the file holds: an untagged title,
/// album, artist or album artist is empty, never the deriver's stand-in or fallback.
pub fn values_of(facts: &SongFacts, tags: &BTreeMap<String, Vec<String>>) -> TagValues {
    let first = |name: &str| -> String {
        tags.get(name)
            .and_then(|values| values.first())
            .cloned()
            .unwrap_or_default()
    };
    let tagged = |names: &[&str]| -> bool {
        names.iter().any(|name| {
            tags.get(*name)
                .is_some_and(|values| values.iter().any(|v| !v.trim().is_empty()))
        })
    };
    let credits = |role: &str| -> Value {
        let mut names: Vec<Value> = Vec::new();
        for credit in facts
            .credits
            .iter()
            .filter(|credit| credit.role == role && credit.sub_role.is_empty())
        {
            let name = Value::String(credit.name.clone());
            if !names.contains(&name) {
                names.push(name);
            }
        }
        Value::Array(names)
    };
    let number = |value: i64| {
        if value > 0 {
            Value::from(value)
        } else {
            Value::Null
        }
    };
    let mut out = TagValues::new();
    out.insert("title".to_string(), Value::String(first("title")));
    out.insert(
        "artist".to_string(),
        if tagged(&["artist", "artists"]) {
            credits("artist")
        } else {
            Value::Array(Vec::new())
        },
    );
    out.insert(
        "albumartist".to_string(),
        if tagged(&["albumartist", "albumartists"]) {
            credits("albumartist")
        } else {
            Value::Array(Vec::new())
        },
    );
    out.insert("album".to_string(), Value::String(first("album")));
    out.insert("track".to_string(), number(facts.track_number));
    out.insert("disc".to_string(), number(facts.disc_number));
    // The year the file's recording date holds. The deriver's year moves to the original date's
    // when the recording date is not earlier, which is not what the file holds.
    let recorded = first("recordingdate");
    let year = recorded
        .get(..4)
        .and_then(|year| year.parse::<i64>().ok())
        .unwrap_or(0);
    out.insert("year".to_string(), number(year));
    out.insert(
        "originaldate".to_string(),
        Value::String(facts.original_date.clone()),
    );
    out.insert(
        "genre".to_string(),
        Value::Array(facts.genres.iter().cloned().map(Value::String).collect()),
    );
    out.insert("composer".to_string(), credits("composer"));
    out.insert("lyricist".to_string(), credits("lyricist"));
    out.insert(
        "bpm".to_string(),
        facts.bpm.filter(|bpm| *bpm > 0).map_or(Value::Null, Value::from),
    );
    let explicit = match facts.explicit_status.as_str() {
        "e" => "explicit",
        "c" => "clean",
        _ => "",
    };
    out.insert("explicitstatus".to_string(), Value::String(explicit.to_string()));
    out.insert("compilation".to_string(), Value::Bool(facts.compilation));
    out.insert("label".to_string(), Value::String(first("recordlabel")));
    out.insert("isrc".to_string(), Value::String(first("isrc")));
    out.insert("comment".to_string(), Value::String(facts.comment.clone()));
    out
}
