//! Reads a media server's web API for a move. A dropped connection is tried again, and a read
//! that still fails says so in plain words, so no caller mistakes it for an empty answer.

use std::time::Duration;

use reqwest::StatusCode;
use serde_json::Value;

use super::{build_http_client_with, read_capped_bytes};
use crate::services::migration::reader::MigrationError;

const READ_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_ANSWER_BYTES: usize = 128 * 1024 * 1024;
const TRIES: u32 = 3;
const RETRY_WAIT: Duration = if cfg!(test) {
    Duration::from_millis(5)
} else {
    Duration::from_millis(700)
};
/// Most items one list is read to.
const MAX_LIST_ITEMS: usize = 500_000;

/// How many items a list is asked for at once. Tests ask for few, so each of them turns pages.
pub(super) const fn page_size(most: usize) -> usize {
    if cfg!(test) { 3 } else { most }
}

/// Why a read failed: the server's status when it answered, and words for a person.
#[derive(Debug, Clone)]
pub(super) struct ReadFailure {
    pub status: Option<u16>,
    pub words: String,
}

impl ReadFailure {
    pub fn new(words: impl Into<String>) -> Self {
        Self {
            status: None,
            words: words.into(),
        }
    }

    /// The server has no such method, so it holds nothing of that kind.
    pub fn not_offered(&self) -> bool {
        matches!(self.status, Some(404 | 405 | 410 | 501))
    }
}

impl std::fmt::Display for ReadFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.words)
    }
}

/// How a server pages its lists: the two query names, how many to ask for at once, and where the
/// items and the full count sit in an answer.
#[derive(Clone, Copy)]
pub(super) struct Paging {
    pub start_key: &'static str,
    pub size_key: &'static str,
    pub size: usize,
    pub items: &'static str,
    pub total: Option<&'static str>,
}

/// How far a list was read, its full length when the server says, and why it stopped early.
#[derive(Debug, Clone, Default)]
pub(super) struct ListRead {
    pub read: usize,
    pub total: Option<usize>,
    pub stopped: Option<ReadFailure>,
}

impl ListRead {
    /// What is missing, or `None` when the whole list was read.
    pub fn shortfall(&self) -> Option<String> {
        let why = match (&self.stopped, self.total) {
            (Some(failure), _) => failure.words.clone(),
            (None, Some(total)) if self.read < total => "the server stopped sending them".to_string(),
            _ => return None,
        };
        Some(match self.total {
            Some(total) => format!("only {} of {total} could be read ({why})", self.read),
            None if self.read == 0 => format!("none could be read ({why})"),
            None => format!("only the first {} could be read ({why})", self.read),
        })
    }
}

/// Takes an answer out of its envelope, or finds the failure inside it.
type Opening = fn(Value) -> Result<Value, ReadFailure>;

pub(super) struct SourceServer {
    client: reqwest::Client,
    base: String,
    headers: Vec<(&'static str, String)>,
    opening: Opening,
}

impl SourceServer {
    pub fn opening(self, opening: Opening) -> Self {
        Self { opening, ..self }
    }

    pub fn new(base: String, headers: Vec<(&'static str, String)>) -> Result<Self, MigrationError> {
        Ok(Self {
            client: build_http_client_with(READ_TIMEOUT)?,
            base,
            headers,
            opening: Ok,
        })
    }

    pub async fn json(&self, path: &str, query: &[(&str, String)]) -> Result<Value, ReadFailure> {
        let mut attempt = 1;
        loop {
            match self.try_json(path, query).await {
                Ok(value) => return Ok(value),
                Err((failure, again)) if !again || attempt == TRIES => return Err(failure),
                Err(_) => tokio::time::sleep(RETRY_WAIT * attempt).await,
            }
            attempt += 1;
        }
    }

    async fn try_json(&self, path: &str, query: &[(&str, String)]) -> Result<Value, (ReadFailure, bool)> {
        let mut request = self.client.get(format!("{}{path}", self.base)).query(query);
        for (name, value) in &self.headers {
            request = request.header(*name, value);
        }
        let response = request.send().await.map_err(|e| {
            let words = if e.is_timeout() {
                "it took too long to answer".to_string()
            } else if e.is_connect() {
                format!("it can't be reached: {}", e.without_url())
            } else {
                "the connection dropped".to_string()
            };
            (ReadFailure::new(words), true)
        })?;
        let status = response.status();
        if !status.is_success() {
            return Err(refusal(status));
        }
        let body = read_capped_bytes(response, MAX_ANSWER_BYTES)
            .await
            .map_err(|_| (ReadFailure::new("the connection dropped partway"), true))?;
        serde_json::from_slice(&body)
            .map_err(|_| ReadFailure::new("it sent something Octo can't read"))
            .and_then(self.opening)
            .map_err(|failure| (failure, false))
    }

    /// Reads a paged list to its end, handing over each item in order. A server that doesn't tell
    /// the full count is asked until a page comes back empty, or the same again.
    pub async fn list(
        &self,
        path: &str,
        query: &[(&str, String)],
        paging: Paging,
        each: &mut (dyn FnMut(&Value) + Send),
    ) -> ListRead {
        let mut so_far = ListRead::default();
        let mut page_before: Option<Value> = None;
        loop {
            if so_far.read >= MAX_LIST_ITEMS {
                so_far.stopped = Some(ReadFailure::new(format!(
                    "Octo reads at most {MAX_LIST_ITEMS} of them"
                )));
                return so_far;
            }
            let mut page: Vec<(&str, String)> = query.to_vec();
            page.push((paging.start_key, so_far.read.to_string()));
            page.push((paging.size_key, paging.size.to_string()));
            let answer = match self.json(path, &page).await {
                Ok(answer) => answer,
                Err(failure) => {
                    so_far.stopped = Some(failure);
                    return so_far;
                }
            };
            if so_far.total.is_none() {
                so_far.total = paging
                    .total
                    .and_then(|pointer| answer.pointer(pointer))
                    .and_then(whole_number)
                    .and_then(|total| usize::try_from(total).ok());
            }
            let items = answer
                .pointer(paging.items)
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or_default();
            let Some(first) = items.first() else {
                return so_far;
            };
            if so_far.total.is_none() && page_before.as_ref() == Some(first) {
                return so_far;
            }
            page_before = Some(first.clone());
            items.iter().for_each(&mut *each);
            so_far.read += items.len();
            if so_far.total.is_some_and(|total| so_far.read >= total) {
                return so_far;
            }
        }
    }
}

/// The words for a status that is no answer, and whether asking again could help.
fn refusal(status: StatusCode) -> (ReadFailure, bool) {
    let words = match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            format!("it refused the key or password ({})", status.as_u16())
        }
        StatusCode::NOT_FOUND => "it has nothing at that address (404)".to_string(),
        _ => format!("it answered with an error ({})", status.as_u16()),
    };
    let passing = matches!(
        status,
        StatusCode::TOO_MANY_REQUESTS | StatusCode::REQUEST_TIMEOUT
    );
    let again = passing || (status.is_server_error() && status != StatusCode::NOT_IMPLEMENTED);
    let failure = ReadFailure {
        status: Some(status.as_u16()),
        words,
    };
    (failure, again)
}

/// A text field, or a number given where text is usual.
pub(super) fn text(item: &Value, key: &str) -> Option<String> {
    let found = match item.get(key)? {
        Value::String(s) => s.trim().to_string(),
        Value::Number(n) => n.to_string(),
        _ => return None,
    };
    (!found.is_empty()).then_some(found)
}

pub(super) fn whole_number(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_f64().map(|n| n as i64))
        .or_else(|| value.as_str().and_then(|s| s.trim().parse().ok()))
}

pub(super) fn number(item: &Value, key: &str) -> Option<i64> {
    item.get(key).and_then(whole_number)
}

pub(super) fn flag(item: &Value, key: &str) -> bool {
    item.get(key).and_then(Value::as_bool).unwrap_or(false)
}
