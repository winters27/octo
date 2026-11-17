//! The `changed` every Octo list carries, kept so it never goes back: the newest of the list's own
//! time, a served value of one of its songs changing (the next video, its length, format, gain or
//! tempo, as each song's `facts_changed_at` and tempo stamp say), and the serve rules changing
//! (getting songs ahead, AcoustID, Wait for lossless on play and its wait). The last value served
//! for each list is kept in `list-changed.json`, written once per answer before it goes out (the
//! serve context's layer calls [`ListChanged::flush`]), so a syncing app never sees a list's
//! `changed` move back across a restart.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use chrono::{DateTime, SecondsFormat, Utc};
use indexmap::IndexMap;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::services::soulseek::ExternalIdRegistry;
use crate::services::state_file;

/// How many lists are kept; the one whose value changed longest ago goes first.
pub const MOST_LISTS: usize = 4096;

/// When a song's tempo last changed, by its id.
pub type BpmAt = Arc<dyn Fn(&str) -> Option<DateTime<Utc>> + Send + Sync>;
/// "Now", a seam for tests.
pub type Now = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct Saved {
    rule: Option<SavedRule>,
    lists: Vec<SavedList>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct SavedRule {
    fingerprint: String,
    at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct SavedList {
    key: String,
    at: String,
}

#[derive(Default)]
struct State {
    /// The serve rules' fingerprint and when it last changed.
    rule: Option<(String, DateTime<Utc>)>,
    /// Each list's last served value, by user and list, the one changed longest ago first.
    lists: IndexMap<String, DateTime<Utc>>,
    /// Something moved since the file was last written.
    dirty: bool,
}

/// The `changed` served for every Octo list.
pub struct ListChanged {
    path: Option<PathBuf>,
    registry: Arc<ExternalIdRegistry>,
    bpm_at: OnceLock<BpmAt>,
    now: Now,
    state: Mutex<State>,
}

impl ListChanged {
    /// Reads `path` (None keeps everything in memory only).
    pub fn new(path: Option<PathBuf>, registry: Arc<ExternalIdRegistry>) -> Self {
        let state = path
            .as_deref()
            .and_then(|path| state_file::read_text(path).ok().flatten())
            .and_then(|text| serde_json::from_str::<Saved>(&text).ok())
            .map(State::from_saved)
            .unwrap_or_default();
        ListChanged {
            path,
            registry,
            bpm_at: OnceLock::new(),
            now: Arc::new(Utc::now),
            state: Mutex::new(state),
        }
    }

    /// The same, reading "now" from `now`.
    pub fn with_clock(mut self, now: Now) -> Self {
        self.now = now;
        self
    }

    /// Where songs' tempo stamps are read from, set once.
    pub fn set_bpm_at(&self, bpm_at: BpmAt) {
        let _ = self.bpm_at.set(bpm_at);
    }

    /// The `changed` to serve for `list` of `user`: the newest of `own`, the stamps of every one
    /// of `songs` (read without marking them used), and when the serve rules (`rule`, their
    /// fingerprint) last changed; never lower than served before. A fingerprint seen for the
    /// first time (nothing saved yet, or a different one) stamps now, so the first start of a
    /// release whose rows changed moves every list once. What moved is written by
    /// [`Self::flush`], once per answer.
    pub fn served(
        &self,
        rule: &str,
        user: &str,
        list: &str,
        own: DateTime<Utc>,
        songs: &[String],
    ) -> DateTime<Utc> {
        let mut newest = own;
        for id in songs {
            let stamped = self
                .registry
                .peek(id)
                .and_then(|routing| routing.lock().facts_changed_at);
            if let Some(at) = stamped {
                newest = newest.max(at);
            }
            if let Some(at) = self.bpm_at.get().and_then(|bpm_at| bpm_at(id)) {
                newest = newest.max(at);
            }
        }
        let mut state = self.state.lock();
        let rule_at = match &state.rule {
            Some((print, at)) if print == rule => *at,
            _ => {
                let now = (self.now)();
                state.rule = Some((rule.to_string(), now));
                state.dirty = true;
                now
            }
        };
        newest = newest.max(rule_at);
        let key = key(user, list);
        let last = state.lists.get(&key).copied();
        let served = last.map_or(newest, |last| last.max(newest));
        if last != Some(served) {
            state.put(key, served);
        }
        served
    }

    /// The last `changed` served for `list` of `user`, if one was.
    pub fn last_served(&self, user: &str, list: &str) -> Option<DateTime<Utc>> {
        self.state.lock().lists.get(&key(user, list)).copied()
    }

    /// Takes `rule` as the fingerprint in force since `at`, as a saved file says.
    #[cfg(test)]
    pub(crate) fn rule_since(&self, rule: &str, at: DateTime<Utc>) {
        self.state.lock().rule = Some((rule.to_string(), at));
    }

    /// Raises `list` of `user` to at least `at` (a mix's draw kept after listings showed the
    /// previous one, or none). Only marks what moved: the mixes' service flushes once, when the
    /// draws it kept are written (`on_draws_saved`).
    pub fn raise(&self, user: &str, list: &str, at: DateTime<Utc>) {
        let key = key(user, list);
        let mut state = self.state.lock();
        if state.lists.get(&key).is_some_and(|last| *last >= at) {
            return;
        }
        state.put(key, at);
    }

    /// Writes what moved since the last write, once; nothing when nothing moved.
    pub fn flush(&self) {
        let mut state = self.state.lock();
        if state.dirty {
            self.save(&mut state);
        }
    }

    /// Forgets `user`'s own Octo lists (stations, mixes, imports, family playlists) that are not
    /// among `lists` (the ones they no longer have). Any other list (a held playlist, which is
    /// Navidrome's) is never forgotten here.
    pub fn forget_others(&self, user: &str, lists: &[String]) {
        let prefix = key(user, "");
        let mut state = self.state.lock();
        let before = state.lists.len();
        state.lists.retain(|key, _| {
            let Some(list) = key.strip_prefix(&prefix) else {
                return true;
            };
            !octo_list(list) || lists.iter().any(|listed| listed == list)
        });
        if state.lists.len() != before {
            state.dirty = true;
        }
    }

    fn save(&self, state: &mut State) {
        state.dirty = false;
        let Some(path) = &self.path else {
            return;
        };
        let saved = Saved {
            rule: state.rule.as_ref().map(|(print, at)| SavedRule {
                fingerprint: print.clone(),
                at: text(at),
            }),
            lists: state
                .lists
                .iter()
                .map(|(key, at)| SavedList {
                    key: key.clone(),
                    at: text(at),
                })
                .collect(),
        };
        let written = serde_json::to_string(&saved)
            .map_err(std::io::Error::other)
            .and_then(|json| state_file::save_atomic(path, &json));
        if let Err(error) = written {
            warn!("The lists' changed times could not be written: {error}");
        }
    }
}

impl State {
    /// Sets one list's value, moved to the newest end, the oldest out past [`MOST_LISTS`].
    fn put(&mut self, key: String, at: DateTime<Utc>) {
        self.lists.shift_remove(&key);
        self.lists.insert(key, at);
        while self.lists.len() > MOST_LISTS {
            self.lists.shift_remove_index(0);
        }
        self.dirty = true;
    }

    fn from_saved(saved: Saved) -> State {
        State {
            dirty: false,
            rule: saved
                .rule
                .and_then(|rule| Some((rule.fingerprint, parse(&rule.at)?))),
            lists: saved
                .lists
                .into_iter()
                .filter_map(|list| Some((list.key, parse(&list.at)?)))
                .collect(),
        }
    }
}

/// A list's key: its user, lowercase, and its id.
fn key(user: &str, list: &str) -> String {
    format!("{}\n{list}", user.trim().to_lowercase())
}

/// The first letters of Octo's own list ids: stations, mixes (and Liked Songs and the chart
/// lists), imports, family playlists.
const OCTO_LISTS: [&str; 4] = ["or", "og", "oi", "of"];

/// Whether `id` is one of Octo's own lists: 22 characters under one of [`OCTO_LISTS`], as
/// `action_helpers::is_octo_playlist_id` reads them.
fn octo_list(id: &str) -> bool {
    id.chars().count() == 22 && OCTO_LISTS.iter().any(|prefix| id.starts_with(prefix))
}

fn parse(at: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(at)
        .ok()
        .map(|at| at.with_timezone(&Utc))
}

fn text(at: &DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

#[cfg(test)]
#[path = "list_changed_tests.rs"]
mod tests;
