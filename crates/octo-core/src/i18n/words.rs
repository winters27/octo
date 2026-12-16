//! Sentences, counts and numbers in a [`Lang`]: [`t`], [`plural`], [`num`], [`plural_form`], and
//! [`Words`], a sentence kept as its key and values and rendered once the reader's language is
//! known. Placeholders are `{name}`. A value is text or a number, and a number is written the
//! language's way (`5,661`; in Russian `5 661` with U+00A0). A sentence missing in Russian is
//! the English one, and a key missing in English is the key itself. In debug builds a sentence
//! that lacks one of its values, is given a value it does not use, or (in Russian) has more than
//! one count agreeing with a word panics, so the test that renders it fails.

use super::catalog::TABLES;
use super::{Key, Lang};

/// A value for a placeholder: text as it is, or a number written the language's way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Arg {
    Text(String),
    Num(u64),
}

impl From<&str> for Arg {
    fn from(text: &str) -> Arg {
        Arg::Text(text.to_string())
    }
}

impl From<String> for Arg {
    fn from(text: String) -> Arg {
        Arg::Text(text)
    }
}

impl From<&String> for Arg {
    fn from(text: &String) -> Arg {
        Arg::Text(text.clone())
    }
}

impl From<u64> for Arg {
    fn from(n: u64) -> Arg {
        Arg::Num(n)
    }
}

impl From<u32> for Arg {
    fn from(n: u32) -> Arg {
        Arg::Num(u64::from(n))
    }
}

impl From<usize> for Arg {
    fn from(n: usize) -> Arg {
        Arg::Num(u64::try_from(n).unwrap_or(u64::MAX))
    }
}

/// A CLDR cardinal plural form, named as the catalogs name it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluralForm {
    One,
    Few,
    Many,
    Other,
}

impl PluralForm {
    pub fn as_str(self) -> &'static str {
        match self {
            PluralForm::One => "one",
            PluralForm::Few => "few",
            PluralForm::Many => "many",
            PluralForm::Other => "other",
        }
    }
}

/// The CLDR form of a whole number `n` in `lang`. English: one for 1, else other. Russian: one
/// when n % 10 is 1 and n % 100 is not 11; few when n % 10 is 2 to 4 and n % 100 is not 12 to
/// 14; many for every other whole number.
pub fn plural_form(lang: Lang, n: u64) -> PluralForm {
    match lang {
        Lang::Ru => {
            let (ten, hundred) = (n % 10, n % 100);
            if ten == 1 && hundred != 11 {
                PluralForm::One
            } else if (2..=4).contains(&ten) && !(12..=14).contains(&hundred) {
                PluralForm::Few
            } else {
                PluralForm::Many
            }
        }
        _ if n == 1 => PluralForm::One,
        _ => PluralForm::Other,
    }
}

/// `n` with its thousands grouped the language's way: `5,661` in English, `5 661` with U+00A0
/// in Russian.
pub fn num(lang: Lang, n: u64) -> String {
    let separator = match lang {
        Lang::Ru => '\u{a0}',
        _ => ',',
    };
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() * 2);
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            out.push(separator);
        }
        out.push(digit);
    }
    out
}

/// The sentence `key` in `lang` with its placeholders filled.
pub fn t(lang: Lang, key: Key, args: &[(&str, Arg)]) -> String {
    let found = TABLES.sentence(lang, key.as_str());
    debug_assert!(found.is_some(), "{key} is not a sentence in the English catalog");
    let Some((template, written_in)) = found else {
        return key.as_str().to_string();
    };
    dress(lang, fill(written_in, key.as_str(), template, args, None))
}

/// The sentence `key` for `n` things in `lang`: the CLDR form for `n`, with `{count}` set to `n`
/// grouped the language's way.
pub fn plural(lang: Lang, key: Key, n: u64, args: &[(&str, Arg)]) -> String {
    let found = TABLES.plural_forms(lang, key.as_str());
    debug_assert!(found.is_some(), "{key} is not a plural in the English catalog");
    let Some((forms, written_in)) = found else {
        return key.as_str().to_string();
    };
    let template = forms
        .get(plural_form(written_in, n).as_str())
        .or_else(|| forms.get(PluralForm::Other.as_str()))
        .map_or(key.as_str(), String::as_str);
    dress(lang, fill(written_in, key.as_str(), template, args, Some(n)))
}

/// A sentence kept as its key and values, rendered once the reader's language is known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Words {
    key: Key,
    count: Option<u64>,
    args: Vec<(&'static str, Arg)>,
}

impl Words {
    /// The sentence `key`.
    pub fn new(key: Key) -> Words {
        Words {
            key,
            count: None,
            args: Vec::new(),
        }
    }

    /// The plural sentence `key` for `n` things.
    pub fn plural(key: Key, n: u64) -> Words {
        Words {
            key,
            count: Some(n),
            args: Vec::new(),
        }
    }

    /// These words with `{name}` set to `value`.
    #[must_use]
    pub fn arg(mut self, name: &'static str, value: impl Into<Arg>) -> Words {
        self.args.push((name, value.into()));
        self
    }

    pub fn key(&self) -> Key {
        self.key
    }

    /// The sentence in `lang`.
    pub fn render(&self, lang: Lang) -> String {
        match self.count {
            Some(n) => plural(lang, self.key, n, &self.args),
            None => t(lang, self.key, &self.args),
        }
    }
}

#[cfg(feature = "pseudo-lang")]
fn dress(lang: Lang, text: String) -> String {
    if lang == Lang::Pseudo {
        format!("\u{27e6}{text}\u{27e7}")
    } else {
        text
    }
}

#[cfg(not(feature = "pseudo-lang"))]
fn dress(_lang: Lang, text: String) -> String {
    text
}

fn is_name(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// The placeholder names of `template`, in order, repeats kept.
pub(crate) fn placeholders(template: &str) -> Vec<&str> {
    let mut names = Vec::new();
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        let after = &rest[open + 1..];
        match after.find('}') {
            Some(close) if is_name(&after[..close]) => {
                names.push(&after[..close]);
                rest = &after[close + 1..];
            }
            _ => rest = after,
        }
    }
    names
}

/// `template` with each `{name}` set from `args` (and `{count}` from `count`), in one pass, so a
/// value holding braces is never filled again. A placeholder with no value stays as written.
pub(crate) fn fill(
    written_in: Lang,
    key: &str,
    template: &str,
    args: &[(&str, Arg)],
    count: Option<u64>,
) -> String {
    if cfg!(debug_assertions) {
        check(written_in, key, template, args, count);
    }
    let mut out = String::with_capacity(template.len() + 16);
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        match after.find('}') {
            Some(close) if is_name(&after[..close]) => {
                let name = &after[..close];
                match value_of(written_in, name, args, count) {
                    Some(value) => out.push_str(&value),
                    None => {
                        out.push('{');
                        out.push_str(name);
                        out.push('}');
                    }
                }
                rest = &after[close + 1..];
            }
            _ => {
                out.push('{');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

fn value_of(written_in: Lang, name: &str, args: &[(&str, Arg)], count: Option<u64>) -> Option<String> {
    if let Some(n) = count.filter(|_| name == "count") {
        return Some(num(written_in, n));
    }
    args.iter()
        .find(|(arg, _)| *arg == name)
        .map(|(_, value)| match value {
            Arg::Text(text) => text.clone(),
            Arg::Num(n) => num(written_in, *n),
        })
}

/// Whether every `{name}` in `template` follows `: `, the «label: number» form of a count that
/// agrees with nothing.
fn after_label(template: &str, name: &str) -> bool {
    let token = format!("{{{name}}}");
    template
        .match_indices(&token)
        .all(|(at, _)| template[..at].ends_with(": "))
}

fn check(written_in: Lang, key: &str, template: &str, args: &[(&str, Arg)], count: Option<u64>) {
    let names = placeholders(template);
    for name in &names {
        let given = (count.is_some() && *name == "count") || args.iter().any(|(arg, _)| arg == name);
        debug_assert!(given, "{key}: no value for {{{name}}}");
    }
    for (arg, _) in args {
        debug_assert!(names.contains(arg), "{key}: {{{arg}}} is not in the sentence");
        debug_assert!(
            count.is_none() || *arg != "count",
            "{key}: plural sets {{count}} itself"
        );
    }
    if written_in == Lang::Ru {
        let agreeing = args
            .iter()
            .filter(|(arg, value)| matches!(value, Arg::Num(_)) && !after_label(template, arg))
            .count();
        let allowed = usize::from(count.is_none());
        debug_assert!(
            agreeing <= allowed,
            "{key}: more than one count agrees with a word; write the others as «label: {{n}}»"
        );
    }
}
