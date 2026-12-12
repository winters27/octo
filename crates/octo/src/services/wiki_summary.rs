//! Keyless encyclopedia notes for library items: the one Wikidata item that carries a statement
//! (a MusicBrainz id under its property), that item's Wikipedia article in the first language
//! the server prefers that has one, and the article's lead summary. Wikidata and Wikipedia need
//! no key; every request carries Octo's User-Agent, as Wikimedia asks of automated clients.

use std::time::Duration;

use octo_core::common::{dotnet, octo_user_agent};
use octo_core::metadata::accept_language_header::AcceptLanguageHeader;
use octo_core::settings::MetadataSettings;
use reqwest::StatusCode;
use serde_json::Value;

use crate::services::framework::http::client_builder;

/// Wikidata's action API.
pub const WIKIDATA_API: &str = "https://www.wikidata.org/w/api.php";
/// The Wikidata property holding a MusicBrainz release group id.
pub const MUSICBRAINZ_RELEASE_GROUP: &str = "P436";
/// The Wikidata property holding a MusicBrainz artist id.
pub const MUSICBRAINZ_ARTIST: &str = "P434";

/// How one lookup came out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lookup<T> {
    Found(T),
    /// The source answered and has nothing that fits: worth keeping as an answer.
    NotFound,
    /// The source could not be reached, timed out or answered with an error: worth asking again.
    Unanswered,
}

/// An article's lead summary as plain text, the article's address, and its language.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    pub text: String,
    pub page_url: String,
    pub language: String,
}

pub struct WikiSummary {
    client: reqwest::Client,
    wikidata_api: String,
    wikipedia_root: Option<String>,
}

impl Default for WikiSummary {
    fn default() -> Self {
        Self::new()
    }
}

impl WikiSummary {
    const TIMEOUT: Duration = Duration::from_secs(10);

    pub fn new() -> Self {
        Self::with_bases(WIKIDATA_API, None)
    }

    /// A client asking `wikidata_api` for items and, when given, `<wikipedia_root>/<language>` in
    /// place of `https://<language>.wikipedia.org` for articles: a test's mock server.
    pub fn with_bases(wikidata_api: &str, wikipedia_root: Option<&str>) -> Self {
        let client = client_builder()
            .timeout(Self::TIMEOUT)
            .user_agent(octo_user_agent::value())
            .build()
            .expect("the Wikimedia HTTP client builds");
        Self {
            client,
            wikidata_api: wikidata_api.to_string(),
            wikipedia_root: wikipedia_root.map(|root| root.trim_end_matches('/').to_string()),
        }
    }

    /// The summary of the article about the one Wikidata item whose `property` statement is
    /// `value`, in the first of `languages` it has an article in. Two items carrying the same
    /// statement are a guess, so they answer [`Lookup::NotFound`].
    pub async fn by_statement(&self, property: &str, value: &str, languages: &[String]) -> Lookup<Summary> {
        if !is_property(property) || !is_statement_value(value) || languages.is_empty() {
            return Lookup::NotFound;
        }
        let search = format!("haswbstatement:{property}={value}");
        let found = self
            .get_json(
                &self.wikidata_api,
                &[
                    ("action", "query"),
                    ("list", "search"),
                    ("srsearch", &search),
                    ("srnamespace", "0"),
                    ("srlimit", "2"),
                    ("format", "json"),
                    ("formatversion", "2"),
                ],
            )
            .await;
        let item = match found.and_then(|doc| item_from_search(&doc)) {
            Lookup::Found(item) => item,
            Lookup::NotFound => return Lookup::NotFound,
            Lookup::Unanswered => return Lookup::Unanswered,
        };
        let sites = languages
            .iter()
            .map(|language| format!("{language}wiki"))
            .collect::<Vec<_>>()
            .join("|");
        let entity = self
            .get_json(
                &self.wikidata_api,
                &[
                    ("action", "wbgetentities"),
                    ("ids", &item),
                    ("props", "sitelinks"),
                    ("sitefilter", &sites),
                    ("format", "json"),
                    ("formatversion", "2"),
                ],
            )
            .await;
        let (language, title) = match entity.and_then(|doc| article_of(&doc, &item, languages)) {
            Lookup::Found(article) => article,
            Lookup::NotFound => return Lookup::NotFound,
            Lookup::Unanswered => return Lookup::Unanswered,
        };
        let url = format!(
            "{}/api/rest_v1/page/summary/{}",
            self.article_base(&language),
            dotnet::escape_data_string(&title.replace(' ', "_"))
        );
        self.get_json(&url, &[("redirect", "true")])
            .await
            .and_then(|doc| summary_from(&doc, &language))
    }

    fn article_base(&self, language: &str) -> String {
        match &self.wikipedia_root {
            Some(root) => format!("{root}/{language}"),
            None => format!("https://{language}.wikipedia.org"),
        }
    }

    /// One GET answered as JSON: a 404 is [`Lookup::NotFound`]; any other failure is
    /// [`Lookup::Unanswered`].
    async fn get_json(&self, url: &str, query: &[(&str, &str)]) -> Lookup<Value> {
        let Ok(reply) = self.client.get(url).query(query).send().await else {
            return Lookup::Unanswered;
        };
        match reply.status() {
            StatusCode::NOT_FOUND => Lookup::NotFound,
            status if status.is_success() => match reply.json::<Value>().await {
                Ok(doc) => Lookup::Found(doc),
                Err(_) => Lookup::Unanswered,
            },
            _ => Lookup::Unanswered,
        }
    }
}

impl<T> Lookup<T> {
    fn and_then<U>(self, next: impl FnOnce(T) -> Lookup<U>) -> Lookup<U> {
        match self {
            Lookup::Found(value) => next(value),
            Lookup::NotFound => Lookup::NotFound,
            Lookup::Unanswered => Lookup::Unanswered,
        }
    }

    pub fn is_unanswered(&self) -> bool {
        matches!(self, Lookup::Unanswered)
    }

    pub fn found(self) -> Option<T> {
        match self {
            Lookup::Found(value) => Some(value),
            Lookup::NotFound | Lookup::Unanswered => None,
        }
    }
}

/// The languages articles are looked for in: the primary subtag of each metadata language the
/// server is set to, in order, then English.
pub fn languages(settings: &MetadataSettings) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let configured = AcceptLanguageHeader::values(settings)
        .into_iter()
        .map(|entry| entry.value);
    for value in configured.chain(std::iter::once("en".to_string())) {
        let primary = value
            .split(['-', '_'])
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let usable = (2..=3).contains(&primary.len()) && primary.bytes().all(|b| b.is_ascii_lowercase());
        if usable && !out.contains(&primary) {
            out.push(primary);
        }
    }
    out
}

fn is_property(property: &str) -> bool {
    is_numbered(property, 'P')
}

/// `prefix` followed by one or more ASCII digits (`P436`, `Q42`).
fn is_numbered(text: &str, prefix: char) -> bool {
    text.strip_prefix(prefix)
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}

fn is_statement_value(value: &str) -> bool {
    !value.is_empty() && value.len() <= 64 && value.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// The one item a statement search found; none or several answer [`Lookup::NotFound`], and an
/// answer without a result list answers [`Lookup::Unanswered`].
pub fn item_from_search(doc: &Value) -> Lookup<String> {
    let Some(results) = doc
        .get("query")
        .and_then(|query| query.get("search"))
        .and_then(Value::as_array)
    else {
        return Lookup::Unanswered;
    };
    let items: Vec<&str> = results
        .iter()
        .filter_map(|result| result.get("title").and_then(Value::as_str))
        .filter(|title| is_numbered(title, 'Q'))
        .collect();
    match items.as_slice() {
        [item] => Lookup::Found((*item).to_string()),
        _ => Lookup::NotFound,
    }
}

/// The language and title of `item`'s article in the first of `languages` it has one in.
pub fn article_of(doc: &Value, item: &str, languages: &[String]) -> Lookup<(String, String)> {
    let Some(entity) = doc.get("entities").and_then(|entities| entities.get(item)) else {
        return Lookup::Unanswered;
    };
    let Some(sitelinks) = entity.get("sitelinks") else {
        return Lookup::NotFound;
    };
    for language in languages {
        let title = sitelinks
            .get(format!("{language}wiki"))
            .and_then(|link| link.get("title"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|title| !title.is_empty());
        if let Some(title) = title {
            return Lookup::Found((language.clone(), title.to_string()));
        }
    }
    Lookup::NotFound
}

/// An article summary: a disambiguation page or one with no text is [`Lookup::NotFound`].
pub fn summary_from(doc: &Value, language: &str) -> Lookup<Summary> {
    let kind = doc.get("type").and_then(Value::as_str).unwrap_or_default();
    let text = doc
        .get("extract")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    if kind == "disambiguation" || text.is_empty() {
        return Lookup::NotFound;
    }
    let page_url = doc
        .get("content_urls")
        .and_then(|urls| urls.get("desktop"))
        .and_then(|desktop| desktop.get("page"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    Lookup::Found(Summary {
        text: text.to_string(),
        page_url,
        language: language.to_string(),
    })
}
