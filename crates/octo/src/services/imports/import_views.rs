//! What the dashboard and the Octo apps read about imports. The names are a contract with both:
//! the apps decode these fields by name, so a rename here is a change there. Written in
//! camelCase, nulls kept.

use chrono::{DateTime, Utc};
use octo_core::i18n::Lang;
use octo_core::i18n::words::Words;
use octo_core::json::datetime;
use serde::Serialize;
use serde_json::Value;

/// Everything the import page shows for one person. LibraryProblem says why Octo cannot tell
/// which songs the library has, when it cannot; until then nothing is fetched.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportOverview {
    pub lists: Vec<ListSummary>,
    pub trickle: TrickleView,
    pub library_problem: Option<String>,
    /// Only for a family member whose missing songs wait for approval; absent for everyone else.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval: Option<ApprovalView>,
    /// Link refresh interval in hours (`Imports.RefreshHours`); 0 means scheduled link updates are off.
    pub refresh_hours: i32,
    /// The person's songs across all their lists, each once (octoImports 3).
    pub totals: ImportTotals,
}

/// The songs of all one person's lists, each counted once however many lists hold it:
/// `onServer` (here, or fetched), `saving` (queued or downloading), `playsFromWeb` (in a list
/// that streams, while songs from the web play for them), `waiting` (none of those). Of the
/// songs not here in their matched lists that are not gone, `keepable` is how many Keep copies
/// would queue now (no job holds the song, or none was found two weeks ago or more) and
/// `noCopy` how many no source had in the last two weeks. `etaHoursIfAll` is how many hours
/// keeping every keepable song takes, `etaHoursLeft` how many the songs being kept take; null
/// while nothing is kept an hour, keeping is paused, off or waits on something, and
/// `etaHoursIfAll` also while an approver says yes first. `destination` is `own` or `shared`;
/// `spaceLimitBytes` 0 and `roomFor` null mean there is no limit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportTotals {
    pub on_server: usize,
    pub plays_from_web: usize,
    pub waiting: usize,
    pub saving: usize,
    pub keepable: usize,
    pub no_copy: usize,
    pub eta_hours_if_all: Option<i64>,
    pub eta_hours_left: Option<i64>,
    pub destination: String,
    pub space_used_bytes: u64,
    pub space_limit_bytes: u64,
    pub room_for: Option<usize>,
}

/// A family member's lists fetch their missing songs only once `by` approves them. `askedUtc`
/// is when they asked for every list at once, while that ask waits; absent otherwise.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalView {
    pub needed: bool,
    pub by: String,
    #[serde(with = "datetime::utc_option", skip_serializing_if = "Option::is_none")]
    pub asked_utc: Option<DateTime<Utc>>,
}

/// One list. Partial says, in words, why it is not the whole source: a link that shows only its
/// first songs, or a list saved from a Spotify account that is never read again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ListSummary {
    pub id: String,
    pub name: String,
    pub source: String,
    pub by: Option<String>,
    pub image_url: Option<String>,
    pub total: i32,
    pub have: i32,
    pub missing: i32,
    pub queued: i32,
    pub downloading: i32,
    pub done: i32,
    pub not_found: i32,
    pub skipped: i32,
    pub keep_playlist: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub stream_without_downloading: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub streaming_playlist_id: Option<String>,
    pub playlist_id: Option<String>,
    pub playlist_note: Option<String>,
    pub get_missing: bool,
    pub partial: Option<String>,
    pub gone: bool,
    pub can_refresh: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub auto_refresh: bool,
    #[serde(with = "datetime::utc")]
    pub read_utc: DateTime<Utc>,
    #[serde(with = "datetime::utc_option")]
    pub matched_utc: Option<DateTime<Utc>>,
}

/// One song of a list, or of the trickle. Progress is 0 to 1 while it downloads.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackView {
    pub key: String,
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub seconds: Option<i32>,
    pub state: String,
    pub detail: Option<String>,
    pub library_id: Option<String>,
    pub progress: Option<f64>,
    #[serde(with = "datetime::utc_option")]
    pub updated_utc: Option<DateTime<Utc>>,
    /// The id this row plays as in its list's `oi` playlist, while the list streams.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub song_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ListDetail {
    pub list: ListSummary,
    pub tracks: Vec<TrackView>,
}

/// The trickle as one person sees it: its state (see `TrickleStates`), when the next song
/// starts, the pace, their counts, the song running now, and the songs that finished last.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrickleView {
    pub state: String,
    /// The state in the words a person reads; an app that does not know `state` shows these.
    pub label: String,
    #[serde(with = "datetime::utc_option")]
    pub next_utc: Option<DateTime<Utc>>,
    pub per_hour: i32,
    pub queued: i32,
    pub downloading: i32,
    pub done: i32,
    pub not_found: i32,
    pub skipped: i32,
    pub current: Option<TrackView>,
    pub recent: Vec<TrackView>,
    pub next: Vec<TrackView>,
}

/// The answer to an action: whether it did what was asked, what to tell the person (sentences
/// rendered in their language by [`ImportActionResult::json`], as `message`), and anything it
/// made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportActionResult {
    pub ok: bool,
    #[serde(skip)]
    pub words: Vec<Words>,
    pub url: Option<String>,
    pub list_id: Option<String>,
    pub count: i32,
    /// Every list the action brought in or changed (octoImports 3).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub list_ids: Vec<String>,
    /// How many hours the songs being kept for the person take now (octoImports 3).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eta_hours: Option<i64>,
}

impl ImportActionResult {
    pub fn ok(words: Words) -> Self {
        ImportActionResult {
            ok: true,
            words: vec![words],
            url: None,
            list_id: None,
            count: 0,
            list_ids: Vec::new(),
            eta_hours: None,
        }
    }

    pub fn failed(words: Words) -> Self {
        ImportActionResult {
            ok: false,
            ..Self::ok(words)
        }
    }

    /// These words, then `more` after them.
    #[must_use]
    pub fn and(mut self, more: Words) -> Self {
        self.words.push(more);
        self
    }

    /// These words, then every sentence of `more` after them.
    #[must_use]
    pub fn and_all(mut self, more: impl IntoIterator<Item = Words>) -> Self {
        self.words.extend(more);
        self
    }

    /// What to tell the person, in `lang`: each sentence, one space between them, and a full
    /// stop after a line that ends in a word or a bracket when another line follows it (a
    /// library-full line has none of its own).
    pub fn message(&self, lang: Lang) -> String {
        let said: Vec<String> = self.words.iter().map(|words| words.render(lang)).collect();
        let last = said.len().saturating_sub(1);
        said.into_iter()
            .enumerate()
            .map(|(at, text)| {
                if at < last && text.ends_with(|end: char| end.is_alphanumeric() || end == ')') {
                    format!("{text}.")
                } else {
                    text
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// The answer as the apps, the Family page and the dashboard read it, its `message` in
    /// `lang`.
    pub fn json(&self, lang: Lang) -> Value {
        let mut value = serde_json::to_value(self).unwrap_or_else(|_| Value::Object(Default::default()));
        if let Value::Object(map) = &mut value {
            map.insert("message".to_string(), Value::String(self.message(lang)));
        }
        value
    }

    pub fn with_count(mut self, count: i32) -> Self {
        self.count = count;
        self
    }

    pub fn with_list(mut self, list_id: Option<String>) -> Self {
        self.list_id = list_id;
        self
    }

    pub fn with_url(mut self, url: String) -> Self {
        self.url = Some(url);
        self
    }

    pub fn with_lists(mut self, list_ids: Vec<String>) -> Self {
        self.list_ids = list_ids;
        self
    }

    pub fn with_eta(mut self, eta_hours: Option<i64>) -> Self {
        self.eta_hours = eta_hours;
        self
    }
}
