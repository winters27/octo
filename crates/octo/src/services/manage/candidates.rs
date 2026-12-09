//! Covers `findCovers` found, each kept on the server behind an opaque token with the id it was
//! found for and the admin who asked. A request names a token, never an address, so Octo only
//! ever fetches an address it found itself.

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use axum::body::Bytes;
use parking_lot::Mutex;

use super::errors::{ManageError, octo_code};
use super::image_in::{UPLOAD_LIMIT, too_large};

/// How long a token lives, on the Manage clock.
pub const TOKEN_TTL_MS: i64 = 1_800_000;
/// The most tokens kept per admin; the oldest goes first.
pub const PER_ADMIN: usize = 100;
/// The longest side of a preview.
pub const PREVIEW_PX: u32 = 600;
/// The most covers one `findCovers` answers.
pub const MOST_FOUND: usize = 12;
/// How long one cover fetch may take.
pub const FETCH_TIMEOUT: Duration = Duration::from_secs(20);

pub const GONE: &str = "That cover is no longer available. Search for covers again.";
pub const UNREACHABLE: &str = "Octo couldn't get that cover. Search for covers again.";

/// One found cover, as the server keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub url: String,
    pub item: String,
    pub source: String,
    pub width: u32,
    pub height: u32,
}

struct Kept {
    token: String,
    candidate: Candidate,
    at_ms: i64,
}

/// The tokens of every admin, in memory only.
#[derive(Default)]
pub struct CandidateCache {
    by_admin: Mutex<HashMap<String, VecDeque<Kept>>>,
}

pub fn gone() -> ManageError {
    ManageError::new(70, octo_code::CANDIDATE_GONE, GONE)
}

impl CandidateCache {
    /// Keeps `candidate` for `admin` and answers its new token: 32 lower-case hex digits.
    pub fn issue(&self, admin: &str, candidate: Candidate, now_ms: i64) -> String {
        let token = hex::encode(rand::random::<[u8; 16]>());
        let mut by_admin = self.by_admin.lock();
        let kept = by_admin.entry(admin.to_string()).or_default();
        kept.retain(|entry| now_ms - entry.at_ms <= TOKEN_TTL_MS);
        while kept.len() >= PER_ADMIN {
            kept.pop_front();
        }
        kept.push_back(Kept {
            token: token.clone(),
            candidate,
            at_ms: now_ms,
        });
        token
    }

    /// The cover behind `token` when `admin` was given it, it has not expired and, with `item`,
    /// it was found for that id; else the "no longer available" error.
    pub fn get(
        &self,
        admin: &str,
        token: &str,
        item: Option<&str>,
        now_ms: i64,
    ) -> Result<Candidate, ManageError> {
        let mut by_admin = self.by_admin.lock();
        let Some(kept) = by_admin.get_mut(admin) else {
            return Err(gone());
        };
        kept.retain(|entry| now_ms - entry.at_ms <= TOKEN_TTL_MS);
        let token = token.trim();
        let found = kept
            .iter()
            .find(|entry| entry.token == token)
            .map(|entry| entry.candidate.clone());
        match found {
            Some(candidate) if item.is_none_or(|item| item.trim() == candidate.item) => Ok(candidate),
            _ => Err(gone()),
        }
    }
}

/// The pixel size a Deezer cover address names (`.../1000x1000-000000-80-0-0.jpg`); zeros when
/// it names none.
pub fn size_from_url(url: &str) -> (u32, u32) {
    let name = url.rsplit('/').next().unwrap_or("");
    let first = name.split(['-', '.']).next().unwrap_or("");
    match first.split_once('x') {
        Some((width, height)) => (width.parse().unwrap_or(0), height.parse().unwrap_or(0)),
        None => (0, 0),
    }
}

/// The picture at `url`, read at most [`UPLOAD_LIMIT`] bytes while it streams.
pub async fn fetch_capped(http: &reqwest::Client, url: &str) -> Result<Bytes, ManageError> {
    let unreachable = || ManageError::new(0, "", UNREACHABLE);
    let mut response = http
        .get(url)
        .timeout(FETCH_TIMEOUT)
        .send()
        .await
        .map_err(|_| unreachable())?;
    if !response.status().is_success() {
        return Err(unreachable());
    }
    if response
        .content_length()
        .is_some_and(|length| length > UPLOAD_LIMIT as u64)
    {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| unreachable())? {
        if bytes.len() + chunk.len() > UPLOAD_LIMIT {
            return Err(too_large());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(Bytes::from(bytes))
}
