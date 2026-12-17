//! Sentences Octo keeps on disk as facts, never as words (PLAN §4.14e, §4.14f F3, F4): a closed
//! kind with its values, rendered in the reader's language when someone reads it. On disk a
//! [`Facts`] writes the English sentence under its old field, so an older Octo reads the file as
//! before, and the kind's code and values beside it: `"Detail": "Fetched from Soulseek",
//! "DetailKind": "fetched", "DetailArgs": {"source": "Soulseek"}`. A code this build does not
//! know, or a file from before kinds, reads as [`Facts::Legacy`] with the English text, shown as
//! it is. Writers hand over a kind, so the two fields on disk always agree.

use std::collections::BTreeMap;
use std::marker::PhantomData;

use serde::de::{IgnoredAny, MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use crate::i18n::Lang;
use crate::i18n::words::Words;

/// A closed set of stored sentences: each kind's code on disk, its values and its words.
pub trait FactKind: Sized + Clone + PartialEq + Eq + std::fmt::Debug {
    /// The field an older Octo reads the English sentence from (`Failure`).
    const TEXT: &'static str;
    /// The field holding the kind's code (`FailureKind`).
    const KIND: &'static str;
    /// The field holding the kind's values (`FailureArgs`).
    const ARGS: &'static str;

    /// The kind's code on disk.
    fn code(&self) -> &'static str;

    /// The kind's values on disk, by name.
    fn args(&self) -> BTreeMap<String, String>;

    /// The kind `code` names with `args`, given the English sentence kept beside it; None for a
    /// code this build does not know or values it cannot read.
    fn read(code: &str, args: &BTreeMap<String, String>, english: Option<&str>) -> Option<Self>;

    /// The kind's sentence.
    fn words(&self) -> Words;

    /// The English sentence kept on disk and shown to an English reader: the kind's own words,
    /// unless the kind keeps the specific English it was given.
    fn english(&self) -> String {
        self.words().render(Lang::En)
    }
}

/// A stored sentence: a kind, or English text from before kinds (or from a newer Octo).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Facts<K> {
    Kind(K),
    Legacy(String),
}

impl<K: FactKind> Facts<K> {
    /// The sentence in `lang`. An English reader sees the kept English; any other reader sees
    /// the kind's words. Legacy text shows as it is.
    pub fn render(&self, lang: Lang) -> String {
        match self {
            Facts::Kind(kind) if lang == Lang::En => kind.english(),
            Facts::Kind(kind) => kind.words().render(lang),
            Facts::Legacy(text) => text.clone(),
        }
    }

    /// The English sentence on disk.
    pub fn english(&self) -> String {
        match self {
            Facts::Kind(kind) => kind.english(),
            Facts::Legacy(text) => text.clone(),
        }
    }

    /// The kind, unless this is legacy text.
    pub fn kind(&self) -> Option<&K> {
        match self {
            Facts::Kind(kind) => Some(kind),
            Facts::Legacy(_) => None,
        }
    }
}

impl<K> From<K> for Facts<K> {
    fn from(kind: K) -> Facts<K> {
        Facts::Kind(kind)
    }
}

impl<K: FactKind> Serialize for Facts<K> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry(K::TEXT, &self.english())?;
        if let Facts::Kind(kind) = self {
            map.serialize_entry(K::KIND, kind.code())?;
            let args = kind.args();
            if !args.is_empty() {
                map.serialize_entry(K::ARGS, &args)?;
            }
        }
        map.end()
    }
}

impl<'de, K: FactKind> Deserialize<'de> for Facts<K> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(FactsVisitor(PhantomData))
    }
}

struct FactsVisitor<K>(PhantomData<K>);

impl<'de, K: FactKind> Visitor<'de> for FactsVisitor<K> {
    type Value = Facts<K>;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "a map with {} or {}", K::TEXT, K::KIND)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Facts<K>, A::Error> {
        let mut text: Option<String> = None;
        let mut code: Option<String> = None;
        let mut args = BTreeMap::new();
        while let Some(name) = map.next_key::<String>()? {
            if name == K::TEXT {
                text = map.next_value::<Option<String>>()?;
            } else if name == K::KIND {
                code = map.next_value::<Option<String>>()?;
            } else if name == K::ARGS {
                if let Value::Object(values) = map.next_value::<Value>()? {
                    args = values
                        .into_iter()
                        .filter_map(|(name, value)| value.as_str().map(|text| (name, text.to_string())))
                        .collect();
                }
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        let read = code
            .as_deref()
            .and_then(|code| K::read(code, &args, text.as_deref()));
        match (read, text) {
            (Some(kind), _) => Ok(Facts::Kind(kind)),
            (None, Some(text)) => Ok(Facts::Legacy(text)),
            (None, None) => Err(serde::de::Error::custom(format!(
                "no {} and no {}",
                K::TEXT,
                K::KIND
            ))),
        }
    }
}

#[cfg(test)]
#[path = "facts_tests.rs"]
mod tests;
