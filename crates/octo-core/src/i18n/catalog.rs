//! The catalogs compiled into the binary: each language's surface files merged into one table.
//! A file that does not parse logs an error and adds nothing; the parity test in
//! `catalog_tests.rs` keeps every file parsing, and keeps keys apart across surfaces.

use std::collections::{BTreeMap, HashMap};
use std::sync::LazyLock;

use serde::Deserialize;

use super::Lang;

/// Every compiled-in catalog file: its language, surface and text.
pub(crate) const FILES: [(Lang, &str, &str); 8] = [
    (Lang::En, "shared", include_str!("../../i18n/shared/en.json")),
    (Lang::En, "family", include_str!("../../i18n/family/en.json")),
    (Lang::En, "player", include_str!("../../i18n/player/en.json")),
    (Lang::En, "admin", include_str!("../../i18n/admin/en.json")),
    (Lang::Ru, "shared", include_str!("../../i18n/shared/ru.json")),
    (Lang::Ru, "family", include_str!("../../i18n/family/ru.json")),
    (Lang::Ru, "player", include_str!("../../i18n/player/ru.json")),
    (Lang::Ru, "admin", include_str!("../../i18n/admin/ru.json")),
];

/// One catalog file as written: sentences by key, and plurals by key and CLDR form.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CatalogFile {
    pub(crate) strings: BTreeMap<String, String>,
    pub(crate) plurals: BTreeMap<String, BTreeMap<String, String>>,
}

/// Reads one catalog file.
pub(crate) fn parse(raw: &str) -> Result<CatalogFile, serde_json::Error> {
    serde_json::from_str(raw)
}

/// One language's surface files merged.
#[derive(Debug, Default)]
pub(crate) struct Table {
    strings: HashMap<String, String>,
    plurals: HashMap<String, BTreeMap<String, String>>,
}

/// The English and Russian tables.
#[derive(Debug, Default)]
pub(crate) struct Tables {
    en: Table,
    ru: Table,
}

impl Tables {
    /// The tables of `files`, each `(language, text)`.
    pub(crate) fn from_files(files: &[(Lang, &str)]) -> Tables {
        let mut tables = Tables::default();
        for (lang, raw) in files {
            match parse(raw) {
                Ok(file) => {
                    let table = tables.table_mut(*lang);
                    table.strings.extend(file.strings);
                    table.plurals.extend(file.plurals);
                }
                Err(e) => tracing::error!("A {} words catalog does not parse: {e}", lang.code()),
            }
        }
        tables
    }

    fn table(&self, lang: Lang) -> &Table {
        match lang {
            Lang::Ru => &self.ru,
            _ => &self.en,
        }
    }

    fn table_mut(&mut self, lang: Lang) -> &mut Table {
        match lang {
            Lang::Ru => &mut self.ru,
            _ => &mut self.en,
        }
    }

    /// The sentence `key` in `lang`, else in English, with the language it is written in.
    pub(crate) fn sentence(&self, lang: Lang, key: &str) -> Option<(&str, Lang)> {
        let own = Self::written_in(lang);
        self.table(own)
            .strings
            .get(key)
            .map(|text| (text.as_str(), own))
            .or_else(|| self.en.strings.get(key).map(|text| (text.as_str(), Lang::En)))
    }

    /// The plural forms of `key` in `lang`, else in English, with the language they are written in.
    pub(crate) fn plural_forms(&self, lang: Lang, key: &str) -> Option<(&BTreeMap<String, String>, Lang)> {
        let own = Self::written_in(lang);
        self.table(own)
            .plurals
            .get(key)
            .map(|forms| (forms, own))
            .or_else(|| self.en.plurals.get(key).map(|forms| (forms, Lang::En)))
    }

    /// The catalog language whose text `lang` shows: its own, or English for the pseudo-language.
    fn written_in(lang: Lang) -> Lang {
        match lang {
            Lang::Ru => Lang::Ru,
            _ => Lang::En,
        }
    }
}

/// The compiled-in tables.
pub(crate) static TABLES: LazyLock<Tables> = LazyLock::new(|| {
    let files: Vec<(Lang, &str)> = FILES.iter().map(|(lang, _, raw)| (*lang, *raw)).collect();
    Tables::from_files(&files)
});
