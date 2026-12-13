//! The AcoustID account link: the user key a person approves for this server on acoustid.org, the
//! state it is in, the private file it is saved in, the record of whether lookups need a user key,
//! and the view the dashboard reads. No network: the client asks AcoustID and applies each answer
//! here.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use tokio::time::Instant;
use tracing::warn;

use crate::services::state_file;

/// What the time is, in UTC. Tests set it; Octo reads the system clock.
pub type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// The system clock. Under test a fixed day before the date lookups need a user key, so no test's
/// lookups depend on the day the suite runs.
pub fn system_clock() -> Clock {
    #[cfg(test)]
    {
        Arc::new(|| {
            DateTime::parse_from_rfc3339("2026-12-01T00:00:00Z")
                .expect("a fixed test day")
                .with_timezone(&Utc)
        })
    }
    #[cfg(not(test))]
    {
        Arc::new(Utc::now)
    }
}

/// How long a link code works: AcoustID's own code life.
pub const CODE_LIFE: Duration = Duration::from_secs(15 * 60);
/// How often a waiting link is asked about while its code works.
pub const POLL_EVERY: Duration = Duration::from_secs(5);
/// After the code's time, the first wait between two questions, doubling up to the second.
pub const LATE_POLL_FIRST: Duration = Duration::from_secs(60);
pub const LATE_POLL_MOST: Duration = Duration::from_secs(600);
/// How long a connected key AcoustID refused is set aside, doubling up to the second.
pub const LINKED_RETRY_FIRST: Duration = Duration::from_secs(600);
pub const LINKED_RETRY_MOST: Duration = Duration::from_secs(6 * 3600);
/// The most characters AcoustID takes for a device name and for a return address.
pub const DEVICE_MOST: usize = 100;
pub const RETURN_URL_MOST: usize = 2000;
/// Where a person enters a link code, when AcoustID's answer names no page of its own.
pub const LINK_PAGE: &str = "https://acoustid.org/link";

/// A key's fingerprint: enough to tell keys apart, never the key.
pub fn fingerprint(key: &str) -> String {
    let digest = Sha256::digest(key.trim().as_bytes());
    digest.iter().take(8).map(|byte| format!("{byte:02x}")).collect()
}

/// How a link ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EndedHow {
    Declined,
    Expired,
    Revoked,
    Unknown,
}

impl EndedHow {
    pub fn name(self) -> &'static str {
        match self {
            Self::Declined => "declined",
            Self::Expired => "expired",
            Self::Revoked => "revoked",
            Self::Unknown => "unknown",
        }
    }
}

/// The link to the person's AcoustID account. `app` is the fingerprint of the application key the
/// link was asked for: the key works only with that application.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub enum LinkState {
    Idle,
    #[serde(rename_all = "camelCase")]
    Pending {
        key: String,
        app: String,
        code: String,
        url: String,
        expires_utc: DateTime<Utc>,
        device: Option<String>,
        requested_utc: DateTime<Utc>,
    },
    #[serde(rename_all = "camelCase")]
    Approved {
        key: String,
        app: String,
        device: Option<String>,
        approved_utc: DateTime<Utc>,
    },
    #[serde(rename_all = "camelCase")]
    Ended {
        how: EndedHow,
        was_approved: bool,
        at_utc: DateTime<Utc>,
    },
}

/// Which state a link is in, without its fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkKind {
    Idle,
    Pending,
    Approved,
    Ended,
}

impl LinkState {
    pub fn kind(&self) -> LinkKind {
        match self {
            Self::Idle => LinkKind::Idle,
            Self::Pending { .. } => LinkKind::Pending,
            Self::Approved { .. } => LinkKind::Approved,
            Self::Ended { .. } => LinkKind::Ended,
        }
    }

    /// The user key, while there is one.
    pub fn key(&self) -> Option<&str> {
        match self {
            Self::Pending { key, .. } | Self::Approved { key, .. } => Some(key),
            _ => None,
        }
    }

    /// The fingerprint of the application key the link was asked for, while it holds a key.
    pub fn app(&self) -> Option<&str> {
        match self {
            Self::Pending { app, .. } | Self::Approved { app, .. } => Some(app),
            _ => None,
        }
    }
}

/// Never the key.
impl fmt::Debug for LinkState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Idle => f.write_str("Idle"),
            Self::Pending {
                app,
                code,
                expires_utc,
                device,
                requested_utc,
                ..
            } => f
                .debug_struct("Pending")
                .field("app", app)
                .field("code", code)
                .field("expires_utc", expires_utc)
                .field("device", device)
                .field("requested_utc", requested_utc)
                .finish_non_exhaustive(),
            Self::Approved {
                app,
                device,
                approved_utc,
                ..
            } => f
                .debug_struct("Approved")
                .field("app", app)
                .field("device", device)
                .field("approved_utc", approved_utc)
                .finish_non_exhaustive(),
            Self::Ended {
                how,
                was_approved,
                at_utc,
            } => f
                .debug_struct("Ended")
                .field("how", how)
                .field("was_approved", was_approved)
                .field("at_utc", at_utc)
                .finish(),
        }
    }
}

/// What AcoustID said of whether lookups made with an application key and no user key are
/// answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum KeylessState {
    /// AcoustID answered such a lookup with code 21.
    Needed,
    /// AcoustID answered such a lookup.
    Exempt,
}

/// The record of whether keyless lookups are answered, for the application key whose fingerprint
/// is `app_fp`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Keyless {
    pub app_fp: String,
    pub state: KeylessState,
    pub at_utc: DateTime<Utc>,
}

/// A word AcoustID gives for a user key's state (`link_status`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusWord {
    Pending,
    Approved,
    Ended(EndedHow),
}

/// The state word of a `link_status` answer; None for an error or a word AcoustID does not list.
pub fn status_word(doc: &Value) -> Option<StatusWord> {
    let state = doc.get("key")?.get("state")?.as_str()?;
    Some(match state.to_ascii_lowercase().as_str() {
        "pending" => StatusWord::Pending,
        "approved" => StatusWord::Approved,
        "declined" => StatusWord::Ended(EndedHow::Declined),
        "expired" => StatusWord::Ended(EndedHow::Expired),
        "revoked" => StatusWord::Ended(EndedHow::Revoked),
        "unknown" => StatusWord::Ended(EndedHow::Unknown),
        _ => return None,
    })
}

/// A new link `request_link` answered with.
#[derive(Clone, PartialEq, Eq)]
pub struct NewLink {
    pub key: String,
    pub code: String,
    pub url: String,
    pub expires_utc: DateTime<Utc>,
}

/// The new link in a `request_link` answer: a key and a code that are not empty and a time the code
/// works until; None otherwise.
pub fn new_link(doc: &Value) -> Option<NewLink> {
    let user = doc.get("user")?;
    let link = user.get("link")?;
    let text = |value: Option<&Value>| {
        value
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
    };
    let expires = DateTime::parse_from_rfc3339(link.get("expires")?.as_str()?.trim()).ok()?;
    Some(NewLink {
        key: text(user.get("apikey"))?,
        code: text(link.get("code"))?,
        url: text(link.get("url")).unwrap_or_default(),
        expires_utc: expires.with_timezone(&Utc),
    })
}

/// The address AcoustID sends the person back to once they answer: kept only when it is http or
/// https, printable ASCII, has no backslash and no `@` before its host, and fits AcoustID's limit.
pub fn shape_return_url(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty()
        || raw.len() > RETURN_URL_MOST
        || !raw.bytes().all(|byte| (0x20..0x7f).contains(&byte))
        || raw.contains('\\')
    {
        return None;
    }
    let url = url::Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https") || url.host().is_none() {
        return None;
    }
    let after_scheme = raw.split_once("://")?.1;
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    (!authority.contains('@')).then(|| raw.to_string())
}

/// The name the person sees for this server on acoustid.org: "Octo at" its address's host and port,
/// "Octo" for a loopback address or none, with no control or format characters, at most 100
/// characters.
pub fn device_name(return_url: Option<&str>) -> String {
    let host = return_url
        .and_then(|raw| url::Url::parse(raw).ok())
        .and_then(|url| {
            let loopback = match url.host()? {
                url::Host::Domain(name) => name.eq_ignore_ascii_case("localhost"),
                url::Host::Ipv4(ip) => ip.is_loopback(),
                url::Host::Ipv6(ip) => ip.is_loopback(),
            };
            let host = url.host_str()?.to_string();
            (!loopback).then(|| match url.port() {
                Some(port) => format!("{host}:{port}"),
                None => host,
            })
        });
    let name = match host {
        Some(host) => format!("Octo at {host}"),
        None => "Octo".to_string(),
    };
    name.chars()
        .filter(|c| !c.is_control() && !is_format_char(*c))
        .take(DEVICE_MOST)
        .collect()
}

/// Unicode's format characters (category Cf).
fn is_format_char(c: char) -> bool {
    matches!(
        c as u32,
        0xAD | 0x600..=0x605
            | 0x61C
            | 0x6DD
            | 0x70F
            | 0x890..=0x891
            | 0x8E2
            | 0x180E
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x2064
            | 0x2066..=0x206F
            | 0xFEFF
            | 0xFFF9..=0xFFFB
            | 0x110BD
            | 0x110CD
            | 0x13430..=0x1343F
            | 0x1BCA0..=0x1BCA3
            | 0x1D173..=0x1D17A
            | 0xE0001
            | 0xE0020..=0xE007F
    )
}

/// The wait before the next question about a waiting link once its code's time has passed.
pub fn late_poll_after(previous: Option<Duration>) -> Duration {
    previous.map_or(LATE_POLL_FIRST, |wait| (wait * 2).min(LATE_POLL_MOST))
}

/// How long a connected key AcoustID refused is set aside next.
pub fn linked_retry_after(previous: Option<Duration>) -> Duration {
    previous.map_or(LINKED_RETRY_FIRST, |wait| (wait * 2).min(LINKED_RETRY_MOST))
}

/// How long a waiting link's code still works, read from Octo's own clock: the code life from when
/// it was asked for, never more than the code life and never less than nothing.
pub fn code_time_left(requested_utc: DateTime<Utc>, now_utc: DateTime<Utc>) -> Duration {
    let life = chrono::Duration::from_std(CODE_LIFE).expect("fifteen minutes");
    (requested_utc + life - now_utc)
        .to_std()
        .unwrap_or(Duration::ZERO)
        .min(CODE_LIFE)
}

/// What a link answer was asked about: the key the call carried, in the state it was asked in. An
/// answer applies only while the link still holds that key in that state.
#[derive(Clone)]
pub struct Asked {
    pub key: String,
    pub kind: LinkKind,
}

/// The file's form.
#[derive(Serialize, Deserialize, Default)]
struct Saved {
    #[serde(default)]
    link: Option<LinkState>,
    #[serde(default)]
    keyless: Option<Keyless>,
}

struct Inner {
    state: LinkState,
    /// When a waiting link's code stops working, by Octo's own clock.
    deadline: Option<Instant>,
    keyless: Option<Keyless>,
}

/// The link and the keyless record, behind one lock read synchronously, saved to a file only its
/// owner can read. A change is made under the lock; the save takes the save lock first and then a
/// copy under the state lock, so an older copy is never written last.
pub struct AcoustIdLink {
    inner: Mutex<Inner>,
    saving: Mutex<()>,
    path: Mutex<Option<PathBuf>>,
    /// The file could not be read for a reason other than its contents, so it is never written over.
    unwritable: AtomicBool,
    saved: AtomicBool,
    generation: watch::Sender<u64>,
    clock: Clock,
}

impl AcoustIdLink {
    /// An idle link kept in memory.
    pub fn new(clock: Clock) -> Self {
        Self {
            inner: Mutex::new(Inner {
                state: LinkState::Idle,
                deadline: None,
                keyless: None,
            }),
            saving: Mutex::new(()),
            path: Mutex::new(None),
            unwritable: AtomicBool::new(false),
            saved: AtomicBool::new(true),
            #[allow(clippy::disallowed_methods, reason = "a settings or lookup broadcast")]
            generation: watch::channel(0).0,
            clock,
        }
    }

    /// Reads the link from `path` and saves every later change there. A file that does not parse is
    /// an idle link; one that cannot be read for another reason leaves the link in memory, never
    /// written over.
    pub fn load(&self, path: PathBuf) {
        let saved = match state_file::read_text(&path) {
            Ok(None) => Saved::default(),
            Ok(Some(text)) => serde_json::from_str::<Saved>(&text).unwrap_or_else(|e| {
                warn!(error = %e, "The AcoustID link file could not be read, so it starts empty");
                Saved::default()
            }),
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                warn!(error = %e, "The AcoustID link file could not be read, so it starts empty");
                Saved::default()
            }
            Err(e) => {
                warn!(error = %e, "The AcoustID link file could not be read; the link is kept in memory");
                self.unwritable.store(true, Ordering::SeqCst);
                return;
            }
        };
        let now_utc = (self.clock)();
        {
            let mut inner = self.inner.lock();
            inner.state = saved.link.unwrap_or(LinkState::Idle);
            inner.deadline = match &inner.state {
                LinkState::Pending { requested_utc, .. } => {
                    Some(Instant::now() + code_time_left(*requested_utc, now_utc))
                }
                _ => None,
            };
            inner.keyless = saved.keyless;
        }
        *self.path.lock() = Some(path);
        self.moved();
    }

    pub fn now_utc(&self) -> DateTime<Utc> {
        (self.clock)()
    }

    pub fn state(&self) -> LinkState {
        self.inner.lock().state.clone()
    }

    /// When a waiting link's code stops working, by Octo's clock.
    pub fn deadline(&self) -> Option<Instant> {
        self.inner.lock().deadline
    }

    /// Whether a waiting link's code has stopped working, by Octo's clock.
    pub fn code_ran_out(&self) -> bool {
        self.deadline().is_some_and(|deadline| Instant::now() >= deadline)
    }

    /// Whether the last change was saved.
    pub fn saved(&self) -> bool {
        self.saved.load(Ordering::SeqCst)
    }

    /// Moves on every applied change.
    #[allow(
        clippy::disallowed_types,
        clippy::disallowed_methods,
        reason = "a settings or lookup broadcast"
    )]
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.generation.subscribe()
    }

    /// The keyless record for the application key whose fingerprint is `app_fp`; None when there is
    /// none for that key.
    pub fn keyless_for(&self, app_fp: &str) -> Option<KeylessState> {
        self.inner
            .lock()
            .keyless
            .as_ref()
            .filter(|keyless| keyless.app_fp == app_fp)
            .map(|keyless| keyless.state)
    }

    /// Records what AcoustID said of keyless lookups for an application key, saved and moving the
    /// generation. True when it changed.
    pub fn set_keyless(&self, app_fp: &str, state: KeylessState) -> bool {
        let at_utc = (self.clock)();
        let changed = {
            let mut inner = self.inner.lock();
            let same = inner
                .keyless
                .as_ref()
                .is_some_and(|keyless| keyless.app_fp == app_fp && keyless.state == state);
            if !same {
                inner.keyless = Some(Keyless {
                    app_fp: app_fp.to_string(),
                    state,
                    at_utc,
                });
            }
            !same
        };
        if changed {
            self.changed();
        }
        changed
    }

    /// A link `request_link` answered for the application key whose fingerprint is `app`: waiting
    /// for the person, its code working for the code life from now.
    pub fn begin(&self, new: NewLink, app: &str, device: Option<String>) {
        let requested_utc = (self.clock)();
        {
            let mut inner = self.inner.lock();
            inner.state = LinkState::Pending {
                key: new.key,
                app: app.to_string(),
                code: new.code,
                url: new.url,
                expires_utc: new.expires_utc,
                device,
                requested_utc,
            };
            inner.deadline = Some(Instant::now() + CODE_LIFE);
        }
        self.changed();
    }

    /// Applies AcoustID's word about a key, when the link still holds the key that was asked about
    /// in the state it was asked in. True when the link changed.
    pub fn apply(&self, asked: &Asked, word: StatusWord) -> bool {
        let at_utc = (self.clock)();
        let changed = {
            let mut inner = self.inner.lock();
            if inner.state.key() != Some(asked.key.as_str()) || inner.state.kind() != asked.kind {
                return false;
            }
            let next = match (&inner.state, word) {
                (LinkState::Pending { key, app, device, .. }, StatusWord::Approved) => {
                    Some(LinkState::Approved {
                        key: key.clone(),
                        app: app.clone(),
                        device: device.clone(),
                        approved_utc: at_utc,
                    })
                }
                (LinkState::Pending { .. }, StatusWord::Ended(how)) => Some(LinkState::Ended {
                    how,
                    was_approved: false,
                    at_utc,
                }),
                (LinkState::Approved { .. }, StatusWord::Ended(how)) => Some(LinkState::Ended {
                    how,
                    was_approved: true,
                    at_utc,
                }),
                _ => None,
            };
            match next {
                Some(next) => {
                    inner.state = next;
                    inner.deadline = None;
                    true
                }
                None => false,
            }
        };
        if changed {
            self.changed();
        }
        changed
    }

    /// A waiting link back to idle; nothing in any other state. True when it changed.
    pub fn cancel(&self) -> bool {
        self.to_idle_from(LinkKind::Pending)
    }

    /// A connected link back to idle; nothing in any other state.
    pub fn disconnect(&self) -> bool {
        self.to_idle_from(LinkKind::Approved)
    }

    /// An ended link back to idle; nothing in any other state.
    pub fn clear(&self) -> bool {
        self.to_idle_from(LinkKind::Ended)
    }

    fn to_idle_from(&self, kind: LinkKind) -> bool {
        let changed = {
            let mut inner = self.inner.lock();
            let from = inner.state.kind() == kind;
            if from {
                inner.state = LinkState::Idle;
                inner.deadline = None;
            }
            from
        };
        if changed {
            self.changed();
        }
        changed
    }

    /// Saves, then moves the generation.
    fn changed(&self) {
        self.save();
        self.moved();
    }

    fn moved(&self) {
        self.generation.send_modify(|generation| *generation += 1);
    }

    fn save(&self) {
        if self.unwritable.load(Ordering::SeqCst) {
            self.saved.store(false, Ordering::SeqCst);
            return;
        }
        let Some(path) = self.path.lock().clone() else {
            return;
        };
        let _saving = self.saving.lock();
        let text = {
            let inner = self.inner.lock();
            serde_json::to_string_pretty(&Saved {
                link: Some(inner.state.clone()),
                keyless: inner.keyless.clone(),
            })
        };
        let written = text
            .map_err(std::io::Error::other)
            .and_then(|text| state_file::save_private(&path, &text));
        match written {
            Ok(()) => self.saved.store(true, Ordering::SeqCst),
            Err(e) => {
                warn!(error = %e, "The AcoustID link could not be saved; it ends when Octo restarts");
                self.saved.store(false, Ordering::SeqCst);
            }
        }
    }

    /// Where the link is saved, while it is.
    pub fn path(&self) -> Option<PathBuf> {
        self.path.lock().clone()
    }
}

/// Where the link is kept: `acoustid-link.json` in the config folder.
pub fn link_file(config_dir: &Path) -> PathBuf {
    crate::services::config_folder::at(config_dir, "acoustid-link.json")
}

/// What the dashboard's AcoustID account row is drawn from.
pub struct ViewInputs<'a> {
    /// AcoustID is off by its setting.
    pub off: bool,
    /// Some application key exists: the owner's own, or Octo's built-in one.
    pub has_app_key: bool,
    /// Every application key Octo has is set aside.
    pub app_keys_refused: bool,
    pub pasted_set: bool,
    pub pasted_refused: bool,
    pub state: &'a LinkState,
    /// A waiting link's code has stopped working by Octo's clock.
    pub code_ran_out: bool,
    /// The fingerprint of the application key a heart's lookup uses now.
    pub heart_app_fp: Option<&'a str>,
    /// The connected key is set aside after AcoustID refused it.
    pub linked_refused: bool,
    pub needs_user_key: bool,
    pub own_app_key_set: bool,
    pub can_connect: bool,
    pub now_utc: DateTime<Utc>,
    /// The date lookups need a user key from.
    pub required_from: DateTime<Utc>,
    pub saved: bool,
}

/// The AcoustID account row, as the dashboard reads it. Never the key.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkView {
    pub state: &'static str,
    pub code: Option<String>,
    pub url: Option<String>,
    pub expires_utc: Option<DateTime<Utc>>,
    pub device: Option<String>,
    pub was_approved: bool,
    pub can_connect: bool,
    pub needs_key: bool,
    pub pasted_set: bool,
    pub pasted_refused: bool,
    pub own_app_key_set: bool,
    pub deadline_passed: bool,
    pub saved: bool,
}

/// The row's state, the first that holds: off, no application key, every one refused, a pasted key
/// in use, connected, connected but set aside, a link through another application key, waiting,
/// waiting past the code's time, a refused pasted key, ended, else idle.
pub fn view(inputs: &ViewInputs<'_>) -> LinkView {
    let matches = |app: &str| inputs.heart_app_fp == Some(app);
    let pasted_usable = inputs.pasted_set && !inputs.pasted_refused;
    let state = match inputs.state {
        _ if inputs.off => "off",
        _ if !inputs.has_app_key => "noAppKey",
        _ if inputs.app_keys_refused => "appKeyRefused",
        _ if pasted_usable => "pasted",
        LinkState::Approved { app, .. } if matches(app) && !inputs.linked_refused => "connected",
        LinkState::Approved { app, .. } if matches(app) => "notTaking",
        LinkState::Pending { app, .. } | LinkState::Approved { app, .. } if !matches(app) => "otherApp",
        LinkState::Pending { .. } if !inputs.code_ran_out => "pending",
        LinkState::Pending { .. } => "checking",
        _ if inputs.pasted_set => "pastedRefused",
        LinkState::Ended { how, .. } => how.name(),
        _ => "idle",
    };
    let connected = state == "connected";
    let (code, url, expires_utc, device, was_approved) = match inputs.state {
        LinkState::Pending {
            code,
            url,
            expires_utc,
            device,
            ..
        } => (
            Some(code.clone()),
            Some(if url.starts_with("https://acoustid.org/") {
                url.clone()
            } else {
                let code: String = url::form_urlencoded::byte_serialize(code.as_bytes()).collect();
                format!("{LINK_PAGE}?code={code}")
            }),
            Some(*expires_utc),
            device.clone(),
            false,
        ),
        LinkState::Approved { device, .. } => (None, None, None, device.clone(), false),
        LinkState::Ended { was_approved, .. } => (None, None, None, None, *was_approved),
        LinkState::Idle => (None, None, None, None, false),
    };
    LinkView {
        state,
        code,
        url,
        expires_utc,
        device,
        was_approved,
        can_connect: inputs.can_connect,
        needs_key: inputs.needs_user_key && !pasted_usable && !connected,
        pasted_set: inputs.pasted_set,
        pasted_refused: inputs.pasted_refused,
        own_app_key_set: inputs.own_app_key_set,
        deadline_passed: inputs.now_utc >= inputs.required_from,
        saved: inputs.saved,
    }
}

#[cfg(test)]
#[path = "acoust_id_link_tests.rs"]
mod tests;
