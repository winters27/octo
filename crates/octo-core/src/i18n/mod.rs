//! The words Octo's server says, in the language of whoever asked (PLAN §4.14 L3, §4.14b,
//! §4.14e, §4.14f F5): [`Lang`], the request's language; [`Key`] and [`key!`](crate::key), every
//! catalog key written in code; and [`words`], sentences, counts and numbers from the catalogs in
//! `crates/octo-core/i18n/<surface>/<lang>.json`, compiled in. The catalogs have the apps' shape
//! (`strings`, and `plurals` with CLDR forms). The web pages' catalogs live in `wwwroot/i18n/`
//! and one parity test reads both trees.

mod catalog;
pub mod words;

#[cfg(test)]
mod catalog_tests;
#[cfg(test)]
mod tests;

/// A language Octo speaks. English is the default and the fallback for a missing sentence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Lang {
    #[default]
    En,
    Ru,
    /// The test-only pseudo-language (`qps`): English wrapped in ⟦ ⟧, so a test finds any word
    /// that did not come through [`words`].
    #[cfg(feature = "pseudo-lang")]
    Pseudo,
}

impl Lang {
    /// The languages with catalogs, English first.
    pub const CATALOGS: [Lang; 2] = [Lang::En, Lang::Ru];

    /// The language a header value names, matched on its primary subtag ignoring case (`ru`,
    /// `RU`, `ru-RU`, `ru_RU`); None for an empty value or a language Octo does not speak.
    pub fn parse(value: &str) -> Option<Lang> {
        let primary = value.trim().split(['-', '_']).next().unwrap_or_default();
        match primary.to_ascii_lowercase().as_str() {
            "en" => Some(Lang::En),
            "ru" => Some(Lang::Ru),
            #[cfg(feature = "pseudo-lang")]
            "qps" => Some(Lang::Pseudo),
            _ => None,
        }
    }

    /// The code Octo sends in `Content-Language` and the web pages store.
    pub fn code(self) -> &'static str {
        match self {
            Lang::En => "en",
            Lang::Ru => "ru",
            #[cfg(feature = "pseudo-lang")]
            Lang::Pseudo => "qps",
        }
    }
}

/// A catalog key. Code writes one only with [`key!`](crate::key), so the key-use scan in
/// `catalog_tests.rs` sees every key the server uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Key(&'static str);

impl Key {
    /// For [`key!`](crate::key) alone; the key-use scan fails any other caller.
    #[doc(hidden)]
    pub const fn from_literal(key: &'static str) -> Key {
        Key(key)
    }

    pub fn as_str(self) -> &'static str {
        self.0
    }
}

impl std::fmt::Display for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

/// A catalog key, as `key!("family.leave.title")`.
#[macro_export]
macro_rules! key {
    ($key:literal) => {
        $crate::i18n::Key::from_literal($key)
    };
}

/// The names that stay as written in every language (brands, services, file types), from
/// `crates/octo-core/i18n/brands.json`. Tests take them out of Russian text before they look
/// for Latin letters.
pub fn brands() -> Vec<String> {
    serde_json::from_str(include_str!("../../i18n/brands.json")).unwrap_or_default()
}

/// The first Latin word left in `text` once its `{placeholders}` and every name in `allowed`
/// (longest first) are taken out; None when nothing Latin is left.
pub fn latin_left(text: &str, allowed: &[String]) -> Option<String> {
    let mut names: Vec<&str> = allowed
        .iter()
        .map(String::as_str)
        .filter(|name| !name.is_empty())
        .collect();
    names.sort_by_key(|name| std::cmp::Reverse(name.len()));
    let mut left = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('{') {
        left.push_str(&rest[..open]);
        match rest[open..].find('}') {
            Some(close) => {
                left.push(' ');
                rest = &rest[open + close + 1..];
            }
            None => {
                rest = &rest[open..];
                break;
            }
        }
    }
    left.push_str(rest);
    for name in names {
        left = left.replace(name, " ");
    }
    left.split(|c: char| !c.is_ascii_alphabetic())
        .find(|word| !word.is_empty())
        .map(str::to_string)
}
