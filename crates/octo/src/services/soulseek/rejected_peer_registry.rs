//! The rejected peer registry, the store behind `rejected-peers.json`.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use octo_core::common::dotnet::ordinal_ignore_case_key;
use octo_core::common::{Clock, SongIdentity};
use octo_core::fingerprint::heart_gate::HeardRecording;
use octo_core::fingerprint::name_check;
use octo_core::fingerprint::verification::length_fits;
use octo_core::json::datetime;
use octo_core::soulseek::SoulseekRouting;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::services::common::heart_acquisition_coordinator::track_base_key;
use crate::services::state_file;

/// The start of the `heart` field of a refusal for one song. No earlier release reads such a
/// field as a song's, so after going back a release these refusals are forgotten rather than read
/// as refusals of the file for every song.
const SCOPE_PREFIX: &str = "scope|";

/// The start of the `heart` field of a refusal by a shipped (non-gated) origin such as an import,
/// replacement, or Find songs pick. Kept separate from heart scopes so a strict heart refusal
/// (e.g. "no entry" or lone link) never denies the peer for an import, and vice versa.
const SHIPPED_PREFIX: &str = "shipped|";

/// The words of a refusal of a file with no decodable audio, which stands for every song.
const NO_DECODABLE_AUDIO: &str = "no decodable audio";

/// The song a refusal of a peer's file is remembered for: its track key, its names key with its
/// album key, and its length.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SongScope {
    /// [`track_base_key`] of the song's provider and id; empty for a library song with no outside
    /// id, which is known by its names alone.
    pub track: String,
    /// `SongIdentity::key("artist - title")`.
    pub song: String,
    /// `SongIdentity::key(album)`.
    pub album: String,
    /// The song's length in whole seconds, when known.
    pub seconds: Option<i32>,
}

impl SongScope {
    /// The scope of the song `external_id` of `provider`, with its names and length.
    pub fn of(
        provider: &str,
        external_id: &str,
        artist: &str,
        title: &str,
        album: Option<&str>,
        seconds: Option<i32>,
    ) -> Self {
        let track = if external_id.trim().is_empty() {
            String::new()
        } else {
            track_base_key(provider, external_id.trim())
        };
        SongScope {
            track,
            ..Self::named(artist, title, album, seconds)
        }
    }

    /// The scope of a song known by its names alone.
    pub fn named(artist: &str, title: &str, album: Option<&str>, seconds: Option<i32>) -> Self {
        SongScope {
            track: String::new(),
            song: SongIdentity::key(&format!("{artist} - {title}")),
            album: SongIdentity::key(album.unwrap_or_default()),
            seconds: seconds.filter(|seconds| *seconds > 0),
        }
    }

    /// The scope of the song a routing names under `external_id`.
    pub fn of_routing(provider: &str, external_id: &str, routing: &SoulseekRouting) -> Self {
        Self::of(
            provider,
            external_id,
            routing.artist.as_deref().unwrap_or_default(),
            routing.title.as_deref().unwrap_or_default(),
            routing.album.as_deref(),
            routing.duration,
        )
    }

    /// What a refusal for this song carries in its `heart` field, and Put back lifts it by.
    pub fn heart(&self) -> String {
        format!("{SCOPE_PREFIX}{}", self.track)
    }

    /// The names key with the album key, as a refusal for this song carries it.
    pub fn names(&self) -> String {
        format!("{}|{}", self.song, self.album)
    }
}

/// One remembered rejection: a line of `rejected-peers.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Entry {
    #[serde(deserialize_with = "state_file::null_as_default")]
    pub username: String,
    #[serde(deserialize_with = "state_file::null_as_default")]
    pub filename: String,
    #[serde(deserialize_with = "state_file::null_as_default")]
    pub reason: String,
    #[serde(deserialize_with = "state_file::null_as_default")]
    pub track: String,
    #[serde(with = "datetime::utc")]
    pub rejected_utc: DateTime<Utc>,
    /// For a refusal by one heart's or play's gate, the song and the recording it wanted, which
    /// only heart and play origins read; empty for the shared refusals every download reads.
    /// Written only when set, so the shared list's lines stay as they were.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub heart: String,
    /// For a refusal of one song, that song's names key with its album key. Written only when set.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub song_names: String,
    /// For a refusal of one song, that song's length in seconds. Written only when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub song_seconds: Option<i32>,
}

impl Default for Entry {
    fn default() -> Self {
        Entry {
            username: String::new(),
            filename: String::new(),
            reason: String::new(),
            track: String::new(),
            // The earliest time, for an entry whose line in the file has none.
            rejected_utc: datetime::min_value(),
            heart: String::new(),
            song_names: String::new(),
            song_seconds: None,
        }
    }
}

impl Entry {
    /// The key the list finds this entry by: its peer and file, for a heart's refusal its song
    /// and recording too, and for one song's refusal that song's scope and names.
    fn key(&self) -> String {
        let shared = RejectedPeerRegistry::make_key(Some(&self.username), Some(&self.filename));
        if self.heart.is_empty() {
            shared
        } else if self.song_names.is_empty() {
            format!("heart|{}|{shared}", self.heart)
        } else {
            format!("heart|{}|{}|{shared}", self.heart, self.song_names)
        }
    }

    /// The case-folded peer and file, which every entry of that file is indexed by.
    fn file_key(&self) -> String {
        ordinal_ignore_case_key(&RejectedPeerRegistry::make_key(
            Some(&self.username),
            Some(&self.filename),
        ))
    }

    /// A refusal of the file for one song.
    fn for_one_song(&self) -> bool {
        self.heart.starts_with(SCOPE_PREFIX)
    }

    /// A refusal by a shipped (non-gated) origin's gate, for one song and the recording it wanted.
    fn for_one_shipped(&self) -> bool {
        self.heart.starts_with(SHIPPED_PREFIX)
    }

    /// A refusal by one heart's or play's gate, for one song and the recording it wanted.
    fn for_one_heart(&self) -> bool {
        !self.heart.is_empty() && !self.for_one_song() && !self.for_one_shipped()
    }

    /// Whether this refusal stands for the song `scope` names; with none, whether it stands for
    /// every song. One song's refusal stands for that song: by its track key, or by its names
    /// key when both lengths are known and fit. A refusal written for every song (as earlier
    /// releases wrote each) stands for the song its saved track names, unless it refused names
    /// written in another script than that track's; one of a file with no decodable audio stands
    /// for every song. A heart's or shipped-gate's refusal is read only by its own scope.
    fn refuses_for(&self, scope: Option<&SongScope>) -> bool {
        if self.for_one_heart() || self.for_one_shipped() {
            return false;
        }
        if !self.for_one_song() {
            if self.reason.contains(NO_DECODABLE_AUDIO) {
                return true;
            }
            let Some(scope) = scope else {
                return true;
            };
            return !self.names_another_script()
                && !scope.song.is_empty()
                && SongIdentity::key(&self.track) == scope.song;
        }
        let Some(scope) = scope else {
            return false;
        };
        if !scope.track.is_empty()
            && ordinal_ignore_case_key(&self.heart) == ordinal_ignore_case_key(&scope.heart())
        {
            return true;
        }
        let lengths = (
            self.song_seconds.filter(|seconds| *seconds > 0),
            scope.seconds.filter(|seconds| *seconds > 0),
        );
        matches!(lengths, (Some(ours), Some(theirs)) if length_fits(f64::from(ours), f64::from(theirs)))
            && !scope.song.is_empty()
            && self.song_names == scope.names()
    }

    /// A refusal for a name AcoustID gave ("is 'Artist - Title'") written in other scripts than
    /// the entry's own track.
    fn names_another_script(&self) -> bool {
        self.reason
            .strip_prefix("is '")
            .and_then(|rest| rest.strip_suffix('\''))
            .is_some_and(|named| !name_check::comparable(named, &self.track))
    }
}

/// The scope of a heart's refusal: the song, and the recording ids the gate wanted, in order of
/// their own so one R always gives one scope.
fn heart_scope(song: &str, r: &HeardRecording) -> String {
    let mut ids: Vec<String> = r.ids.iter().map(|id| id.trim().to_lowercase()).collect();
    ids.sort();
    ids.dedup();
    format!("{}|{}", song.trim(), ids.join(","))
}

/// The scope of a shipped-origin (import/replacement/pick) gate refusal, disjoint from heart scopes.
fn shipped_scope(song: &str, r: &HeardRecording) -> String {
    format!("{SHIPPED_PREFIX}{}", heart_scope(song, r))
}

/// Remembers the peer-and-file pairs a completed download proved were the wrong recording,
/// so `rank_candidates` never offers them again.
///
/// Before this, a rejection deleted the bytes and threw the fact away. The next star re-ran
/// the same search, ranked the same peer first for the same reasons, and paid for the same
/// wrong file again. That is issue #40's actual complaint: not that Octo picks badly, but
/// that it cannot learn.
///
/// Shaped like [`super::ExternalIdRegistry`]: LRU-bounded, coalesced flush, atomic
/// temp-and-rename, and a file that will not parse is a cold start rather than a failure to
/// boot. The one addition is a TTL, because this list can be WRONG about a file and a
/// permanent deny-list turns one false positive into a track that can never be fetched.
pub struct RejectedPeerRegistry {
    path: Option<PathBuf>,
    ttl_days: Arc<dyn Fn() -> i32 + Send + Sync>,
    clock: Clock,
    lru: Mutex<Lru>,
    dirty: AtomicBool,
    flush_lock: Mutex<()>,
}

/// Case-insensitive on the whole composite: slskd echoes the peer's own path, and the
/// casing differs between a search response and a transfer record. Two distinct files on
/// one peer never differ by case alone, so nothing is over-denied by that.
///
/// Keyed by the case-folded key, the recency list included.
#[derive(Default)]
struct Lru {
    by_key: HashMap<String, (Entry, u64)>,
    order: BTreeMap<u64, String>,
    next: u64,
    /// Every entry's key by its case-folded peer and file: what a song's readers look up.
    by_file: HashMap<String, Vec<String>>,
}

impl Lru {
    fn put(&mut self, folded: String, entry: Entry) {
        let stamp = self.next;
        self.next += 1;
        self.insert_at(folded, entry, stamp);
    }

    /// Keeps `entry` under `folded` at recency `stamp`, in the place of one kept under that key.
    fn insert_at(&mut self, folded: String, entry: Entry, stamp: u64) {
        let file = entry.file_key();
        if let Some((_, old)) = self.by_key.insert(folded.clone(), (entry, stamp)) {
            self.order.remove(&old);
        }
        self.order.insert(stamp, folded.clone());
        let keys = self.by_file.entry(file).or_default();
        if !keys.contains(&folded) {
            keys.push(folded);
        }
    }

    fn forget(&mut self, folded: &str) {
        let Some((entry, stamp)) = self.by_key.remove(folded) else {
            return;
        };
        self.order.remove(&stamp);
        let file = entry.file_key();
        if let Some(keys) = self.by_file.get_mut(&file) {
            keys.retain(|key| key != folded);
            if keys.is_empty() {
                self.by_file.remove(&file);
            }
        }
    }

    fn trim(&mut self) {
        while self.by_key.len() > RejectedPeerRegistry::MAX_ENTRIES {
            let Some((_, oldest)) = self.order.pop_first() else {
                break;
            };
            self.forget(&oldest);
        }
    }

    fn clear(&mut self) {
        self.by_key.clear();
        self.order.clear();
        self.by_file.clear();
    }

    /// The keys of every entry of one peer's file.
    fn keys_of(&self, file: &str) -> Vec<String> {
        self.by_file.get(file).cloned().unwrap_or_default()
    }
}

impl RejectedPeerRegistry {
    pub const MAX_ENTRIES: usize = 10_000;

    /// Fallback when no settings are supplied, which is only the case in tests. The real value
    /// is Soulseek:RejectedPeerTtlDays, because how long a denial stands is a judgment about
    /// how much a user trusts the verdict, not an invariant.
    pub const DEFAULT_TTL_DAYS: i32 = 30;

    /// A search registers many candidates, so flushing per write would turn one
    /// download into a burst of file writes. Same reasoning as the id registry.
    pub const FLUSH_INTERVAL: Duration = Duration::from_secs(10);

    /// In memory only, with the default TTL.
    pub fn in_memory() -> Self {
        Self::new(None::<PathBuf>, None)
    }

    /// A registry kept at `path` (loaded now; in memory when absent or blank). `ttl_days` is
    /// read at every use, so a settings change applies without a restart; None means
    /// [`Self::DEFAULT_TTL_DAYS`].
    pub fn new(path: Option<impl AsRef<Path>>, ttl_days: Option<Arc<dyn Fn() -> i32 + Send + Sync>>) -> Self {
        Self::with_clock(path, ttl_days, Clock::system())
    }

    /// [`Self::new`] reading the time from `clock`.
    pub fn with_clock(
        path: Option<impl AsRef<Path>>,
        ttl_days: Option<Arc<dyn Fn() -> i32 + Send + Sync>>,
        clock: Clock,
    ) -> Self {
        let path = path
            .map(|p| p.as_ref().to_path_buf())
            .filter(|p| !p.as_os_str().to_string_lossy().trim().is_empty());
        let registry = RejectedPeerRegistry {
            path,
            ttl_days: ttl_days.unwrap_or_else(|| Arc::new(|| Self::DEFAULT_TTL_DAYS)),
            clock,
            lru: Mutex::new(Lru::default()),
            dirty: AtomicBool::new(false),
            flush_lock: Mutex::new(()),
        };
        if registry.path.is_some() {
            registry.load();
        }
        registry
    }

    /// Identity of a candidate: the same pair `SoulseekFileHit` carries and the same pair
    /// `enqueue_download` and `wait_for_completion` already use. Deliberately NOT the
    /// username alone, which would blacklist a whole well-stocked library over one bad rip.
    pub fn make_key(username: Option<&str>, filename: Option<&str>) -> String {
        format!("{}|{}", username.unwrap_or(""), filename.unwrap_or(""))
    }

    /// Pure so the lapse rule can be tested without waiting a month. 0 days never
    /// lapses, which is a real choice for anyone who would rather clear the list by hand.
    pub fn is_expired(rejected_utc: DateTime<Utc>, now_utc: DateTime<Utc>, ttl_days: i32) -> bool {
        ttl_days > 0 && now_utc - rejected_utc >= TimeDelta::days(i64::from(ttl_days))
    }

    pub fn count(&self) -> usize {
        self.lru.lock().by_key.len()
    }

    pub fn deny(&self, username: Option<&str>, filename: Option<&str>, reason: &str, track: &str) {
        self.remember(
            username,
            filename,
            reason,
            track,
            String::new(),
            String::new(),
            None,
        );
    }

    /// A refusal of this peer's file for one song (`scope`): the file is not that song, which
    /// says nothing about any other. `track` is the song in words, for the log. A file with no
    /// decodable audio is refused for every song.
    pub fn deny_for_song(
        &self,
        scope: &SongScope,
        username: Option<&str>,
        filename: Option<&str>,
        reason: &str,
        track: &str,
    ) {
        if reason.contains(NO_DECODABLE_AUDIO) {
            self.deny(username, filename, reason, track);
            return;
        }
        self.remember(
            username,
            filename,
            reason,
            track,
            scope.heart(),
            scope.names(),
            scope.seconds,
        );
    }

    /// Whether this peer's file is refused for the song `scope` names (see `Entry::refuses_for`);
    /// with none, whether it is refused for every song. Read through the file index.
    pub fn is_denied_for_song(
        &self,
        scope: Option<&SongScope>,
        username: Option<&str>,
        filename: Option<&str>,
    ) -> bool {
        self.any_entry(username, filename, |entry| entry.refuses_for(scope))
    }

    /// Whether a heart's or play's gate refused this peer's file for the song `song`, whatever
    /// recording it wanted. Read through the file index.
    pub fn is_denied_for_song_hearts(
        &self,
        song: &str,
        username: Option<&str>,
        filename: Option<&str>,
    ) -> bool {
        let prefix = ordinal_ignore_case_key(&format!("{}|", song.trim()));
        self.any_entry(username, filename, |entry| {
            entry.for_one_heart() && ordinal_ignore_case_key(&entry.heart).starts_with(&prefix)
        })
    }

    /// Whether a standing entry of this peer's file meets `refuses`.
    fn any_entry(
        &self,
        username: Option<&str>,
        filename: Option<&str>,
        refuses: impl Fn(&Entry) -> bool,
    ) -> bool {
        let (Some(username), Some(filename)) = (
            username.filter(|u| !u.is_empty()),
            filename.filter(|f| !f.is_empty()),
        ) else {
            return false;
        };
        let file = ordinal_ignore_case_key(&Self::make_key(Some(username), Some(filename)));
        let keys = self.lru.lock().keys_of(&file);
        keys.iter()
            .any(|key| self.live(key).is_some_and(|entry| refuses(&entry)))
    }

    /// A refusal by one heart's or play's gate: this peer's file is not the recording `r` for the
    /// song `song`, which says nothing about whether it is the song at all. Only heart and play
    /// origins read it ([`Self::is_denied_for_heart`]), so the same file still serves imports and
    /// other people's hearts. A video is remembered under the peer name "youtube".
    pub fn deny_for_heart(
        &self,
        song: &str,
        r: &HeardRecording,
        username: Option<&str>,
        filename: Option<&str>,
        reason: &str,
    ) {
        self.remember(
            username,
            filename,
            reason,
            song,
            heart_scope(song, r),
            String::new(),
            None,
        );
    }

    /// Whether a heart's or play's gate refused this peer's file for the song and this R.
    pub fn is_denied_for_heart(
        &self,
        song: &str,
        r: &HeardRecording,
        username: Option<&str>,
        filename: Option<&str>,
    ) -> bool {
        let (Some(username), Some(filename)) = (
            username.filter(|u| !u.is_empty()),
            filename.filter(|f| !f.is_empty()),
        ) else {
            return false;
        };
        let entry = Entry {
            username: username.to_string(),
            filename: filename.to_string(),
            heart: heart_scope(song, r),
            ..Default::default()
        };
        self.is_denied_key(&ordinal_ignore_case_key(&entry.key()))
    }

    /// Every non-expired filename a heart's or play's gate refused from `username` for `song` and
    /// `r`. Used by YouTube fallback so all previously gate-denied videos are skipped across runs.
    pub fn denied_filenames_for_heart(&self, song: &str, r: &HeardRecording, username: &str) -> Vec<String> {
        self.denied_filenames_for_scope(&heart_scope(song, r), username)
    }

    /// A refusal by a shipped (non-gated) origin's gate, isolated from heart scopes and shared
    /// refusals.
    pub fn deny_for_shipped(
        &self,
        song: &str,
        r: &HeardRecording,
        username: Option<&str>,
        filename: Option<&str>,
        reason: &str,
    ) {
        self.remember(
            username,
            filename,
            reason,
            song,
            shipped_scope(song, r),
            String::new(),
            None,
        );
    }

    /// Whether a shipped (non-gated) origin's gate refused this peer's file for `song` and `r`.
    pub fn is_denied_for_shipped(
        &self,
        song: &str,
        r: &HeardRecording,
        username: Option<&str>,
        filename: Option<&str>,
    ) -> bool {
        let (Some(username), Some(filename)) = (
            username.filter(|u| !u.is_empty()),
            filename.filter(|f| !f.is_empty()),
        ) else {
            return false;
        };
        let entry = Entry {
            username: username.to_string(),
            filename: filename.to_string(),
            heart: shipped_scope(song, r),
            ..Default::default()
        };
        self.is_denied_key(&ordinal_ignore_case_key(&entry.key()))
    }

    /// Every non-expired filename a shipped (non-gated) origin's gate refused from `username`
    /// for `song` and `r`.
    pub fn denied_filenames_for_shipped(
        &self,
        song: &str,
        r: &HeardRecording,
        username: &str,
    ) -> Vec<String> {
        self.denied_filenames_for_scope(&shipped_scope(song, r), username)
    }

    fn denied_filenames_for_scope(&self, scope: &str, username: &str) -> Vec<String> {
        if username.is_empty() {
            return Vec::new();
        }
        let wanted_user = ordinal_ignore_case_key(username);
        let wanted_scope = ordinal_ignore_case_key(scope);
        let now = self.clock.now();
        let ttl = (self.ttl_days)();
        let lru = self.lru.lock();
        let mut out = Vec::new();
        for (entry, _) in lru.by_key.values() {
            if ordinal_ignore_case_key(&entry.username) == wanted_user
                && ordinal_ignore_case_key(&entry.heart) == wanted_scope
                && !Self::is_expired(entry.rejected_utc, now, ttl)
                && !out.contains(&entry.filename)
            {
                out.push(entry.filename.clone());
            }
        }
        out
    }

    fn remember(
        &self,
        username: Option<&str>,
        filename: Option<&str>,
        reason: &str,
        track: &str,
        heart: String,
        song_names: String,
        song_seconds: Option<i32>,
    ) {
        let (Some(username), Some(filename)) = (
            username.filter(|u| !u.is_empty()),
            filename.filter(|f| !f.is_empty()),
        ) else {
            return;
        };
        let entry = Entry {
            username: username.to_string(),
            filename: filename.to_string(),
            reason: reason.to_string(),
            track: track.to_string(),
            rejected_utc: self.clock.now(),
            heart,
            song_names,
            song_seconds,
        };
        let (for_song, for_heart, for_shipped) = (
            entry.for_one_song(),
            entry.for_one_heart(),
            entry.for_one_shipped(),
        );
        {
            let mut lru = self.lru.lock();
            lru.put(ordinal_ignore_case_key(&entry.key()), entry);
            lru.trim();
        }
        self.dirty.store(true, Ordering::SeqCst);
        if for_song {
            info!("Remembering {username} -> {filename} as refused for {track} ({reason})");
        } else if for_heart {
            info!(
                "Remembering {username} -> {filename} as refused for one heart's version of {track} ({reason})"
            );
        } else if for_shipped {
            info!(
                "Remembering {username} -> {filename} as refused for this import/replacement version of {track} ({reason})"
            );
        } else {
            info!("Remembering rejected candidate {username} -> {filename} ({reason})");
        }
    }

    /// Expiry is enforced here rather than by a sweep timer: a container that runs for
    /// months would otherwise honor a lapsed denial forever, which is the exact trap the
    /// TTL exists to avoid. Called from inside the candidate ranking, so it is a dictionary
    /// hit and nothing more.
    pub fn is_denied(&self, username: Option<&str>, filename: Option<&str>) -> bool {
        let (Some(username), Some(filename)) = (
            username.filter(|u| !u.is_empty()),
            filename.filter(|f| !f.is_empty()),
        ) else {
            return false;
        };
        let folded = ordinal_ignore_case_key(&Self::make_key(Some(username), Some(filename)));
        self.is_denied_key(&folded)
    }

    fn is_denied_key(&self, folded: &str) -> bool {
        self.live(folded).is_some()
    }

    /// The entry under `folded` while it stands; a lapsed one is forgotten.
    fn live(&self, folded: &str) -> Option<Entry> {
        let mut lru = self.lru.lock();
        let (entry, _) = lru.by_key.get(folded)?;
        if !Self::is_expired(entry.rejected_utc, self.clock.now(), (self.ttl_days)()) {
            return Some(entry.clone());
        }
        lru.forget(folded);
        drop(lru);
        self.dirty.store(true, Ordering::SeqCst);
        None
    }

    /// Lifts the denial of `username`'s `filename`, and only that one: the user's other files
    /// stay denied. Written at once, as [`Self::clear`] is. True when there was one to lift.
    pub fn allow(&self, username: &str, filename: &str) -> bool {
        if username.is_empty() || filename.is_empty() {
            return false;
        }
        let folded = ordinal_ignore_case_key(&Self::make_key(Some(username), Some(filename)));
        let lifted = {
            let mut lru = self.lru.lock();
            let present = lru.by_key.contains_key(&folded);
            lru.forget(&folded);
            present
        };
        if lifted {
            self.dirty.store(true, Ordering::SeqCst);
            self.flush();
            info!("No longer rejecting {username} -> {filename}");
        }
        lifted
    }

    /// Lifts the refusal of `username`'s `filename` for the one song whose scope is `scope` (as
    /// [`SongScope::heart`] gives it), and no other. Written at once. True when there was one.
    pub fn allow_scoped(&self, username: &str, filename: &str, scope: &str) -> bool {
        if username.is_empty() || filename.is_empty() {
            return false;
        }
        let file = ordinal_ignore_case_key(&Self::make_key(Some(username), Some(filename)));
        let wanted = ordinal_ignore_case_key(scope);
        let lifted = {
            let mut lru = self.lru.lock();
            let keys: Vec<String> = lru
                .keys_of(&file)
                .into_iter()
                .filter(|key| {
                    lru.by_key
                        .get(key)
                        .is_some_and(|(entry, _)| ordinal_ignore_case_key(&entry.heart) == wanted)
                })
                .collect();
            for key in &keys {
                lru.forget(key);
            }
            !keys.is_empty()
        };
        if lifted {
            self.dirty.store(true, Ordering::SeqCst);
            self.flush();
            info!("No longer rejecting {username} -> {filename} for one song");
        }
        lifted
    }

    /// The recovery lever for a wrong denial. Flushes synchronously rather than waiting for
    /// the timer: a user who clears the list and immediately restarts the container must not
    /// get every entry back, which is what "cleared" would otherwise mean for ten seconds.
    pub fn clear(&self) -> usize {
        let removed = {
            let mut lru = self.lru.lock();
            let removed = lru.by_key.len();
            lru.clear();
            removed
        };
        self.dirty.store(true, Ordering::SeqCst);
        self.flush();
        removed
    }

    fn load(&self) {
        let Some(path) = &self.path else { return };
        let result = (|| -> anyhow::Result<()> {
            let Some(text) = state_file::read_text(path)? else {
                return Ok(());
            };
            let entries: Option<Vec<Entry>> = serde_json::from_str(&text)?;
            let Some(entries) = entries else { return Ok(()) };

            let now = self.clock.now();
            // Stored most-recently-used first, so replaying in order rebuilds the same
            // eviction order. A restart is also when lapsed entries get collected.
            let mut lru = self.lru.lock();
            let mut stamp = entries.len() as u64;
            for entry in entries {
                if entry.username.is_empty() || entry.filename.is_empty() {
                    continue;
                }
                if Self::is_expired(entry.rejected_utc, now, (self.ttl_days)()) {
                    continue;
                }
                let folded = ordinal_ignore_case_key(&entry.key());
                match lru.by_key.get_mut(&folded) {
                    Some((existing, _)) => *existing = entry,
                    None => {
                        lru.insert_at(folded, entry, stamp);
                        stamp -= 1;
                    }
                }
            }
            lru.next = lru.order.keys().next_back().map_or(0, |s| s + 1);
            lru.trim();
            let count = lru.by_key.len();
            drop(lru);
            if count > 0 {
                info!("rejected peer registry restored {count} entries");
            }
            Ok(())
        })();
        if let Err(e) = result {
            // A registry that will not load is a cold start, not a failure to boot.
            warn!("rejected peer registry could not be read: {e}");
        }
    }

    /// Writes the list when anything changed since the last write.
    pub fn flush(&self) {
        let Some(path) = &self.path else { return };
        let _flushing = self.flush_lock.lock();
        if !self.dirty.swap(false, Ordering::SeqCst) {
            return;
        }
        let entries: Vec<Entry> = {
            let lru = self.lru.lock();
            lru.order
                .values()
                .rev()
                .filter_map(|k| lru.by_key.get(k).map(|(e, _)| e.clone()))
                .collect()
        };
        if let Err(e) = state_file::save_atomic(path, &octo_core::json::to_string(&entries)) {
            // Best-effort: losing a flush costs the denials since the last one, which is the
            // behavior we had before this existed. It must never take a download down.
            self.dirty.store(true, Ordering::SeqCst);
            warn!("rejected peer registry could not be written: {e}");
        }
    }

    /// The flush timer, as a worker: every [`Self::FLUSH_INTERVAL`], and once more on shutdown.
    pub async fn run_flusher(
        self: Arc<Self>,
        token: tokio_util::sync::CancellationToken,
    ) -> anyhow::Result<()> {
        let registry = self.clone();
        state_file::flush_every(Self::FLUSH_INTERVAL, token, Arc::new(move || registry.flush())).await
    }
}

impl Drop for RejectedPeerRegistry {
    /// The last flush.
    fn drop(&mut self) {
        self.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    const FILE1: &str = r"MyMusic\Mark Morrison\Return of the Mack\05 Return of the Mack.flac";
    const FILE2: &str = r"MyMusic\Mark Morrison\Return of the Mack\06 Horny.flac";

    fn temp_path() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("octo-denylist.json");
        (dir, path)
    }

    #[test]
    fn is_denied_after_deny_blocks_that_exact_peer_and_file() {
        let registry = RejectedPeerRegistry::in_memory();
        registry.deny(
            Some("peer1"),
            Some(FILE1),
            "is a karaoke version",
            "Mark Morrison - Return of the Mack",
        );
        assert!(registry.is_denied(Some("peer1"), Some(FILE1)));
        assert_eq!(registry.count(), 1);
    }

    /// Denying a peer wholesale would blacklist an entire well-stocked library over one bad
    /// rip, which costs far more than the one file it saves.
    #[test]
    fn is_denied_same_peer_different_file_is_still_allowed() {
        let registry = RejectedPeerRegistry::in_memory();
        registry.deny(Some("peer1"), Some(FILE1), "wrong recording", "A - B");
        assert!(!registry.is_denied(Some("peer1"), Some(FILE2)));
        assert!(!registry.is_denied(Some("peer2"), Some(FILE1)));
    }

    /// slskd echoes the peer's own path, and the casing differs between a search response and
    /// a transfer record. Two distinct files on one peer never differ by case alone.
    #[test]
    fn is_denied_casing_varies_between_search_and_transfer_still_matches() {
        let registry = RejectedPeerRegistry::in_memory();
        registry.deny(Some("Peer1"), Some(FILE1), "wrong recording", "A - B");
        assert!(registry.is_denied(Some("peer1"), Some(&FILE1.to_uppercase())));
    }

    /// A deny-list with no expiry turns one false positive into a track that can never be
    /// fetched again, with nothing in the UI saying why.
    #[test]
    fn is_expired_lapses_at_the_configured_age() {
        let now = Utc.with_ymd_and_hms(2026, 9, 15, 12, 0, 0).unwrap();
        for (age, ttl, expired) in [
            (31, 30, true),
            (30, 30, true),
            (29, 30, false),
            (1, 30, false),
            (8, 7, true),
            (6, 7, false),
        ] {
            assert_eq!(
                RejectedPeerRegistry::is_expired(now - TimeDelta::days(age), now, ttl),
                expired,
                "age {age}, ttl {ttl}"
            );
        }
    }

    /// 0 is a real choice, not a disabled feature: it suits anyone who would rather clear the
    /// list by hand than have denials lapse on their own.
    #[test]
    fn is_expired_zero_days_never_lapses() {
        let now = Utc.with_ymd_and_hms(2026, 9, 15, 12, 0, 0).unwrap();
        assert!(!RejectedPeerRegistry::is_expired(
            now - TimeDelta::days(5 * 365),
            now,
            0
        ));
    }

    #[test]
    fn deny_survives_a_restart() {
        let (_dir, path) = temp_path();
        {
            let first = RejectedPeerRegistry::new(Some(&path), None);
            first.deny(Some("peer1"), Some(FILE1), "is a karaoke version", "A - B");
        }
        let second = RejectedPeerRegistry::new(Some(&path), None);
        assert!(second.is_denied(Some("peer1"), Some(FILE1)));
    }

    /// Clearing flushes synchronously. A user who clears the list and immediately restarts the
    /// container must not get every entry back, which is what "cleared" would otherwise mean
    /// for the ten seconds until the coalesced flush fires.
    #[test]
    fn clear_takes_effect_before_the_next_flush_tick() {
        let (_dir, path) = temp_path();
        let first = RejectedPeerRegistry::new(Some(&path), None);
        first.deny(Some("peer1"), Some(FILE1), "wrong recording", "A - B");
        first.deny(Some("peer2"), Some(FILE2), "wrong recording", "A - B");
        assert_eq!(first.clear(), 2);
        // Not dropped: the file must already say so.
        let second = RejectedPeerRegistry::new(Some(&path), None);
        assert_eq!(second.count(), 0);
        drop(first);
    }

    /// A registry that will not load is a cold start, not a failure to boot.
    #[test]
    fn load_unreadable_file_starts_empty_rather_than_throwing() {
        let (_dir, path) = temp_path();
        std::fs::write(&path, "{ this is not the shape we wrote }").expect("writes");
        let registry = RejectedPeerRegistry::new(Some(&path), None);
        assert_eq!(registry.count(), 0);
        assert!(!registry.is_denied(Some("peer1"), Some(FILE1)));
    }

    fn r(ids: &[&str]) -> HeardRecording {
        HeardRecording {
            ids: ids.iter().map(|id| id.to_string()).collect(),
            ..Default::default()
        }
    }

    /// A heart's refusal is its own: it never bars the peer's file for an import (the shared
    /// list), nor for a heart of the same song that wants another recording; the shared list
    /// never reads as a heart's refusal either. Both survive a restart, and the shared list's
    /// lines carry no heart field.
    #[test]
    fn a_hearts_refusal_bars_only_that_song_and_recording() {
        let (_dir, path) = temp_path();
        {
            let first = RejectedPeerRegistry::new(Some(&path), None);
            first.deny_for_heart(
                "song-1",
                &r(&["rec-2009"]),
                Some("peer1"),
                Some(FILE1),
                "another mix",
            );
            first.deny(Some("peer2"), Some(FILE2), "is a karaoke version", "A - B");
            assert!(first.is_denied_for_heart("song-1", &r(&["REC-2009"]), Some("peer1"), Some(FILE1)));
            assert!(
                !first.is_denied(Some("peer1"), Some(FILE1)),
                "imports still take it"
            );
            assert!(!first.is_denied_for_heart("song-1", &r(&["rec-2015"]), Some("peer1"), Some(FILE1)));
            assert!(!first.is_denied_for_heart("song-2", &r(&["rec-2009"]), Some("peer1"), Some(FILE1)));
            assert!(!first.is_denied_for_heart("song-1", &r(&["rec-2009"]), Some("peer2"), Some(FILE2)));
        }
        let text = std::fs::read_to_string(&path).expect("written");
        assert_eq!(text.matches("\"Heart\"").count(), 1, "{text}");
        let second = RejectedPeerRegistry::new(Some(&path), None);
        assert!(second.is_denied_for_heart("song-1", &r(&["rec-2009"]), Some("peer1"), Some(FILE1)));
        assert!(!second.is_denied(Some("peer1"), Some(FILE1)));
        assert!(second.is_denied(Some("peer2"), Some(FILE2)));
    }

    #[test]
    fn deny_blank_peer_or_file_is_ignored() {
        let registry = RejectedPeerRegistry::in_memory();
        registry.deny(Some(""), Some(FILE1), "r", "t");
        registry.deny(Some("peer1"), Some(""), "r", "t");
        registry.deny(None, Some(FILE1), "r", "t");
        assert_eq!(registry.count(), 0);
        assert!(!registry.is_denied(Some(""), Some(FILE1)));
    }

    // ---- Refusals for one song ------------------------------------------------------------

    fn started(id: &str) -> SongScope {
        SongScope::of(
            "soulseek",
            id,
            "Drake",
            "Started",
            Some("Nothing Was the Same"),
            Some(180),
        )
    }

    fn karma() -> SongScope {
        SongScope::of(
            "soulseek",
            "id-karma",
            "Maignardi",
            "Karma",
            Some("Single"),
            Some(200),
        )
    }

    /// The entries indexed by file, counted.
    fn indexed(registry: &RejectedPeerRegistry) -> usize {
        registry.lru.lock().by_file.values().map(Vec::len).sum()
    }

    /// A file refused for one song stays allowed for every other song, and for a reader that names
    /// no song; one with no decodable audio is refused for every song.
    #[test]
    fn song_scoped_memory_is_per_song() {
        let registry = RejectedPeerRegistry::in_memory();
        registry.deny_for_song(
            &karma(),
            Some("peer1"),
            Some(FILE1),
            "is 'Taylor Swift - Karma'",
            "Maignardi - Karma",
        );
        assert!(registry.is_denied_for_song(Some(&karma()), Some("peer1"), Some(FILE1)));
        assert!(!registry.is_denied_for_song(Some(&started("id-started")), Some("peer1"), Some(FILE1)));
        assert!(!registry.is_denied_for_song(None, Some("peer1"), Some(FILE1)));
        assert!(!registry.is_denied(Some("peer1"), Some(FILE1)));
        registry.deny_for_song(
            &karma(),
            Some("peer2"),
            Some(FILE2),
            "delivered a file with no decodable audio",
            "Maignardi - Karma",
        );
        assert!(registry.is_denied_for_song(Some(&started("id-started")), Some("peer2"), Some(FILE2)));
    }

    /// Two songs' refusals of one file are two entries, and the same refusal again is still one.
    #[test]
    fn song_scoped_memory_keeps_an_entry_per_song() {
        let registry = RejectedPeerRegistry::in_memory();
        for _ in 0..2 {
            registry.deny_for_song(
                &karma(),
                Some("peer1"),
                Some(FILE1),
                "is 'Taylor Swift - Karma'",
                "Maignardi - Karma",
            );
            registry.deny_for_song(
                &started("id-started"),
                Some("peer1"),
                Some(FILE1),
                "is 'Drake - Hold On'",
                "Drake - Started",
            );
        }
        assert_eq!(registry.count(), 2);
        assert!(registry.is_denied_for_song(Some(&karma()), Some("peer1"), Some(FILE1)));
        assert!(registry.is_denied_for_song(Some(&started("id-started")), Some("peer1"), Some(FILE1)));
    }

    /// Entries an earlier release wrote, for every song, read as refusals for the song their saved
    /// track names; one that refused names in another script than its track is skipped, and one of
    /// a file with no decodable audio stands for every song.
    #[test]
    fn song_scoped_memory_reads_old_entries_by_their_track() {
        let registry = RejectedPeerRegistry::in_memory();
        registry.deny(
            Some("peer1"),
            Some(FILE1),
            "is 'Drake - Hold On'",
            "Drake - Started",
        );
        assert!(registry.is_denied_for_song(Some(&started("id-1")), Some("peer1"), Some(FILE1)));
        assert!(!registry.is_denied_for_song(Some(&karma()), Some("peer1"), Some(FILE1)));
        let odori = SongScope::of(
            "soulseek",
            "id-odori",
            "Yuki Chiba",
            "Odoritakunaru",
            None,
            Some(163),
        );
        registry.deny(
            Some("peer2"),
            Some(FILE2),
            "is '千葉雄喜 - 踊りたくなる'",
            "Yuki Chiba - Odoritakunaru",
        );
        assert!(!registry.is_denied_for_song(Some(&odori), Some("peer2"), Some(FILE2)));
        registry.deny(
            Some("peer3"),
            Some(FILE1),
            "delivered a file with no decodable audio",
            "Drake - Started",
        );
        assert!(registry.is_denied_for_song(Some(&odori), Some("peer3"), Some(FILE1)));
    }

    /// What an earlier release reads of a refusal for one song: neither its shared list nor a
    /// heart's refusal matches it, so going back a release forgets it rather than refusing the file
    /// for every song. Its line carries the scope, the names and the length.
    #[test]
    fn song_scoped_memory_never_matches_in_an_older_build() {
        let (_dir, path) = temp_path();
        {
            let registry = RejectedPeerRegistry::new(Some(&path), None);
            registry.deny_for_song(
                &started("id-1"),
                Some("peer1"),
                Some(FILE1),
                "is 'Drake - Hold On'",
                "Drake - Started",
            );
            assert!(!registry.is_denied(Some("peer1"), Some(FILE1)));
            assert!(!registry.is_denied_for_heart("id-1", &r(&[]), Some("peer1"), Some(FILE1)));
            assert!(!registry.is_denied_for_heart("scope", &r(&[]), Some("peer1"), Some(FILE1)));
        }
        let text = std::fs::read_to_string(&path).expect("written");
        assert!(text.contains("\"Heart\":\"scope|"), "{text}");
        assert!(text.contains("\"SongNames\""), "{text}");
        assert!(text.contains("\"SongSeconds\":180"), "{text}");
        let again = RejectedPeerRegistry::new(Some(&path), None);
        assert!(again.is_denied_for_song(Some(&started("id-1")), Some("peer1"), Some(FILE1)));
    }

    /// Put back of one song's refusal lifts that entry only; an older Put back with no scope lifts
    /// the file's refusal for every song, as before.
    #[test]
    fn put_back_lifts_one_scope() {
        let registry = RejectedPeerRegistry::in_memory();
        let teardrop = SongScope::of(
            "soulseek",
            "id-teardrop",
            "Massive Attack",
            "Teardrop",
            Some("Mezzanine"),
            Some(330),
        );
        registry.deny_for_song(
            &teardrop,
            Some("peer1"),
            Some(FILE1),
            "reported as the wrong song by alice",
            "Massive Attack - Teardrop",
        );
        registry.deny_for_song(
            &started("id-started"),
            Some("peer1"),
            Some(FILE1),
            "is 'Drake - Hold On'",
            "Drake - Started",
        );
        registry.deny(
            Some("peer1"),
            Some(FILE2),
            "reported as the wrong song by alice",
            "Massive Attack - Angel",
        );
        assert!(!registry.allow_scoped("peer1", FILE1, &SongScope::named("A", "B", None, None).heart()));
        assert!(registry.allow_scoped("peer1", FILE1, &teardrop.heart()));
        assert!(!registry.is_denied_for_song(Some(&teardrop), Some("peer1"), Some(FILE1)));
        assert!(registry.is_denied_for_song(Some(&started("id-started")), Some("peer1"), Some(FILE1)));
        assert!(registry.allow("peer1", FILE2));
        assert!(!registry.is_denied(Some("peer1"), Some(FILE2)));
        assert!(registry.is_denied_for_song(Some(&started("id-started")), Some("peer1"), Some(FILE1)));
    }

    /// Old entries are read through the index and flushed exactly as they were read.
    #[test]
    fn old_refusals_flush_as_read() {
        let (_dir, path) = temp_path();
        let text = std::fs::read_to_string(FIXTURE).expect("the fixture is in the repo");
        std::fs::write(&path, &text).expect("writes");
        let at = Utc.with_ymd_and_hms(2026, 10, 4, 0, 0, 0).unwrap();
        {
            let registry = RejectedPeerRegistry::with_clock(Some(&path), None, Clock::fixed(at));
            let file = "@@abcde\\Music\\Björk\\Homogenic\\05 - Jóga.flac";
            let joga = SongScope::named("Björk", "Jóga", None, None);
            let bachelorette = SongScope::named("Björk", "Bachelorette", None, None);
            assert!(registry.is_denied_for_song(Some(&joga), Some("vinyl_rips_4u"), Some(file)));
            assert!(!registry.is_denied_for_song(Some(&bachelorette), Some("vinyl_rips_4u"), Some(file)));
            registry.dirty.store(true, Ordering::SeqCst);
        }
        assert_eq!(
            std::fs::read_to_string(&path).expect("reads"),
            text.trim_end_matches('\n')
        );
    }

    /// The names key matches another id of the song only when both lengths are known and fit.
    #[test]
    fn the_names_scope_needs_both_lengths() {
        let registry = RejectedPeerRegistry::in_memory();
        registry.deny_for_song(
            &started("id-a"),
            Some("peer1"),
            Some(FILE1),
            "is 'Drake - Hold On'",
            "Drake - Started",
        );
        assert!(registry.is_denied_for_song(Some(&started("id-b")), Some("peer1"), Some(FILE1)));
        let unknown = SongScope {
            seconds: None,
            ..started("id-b")
        };
        assert!(!registry.is_denied_for_song(Some(&unknown), Some("peer1"), Some(FILE1)));
        let apart = SongScope {
            seconds: Some(240),
            ..started("id-b")
        };
        assert!(!registry.is_denied_for_song(Some(&apart), Some("peer1"), Some(FILE1)));
        let no_length = SongScope {
            seconds: None,
            ..started("id-c")
        };
        registry.deny_for_song(
            &no_length,
            Some("peer2"),
            Some(FILE2),
            "is 'Drake - Hold On'",
            "Drake - Started",
        );
        assert!(registry.is_denied_for_song(Some(&no_length), Some("peer2"), Some(FILE2)));
        assert!(!registry.is_denied_for_song(Some(&started("id-d")), Some("peer2"), Some(FILE2)));
    }

    /// Every entry is found through its file, and the index stays right through a put again,
    /// `allow`, `allow_scoped`, expiry, trimming and `clear`.
    #[test]
    fn refusals_are_found_through_the_file_index() {
        let registry = RejectedPeerRegistry::in_memory();
        registry.deny(
            Some("peer1"),
            Some(FILE1),
            "is a karaoke version",
            "Drake - Started",
        );
        registry.deny_for_song(
            &started("id-1"),
            Some("peer1"),
            Some(FILE1),
            "is 'Drake - Hold On'",
            "Drake - Started",
        );
        registry.deny_for_heart("id-1", &r(&["rec-1"]), Some("peer1"), Some(FILE1), "another mix");
        assert_eq!(registry.count(), 3);
        assert_eq!(indexed(&registry), 3);
        assert_eq!(registry.lru.lock().by_file.len(), 1);
        registry.deny_for_song(
            &started("id-1"),
            Some("peer1"),
            Some(FILE1),
            "is 'Drake - Hold On'",
            "Drake - Started",
        );
        assert_eq!(indexed(&registry), 3);
        assert!(registry.allow("peer1", FILE1));
        assert_eq!(indexed(&registry), 2);
        assert!(registry.allow_scoped("peer1", FILE1, &started("id-1").heart()));
        assert_eq!(indexed(&registry), 1);
        assert_eq!(registry.clear(), 1);
        assert_eq!(indexed(&registry), 0);
        assert!(registry.lru.lock().by_file.is_empty());

        let start = Utc.with_ymd_and_hms(2026, 10, 1, 0, 0, 0).unwrap();
        let now = Arc::new(Mutex::new(start));
        let clock = {
            let now = now.clone();
            Clock::new(move || *now.lock())
        };
        let lapsing = RejectedPeerRegistry::with_clock(None::<PathBuf>, None, clock);
        lapsing.deny_for_song(
            &started("id-1"),
            Some("peer1"),
            Some(FILE1),
            "is 'Drake - Hold On'",
            "Drake - Started",
        );
        *now.lock() = start + TimeDelta::days(30);
        assert!(!lapsing.is_denied_for_song(Some(&started("id-1")), Some("peer1"), Some(FILE1)));
        assert_eq!(indexed(&lapsing), 0);

        let full = RejectedPeerRegistry::in_memory();
        for n in 0..=RejectedPeerRegistry::MAX_ENTRIES {
            full.deny_for_song(
                &started("id-1"),
                Some("peer1"),
                Some(&format!("file-{n}.flac")),
                "is 'Drake - Hold On'",
                "Drake - Started",
            );
        }
        assert_eq!(full.count(), RejectedPeerRegistry::MAX_ENTRIES);
        assert_eq!(indexed(&full), RejectedPeerRegistry::MAX_ENTRIES);
        assert!(!full.is_denied_for_song(Some(&started("id-1")), Some("peer1"), Some("file-0.flac")));
    }

    /// A heart's refusal keeps its key (the song's id and the recording wanted), is read by the
    /// song's hearts whatever recording they want, and never by a song's shipped checks.
    #[test]
    fn heart_refusals_keep_their_key() {
        let registry = RejectedPeerRegistry::in_memory();
        registry.deny_for_heart(
            "song-1",
            &r(&["rec-2009"]),
            Some("youtube"),
            Some("VIDEO1"),
            "another mix",
        );
        let key = registry
            .lru
            .lock()
            .by_key
            .keys()
            .next()
            .cloned()
            .expect("one entry");
        assert!(
            key.starts_with(&ordinal_ignore_case_key("heart|song-1|rec-2009|")),
            "{key}"
        );
        assert!(registry.is_denied_for_song_hearts("song-1", Some("youtube"), Some("VIDEO1")));
        assert!(!registry.is_denied_for_song_hearts("song-2", Some("youtube"), Some("VIDEO1")));
        assert!(!registry.is_denied_for_song(Some(&started("song-1")), Some("youtube"), Some("VIDEO1")));
        assert!(registry.is_denied_for_heart("song-1", &r(&["rec-2009"]), Some("youtube"), Some("VIDEO1")));
    }

    /// Shipped-origin (import/replacement/pick) gate denials live in their own scope disjoint from
    /// heart scopes and shared denials, and are counted in `count()`.
    #[test]
    fn shipped_gate_denials_are_isolated_from_heart_and_shared_scopes_and_counted() {
        let registry = RejectedPeerRegistry::in_memory();
        let rec = r(&["rec-started"]);
        registry.deny_for_shipped(
            "song-1",
            &rec,
            Some("wrongpeer"),
            Some(FILE1),
            "another recording",
        );
        assert_eq!(registry.count(), 1);
        assert!(registry.is_denied_for_shipped("song-1", &rec, Some("wrongpeer"), Some(FILE1)));
        assert_eq!(
            registry.denied_filenames_for_shipped("song-1", &rec, "wrongpeer"),
            vec![FILE1.to_string()]
        );
        // Never leaks into shared, song, or heart scopes.
        assert!(!registry.is_denied(Some("wrongpeer"), Some(FILE1)));
        assert!(!registry.is_denied_for_song(Some(&started("song-1")), Some("wrongpeer"), Some(FILE1)));
        assert!(!registry.is_denied_for_heart("song-1", &rec, Some("wrongpeer"), Some(FILE1)));
        assert!(!registry.is_denied_for_song_hearts("song-1", Some("wrongpeer"), Some(FILE1)));

        // Conversely, a strict heart refusal never denies the peer for a shipped import.
        registry.deny_for_heart("song-1", &rec, Some("heartpeer"), Some(FILE2), "no entry");
        assert!(!registry.is_denied_for_shipped("song-1", &rec, Some("heartpeer"), Some(FILE2)));
        assert!(
            registry
                .denied_filenames_for_shipped("song-1", &rec, "heartpeer")
                .is_empty()
        );
        assert_eq!(registry.count(), 2);
    }

    // ---- The state file and lapsed denials ----------------------------------------------

    const FIXTURE: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/rust-migration/fixtures/state/rejected-peers.json"
    );

    #[test]
    fn the_fixture_round_trips_byte_for_byte() {
        let text = std::fs::read_to_string(FIXTURE).expect("the fixture is in the repo");
        let entries: Vec<Entry> = serde_json::from_str(&text).expect("the fixture reads");
        assert_eq!(entries.len(), 2);
        assert_eq!(octo_core::json::to_string(&entries), text.trim_end_matches('\n'));
    }

    #[test]
    fn a_load_keeps_live_entries_in_order_and_drops_lapsed_ones() {
        let (_dir, path) = temp_path();
        let text = std::fs::read_to_string(FIXTURE).expect("the fixture is in the repo");
        std::fs::write(&path, &text).expect("writes");

        // Both live: written back unchanged.
        let at = Utc.with_ymd_and_hms(2026, 10, 4, 0, 0, 0).unwrap();
        {
            let registry = RejectedPeerRegistry::with_clock(Some(&path), None, Clock::fixed(at));
            assert_eq!(registry.count(), 2);
            registry.dirty.store(true, Ordering::SeqCst);
        }
        assert_eq!(
            std::fs::read_to_string(&path).expect("reads"),
            text.trim_end_matches('\n')
        );

        // A 5-day TTL, read live: the 2026-09-28 entry has lapsed at load.
        let ttl: Arc<dyn Fn() -> i32 + Send + Sync> = Arc::new(|| 5);
        let registry = RejectedPeerRegistry::with_clock(Some(&path), Some(ttl), Clock::fixed(at));
        assert_eq!(registry.count(), 1);
        assert!(registry.is_denied(
            Some("VINYL_RIPS_4U"),
            Some("@@abcde\\Music\\Björk\\Homogenic\\05 - Jóga.flac")
        ));
    }

    #[test]
    fn a_lapsed_denial_is_forgotten_when_asked_about() {
        let start = Utc.with_ymd_and_hms(2026, 10, 1, 0, 0, 0).unwrap();
        let now = Arc::new(Mutex::new(start));
        let clock = {
            let now = now.clone();
            Clock::new(move || *now.lock())
        };
        let registry = RejectedPeerRegistry::with_clock(None::<PathBuf>, None, clock);
        registry.deny(Some("peer1"), Some(FILE1), "r", "t");
        *now.lock() = start + TimeDelta::days(29);
        assert!(registry.is_denied(Some("peer1"), Some(FILE1)));
        *now.lock() = start + TimeDelta::days(30);
        assert!(!registry.is_denied(Some("peer1"), Some(FILE1)));
        assert_eq!(registry.count(), 0);
    }

    #[test]
    fn denied_filenames_for_heart_lists_all_live_videos_for_one_song_and_r() {
        let start = Utc.with_ymd_and_hms(2026, 10, 1, 0, 0, 0).unwrap();
        let now = Arc::new(Mutex::new(start));
        let clock = {
            let now = now.clone();
            Clock::new(move || *now.lock())
        };
        let registry = RejectedPeerRegistry::with_clock(None::<PathBuf>, None, clock);
        let r1 = HeardRecording {
            ids: vec!["rec-1".into()],
            ..Default::default()
        };
        let r2 = HeardRecording {
            ids: vec!["rec-2".into()],
            ..Default::default()
        };
        registry.deny_for_heart("song-1", &r1, Some("youtube"), Some("vidA"), "no match");
        registry.deny_for_heart("song-1", &r1, Some("youtube"), Some("vidB"), "no match");
        registry.deny_for_heart("song-1", &r2, Some("youtube"), Some("vidC"), "other r");
        registry.deny_for_heart("song-2", &r1, Some("youtube"), Some("vidD"), "other song");
        registry.deny_for_heart("song-1", &r1, Some("peer1"), Some("file.mp3"), "other peer");
        let mut found = registry.denied_filenames_for_heart("song-1", &r1, "youtube");
        found.sort();
        assert_eq!(found, vec!["vidA".to_string(), "vidB".to_string()]);
        *now.lock() = start + TimeDelta::days(30);
        assert!(
            registry
                .denied_filenames_for_heart("song-1", &r1, "youtube")
                .is_empty()
        );
    }
}
