//! Reading a selection and the other common parameters of a Manage request: `ids`, or `rules`
//! with `excludeIds`, or a staged selection (`stage`, or `runId` on the run actions), with the
//! `stamps` of the ids.

use std::collections::BTreeMap;

use super::errors::{ManageError, octo_code, words};
use super::rules::{Rules, validate};
use super::rules_sql::{ListKind, SqlScope};
use super::stage::MAX_PART_ENTRIES;

/// Where a request's parameters come from. `one` is the trimmed value, absent when empty;
/// `many` is every value of a repeated name (also spelled `name[]`), empty values left out.
pub trait Params {
    fn one(&self, name: &str) -> Option<String>;
    fn many(&self, name: &str) -> Vec<String>;
}

/// Parameters as a plain list of pairs.
#[derive(Debug, Clone, Default)]
pub struct ParamList(pub Vec<(String, String)>);

impl ParamList {
    pub fn of(pairs: &[(&str, &str)]) -> ParamList {
        ParamList(
            pairs
                .iter()
                .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
                .collect(),
        )
    }
}

impl Params for ParamList {
    fn one(&self, name: &str) -> Option<String> {
        self.0
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.trim().to_string())
            .filter(|value| !value.is_empty())
    }

    fn many(&self, name: &str) -> Vec<String> {
        let bracketed = format!("{name}[]");
        self.0
            .iter()
            .filter(|(key, _)| *key == name || *key == bracketed)
            .map(|(_, value)| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .collect()
    }
}

/// What a bulk or run action acts on.
#[derive(Debug, Clone)]
pub struct Selection {
    pub kind: ListKind,
    pub ids: Vec<String>,
    pub exclude: Vec<String>,
    pub rules: Option<Rules>,
    pub stamps: BTreeMap<String, String>,
    /// The staged selection's id; the other fields are empty until it is filled.
    pub stage: Option<String>,
}

impl Selection {
    /// Reads `kind` and the selection. A stage plus any selection field is "Send the selection
    /// once."; more than 5,000 ids or exclusions is the cap words; ids with rules or exclusions
    /// is "Send the selection once."; exclusions without rules, or nothing at all, is a missing
    /// parameter.
    pub fn read<P: Params + ?Sized>(params: &P) -> Result<Selection, ManageError> {
        let kind = read_kind(params)?;
        let ids = params.many("ids");
        let exclude = params.many("excludeIds");
        let rules_text = params.one("rules");
        let stamps_text = params.one("stamps");
        if let Some(stage) = params.one("stage").or_else(|| params.one("runId")) {
            if !ids.is_empty() || !exclude.is_empty() || rules_text.is_some() || stamps_text.is_some() {
                return Err(ManageError::new(10, octo_code::STAGE_TWICE, words::STAGE_TWICE));
            }
            if !valid_run_id(&stage) {
                return Err(ManageError::bad_param(words::BAD_RUN_ID));
            }
            return Ok(Selection {
                kind,
                ids,
                exclude,
                rules: None,
                stamps: BTreeMap::new(),
                stage: Some(stage),
            });
        }
        if ids.len() > MAX_PART_ENTRIES || exclude.len() > MAX_PART_ENTRIES {
            return Err(ManageError::new(10, octo_code::TOO_LARGE, words::TOO_LARGE));
        }
        if !ids.is_empty() && (rules_text.is_some() || !exclude.is_empty()) {
            return Err(ManageError::new(10, octo_code::STAGE_TWICE, words::STAGE_TWICE));
        }
        if !exclude.is_empty() && rules_text.is_none() {
            return Err(ManageError::missing());
        }
        let rules = rules_text.as_deref().map(read_rules).transpose()?;
        if ids.is_empty() && rules.is_none() {
            return Err(ManageError::missing());
        }
        let stamps = stamps_text
            .as_deref()
            .map(read_stamps)
            .transpose()?
            .unwrap_or_default();
        Ok(Selection {
            kind,
            ids,
            exclude,
            rules,
            stamps,
            stage: None,
        })
    }
}

/// `kind`: `song` (the default), `album` or `artist`.
pub fn read_kind<P: Params + ?Sized>(params: &P) -> Result<ListKind, ManageError> {
    match params.one("kind").as_deref() {
        None | Some("song") => Ok(ListKind::Song),
        Some("album") => Ok(ListKind::Album),
        Some("artist") => Ok(ListKind::Artist),
        Some(_) => Err(ManageError::bad_param(words::BAD_KIND)),
    }
}

/// Rules as JSON text, parsed and checked against the limits.
pub fn read_rules(text: &str) -> Result<Rules, ManageError> {
    let rules = Rules::parse(text)?;
    validate(&rules)?;
    Ok(rules)
}

/// `stamps`: a JSON object of song id to change stamp.
pub fn read_stamps(text: &str) -> Result<BTreeMap<String, String>, ManageError> {
    let stamps: BTreeMap<String, String> =
        serde_json::from_str(text).map_err(|_| ManageError::bad_param(words::BAD_STAMPS))?;
    if stamps.len() > MAX_PART_ENTRIES {
        return Err(ManageError::new(10, octo_code::TOO_LARGE, words::TOO_LARGE));
    }
    Ok(stamps)
}

/// A selection id: 16 to 64 characters of `A-Z`, `a-z`, `0-9`, `-` and `_`.
pub fn valid_run_id(text: &str) -> bool {
    (16..=64).contains(&text.len())
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// A whole number from `min` to `max`, or None when it was not sent.
pub fn read_number<P: Params + ?Sized>(
    params: &P,
    name: &str,
    min: u64,
    max: u64,
) -> Result<Option<u64>, ManageError> {
    match params.one(name) {
        None => Ok(None),
        Some(text) => match text.parse::<u64>() {
            Ok(value) if (min..=max).contains(&value) => Ok(Some(value)),
            _ => Err(ManageError::bad_param(words::bad_number(name))),
        },
    }
}

/// `true` or `false` (also `1` and `0`), or None when it was not sent.
pub fn read_bool<P: Params + ?Sized>(params: &P, name: &str) -> Result<Option<bool>, ManageError> {
    match params.one(name).map(|text| text.to_ascii_lowercase()).as_deref() {
        None => Ok(None),
        Some("true" | "1") => Ok(Some(true)),
        Some("false" | "0") => Ok(Some(false)),
        Some(_) => Err(ManageError::bad_param(words::bad_flag(name))),
    }
}

/// Who is reading a Manage list, and what they may see.
#[derive(Debug, Clone)]
pub struct Viewer {
    pub user: String,
    pub admin: bool,
    pub scope: SqlScope,
}

impl Viewer {
    /// `libs`: the libraries the person sees (None: every library). `clean_only`: a kid. An
    /// admin's rules may name missing, trashed and unreadable songs, as `SqlScope::for_principal`
    /// allows.
    pub fn new(
        user: &str,
        admin: bool,
        libs: Option<Vec<i64>>,
        clean_only: bool,
        unrated_is_explicit: bool,
    ) -> Viewer {
        Viewer {
            user: user.to_string(),
            admin,
            scope: SqlScope {
                libs,
                clean_only,
                unrated_is_explicit,
                admin,
                with_missing: admin,
            },
        }
    }
}
