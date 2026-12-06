//! Whether Last.fm takes the API key that is set, method by method. From 2026-12-01 a key works
//! only while its owner pays for Last.fm Pro; a key Last.fm refuses must cost nothing: no read is
//! sent with it, every station that needed it keeps its songs, and one background probe per
//! interval learns when it works again.
//!
//! Every Last.fm read takes a send number from [`LastFmKey::begin`] before it is sent and hands
//! Last.fm's answer, read by [`classify`], to [`LastFmKey::note`]. A refusal marks the method it
//! answered (the whole key for codes 4, 10 and 26); a clean answer clears it. An answer only
//! counts when its send number is newer than the last one that changed that mark, so a slow old
//! answer never undoes a newer one. Marks are kept per key (by a fingerprint, never the key
//! itself) and saved, so a restart does not send refused reads again.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use chrono::{DateTime, Utc};
use octo_core::settings::SettingsStore;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
#[allow(clippy::disallowed_types, reason = "a settings or lookup broadcast")]
use tokio::sync::Notify;
use tokio::time::Instant;
use tracing::{info, warn};

use crate::services::framework::HttpAnswer;
use crate::services::state_file;

/// The mark that stands for every method: the key itself was refused.
pub const WHOLE_KEY: &str = "*";

/// Last.fm's error codes that mean "try again later": not an answer about the key.
const TRY_AGAIN: [i64; 4] = [8, 11, 16, 29];

/// Last.fm's error codes about the item asked for (invalid parameters, an item it does not know):
/// the key was taken.
const ITEM_ANSWERS: [i64; 2] = [6, 7];

/// The refusals that are about the key, not one method: authentication failed, an invalid key,
/// subscribers only, subscription required, a suspended key.
const KEY_REFUSALS: [i64; 5] = [4, 10, 12, 18, 26];

/// How long a refused mark is left alone before the probe asks again.
const RECHECK: Duration = Duration::from_secs(10 * 60);

/// The probe's wait after it got no answer at all: doubled each time up to the recheck.
const FIRST_RETRY: Duration = Duration::from_secs(60);

/// What one Last.fm answer says about the key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyVerdict {
    /// Last.fm answered with the key: a result, or an answer about the item asked for.
    Clean,
    /// Last.fm refused, with this error code.
    Refused(i64),
    /// No answer about the key: a network failure, a try-again code, a page that is not Last.fm's
    /// JSON (a proxy's, a firewall's, a captive portal's).
    NoAnswer,
}

/// Reads one answer. Only Last.fm's own JSON counts: a refusal needs Last.fm's error body, and a
/// clean answer needs a JSON body without one; anything else is no answer.
pub fn classify(answer: &HttpAnswer) -> KeyVerdict {
    let Ok(doc) = answer.json() else {
        return KeyVerdict::NoAnswer;
    };
    if !doc.is_object() {
        return KeyVerdict::NoAnswer;
    }
    match error_code(&doc) {
        None if answer.is_success() => KeyVerdict::Clean,
        None => KeyVerdict::NoAnswer,
        Some(code) if TRY_AGAIN.contains(&code) => KeyVerdict::NoAnswer,
        Some(code) if ITEM_ANSWERS.contains(&code) => KeyVerdict::Clean,
        Some(code) => KeyVerdict::Refused(code),
    }
}

fn error_code(doc: &Value) -> Option<i64> {
    let error = doc.get("error")?;
    error.as_i64().or_else(|| error.as_str()?.trim().parse().ok())
}

/// The `name=value` value in a request URL.
pub fn query_value<'a>(url: &'a str, name: &str) -> Option<&'a str> {
    let query = url.split_once('?')?.1;
    query.split('&').find_map(|pair| {
        pair.split_once('=')
            .filter(|(key, _)| *key == name)
            .map(|(_, value)| value)
    })
}

/// The method a request URL asks, lowercase.
pub fn method_of(url: &str) -> Option<String> {
    query_value(url, "method").map(str::to_ascii_lowercase)
}

/// A key's fingerprint: enough to tell keys apart, never the key.
fn fingerprint(key: &str) -> String {
    let digest = Sha256::digest(key.as_bytes());
    digest.iter().take(8).map(|byte| format!("{byte:02x}")).collect()
}

/// One method's mark under one key.
#[derive(Debug, Clone)]
struct Mark {
    refused: bool,
    /// The send number of the answer that last changed this mark (0 for one loaded from disk).
    seq: u64,
    /// When it was last refused, on this process's clock.
    at: Instant,
    at_utc: DateTime<Utc>,
    code: Option<i64>,
}

#[derive(Default)]
struct Marks {
    /// By key fingerprint, then by method (or [`WHOLE_KEY`]).
    by_key: HashMap<String, HashMap<String, Mark>>,
    /// The probe waits at least until then after an attempt that got no answer.
    retry_after: Option<Instant>,
    retry_wait: Option<Duration>,
}

/// What is saved: the refused marks only.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct SavedMarks {
    #[serde(default)]
    keys: HashMap<String, HashMap<String, SavedMark>>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct SavedMark {
    at_utc: DateTime<Utc>,
    #[serde(default)]
    code: Option<i64>,
}

pub struct LastFmKey {
    settings: Arc<SettingsStore>,
    marks: Mutex<Marks>,
    seq: AtomicU64,
    recheck: Mutex<Duration>,
    #[allow(clippy::disallowed_types, reason = "a settings or lookup broadcast")]
    changed: Notify,
    path: Mutex<Option<PathBuf>>,
    /// Held from the snapshot through the write, so saves land in the order their snapshots were
    /// taken.
    saving: Mutex<()>,
}

impl LastFmKey {
    pub fn new(settings: Arc<SettingsStore>) -> Self {
        LastFmKey {
            settings,
            marks: Mutex::new(Marks::default()),
            seq: AtomicU64::new(0),
            recheck: Mutex::new(RECHECK),
            #[allow(
                clippy::disallowed_types,
                clippy::disallowed_methods,
                reason = "a settings or lookup broadcast"
            )]
            changed: Notify::new(),
            path: Mutex::new(None),
            saving: Mutex::new(()),
        }
    }

    /// Keeps the refused marks in `path`, loading the ones saved there. A mark loaded counts from
    /// now: the probe asks again one interval after the start. A file that cannot be read starts
    /// with no marks.
    pub fn persist_to(&self, path: PathBuf) {
        let loaded = match state_file::read_text(&path) {
            Ok(Some(text)) => serde_json::from_str::<SavedMarks>(&text).unwrap_or_else(|e| {
                warn!(error = %e, "The saved Last.fm key marks could not be read; starting without them");
                SavedMarks::default()
            }),
            Ok(None) => SavedMarks::default(),
            Err(e) => {
                warn!(error = %e, "The saved Last.fm key marks could not be read; starting without them");
                SavedMarks::default()
            }
        };
        let now = Instant::now();
        let wall = Utc::now();
        {
            let mut marks = self.marks.lock();
            for (key, methods) in loaded.keys {
                let entries = marks.by_key.entry(key).or_default();
                for (method, saved) in methods {
                    entries.insert(
                        method,
                        Mark {
                            refused: true,
                            seq: 0,
                            at: now,
                            at_utc: saved.at_utc.min(wall),
                            code: saved.code,
                        },
                    );
                }
            }
        }
        *self.path.lock() = Some(path);
        self.changed.notify_one();
    }

    /// The key set now.
    pub fn current(&self) -> String {
        self.settings.current().last_fm.api_key.clone()
    }

    /// A key is set.
    pub fn is_set(&self) -> bool {
        !self.settings.current().last_fm.api_key.is_empty()
    }

    /// Last.fm may be asked `method` with the key set now.
    pub fn usable(&self, method: &str) -> bool {
        let key = self.current();
        if key.is_empty() {
            return false;
        }
        let method = method.to_ascii_lowercase();
        let marks = self.marks.lock();
        let Some(entries) = marks.by_key.get(&fingerprint(&key)) else {
            return true;
        };
        let refused = |name: &str| entries.get(name).is_some_and(|mark| mark.refused);
        !refused(WHOLE_KEY) && !refused(&method)
    }

    /// The key set now is refused for any method.
    pub fn refused(&self) -> bool {
        let key = self.current();
        if key.is_empty() {
            return false;
        }
        self.marks
            .lock()
            .by_key
            .get(&fingerprint(&key))
            .is_some_and(|entries| entries.values().any(|mark| mark.refused))
    }

    /// The key set now is refused for every method.
    pub fn refused_whole(&self) -> bool {
        let key = self.current();
        !key.is_empty()
            && self
                .marks
                .lock()
                .by_key
                .get(&fingerprint(&key))
                .and_then(|entries| entries.get(WHOLE_KEY))
                .is_some_and(|mark| mark.refused)
    }

    /// A send number for one request, taken before it is sent.
    pub fn begin(&self) -> u64 {
        self.seq.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Records what Last.fm answered to request `seq` asking `method` with `key`.
    pub fn note(&self, key: &str, method: &str, seq: u64, verdict: KeyVerdict) {
        if key.is_empty() {
            return;
        }
        let method = method.to_ascii_lowercase();
        let changed = {
            let mut marks = self.marks.lock();
            let entries = marks.by_key.entry(fingerprint(key)).or_default();
            match verdict {
                KeyVerdict::NoAnswer => false,
                KeyVerdict::Clean => {
                    // A clean answer proves the key and this method.
                    let mut changed = false;
                    for name in [WHOLE_KEY.to_string(), method.clone()] {
                        changed |= apply(entries, &name, seq, false, None);
                    }
                    changed
                }
                KeyVerdict::Refused(code) => {
                    let name = if KEY_REFUSALS.contains(&code) {
                        WHOLE_KEY.to_string()
                    } else {
                        method.clone()
                    };
                    let changed = apply(entries, &name, seq, true, Some(code));
                    if changed {
                        warn!(
                            "Last.fm refused the API key for {name} (error {code}); Octo asks it no more until it works again"
                        );
                    }
                    changed
                }
            }
        };
        if changed {
            if verdict == KeyVerdict::Clean {
                info!("Last.fm takes the API key again for {method}");
                self.marks.lock().retry_after = None;
            }
            self.save();
            self.changed.notify_one();
        }
    }

    /// The probe got no answer: it waits longer before the next attempt (1 minute, doubling up
    /// to the recheck interval).
    pub fn probe_unanswered(&self) {
        let recheck = *self.recheck.lock();
        let mut marks = self.marks.lock();
        let wait = marks
            .retry_wait
            .map_or(FIRST_RETRY, |wait| (wait * 2).min(recheck));
        marks.retry_wait = Some(wait);
        marks.retry_after = Some(Instant::now() + wait);
    }

    /// The methods to probe now for the key set now, refused longer ago than the recheck
    /// interval, and when the next one falls due.
    pub fn due(&self) -> (Vec<String>, Option<Instant>) {
        let key = self.current();
        if key.is_empty() {
            return (Vec::new(), None);
        }
        let recheck = *self.recheck.lock();
        let marks = self.marks.lock();
        let Some(entries) = marks.by_key.get(&fingerprint(&key)) else {
            return (Vec::new(), None);
        };
        let now = Instant::now();
        let floor = marks.retry_after.unwrap_or(now);
        // While the whole key is refused only it is asked: a method asked meanwhile would get the
        // key's refusal, which never moves that method's own mark.
        let whole_refused = entries.get(WHOLE_KEY).is_some_and(|mark| mark.refused);
        let mut due = Vec::new();
        let mut next: Option<Instant> = None;
        for (method, mark) in entries
            .iter()
            .filter(|(method, mark)| mark.refused && (!whole_refused || method.as_str() == WHOLE_KEY))
        {
            let at = (mark.at + recheck).max(floor);
            if at <= now {
                due.push(method.clone());
            } else {
                next = Some(next.map_or(at, |next| next.min(at)));
            }
        }
        due.sort();
        (due, next)
    }

    /// Stamps a refused mark as refused now, whatever answer moved the marks: the probe's own
    /// mark never falls due again at once.
    pub fn restamp(&self, key: &str, marked: &str) {
        if let Some(mark) = self
            .marks
            .lock()
            .by_key
            .get_mut(&fingerprint(key))
            .and_then(|entries| entries.get_mut(&marked.to_ascii_lowercase()))
            .filter(|mark| mark.refused)
        {
            mark.at = Instant::now();
        }
    }

    /// The probe got an answer: the next attempt waits only for the recheck interval again.
    pub fn probe_answered(&self) {
        let mut marks = self.marks.lock();
        marks.retry_after = None;
        marks.retry_wait = None;
    }

    /// Wakes the probe: a mark was set or cleared, or marks were loaded.
    pub async fn changed(&self) {
        #[allow(clippy::disallowed_methods, reason = "a settings or lookup broadcast")]
        self.changed.notified().await;
    }

    #[cfg(test)]
    pub(crate) fn set_recheck(&self, recheck: Duration) {
        *self.recheck.lock() = recheck;
    }

    fn save(&self) {
        let Some(path) = self.path.lock().clone() else {
            return;
        };
        let _saving = self.saving.lock();
        let saved = {
            let marks = self.marks.lock();
            SavedMarks {
                keys: marks
                    .by_key
                    .iter()
                    .map(|(key, entries)| {
                        let refused: HashMap<String, SavedMark> = entries
                            .iter()
                            .filter(|(_, mark)| mark.refused)
                            .map(|(method, mark)| {
                                (
                                    method.clone(),
                                    SavedMark {
                                        at_utc: mark.at_utc,
                                        code: mark.code,
                                    },
                                )
                            })
                            .collect();
                        (key.clone(), refused)
                    })
                    .filter(|(_, refused)| !refused.is_empty())
                    .collect(),
            }
        };
        match serde_json::to_string_pretty(&saved) {
            Ok(text) => {
                if let Err(e) = state_file::save_atomic(&path, &text) {
                    warn!(error = %e, "The Last.fm key marks could not be saved");
                }
            }
            Err(e) => warn!(error = %e, "The Last.fm key marks could not be saved"),
        }
    }
}

/// Sets one mark from an answer numbered `seq`, when that answer is newer than the one that last
/// changed it. Answers whether the refused state changed.
fn apply(
    entries: &mut HashMap<String, Mark>,
    name: &str,
    seq: u64,
    refused: bool,
    code: Option<i64>,
) -> bool {
    let now = Instant::now();
    match entries.get_mut(name) {
        Some(mark) => {
            if seq <= mark.seq {
                return false;
            }
            let changed = mark.refused != refused;
            mark.seq = seq;
            if refused {
                mark.at = now;
                mark.at_utc = Utc::now();
                mark.code = code;
            }
            mark.refused = refused;
            changed
        }
        None => {
            entries.insert(
                name.to_string(),
                Mark {
                    refused,
                    seq,
                    at: now,
                    at_utc: Utc::now(),
                    code,
                },
            );
            refused
        }
    }
}

/// A request that answers for `method` with a known item, for the probe. The whole key is asked
/// with `track.getInfo` for Cher's "Believe".
pub fn probe_parameters(method: &str) -> (&'static str, &'static [(&'static str, &'static str)]) {
    match method {
        "track.getsimilar" => (
            "track.getSimilar",
            &[("artist", "Cher"), ("track", "Believe"), ("limit", "1")],
        ),
        "track.gettoptags" => ("track.getTopTags", &[("artist", "Cher"), ("track", "Believe")]),
        "artist.getsimilar" => ("artist.getSimilar", &[("artist", "Cher"), ("limit", "1")]),
        "artist.gettoptracks" => ("artist.getTopTracks", &[("artist", "Cher"), ("limit", "1")]),
        "artist.getinfo" => ("artist.getInfo", &[("artist", "Cher")]),
        "artist.gettoptags" => ("artist.getTopTags", &[("artist", "Cher")]),
        "tag.gettoptracks" => ("tag.getTopTracks", &[("tag", "rock"), ("limit", "1")]),
        "track.search" => ("track.search", &[("track", "Believe"), ("limit", "1")]),
        "chart.gettoptracks" => ("chart.getTopTracks", &[("limit", "1")]),
        "geo.gettoptracks" => (
            "geo.getTopTracks",
            &[("country", "united states"), ("limit", "1")],
        ),
        "album.getinfo" => ("album.getInfo", &[("artist", "Cher"), ("album", "Believe")]),
        _ => ("track.getInfo", &[("artist", "Cher"), ("track", "Believe")]),
    }
}

#[cfg(test)]
#[path = "last_fm_key_tests.rs"]
mod tests;
