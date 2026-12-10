//! Wanted: each person's watched artists, release requests ("Get it when it's out"), hearts on
//! their way and what failed, with the actions that change them and the steps the release worker
//! runs. Every outside answer comes through a [`WantedWorld`], so the rules run the same against
//! fakes in tests.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::NaiveDate;
use octo_core::common::song_identity::SongIdentity;
use octo_core::fingerprint::music_brainz_client::is_mbid;
use octo_store::{Store, StoreError};
use serde_json::{Value, json};
use tracing::warn;

use crate::services::common::acquisition_tracker::key_of;
use crate::services::family::request_service::NO_REQUESTS_MESSAGE;
use crate::services::fingerprint::music_brainz_client::wanted::{
    ArtistChoice, ArtistNow, GroupFact, MbAnswer,
};
use crate::services::user_data::wanted_store::{
    self as rows, DatePrecision, Failure, FailureKind, Inserted, Matched, Origin, ReleaseFact, Request,
    SourceKind, WantedState, Watch, Watched,
};

pub const DAY_MS: i64 = 86_400_000;
/// How long a released request keeps being tried before it stops by itself.
pub const GIVE_UP_AFTER_MS: i64 = 30 * DAY_MS;
/// How far a store's date may sit outside MusicBrainz's and still be the same release.
pub const DATE_SLACK_DAYS: i64 = 7;
/// How many tracks a store album may differ by and still be the same release.
pub const TRACK_SLACK: i32 = 2;
/// Released this recently, a group shows under its artist as new.
pub const RECENT_MS: i64 = 90 * DAY_MS;
/// The most artists the watch picker shows.
pub const FIND_LIMIT: usize = 10;

pub const NOT_ARTIST_ID: &str = "That is not a MusicBrainz artist id.";
pub const ACCOUNTS_UNREAD: &str = "Octo couldn't read the account list just now. Try again in a moment.";
pub const NOT_RELEASE_ID: &str = "That is not a MusicBrainz release id.";
pub const CLEAN_ONLY_WORDS: &str =
    "This album is marked explicit, and this account plays clean versions only.";

#[derive(Debug, thiserror::Error)]
pub enum WantedError {
    /// The person asked for something Wanted does not take, with the words they read.
    #[error("{0}")]
    Refused(String),
    /// Not allowed for this account, with the words they read.
    #[error("{0}")]
    NotAllowed(String),
    #[error("That was not found.")]
    NotFound,
    /// A Retry on an item that is gone or no longer stopped: the list the person saw is old.
    #[error("This changed. Refresh to see it now.")]
    Changed,
    #[error("MusicBrainz is busy. Try again in a moment.")]
    Busy,
    #[error("Octo couldn't save that just now. Try again in a moment.")]
    Store,
}

impl WantedError {
    /// The Subsonic error code the answer carries.
    pub fn code(&self) -> i32 {
        match self {
            WantedError::Refused(_) => 10,
            WantedError::NotAllowed(_) => 50,
            WantedError::NotFound | WantedError::Changed => 70,
            WantedError::Busy | WantedError::Store => 0,
        }
    }
}

impl From<StoreError> for WantedError {
    fn from(error: StoreError) -> Self {
        warn!("Wanted could not reach its saved rows: {error}");
        WantedError::Store
    }
}

// ── Dates (UTC calendar days) ────────────────────────────────────────

fn ymd(date: &str) -> (i32, u32, u32) {
    let mut parts = date.trim().split('-');
    let year = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    let month = parts.next().and_then(|p| p.parse().ok()).unwrap_or(1);
    let day = parts.next().and_then(|p| p.parse().ok()).unwrap_or(1);
    (year, month, day)
}

fn utc_ms(year: i32, month: u32, day: u32) -> Option<i64> {
    NaiveDate::from_ymd_opt(year, month, day)
        .and_then(|date| date.and_hms_opt(0, 0, 0))
        .map(|start| start.and_utc().timestamp_millis())
}

/// The first instant of the date's day, month or year, in UTC.
pub fn period_start_ms(date: &str, precision: DatePrecision) -> Option<i64> {
    let (year, month, day) = ymd(date);
    match precision {
        DatePrecision::Day => utc_ms(year, month, day),
        DatePrecision::Month => utc_ms(year, month, 1),
        DatePrecision::Year => utc_ms(year, 1, 1),
        DatePrecision::Unknown => None,
    }
}

/// The instant the date's day, month or year is over, in UTC.
pub fn period_end_ms(date: &str, precision: DatePrecision) -> Option<i64> {
    let (year, month, day) = ymd(date);
    match precision {
        DatePrecision::Day => utc_ms(year, month, day).map(|start| start + DAY_MS),
        DatePrecision::Month if month == 12 => utc_ms(year + 1, 1, 1),
        DatePrecision::Month => utc_ms(year, month + 1, 1),
        DatePrecision::Year => utc_ms(year + 1, 1, 1),
        DatePrecision::Unknown => None,
    }
}

pub fn next_day_start_ms(now: i64) -> i64 {
    (now.div_euclid(DAY_MS) + 1) * DAY_MS
}

/// When `mbid` is checked next: tomorrow, at a time of day its id picks, so checks spread over
/// the day.
pub fn day_slot_ms(mbid: &str, now: i64) -> i64 {
    next_day_start_ms(now) + (fnv1a(mbid) % DAY_MS as u64) as i64
}

fn fnv1a(text: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn year_of(date: &str) -> i32 {
    ymd(date).0
}

/// Out by `now`: its period is over, or its date is not known.
fn released(request: &Request, now: i64) -> bool {
    period_end_ms(&request.date, request.precision).is_none_or(|end| now >= end)
}

/// When a request that keeps failing stops by itself: 30 days after its period ends, or after its
/// last Retry.
fn gives_up_at(request: &Request) -> i64 {
    let base = period_end_ms(&request.date, request.precision).unwrap_or(request.created_utc);
    base.max(request.retry_utc.unwrap_or(i64::MIN)) + GIVE_UP_AFTER_MS
}

/// A new request's state: waiting until its period is over, else looked for in stores.
pub fn first_state(fact: &ReleaseFact, now: i64) -> WantedState {
    if period_end_ms(&fact.date, fact.precision).is_some_and(|end| now < end) {
        WantedState::Waiting
    } else {
        WantedState::NotOnProviderYet
    }
}

// ── What the world answers ───────────────────────────────────────────

/// One album a store lists for an artist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderAlbum {
    pub id: String,
    pub title: String,
    pub artist: String,
    /// "2026-12-08" as the store lists it.
    pub release_date: Option<String>,
    pub track_count: i32,
    pub explicit: Option<bool>,
}

/// One ListenBrainz fresh release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FreshRelease {
    pub rg_mbid: String,
    pub title: String,
    pub artist_credit: String,
    pub artist_mbids: Vec<String>,
    pub date: String,
    pub primary_type: String,
    pub secondary_type: Option<String>,
}

/// How a person's downloads go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    /// Straight into the shared library, through an album hold.
    Hold,
    /// Through Family requests.
    Family {
        save_only: bool,
        clean_only: bool,
        weekly_limit: u32,
        used: u32,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HereAnswer {
    Here,
    NotHere,
    Unknown,
    /// Only the person's own sign-in can say (Navidrome sees several music folders, or Octo has
    /// no scan account): never "here" from the worker; the person's next signed-in call asks.
    AskAsPerson,
    /// Navidrome refused the sign-in it was asked with (a readable answer whose status is not
    /// ok). Only a search as the person answers this; the scan account's refusal is Unknown.
    Refused,
}

/// What one Subsonic call as the person got back.
#[derive(Debug, Clone, PartialEq)]
pub enum Asked {
    /// A readable answer whose status is ok.
    Answer(Value),
    /// A readable answer whose status is not ok: Navidrome refused the sign-in.
    Refused,
    /// No readable answer: the relay failed, or the body was not Subsonic JSON.
    NoAnswer,
}

impl Asked {
    /// A Subsonic JSON body read as an answer, a refusal or neither.
    pub fn of_body(body: &[u8]) -> Asked {
        let Ok(doc) = serde_json::from_slice::<Value>(body) else {
            return Asked::NoAnswer;
        };
        match doc.pointer("/subsonic-response/status").and_then(Value::as_str) {
            Some("ok") => Asked::Answer(doc),
            // Only a sign-in or permission error is a refusal of the person. Any other error
            // (an album gone since the search, a bad parameter) says nothing about them.
            Some(_) => match doc
                .pointer("/subsonic-response/error/code")
                .and_then(Value::as_i64)
            {
                Some(40..=44 | 50) => Asked::Refused,
                _ => Asked::NoAnswer,
            },
            None => Asked::NoAnswer,
        }
    }
}

/// The most held "here" questions one signed-in call settles as the person.
pub const PERSON_SEARCHES: i64 = 10;
/// How long a person's own call waits for their "here" answer before the request is held.
pub const PERSON_WAIT: Duration = Duration::from_secs(3);
/// A person's held questions are settled at most once in this long.
pub const PERSON_SETTLE_GAP_MS: i64 = 60_000;

/// Navidrome asked as the signed-in person, with the sign-in their own request carried, so the
/// answer covers exactly the libraries they can see.
#[async_trait]
pub trait PersonSearch: Send + Sync {
    /// Whose sign-in this is; only their own requests are asked about with it.
    fn user(&self) -> &str;
    async fn album_here(&self, artist: &str, title: &str, year: i32) -> HereAnswer;
    /// One Subsonic call (`endpoint` such as "search3", with `query`) as the person, for the
    /// album-heart check (7.58). A search that only answers `album_here` has no such call.
    async fn ask(&self, _endpoint: &str, _query: &[(&str, String)]) -> Asked {
        Asked::NoAnswer
    }
}

/// Who has held "here" questions, and when each was last settled, in memory, so any signed-in
/// call checks it with one map lookup.
#[derive(Default)]
pub struct PersonAsks {
    people: parking_lot::Mutex<HashMap<String, PersonAsk>>,
}

#[derive(Debug, Clone, Copy, Default)]
struct PersonAsk {
    /// Wanted requests are held for the person.
    pending: bool,
    /// Album hearts are held for the person (7.58).
    hearts: bool,
    last_ms: Option<i64>,
}

impl PersonAsks {
    fn prune_stale_locked(people: &mut HashMap<String, PersonAsk>, now: i64) {
        people.retain(|_, ask| {
            if !(ask.pending || ask.hearts)
                && ask
                    .last_ms
                    .is_some_and(|last| now.saturating_sub(last) >= PERSON_SETTLE_GAP_MS)
            {
                return false;
            }
            ask.pending || ask.hearts || ask.last_ms.is_some()
        });
    }

    /// `user` has a held question.
    pub fn mark(&self, user: &str) {
        self.people.lock().entry(user.to_lowercase()).or_default().pending = true;
    }

    /// After a settle: whether `user` still has held questions.
    pub fn set_pending(&self, user: &str, pending: bool) {
        let key = user.to_lowercase();
        let mut people = self.people.lock();
        if pending {
            people.entry(key).or_default().pending = true;
        } else if let Some(ask) = people.get_mut(&key) {
            ask.pending = false;
            if !ask.hearts && ask.last_ms.is_none() {
                people.remove(&key);
            }
        }
    }

    /// Whether `user` has album hearts held for their own sign-in.
    pub fn set_hearts(&self, user: &str, held: bool) {
        let key = user.trim().to_lowercase();
        let mut people = self.people.lock();
        if held {
            people.entry(key).or_default().hearts = true;
        } else if let Some(ask) = people.get_mut(&key) {
            ask.hearts = false;
            if !ask.pending && ask.last_ms.is_none() {
                people.remove(&key);
            }
        }
    }

    /// Removes all in-memory settle tracking for a deleted user.
    pub fn clear_user(&self, user: &str) {
        self.people.lock().remove(&user.trim().to_lowercase());
    }

    /// Number of users currently tracked for in-memory settle checks.
    pub fn len(&self) -> usize {
        self.people.lock().len()
    }

    /// Whether no users are currently tracked for in-memory settle checks.
    pub fn is_empty(&self) -> bool {
        self.people.lock().is_empty()
    }

    /// The store's list of people with held questions, read at each worker pass.
    pub fn replace(&self, users: &[String], now: i64) {
        let wanted: HashSet<String> = users.iter().map(|u| u.to_lowercase()).collect();
        let mut people = self.people.lock();
        for (name, ask) in people.iter_mut() {
            ask.pending = wanted.contains(name);
        }
        for name in wanted {
            people.entry(name).or_default().pending = true;
        }
        Self::prune_stale_locked(&mut people, now);
    }

    /// Whether `user`'s held questions should be settled now: some are held and the last settle
    /// was [`PERSON_SETTLE_GAP_MS`] or more ago. When so, `now` is noted and the previous time is
    /// answered, for [`PersonAsks::give_back`].
    pub fn take_due(&self, user: &str, now: i64) -> Option<Option<i64>> {
        let mut people = self.people.lock();
        Self::prune_stale_locked(&mut people, now);
        let ask = people.get_mut(&user.to_lowercase())?;
        if !(ask.pending || ask.hearts) || ask.last_ms.is_some_and(|last| now - last < PERSON_SETTLE_GAP_MS) {
            return None;
        }
        Some(ask.last_ms.replace(now))
    }

    /// A settle Navidrome refused (a forged or wrong sign-in) gives its turn back.
    pub fn give_back(&self, user: &str, previous: Option<i64>) {
        let key = user.to_lowercase();
        let mut people = self.people.lock();
        if let Some(ask) = people.get_mut(&key) {
            ask.last_ms = previous;
            if !ask.pending && !ask.hearts && ask.last_ms.is_none() {
                people.remove(&key);
            }
        }
    }

    /// A settle taken with [`PersonAsks::take_due`] is over: a refused sign-in gives the turn back,
    /// so it cannot keep the person's real calls from settling. A timeout or a slow server keeps
    /// it: the next settle waits [`PERSON_SETTLE_GAP_MS`].
    pub fn end_settle(&self, user: &str, previous: Option<i64>, refused: bool) {
        if refused {
            self.give_back(user, previous);
        }
    }
}

/// What one settle as the person did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PersonSettle {
    /// Requests that turned "here".
    pub here: usize,
    /// Navidrome refused the person's sign-in; the settle stopped there.
    pub refused: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FamilyState {
    Pending,
    Approved,
    Declined,
    Cancelled,
    Done,
    AlreadyShared,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FamilyAnswer {
    pub id: String,
    pub state: FamilyState,
    pub why: String,
}

/// What a Family request's state does to the release request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Next {
    Set(WantedState, String),
    Remove,
}

pub fn family_next(answer: &FamilyAnswer) -> Next {
    match answer.state {
        FamilyState::Pending => Next::Set(WantedState::WaitingApproval, String::new()),
        FamilyState::Approved => Next::Set(WantedState::Getting, String::new()),
        FamilyState::Declined => Next::Set(WantedState::Declined, answer.why.clone()),
        FamilyState::Cancelled => Next::Remove,
        FamilyState::Done | FamilyState::AlreadyShared => Next::Set(WantedState::Here, String::new()),
        FamilyState::Failed => Next::Set(WantedState::Retrying, answer.why.clone()),
    }
}

/// A download on its way, as the person's list shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct HeartView {
    pub key: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    /// `queued`, `searching`, `downloading`, `verifying`, `importing`.
    pub state: String,
    pub progress: Option<f64>,
    pub users: Vec<String>,
}

/// An import song no source had.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportView {
    pub key: String,
    pub owner: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub why: String,
    pub at_ms: i64,
}

/// One person's outcome in a download's end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EndWant {
    Open,
    Landed,
    Failed(String),
    Left,
}

/// The parts of a download's end Wanted reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndNote {
    pub key: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    /// The hearted albums the song was fetched for (`provider:id`).
    pub album_keys: Vec<String>,
    pub wants: Vec<(String, EndWant)>,
}

/// A failed download or import song, for Needs attention.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailureNote {
    pub user: String,
    /// `acq:<provider:id>` or `imp:<job key>`, the keys `retryWanted` takes.
    pub key: String,
    pub import: bool,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub why: String,
    pub at_ms: i64,
}

/// Everything Wanted asks of the rest of Octo.
#[async_trait]
pub trait WantedWorld: Send + Sync + 'static {
    /// `userdata.db`, open.
    async fn store(&self) -> Result<Store, WantedError>;
    fn now_ms(&self) -> i64;
    /// Tells the release worker there is work.
    fn wake(&self);
    /// Tells the release worker a failure row changed.
    fn failures_changed(&self);
    async fn find_artists(&self, name: &str) -> MbAnswer<Vec<ArtistChoice>>;
    /// `person_waits` asks on the foreground lane.
    async fn artist_now(&self, mbid: &str, person_waits: bool) -> MbAnswer<ArtistNow>;
    async fn release_groups(&self, artist_mbid: &str) -> MbAnswer<Vec<GroupFact>>;
    async fn release_group(&self, rg_mbid: &str, person_waits: bool) -> MbAnswer<GroupFact>;
    /// The track counts of the group's releases; an empty list when MusicBrainz knows none.
    async fn track_counts(&self, rg_mbid: &str) -> MbAnswer<Vec<i32>>;
    /// ListenBrainz's fresh releases, or None when it could not be asked.
    async fn fresh_releases(&self) -> Option<Vec<FreshRelease>>;
    /// The store's albums by the artist named `artist`, or None when the store could not be asked.
    async fn provider_albums(&self, artist: &str) -> Option<Vec<ProviderAlbum>>;
    /// The `(provider, outside album id)` hearts and requests take for `album`.
    fn album_target(&self, album: &ProviderAlbum) -> (String, String);
    fn route_of(&self, user: &str) -> Route;
    /// Whether `user` may turn on Get it automatically, or the words why not.
    fn may_auto_get(&self, user: &str) -> Result<(), String>;
    async fn ask_family(&self, user: &str, target: &str) -> Result<FamilyAnswer, String>;
    fn family_request(&self, id: &str) -> Option<FamilyAnswer>;
    fn cancel_family(&self, id: &str, user: &str);
    fn hold(&self, user: &str, provider: &str, external_id: &str);
    fn leave(&self, user: &str, provider: &str, external_id: &str);
    /// Whether a chain of the album runs now for `user` (the chains the heart coordinator lists,
    /// never the download list's rows, which are pruned).
    fn album_running(&self, user: &str, provider: &str, external_id: &str) -> bool;
    /// Whether the album is in a library `user` can see.
    async fn album_here(&self, user: &str, rg_mbid: &str, artist: &str, title: &str, year: i32)
    -> HereAnswer;
    /// A worker pass starts: answers kept for one pass are forgotten.
    fn begin_pass(&self) {}
    /// Who has held "here" questions (shared with every signed-in call's check).
    fn person_asks(&self) -> &PersonAsks;
    /// The current accounts' names (Octo's accounts or Navidrome's users), or None whenever the
    /// list could not be read.
    async fn known_users(&self) -> Option<Vec<String>>;
    fn hearts(&self, user: Option<&str>) -> Vec<HeartView>;
    fn not_found_imports(&self, user: Option<&str>) -> Vec<ImportView>;
    fn retry_imports(&self, user: &str, keys: &[String]) -> usize;
    async fn reheart(&self, user: &str, failure: &Failure) -> Result<(), String>;
}

// ── Pure rules ───────────────────────────────────────────────────────

/// The store album that is `title` on `date`: the same title (read the way Octo reads names), a
/// date inside the period give or take [`DATE_SLACK_DAYS`], and a track count within
/// [`TRACK_SLACK`] of one of `tracks` (MusicBrainz's releases of the group). An empty `tracks`
/// means no count is known, and so does a store album that lists none. The nearest date wins.
pub fn pick_album<'a>(
    albums: &'a [ProviderAlbum],
    title: &str,
    date: &str,
    precision: DatePrecision,
    tracks: &[i32],
) -> Option<&'a ProviderAlbum> {
    let wanted = SongIdentity::key(title);
    if wanted.is_empty() {
        return None;
    }
    let period = period_start_ms(date, precision).zip(period_end_ms(date, precision));
    let slack = DATE_SLACK_DAYS * DAY_MS;
    albums
        .iter()
        .filter(|album| SongIdentity::key(&album.title) == wanted)
        .filter(|album| {
            tracks.is_empty()
                || album.track_count <= 0
                || tracks
                    .iter()
                    .any(|n| (album.track_count - n).abs() <= TRACK_SLACK)
        })
        .filter_map(|album| {
            let Some((start, end)) = period else {
                return Some((0, album));
            };
            let listed = album.release_date.as_deref()?;
            let at = period_start_ms(listed, DatePrecision::of(listed))?;
            (at >= start - slack && at < end + slack).then(|| ((at - start).abs(), album))
        })
        .min_by_key(|(distance, _)| *distance)
        .map(|(_, album)| album)
}

/// Whether Get it automatically asks for `fact` for someone watching since `watched_since`: an
/// Album or EP with no secondary type, led by the watched artist, first released that day or
/// later.
pub fn auto_wants(fact: &ReleaseFact, watched_since: i64) -> bool {
    let kind = fact.primary_type.to_ascii_lowercase();
    if !(kind == "album" || kind == "ep") || !fact.secondary_types.is_empty() || !fact.first_credited {
        return false;
    }
    let watch_day = watched_since.div_euclid(DAY_MS) * DAY_MS;
    match fact.precision {
        DatePrecision::Day => {
            period_start_ms(&fact.date, fact.precision).is_some_and(|start| start >= watch_day)
        }
        DatePrecision::Month | DatePrecision::Year => {
            period_end_ms(&fact.date, fact.precision).is_some_and(|end| end > watch_day)
        }
        DatePrecision::Unknown => fact.first_seen_utc >= watched_since,
    }
}

pub fn fact_of(
    group: &GroupFact,
    artist_mbid: &str,
    first_credited: bool,
    now: i64,
    source: SourceKind,
) -> ReleaseFact {
    ReleaseFact {
        rg_mbid: group.id.clone(),
        artist_mbid: artist_mbid.to_string(),
        // The first credited name: store searches look the artist up by it.
        artist: if group.first_name.is_empty() {
            group.credit.clone()
        } else {
            group.first_name.clone()
        },
        title: group.title.clone(),
        date: group.date.clone(),
        precision: DatePrecision::of(&group.date),
        primary_type: group.primary_type.clone(),
        secondary_types: group.secondary_types.clone(),
        first_credited,
        first_seen_utc: now,
        checked_utc: now,
        source,
    }
}

/// What `getWanted` answers, built from rows already read.
pub struct ViewParts<'a> {
    pub watches: &'a [Watch],
    pub requests: &'a [Request],
    pub failures: &'a [Failure],
    pub sources: &'a [ReleaseFact],
    pub hearts: &'a [HeartView],
    pub imports: &'a [ImportView],
    pub everyone: bool,
    pub is_admin: bool,
    /// The person's own list on a clean-only account: releases matched to an explicit store album
    /// are left out, everywhere their title would show.
    pub hide_explicit: bool,
    /// The current accounts, for an admin's Everyone list; None otherwise or when unread.
    pub accounts: Option<&'a [String]>,
    pub now: i64,
}

/// The names on rows that are not a current account, sorted, each once (any case).
fn former_users(parts: &ViewParts<'_>) -> Vec<String> {
    let Some(accounts) = parts.accounts else {
        return Vec::new();
    };
    let current: HashSet<String> = accounts.iter().map(|name| name.to_lowercase()).collect();
    let mut seen = HashSet::new();
    let mut former: Vec<String> = parts
        .watches
        .iter()
        .map(|w| w.username.as_str())
        .chain(parts.requests.iter().map(|r| r.username.as_str()))
        .chain(parts.failures.iter().map(|f| f.username.as_str()))
        .filter(|name| !current.contains(&name.to_lowercase()))
        .filter(|name| seen.insert(name.to_lowercase()))
        .map(str::to_string)
        .collect();
    former.sort_by_key(|name| name.to_lowercase());
    former
}

fn fact_json(fact: &ReleaseFact, state: Option<WantedState>) -> Value {
    let mut entry = json!({
        "rgMbid": fact.rg_mbid,
        "title": fact.title,
        "date": fact.date,
        "precision": fact.precision.as_str(),
        "primaryType": fact.primary_type,
        "secondaryTypes": fact.secondary_types,
    });
    if let Some(state) = state {
        entry["state"] = json!(state.as_str());
    }
    entry
}

fn with_user(mut entry: Value, everyone: bool, user: &str) -> Value {
    if everyone {
        entry["user"] = json!(user);
    }
    entry
}

pub fn view_json(parts: &ViewParts<'_>) -> Value {
    let everyone = parts.everyone;
    let hearts: Vec<Value> = parts
        .hearts
        .iter()
        .flat_map(|heart| {
            let users: Vec<&str> = if everyone && !heart.users.is_empty() {
                heart.users.iter().map(String::as_str).collect()
            } else {
                vec![""]
            };
            users.into_iter().map(move |user| {
                with_user(
                    json!({
                        "key": heart.key,
                        "title": heart.title,
                        "artist": heart.artist,
                        "album": heart.album,
                        "state": heart.state,
                        "progress": heart.progress,
                    }),
                    everyone,
                    user,
                )
            })
        })
        .collect();
    let mut failed: Vec<(i64, Value)> = parts
        .failures
        .iter()
        .map(|failure| {
            let entry = json!({
                "key": format!("acq:{}", failure.key),
                "kind": if failure.kind == FailureKind::Imp { "import" } else { "download" },
                "title": failure.title,
                "artist": failure.artist,
                "album": failure.album,
                "why": failure.why,
                "at": failure.at,
            });
            (failure.at, with_user(entry, everyone, &failure.username))
        })
        .collect();
    failed.extend(parts.imports.iter().map(|import| {
        let entry = json!({
            "key": format!("imp:{}", import.key),
            "kind": "import",
            "title": import.title,
            "artist": import.artist,
            "album": import.album,
            "why": import.why,
            "at": import.at_ms,
        });
        (import.at_ms, with_user(entry, everyone, &import.owner))
    }));
    failed.sort_by_key(|a| std::cmp::Reverse(a.0));
    let hidden: HashSet<&str> = if parts.hide_explicit {
        parts
            .requests
            .iter()
            .filter(|request| request.explicit == Some(true))
            .map(|request| request.rg_mbid.as_str())
            .collect()
    } else {
        HashSet::new()
    };
    let releases: Vec<Value> = parts
        .requests
        .iter()
        .filter(|request| !hidden.contains(request.rg_mbid.as_str()))
        .map(|request| {
            with_user(
                json!({
                    "rgMbid": request.rg_mbid,
                    "title": request.title,
                    "artist": request.artist,
                    "artistMbid": request.artist_mbid,
                    "date": request.date,
                    "precision": request.precision.as_str(),
                    "primaryType": request.primary_type,
                    "secondaryTypes": request.secondary_types,
                    "origin": request.origin.as_str(),
                    "state": request.state.as_str(),
                    "detail": request.detail,
                    "updated": request.updated_utc,
                    "tracksKnown": request.tracks_known,
                }),
                everyone,
                &request.username,
            )
        })
        .collect();
    let artists: Vec<Value> = parts
        .watches
        .iter()
        .map(|watch| {
            let state_of = |rg: &str| {
                parts
                    .requests
                    .iter()
                    .find(|r| r.rg_mbid == rg && r.username.eq_ignore_ascii_case(&watch.username))
                    .map(|r| r.state)
            };
            let mut upcoming = Vec::new();
            let mut recent = Vec::new();
            for fact in parts
                .sources
                .iter()
                .filter(|f| f.artist_mbid == watch.mbid && !hidden.contains(f.rg_mbid.as_str()))
            {
                match period_end_ms(&fact.date, fact.precision) {
                    None => upcoming.push(fact_json(fact, state_of(&fact.rg_mbid))),
                    Some(end) if end > parts.now => upcoming.push(fact_json(fact, state_of(&fact.rg_mbid))),
                    Some(_) => {
                        let start = period_start_ms(&fact.date, fact.precision).unwrap_or(i64::MIN);
                        if parts.now - start <= RECENT_MS {
                            recent.push(fact_json(fact, state_of(&fact.rg_mbid)));
                        }
                    }
                }
            }
            recent.reverse();
            with_user(
                json!({
                    "mbid": watch.mbid,
                    "name": watch.name,
                    "autoGet": watch.auto_get,
                    "created": watch.created_utc,
                    "upcoming": upcoming,
                    "recent": recent,
                }),
                everyone,
                &watch.username,
            )
        })
        .collect();
    let mut doc = json!({
        "isAdmin": parts.is_admin,
        "everyone": everyone,
        "someHidden": !hidden.is_empty(),
        "hearts": hearts,
        "failed": failed.into_iter().map(|(_, entry)| entry).collect::<Vec<_>>(),
        "releases": releases,
        "artists": artists,
    });
    if everyone && let Some(accounts) = parts.accounts {
        doc["accounts"] = json!(accounts);
        doc["formerUsers"] = json!(former_users(parts));
    }
    doc
}

// ── Actions and worker steps ─────────────────────────────────────────

pub struct Wanted {
    world: Arc<dyn WantedWorld>,
    /// Set while Wanted works on one person's own signed-in call: their "here" questions are asked
    /// as them, right away, on that call's sign-in.
    person: Option<Arc<dyn PersonSearch>>,
}

impl Wanted {
    pub fn new(world: Arc<dyn WantedWorld>) -> Arc<Wanted> {
        Arc::new(Wanted { world, person: None })
    }

    /// This Wanted, working on `search`'s person's own call.
    pub fn as_person(&self, search: Arc<dyn PersonSearch>) -> Arc<Wanted> {
        Arc::new(Wanted {
            world: Arc::clone(&self.world),
            person: Some(search),
        })
    }

    pub fn world(&self) -> &Arc<dyn WantedWorld> {
        &self.world
    }

    /// `user`'s Wanted, or everyone's (the caller checked the person is an admin).
    pub async fn view(&self, user: &str, everyone: bool, is_admin: bool) -> Result<Value, WantedError> {
        let who = (!everyone).then(|| user.to_string());
        let store = self.world.store().await?;
        let (watches, requests, failures, sources) = store
            .read(move |conn| {
                let who = who.as_deref();
                let watches = rows::watches_of(conn, who)?;
                let requests = rows::requests_of(conn, who)?;
                let failures = rows::failures_of(conn, who)?;
                let mut artists: Vec<String> = watches.iter().map(|w| w.mbid.clone()).collect();
                artists.sort_unstable();
                artists.dedup();
                let mut sources = Vec::new();
                for mbid in &artists {
                    sources.extend(rows::sources_of_artist(conn, mbid)?);
                }
                Ok((watches, requests, failures, sources))
            })
            .await?;
        let filter = (!everyone).then_some(user);
        let hearts = self.world.hearts(filter);
        let imports = self.world.not_found_imports(filter);
        // A clean-only account never reads the titles its filter blocks, not even as refused.
        let hide_explicit =
            !everyone && matches!(self.world.route_of(user), Route::Family { clean_only: true, .. });
        // An admin's Everyone list groups the rows of names that are no longer an account.
        let mut accounts = if everyone && is_admin {
            self.world.known_users().await
        } else {
            None
        };
        if let Some(names) = accounts.as_mut() {
            names.sort_by_key(|name| name.to_lowercase());
        }
        Ok(view_json(&ViewParts {
            watches: &watches,
            requests: &requests,
            failures: &failures,
            sources: &sources,
            hearts: &hearts,
            imports: &imports,
            everyone,
            is_admin,
            hide_explicit,
            accounts: accounts.as_deref(),
            now: self.world.now_ms(),
        }))
    }

    /// A worker pass starts: answers kept for one pass are forgotten, and who has held "here"
    /// questions is read again from the store.
    pub async fn begin_pass(&self) -> Result<(), WantedError> {
        self.world.begin_pass();
        let users = self
            .world
            .store()
            .await?
            .read(rows::users_with_person_asks)
            .await?;
        self.world
            .person_asks()
            .replace(&users, self.world.now_ms());
        Ok(())
    }

    /// `search`'s person made a signed-in call: up to [`PERSON_SEARCHES`] of their held requests
    /// are asked about through it, the longest unasked first, each within [`PERSON_WAIT`]. A found
    /// album settles "here"; one not found goes on to download as usual. A refused sign-in ends the
    /// settle with nothing noted (`refused`). No answer in time (a slow or hung Navidrome) moves
    /// that request to the back of the line and ends the settle; the turn is kept.
    pub async fn settle_as_person(&self, search: Arc<dyn PersonSearch>) -> Result<PersonSettle, WantedError> {
        let user = search.user().to_string();
        let who = user.clone();
        let store = self.world.store().await?;
        let asked = store
            .read(move |conn| rows::asked_of_person(conn, &who, PERSON_SEARCHES))
            .await?;
        let me = self.as_person(Arc::clone(&search));
        let mut done = PersonSettle::default();
        for request in &asked {
            let year = year_of(&request.date);
            let answer = match tokio::time::timeout(
                PERSON_WAIT,
                search.album_here(&request.artist, &request.title, year),
            )
            .await
            {
                Ok(answer @ (HereAnswer::Here | HereAnswer::NotHere | HereAnswer::Refused)) => answer,
                _ => HereAnswer::Unknown,
            };
            if answer == HereAnswer::Refused {
                done.refused = true;
                break;
            }
            let (name, rg, now) = (
                request.username.clone(),
                request.rg_mbid.clone(),
                self.world.now_ms(),
            );
            store
                .write(move |tx| Ok(rows::note_person_asked(tx, &name, &rg, now)?))
                .await?;
            if answer == HereAnswer::Unknown {
                break;
            }
            if answer == HereAnswer::Here {
                done.here += 1;
            }
            me.step(request, Some(answer)).await?;
        }
        let who = user.clone();
        let left = store
            .read(move |conn| Ok(!rows::asked_of_person(conn, &who, 1)?.is_empty()))
            .await?;
        self.world.person_asks().set_pending(&user, left);
        Ok(done)
    }

    /// An admin gives every Wanted row of `from`, a name that is no longer an account, to the
    /// current account `to` (written as the account list spells it), in one transaction; `to`'s
    /// own copy of the same watch or request stays, with the older since. The moved rows then
    /// follow `to`'s own rules: `from`'s Family requests are cancelled first, requests on their way
    /// wait again and are routed for `to` (unless `to` downloads straight into the library through
    /// a hold, when they keep their state and the holds move), and watches lose Get it
    /// automatically when `to` may not use it. Changed when `to` is not a current account or
    /// `from` is one again (the list the admin saw is old).
    pub async fn move_user(&self, from: &str, to: &str) -> Result<usize, WantedError> {
        let Some(known) = self.world.known_users().await else {
            return Err(WantedError::Refused(ACCOUNTS_UNREAD.to_string()));
        };
        let canonical = |name: &str| known.iter().find(|k| k.eq_ignore_ascii_case(name)).cloned();
        let Some(to) = canonical(to) else {
            return Err(WantedError::Changed);
        };
        if canonical(from).is_some() {
            return Err(WantedError::Changed);
        }
        let reroute = !matches!(self.world.route_of(&to), Route::Hold);
        let keep_auto_get = self.world.may_auto_get(&to).is_ok();
        let store = self.world.store().await?;
        let from_name = from.to_string();
        let families = store
            .read(move |conn| rows::family_ids_of(conn, &from_name))
            .await?;
        for id in &families {
            self.world.cancel_family(id, from);
        }
        let (from_name, to_name) = (from.to_string(), to.clone());
        let (moved, held_from, before_to, after_to) = store
            .write(move |tx| {
                let held_from = rows::held_keys(tx, &from_name)?;
                let before_to = rows::held_keys(tx, &to_name)?;
                let moved = rows::move_user(tx, &from_name, &to_name, reroute, keep_auto_get)?;
                Ok((moved, held_from, before_to, rows::held_keys(tx, &to_name)?))
            })
            .await?;
        // The current account takes the holds before the old name lets go, so a download never
        // goes a moment without a holder.
        for (provider, external_id) in after_to.iter().filter(|key| !before_to.contains(key)) {
            self.world.hold(&to, provider, external_id);
        }
        for (provider, external_id) in &held_from {
            self.world.leave(from, provider, external_id);
        }
        if moved > 0 {
            self.world.failures_changed();
            // Requests that wait again are routed for `to` on the worker's next pass.
            self.world.wake();
        }
        Ok(moved)
    }

    /// Artists for the watch picker, as `wantedArtists`.
    pub async fn find_artists(&self, query: &str) -> Result<Value, WantedError> {
        let choices = match self.world.find_artists(query.trim()).await {
            MbAnswer::Found(choices) => choices,
            MbAnswer::NotKnown => Vec::new(),
            MbAnswer::Busy => return Err(WantedError::Busy),
        };
        let artist: Vec<Value> = choices
            .iter()
            .take(FIND_LIMIT)
            .map(|choice| {
                json!({
                    "mbid": choice.mbid,
                    "name": choice.name,
                    "disambiguation": choice.disambiguation,
                    "country": choice.country,
                    "kind": choice.kind,
                })
            })
            .collect();
        Ok(json!({ "artist": artist }))
    }

    /// Watches an artist, or changes its name and Get it automatically. Turning Get it
    /// automatically off removes the automatic requests nothing fetches yet.
    pub async fn watch(
        &self,
        user: &str,
        mbid: &str,
        name: Option<&str>,
        auto_get: bool,
    ) -> Result<(), WantedError> {
        let mut mbid = mbid.trim().to_ascii_lowercase();
        if !is_mbid(&mbid) {
            return Err(WantedError::Refused(NOT_ARTIST_ID.to_string()));
        }
        if auto_get {
            self.world.may_auto_get(user).map_err(WantedError::NotAllowed)?;
        }
        let name = match name.map(str::trim).filter(|n| !n.is_empty()) {
            Some(name) => name.to_string(),
            None => match self.world.artist_now(&mbid, true).await {
                MbAnswer::Found(artist) => {
                    mbid = artist.mbid;
                    artist.name
                }
                MbAnswer::NotKnown => return Err(WantedError::NotFound),
                MbAnswer::Busy => return Err(WantedError::Busy),
            },
        };
        let now = self.world.now_ms();
        let user_owned = user.to_string();
        let (watched, removed) = self
            .world
            .store()
            .await?
            .write(move |tx| {
                let watched = rows::watch(tx, &user_owned, &mbid, &name, auto_get, now)?;
                let removed = if auto_get || watched == Watched::Full {
                    Vec::new()
                } else {
                    rows::remove_auto_unstarted(tx, &user_owned, &mbid)?
                };
                Ok((watched, removed))
            })
            .await?;
        if watched == Watched::Full {
            return Err(WantedError::Refused(rows::WATCH_FULL.to_string()));
        }
        self.let_go(&removed);
        self.world.wake();
        Ok(())
    }

    pub async fn unwatch(&self, user: &str, mbid: &str) -> Result<(), WantedError> {
        let mbid = mbid.trim().to_ascii_lowercase();
        let user_owned = user.to_string();
        let removed = self
            .world
            .store()
            .await?
            .write(move |tx| Ok(rows::unwatch(tx, &user_owned, &mbid)?))
            .await?;
        self.let_go(&removed);
        Ok(())
    }

    /// "Get it when it's out" for one release group.
    pub async fn request_release(&self, user: &str, rg_mbid: &str) -> Result<(), WantedError> {
        let rg = rg_mbid.trim().to_ascii_lowercase();
        if !is_mbid(&rg) {
            return Err(WantedError::Refused(NOT_RELEASE_ID.to_string()));
        }
        let store = self.world.store().await?;
        let asked = rg.clone();
        let known = store.read(move |conn| rows::source(conn, &asked)).await?;
        let now = self.world.now_ms();
        let (fact, fetched) = match known {
            Some(fact) => (fact, false),
            None => match self.world.release_group(&rg, true).await {
                MbAnswer::Found(group) => (
                    fact_of(&group, &group.first_artist, true, now, SourceKind::MusicBrainz),
                    true,
                ),
                MbAnswer::NotKnown => return Err(WantedError::NotFound),
                MbAnswer::Busy => return Err(WantedError::Busy),
            },
        };
        let stored_rg = fact.rg_mbid.clone();
        let request = Request::for_fact(user, &fact, Origin::Manual, first_state(&fact, now), now);
        let inserted = store
            .write(move |tx| {
                if fetched {
                    rows::put_source(tx, &fact, true)?;
                }
                Ok(rows::insert_request(tx, &request)?)
            })
            .await?;
        if inserted == Inserted::Full {
            return Err(WantedError::Refused(rows::OPEN_FULL.to_string()));
        }
        let user_owned = user.to_string();
        if let Some(stored) = store
            .read(move |conn| rows::request(conn, &user_owned, &stored_rg))
            .await?
        {
            self.advance(&stored).await?;
        }
        self.world.wake();
        Ok(())
    }

    /// Removes the caller's request and withdraws only its own hold or Family request.
    pub async fn cancel(&self, user: &str, rg_mbid: &str) -> Result<(), WantedError> {
        let (user_owned, rg) = (user.to_string(), rg_mbid.trim().to_ascii_lowercase());
        let removed = self
            .world
            .store()
            .await?
            .write(move |tx| Ok(rows::delete_request(tx, &user_owned, &rg)?))
            .await?;
        if let Some(request) = removed {
            self.let_go(std::slice::from_ref(&request));
        }
        Ok(())
    }

    /// Retry for `acq:`, `imp:` and `rel:` keys, as `user`. Answers how many started again. When
    /// none started and nothing refused, every item was gone or no longer stopped: `Changed`.
    pub async fn retry(&self, user: &str, keys: &[String]) -> Result<usize, WantedError> {
        let store = self.world.store().await?;
        let now = self.world.now_ms();
        let mut done = 0;
        let mut refusals = Vec::new();
        let mut imports = Vec::new();
        let mut failures_changed = false;
        for key in keys.iter().map(|k| k.trim()) {
            if let Some(acquisition) = key.strip_prefix("acq:") {
                let (u, k) = (user.to_string(), acquisition.to_string());
                let Some(failure) = store.read(move |conn| rows::failure(conn, &u, &k)).await? else {
                    continue;
                };
                match self.world.reheart(user, &failure).await {
                    Ok(()) => {
                        let (u, k) = (user.to_string(), acquisition.to_string());
                        store
                            .write(move |tx| Ok(rows::delete_failure(tx, &u, &k)?))
                            .await?;
                        failures_changed = true;
                        done += 1;
                    }
                    Err(words) => refusals.push(words),
                }
            } else if let Some(job) = key.strip_prefix("imp:") {
                imports.push(job.to_string());
            } else if let Some(rg) = key.strip_prefix("rel:") {
                let (u, r) = (user.to_string(), rg.to_ascii_lowercase());
                let restarted = store
                    .write(move |tx| {
                        if rows::set_retry(tx, &u, &r, now)? {
                            Ok(rows::request(tx, &u, &r)?)
                        } else {
                            Ok(None)
                        }
                    })
                    .await?;
                if let Some(request) = restarted {
                    self.advance(&request).await?;
                    done += 1;
                }
            }
        }
        if !imports.is_empty() {
            let started = self.world.retry_imports(user, &imports);
            failures_changed |= started > 0;
            done += started;
        }
        if failures_changed {
            self.world.failures_changed();
        }
        self.world.wake();
        if done == 0 && !keys.is_empty() {
            return Err(match refusals.into_iter().next() {
                Some(words) => WantedError::Refused(words),
                None => WantedError::Changed,
            });
        }
        Ok(done)
    }

    /// Leaves the holds and Family requests of requests that went away.
    fn let_go(&self, removed: &[Request]) {
        for request in removed {
            if let (Some(provider), Some(external_id)) = (&request.provider, &request.external_id)
                && matches!(request.state, WantedState::Getting | WantedState::Retrying)
            {
                self.world.leave(&request.username, provider, external_id);
            }
            if let Some(id) = &request.family_request_id
                && request.state == WantedState::WaitingApproval
            {
                self.world.cancel_family(id, &request.username);
            }
        }
    }

    async fn set(&self, request: &Request, state: WantedState, detail: &str) -> Result<(), WantedError> {
        if state == request.state && detail == request.detail {
            return Ok(());
        }
        let (user, rg, detail, now) = (
            request.username.clone(),
            request.rg_mbid.clone(),
            detail.to_string(),
            self.world.now_ms(),
        );
        self.world
            .store()
            .await?
            .write(move |tx| Ok(rows::set_state(tx, &user, &rg, state, &detail, now)?))
            .await?;
        Ok(())
    }

    /// One step for one request at the world's time.
    pub async fn advance(&self, request: &Request) -> Result<(), WantedError> {
        self.step(request, None).await
    }

    /// Whether the album is here for the request's person. When only their own sign-in can say,
    /// `known` (an answer their sign-in already gave) is used, else this Wanted's person is asked
    /// when the request is theirs, within [`PERSON_WAIT`]; a timeout or error is Unknown. Without
    /// either, the answer stays AskAsPerson.
    async fn here_answer(&self, request: &Request, known: Option<HereAnswer>) -> HereAnswer {
        let answer = self
            .world
            .album_here(
                &request.username,
                &request.rg_mbid,
                &request.artist,
                &request.title,
                year_of(&request.date),
            )
            .await;
        if answer != HereAnswer::AskAsPerson {
            return answer;
        }
        if let Some(known) = known {
            return known;
        }
        let Some(person) = self
            .person
            .as_ref()
            .filter(|p| p.user().eq_ignore_ascii_case(&request.username))
        else {
            return HereAnswer::AskAsPerson;
        };
        let asked = person.album_here(&request.artist, &request.title, year_of(&request.date));
        match tokio::time::timeout(PERSON_WAIT, asked).await {
            Ok(HereAnswer::Here) => HereAnswer::Here,
            Ok(HereAnswer::NotHere) => HereAnswer::NotHere,
            // No clear answer from the person's own sign-in (a timeout, a refusal): held for their
            // next call.
            _ => HereAnswer::AskAsPerson,
        }
    }

    /// The album is here: the request settles, its mark goes, and whatever was fetching it for
    /// the person lets go (the Family request, else the album hold).
    async fn settle_here(&self, request: &Request) -> Result<(), WantedError> {
        let (user, rg, now) = (
            request.username.clone(),
            request.rg_mbid.clone(),
            self.world.now_ms(),
        );
        self.world
            .store()
            .await?
            .write(move |tx| {
                rows::set_state(tx, &user, &rg, WantedState::Here, "", now)?;
                Ok(rows::set_ask_person(tx, &user, &rg, false)?)
            })
            .await?;
        if let Some(id) = &request.family_request_id {
            self.world.cancel_family(id, &request.username);
        } else if let (Some(provider), Some(external_id)) = (&request.provider, &request.external_id)
            && matches!(request.state, WantedState::Getting | WantedState::Retrying)
        {
            self.world.leave(&request.username, provider, external_id);
        }
        Ok(())
    }

    /// Only the person's own sign-in can say whether the album is here: the request is marked
    /// for their next call and nothing downloads meanwhile. A request already on its way (getting,
    /// retrying, waiting for approval) keeps its state and its hold; any other waits.
    async fn hold_for_person(&self, request: &Request) -> Result<(), WantedError> {
        if request.ask_person_utc.is_none() {
            self.mark_ask_person(request, true).await?;
        }
        match request.state {
            WantedState::Getting
            | WantedState::Retrying
            | WantedState::WaitingApproval
            | WantedState::Waiting => Ok(()),
            _ => self.set(request, WantedState::Waiting, "").await,
        }
    }

    async fn mark_ask_person(&self, request: &Request, on: bool) -> Result<(), WantedError> {
        let (user, rg) = (request.username.clone(), request.rg_mbid.clone());
        self.world
            .store()
            .await?
            .write(move |tx| Ok(rows::set_ask_person(tx, &user, &rg, on)?))
            .await?;
        if on {
            self.world.person_asks().mark(&request.username);
        }
        Ok(())
    }

    fn album_walk_running(&self, request: &Request) -> bool {
        if request.family_request_id.is_none()
            && matches!(request.state, WantedState::Getting | WantedState::Retrying)
            && let (Some(provider), Some(external_id)) = (&request.provider, &request.external_id)
        {
            return self.world.album_running(&request.username, provider, external_id);
        }
        false
    }

    async fn step(&self, request: &Request, known: Option<HereAnswer>) -> Result<(), WantedError> {
        if !request.state.moves() {
            return Ok(());
        }
        let (user, rg) = (request.username.clone(), request.rg_mbid.clone());
        let fresh = self
            .world
            .store()
            .await?
            .read(move |conn| rows::request(conn, &user, &rg))
            .await?;
        if fresh.is_none_or(|row| row.state != request.state) {
            return Ok(());
        }
        let now = self.world.now_ms();
        if let Some(id) = request.family_request_id.as_deref() {
            let next = self
                .world
                .family_request(id)
                .map_or(Next::Set(WantedState::Retrying, String::new()), |answer| {
                    family_next(&answer)
                });
            match next {
                Next::Remove => {
                    let (user, rg) = (request.username.clone(), request.rg_mbid.clone());
                    self.world
                        .store()
                        .await?
                        .write(move |tx| Ok(rows::delete_request(tx, &user, &rg)?))
                        .await?;
                    return Ok(());
                }
                Next::Set(WantedState::Retrying, detail) => {
                    let (user, rg) = (request.username.clone(), request.rg_mbid.clone());
                    self.world
                        .store()
                        .await?
                        .write(move |tx| Ok(rows::clear_family(tx, &user, &rg)?))
                        .await?;
                    return self.set(request, WantedState::Retrying, &detail).await;
                }
                Next::Set(WantedState::Getting, detail) => {
                    self.set(request, WantedState::Getting, &detail).await?
                }
                Next::Set(state, detail) => return self.set(request, state, &detail).await,
            }
        }
        let out = released(request, now);
        if self.album_walk_running(request) {
            return Ok(());
        }
        let refetch = request.state == WantedState::Retrying
            && request.family_request_id.is_none()
            && request.provider.is_some()
            && request.external_id.is_some()
            && matches!(self.world.route_of(&request.username), Route::Hold);
        if out && !refetch {
            let answer = self.here_answer(request, known).await;
            if answer == HereAnswer::Here {
                return self.settle_here(request).await;
            }
            if answer == HereAnswer::AskAsPerson {
                // Only the person's own sign-in can say, and the import path would place a second
                // copy of an album they already have: nothing downloads until they answer.
                return self.hold_for_person(request).await;
            }
            if answer == HereAnswer::NotHere && request.ask_person_utc.is_some() {
                self.mark_ask_person(request, false).await?;
            }
        } else if !out && request.ask_person_utc.is_some() {
            // The date moved into the future: nothing is asked until it comes out again.
            self.mark_ask_person(request, false).await?;
        }
        match request.state {
            WantedState::Waiting if !out => return Ok(()),
            // MusicBrainz moved the date into the future: wait for it again, asking nobody early.
            WantedState::NotOnProviderYet | WantedState::OverLimit if !out => {
                return self.set(request, WantedState::Waiting, "").await;
            }
            WantedState::Retrying if !out => return Ok(()),
            WantedState::Getting | WantedState::WaitingApproval => return Ok(()),
            WantedState::Retrying if gives_up_at(request) <= now => {
                return self.set(request, WantedState::NotFoundYet, &request.detail).await;
            }
            _ => {}
        }
        let (provider, external_id, explicit, tracks_known) = match (&request.provider, &request.external_id)
        {
            // Matched before: the store album's explicit mark goes with it, so a clean-only
            // account is checked again on every route.
            (Some(provider), Some(external_id)) => (
                provider.clone(),
                external_id.clone(),
                request.explicit,
                request.tracks_known,
            ),
            _ => {
                let Some(albums) = self.world.provider_albums(&request.artist).await else {
                    return Ok(());
                };
                let not_listed = if request.state == WantedState::Retrying {
                    WantedState::Retrying
                } else {
                    WantedState::NotOnProviderYet
                };
                if pick_album(&albums, &request.title, &request.date, request.precision, &[]).is_none() {
                    return self.set(request, not_listed, "").await;
                }
                // A title and date match: only now is MusicBrainz asked for the track counts.
                let counts = match self.world.track_counts(&request.rg_mbid).await {
                    MbAnswer::Found(counts) => counts,
                    MbAnswer::NotKnown => Vec::new(),
                    MbAnswer::Busy => return Ok(()),
                };
                let Some(album) =
                    pick_album(&albums, &request.title, &request.date, request.precision, &counts)
                else {
                    return self.set(request, not_listed, "").await;
                };
                let tracks_known = !counts.is_empty() && album.track_count > 0;
                let (provider, external_id) = self.world.album_target(album);
                (provider, external_id, album.explicit, Some(tracks_known))
            }
        };
        self.route(request, provider, external_id, explicit, tracks_known)
            .await
    }

    /// Sends a matched request the way the person's downloads go.
    async fn route(
        &self,
        request: &Request,
        provider: String,
        external_id: String,
        explicit: Option<bool>,
        tracks_known: Option<bool>,
    ) -> Result<(), WantedError> {
        let user = request.username.as_str();
        let mut matched = Matched {
            acquisition_key: key_of(&provider, &external_id),
            provider,
            external_id,
            family_request_id: None,
            state: WantedState::Getting,
            detail: String::new(),
            explicit,
            tracks_known,
        };
        let route = self.world.route_of(user);
        let holds = matches!(route, Route::Hold);
        if let Route::Family {
            save_only,
            clean_only,
            weekly_limit,
            used,
        } = route
        {
            if save_only {
                matched.state = WantedState::Refused;
                matched.detail = NO_REQUESTS_MESSAGE.to_string();
            } else if clean_only && explicit == Some(true) {
                matched.state = WantedState::Refused;
                matched.detail = CLEAN_ONLY_WORDS.to_string();
            } else if weekly_limit > 0 && used >= weekly_limit {
                matched.state = WantedState::OverLimit;
            } else {
                match self.world.ask_family(user, &matched.external_id).await {
                    Ok(answer) => match family_next(&answer) {
                        Next::Set(WantedState::Retrying, detail) => {
                            matched.state = WantedState::Retrying;
                            matched.detail = detail;
                        }
                        Next::Set(state, detail) => {
                            matched.family_request_id = Some(answer.id.clone());
                            matched.state = state;
                            matched.detail = detail;
                        }
                        Next::Remove => matched.state = WantedState::Retrying,
                    },
                    Err(words) => {
                        matched.state = WantedState::Refused;
                        matched.detail = words;
                    }
                }
            }
        }
        let (key, family_id) = (matched.acquisition_key.clone(), matched.family_request_id.clone());
        let (provider, external_id) = (matched.provider.clone(), matched.external_id.clone());
        let (owner, rg, old, now) = (
            request.username.clone(),
            request.rg_mbid.clone(),
            request.state,
            self.world.now_ms(),
        );
        let written = self
            .world
            .store()
            .await?
            .write(move |tx| Ok(rows::set_match(tx, &owner, &rg, old, &matched, now)?))
            .await?;
        if !written {
            if let Some(id) = &family_id {
                self.world.cancel_family(id, user);
            }
            return Ok(());
        }
        if holds {
            self.world.hold(user, &provider, &external_id);
            if !self.match_stands(request, &key).await? {
                self.world.leave(user, &provider, &external_id);
            }
        }
        Ok(())
    }

    async fn match_stands(&self, request: &Request, key: &str) -> Result<bool, WantedError> {
        let (user, rg, key) = (request.username.clone(), request.rg_mbid.clone(), key.to_string());
        let row = self
            .world
            .store()
            .await?
            .read(move |conn| rows::request(conn, &user, &rg))
            .await?;
        Ok(row.is_some_and(|row| {
            matches!(row.state, WantedState::Getting | WantedState::Retrying)
                && row.family_request_id.is_none()
                && row.acquisition_key.as_deref() == Some(key.as_str())
        }))
    }

    async fn schedule(
        &self,
        mbid: &str,
        next: i64,
        fails: i64,
        checked: Option<i64>,
    ) -> Result<(), WantedError> {
        let mbid = mbid.to_string();
        self.world
            .store()
            .await?
            .write(move |tx| Ok(rows::schedule_check(tx, &mbid, next, fails, checked)?))
            .await?;
        Ok(())
    }

    /// MusicBrainz was busy: ask again in 1, 5, then 30 minutes, then at the next day's slot.
    async fn back_off(&self, mbid: &str, fails: i64, now: i64) -> Result<(), WantedError> {
        let fails = fails + 1;
        let (next, kept) = match fails {
            1 => (now + 60_000, fails),
            2 => (now + 5 * 60_000, fails),
            3 => (now + 30 * 60_000, fails),
            _ => (day_slot_ms(mbid, now), 0),
        };
        self.schedule(mbid, next, kept, None).await
    }

    /// The daily check of one watched artist: its id now (a merged artist is re-keyed), then every
    /// album and EP it is credited on. Busy changes nothing and backs off.
    pub async fn check_artist(&self, mbid: &str, fails: i64) -> Result<(), WantedError> {
        let now = self.world.now_ms();
        let current = match self.world.artist_now(mbid, false).await {
            MbAnswer::Busy => return self.back_off(mbid, fails, now).await,
            MbAnswer::NotKnown => return self.schedule(mbid, day_slot_ms(mbid, now), 0, Some(now)).await,
            MbAnswer::Found(artist) => {
                if artist.mbid != mbid {
                    let (old, new) = (mbid.to_string(), artist.mbid.clone());
                    self.world
                        .store()
                        .await?
                        .write(move |tx| Ok(rows::rekey_artist(tx, &old, &new, now)?))
                        .await?;
                }
                artist.mbid
            }
        };
        let groups = match self.world.release_groups(&current).await {
            MbAnswer::Busy => return self.back_off(&current, fails, now).await,
            MbAnswer::NotKnown => {
                return self
                    .schedule(&current, day_slot_ms(&current, now), 0, Some(now))
                    .await;
            }
            MbAnswer::Found(groups) => groups,
        };
        self.apply_browse(&current, &groups, now).await?;
        self.schedule(&current, day_slot_ms(&current, now), 0, Some(now))
            .await
    }

    async fn apply_browse(&self, artist: &str, groups: &[GroupFact], now: i64) -> Result<(), WantedError> {
        let facts: Vec<ReleaseFact> = groups
            .iter()
            .map(|g| fact_of(g, artist, g.first_artist == artist, now, SourceKind::MusicBrainz))
            .collect();
        let listed: HashSet<String> = facts.iter().map(|f| f.rg_mbid.clone()).collect();
        let owner = artist.to_string();
        let store = self.world.store().await?;
        let missing: Vec<String> = store
            .write(move |tx| {
                let before = rows::sources_of_artist(tx, &owner)?;
                for fact in &facts {
                    rows::put_source(tx, fact, true)?;
                }
                Ok(before
                    .into_iter()
                    .filter(|s| s.source == SourceKind::MusicBrainz && !listed.contains(&s.rg_mbid))
                    .map(|s| s.rg_mbid)
                    .collect())
            })
            .await?;
        if !groups.is_empty() {
            for rg in missing {
                match self.world.release_group(&rg, false).await {
                    MbAnswer::Found(group) if group.id != rg => {
                        let fact = fact_of(
                            &group,
                            artist,
                            group.first_artist == artist,
                            now,
                            SourceKind::MusicBrainz,
                        );
                        store
                            .write(move |tx| {
                                rows::rekey_group(tx, &rg, &fact.rg_mbid)?;
                                rows::put_source(tx, &fact, true)?;
                                Ok(())
                            })
                            .await?;
                    }
                    MbAnswer::Found(_) | MbAnswer::Busy => {}
                    MbAnswer::NotKnown => {
                        let dropped = store.write(move |tx| Ok(rows::drop_group(tx, &rg, now)?)).await?;
                        self.let_go(&dropped);
                    }
                }
            }
        }
        self.auto_get(artist, now).await
    }

    /// Get it automatically: requests for every group `artist` leads that its watchers want.
    async fn auto_get(&self, artist: &str, now: i64) -> Result<(), WantedError> {
        let owner = artist.to_string();
        let added: Vec<Request> = self
            .world
            .store()
            .await?
            .write(move |tx| {
                let watchers = rows::watchers_of(tx, &owner)?;
                let sources = rows::sources_of_artist(tx, &owner)?;
                let mut added = Vec::new();
                for watch in watchers.iter().filter(|w| w.auto_get) {
                    for fact in sources.iter().filter(|f| auto_wants(f, watch.created_utc)) {
                        let request = Request::for_fact(
                            &watch.username,
                            fact,
                            Origin::Auto,
                            first_state(fact, now),
                            now,
                        );
                        if rows::insert_request(tx, &request)? == Inserted::Added {
                            added.push(request);
                        }
                    }
                }
                Ok(added)
            })
            .await?;
        for request in &added {
            if let Err(error) = self.advance(request).await {
                warn!("Wanted could not move an automatic request on: {error}");
            }
        }
        Ok(())
    }

    /// ListenBrainz's fresh releases for watched artists (matched through merged ids too).
    pub async fn fresh_pass(&self) -> Result<(), WantedError> {
        let Some(fresh) = self.world.fresh_releases().await else {
            return Ok(());
        };
        let now = self.world.now_ms();
        let touched: Vec<String> = self
            .world
            .store()
            .await?
            .write(move |tx| {
                let mut touched: Vec<String> = Vec::new();
                for release in &fresh {
                    for (at, mbid) in release.artist_mbids.iter().enumerate() {
                        let Some(watched) = rows::watched_artist_for(tx, mbid)? else {
                            continue;
                        };
                        let fact = ReleaseFact {
                            rg_mbid: release.rg_mbid.clone(),
                            artist_mbid: watched.clone(),
                            artist: release.artist_credit.clone(),
                            title: release.title.clone(),
                            date: release.date.clone(),
                            precision: DatePrecision::of(&release.date),
                            primary_type: release.primary_type.clone(),
                            secondary_types: release.secondary_type.iter().cloned().collect(),
                            first_credited: at == 0,
                            first_seen_utc: now,
                            checked_utc: now,
                            source: SourceKind::ListenBrainz,
                        };
                        if rows::put_source(tx, &fact, false)? && !touched.contains(&watched) {
                            touched.push(watched);
                        }
                    }
                }
                Ok(touched)
            })
            .await?;
        for artist in touched {
            self.auto_get(&artist, now).await?;
        }
        Ok(())
    }

    /// The daily refresh: every request not settled moves one step.
    pub async fn advance_all(&self) -> Result<usize, WantedError> {
        let list = self.world.store().await?.read(rows::moving_requests).await?;
        for request in &list {
            if let Err(error) = self.advance(request).await {
                warn!("Wanted could not move a request on: {error}");
            }
        }
        Ok(list.len())
    }

    /// Requests that follow a Family request, every pass (a memory read each).
    pub async fn advance_family(&self) -> Result<usize, WantedError> {
        let list = self.world.store().await?.read(rows::family_requests).await?;
        for request in &list {
            if let Err(error) = self.advance(request).await {
                warn!("Wanted could not follow a Family request: {error}");
            }
        }
        Ok(list.len())
    }

    /// A download ended: a failure is kept for its person (and their album requests retry); a
    /// landing clears it and checks whether those requests' albums are here now.
    pub async fn apply_end(&self, note: EndNote) -> Result<(), WantedError> {
        let now = self.world.now_ms();
        let (changed, touched) = self
            .world
            .store()
            .await?
            .write(move |tx| {
                let mut changed = false;
                let mut touched = Vec::new();
                for (person, want) in &note.wants {
                    match want {
                        EndWant::Failed(why) => {
                            rows::put_failure(
                                tx,
                                &Failure {
                                    username: person.clone(),
                                    key: note.key.clone(),
                                    kind: FailureKind::Acq,
                                    title: note.title.clone(),
                                    artist: note.artist.clone(),
                                    album: note.album.clone(),
                                    why: why.clone(),
                                    at: now,
                                    gave_up: true,
                                },
                            )?;
                            changed = true;
                            for album in &note.album_keys {
                                for request in rows::requests_for_key(tx, person, album)? {
                                    if request.state == WantedState::Getting {
                                        rows::set_state(
                                            tx,
                                            person,
                                            &request.rg_mbid,
                                            WantedState::Retrying,
                                            why,
                                            now,
                                        )?;
                                    }
                                }
                            }
                        }
                        EndWant::Landed => {
                            changed |= rows::delete_failure(tx, person, &note.key)? > 0;
                            for album in &note.album_keys {
                                touched.extend(rows::requests_for_key(tx, person, album)?);
                            }
                        }
                        EndWant::Left => changed |= rows::delete_failure(tx, person, &note.key)? > 0,
                        EndWant::Open => {}
                    }
                }
                Ok((changed, touched))
            })
            .await?;
        if changed {
            self.world.failures_changed();
        }
        for request in &touched {
            self.advance(request).await?;
        }
        Ok(())
    }

    /// Every failed download and not-found import song, for Needs attention.
    pub async fn failure_notes(&self) -> Result<Vec<FailureNote>, WantedError> {
        let failures = self
            .world
            .store()
            .await?
            .read(|conn| rows::failures_of(conn, None))
            .await?;
        let mut notes: Vec<FailureNote> = failures
            .into_iter()
            .map(|failure| FailureNote {
                user: failure.username,
                key: format!("acq:{}", failure.key),
                import: false,
                title: failure.title,
                artist: failure.artist,
                album: failure.album,
                why: failure.why,
                at_ms: failure.at,
            })
            .collect();
        notes.extend(
            self.world
                .not_found_imports(None)
                .into_iter()
                .map(|import| FailureNote {
                    user: import.owner,
                    key: format!("imp:{}", import.key),
                    import: true,
                    title: import.title,
                    artist: import.artist,
                    album: import.album,
                    why: import.why,
                    at_ms: import.at_ms,
                }),
        );
        Ok(notes)
    }
}
