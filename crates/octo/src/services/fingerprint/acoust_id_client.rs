//! The AcoustID client, its HTTP half. The records and the reading of the answer are in
//! `octo_core::fingerprint::acoust_id_client`; the person's account link is in
//! [`super::acoust_id_link`].

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use anyhow::anyhow;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use octo_core::common::dotnet;
pub use octo_core::fingerprint::acoust_id_client::{
    AcoustIdAnswer, AcoustIdCredit, AcoustIdLookup, AcoustIdOutcome, AcoustIdRecording, AcoustIdRelease,
    AcoustIdResult, AcoustIdSubmission, AnswerError, META_FIELDS,
};
use octo_core::fingerprint::acoust_id_client::{
    build_link_status_form, build_list_by_mbid_form, build_lookup_form, build_request_link_form,
    build_submit_form, build_track_lookup_form, encode_form, error_message_or, parse_answer, parse_lookup,
};
use octo_core::settings::{AppSettings, SettingsStore, SoulseekSettings};
use parking_lot::Mutex;
use reqwest::StatusCode;
use serde_json::Value;
#[allow(
    clippy::disallowed_types,
    reason = "a worker's wake for new work, awaited at its own top"
)]
use tokio::sync::Notify;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use super::acoust_id_link::{
    AcoustIdLink, Asked, Clock, KeylessState, LinkKind, LinkState, LinkView, POLL_EVERY, StatusWord,
    ViewInputs, device_name, fingerprint, late_poll_after, linked_retry_after, new_link, shape_return_url,
    status_word, system_clock, view,
};
use super::acoust_id_rate_limit_handler::AcoustIdRateLimitHandler;
use super::acoust_id_rate_limiter::{
    AcoustIdRateLimiter, BusyKind, CallEnd, CallPermit, KeyLane, LookupClass,
};
use crate::services::framework::HttpAnswer;
use crate::services::framework::http::parse_json;

/// From this moment AcoustID answers a lookup made with no user key with code 21.
pub const LOOKUP_USER_REQUIRED_FROM: &str = "2027-01-01T00:00:00Z";

/// [`LOOKUP_USER_REQUIRED_FROM`] as a time.
pub fn lookup_user_required_from() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(LOOKUP_USER_REQUIRED_FROM)
        .expect("the date lookups need a user key from")
        .with_timezone(&Utc)
}

/// The track AcoustID's own documentation looks up: what the check of whether keyless lookups are
/// still answered asks for.
const PROBE_TRACK_ID: &str = "9ff43b6a-4f16-427c-93c2-92307ca505e0";

/// How often a keyless lookup is tried again while AcoustID says lookups need a user key.
const PROBE_EVERY: Duration = Duration::from_secs(24 * 3600);

/// How soon a link call that found no free turn tries again.
const NO_TURN_RETRY: Duration = Duration::from_secs(60);

/// How many times one lookup is sent at most: each refused key sends it again without that key
/// (a pasted user key, a connected one, the owner's application key, Octo's), and one spare.
const LOOKUP_TRIES: usize = 5;

/// The error codes AcoustID lists for one fingerprint or sample it cannot check: an unknown
/// format, a bad parameter value, a bad fingerprint or length, a request too large. Code 2 (a
/// missing parameter) is not one: every caller sends both a length and a print.
const UNREADABLE_CODES: [i64; 8] = [1, 3, 7, 8, 9, 10, 11, 19];

/// What one of AcoustID's error codes means for the call that got it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CodeMeans {
    /// Code 5 (an internal error) or 13: AcoustID is failing. Code 14: too many calls.
    Busy(BusyKind),
    /// Codes 4 (an invalid key), 12 (not allowed), 16 and 17 (an unknown application): the same for
    /// every call made with the application key, so the key is set aside rather than any file
    /// refused.
    RejectedKey,
    /// This one fingerprint could not be checked by its sound.
    Unreadable,
    /// Code 21 on a call with no user key: lookups need one.
    NeedsUserKey,
    /// Code 6 on a call that carried a user key: AcoustID does not take that user key.
    RejectedUserKey,
    /// Any other code, or none: a request Octo got wrong or a code AcoustID added. Never a verdict
    /// on the file.
    NoVerdict,
}

fn code_means(code: Option<i64>, sent_user_key: bool) -> CodeMeans {
    match code {
        Some(5 | 13) => CodeMeans::Busy(BusyKind::Outage),
        Some(14) => CodeMeans::Busy(BusyKind::Overload),
        Some(4 | 12 | 16 | 17) => CodeMeans::RejectedKey,
        Some(code) if UNREADABLE_CODES.contains(&code) => CodeMeans::Unreadable,
        Some(21) if !sent_user_key => CodeMeans::NeedsUserKey,
        Some(6) if sent_user_key => CodeMeans::RejectedUserKey,
        _ => CodeMeans::NoVerdict,
    }
}

/// What one call came to before its body is read as an answer.
enum Reply {
    /// No answer to read: a timeout, a network error, a 429, a 5xx, or a body that is not JSON.
    Busy(BusyKind),
    Body(Value),
}

impl Reply {
    fn of(answer: anyhow::Result<HttpAnswer>) -> Self {
        match answer {
            Err(_) => Self::Busy(BusyKind::Outage),
            Ok(answer) if answer.status == StatusCode::TOO_MANY_REQUESTS => Self::Busy(BusyKind::Overload),
            Ok(answer) if answer.status.is_server_error() => Self::Busy(BusyKind::Outage),
            Ok(answer) => match parse_json(&answer.body) {
                Ok(doc) => Self::Body(doc),
                Err(_) => Self::Busy(BusyKind::Outage),
            },
        }
    }
}

/// The error code of an answer whose status is not `ok`; None for an `ok` answer.
fn error_code(doc: &Value) -> Option<Option<i64>> {
    let ok = doc
        .get("status")
        .and_then(Value::as_str)
        .is_some_and(|status| status.eq_ignore_ascii_case("ok"));
    (!ok).then(|| {
        doc.get("error")
            .and_then(|e| e.get("code"))
            .and_then(Value::as_i64)
    })
}

/// The error message of an answer, or nothing.
fn error_text(doc: &Value) -> &str {
    doc.get("error")
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("")
}

/// Application keys AcoustID rejected, each set aside until the settings change.
#[derive(Default)]
struct SetAside {
    /// The settings snapshot they were set aside under; any newer one tries them all again.
    under: Option<Arc<AppSettings>>,
    user_key: bool,
    built_in: bool,
}

/// The connected key AcoustID refused: its fingerprint, until when it is set aside, and how long
/// that was.
#[derive(Clone, Copy, PartialEq, Eq)]
struct RefusedLinked {
    fp: [u8; 8],
    retry_at: Instant,
    wait: Duration,
}

/// A short fingerprint of a key, for the flags held in memory.
fn short_fp(key: &str) -> [u8; 8] {
    let text = fingerprint(key);
    let mut fp = [0u8; 8];
    for (i, byte) in fp.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).unwrap_or(0);
    }
    fp
}

/// The user key one call carries.
#[derive(Clone)]
enum Chosen {
    /// The key pasted in Settings.
    Pasted(String),
    /// The key of the connected account, and the retry time its set-aside had when it was chosen.
    Linked {
        key: String,
        seen_retry: Option<Instant>,
    },
}

impl Chosen {
    fn key(&self) -> &str {
        match self {
            Self::Pasted(key) | Self::Linked { key, .. } => key,
        }
    }
}

type OnListener = Arc<dyn Fn(bool) + Send + Sync>;

/// Which keys each call uses, and whether AcoustID is on. Every flag about a key holds that key's
/// fingerprint, so it stops applying exactly when the key changes, and no unrelated save clears it.
struct Keys {
    settings: Arc<SettingsStore>,
    built_in: Option<String>,
    set_aside: Mutex<SetAside>,
    link: Arc<AcoustIdLink>,
    /// The pasted user key AcoustID refused (code 6).
    refused_pasted: Mutex<Option<[u8; 8]>>,
    /// The connected user key AcoustID refused (code 6), until its retry time.
    refused_linked: Mutex<Option<RefusedLinked>>,
    /// Per lane (the user's, Octo's): the last call ended with no verdict.
    no_verdict: [AtomicBool; 2],
    /// Asks the link's worker to check the connected key once.
    #[allow(
        clippy::disallowed_types,
        reason = "a worker's wake for new work, awaited at its own top"
    )]
    check: Notify,
    listeners: Mutex<Vec<OnListener>>,
    last_on: Mutex<Option<bool>>,
    watching: AtomicBool,
}

fn lane_index(lane: KeyLane) -> usize {
    match lane {
        KeyLane::User => 0,
        KeyLane::BuiltIn => 1,
    }
}

impl Keys {
    /// The settings now, with every set-aside application key tried again when they changed.
    fn current(&self) -> (Arc<AppSettings>, (bool, bool)) {
        let settings = self.settings.current();
        let mut aside = self.set_aside.lock();
        if aside
            .under
            .as_ref()
            .is_some_and(|under| !Arc::ptr_eq(under, &settings))
        {
            *aside = SetAside::default();
        }
        let flags = (aside.user_key, aside.built_in);
        (settings, flags)
    }

    /// The application key a call of `class` uses now, and its lane, whether or not a user key is
    /// needed. One person's calls read [`SoulseekSettings::acoust_id_key_for_heart`] (the owner's
    /// key, else Octo's own); bulk work reads [`SoulseekSettings::acoust_id_key_for_bulk`] (the
    /// owner's key), and without one takes Octo's own key's lane at its lowest place. A key AcoustID
    /// rejected is passed over until the settings change. None when AcoustID is off or no key is
    /// left.
    fn app_key_for(&self, class: LookupClass) -> Option<(String, KeyLane)> {
        let (settings, (user_aside, built_in_aside)) = self.current();
        let soulseek = &settings.soulseek;
        if soulseek.acoust_id_off() {
            return None;
        }
        let wanted = match class {
            LookupClass::Bulk => soulseek.acoust_id_key_for_bulk(),
            _ => soulseek.key_for_heart_with(self.built_in.as_deref()),
        };
        let user = soulseek.acoust_id_user_key();
        if let Some(key) = wanted.filter(|key| !user_aside && user.as_ref() == Some(key)) {
            return Some((key, KeyLane::User));
        }
        self.built_in
            .clone()
            .filter(|_| !built_in_aside)
            .map(|key| (key, KeyLane::BuiltIn))
    }

    /// The fingerprint of the application key a heart's lookup uses now.
    fn heart_app_fp(&self) -> Option<String> {
        self.app_key_for(LookupClass::Heart)
            .map(|(key, _)| fingerprint(&key))
    }

    /// Whether lookups with no user key go unanswered: AcoustID said so (code 21) for the heart's
    /// application key, or nothing is known for that key and the date lookups need a user key from
    /// has come.
    fn needs_user_key(&self) -> bool {
        let Some(app) = self.heart_app_fp() else {
            return false;
        };
        match self.link.keyless_for(&app) {
            Some(KeylessState::Needed) => true,
            Some(KeylessState::Exempt) => false,
            None => self.link.now_utc() >= lookup_user_required_from(),
        }
    }

    /// The pasted user key, unless AcoustID refused it.
    fn pasted(&self) -> Option<String> {
        let pasted = self.settings.current().soulseek.acoust_id_pasted_user_key()?;
        let refused = *self.refused_pasted.lock();
        (refused != Some(short_fp(&pasted))).then_some(pasted)
    }

    /// Whether a pasted key is set and AcoustID refused it.
    fn pasted_refused(&self) -> bool {
        let pasted = self.settings.current().soulseek.acoust_id_pasted_user_key();
        let refused = *self.refused_pasted.lock();
        pasted.is_some_and(|pasted| refused == Some(short_fp(&pasted)))
    }

    /// The connected key when it goes with `app_key` and is not set aside now.
    fn linked_for(&self, app_key: &str) -> Option<Chosen> {
        let LinkState::Approved { key, app, .. } = self.link.state() else {
            return None;
        };
        if app != fingerprint(app_key) {
            return None;
        }
        let refused = self
            .refused_linked
            .lock()
            .filter(|refused| refused.fp == short_fp(&key));
        match refused {
            Some(refused) if Instant::now() < refused.retry_at => None,
            Some(refused) => Some(Chosen::Linked {
                key,
                seen_retry: Some(refused.retry_at),
            }),
            None => Some(Chosen::Linked {
                key,
                seen_retry: None,
            }),
        }
    }

    /// Whether the connected key is set aside now.
    fn linked_refused(&self) -> bool {
        let Some(key) = self.link.state().key().map(str::to_string) else {
            return false;
        };
        self.refused_linked
            .lock()
            .is_some_and(|refused| refused.fp == short_fp(&key) && Instant::now() < refused.retry_at)
    }

    /// The user key a call with `app_key` carries: the pasted one, else the connected one when it
    /// was connected through that application key, else none.
    fn user_key_for(&self, app_key: &str) -> Option<Chosen> {
        self.pasted()
            .map(Chosen::Pasted)
            .or_else(|| self.linked_for(app_key))
    }

    /// Whether lookups are stopped for want of a user key: one is needed and a heart's lookup would
    /// carry none.
    fn blocked(&self) -> bool {
        self.needs_user_key()
            && self
                .app_key_for(LookupClass::Heart)
                .is_some_and(|(key, _)| self.user_key_for(&key).is_none())
    }

    /// The application key a call of `class` uses now, and its lane. None when AcoustID is off,
    /// no key is left, or a user key is needed and none is usable.
    fn key_for(&self, class: LookupClass) -> Option<(String, KeyLane)> {
        self.app_key_for(class).filter(|_| !self.blocked())
    }

    /// The user key a call with `app_key` carries, read once its turn is granted: None when the
    /// call must not be sent (AcoustID off, or a user key needed and none usable).
    fn choose(&self, app_key: &str) -> Option<Option<Chosen>> {
        if self.settings.current().soulseek.acoust_id_off() {
            return None;
        }
        let user = self.user_key_for(app_key);
        if user.is_none() && self.needs_user_key() {
            return None;
        }
        Some(user)
    }

    /// The lane a given application key's calls take.
    fn lane_of(&self, key: &str) -> KeyLane {
        if self.built_in.as_deref() == Some(key.trim()) {
            KeyLane::BuiltIn
        } else {
            KeyLane::User
        }
    }

    /// Among the owner's application key and Octo's, the one a link was asked for, by its
    /// fingerprint. None while AcoustID is off.
    fn app_key_matching(&self, app: &str) -> Option<(String, KeyLane)> {
        let settings = self.settings.current();
        if settings.soulseek.acoust_id_off() {
            return None;
        }
        [settings.soulseek.acoust_id_user_key(), self.built_in.clone()]
            .into_iter()
            .flatten()
            .find(|key| fingerprint(key) == app)
            .map(|key| {
                let lane = self.lane_of(&key);
                (key, lane)
            })
    }

    fn is_on(&self) -> bool {
        self.key_for(LookupClass::Heart).is_some()
    }

    fn set_aside(&self, lane: KeyLane) {
        let settings = self.settings.current();
        let mut aside = self.set_aside.lock();
        aside.under = Some(settings);
        match lane {
            KeyLane::User => aside.user_key = true,
            KeyLane::BuiltIn => aside.built_in = true,
        }
    }

    /// AcoustID refused the user key `user` carried: the key it sent is marked, never a newer one.
    /// A connected key is set aside until its retry time, doubled only by the first refusal of a
    /// call chosen at the current one, and is checked once.
    fn refuse_user_key(&self, user: &Chosen) {
        match user {
            Chosen::Pasted(key) => {
                warn!("acoustid refused the user key pasted in Settings; calls go on without it");
                *self.refused_pasted.lock() = Some(short_fp(key));
            }
            Chosen::Linked { key, seen_retry } => {
                warn!("acoustid refused the connected account's user key; it is tried again later");
                let fp = short_fp(key);
                {
                    let mut refused = self.refused_linked.lock();
                    let next = match *refused {
                        Some(current) if current.fp == fp => (*seen_retry == Some(current.retry_at))
                            .then(|| linked_retry_after(Some(current.wait))),
                        _ => Some(linked_retry_after(None)),
                    };
                    if let Some(wait) = next {
                        *refused = Some(RefusedLinked {
                            fp,
                            retry_at: Instant::now() + wait,
                            wait,
                        });
                    }
                }
                self.check.notify_one();
            }
        }
    }

    /// A call carrying the connected key was answered: the key is no longer set aside.
    fn linked_answered(&self, key: &str) {
        let mut refused = self.refused_linked.lock();
        if refused.is_some_and(|refused| refused.fp == short_fp(key)) {
            *refused = None;
        }
    }

    /// Applies what an answer means to the flags, and says how the call ends on its lane: None to
    /// let its turn go with no word on the pace.
    fn record(
        &self,
        lane: KeyLane,
        app_key: &str,
        user: Option<&Chosen>,
        means: Option<CodeMeans>,
    ) -> Option<CallEnd> {
        let no_verdict = &self.no_verdict[lane_index(lane)];
        if means != Some(CodeMeans::NoVerdict) {
            no_verdict.store(false, Ordering::SeqCst);
        }
        match means {
            None => {
                if let Some(Chosen::Linked { key, .. }) = user {
                    self.linked_answered(key);
                }
                Some(CallEnd::Answered)
            }
            Some(CodeMeans::Busy(kind)) => Some(CallEnd::Busy(kind)),
            Some(CodeMeans::RejectedKey) => {
                warn!(
                    "acoustid rejected {}; it is set aside until the settings change",
                    key_name(lane)
                );
                self.set_aside(lane);
                Some(CallEnd::Answered)
            }
            Some(CodeMeans::Unreadable) => Some(CallEnd::Answered),
            Some(CodeMeans::NeedsUserKey) => {
                warn!("acoustid needs a user key for lookups; connect an AcoustID account");
                self.link.set_keyless(&fingerprint(app_key), KeylessState::Needed);
                Some(CallEnd::Answered)
            }
            Some(CodeMeans::RejectedUserKey) => {
                if let Some(user) = user {
                    self.refuse_user_key(user);
                }
                Some(CallEnd::Answered)
            }
            // A second in a row on the lane backs it off as an overload; one alone changes no pace.
            Some(CodeMeans::NoVerdict) => no_verdict
                .swap(true, Ordering::SeqCst)
                .then_some(CallEnd::Busy(BusyKind::Overload)),
        }
    }

    /// Tells every listener when AcoustID turned on or off since the last time anyone looked.
    fn note(&self) {
        let (on, changed) = {
            let mut last = self.last_on.lock();
            let on = self.is_on();
            let changed = last.is_some_and(|was| was != on);
            *last = Some(on);
            (on, changed)
        };
        if changed {
            let listeners: Vec<OnListener> = self.listeners.lock().clone();
            for listener in listeners {
                listener(on);
            }
        }
    }

    /// Hears every settings change, so the `off` setting saved, or a key set aside and then tried
    /// again, reaches the listeners without any call.
    fn watch(self: &Arc<Self>) {
        if self.watching.swap(true, Ordering::SeqCst) {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            self.watching.store(false, Ordering::SeqCst);
            return;
        };
        let mut changes = self.settings.subscribe();
        let keys: Weak<Keys> = Arc::downgrade(self);
        runtime.spawn(async move {
            #[allow(clippy::disallowed_methods, reason = "a settings or lookup broadcast")]
            while changes.changed().await.is_ok() {
                let Some(keys) = keys.upgrade() else {
                    return;
                };
                keys.note();
            }
        });
    }
}

/// Ends a call's turn: with how it ended, or, for None, freed with no word on the pace.
fn finish(turn: CallPermit, end: Option<CallEnd>) {
    match end {
        Some(end) => turn.end(end),
        None => drop(turn),
    }
}

/// One answer to a link call: its HTTP status and body, or nothing (a timeout, a network error, a
/// body that is not JSON).
#[derive(Clone, Default)]
pub struct LinkReply {
    pub status: Option<u16>,
    pub doc: Option<Value>,
}

/// Only the status: a `request_link` answer's body holds the new user key.
impl std::fmt::Debug for LinkReply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinkReply")
            .field("status", &self.status)
            .finish_non_exhaustive()
    }
}

/// The calls about the person's account link, and the check of whether keyless lookups are
/// answered. Each is made holding a turn on its lane.
#[async_trait]
pub trait LinkCalls: Send + Sync {
    async fn request_link(&self, turn: &CallPermit, form: Vec<(String, String)>) -> LinkReply;
    async fn link_status(&self, turn: &CallPermit, form: Vec<(String, String)>) -> LinkReply;
    async fn probe(&self, turn: &CallPermit, form: Vec<(String, String)>) -> LinkReply;
}

/// The link calls posted to AcoustID through the client's own handler.
struct HttpLinkCalls {
    http: Arc<AcoustIdRateLimitHandler>,
}

impl HttpLinkCalls {
    async fn post(&self, turn: &CallPermit, relative: &str, form: Vec<(String, String)>) -> LinkReply {
        match self.http.post_form(turn, relative, encode_form(&form)).await {
            Ok(answer) => LinkReply {
                status: Some(answer.status.as_u16()),
                doc: parse_json(&answer.body).ok(),
            },
            Err(e) => {
                debug!("acoustid did not answer {relative}: {e}");
                LinkReply::default()
            }
        }
    }
}

#[async_trait]
impl LinkCalls for HttpLinkCalls {
    async fn request_link(&self, turn: &CallPermit, form: Vec<(String, String)>) -> LinkReply {
        self.post(turn, "v2/user/request_link", form).await
    }

    async fn link_status(&self, turn: &CallPermit, form: Vec<(String, String)>) -> LinkReply {
        self.post(turn, "v2/user/link_status", form).await
    }

    async fn probe(&self, turn: &CallPermit, form: Vec<(String, String)>) -> LinkReply {
        self.post(turn, "v2/lookup", form).await
    }
}

/// Why Connect did not start a link, with the words the dashboard shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectError {
    /// AcoustID could not be asked now (busy, too many requests, no answer): try again later.
    pub later: bool,
    pub message: &'static str,
}

pub const CONNECT_OFF: &str = "AcoustID is off.";
pub const CONNECT_NO_APP_KEY: &str = "Octo has no AcoustID application key it can use.";
pub const CONNECT_KEY_REFUSED: &str = "AcoustID does not accept this server's application key.";
pub const CONNECT_TOO_MANY: &str =
    "AcoustID has had too many connect requests from this network this hour. Try again later.";
pub const CONNECT_BUSY: &str = "AcoustID is busy right now. Try again in a minute.";
pub const CONNECT_NO_ANSWER: &str = "AcoustID did not answer. Try again in a moment.";

/// What a submission came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitEnd {
    Accepted,
    /// Not taken: refused, not answered, or nothing to send it with.
    Refused,
    /// No turn was free on Octo's lane: nothing was sent.
    NoTurn,
}

pub struct AcoustIdClient {
    http: Arc<AcoustIdRateLimitHandler>,
    keys: Arc<Keys>,
    link_calls: Arc<dyn LinkCalls>,
    /// One Connect, Cancel, Disconnect or Clear at a time.
    connecting: tokio::sync::Mutex<()>,
}

impl AcoustIdClient {
    /// The client over Octo's own AcoustID key ([`SoulseekSettings::acoust_id_built_in_key`]) and
    /// the user's settings.
    pub fn new(http: Arc<AcoustIdRateLimitHandler>, settings: Arc<SettingsStore>) -> Self {
        Self::with_built_in_key(http, settings, SoulseekSettings::acoust_id_built_in_key())
    }

    /// The client with another built-in key, or none.
    pub fn with_built_in_key(
        http: Arc<AcoustIdRateLimitHandler>,
        settings: Arc<SettingsStore>,
        built_in: Option<&str>,
    ) -> Self {
        let built_in = built_in.map(str::trim).filter(|key| !key.is_empty());
        Self {
            link_calls: Arc::new(HttpLinkCalls { http: http.clone() }),
            http,
            keys: Arc::new(Keys {
                settings,
                built_in: built_in.map(str::to_string),
                set_aside: Mutex::new(SetAside::default()),
                link: Arc::new(AcoustIdLink::new(system_clock())),
                refused_pasted: Mutex::new(None),
                refused_linked: Mutex::new(None),
                no_verdict: [AtomicBool::new(false), AtomicBool::new(false)],
                #[allow(
                    clippy::disallowed_types,
                    clippy::disallowed_methods,
                    reason = "a worker's wake for new work, awaited at its own top"
                )]
                check: Notify::new(),
                listeners: Mutex::new(Vec::new()),
                last_on: Mutex::new(None),
                watching: AtomicBool::new(false),
            }),
            connecting: tokio::sync::Mutex::new(()),
        }
    }

    /// The same client reading the time from `clock`. Set before the client is shared.
    pub fn with_clock(mut self, clock: Clock) -> Self {
        Arc::get_mut(&mut self.keys)
            .expect("the clock is set before the client is shared")
            .link = Arc::new(AcoustIdLink::new(clock));
        self
    }

    /// The same client making its link calls through `calls`.
    pub fn with_link_calls(mut self, calls: Arc<dyn LinkCalls>) -> Self {
        self.link_calls = calls;
        self
    }

    /// Reads the account link from `path` and saves it there from now on.
    pub fn keep_link_in(&self, path: PathBuf) {
        self.keys.link.load(path);
        self.keys.note();
    }

    /// Whether some key is usable for a lookup: AcoustID is not `off`, the owner's application
    /// key or Octo's own is set and not rejected, and a user key goes with it when lookups need
    /// one. Needs no network.
    pub fn is_on(&self) -> bool {
        self.keys.is_on()
    }

    /// The application key a call of `class` would use now; None when AcoustID is off for it.
    pub fn key_for(&self, class: LookupClass) -> Option<String> {
        self.keys.key_for(class).map(|(key, _)| key)
    }

    /// Whether lookups are off for want of a user key: AcoustID needs one and none is usable.
    pub fn needs_user_key(&self) -> bool {
        self.keys.blocked()
    }

    /// Hears every change between on and off: the `off` setting saved, the last key rejected, a
    /// key usable again, a user key needed or connected.
    pub fn subscribe_on(&self, listener: Arc<dyn Fn(bool) + Send + Sync>) {
        {
            let mut last = self.keys.last_on.lock();
            if last.is_none() {
                *last = Some(self.keys.is_on());
            }
        }
        self.keys.listeners.lock().push(listener);
        self.keys.watch();
    }

    /// Holds a person-paced lookup that met a busy AcoustID until its lane answers again.
    pub fn hold_lookup(&self, wake: Box<dyn FnOnce() + Send>) {
        self.hold_lookup_for(LookupClass::Heart, wake);
    }

    /// Holds a lookup of `class` that met a busy AcoustID or turned-away bulk turn until its
    /// pace can run again on the lane `class` currently uses.
    pub fn hold_lookup_for(&self, class: LookupClass, wake: Box<dyn FnOnce() + Send>) {
        let lane = self
            .keys
            .key_for(class)
            .map_or(KeyLane::BuiltIn, |(_, lane)| lane);
        self.http.limiter().hold_for(lane, class, wake);
    }

    /// Whether AcoustID refused the user key pasted in Settings: it is not sent until another is
    /// pasted.
    pub fn submission_key_refused(&self) -> bool {
        self.keys.pasted_refused()
    }

    /// Whether this build carries Octo's own key.
    pub fn has_built_in_key(&self) -> bool {
        self.keys.built_in.is_some()
    }

    /// Whether AcoustID refused Octo's own key, set aside until the settings change: an install
    /// without a key of its own then needs one.
    pub fn built_in_key_refused(&self) -> bool {
        self.keys.built_in.is_some() && self.keys.current().1.1
    }

    /// Whether work nobody waits on (an import's songs) is checked with Octo's own key now, at its
    /// lane's lowest place and the bulk pace, for want of a key of the user's own.
    pub fn bulk_on_built_in_key(&self) -> bool {
        matches!(self.keys.key_for(LookupClass::Bulk), Some((_, KeyLane::BuiltIn)))
    }

    fn timeout_seconds(&self) -> i32 {
        self.keys
            .settings
            .current()
            .soulseek
            .effective_acoust_id_timeout_seconds()
    }

    /// Per-call rather than the client's own Timeout, so Soulseek:AcoustIdTimeoutSeconds
    /// takes effect without a restart. The client keeps a generous ceiling behind this. The call
    /// already holds its turn, so the timer measures AcoustID alone.
    async fn post_within(
        &self,
        turn: &CallPermit,
        relative: &str,
        body: String,
        timeout_seconds: i32,
    ) -> anyhow::Result<HttpAnswer> {
        if timeout_seconds < 0 {
            return Err(anyhow!(
                "The value needs to be either -1 (signifying an infinite timeout), 0 or a positive integer. (Parameter 'delay')"
            ));
        }
        let timeout = Duration::from_secs(timeout_seconds as u64);
        match tokio::time::timeout(timeout, self.http.post_form(turn, relative, body)).await {
            Ok(answer) => answer,
            Err(_) => Err(anyhow!("A task was canceled.")),
        }
    }

    /// Asks AcoustID what this fingerprint is, for `class`'s work, and reads the whole answer by
    /// its error codes: Busy for a 5xx, a 429, codes 5, 13 and 14, a timeout, a network error, a
    /// body that cannot be read, or a code that says nothing of the file; a rejected application
    /// key (codes 4, 12, 16 and 17) set aside and the next key tried, Off when none is left; a
    /// refused user key (code 6) marked and the call sent again without it; code 21 Off until a
    /// user key is usable; the codes for one fingerprint Unreadable, logged, and never sent again.
    /// The turn on the lane is taken before the call's own timer starts.
    pub async fn lookup_answer(
        &self,
        class: LookupClass,
        fingerprint: &str,
        duration_seconds: i32,
    ) -> AcoustIdOutcome {
        self.lookup_answer_read(class, fingerprint, duration_seconds)
            .await
            .0
    }

    /// [`Self::lookup_answer`], with the same answer read as the shipped checks read it
    /// ([`AcoustIdLookup`], its cut and its releases) when AcoustID answered `ok`: one call gives
    /// the gate its reading and the downloads log its line.
    pub async fn lookup_answer_read(
        &self,
        class: LookupClass,
        fingerprint: &str,
        duration_seconds: i32,
    ) -> (AcoustIdOutcome, Option<AcoustIdLookup>) {
        let (outcome, lookup) = self
            .lookup_answer_on(class, fingerprint, duration_seconds, true)
            .await;
        (outcome.unwrap_or(AcoustIdOutcome::Busy), lookup)
    }

    /// [`Self::lookup_answer`] when a turn is free at once; None at once otherwise, with nothing
    /// sent.
    pub async fn lookup_answer_if_free(
        &self,
        class: LookupClass,
        fingerprint: &str,
        duration_seconds: i32,
    ) -> Option<AcoustIdOutcome> {
        self.lookup_answer_on(class, fingerprint, duration_seconds, false)
            .await
            .0
    }

    async fn lookup_answer_on(
        &self,
        class: LookupClass,
        fingerprint: &str,
        duration_seconds: i32,
        wait: bool,
    ) -> (Option<AcoustIdOutcome>, Option<AcoustIdLookup>) {
        let class = AcoustIdRateLimiter::floored(class);
        for _ in 0..LOOKUP_TRIES {
            let Some((key, lane)) = self.keys.key_for(class) else {
                // AcoustID may have turned off with nothing said yet (the date passing).
                self.keys.note();
                return (Some(AcoustIdOutcome::Off), None);
            };
            let turn = self.http.limiter().permit(lane, class, wait).await;
            let Some(turn) = turn else {
                // A turn that is not free is never AcoustID's answer.
                return (wait.then_some(AcoustIdOutcome::Busy), None);
            };
            // Chosen once the turn is granted: a key pasted or approved while the call waited goes
            // with it, and a call queued before AcoustID said a user key is needed sends nothing.
            let Some(user) = self.keys.choose(&key) else {
                drop(turn);
                self.keys.note();
                return (Some(AcoustIdOutcome::Off), None);
            };
            let body = encode_form(&build_lookup_form(
                &key,
                user.as_ref().map(Chosen::key),
                fingerprint,
                duration_seconds,
            ));
            let reply = Reply::of(
                self.post_within(&turn, "v2/lookup", body, self.timeout_seconds())
                    .await,
            );
            let (means, code, answer, read) = match &reply {
                Reply::Busy(kind) => (Some(CodeMeans::Busy(*kind)), None, None, None),
                Reply::Body(doc) => match parse_answer(doc) {
                    Err(e) => {
                        warn!("acoustid answered a lookup Octo could not read: {e}");
                        (Some(CodeMeans::Busy(BusyKind::Outage)), None, None, None)
                    }
                    Ok(Ok(answer)) => (
                        None,
                        None,
                        Some(answer),
                        parse_lookup(doc).ok().filter(|lookup| lookup.is_ok),
                    ),
                    Ok(Err(error)) => {
                        let means = code_means(error.code, user.is_some());
                        log_error(&error, means);
                        (Some(means), error.code, None, None)
                    }
                },
            };
            let end = self.keys.record(lane, &key, user.as_ref(), means);
            finish(turn, end);
            self.keys.note();
            match means {
                None => {
                    let answer = answer.unwrap_or_default();
                    return (Some(AcoustIdOutcome::Answered(answer)), read);
                }
                Some(CodeMeans::Busy(_) | CodeMeans::NoVerdict) => {
                    return (Some(AcoustIdOutcome::Busy), None);
                }
                Some(CodeMeans::Unreadable) => {
                    return (Some(AcoustIdOutcome::Unreadable { code }), None);
                }
                Some(CodeMeans::NeedsUserKey) => return (Some(AcoustIdOutcome::Off), None),
                Some(CodeMeans::RejectedKey | CodeMeans::RejectedUserKey) => {}
            }
        }
        // Every try ended on a refused key: no verdict on the file, and AcoustID is not off.
        (Some(AcoustIdOutcome::Busy), None)
    }

    /// Whether a call of `class` would find its pace backed off now, on the lane its key takes.
    pub fn backing_off(&self, class: LookupClass) -> bool {
        self.keys
            .key_for(class)
            .is_some_and(|(_, lane)| self.http.limiter().backing_off(lane, class))
    }

    /// Ask AcoustID what this fingerprint is, with the application key `api_key` and the user key
    /// that goes with it. Returns None on any transport or parse failure, or when the call must
    /// not be sent (a user key needed and none usable), which the caller reads as "no verdict" and
    /// keeps the file; an answer that is not `ok` comes back as such. The call takes the key's lane
    /// at the current work's class ([`AcoustIdRateLimiter::with_class`]); a key AcoustID rejects
    /// is set aside, so the next call takes the next key.
    pub async fn lookup(
        &self,
        api_key: &str,
        fingerprint: &str,
        duration_seconds: i32,
        timeout_seconds: i32,
    ) -> Option<AcoustIdLookup> {
        let lane = self.keys.lane_of(api_key);
        let Some(turn) = self
            .http
            .limiter()
            .permit(lane, AcoustIdRateLimiter::class_now(), true)
            .await
        else {
            // The sweep yielding to a download, not AcoustID failing.
            if AcoustIdRateLimiter::in_background_now() {
                debug!("acoustid background lookup deferred");
            } else {
                warn!("acoustid rate limiter rejected a lookup");
            }
            return None;
        };
        let Some(user) = self.keys.choose(api_key) else {
            debug!("acoustid needs a user key or is off, so the lookup was not sent");
            drop(turn);
            self.keys.note();
            return None;
        };
        // POST rather than GET: a Chromaprint fingerprint is kilobytes of base64 and would
        // blow past URL length limits.
        let body = encode_form(&build_lookup_form(
            api_key,
            user.as_ref().map(Chosen::key),
            fingerprint,
            duration_seconds,
        ));
        let answer = self.post_within(&turn, "v2/lookup", body, timeout_seconds).await;
        let (means, lookup) = match answer {
            Err(e) => {
                warn!("acoustid lookup failed: {e}");
                (Some(CodeMeans::Busy(BusyKind::Outage)), None)
            }
            Ok(answer)
                if answer.status == StatusCode::TOO_MANY_REQUESTS || answer.status.is_server_error() =>
            {
                warn!("acoustid lookup answered {}", answer.status.as_u16());
                (Some(CodeMeans::Busy(busy_kind(answer.status))), None)
            }
            // Every other status's body is read: AcoustID answers its error codes with a 400.
            Ok(answer) => {
                match read_lookup(&answer.body) {
                    // Warning, not Debug. A parse failure here reads downstream as "accept every
                    // file", so a silent degradation to a no-op is the worst outcome this feature
                    // can have and must be visible in the log.
                    Err(e) => {
                        warn!("acoustid lookup failed: {e}");
                        (Some(CodeMeans::Busy(BusyKind::Outage)), None)
                    }
                    Ok((None, lookup)) => (None, Some(lookup)),
                    Ok((Some(code), lookup)) => {
                        let means = code_means(code, user.is_some());
                        if means == CodeMeans::NoVerdict {
                            log_no_verdict(code, lookup.error.as_deref().unwrap_or(""));
                        }
                        (Some(means), Some(lookup))
                    }
                }
            }
        };
        let end = self.keys.record(lane, api_key, user.as_ref(), means);
        finish(turn, end);
        self.keys.note();
        lookup
    }

    /// AcoustID's ids for the sound of one MusicBrainz recording: every fingerprint someone tied
    /// to it. Empty when nobody did; None on any transport or parse failure, an error answer, or
    /// when the call must not be sent.
    pub async fn tracks_of_recording(
        &self,
        api_key: &str,
        recording_id: &str,
        timeout_seconds: i32,
    ) -> Option<Vec<String>> {
        if dotnet::is_blank(recording_id) {
            return None;
        }
        let lane = self.keys.lane_of(api_key);
        let Some(turn) = self
            .http
            .limiter()
            .permit(lane, AcoustIdRateLimiter::class_now(), true)
            .await
        else {
            debug!("acoustid could not list the sound of recording {recording_id}: no turn was free");
            return None;
        };
        let Some(user) = self.keys.choose(api_key) else {
            drop(turn);
            self.keys.note();
            return None;
        };
        let body = encode_form(&build_list_by_mbid_form(
            api_key,
            user.as_ref().map(Chosen::key),
            recording_id,
        ));
        let answer = self
            .post_within(&turn, "v2/track/list_by_mbid", body, timeout_seconds)
            .await;
        let (means, tracks) = match Reply::of(answer) {
            Reply::Busy(kind) => {
                debug!("acoustid could not list the sound of recording {recording_id}: busy");
                (Some(CodeMeans::Busy(kind)), None)
            }
            Reply::Body(doc) => match error_code(&doc) {
                Some(code) => {
                    let means = code_means(code, user.is_some());
                    if means == CodeMeans::NoVerdict {
                        log_no_verdict(code, error_text(&doc));
                    }
                    (Some(means), None)
                }
                None => (
                    None,
                    doc.get("tracks").and_then(Value::as_array).map(|tracks| {
                        tracks
                            .iter()
                            .filter_map(|track| track.get("id").and_then(Value::as_str))
                            .map(str::to_string)
                            .collect::<Vec<_>>()
                    }),
                ),
            },
        };
        let end = self.keys.record(lane, api_key, user.as_ref(), means);
        finish(turn, end);
        self.keys.note();
        tracks
    }

    /// The application key and lane a submission goes with now: the bulk lane's (the owner's own,
    /// else Octo's at its lowest place), when a user key goes with it. None when AcoustID is off or
    /// either key is missing.
    pub fn submit_keys(&self) -> Option<(String, KeyLane)> {
        let (key, lane) = self.keys.app_key_for(LookupClass::Bulk)?;
        self.keys.user_key_for(&key).map(|_| (key, lane))
    }

    /// Send confirmed fingerprints back to AcoustID (#47). Each carries a MusicBrainz recording a
    /// person vouched for by keeping the track; nothing is ever sent on Octo's own judgment. Sent
    /// with [`Self::submit_keys`]' application key and the user key that goes with it, chosen once
    /// the turn is granted. On Octo's lane the turn is taken only when it is free at once
    /// ([`SubmitEnd::NoTurn`] otherwise). A user key AcoustID refuses (code 6) is marked as a
    /// lookup's is.
    pub async fn submit(&self, items: &[AcoustIdSubmission], timeout_seconds: i32) -> SubmitEnd {
        if items.is_empty() {
            return SubmitEnd::Accepted;
        }
        let Some((app_key, lane)) = self.submit_keys() else {
            debug!("acoustid submissions wait for a user key");
            return SubmitEnd::Refused;
        };
        let wait = lane == KeyLane::User;
        let Some(turn) = self.http.limiter().permit(lane, LookupClass::Bulk, wait).await else {
            return SubmitEnd::NoTurn;
        };
        let Some(Some(user)) = self.keys.choose(&app_key) else {
            drop(turn);
            return SubmitEnd::Refused;
        };
        let body = encode_form(&build_submit_form(&app_key, user.key(), items));
        let reply = Reply::of(self.post_within(&turn, "v2/submit", body, timeout_seconds).await);
        let (means, accepted) = match &reply {
            Reply::Busy(kind) => {
                warn!("acoustid did not take the submission: busy");
                (Some(CodeMeans::Busy(*kind)), false)
            }
            Reply::Body(doc) => match error_code(doc) {
                None => (None, true),
                Some(code) => {
                    let message = error_message_or(doc, None).ok().flatten();
                    warn!(
                        "acoustid refused the submission: {}",
                        message.as_deref().unwrap_or("(null)")
                    );
                    (Some(code_means(code, true)), false)
                }
            },
        };
        let end = self.keys.record(lane, &app_key, Some(&user), means);
        finish(turn, end);
        self.keys.note();
        if accepted {
            SubmitEnd::Accepted
        } else {
            SubmitEnd::Refused
        }
    }

    /// The dashboard's view of the AcoustID account. Never the key.
    pub fn link_view(&self) -> LinkView {
        let keys = &self.keys;
        let settings = keys.settings.current();
        let soulseek = &settings.soulseek;
        let off = soulseek.acoust_id_off();
        let state = keys.link.state();
        let heart = keys.app_key_for(LookupClass::Heart);
        let heart_fp = heart.as_ref().map(|(key, _)| fingerprint(key));
        let own = soulseek.acoust_id_user_key();
        let has_app_key = own.is_some() || keys.built_in.is_some();
        let pasted_set = soulseek.acoust_id_pasted_user_key().is_some();
        view(&ViewInputs {
            off,
            has_app_key,
            app_keys_refused: !off && has_app_key && heart.is_none(),
            pasted_set,
            pasted_refused: keys.pasted_refused(),
            state: &state,
            code_ran_out: keys.link.code_ran_out(),
            heart_app_fp: heart_fp.as_deref(),
            linked_refused: keys.linked_refused(),
            needs_user_key: keys.needs_user_key(),
            own_app_key_set: own.is_some(),
            can_connect: heart.is_some(),
            now_utc: keys.link.now_utc(),
            required_from: lookup_user_required_from(),
            saved: keys.link.saved(),
        })
    }

    /// Asks AcoustID for a user key the person approves on acoustid.org, through the application
    /// key a heart's lookup uses (whatever any user-key flag says). A waiting link whose code still
    /// works, or a connected one, for that key is answered as it is, with nothing sent. `return_url`
    /// is the dashboard's address, sent only when AcoustID takes it.
    pub async fn connect(&self, return_url: Option<&str>) -> Result<LinkView, ConnectError> {
        let _one = self.connecting.lock().await;
        let refused = |later, message| Err(ConnectError { later, message });
        if self.keys.settings.current().soulseek.acoust_id_off() {
            return refused(false, CONNECT_OFF);
        }
        let Some((app_key, lane)) = self.keys.app_key_for(LookupClass::Heart) else {
            return refused(false, CONNECT_NO_APP_KEY);
        };
        let app = fingerprint(&app_key);
        let state = self.keys.link.state();
        let joined = match &state {
            LinkState::Pending { app: linked, .. } => *linked == app && !self.keys.link.code_ran_out(),
            LinkState::Approved { app: linked, .. } => *linked == app,
            _ => false,
        };
        if joined {
            return Ok(self.link_view());
        }
        let return_url = return_url.and_then(shape_return_url);
        let mut fields = Some((device_name(return_url.as_deref()), return_url));
        loop {
            let Some(turn) = self.http.limiter().permit(lane, LookupClass::Person, true).await else {
                return refused(true, CONNECT_BUSY);
            };
            let (device, url) = match &fields {
                Some((device, url)) => (Some(device.as_str()), url.as_deref()),
                None => (None, None),
            };
            let reply = self
                .link_calls
                .request_link(&turn, build_request_link_form(&app_key, device, url))
                .await;
            // A link call never moves the lane's pace.
            drop(turn);
            if let Some(new) = reply.doc.as_ref().and_then(new_link) {
                self.keys.link.begin(new, &app, device.map(str::to_string));
                self.keys.note();
                return Ok(self.link_view());
            }
            let code = reply.doc.as_ref().and_then(error_code).flatten();
            let message = reply.doc.as_ref().map(error_text).unwrap_or("");
            match (reply.status, code) {
                (_, Some(20)) if fields.is_some() => {
                    warn!("acoustid refused this server's address or name for the link; asking without them");
                    fields = None;
                }
                (_, Some(4 | 12 | 16 | 17)) => return refused(false, CONNECT_KEY_REFUSED),
                (Some(429), _) | (_, Some(14)) => {
                    return refused(
                        true,
                        if message.contains("link requests") {
                            CONNECT_TOO_MANY
                        } else {
                            CONNECT_BUSY
                        },
                    );
                }
                _ => {
                    warn!(
                        "acoustid did not start a link: {:?} {code:?} {message}",
                        reply.status
                    );
                    return refused(true, CONNECT_NO_ANSWER);
                }
            }
        }
    }

    /// A waiting link back to idle. Nothing in any other state.
    pub async fn cancel_link(&self) -> LinkView {
        let _one = self.connecting.lock().await;
        if self.keys.link.cancel() {
            self.keys.note();
        }
        self.link_view()
    }

    /// A connected link back to idle; the person removes it at acoustid.org/my-keys. Nothing in
    /// any other state.
    pub async fn disconnect_link(&self) -> LinkView {
        let _one = self.connecting.lock().await;
        if self.keys.link.disconnect() {
            self.keys.note();
        }
        self.link_view()
    }

    /// An ended link back to idle. Nothing in any other state.
    pub async fn clear_link(&self) -> LinkView {
        let _one = self.connecting.lock().await;
        if self.keys.link.clear() {
            self.keys.note();
        }
        self.link_view()
    }

    /// One `link_status` about the link's key, with the application key it was asked for, holding
    /// a turn that changes no pace. None when nothing was asked or AcoustID gave no state it lists.
    async fn ask_status(&self, key: &str, app: &str) -> Result<Option<StatusWord>, NoTurn> {
        let Some((app_key, lane)) = self.keys.app_key_matching(app) else {
            return Ok(None);
        };
        let Some(turn) = self.http.limiter().permit(lane, LookupClass::Person, true).await else {
            return Err(NoTurn);
        };
        let reply = self
            .link_calls
            .link_status(&turn, build_link_status_form(&app_key, key))
            .await;
        drop(turn);
        Ok(reply.doc.as_ref().and_then(status_word))
    }

    /// Asks about a waiting link once, and applies the answer.
    async fn poll_once(&self) -> Result<(), NoTurn> {
        let LinkState::Pending { key, app, .. } = self.keys.link.state() else {
            return Ok(());
        };
        if let Some(word) = self.ask_status(&key, &app).await? {
            let asked = Asked {
                key,
                kind: LinkKind::Pending,
            };
            if self.keys.link.apply(&asked, word) {
                self.keys.note();
            }
        }
        Ok(())
    }

    /// Checks the connected key once after AcoustID refused it: a word that ends the link ends it;
    /// approved, pending or no answer leave it set aside until its retry time.
    async fn check_once(&self) -> Result<(), NoTurn> {
        let LinkState::Approved { key, app, .. } = self.keys.link.state() else {
            return Ok(());
        };
        if let Some(word @ StatusWord::Ended(_)) = self.ask_status(&key, &app).await? {
            let asked = Asked {
                key,
                kind: LinkKind::Approved,
            };
            if self.keys.link.apply(&asked, word) {
                self.keys.note();
            }
        }
        Ok(())
    }

    /// One keyless lookup by AcoustID's example track on a heart's application key: `ok` records
    /// that keyless lookups are answered, code 21 that they are not; anything else changes nothing.
    async fn probe_once(&self) -> Result<(), NoTurn> {
        let Some((app_key, lane)) = self.keys.app_key_for(LookupClass::Heart) else {
            return Ok(());
        };
        let Some(turn) = self.http.limiter().permit(lane, LookupClass::Person, true).await else {
            return Err(NoTurn);
        };
        let reply = self
            .link_calls
            .probe(&turn, build_track_lookup_form(&app_key, None, PROBE_TRACK_ID))
            .await;
        drop(turn);
        let state = match reply.doc.as_ref().map(error_code) {
            Some(None) => KeylessState::Exempt,
            Some(Some(Some(21))) => KeylessState::Needed,
            _ => return Ok(()),
        };
        if self.keys.link.set_keyless(&fingerprint(&app_key), state) {
            info!(
                "acoustid {} lookups with no user key",
                match state {
                    KeylessState::Exempt => "answers",
                    KeylessState::Needed => "does not answer",
                }
            );
        }
        self.keys.note();
        Ok(())
    }

    /// The account link's worker: asks about a waiting link every 5 s while its code works, then
    /// from a minute doubling to ten until AcoustID gives its word; checks the connected key once
    /// each time AcoustID refuses it; tells the listeners when a refused connected key's retry time
    /// comes; and while lookups need a user key tries a keyless lookup once at start and then every
    /// day. At the moment lookups need a user key it tells the listeners and asks at once. While
    /// AcoustID is off it asks nothing. Every call holds a turn that changes no pace.
    pub async fn run_link_poller(self: Arc<Self>, stopping: CancellationToken) -> anyhow::Result<()> {
        let mut generation = self.keys.link.subscribe();
        let mut settings = self.keys.settings.subscribe();
        let mut polled: Option<String> = None;
        let mut poll_due: Option<Instant> = None;
        let mut late: Option<Duration> = None;
        let mut check_due: Option<Instant> = None;
        let mut probe_due = self.keys.needs_user_key().then(Instant::now);
        let mut noted_retry: Option<Instant> = None;
        let mut date_passed = self.keys.link.now_utc() >= lookup_user_required_from();
        loop {
            let now = Instant::now();
            // A new waiting link is asked about from its own start.
            match self.keys.link.state() {
                LinkState::Pending { key, .. } => {
                    if polled.as_deref() != Some(key.as_str()) {
                        polled = Some(key);
                        late = None;
                        poll_due = Some(if self.keys.link.code_ran_out() {
                            now
                        } else {
                            now + POLL_EVERY
                        });
                    }
                }
                _ => {
                    polled = None;
                    poll_due = None;
                }
            }
            if self.keys.link.state().kind() != LinkKind::Approved {
                check_due = None;
            }
            // The moment lookups need a user key turns AcoustID off by itself on a server with none
            // in use: the listeners hear it then, and AcoustID is asked at once whether keyless
            // lookups are still answered, as at start.
            let date_due = if date_passed {
                None
            } else {
                let left = (lookup_user_required_from() - self.keys.link.now_utc())
                    .to_std()
                    .unwrap_or(Duration::ZERO);
                if left.is_zero() {
                    date_passed = true;
                    self.keys.note();
                    if self.keys.needs_user_key() {
                        probe_due = Some(now);
                    }
                    continue;
                }
                Some(now + left)
            };
            if self.keys.needs_user_key() {
                probe_due.get_or_insert(now + PROBE_EVERY);
            } else {
                probe_due = None;
            }
            let retry_due = self
                .keys
                .refused_linked
                .lock()
                .map(|refused| refused.retry_at)
                .filter(|at| noted_retry != Some(*at));
            if let Some(at) = retry_due.filter(|at| *at <= now) {
                noted_retry = Some(at);
                self.keys.note();
                continue;
            }
            let off = self.keys.settings.current().soulseek.acoust_id_off();
            if !off {
                if poll_due.is_some_and(|due| due <= now) {
                    poll_due = Some(match self.poll_once().await {
                        Err(NoTurn) => now + POLL_EVERY,
                        Ok(()) if !self.keys.link.code_ran_out() => Instant::now() + POLL_EVERY,
                        Ok(()) => {
                            let wait = late_poll_after(late);
                            late = Some(wait);
                            Instant::now() + wait
                        }
                    });
                    continue;
                }
                if check_due.is_some_and(|due| due <= now) {
                    check_due = match self.check_once().await {
                        Err(NoTurn) => Some(Instant::now() + NO_TURN_RETRY),
                        Ok(()) => None,
                    };
                    continue;
                }
                if probe_due.is_some_and(|due| due <= now) {
                    probe_due = Some(match self.probe_once().await {
                        Err(NoTurn) => Instant::now() + NO_TURN_RETRY,
                        Ok(()) => Instant::now() + PROBE_EVERY,
                    });
                    continue;
                }
            }
            let calls = if off {
                None
            } else {
                [poll_due, check_due, probe_due].into_iter().flatten().min()
            };
            let due = [calls, retry_due, date_due].into_iter().flatten().min();
            #[allow(clippy::disallowed_methods, reason = "a settings or lookup broadcast")]
            {
                tokio::select! {
                    _ = stopping.cancelled() => return Ok(()),
                    Ok(()) = generation.changed() => {}
                    Ok(()) = settings.changed() => {}
                    _ = self.keys.check.notified() => {
                        if self.keys.link.state().kind() == LinkKind::Approved {
                            check_due = Some(Instant::now());
                        }
                    }
                    _ = sleep_until_some(due) => {}
                }
            }
        }
    }
}

/// A link call found no free turn on its lane.
struct NoTurn;

/// Sleeps until `due`; never wakes when there is none.
async fn sleep_until_some(due: Option<Instant>) {
    match due {
        Some(due) => tokio::time::sleep_until(due).await,
        None => std::future::pending().await,
    }
}

/// A lookup's body: its error code when its status is not `ok`, and the shipped reading of it.
fn read_lookup(body: &[u8]) -> anyhow::Result<(Option<Option<i64>>, AcoustIdLookup)> {
    let doc = parse_json(body)?;
    let lookup = parse_lookup(&doc)?;
    Ok((error_code(&doc), lookup))
}

/// The busy kind of a 429 or a 5xx.
fn busy_kind(status: StatusCode) -> BusyKind {
    if status == StatusCode::TOO_MANY_REQUESTS {
        BusyKind::Overload
    } else {
        BusyKind::Outage
    }
}

fn key_name(lane: KeyLane) -> &'static str {
    match lane {
        KeyLane::User => "the AcoustID application key in Settings",
        KeyLane::BuiltIn => "Octo's own AcoustID application key",
    }
}

/// Logs an error answer by what it means: a fingerprint AcoustID cannot check quietly, a code that
/// says nothing of the file loudly, with its code.
fn log_error(error: &AnswerError, means: CodeMeans) {
    let message = error.message.as_deref().unwrap_or("");
    match (means, error.code) {
        (CodeMeans::Unreadable, Some(code)) => {
            debug!("acoustid could not check this fingerprint (code {code}): {message}")
        }
        (CodeMeans::NoVerdict, code) => log_no_verdict(code, message),
        _ => {}
    }
}

/// An error code that says nothing of the file: a request Octo got wrong, or a code AcoustID
/// added. Logged with its code, never read as a verdict.
fn log_no_verdict(code: Option<i64>, message: &str) {
    match code {
        Some(code) => warn!("acoustid answered error code {code}, which says nothing of the file: {message}"),
        None => warn!("acoustid answered an error with no code, which says nothing of the file: {message}"),
    }
}

#[cfg(test)]
mod tests {
    use octo_core::settings::AppSettings;
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    async fn client(server: &MockServer) -> AcoustIdClient {
        let base = url::Url::parse(&format!("{}/", server.uri())).expect("parses");
        let handler = AcoustIdRateLimitHandler::with_base_url(Arc::new(AcoustIdRateLimiter::new()), base);
        AcoustIdClient::new(
            Arc::new(handler),
            Arc::new(SettingsStore::for_tests(AppSettings::default())),
        )
    }

    /// The lookup posts the form AcoustID reads, with the meta fields space separated (a '+'
    /// on the wire), and reads the gzipped answer the `compress` field asks for.
    #[tokio::test]
    async fn lookup_posts_the_form_and_reads_a_gzipped_answer() {
        use std::io::Write;
        let server = MockServer::builder().start().await;
        let json = r#"{"status":"ok","results":[{"id":"x","score":0.9,"recordings":[{"id":"r1","title":"Song","artists":[{"name":"A"}]}]}]}"#;
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(json.as_bytes()).expect("compresses");
        let compressed = gz.finish().expect("compresses");
        Mock::given(method("POST"))
            .and(path("/v2/lookup"))
            .and(body_string_contains(
                "meta=recordings+releasegroups+releases+tracks+compress+isrcs+sources",
            ))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-encoding", "gzip")
                    .set_body_bytes(compressed),
            )
            .mount(&server)
            .await;

        let lookup = client(&server)
            .await
            .lookup("key", "AQAD", 200, 10)
            .await
            .expect("answered");

        assert!(lookup.is_ok);
        assert_eq!(lookup.results[0].recordings[0].title, "Song");
        let request = &server.received_requests().await.expect("recorded")[0];
        let body = String::from_utf8_lossy(&request.body);
        assert_eq!(
            body,
            "client=key&format=json&duration=200&fingerprint=AQAD&meta=recordings+releasegroups+releases+tracks+compress+isrcs+sources"
        );
        assert_eq!(
            request.headers.get("content-type").and_then(|v| v.to_str().ok()),
            Some("application/x-www-form-urlencoded")
        );
        assert!(
            request
                .headers
                .get("accept-encoding")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.contains("gzip"))
        );
    }

    #[tokio::test]
    async fn a_refusal_or_an_unreadable_answer_is_no_verdict() {
        let server = MockServer::start().await;
        Mock::given(path("/v2/lookup"))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(path("/v2/lookup"))
            .respond_with(ResponseTemplate::new(200).set_body_string("not json"))
            .mount(&server)
            .await;
        let client = client(&server).await;

        assert!(client.lookup("key", "AQAD", 200, 10).await.is_none());
        assert!(client.lookup("key", "AQAD", 200, 10).await.is_none());
    }

    /// A submission's acceptance is read from the body's status.
    #[tokio::test]
    async fn submit_reads_ok_from_the_body_not_the_status() {
        let server = MockServer::start().await;
        Mock::given(path("/v2/submit"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"status":"ok"}"#))
            .mount(&server)
            .await;
        let base = url::Url::parse(&format!("{}/", server.uri())).expect("parses");
        let handler = AcoustIdRateLimitHandler::with_base_url(Arc::new(AcoustIdRateLimiter::new()), base);
        let mut settings = AppSettings::default();
        settings.soulseek.acoust_id_api_key = "key".into();
        settings.soulseek.acoust_id_user_api_key = "good".into();
        let client = AcoustIdClient::new(Arc::new(handler), Arc::new(SettingsStore::for_tests(settings)));
        let items = [AcoustIdSubmission {
            fingerprint: "AQAD".into(),
            duration_seconds: 200,
            recording_id: "mbid".into(),
            file_format: None,
        }];

        assert_eq!(client.submit(&items, 10).await, SubmitEnd::Accepted);
        assert_eq!(client.submit(&[], 10).await, SubmitEnd::Accepted);
    }
}

#[cfg(test)]
#[path = "acoust_id_client_tests.rs"]
mod answer_tests;
