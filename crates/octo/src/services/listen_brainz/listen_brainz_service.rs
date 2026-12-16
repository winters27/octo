//! Submits listens to ListenBrainz, and checks a listener's token for the dashboard.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use octo_core::common::{dotnet, octo_user_agent};
use octo_core::json::element::{get_boolean, get_string, try_get_property};
use octo_core::settings::{ListenDestination, SettingsStore};
use parking_lot::Mutex;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use serde::Serialize;
use serde_json::{Map, Value, json};
use tracing::{info, warn};

use super::listen_server;
use crate::services::family::MemberCredentials;
use crate::services::framework::HttpAnswer;
use crate::services::framework::http::client_builder;

/// The last submission failure seen for one listener, cleared as soon as a submission or
/// token update succeeds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SubmissionTrouble {
    pub status: Option<u16>,
    pub kind: String,
    pub message: String,
    pub at_utc: String,
}

/// The token check's answer: whether the token is valid, whose it is, what came of it as a
/// closed kind (the Family page says it in the reader's language), the server asked, and the
/// English to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenValidation {
    pub valid: bool,
    pub user_name: Option<String>,
    pub kind: TokenCheck,
    pub server: String,
    pub detail: String,
}

/// What a token check came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenCheck {
    /// No token to check.
    NoToken,
    /// The server took it.
    Valid,
    /// The server said the token is wrong (401).
    Rejected,
    /// The server limited checks (429).
    RateLimited,
    /// The server answered with an error.
    ServerError,
    /// The server said the token is not valid.
    NotValid,
    /// The answer could not be read.
    Unreadable,
    /// The server could not be reached or is not a ListenBrainz server; the detail says why.
    Unreachable,
}

impl TokenValidation {
    fn refused(kind: TokenCheck, server: &str, detail: impl Into<String>) -> Self {
        Self {
            valid: false,
            user_name: None,
            kind,
            server: server.to_string(),
            detail: detail.into(),
        }
    }
}

#[derive(Debug, Clone)]
struct QueuedListen {
    username: String,
    artist: String,
    title: String,
    album: Option<String>,
    duration_seconds: Option<i32>,
    listened_at_utc: DateTime<Utc>,
    proven: Option<octo_core::soulseek::ProvenIds>,
    attempts: u8,
    solo: bool,
}

#[derive(Default)]
struct ListenerQueue {
    pending: VecDeque<QueuedListen>,
    draining: bool,
    next_at: Option<Instant>,
}

/// One listener's server, with the address its calls go to.
struct Server {
    to: ListenDestination,
    base: String,
    /// What people read for it: "ListenBrainz", or a host.
    name: String,
}

impl Server {
    fn is_listen_brainz(&self) -> bool {
        self.to.url.is_empty()
    }

    fn timeout(&self) -> Duration {
        if self.is_listen_brainz() {
            ListenBrainzService::CLIENT_TIMEOUT
        } else {
            listen_server::OTHER_SERVER_TIMEOUT
        }
    }

    /// What a refusal said, for the log; nothing for a server Octo does not know.
    fn said(&self, answer: &HttpAnswer) -> String {
        if self.is_listen_brainz() {
            answer.text().trim().to_string()
        } else {
            String::new()
        }
    }
}

struct Sent {
    answer: reqwest::Result<HttpAnswer>,
    reset_in: Option<Duration>,
    remaining: Option<u32>,
}

enum BatchOutcome {
    Done(Duration),
    Retry { status: Option<u16>, wait: Duration },
    SplitToSingle(Duration),
}

struct DrainGuard<'a> {
    service: &'a ListenBrainzService,
    key: String,
    active: bool,
}

impl Drop for DrainGuard<'_> {
    fn drop(&mut self) {
        if self.active
            && let Some(entry) = self.service.queues.lock().get_mut(&self.key)
        {
            entry.draining = false;
        }
    }
}

/// Submits listens to ListenBrainz. Queued completed listens drain per listener with
/// `import` batching, pacing, and 429 retries, best effort: a failure is logged and never
/// reaches the client, because a listen is a record of something that already happened.
pub struct ListenBrainzService {
    http: reqwest::Client,
    api_base: String,
    /// For the servers listeners have of their own (see [`listen_server`]).
    others: reqwest::Client,
    /// Where each of those servers was found to answer, by the address it was given as.
    bases: Mutex<HashMap<String, String>>,
    /// The ListenBrainz settings: read at every use.
    settings: Arc<SettingsStore>,
    version: &'static str,
    /// Minimum gap between queued submissions for one listener.
    min_interval: Duration,
    /// Which listeners are family members Octo manages, once the app hands it over.
    members: OnceLock<Arc<MemberCredentials>>,
    /// Per-listener listen queues, keyed by lowercased username.
    queues: Mutex<HashMap<String, ListenerQueue>>,
    /// The latest submission trouble per listener (keyed by lowercased username), so Admin and
    /// Family pages can show a plain warning when a token is rejected, rate-limited, or plays were lost.
    troubles: Mutex<HashMap<String, (String, DateTime<Utc>, SubmissionTrouble)>>,
}

impl ListenBrainzService {
    pub const CLIENT_NAME: &'static str = "listenbrainz";
    pub const API_BASE: &'static str = "https://api.listenbrainz.org";

    /// Listens are records of plays that already happened; a slow ListenBrainz must not
    /// hold a scrobble response or a radio stream, so the client is short-fused.
    pub const CLIENT_TIMEOUT: Duration = Duration::from_secs(10);

    /// Most completed listens packed into a single `import` request.
    pub const MAX_BATCH: usize = 50;
    /// The same for a server of the listener's own: Koito looks each song up before it answers.
    pub const MAX_BATCH_ELSEWHERE: usize = 10;
    /// Addresses remembered with where they answer; past it they are all found again.
    const MOST_BASES: usize = 256;
    /// Queued listens kept per listener while ListenBrainz is limiting or unreachable.
    pub const MAX_QUEUED_PER_USER: usize = 500;
    /// Tries per queued listen before giving up.
    pub const MAX_ATTEMPTS: u8 = 8;
    /// Default minimum gap between queued requests per listener (ListenBrainz asks for <= 1/s).
    pub const DEFAULT_MIN_INTERVAL: Duration = Duration::from_secs(1);
    /// Longest single wait honored from a rate-limit header or exponential backoff.
    const MAX_RETRY_WAIT: Duration = Duration::from_secs(60);
    /// Earliest timestamp ListenBrainz accepts (`2002-10-01T00:00:00Z`).
    const MIN_LISTENED_AT_SECS: i64 = 1_033_430_400;
    /// Furthest in the future a listen timestamp is allowed before falling back to `now` (`now + 1 h`).
    const MAX_FUTURE_LISTEN_SECS: i64 = 3600;
    /// How long a `"lost"` plays notice remains visible before expiring automatically.
    const LOST_TROUBLE_TTL: chrono::TimeDelta = chrono::TimeDelta::days(7);

    pub fn new(settings: Arc<SettingsStore>) -> Self {
        let http = client_builder()
            .timeout(Self::CLIENT_TIMEOUT)
            .build()
            .expect("the ListenBrainz client builds");
        Self::with_parts(http, Self::API_BASE, settings)
    }

    /// A service that talks to another host: a test's mock server. `api_base` is the part
    /// before `/1/submit-listens`.
    pub fn with_parts(http: reqwest::Client, api_base: &str, settings: Arc<SettingsStore>) -> Self {
        Self {
            http,
            api_base: api_base.trim_end_matches('/').to_string(),
            others: listen_server::other_server_client(),
            bases: Mutex::new(HashMap::new()),
            settings,
            // The assembly's informational version, without its +sha.
            version: octo_user_agent::version(),
            min_interval: Self::DEFAULT_MIN_INTERVAL,
            members: OnceLock::new(),
            queues: Mutex::new(HashMap::new()),
            troubles: Mutex::new(HashMap::new()),
        }
    }

    /// Overrides the minimum gap between queued requests per listener (used by tests).
    pub fn with_pacing(mut self, min_interval: Duration) -> Self {
        self.min_interval = min_interval;
        self
    }

    /// True when no listener has queued listens waiting or a drain task currently running.
    pub fn is_idle(&self) -> bool {
        self.queues
            .lock()
            .values()
            .all(|entry| !entry.draining && entry.pending.is_empty())
    }

    fn is_expired_lost(recorded_at: DateTime<Utc>, trouble: &SubmissionTrouble, now: DateTime<Utc>) -> bool {
        trouble.kind == "lost" && now.signed_duration_since(recorded_at) >= Self::LOST_TROUBLE_TTL
    }

    /// Last submission trouble recorded for `username`, if any.
    pub fn trouble_for(&self, username: &str) -> Option<SubmissionTrouble> {
        let key = username.trim().to_lowercase();
        let now = Utc::now();
        let mut troubles = self.troubles.lock();
        if let Some((_, recorded_at, trouble)) = troubles.get(&key) {
            if Self::is_expired_lost(*recorded_at, trouble, now) {
                troubles.remove(&key);
                return None;
            }
            return Some(trouble.clone());
        }
        None
    }

    /// Every listener that currently has a recorded submission trouble, keyed by their username.
    pub fn all_troubles(&self) -> HashMap<String, SubmissionTrouble> {
        let now = Utc::now();
        let mut troubles = self.troubles.lock();
        troubles.retain(|_, (_, recorded_at, trouble)| !Self::is_expired_lost(*recorded_at, trouble, now));
        troubles
            .values()
            .map(|(user, _, trouble)| (user.clone(), trouble.clone()))
            .collect()
    }

    /// Clears any recorded submission trouble for `username` (e.g. after a token validation,
    /// token save, or disconnect).
    pub fn clear_trouble(&self, username: &str) {
        self.troubles.lock().remove(&username.trim().to_lowercase());
    }

    /// Clears recorded submission trouble for every listener (e.g. after an admin ListenBrainz
    /// token save on the dashboard).
    pub fn clear_all_troubles(&self) {
        self.troubles.lock().clear();
    }

    /// Clears recorded submission trouble for `username` only when `kind` is allowed to replace it.
    /// A successful `playing_now` never clears a failed completed `listen` trouble, and a later
    /// successful submission never clears a `"lost"` notice (which clears only on token save,
    /// disconnect, or after 7 days).
    fn clear_trouble_for_kind(&self, username: &str, kind: &str) {
        let key = username.trim().to_lowercase();
        let now = Utc::now();
        let mut troubles = self.troubles.lock();
        if let Some((_, recorded_at, existing)) = troubles.get(&key) {
            if existing.kind == "lost" {
                if Self::is_expired_lost(*recorded_at, existing, now) {
                    troubles.remove(&key);
                }
                return;
            }
            if kind == "playing_now" && existing.kind == "listen" {
                return;
            }
        }
        troubles.remove(&key);
    }

    #[cfg(test)]
    fn age_trouble_for_test(&self, username: &str, age: chrono::TimeDelta) {
        let key = username.trim().to_lowercase();
        if let Some((_, recorded_at, _)) = self.troubles.lock().get_mut(&key) {
            *recorded_at -= age;
        }
    }

    fn record_trouble(&self, username: &str, status: Option<u16>, kind: &str, message: String) {
        let user = username.trim();
        if user.is_empty() {
            return;
        }
        let key = user.to_lowercase();
        let mut troubles = self.troubles.lock();
        if troubles.len() >= 256 && !troubles.contains_key(&key) {
            return;
        }
        let now = Utc::now();
        troubles.insert(
            key,
            (
                user.to_string(),
                now,
                SubmissionTrouble {
                    status,
                    kind: kind.to_string(),
                    message,
                    at_utc: octo_core::json::datetime::format_utc(&now),
                },
            ),
        );
    }

    /// Hands over who the family's members are: with Family on, a member Octo manages
    /// uses their own token or none, never the default one.
    pub fn use_member_credentials(&self, members: Arc<MemberCredentials>) {
        let _ = self.members.set(members);
    }

    /// Where this listener's plays go, and the token for it.
    fn destination(&self, username: &str) -> Option<ListenDestination> {
        let managed = self.members.get().is_some_and(|m| m.is_member(username));
        self.settings
            .current()
            .listen_brainz
            .destination_for_listener(username, managed)
    }

    fn token_for(&self, username: &str) -> Option<String> {
        self.destination(username).map(|to| to.token)
    }

    fn most_per_batch(&self, username: &str) -> usize {
        match self.destination(username) {
            Some(to) if !to.url.is_empty() => Self::MAX_BATCH_ELSEWHERE,
            _ => Self::MAX_BATCH,
        }
    }

    /// What people read for this listener's server.
    fn server_name(&self, username: &str) -> String {
        listen_server::server_name(&self.destination(username).map(|to| to.url).unwrap_or_default())
    }

    /// The server behind a destination, its address found first when it is not ListenBrainz
    /// itself. `Err` is what people read.
    async fn server(&self, to: ListenDestination) -> Result<Server, String> {
        if to.url.is_empty() {
            return Ok(Server {
                base: self.api_base.clone(),
                name: listen_server::server_name(""),
                to,
            });
        }
        let known = self.bases.lock().get(&to.url).cloned();
        let base = match known {
            Some(base) => base,
            None => self.find(&to).await?.0,
        };
        Ok(Server {
            base,
            name: listen_server::server_name(&to.url),
            to,
        })
    }

    /// Where a typed address takes ListenBrainz's calls, and what it says of the token.
    async fn find(&self, to: &ListenDestination) -> Result<(String, TokenValidation), String> {
        let address = listen_server::typed_address(&to.url)?;
        let name = listen_server::server_name(&address);
        let no_answer = |error: reqwest::Error| {
            listen_server::no_answer_message(&error, listen_server::OTHER_SERVER_TIMEOUT)
        };
        for base in listen_server::possible_bases(&address) {
            let response = self
                .others
                .get(format!("{base}/1/validate-token"))
                .header(AUTHORIZATION, format!("Token {}", to.token))
                .send()
                .await
                .map_err(no_answer)?;
            if response.status().is_redirection() {
                if let Some(words) = listen_server::onward_words(&response, &name) {
                    return Err(words);
                }
                continue;
            }
            let answer = HttpAnswer::read_up_to(response, listen_server::MOST_ANSWER_BYTES)
                .await
                .map_err(no_answer)?;
            if listen_server::answers_like_listen_brainz(&answer) {
                let mut bases = self.bases.lock();
                if bases.len() >= Self::MOST_BASES {
                    bases.clear();
                }
                bases.insert(to.url.clone(), base.clone());
                return Ok((base, read_check(&answer, &name)));
            }
            if answer.status.is_server_error() {
                return Err(format!(
                    "{name} answered with an error ({}). Check that it is running.",
                    answer.status.as_u16()
                ));
            }
        }
        Err(listen_server::not_a_listen_server(&name))
    }

    async fn post_listens(&self, server: &Server, body: String) -> Sent {
        let client = if server.is_listen_brainz() {
            &self.http
        } else {
            &self.others
        };
        let sent = client
            .post(format!("{}/1/submit-listens", server.base))
            .header(CONTENT_TYPE, "application/json; charset=utf-8")
            .header(AUTHORIZATION, format!("Token {}", server.to.token))
            .body(body)
            .send()
            .await;
        match sent {
            Ok(response) => {
                let (reset_in, remaining) = rate_limit_headers(response.headers());
                let answer = HttpAnswer::read_up_to(response, listen_server::MOST_ANSWER_BYTES).await;
                if !server.is_listen_brainz()
                    && answer.as_ref().is_ok_and(|answer| is_no_such_call(answer.status))
                {
                    self.bases.lock().remove(&server.to.url);
                }
                Sent {
                    answer,
                    reset_in,
                    remaining,
                }
            }
            Err(error) => Sent {
                answer: Err(error),
                reset_in: None,
                remaining: None,
            },
        }
    }

    /// True when this listener has a token and submission is switched on.
    pub fn is_enabled_for(&self, username: &str) -> bool {
        self.token_for(username).is_some()
    }

    /// True when Octo should also submit plays of library songs to ListenBrainz (leave on unless
    /// listeners linked ListenBrainz in Navidrome's own settings).
    pub fn takes_library_plays(&self) -> bool {
        self.settings.current().listen_brainz.submit_library_plays
    }

    /// Sends a `playing_now` notification in the background, unless this listener already has
    /// queued completed listens waiting to drain (such as an offline backlog or 429 retry).
    pub fn enqueue_playing_now(
        self: &Arc<Self>,
        username: &str,
        artist: &str,
        title: &str,
        album: Option<&str>,
        duration_seconds: Option<i32>,
        proven: Option<octo_core::soulseek::ProvenIds>,
    ) {
        if self.token_for(username).is_none() || dotnet::is_blank(artist) || dotnet::is_blank(title) {
            return;
        }
        let key = username.trim().to_lowercase();
        if self
            .queues
            .lock()
            .get(&key)
            .is_some_and(|entry| !entry.pending.is_empty())
        {
            return;
        }
        let service = Arc::clone(self);
        let user = username.to_string();
        let artist = artist.to_string();
        let title = title.to_string();
        let album = album.map(str::to_string);
        tokio::spawn(async move {
            service
                .submit_playing_now(
                    &user,
                    &artist,
                    &title,
                    album.as_deref(),
                    duration_seconds,
                    proven.as_ref(),
                )
                .await;
        });
    }

    /// Queues a completed play to send on this listener's paced background queue.
    /// Back-to-back plays batch into `import` requests and retry HTTP 429 / transient failures.
    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_listen(
        self: &Arc<Self>,
        username: &str,
        artist: &str,
        title: &str,
        album: Option<&str>,
        duration_seconds: Option<i32>,
        listened_at_utc: DateTime<Utc>,
        proven: Option<octo_core::soulseek::ProvenIds>,
    ) {
        if self.token_for(username).is_none() || dotnet::is_blank(artist) || dotnet::is_blank(title) {
            return;
        }
        let key = username.trim().to_lowercase();
        let item = QueuedListen {
            username: username.to_string(),
            artist: artist.to_string(),
            title: title.to_string(),
            album: album.map(str::to_string),
            duration_seconds,
            listened_at_utc: clamp_listened_at(listened_at_utc, Utc::now()),
            proven,
            attempts: 0,
            solo: false,
        };
        let now = Instant::now();
        let mut evicted = 0usize;
        let spawn_batch = {
            let mut queues = self.queues.lock();
            let entry = queues.entry(key.clone()).or_default();
            if entry.draining {
                while entry.pending.len() >= Self::MAX_QUEUED_PER_USER {
                    entry.pending.pop_front();
                    evicted += 1;
                }
                entry.pending.push_back(item);
                None
            } else if entry.pending.is_empty() && entry.next_at.is_none_or(|at| at <= now) {
                entry.draining = true;
                Some(vec![item])
            } else {
                while entry.pending.len() >= Self::MAX_QUEUED_PER_USER {
                    entry.pending.pop_front();
                    evicted += 1;
                }
                entry.pending.push_back(item);
                entry.draining = true;
                Some(Vec::new())
            }
        };
        self.record_eviction(username, evicted);
        if let Some(first_batch) = spawn_batch {
            tokio::spawn(Arc::clone(self).drain_listener(key, first_batch));
        }
    }

    fn record_eviction(&self, username: &str, evicted: usize) {
        if evicted > 0 {
            warn!(
                "ListenBrainz queue for {username} exceeded {} plays; dropped {evicted} oldest play(s)",
                Self::MAX_QUEUED_PER_USER
            );
            self.record_trouble(
                username,
                None,
                "lost",
                format!(
                    "Some plays waited too long and were not sent to {}.",
                    self.server_name(username)
                ),
            );
        }
    }

    /// Exponential backoff scaled by `min_interval`: 2, 4, 8, 16, 32, then 60 s at 1 s pacing,
    /// so 8 tries span ~4 minutes during an outage while staying fast in paced unit tests.
    fn transient_backoff(&self, attempt: u8) -> Duration {
        let factor = 1u32 << attempt.min(5);
        self.min_interval
            .saturating_mul(2)
            .saturating_mul(factor)
            .max(self.min_interval)
            .min(Self::MAX_RETRY_WAIT)
    }

    async fn drain_listener(self: Arc<Self>, key: String, mut batch: Vec<QueuedListen>) {
        let mut guard = DrainGuard {
            service: &self,
            key: key.clone(),
            active: true,
        };
        loop {
            if batch.is_empty() {
                let most = self.most_per_batch(&key);
                let wait = {
                    let mut queues = self.queues.lock();
                    let Some(entry) = queues.get_mut(&key) else {
                        guard.active = false;
                        return;
                    };
                    if entry.pending.is_empty() {
                        entry.draining = false;
                        let expired = entry.next_at.is_none_or(|at| at <= Instant::now());
                        if expired && queues.len() > 256 {
                            queues.remove(&key);
                        }
                        guard.active = false;
                        return;
                    }
                    let now = Instant::now();
                    if let Some(next_at) = entry.next_at
                        && next_at > now
                    {
                        Some(next_at - now)
                    } else {
                        let count = if entry.pending.front().is_some_and(|item| item.solo) {
                            1
                        } else {
                            entry
                                .pending
                                .iter()
                                .take(most)
                                .take_while(|item| !item.solo)
                                .count()
                                .max(1)
                        };
                        batch.extend(entry.pending.drain(..count));
                        None
                    }
                };
                if let Some(delay) = wait {
                    tokio::time::sleep(delay).await;
                    continue;
                }
            }

            let outcome = self.send_queued_batch(&batch).await;
            match outcome {
                BatchOutcome::Done(wait) => {
                    if !wait.is_zero() {
                        let at = Instant::now() + wait;
                        if let Some(entry) = self.queues.lock().get_mut(&key) {
                            entry.next_at = Some(entry.next_at.map_or(at, |prev| prev.max(at)));
                        }
                    }
                    batch.clear();
                }
                BatchOutcome::SplitToSingle(wait) => {
                    let username = batch
                        .first()
                        .map(|item| item.username.clone())
                        .unwrap_or_default();
                    let mut evicted = 0usize;
                    {
                        let mut queues = self.queues.lock();
                        if let Some(entry) = queues.get_mut(&key) {
                            for mut item in batch.drain(..).rev() {
                                item.solo = true;
                                entry.pending.push_front(item);
                            }
                            while entry.pending.len() > Self::MAX_QUEUED_PER_USER {
                                entry.pending.pop_front();
                                evicted += 1;
                            }
                            let at = Instant::now() + wait;
                            entry.next_at = Some(entry.next_at.map_or(at, |prev| prev.max(at)));
                        }
                    }
                    self.record_eviction(&username, evicted);
                }
                BatchOutcome::Retry { status, wait } => {
                    let username = batch
                        .first()
                        .map(|item| item.username.clone())
                        .unwrap_or_default();
                    let mut requeue = Vec::new();
                    let mut dropped = 0usize;
                    for mut item in batch.drain(..) {
                        item.attempts = item.attempts.saturating_add(1);
                        if item.attempts < Self::MAX_ATTEMPTS {
                            requeue.push(item);
                        } else {
                            dropped += 1;
                        }
                    }
                    let mut evicted = 0usize;
                    {
                        let mut queues = self.queues.lock();
                        if let Some(entry) = queues.get_mut(&key) {
                            for item in requeue.into_iter().rev() {
                                entry.pending.push_front(item);
                            }
                            while entry.pending.len() > Self::MAX_QUEUED_PER_USER {
                                entry.pending.pop_front();
                                evicted += 1;
                            }
                            let at = Instant::now() + wait;
                            entry.next_at = Some(entry.next_at.map_or(at, |prev| prev.max(at)));
                        }
                    }
                    self.record_eviction(&username, evicted);
                    if dropped > 0 {
                        let name = self.server_name(&username);
                        let message = match status {
                            Some(429) => {
                                format!("Plays sent while {name} was limiting requests were not saved there.")
                            }
                            _ => self.unavailable_words(&username),
                        };
                        self.record_trouble(&username, status, "lost", message);
                        warn!(
                            "{name} did not take {dropped} listen(s) for {username} after {} tries",
                            Self::MAX_ATTEMPTS
                        );
                    }
                }
            }
        }
    }

    /// Keeps plays for another try while a listener's own server cannot take them, and says why at
    /// once: that server is theirs to look at.
    fn wait_for_own_server(&self, username: &str, attempt: u8, why: String) -> BatchOutcome {
        let wait = self.transient_backoff(attempt);
        warn!("Listens for {username} wait {wait:?}: {why}");
        if self
            .trouble_for(username)
            .is_none_or(|trouble| trouble.kind != "lost")
        {
            self.record_trouble(username, None, "listen", why);
        }
        BatchOutcome::Retry { status: None, wait }
    }

    /// What people read once plays were given up on for a server that could not take them.
    fn unavailable_words(&self, username: &str) -> String {
        let name = self.server_name(username);
        let why = self
            .trouble_for(username)
            .filter(|trouble| trouble.kind == "listen" && trouble.status.is_none())
            .map(|trouble| trouble.message);
        match why {
            Some(why) => format!("{why} Plays from that time were not saved there."),
            None => format!("{name} was unavailable, so plays from that time were not saved there."),
        }
    }

    async fn send_queued_batch(&self, batch: &[QueuedListen]) -> BatchOutcome {
        let Some(first) = batch.first() else {
            return BatchOutcome::Done(Duration::ZERO);
        };
        let username = first.username.as_str();
        let Some(to) = self.destination(username) else {
            return BatchOutcome::Done(Duration::ZERO);
        };
        let attempt = batch.iter().map(|item| item.attempts).max().unwrap_or(0);
        let server = match self.server(to).await {
            Ok(server) => server,
            Err(words) => return self.wait_for_own_server(username, attempt, words),
        };
        let name = server.name.as_str();
        let listen_type = if batch.len() == 1 { "single" } else { "import" };
        let payload: Vec<Value> = batch
            .iter()
            .map(|item| {
                let metadata = self.track_metadata(
                    &item.artist,
                    &item.title,
                    item.album.as_deref(),
                    item.duration_seconds,
                    item.proven.as_ref(),
                );
                json!({
                    "listened_at": item.listened_at_utc.timestamp(),
                    "track_metadata": Value::Object(metadata),
                })
            })
            .collect();
        let body = octo_core::json::to_string(&json!({
            "listen_type": listen_type,
            "payload": payload,
        }));

        let Sent {
            answer,
            reset_in,
            remaining,
        } = self.post_listens(&server, body).await;
        match answer {
            Ok(answer) if answer.is_success() || (already_there(&answer) && batch.len() == 1) => {
                self.clear_trouble_for_kind(username, "listen");
                if batch.len() == 1 {
                    info!(
                        "{name} listen submitted for {username}: {} - {}",
                        first.artist, first.title
                    );
                } else {
                    info!("{name} imported {} listens for {username}", batch.len());
                }
                let wait = if remaining == Some(0) {
                    reset_in
                        .unwrap_or(self.min_interval)
                        .max(self.min_interval)
                        .min(Self::MAX_RETRY_WAIT)
                } else {
                    self.min_interval
                };
                BatchOutcome::Done(wait)
            }
            Ok(answer) if !server.is_listen_brainz() && is_no_such_call(answer.status) => {
                self.wait_for_own_server(username, attempt, listen_server::not_a_listen_server(name))
            }
            Ok(answer) if answer.status == reqwest::StatusCode::TOO_MANY_REQUESTS => {
                let wait = reset_in
                    .unwrap_or_else(|| self.transient_backoff(attempt))
                    .max(self.min_interval)
                    .min(Self::MAX_RETRY_WAIT);
                warn!(
                    "{name} rate-limited {} listen(s) for {username}; retrying in {:?}",
                    batch.len(),
                    wait
                );
                BatchOutcome::Retry {
                    status: Some(429),
                    wait,
                }
            }
            Ok(answer) if answer.status.is_server_error() => {
                let code = answer.status.as_u16();
                let wait = reset_in
                    .unwrap_or_else(|| self.transient_backoff(attempt))
                    .max(self.min_interval)
                    .min(Self::MAX_RETRY_WAIT);
                warn!(
                    status = code,
                    "{name} temporarily refused {} listen(s) for {username}; retrying in {:?}",
                    batch.len(),
                    wait
                );
                BatchOutcome::Retry {
                    status: Some(code),
                    wait,
                }
            }
            Ok(answer)
                if (answer.status == reqwest::StatusCode::BAD_REQUEST || already_there(&answer))
                    && batch.len() > 1 =>
            {
                warn!(
                    "{name} rejected an import batch of {} listens for {username}; retrying individually",
                    batch.len()
                );
                BatchOutcome::SplitToSingle(self.min_interval)
            }
            Ok(answer) => {
                let code = answer.status.as_u16();
                let (kind, message) = match answer.status {
                    reqwest::StatusCode::UNAUTHORIZED => (
                        "listen",
                        format!("{name} rejected this token. Check or regenerate it."),
                    ),
                    reqwest::StatusCode::BAD_REQUEST => (
                        "lost",
                        format!(
                            "{name} refused a play ({} - {}), so it was not saved there.",
                            first.artist.trim(),
                            first.title.trim()
                        ),
                    ),
                    _ => (
                        "listen",
                        format!("{name} could not accept recent submissions. Try again later."),
                    ),
                };
                self.record_trouble(username, Some(code), kind, message);
                warn!(
                    status = code,
                    "{name} rejected a listen batch for {username}: {}",
                    server.said(&answer)
                );
                BatchOutcome::Done(self.min_interval)
            }
            Err(e) => {
                let detail = listen_server::no_answer_message(&e, server.timeout());
                if !server.is_listen_brainz() {
                    return self.wait_for_own_server(username, attempt, detail);
                }
                let wait = self.transient_backoff(attempt);
                warn!(
                    error = %detail,
                    "{name} listen batch submission failed for {username}; retrying in {:?}",
                    wait
                );
                BatchOutcome::Retry { status: None, wait }
            }
        }
    }

    /// Records one completed play. Returns true when ListenBrainz accepted it, false
    /// when nothing was sent (no token) or the submission failed.
    pub async fn submit_listen(
        &self,
        username: &str,
        artist: &str,
        title: &str,
        album: Option<&str>,
        duration_seconds: Option<i32>,
        listened_at_utc: DateTime<Utc>,
    ) -> bool {
        self.submit_proven_listen(
            username,
            artist,
            title,
            album,
            duration_seconds,
            listened_at_utc,
            None,
        )
        .await
    }

    /// Sends a `playing_now` update for a track that just started playing. Uses the same
    /// `track_metadata` as a completed listen, without `listened_at`.
    pub async fn submit_playing_now(
        &self,
        username: &str,
        artist: &str,
        title: &str,
        album: Option<&str>,
        duration_seconds: Option<i32>,
        proven: Option<&octo_core::soulseek::ProvenIds>,
    ) -> bool {
        let Some(to) = self.destination(username) else {
            return false;
        };
        if dotnet::is_blank(artist) || dotnet::is_blank(title) {
            return false;
        }
        let metadata = self.track_metadata(artist, title, album, duration_seconds, proven);
        let body = octo_core::json::to_string(&json!({
            "listen_type": "playing_now",
            "payload": [{
                "track_metadata": Value::Object(metadata),
            }],
        }));
        self.post_submission(username, to, artist, title, "playing_now", body)
            .await
    }

    /// [`Self::submit_listen`] with the ids a proof by sound tied to the very video the listener
    /// heard: the recording, its artists and, when exactly one is known, its ISRC.
    #[allow(clippy::too_many_arguments)] // the listen's facts and its proven ids
    pub async fn submit_proven_listen(
        &self,
        username: &str,
        artist: &str,
        title: &str,
        album: Option<&str>,
        duration_seconds: Option<i32>,
        listened_at_utc: DateTime<Utc>,
        proven: Option<&octo_core::soulseek::ProvenIds>,
    ) -> bool {
        let Some(to) = self.destination(username) else {
            return false;
        };
        if dotnet::is_blank(artist) || dotnet::is_blank(title) {
            return false;
        }
        let metadata = self.track_metadata(artist, title, album, duration_seconds, proven);
        let body = octo_core::json::to_string(&json!({
            "listen_type": "single",
            "payload": [{
                "listened_at": listened_at_utc.timestamp(),
                "track_metadata": Value::Object(metadata),
            }],
        }));
        self.post_submission(username, to, artist, title, "listen", body)
            .await
    }

    fn track_metadata(
        &self,
        artist: &str,
        title: &str,
        album: Option<&str>,
        duration_seconds: Option<i32>,
        proven: Option<&octo_core::soulseek::ProvenIds>,
    ) -> Map<String, Value> {
        let mut additional = Map::new();
        additional.insert("media_player".into(), json!("Octo"));
        additional.insert("submission_client".into(), json!("Octo"));
        additional.insert("submission_client_version".into(), json!(self.version));
        if let Some(duration) = duration_seconds.filter(|d| *d > 0) {
            // A 32-bit multiplication that wraps on overflow.
            additional.insert("duration_ms".into(), json!(duration.wrapping_mul(1000)));
        }
        if let Some(proven) = proven {
            if let Some(recording) = proven.recording.as_deref().filter(|id| !id.trim().is_empty()) {
                additional.insert("recording_mbid".into(), json!(recording));
            }
            if !proven.artist_ids.is_empty() {
                additional.insert("artist_mbids".into(), json!(proven.artist_ids));
            }
            if let [isrc] = proven.isrcs.as_slice() {
                additional.insert("isrc".into(), json!(isrc));
            }
        }
        let mut metadata = Map::new();
        metadata.insert("artist_name".into(), json!(artist.trim()));
        metadata.insert("track_name".into(), json!(title.trim()));
        metadata.insert("additional_info".into(), Value::Object(additional));
        if let Some(album) = album.filter(|a| !dotnet::is_blank(a)) {
            metadata.insert("release_name".into(), json!(album.trim()));
        }
        metadata
    }

    async fn post_submission(
        &self,
        username: &str,
        to: ListenDestination,
        artist: &str,
        title: &str,
        kind: &str,
        body: String,
    ) -> bool {
        let server = match self.server(to).await {
            Ok(server) => server,
            Err(words) => {
                warn!("A {kind} for {username} could not be sent: {words}");
                self.record_trouble(username, None, kind, words);
                return false;
            }
        };
        let name = server.name.as_str();
        match self.post_listens(&server, body).await.answer {
            Ok(answer) if answer.is_success() || already_there(&answer) => {
                self.clear_trouble_for_kind(username, kind);
                info!("{name} {kind} submitted for {username}: {artist} - {title}");
                true
            }
            Ok(answer) => {
                let code = answer.status.as_u16();
                let message = match answer.status {
                    reqwest::StatusCode::UNAUTHORIZED => {
                        format!("{name} rejected this token. Check or regenerate it.")
                    }
                    reqwest::StatusCode::TOO_MANY_REQUESTS => {
                        format!("Plays sent while {name} was limiting requests were not saved there.")
                    }
                    _ => format!("{name} could not accept recent submissions. Try again later."),
                };
                self.record_trouble(username, Some(code), kind, message);
                warn!(
                    "{name} rejected a {kind} for {username} with HTTP {code}: {}",
                    server.said(&answer)
                );
                false
            }
            Err(e) => {
                let message = listen_server::no_answer_message(&e, server.timeout());
                self.record_trouble(username, None, kind, message.clone());
                warn!(error = %message, "{name} {kind} submission failed for {username}");
                false
            }
        }
    }

    /// Asks the server a token belongs to whether it is valid and whose it is.
    pub async fn validate(&self, to: &ListenDestination) -> TokenValidation {
        if dotnet::is_blank(&to.token) {
            return TokenValidation::refused(
                TokenCheck::NoToken,
                &listen_server::server_name(&to.url),
                "No token configured.",
            );
        }
        if !to.url.is_empty() {
            return match self.find(to).await {
                Ok((_, check)) => check,
                Err(words) => TokenValidation::refused(
                    TokenCheck::Unreachable,
                    &listen_server::server_name(&to.url),
                    words,
                ),
            };
        }
        let sent = self
            .http
            .get(format!("{}/1/validate-token", self.api_base))
            .header(AUTHORIZATION, format!("Token {}", to.token))
            .send()
            .await;
        let answer = match sent {
            Ok(response) => HttpAnswer::read(response).await,
            Err(e) => Err(e),
        };
        match answer {
            Ok(answer) => read_check(&answer, &listen_server::server_name("")),
            Err(e) => TokenValidation::refused(
                TokenCheck::Unreachable,
                &listen_server::server_name(""),
                listen_server::no_answer_message(&e, Self::CLIENT_TIMEOUT),
            ),
        }
    }
}

/// The longest account name shown from a token check.
const MOST_NAME_CHARS: usize = 100;

/// What the server `name`'s answer to a token check says.
fn read_check(answer: &HttpAnswer, name: &str) -> TokenValidation {
    if !answer.is_success() {
        return match answer.status {
            reqwest::StatusCode::UNAUTHORIZED => TokenValidation::refused(
                TokenCheck::Rejected,
                name,
                format!("{name} rejected this token. Check or regenerate it."),
            ),
            reqwest::StatusCode::TOO_MANY_REQUESTS => TokenValidation::refused(
                TokenCheck::RateLimited,
                name,
                format!("{name} rate-limited this check. Try again in a moment."),
            ),
            _ => TokenValidation::refused(
                TokenCheck::ServerError,
                name,
                format!("{name} had an error. Try again in a while."),
            ),
        };
    }
    let read = || -> anyhow::Result<TokenValidation> {
        let root = answer.json()?;
        let valid = match try_get_property(&root, "valid")? {
            Some(element) => get_boolean(element)?,
            None => false,
        };
        let user = match try_get_property(&root, "user_name")? {
            Some(element) => {
                get_string(element)?.map(|user| user.chars().take(MOST_NAME_CHARS).collect::<String>())
            }
            None => None,
        };
        let detail = if valid {
            match user.as_deref().map(str::trim).filter(|u| !u.is_empty()) {
                Some(user) => format!("Valid, belongs to {user}."),
                None => "Valid token.".to_string(),
            }
        } else {
            format!("{name} says this token is not valid.")
        };
        Ok(TokenValidation {
            valid,
            user_name: user,
            kind: if valid {
                TokenCheck::Valid
            } else {
                TokenCheck::NotValid
            },
            server: name.to_string(),
            detail,
        })
    };
    read().unwrap_or_else(|_| {
        TokenValidation::refused(
            TokenCheck::Unreadable,
            name,
            format!("{name} returned an unreadable answer. Try again in a while."),
        )
    })
}

/// Maloja's answer to a play it already has at that very second.
fn already_there(answer: &HttpAnswer) -> bool {
    answer.status == reqwest::StatusCode::CONFLICT
}

impl Drop for ListenBrainzService {
    fn drop(&mut self) {
        let queued: usize = self
            .queues
            .get_mut()
            .values()
            .map(|entry| entry.pending.len())
            .sum();
        if queued > 0 {
            warn!("ListenBrainz shut down with {queued} queued play(s) still unsent");
        }
    }
}

fn clamp_listened_at(at: DateTime<Utc>, now: DateTime<Utc>) -> DateTime<Utc> {
    let ts = at.timestamp();
    let max_secs = now
        .timestamp()
        .saturating_add(ListenBrainzService::MAX_FUTURE_LISTEN_SECS);
    if ts < ListenBrainzService::MIN_LISTENED_AT_SECS || ts > max_secs {
        now
    } else {
        at
    }
}

/// Parses a positive duration in seconds from a ListenBrainz rate-limit header, clamped to
/// [`ListenBrainzService::MAX_RETRY_WAIT`].
fn parse_seconds_header(headers: &reqwest::header::HeaderMap, name: &str) -> Option<Duration> {
    let raw = headers.get(name)?.to_str().ok()?.trim();
    let secs: f64 = raw.parse().ok()?;
    if !secs.is_finite() || secs <= 0.0 {
        return None;
    }
    Some(Duration::from_secs_f64(
        secs.min(ListenBrainzService::MAX_RETRY_WAIT.as_secs_f64()),
    ))
}

fn rate_limit_headers(headers: &reqwest::header::HeaderMap) -> (Option<Duration>, Option<u32>) {
    let reset_in = parse_seconds_header(headers, "x-ratelimit-reset-in")
        .or_else(|| parse_seconds_header(headers, "retry-after"));
    let remaining = headers
        .get("x-ratelimit-remaining")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u32>().ok());
    (reset_in, remaining)
}

/// An answer that says the address no longer takes ListenBrainz's calls.
fn is_no_such_call(status: reqwest::StatusCode) -> bool {
    status.is_redirection()
        || status == reqwest::StatusCode::NOT_FOUND
        || status == reqwest::StatusCode::METHOD_NOT_ALLOWED
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::test_support::received;
    use chrono::TimeZone;
    use octo_core::settings::{AppSettings, ListenBrainzSettings};
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn service(server: &MockServer, settings: ListenBrainzSettings) -> ListenBrainzService {
        ListenBrainzService::with_parts(
            reqwest::Client::new(),
            &server.uri(),
            Arc::new(SettingsStore::for_tests(AppSettings {
                listen_brainz: settings,
                ..Default::default()
            })),
        )
    }

    impl ListenBrainzService {
        async fn validate_token(&self, token: &str) -> TokenValidation {
            self.validate(&ListenDestination::new(token, "")).await
        }
    }

    /// A stand-in for Koito: ListenBrainz's two calls below `/apis/listenbrainz`, a web page
    /// everywhere else.
    async fn koito(submit: ResponseTemplate) -> MockServer {
        let server = MockServer::builder().start().await;
        Mock::given(method("GET"))
            .and(path("/apis/listenbrainz/1/validate-token"))
            .and(header("authorization", "Token koito-key"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(
                    r#"{"code":200,"message":"Token valid.","valid":true,"user_name":"admin"}"#,
                ),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/apis/listenbrainz/1/validate-token"))
            .respond_with(ResponseTemplate::new(401).set_body_string(r#"{"error":"unauthorized"}"#))
            .with_priority(10)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/apis/listenbrainz/1/submit-listens"))
            .respond_with(submit)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<!doctype html><title>Koito</title>"))
            .with_priority(20)
            .mount(&server)
            .await;
        server
    }

    fn sent_to_koito(koito: &MockServer) -> ListenBrainzSettings {
        ListenBrainzSettings {
            token: "koito-key".into(),
            url: koito.uri(),
            user_tokens: [("alex".to_string(), "alexs-own".to_string())].into(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn plays_go_to_the_server_the_token_belongs_to_and_never_to_the_other_one() {
        let koito = koito(ResponseTemplate::new(200).set_body_string(r#"{"status": "ok"}"#)).await;
        let listen_brainz = MockServer::builder().start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"status":"ok"}"#))
            .mount(&listen_brainz)
            .await;
        let service = service(&listen_brainz, sent_to_koito(&koito));

        assert!(
            service
                .submit_playing_now("owner", "Air", "La Femme d'argent", None, None, None)
                .await
        );
        assert!(
            service
                .submit_listen("owner", "Air", "La Femme d'argent", None, None, Utc::now())
                .await
        );
        assert!(
            service
                .submit_listen("alex", "Air", "Kelly Watch the Stars", None, None, Utc::now())
                .await
        );

        let asked: Vec<(String, String)> = received(&koito)
            .await
            .iter()
            .map(|request| {
                (
                    request.url.path().to_string(),
                    request.headers["authorization"].to_str().unwrap().to_string(),
                )
            })
            .collect();
        let call = |name: &str| {
            (
                format!("/apis/listenbrainz/1/{name}"),
                "Token koito-key".to_string(),
            )
        };
        assert_eq!(
            asked,
            [
                call("validate-token"),
                call("submit-listens"),
                call("submit-listens")
            ]
        );
        let elsewhere = received(&listen_brainz).await;
        assert_eq!(elsewhere.len(), 1);
        assert_eq!(elsewhere[0].headers["authorization"], "Token alexs-own");
    }

    #[tokio::test]
    async fn a_check_finds_the_server_below_the_typed_address_and_names_it_when_it_refuses() {
        let koito = koito(ResponseTemplate::new(200)).await;
        let listen_brainz = MockServer::builder().start().await;
        let service = service(&listen_brainz, ListenBrainzSettings::default());
        let name = listen_server::server_name(&koito.uri());
        let check = |token: &str, url: String| {
            let to = ListenDestination::new(token, &url);
            let service = &service;
            async move { service.validate(&to).await }
        };

        for typed in [
            koito.uri(),
            format!("{}/", koito.uri()),
            format!("{}/apis/listenbrainz", koito.uri()),
        ] {
            let found = check("koito-key", typed).await;
            assert!(found.valid, "{}", found.detail);
            assert_eq!(found.detail, "Valid, belongs to admin.");
        }
        assert_eq!(
            check("wrong", koito.uri()).await.detail,
            format!("{name} rejected this token. Check or regenerate it.")
        );
        assert_eq!(
            check("koito-key", "http://169.254.169.254".into()).await.detail,
            listen_server::BLOCKED_ADDRESS
        );
        assert!(received(&listen_brainz).await.is_empty());
    }

    #[tokio::test]
    async fn an_address_that_is_no_listen_server_says_so_without_showing_what_it_answered() {
        let page = MockServer::builder().start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string("router admin page"))
            .mount(&page)
            .await;
        let moved = MockServer::builder().start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(301).insert_header("location", "https://koito.example/x"))
            .mount(&moved)
            .await;
        let down = MockServer::builder().start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(502).set_body_string("upstream secrets"))
            .mount(&down)
            .await;
        let service = service(&page, ListenBrainzSettings::default());
        let said = |server: &MockServer| {
            let to = ListenDestination::new("t", &server.uri());
            let service = &service;
            async move { service.validate(&to).await.detail }
        };
        let name = |server: &MockServer| listen_server::server_name(&server.uri());

        assert_eq!(
            said(&page).await,
            format!(
                "{} answered, but not the way ListenBrainz does. Check the address.",
                name(&page)
            )
        );
        assert!(said(&moved).await.starts_with(&format!(
            "{} sends callers on to https://koito.example.",
            name(&moved)
        )));
        assert_eq!(
            said(&down).await,
            format!(
                "{} answered with an error (502). Check that it is running.",
                name(&down)
            )
        );
    }

    #[tokio::test]
    async fn a_play_the_server_already_has_counts_as_sent_and_a_wrong_address_shows_on_the_page() {
        let maloja =
            koito(ResponseTemplate::new(409).set_body_string(r#"{"error":"Scrobble exists"}"#)).await;
        let listen_brainz = MockServer::builder().start().await;
        let known = service(&listen_brainz, sent_to_koito(&maloja));
        assert!(
            known
                .submit_listen("owner", "Air", "Sexy Boy", None, None, Utc::now())
                .await
        );
        assert!(known.trouble_for("owner").is_none());

        let wrong = Arc::new(
            service(
                &listen_brainz,
                ListenBrainzSettings {
                    token: "t".into(),
                    url: "http://169.254.169.254".into(),
                    ..Default::default()
                },
            )
            .with_pacing(Duration::from_millis(1)),
        );
        wrong.enqueue_listen("owner", "Air", "Sexy Boy", None, None, Utc::now(), None);
        while !wrong.is_idle() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert_eq!(
            wrong.trouble_for("owner").expect("the page says why").message,
            format!(
                "{} Plays from that time were not saved there.",
                listen_server::BLOCKED_ADDRESS
            )
        );
    }

    #[tokio::test]
    async fn plays_wait_for_a_server_that_is_restarting_and_the_notice_goes_once_they_are_in() {
        let koito = koito(ResponseTemplate::new(200).set_body_string(r#"{"status": "ok"}"#)).await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(404).set_body_string("404 page not found"))
            .up_to_n_times(2)
            .with_priority(1)
            .mount(&koito)
            .await;
        let listen_brainz = MockServer::builder().start().await;
        let service =
            Arc::new(service(&listen_brainz, sent_to_koito(&koito)).with_pacing(Duration::from_millis(1)));

        let first = QueuedListen {
            username: "owner".into(),
            artist: "Air".into(),
            title: "Sexy Boy".into(),
            album: None,
            duration_seconds: None,
            listened_at_utc: Utc::now(),
            proven: None,
            attempts: 0,
            solo: false,
        };
        assert!(matches!(
            service.send_queued_batch(std::slice::from_ref(&first)).await,
            BatchOutcome::Retry { .. }
        ));
        let said = service.trouble_for("owner").expect("the page says why").message;
        assert!(said.contains("not the way ListenBrainz does"), "{said}");

        assert!(matches!(
            service.send_queued_batch(std::slice::from_ref(&first)).await,
            BatchOutcome::Done(_)
        ));
        assert!(service.trouble_for("owner").is_none());
    }

    #[tokio::test]
    async fn a_backlog_goes_to_a_server_of_ones_own_in_small_batches() {
        let koito = koito(ResponseTemplate::new(200).set_body_string(r#"{"status": "ok"}"#)).await;
        let listen_brainz = MockServer::builder().start().await;
        let service =
            Arc::new(service(&listen_brainz, sent_to_koito(&koito)).with_pacing(Duration::from_millis(1)));
        for index in 0..25 {
            service.enqueue_listen(
                "owner",
                "Air",
                &format!("Song {index}"),
                None,
                None,
                Utc::now(),
                None,
            );
        }
        while !service.is_idle() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let sizes: Vec<usize> = received(&koito)
            .await
            .iter()
            .filter(|request| request.url.path().ends_with("/submit-listens"))
            .map(|request| {
                let body: Value = serde_json::from_slice(&request.body).expect("a JSON body");
                body["payload"].as_array().expect("a payload").len()
            })
            .collect();
        assert_eq!(sizes.iter().sum::<usize>(), 25);
        assert!(
            sizes
                .iter()
                .all(|size| *size <= ListenBrainzService::MAX_BATCH_ELSEWHERE),
            "{sizes:?}"
        );
    }

    /// A listen of a proven video carries the recording, its artists and its one ISRC; two ISRCs
    /// send none; a listen with no proof carries nothing of it.
    #[tokio::test]
    async fn listenbrainz_carries_proven_ids() {
        let server = MockServer::builder().start().await;
        Mock::given(method("POST"))
            .and(path("/1/submit-listens"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"status":"ok"}"#))
            .mount(&server)
            .await;
        let service = service(&server, tokens());
        let proven = octo_core::soulseek::ProvenIds {
            video: "AAAAAAAAAA1".into(),
            recording: Some("rec-1".into()),
            artist_ids: vec!["artist-1".into()],
            isrcs: vec!["GBAAA0000001".into()],
        };
        let two_codes = octo_core::soulseek::ProvenIds {
            isrcs: vec!["GBAAA0000001".into(), "GBAAA0000002".into()],
            ..proven.clone()
        };
        let at = Utc::now();

        assert!(
            service
                .submit_proven_listen("alice", "The Beatles", "Help!", None, None, at, Some(&proven))
                .await
        );
        assert!(
            service
                .submit_proven_listen("alice", "The Beatles", "Help!", None, None, at, Some(&two_codes))
                .await
        );
        assert!(
            service
                .submit_listen("alice", "The Beatles", "Help!", None, None, at)
                .await
        );

        let bodies: Vec<String> = received(&server)
            .await
            .iter()
            .map(|request| String::from_utf8_lossy(&request.body).to_string())
            .collect();
        assert_eq!(bodies.len(), 3);
        assert!(bodies[0].contains(r#""recording_mbid":"rec-1""#), "{}", bodies[0]);
        assert!(
            bodies[0].contains(r#""artist_mbids":["artist-1"]"#),
            "{}",
            bodies[0]
        );
        assert!(bodies[0].contains(r#""isrc":"GBAAA0000001""#), "{}", bodies[0]);
        assert!(bodies[1].contains(r#""recording_mbid":"rec-1""#), "{}", bodies[1]);
        assert!(!bodies[1].contains("isrc"), "{}", bodies[1]);
        assert!(!bodies[2].contains("recording_mbid"), "{}", bodies[2]);
        assert!(!bodies[2].contains("artist_mbids"), "{}", bodies[2]);
    }

    fn tokens() -> ListenBrainzSettings {
        ListenBrainzSettings {
            token: "default-token".into(),
            user_tokens: [("Alice".to_string(), " alice-token ".to_string())]
                .into_iter()
                .collect(),
            ..Default::default()
        }
    }

    /// The listen as ListenBrainz is sent it, with the listener's own token.
    #[tokio::test]
    async fn a_listen_is_submitted_with_the_listeners_token_and_every_field() {
        let server = MockServer::builder().start().await;
        Mock::given(method("POST"))
            .and(path("/1/submit-listens"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"status":"ok"}"#))
            .mount(&server)
            .await;
        let service = service(&server, tokens());
        let at = Utc
            .with_ymd_and_hms(2026, 10, 4, 12, 0, 0)
            .single()
            .expect("a time");

        assert!(service.is_enabled_for("alice"));
        assert!(
            service
                .submit_listen(
                    "alice",
                    " Sigur Rós ",
                    "Hoppípolla",
                    Some("Takk..."),
                    Some(268),
                    at
                )
                .await
        );

        let requests = received(&server).await;
        let request = requests.first().expect("one request");
        assert_eq!(
            request.headers.get("authorization").and_then(|v| v.to_str().ok()),
            Some("Token alice-token")
        );
        assert_eq!(
            request.headers.get("content-type").and_then(|v| v.to_str().ok()),
            Some("application/json; charset=utf-8")
        );
        assert_eq!(
            String::from_utf8_lossy(&request.body),
            format!(
                r#"{{"listen_type":"single","payload":[{{"listened_at":{},"track_metadata":{{"artist_name":"Sigur R\u00F3s","track_name":"Hopp\u00EDpolla","additional_info":{{"media_player":"Octo","submission_client":"Octo","submission_client_version":"{}","duration_ms":268000}},"release_name":"Takk..."}}}}]}}"#,
                at.timestamp(),
                octo_user_agent::version()
            )
        );
    }

    /// A `playing_now` notification uses the same metadata shape without `listened_at`.
    #[tokio::test]
    async fn playing_now_is_submitted_without_listened_at() {
        let server = MockServer::builder().start().await;
        Mock::given(method("POST"))
            .and(path("/1/submit-listens"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"status":"ok"}"#))
            .mount(&server)
            .await;
        let service = service(&server, tokens());
        let proven = octo_core::soulseek::ProvenIds {
            video: "AAAAAAAAAA1".into(),
            recording: Some("rec-1".into()),
            artist_ids: vec!["artist-1".into()],
            isrcs: vec!["GBAAA0000001".into()],
        };

        assert!(
            service
                .submit_playing_now(
                    "alice",
                    " Sigur Rós ",
                    "Hoppípolla",
                    Some("Takk..."),
                    Some(268),
                    Some(&proven),
                )
                .await
        );
        assert!(
            !service
                .submit_playing_now("alice", " ", "Hoppípolla", None, None, None)
                .await
        );

        let requests = received(&server).await;
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(
            request.headers.get("authorization").and_then(|v| v.to_str().ok()),
            Some("Token alice-token")
        );
        let body = String::from_utf8_lossy(&request.body);
        assert!(body.contains(r#""listen_type":"playing_now""#), "{body}");
        assert!(!body.contains("listened_at"), "{body}");
        assert!(body.contains(r#""recording_mbid":"rec-1""#), "{body}");
        assert!(body.contains(r#""duration_ms":268000"#), "{body}");
        assert!(body.contains(r#""release_name":"Takk...""#), "{body}");
    }

    /// Nothing is sent without a token or a song, and a refusal is false.
    #[tokio::test]
    async fn nothing_goes_without_a_token_and_a_refusal_is_false() {
        let server = MockServer::builder().start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(401).set_body_string(" bad token "))
            .mount(&server)
            .await;
        let off = service(
            &server,
            ListenBrainzSettings {
                submit_external_plays: false,
                ..tokens()
            },
        );
        assert!(!off.is_enabled_for("alice"));
        assert!(!off.submit_listen("alice", "A", "T", None, None, Utc::now()).await);
        let on = service(&server, tokens());
        assert!(!on.submit_listen("bob", " ", "T", None, None, Utc::now()).await);
        assert!(received(&server).await.is_empty());

        assert!(!on.submit_listen("bob", "A", "T", None, Some(0), Utc::now()).await);
        let requests = received(&server).await;
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0]
                .headers
                .get("authorization")
                .and_then(|v| v.to_str().ok()),
            Some("Token default-token")
        );
        assert!(!String::from_utf8_lossy(&requests[0].body).contains("duration_ms"));
        assert!(!String::from_utf8_lossy(&requests[0].body).contains("release_name"));
    }

    /// The dashboard's token check and its texts.
    #[tokio::test]
    async fn validate_token_says_whose_it_is() {
        let server = MockServer::start().await;
        Mock::given(path("/1/validate-token"))
            .and(wiremock::matchers::header("authorization", "Token good"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(r#"{"valid":true,"user_name":"alice_lb"}"#),
            )
            .mount(&server)
            .await;
        Mock::given(path("/1/validate-token"))
            .and(wiremock::matchers::header("authorization", "Token stale"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"valid":false}"#))
            .mount(&server)
            .await;
        Mock::given(path("/1/validate-token"))
            .and(wiremock::matchers::header("authorization", "Token broken"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        Mock::given(path("/1/validate-token"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        let service = service(&server, tokens());

        assert_eq!(
            service.validate_token(" good ").await,
            TokenValidation {
                valid: true,
                user_name: Some("alice_lb".into()),
                kind: TokenCheck::Valid,
                server: "ListenBrainz".into(),
                detail: "Valid, belongs to alice_lb.".into()
            }
        );
        let stale = service.validate_token("stale").await;
        assert_eq!(stale.detail, "ListenBrainz says this token is not valid.");
        assert_eq!(stale.kind, TokenCheck::NotValid);
        let other = service.validate_token("other").await;
        assert_eq!(
            other.detail,
            "ListenBrainz rejected this token. Check or regenerate it."
        );
        assert_eq!(other.kind, TokenCheck::Rejected);
        let broken = service.validate_token("broken").await;
        assert_eq!(broken.detail, "ListenBrainz had an error. Try again in a while.");
        assert_eq!(broken.kind, TokenCheck::ServerError);
        let blank = service.validate_token("  ").await;
        assert_eq!(blank.detail, "No token configured.");
        assert_eq!(blank.kind, TokenCheck::NoToken);
    }

    #[tokio::test]
    async fn member_never_uses_owner_listenbrainz_token() {
        use crate::services::family::member_credentials::tests::member;
        use crate::services::family::{FamilyStore, FamilyVault};
        use octo_core::settings::FamilySettings;

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/1/submit-listens"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"status":"ok"}"#))
            .mount(&server)
            .await;
        let settings = Arc::new(SettingsStore::for_tests(AppSettings {
            listen_brainz: tokens(),
            family: FamilySettings {
                enabled: true,
                ..Default::default()
            },
            ..Default::default()
        }));
        let store = Arc::new(FamilyStore::in_memory());
        let vault = Arc::new(FamilyVault::in_memory());
        store.set_owner("winters");
        store.upsert_member(member("alex", vault.seal("hidden").expect("sealed")));
        let service = ListenBrainzService::with_parts(reqwest::Client::new(), &server.uri(), settings);
        service.use_member_credentials(Arc::new(MemberCredentials::new(
            store.clone(),
            vault,
            service.settings.clone(),
        )));

        // A member has no token of their own, so nothing is sent for them.
        assert!(!service.is_enabled_for("alex"));
        assert!(
            !service
                .submit_listen("alex", "A", "T", None, None, Utc::now())
                .await
        );
        assert!(received(&server).await.is_empty());
        // The owner, and anyone outside the family, still use the default token.
        assert!(service.is_enabled_for("winters"));
        assert!(
            service
                .submit_listen("winters", "A", "T", None, None, Utc::now())
                .await
        );
        let requests = received(&server).await;
        assert_eq!(
            requests[0]
                .headers
                .get("authorization")
                .and_then(|v| v.to_str().ok()),
            Some("Token default-token")
        );
        assert!(service.is_enabled_for("bob"));
        // A member with their own token uses it.
        store.upsert_member(member("alice", String::new()));
        assert!(service.is_enabled_for("alice"));
    }

    #[tokio::test]
    async fn playing_now_and_validation_edge_cases_handle_429_malformed_json_timeout_and_member_isolation() {
        use crate::services::family::member_credentials::tests::member;
        use crate::services::family::{FamilyStore, FamilyVault};
        use octo_core::settings::FamilySettings;

        let server = MockServer::start().await;
        Mock::given(path("/1/validate-token"))
            .and(wiremock::matchers::header("authorization", "Token no-name"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"valid":true}"#))
            .mount(&server)
            .await;
        Mock::given(path("/1/validate-token"))
            .and(wiremock::matchers::header("authorization", "Token bad-json"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<html>502 Bad Gateway</html>"))
            .mount(&server)
            .await;
        Mock::given(path("/1/validate-token"))
            .and(wiremock::matchers::header("authorization", "Token slow"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(r#"{"valid":true,"user_name":"slow"}"#)
                    .set_delay(Duration::from_millis(300)),
            )
            .mount(&server)
            .await;
        Mock::given(path("/1/validate-token"))
            .and(wiremock::matchers::header("authorization", "Token throttled"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "5"))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/1/submit-listens"))
            .respond_with(ResponseTemplate::new(429).set_body_string("rate limited"))
            .mount(&server)
            .await;

        let settings = Arc::new(SettingsStore::for_tests(AppSettings {
            listen_brainz: tokens(),
            family: FamilySettings {
                enabled: true,
                ..Default::default()
            },
            ..Default::default()
        }));
        let store = Arc::new(FamilyStore::in_memory());
        let vault = Arc::new(FamilyVault::in_memory());
        store.set_owner("winters");
        store.upsert_member(member("alex", vault.seal("hidden").expect("sealed")));
        store.upsert_member(member("alice", vault.seal("hidden").expect("sealed")));

        let short_http = reqwest::Client::builder()
            .timeout(Duration::from_millis(50))
            .build()
            .expect("client");
        let service = ListenBrainzService::with_parts(short_http, &server.uri(), settings);
        service.use_member_credentials(Arc::new(MemberCredentials::new(
            store,
            vault,
            service.settings.clone(),
        )));

        // Valid token with missing user_name formats cleanly.
        let no_name = service.validate_token("no-name").await;
        assert!(no_name.valid);
        assert_eq!(no_name.user_name, None);
        assert_eq!(no_name.detail, "Valid token.");

        // Malformed JSON on 200 returns a clean message instead of raw parser internals.
        let bad_json = service.validate_token("bad-json").await;
        assert!(!bad_json.valid);
        assert_eq!(
            bad_json.detail,
            "ListenBrainz returned an unreadable answer. Try again in a while."
        );

        // HTTP 429 and timeout refuse cleanly with distinct messages.
        let throttled = service.validate_token("throttled").await;
        assert!(!throttled.valid);
        assert_eq!(
            throttled.detail,
            "ListenBrainz rate-limited this check. Try again in a moment."
        );
        let timed_out = service.validate_token("slow").await;
        assert!(!timed_out.valid);
        assert!(
            timed_out.detail.contains("stopped waiting"),
            "{}",
            timed_out.detail
        );

        // Managed member without own token sends zero playing_now requests; member with own token
        // sends only with their own token (and HTTP 429 returns false cleanly).
        assert!(
            !service
                .submit_playing_now("alex", "Artist", "Title", None, None, None)
                .await
        );
        let submit_requests: Vec<_> = received(&server)
            .await
            .into_iter()
            .filter(|r| r.url.path() == "/1/submit-listens")
            .collect();
        assert!(
            submit_requests.is_empty(),
            "member without own token must not use owner default token for playing_now"
        );
        assert!(
            !service
                .submit_playing_now("alice", "Artist", "Title", None, None, None)
                .await
        );
        let submit_requests: Vec<_> = received(&server)
            .await
            .into_iter()
            .filter(|r| r.url.path() == "/1/submit-listens")
            .collect();
        assert_eq!(submit_requests.len(), 1);
        assert_eq!(
            submit_requests[0]
                .headers
                .get("authorization")
                .and_then(|v| v.to_str().ok()),
            Some("Token alice-token")
        );
        // The 429 failure for alice is recorded as user-facing runtime trouble (never for alex).
        assert!(service.trouble_for("alex").is_none());
        let trouble = service.trouble_for("alice").expect("alice trouble recorded");
        assert_eq!(trouble.status, Some(429));
        assert!(trouble.message.contains("not saved"), "{}", trouble.message);
        assert!(service.all_troubles().contains_key("alice"));
        service.clear_trouble("alice");
        assert!(service.trouble_for("alice").is_none());
    }

    #[tokio::test]
    async fn playing_now_success_does_not_clear_failed_listen_trouble() {
        let server = MockServer::builder().start().await;
        Mock::given(method("POST"))
            .and(path("/1/submit-listens"))
            .respond_with(ResponseTemplate::new(429))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/1/submit-listens"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        let service = service(&server, tokens());
        assert!(
            !service
                .submit_listen("alice", "Artist", "Failed Song", None, Some(180), Utc::now())
                .await
        );
        let trouble = service.trouble_for("alice").expect("listen trouble recorded");
        assert_eq!(trouble.kind, "listen");
        assert_eq!(trouble.status, Some(429));

        // Next song starts: playing_now succeeds, but must NOT wipe the failed listen trouble.
        assert!(
            service
                .submit_playing_now("alice", "Artist", "Next Song", None, Some(180), None)
                .await
        );
        let still = service
            .trouble_for("alice")
            .expect("listen trouble must remain visible after playing_now");
        assert_eq!(still.kind, "listen");

        // A later completed listen succeeding clears the listen trouble.
        assert!(
            service
                .submit_listen("alice", "Artist", "Next Song", None, Some(180), Utc::now())
                .await
        );
        assert!(service.trouble_for("alice").is_none());
    }

    #[tokio::test]
    async fn playing_now_is_skipped_while_listener_queue_is_non_empty() {
        let server = MockServer::builder().start().await;
        Mock::given(method("POST"))
            .and(path("/1/submit-listens"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(r#"{"status":"ok"}"#)
                    .set_delay(Duration::from_millis(40)),
            )
            .mount(&server)
            .await;

        let service = Arc::new(service(&server, tokens()).with_pacing(Duration::from_millis(40)));
        let now = Utc::now();
        // First play goes in flight immediately; second play sits in alice's pending queue.
        service.enqueue_listen("alice", "Artist", "Song 1", None, Some(180), now, None);
        service.enqueue_listen("alice", "Artist", "Song 2", None, Some(180), now, None);
        // While alice's queue is non-empty, playing_now is skipped.
        service.enqueue_playing_now("alice", "Artist", "Skipped Now Playing", None, Some(180), None);

        let deadline = Instant::now() + Duration::from_secs(3);
        while !service.is_idle() {
            assert!(Instant::now() < deadline, "ListenBrainz queue did not drain");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let bodies: Vec<String> = received(&server)
            .await
            .into_iter()
            .map(|r| String::from_utf8_lossy(&r.body).into_owned())
            .collect();
        assert_eq!(bodies.len(), 2, "{bodies:?}");
        assert!(
            bodies
                .iter()
                .all(|b| !b.contains(r#""listen_type":"playing_now""#)),
            "playing_now must be skipped while queued listens wait: {bodies:?}"
        );
        assert!(bodies.iter().any(|b| b.contains("Song 1")), "{bodies:?}");
        assert!(bodies.iter().any(|b| b.contains("Song 2")), "{bodies:?}");
    }

    #[tokio::test]
    async fn rate_limit_reset_in_longer_than_pacing_is_honored() {
        struct ResetInResponder {
            arrivals: Arc<Mutex<Vec<Instant>>>,
        }
        impl wiremock::Respond for ResetInResponder {
            fn respond(&self, _request: &wiremock::Request) -> ResponseTemplate {
                let mut times = self.arrivals.lock();
                times.push(Instant::now());
                if times.len() == 1 {
                    ResponseTemplate::new(429)
                        .insert_header("X-RateLimit-Reset-In", "0.3")
                        .set_body_string("rate limited")
                } else {
                    ResponseTemplate::new(200).set_body_string(r#"{"status":"ok"}"#)
                }
            }
        }

        let arrivals = Arc::new(Mutex::new(Vec::new()));
        let server = MockServer::builder().start().await;
        Mock::given(method("POST"))
            .and(path("/1/submit-listens"))
            .respond_with(ResetInResponder {
                arrivals: Arc::clone(&arrivals),
            })
            .mount(&server)
            .await;

        let service = Arc::new(service(&server, tokens()).with_pacing(Duration::from_millis(100)));
        service.enqueue_listen("alice", "Artist", "Reset Song", None, Some(180), Utc::now(), None);

        let deadline = Instant::now() + Duration::from_secs(3);
        while !service.is_idle() {
            assert!(Instant::now() < deadline, "ListenBrainz queue did not drain");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let times = arrivals.lock();
        assert_eq!(times.len(), 2, "expected initial 429 then retry");
        let gap = times[1].saturating_duration_since(times[0]);
        assert!(
            gap >= Duration::from_millis(280),
            "retry waited {gap:?}, shorter than X-RateLimit-Reset-In: 0.3"
        );
    }

    #[tokio::test]
    async fn bad_request_on_import_batch_splits_to_single_and_clamps_bad_timestamps() {
        struct RejectPoisonTrack {
            accepted: Arc<Mutex<Vec<(String, i64)>>>,
        }
        impl wiremock::Respond for RejectPoisonTrack {
            fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
                let parsed: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
                let items = parsed["payload"].as_array().cloned().unwrap_or_default();
                let has_poison = items
                    .iter()
                    .any(|i| i["track_metadata"]["track_name"].as_str() == Some("Poison"));
                if has_poison {
                    return ResponseTemplate::new(400).set_body_string("bad track");
                }
                let mut acc = self.accepted.lock();
                for item in &items {
                    if let Some(name) = item["track_metadata"]["track_name"].as_str() {
                        let ts = item["listened_at"].as_i64().unwrap_or(0);
                        acc.push((name.to_string(), ts));
                    }
                }
                ResponseTemplate::new(200).set_body_string(r#"{"status":"ok"}"#)
            }
        }

        let accepted = Arc::new(Mutex::new(Vec::new()));
        let server = MockServer::builder().start().await;
        Mock::given(method("POST"))
            .and(path("/1/submit-listens"))
            .respond_with(RejectPoisonTrack {
                accepted: Arc::clone(&accepted),
            })
            .mount(&server)
            .await;

        let service = Arc::new(service(&server, tokens()).with_pacing(Duration::from_millis(15)));
        let before = Utc::now().timestamp();
        let ancient = DateTime::from_timestamp(100, 0).expect("ancient");
        let future = Utc::now() + chrono::TimeDelta::days(30);
        let valid_past = Utc::now() - chrono::TimeDelta::minutes(10);
        // First track triggers drain; next three batch into one `import` where "Poison" causes 400.
        service.enqueue_listen("alice", "Artist", "Lead", None, Some(180), ancient, None);
        service.enqueue_listen("alice", "Artist", "Good 1", None, Some(180), future, None);
        service.enqueue_listen("alice", "Artist", "Poison", None, Some(180), Utc::now(), None);
        service.enqueue_listen("alice", "Artist", "Good 2", None, Some(180), valid_past, None);

        let deadline = Instant::now() + Duration::from_secs(3);
        while !service.is_idle() {
            assert!(Instant::now() < deadline, "ListenBrainz queue did not drain");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let after = Utc::now().timestamp();
        let got = accepted.lock().clone();
        let names: Vec<&str> = got.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, vec!["Lead", "Good 1", "Good 2"]);
        // Out-of-range timestamps (< 2002-10-01 and > now + 1 h) are replaced with `now`.
        assert!(
            (before - 2..=after + 2).contains(&got[0].1),
            "1970 timestamp should be replaced with now, got {}",
            got[0].1
        );
        assert!(
            (before - 2..=after + 2).contains(&got[1].1),
            "far-future timestamp should be replaced with now, got {}",
            got[1].1
        );
        // Valid timestamp in range is preserved unchanged.
        assert_eq!(got[2].1, valid_past.timestamp());

        // Lone 400 refusal records a persistent `"lost"` notice naming the play, and the
        // following successful `"Good 2"` submission does NOT wipe it.
        let trouble = service
            .trouble_for("alice")
            .expect("lone 400 lost trouble retained");
        assert_eq!(trouble.kind, "lost");
        assert_eq!(trouble.status, Some(400));
        assert_eq!(
            trouble.message,
            "ListenBrainz refused a play (Artist - Poison), so it was not saved there."
        );
    }

    #[tokio::test]
    async fn exponential_backoff_and_queue_eviction_report_honest_trouble() {
        let server = MockServer::builder().start().await;
        Mock::given(method("POST"))
            .and(path("/1/submit-listens"))
            .respond_with(ResponseTemplate::new(503).set_body_string("down"))
            .up_to_n_times(ListenBrainzService::MAX_ATTEMPTS as u64)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/1/submit-listens"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"status":"ok"}"#))
            .mount(&server)
            .await;

        let prod_svc = service(&server, tokens());
        assert_eq!(prod_svc.transient_backoff(0), Duration::from_secs(2));
        assert_eq!(prod_svc.transient_backoff(1), Duration::from_secs(4));
        assert_eq!(prod_svc.transient_backoff(2), Duration::from_secs(8));
        assert_eq!(prod_svc.transient_backoff(3), Duration::from_secs(16));
        assert_eq!(prod_svc.transient_backoff(4), Duration::from_secs(32));
        assert_eq!(prod_svc.transient_backoff(5), Duration::from_secs(60));
        assert_eq!(prod_svc.transient_backoff(6), Duration::from_secs(60));

        // Exhausting 8 retries on a 503 outage records a `"lost"` notice.
        let fast = Arc::new(service(&server, tokens()).with_pacing(Duration::from_millis(1)));
        fast.enqueue_listen(
            "alice",
            "Artist",
            "Outage Song",
            None,
            Some(180),
            Utc::now(),
            None,
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while !fast.is_idle() {
            assert!(Instant::now() < deadline, "503 retry loop did not finish");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let trouble = fast.trouble_for("alice").expect("outage trouble recorded");
        assert_eq!(trouble.kind, "lost");
        assert_eq!(
            trouble.message,
            "ListenBrainz was unavailable, so plays from that time were not saved there."
        );

        // A later successful submission must NOT wipe a `"lost"` notice.
        fast.enqueue_listen(
            "alice",
            "Artist",
            "Recovered Song",
            None,
            Some(180),
            Utc::now(),
            None,
        );
        let deadline = Instant::now() + Duration::from_secs(3);
        while !fast.is_idle() {
            assert!(Instant::now() < deadline, "recovered listen did not drain");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let still = fast
            .trouble_for("alice")
            .expect("lost notice must survive a later successful listen");
        assert_eq!(still.kind, "lost");

        // After 7 days the `"lost"` notice expires automatically.
        fast.age_trouble_for_test("alice", chrono::TimeDelta::days(7));
        assert!(
            fast.trouble_for("alice").is_none(),
            "lost notice expires after 7 days"
        );

        // Overflowing MAX_QUEUED_PER_USER records a `"lost"` eviction notice that clears on token save.
        let slow_server = MockServer::builder().start().await;
        Mock::given(method("POST"))
            .and(path("/1/submit-listens"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(r#"{"status":"ok"}"#)
                    .set_delay(Duration::from_millis(200)),
            )
            .mount(&slow_server)
            .await;
        let full = Arc::new(service(&slow_server, tokens()).with_pacing(Duration::from_secs(60)));
        let now = Utc::now();
        for i in 0..=(ListenBrainzService::MAX_QUEUED_PER_USER + 2) {
            full.enqueue_listen(
                "alice",
                "Artist",
                &format!("Song {i}"),
                None,
                Some(180),
                now,
                None,
            );
        }
        let evicted_trouble = full.trouble_for("alice").expect("eviction trouble recorded");
        assert_eq!(evicted_trouble.kind, "lost");
        assert_eq!(
            evicted_trouble.message,
            "Some plays waited too long and were not sent to ListenBrainz."
        );
        full.clear_trouble("alice");
        assert!(full.trouble_for("alice").is_none());
    }
}
