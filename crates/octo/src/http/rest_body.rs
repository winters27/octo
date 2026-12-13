//! The one reading of a `/rest` request body: capped, and refused when its sign-in fields
//! disagree with the query's. Refusals are Subsonic errors with words, in the format the query
//! asked for.

use axum::body::{Body, Bytes};
use axum::http::header::{CONTENT_LENGTH, CONTENT_TYPE};
use axum::http::request::Parts;
use axum::response::Response;
use octo_subsonic::Parameters;
use octo_subsonic::subsonic_request_parser::{RequestParts, join_values, parse_query, read_request};

use crate::app::AppState;
use crate::http::body_budget::{self, Unread};
use crate::middleware::family_gate::{Format, subsonic_error_coded};

/// The most bytes a `/rest` body may hold (uploads and `importFile` have their own limits).
pub const REST_BODY_LIMIT: usize = 1 << 20;

pub const TOO_LARGE: &str = "That request is too large.";
/// The `octoCode` of the too-large refusal.
pub const TOO_LARGE_CODE: &str = "too_large";
pub const DISAGREE: &str = "Sign-in details disagree.";
pub const BUSY: &str = "Octo is taking in other uploads right now. Try again in a minute.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyRefusal {
    TooLarge,
    Disagree,
    Busy,
}

impl From<Unread> for BodyRefusal {
    fn from(unread: Unread) -> Self {
        match unread {
            Unread::TooLarge => BodyRefusal::TooLarge,
            Unread::Busy => BodyRefusal::Busy,
        }
    }
}

impl BodyRefusal {
    pub fn code(self) -> i32 {
        match self {
            BodyRefusal::TooLarge => 10,
            BodyRefusal::Disagree => 40,
            BodyRefusal::Busy => 0,
        }
    }

    pub fn words(self) -> &'static str {
        match self {
            BodyRefusal::TooLarge => TOO_LARGE,
            BodyRefusal::Disagree => DISAGREE,
            BodyRefusal::Busy => BUSY,
        }
    }

    /// The `octoCode` an app keys on, beside the code and words.
    pub fn octo_code(self) -> Option<&'static str> {
        match self {
            BodyRefusal::TooLarge => Some(TOO_LARGE_CODE),
            BodyRefusal::Disagree | BodyRefusal::Busy => None,
        }
    }
}

/// A body of at most `limit` bytes: refused by its stated length before a byte is read, or once
/// the bytes read pass the limit; then refused when its sign-in fields disagree with the query's.
pub async fn read_capped(parts: &Parts, body: Body, limit: usize) -> Result<Bytes, BodyRefusal> {
    let stated = parts
        .headers
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok());
    if stated.is_some_and(|length| length > limit as u64) {
        return Err(BodyRefusal::TooLarge);
    }
    let bytes = body_budget::read(body, limit).await?;
    let content_type = parts
        .headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok());
    let reading = read_request(&RequestParts {
        query: parts.uri.query(),
        content_type,
        content_length: Some(bytes.len() as u64),
        body: &bytes,
    });
    if reading.credentials_disagree() {
        return Err(BodyRefusal::Disagree);
    }
    Ok(bytes)
}

/// [`read_capped`], with a refusal as the whole answer.
#[allow(
    clippy::result_large_err,
    reason = "the error is the answer itself, sent at once"
)]
pub async fn read_rest_body(
    state: &AppState,
    parts: &Parts,
    body: Body,
    limit: usize,
) -> Result<Bytes, Response> {
    read_capped(parts, body, limit)
        .await
        .map_err(|refusal| refuse(state, parts, refusal))
}

/// The refusal as a Subsonic error, in the format the query names (the body is not trusted for
/// it).
pub fn refuse(state: &AppState, parts: &Parts, refusal: BodyRefusal) -> Response {
    let mut parameters = Parameters::new();
    for (key, values) in parse_query(parts.uri.query().unwrap_or("")).iter() {
        parameters.insert(key.to_string(), join_values(values));
    }
    subsonic_error_coded(
        state,
        &Format::of(&parameters),
        refusal.code(),
        refusal.words(),
        refusal.octo_code(),
    )
}
