//! The acquisition tracker: the live progress list. The pure helpers (`fraction_of`,
//! `user_safe`) are `octo_core::common::acquisition_tracker`.
//!
//! A bookkeeping mistake must never cost anyone a song. Nothing here can fail short of a panic,
//! and a listener's panic is caught and logged.

use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use futures::FutureExt;
use futures::future::BoxFuture;
use octo_core::common::Clock;
use octo_core::common::acquisition_tracker::{fraction_of, user_safe};
use octo_core::common::dotnet::{self, compare_ordinal_ignore_case, eq_ignore_case, to_lower_invariant};
use octo_core::models::download::{AcquisitionCandidate, AcquisitionEvent, AcquisitionHeard};
use octo_core::settings::SettingsStore;
#[cfg(test)]
use octo_media::tags::TagFile;
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info};

use super::SoulseekHoldStore;
use crate::services::framework::DotnetDictionary;
use crate::services::gate::library_read::open_tags;
use crate::services::library::library_api::LibraryApi;
use crate::services::local::ILocalLibraryService;
use crate::services::outside_music::{SAVES_OFF_WAITING, outside_saves};
use crate::services::subsonic::NavidromeIdentityService;

/// Where one acquisition has got to. Sent to clients in lower case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum AcquisitionState {
    /// Accepted, waiting for the worker.
    #[default]
    Queued,
    /// Looking for a source or a peer.
    Searching,
    /// Bytes are flowing.
    Downloading,
    /// The duration check and the fingerprint.
    Verifying,
    /// Placed, tagged and registered; waiting for Navidrome to show it.
    Importing,
    Done,
    Failed,
}

impl AcquisitionState {
    /// The state's name, capitalized.
    pub fn name(self) -> &'static str {
        match self {
            AcquisitionState::Queued => "Queued",
            AcquisitionState::Searching => "Searching",
            AcquisitionState::Downloading => "Downloading",
            AcquisitionState::Verifying => "Verifying",
            AcquisitionState::Importing => "Importing",
            AcquisitionState::Done => "Done",
            AcquisitionState::Failed => "Failed",
        }
    }

    /// The member's name in lower case, as clients are sent it.
    pub fn wire_name(self) -> &'static str {
        match self {
            AcquisitionState::Queued => "queued",
            AcquisitionState::Searching => "searching",
            AcquisitionState::Downloading => "downloading",
            AcquisitionState::Verifying => "verifying",
            AcquisitionState::Importing => "importing",
            AcquisitionState::Done => "done",
            AcquisitionState::Failed => "failed",
        }
    }
}

/// What a row is for. Sent to clients as is.
pub mod acquisition_kinds {
    /// A heart, a play or an album walk.
    pub const DOWNLOAD: &str = "download";
    /// A higher quality copy of a song already in the library.
    pub const UPGRADE: &str = "upgrade";
    /// The one copy someone picked from Find songs.
    pub const PICK: &str = "pick";
    /// A hearted album's own row, whatever its state: no one song, so nothing to find songs for.
    pub const ALBUM: &str = "album";
}

pub use octo_core::models::download::acquisition_event::acquisition_event_kinds;

/// One acquisition as a reader sees it. A copy, so it never changes under them.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AcquisitionSnapshot {
    pub id: String,
    pub provider: String,
    pub external_id: String,
    pub artist: Option<String>,
    pub title: Option<String>,
    pub album: Option<String>,
    pub requested_by: Vec<String>,
    pub source: Option<String>,
    pub state: AcquisitionState,
    pub progress: Option<f64>,
    pub bytes_done: Option<i64>,
    pub bytes_total: Option<i64>,
    pub started_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub error: Option<String>,
    pub library_id: Option<String>,
    pub ahead: Option<i32>,
    pub note: Option<String>,
    /// The row's own key ("provider:id"), which getAcquisition reads it by.
    pub key: String,
    /// What the row is for: [`acquisition_kinds`].
    pub kind: String,
    /// The copy being fetched, once one is chosen: its quality and its peer.
    pub quality: Option<String>,
    pub peer: Option<String>,
    /// How many lines its log has.
    pub log_lines: i32,
    /// The log itself, oldest first; only [`AcquisitionTracker::detail`] fills it in.
    pub events: Option<Vec<AcquisitionEvent>>,
    /// The row waits in a hold whose heard audio the person may keep anyway. A person's list sets
    /// it for them alone, from the holds they wait in.
    pub keep_anyway: bool,
    /// How many held tracks a hearted album's row holds, filled in from the holds when a person's
    /// list is read; None on every other row.
    pub held_tracks: Option<i32>,
    /// The row's copy plays from where it waits aside for Lidarr's download of its artist: it is
    /// still waiting, whatever its state says.
    pub waits_aside: bool,
    /// The row is parked waiting for a closed music or members folder: it is never pruned while
    /// parked and renders as waiting on activity views.
    pub parked: bool,
    /// Some heart of the person asking can be taken back on this row (what the Remove control
    /// reads). A person's list sets it for them alone; the dashboard's list sets it when anyone's
    /// heart of the row can be taken back.
    pub removable: bool,
}

/// What the Remove control reads of a row that has not ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenRow {
    /// What the row is for: [`acquisition_kinds`].
    pub kind: String,
    /// Who owns it, first spelling kept.
    pub owners: Vec<String>,
    /// A hold record of it is live.
    pub held: bool,
}

/// Facts of an in-progress row cancelled by an admin, returned so the coordinator can cancel
/// child tracks and release every owner's holds/follows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CancelledRow {
    pub kind: String,
    pub owners: Vec<String>,
    /// Child `(provider, external_id)` keys belonging to an album claim (empty for songs).
    pub album_songs: Vec<(String, String)>,
}

/// A song of a hearted album whose row has not ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlbumSong {
    pub provider: String,
    pub external_id: String,
    /// It waits for its turn: queued, and no source has looked for it yet.
    pub waits: bool,
}

/// How one person's want of a song stands. A want is born when that person's interest in the
/// song is known (a heart, a request, a hold they are in, an album heart that lists it) and ends
/// by its own outcome: only the fetch that serves that person sets it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WantOutcome {
    /// Still wanted: something fetches it, or may yet.
    Open,
    /// The file is placed at `path`; `library_id` is what Navidrome showed it as, once it has.
    Landed {
        path: Option<String>,
        library_id: Option<String>,
    },
    /// Nothing got it; the line is what the row says.
    Failed(String),
    /// Whoever serves this want will try again by itself, and the line says what for.
    Later(String),
    /// The person took their heart back.
    Left,
}

/// One person's want of the song, as an end tells it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WantEnd {
    pub person: String,
    pub outcome: WantOutcome,
}

/// How a row ended. `library_id` is set only for a song Navidrome showed; `album_keys` are
/// the hearted albums the song was fetched for; `wants` is each person's own outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcquisitionEnd {
    pub key: String,
    pub artist: Option<String>,
    pub title: Option<String>,
    pub done: bool,
    pub library_id: Option<String>,
    pub album_keys: Vec<String>,
    /// Where the file was placed, when the row was told.
    pub path: Option<String>,
    /// The file was already in the library before this run asked for it: nothing was
    /// downloaded, the row only found the copy that was there.
    pub already_there: bool,
    /// The wants this end tells of: each person's own outcome. A landing tells the wants it
    /// landed; a row nobody owns tells none.
    pub wants: Vec<WantEnd>,
}

impl AcquisitionEnd {
    /// Whether this end is `who`'s to hear: it names their want (or a want nobody owns), or it
    /// names no want at all, or `who` is a sign-in that names nobody.
    pub fn speaks_for(&self, who: &str) -> bool {
        self.wants.is_empty()
            || who.starts_with(UNNAMED_PREFIX)
            || self
                .wants
                .iter()
                .any(|want| want.person.is_empty() || eq_ignore_case(&want.person, who.trim()))
    }

    /// The want of `who` this end tells.
    pub fn want_of(&self, who: &str) -> Option<&WantOutcome> {
        self.wants
            .iter()
            .find(|want| eq_ignore_case(&want.person, who.trim()))
            .map(|want| &want.outcome)
    }

    /// The library song and the placed file of `who`'s want that landed, as this end tells it:
    /// the want's own, else the end's.
    pub fn landing_of(&self, who: &str) -> Option<(Option<String>, Option<String>)> {
        match self.want_of(who) {
            Some(WantOutcome::Landed { path, library_id }) => Some((library_id.clone(), path.clone())),
            Some(_) => None,
            None => self.done.then(|| (self.library_id.clone(), self.path.clone())),
        }
    }
}

/// What a sign-in that names nobody is filed as, before its fingerprint.
pub const UNNAMED_PREFIX: &str = "API key ";

/// The line a want ends with when its fetch was dropped without saying how it went (a panic, a
/// future that was dropped).
pub const UNSAID_LINE: &str = "Octo hit an error getting this song.";

/// Finds the Navidrome id of a placed file from its artist, title and path. `Err` when the
/// lookup failed.
pub type LibraryLookup =
    Arc<dyn Fn(String, String, String) -> BoxFuture<'static, anyhow::Result<Option<String>>> + Send + Sync>;

/// Asks Navidrome to scan.
pub type Rescan = Arc<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>;

/// Whether a person sees a library song (`person`, the row's key, then the song's Navidrome id):
/// a want lands only in a library its person sees, so one person's copy never lands another's
/// want. A person who has a copy of their own of the row's song sees it too.
pub type Visibility = Arc<dyn Fn(String, String, String) -> BoxFuture<'static, bool> + Send + Sync>;

/// Whether anything still fetches a song for a person (provider, id, person).
pub type Fetches = Arc<dyn Fn(&str, &str, &str) -> bool + Send + Sync>;

/// Told when a row ends.
pub type EndedListener = Arc<dyn Fn(&AcquisitionEnd) + Send + Sync>;

/// Told, with the row's key, when a line arrives for a row that has already ended.
pub type LoggedAfterEndListener = Arc<dyn Fn(&str) + Send + Sync>;

/// What the tracker looks in Navidrome with when a song was imported. None of them depends on
/// the tracker, so they are simply handed over at construction.
#[derive(Clone)]
pub struct TrackerServices {
    pub identity: NavidromeIdentityService,
    pub resolver: Arc<dyn LibraryApi>,
    pub library: Arc<dyn ILocalLibraryService>,
}

/// How an imported song is looked for in Navidrome, and the test seams (`rescan`,
/// `library_lookup`).
#[derive(Clone)]
pub struct WatchSettings {
    /// Every `visibility_poll` for `visibility_attempts` tries, then every
    /// `slow_visibility_poll` for `slow_visibility_attempts` more. About ten minutes in all,
    /// because a song the app is waiting on should arrive with its id, not after the next full
    /// sync.
    pub visibility_poll: Duration,
    pub visibility_attempts: i32,
    pub slow_visibility_poll: Duration,
    pub slow_visibility_attempts: i32,

    /// After this many tries without the song, Navidrome is asked to scan once, past the
    /// debounce. A scan takes seconds, so a song still missing after a minute usually means the
    /// scan that should have found it was swallowed by the debounce behind another one.
    pub rescan_after_attempts: i32,

    /// Asks Navidrome to scan. Tests set it; otherwise the library service does.
    pub rescan: Option<Rescan>,

    /// Finds the Navidrome id of a placed file. `None` (with no services) means nothing can
    /// look, and an imported song is then done at once. Tests set it; otherwise the song path
    /// resolver answers.
    pub library_lookup: Option<LibraryLookup>,
}

impl Default for WatchSettings {
    fn default() -> Self {
        WatchSettings {
            visibility_poll: Duration::from_secs(5),
            visibility_attempts: 36,
            slow_visibility_poll: Duration::from_secs(15),
            slow_visibility_attempts: 28,
            rescan_after_attempts: 12,
            rescan: None,
            library_lookup: None,
        }
    }
}

struct Entry {
    provider: String,
    external_id: String,
    client_id: Option<String>,
    artist: Option<String>,
    title: Option<String>,
    album: Option<String>,
    /// Case-insensitive, first spelling kept.
    owners: Vec<String>,
    source: Option<String>,
    state: AcquisitionState,
    progress: Option<f64>,
    bytes_done: Option<i64>,
    bytes_total: Option<i64>,
    started_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    error: Option<String>,
    library_id: Option<String>,

    /// A short line for the listener, such as which source is being tried now.
    note: Option<String>,

    /// Order of arrival. Tracks an album walk lists together share a start time,
    /// so this, not the time, is what says which of them is ahead.
    seq: i64,

    /// Bumped on every restart, so a watcher left over from an earlier run of the
    /// same song can never finish the new one.
    run: i32,

    kind: String,

    /// The copy being fetched, once one is chosen: its quality and its peer.
    quality: Option<String>,
    peer: Option<String>,

    /// The log of this run, oldest first.
    events: Vec<AcquisitionEvent>,

    /// The source the log last said it was looking on, so it says so once.
    logged_source: Option<String>,

    /// Where this run placed or found the file.
    path: Option<String>,

    /// This run found the file already in the library rather than downloading it.
    already_there: bool,

    /// A hold record of this acquisition is live: the row never expires and never falls to the
    /// cap until [`AcquisitionTracker::release_row`] finds none left.
    held: bool,

    /// The hold offers to keep the heard audio anyway.
    keep_anyway: bool,

    /// The line this run's row keeps once it is done: what was kept and why.
    done_line: Option<String>,

    /// The line the row says over its own while its copy waits aside for Lidarr, and the last line
    /// it keeps when that wait ended with something worth saying.
    aside_line: Option<String>,

    /// The row's copy waits aside: the row never expires and never falls to the cap meanwhile.
    aside: bool,

    /// The row is parked waiting for a closed folder: the row never expires and never falls to
    /// the cap meanwhile.
    parked: bool,

    /// What the shim's round says over the row's own line while YouTube cannot be asked: shown
    /// only while the row is held and unfinished, never kept by a hold record.
    shim_note: Option<String>,

    /// Each person's want of this run of the row. The row's end is worked out from them.
    wants: Vec<Want>,

    /// A hearted album's row has told its end to these people: it tells it once, so a track
    /// held late that draws the row again never makes it a new end. Cleared when someone new
    /// hearts the album.
    told: Option<Vec<String>>,

    /// The family pool has settled this run's file: a want that goes back to open when a watch
    /// ends is looked at again, whichever of the two came first.
    settled: bool,

    /// Where the pool moved the file in the shared library, when it did.
    moved_to: Option<String>,
}

/// One person's want of a song, with when its outcome was set.
struct Want {
    /// First spelling kept; compared ignoring case. Empty for a row nobody owns.
    person: String,
    outcome: WantOutcome,
    /// Order of the change, so the newest failure is the one the row says.
    at: i64,
    /// The paths of the files placed for this want that Navidrome has not shown yet, so the
    /// library each landed in is not known: the want reads landed once one is, in a library its
    /// person sees, and open again when none is.
    landing: Vec<String>,
    /// Its end has been told to the listeners.
    told: bool,
    /// How many turns ([`Attempt`]) that speak for it are live. Whoever else says the want failed
    /// is left unheard while one is: its turn decides.
    claims: u32,
    /// The line a failure said while a turn spoke for the want and so was left unheard, kept for
    /// [`AcquisitionTracker::settle_deferred`] once the turn is withdrawn and nothing fetches the song.
    deferred: Option<String>,
}

impl Want {
    fn new(person: &str, outcome: WantOutcome, at: i64) -> Want {
        Want {
            person: person.to_string(),
            outcome,
            at,
            landing: Vec::new(),
            told: false,
            claims: 0,
            deferred: None,
        }
    }

    /// The file is placed and the want says so: nothing more decides it but the library.
    fn landed(&self) -> bool {
        matches!(self.outcome, WantOutcome::Landed { .. }) && self.landing.is_empty()
    }

    fn open(&self) -> bool {
        matches!(self.outcome, WantOutcome::Open | WantOutcome::Later(_))
    }
}

impl Entry {
    fn finished(&self) -> bool {
        matches!(self.state, AcquisitionState::Done | AcquisitionState::Failed)
    }

    /// The row waits for work, so time never takes it: a hold, a copy waiting aside, or a parked
    /// request waiting on a closed folder.
    fn waits(&self) -> bool {
        self.held || self.aside || self.parked
    }
}

/// How the tracks a hearted album's claim lists stand: how many it lists, whether one landed (or
/// is landing), and whether one still runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AlbumTally {
    pub listed: usize,
    pub landed: bool,
    pub running: bool,
}

/// Who hearted an album, so its tracks are theirs when the walk lists them.
struct AlbumClaim {
    owners: Vec<String>,
    track_keys: Vec<String>,
    updated_at: DateTime<Utc>,
    /// A song of the claim landed since someone last hearted the album, so it still reads landed
    /// when the finished rows have aged off the list.
    landed: bool,
}

#[derive(Default)]
struct State {
    seq: i64,
    entries: DotnetDictionary<Entry>,
    albums: DotnetDictionary<AlbumClaim>,
    /// Rows a taken-back heart hides from its person until its cleanup: (row key, lower-case name).
    taken_back: std::collections::HashSet<(String, String)>,
    /// Row keys explicitly cancelled by an admin with cancellation timestamp, cleared when the row
    /// is newly started again or pruned after `STALLED_RETENTION`.
    cancelled_keys: std::collections::HashMap<String, DateTime<Utc>>,
}

/// Live progress of every hearted download, from the moment the star is accepted until a while
/// after it ends, so a client can draw a ring on the button it was tapped on. Each row keeps a
/// log of what happened on the way (the searches, the copies found, the one chosen and why, the
/// checks, the tags, the cover and the lyrics), which the apps' downloads drawer shows.
///
/// Observation only. Nothing in the download path reads it back, and no method here fails: a
/// bookkeeping mistake must never cost anyone a song. Held in memory and gone on a restart,
/// which is fine, because the fetched-songs log still says what finished.
///
/// Keyed by provider and external id, the two things every stage of the pipeline already has.
/// The id the client starred rides along so the client can find its own row again.
pub struct AcquisitionTracker {
    state: Mutex<State>,
    services: Option<TrackerServices>,
    clock: Clock,
    watch: Mutex<WatchSettings>,
    listeners: Mutex<Vec<(u64, EndedListener)>>,
    logged_after_end: Mutex<Vec<(u64, LoggedAfterEndListener)>>,
    next_listener: AtomicU64,
    /// Rows a download ahead is working on: its lines never land in a row that has ended.
    hushed: Mutex<std::collections::HashSet<String>>,
    /// This app's stop: while it is canceled no row is failed and no end is told.
    stop: Mutex<Option<CancellationToken>>,
    /// Counts want changes, so the newest failure is the one a row says.
    stamp: std::sync::atomic::AtomicI64,
    /// Which libraries a person sees; None sees every one.
    visibility: Mutex<Option<Visibility>>,
    /// Whether anything still fetches a song for a person, asked when a withdrawn turn lets go of
    /// the last claim on a want whose failure was left unheard; None answers no.
    fetches: Mutex<Option<Fetches>>,
    saves: Mutex<Option<Arc<SettingsStore>>>,
}

thread_local! {
    /// The ends raised on this thread while [`AcquisitionTracker::deferring`] runs: told when it
    /// returns, with whatever lock its caller held gone.
    static DEFERRED: std::cell::RefCell<Option<Vec<(Vec<EndedListener>, AcquisitionEnd)>>> =
        const { std::cell::RefCell::new(None) };
}

thread_local! {
    /// What was asked to run once the locks of [`AcquisitionTracker::deferring`]'s caller are gone.
    static AFTER_LOCKS: std::cell::RefCell<Vec<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// The key every stage of the pipeline files a song under.
pub fn key_of(provider: &str, external_id: &str) -> String {
    format!("{}:{external_id}", to_lower_invariant(provider.trim()))
}

fn add_owner(owners: &mut Vec<String>, username: Option<&str>) {
    if let Some(username) = username.filter(|u| !dotnet::is_blank(u)) {
        let username = username.trim();
        if !owners.iter().any(|o| eq_ignore_case(o, username)) {
            owners.push(username.to_string());
        }
    }
}

/// The names a taken-back heart hides `key`'s row from, in lower case.
fn hidden_of(state: &State, key: &str) -> Vec<String> {
    state
        .taken_back
        .iter()
        .filter(|(row, _)| row == key)
        .map(|(_, user)| user.clone())
        .collect()
}

fn union_owners(owners: &mut Vec<String>, more: &[String]) {
    for owner in more {
        add_owner(owners, Some(owner));
    }
}

/// Makes the row's wants say who owns it: each owner has one, open again only when the call that
/// asks (`asked`, the people it names) names them after theirs failed or they left, and whoever is
/// no longer an owner has left. A finished row's wants are told, so they stay as they are.
fn sync_wants(entry: &mut Entry, stamp: i64, asked: &[String]) {
    if entry.finished() {
        return;
    }
    for owner in &entry.owners {
        match entry
            .wants
            .iter_mut()
            .find(|want| eq_ignore_case(&want.person, owner))
        {
            None => entry.wants.push(Want::new(owner, WantOutcome::Open, stamp)),
            Some(want)
                if matches!(want.outcome, WantOutcome::Left | WantOutcome::Failed(_))
                    && asked.iter().any(|person| eq_ignore_case(person, owner)) =>
            {
                want.outcome = WantOutcome::Open;
                want.at = stamp;
                want.told = false;
            }
            Some(_) => {}
        }
    }
    for want in &mut entry.wants {
        let owns = entry
            .owners
            .iter()
            .any(|owner| eq_ignore_case(owner, &want.person));
        if !owns
            && !want.person.is_empty()
            && matches!(want.outcome, WantOutcome::Open | WantOutcome::Later(_))
        {
            want.outcome = WantOutcome::Left;
            want.at = stamp;
        }
    }
}

fn name(entry: &mut Entry, artist: Option<&str>, title: Option<&str>, album: Option<&str>) {
    if let Some(artist) = artist.filter(|a| !dotnet::is_blank(a)) {
        entry.artist = Some(artist.to_string());
    }
    if let Some(title) = title.filter(|t| !dotnet::is_blank(t)) {
        entry.title = Some(title.to_string());
    }
    if let Some(album) = album.filter(|a| !dotnet::is_blank(a)) {
        entry.album = Some(album.to_string());
    }
}

fn blank(value: &str) -> bool {
    dotnet::is_blank(value)
}

/// The artist and title in the placed file's own tags, read on a blocking thread: the first
/// performer (else the first album artist) and the title. None when the file cannot be read or
/// either is blank.
async fn own_names(path: &str) -> Option<(String, String)> {
    let path = path.to_string();
    tokio::task::spawn_blocking(move || {
        let file = open_tags(&path).ok()?;
        let artist = file
            .first_performer()
            .filter(|a| !blank(a))
            .or_else(|| file.first_album_artist().filter(|a| !blank(a)))?;
        let title = file.title().filter(|t| !blank(t))?;
        Some((artist.trim().to_string(), title.trim().to_string()))
    })
    .await
    .ok()
    .flatten()
}

/// The names the watch asks Navidrome by, in order: the file's own artist and title, then the
/// request's, unless they are the same ignoring case and surrounding spaces.
fn names_to_ask(own: Option<(String, String)>, artist: String, title: String) -> Vec<(String, String)> {
    let mut names: Vec<(String, String)> = own.into_iter().collect();
    let asked_already = names
        .iter()
        .any(|(a, t)| eq_ignore_case(a.trim(), artist.trim()) && eq_ignore_case(t.trim(), title.trim()));
    if !asked_already {
        names.push((artist, title));
    }
    names
}

/// The first id Navidrome gives for the placed file under any of `names`, asked in order. A
/// lookup that fails or panics counts as no answer.
async fn look_up(lookup: &LibraryLookup, names: &[(String, String)], path: &str) -> Option<String> {
    for (artist, title) in names {
        let id = match AssertUnwindSafe(lookup(artist.clone(), title.clone(), path.to_string()))
            .catch_unwind()
            .await
        {
            Ok(Ok(id)) => id,
            Ok(Err(e)) => {
                debug!("Library lookup for {path} failed: {e}");
                None
            }
            Err(_) => {
                debug!("Library lookup for {path} failed");
                None
            }
        };
        if let Some(id) = id.filter(|i| !blank(i)) {
            return Some(id);
        }
    }
    None
}

impl AcquisitionTracker {
    /// How long a finished or failed entry stays visible.
    pub const FINISHED_RETENTION: TimeDelta = TimeDelta::hours(3);

    /// Lines kept per run of a download. A walk of five peers with every check logs about
    /// thirty; past this the oldest lines after the first go.
    pub const MAX_EVENTS: usize = 150;

    /// Copies kept on one line of the log.
    pub const MAX_CANDIDATES_PER_EVENT: usize = 30;

    /// How long an entry that is still running may go without any news before it is dropped.
    /// Generous on purpose: a star can wait behind a whole album for hours. This only exists so
    /// a run that ended somewhere nothing reported it cannot sit in the list forever.
    pub const STALLED_RETENTION: TimeDelta = TimeDelta::hours(24);

    pub const CAPACITY: usize = 500;

    /// `services` are what an imported song is looked for in Navidrome with; `None` (as the
    /// tests build it) means only the [`WatchSettings`] seams can look.
    pub fn new(services: Option<TrackerServices>, clock: Clock) -> Self {
        AcquisitionTracker {
            state: Mutex::new(State::default()),
            services,
            clock,
            watch: Mutex::new(WatchSettings::default()),
            listeners: Mutex::new(Vec::new()),
            logged_after_end: Mutex::new(Vec::new()),
            next_listener: AtomicU64::new(1),
            hushed: Mutex::new(std::collections::HashSet::new()),
            stop: Mutex::new(None),
            stamp: std::sync::atomic::AtomicI64::new(0),
            visibility: Mutex::new(None),
            fetches: Mutex::new(None),
            saves: Mutex::new(None),
        }
    }

    /// Whether anything still fetches the song (provider, id) for the person. A turn withdrawn
    /// after the chain that failed has gone asks it, so the want it held does not wait for nothing.
    pub fn use_fetches(&self, fetches: Fetches) {
        *self.fetches.lock() = Some(fetches);
    }

    /// The settings whose Outside music mode the rows read: while this server does not save songs
    /// found online, a row still waiting says so.
    pub fn use_settings(&self, settings: Arc<SettingsStore>) {
        *self.saves.lock() = Some(settings);
    }

    fn saves_off(&self) -> bool {
        self.saves
            .lock()
            .as_ref()
            .is_some_and(|settings| outside_saves(&settings.current()).is_err())
    }

    /// Which libraries a person sees. A file that landed in a library shows up as that person's
    /// want landing only when they see it; without this, every want sees every library.
    pub fn use_visibility(&self, visibility: Visibility) {
        *self.visibility.lock() = Some(visibility);
    }

    /// Whether the tracker's own lock is held now, for tests that watch where ends are told.
    #[cfg(test)]
    pub fn locked(&self) -> bool {
        self.state.is_locked()
    }

    /// The next number for a want change.
    fn tick(&self) -> i64 {
        self.stamp.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// The app's stop. Once it is canceled, nothing is decided here: no row is failed and no
    /// end is told, whatever a chain noted on its way out.
    pub fn use_stop(&self, stop: CancellationToken) {
        *self.stop.lock() = Some(stop);
    }

    /// Whether the app is stopping.
    pub fn stopping(&self) -> bool {
        self.stop
            .lock()
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
    }

    /// Runs `work`; every end raised on this thread meanwhile is told when it returns. For a
    /// caller that holds a lock of its own while it changes rows: its listeners then run with
    /// that lock gone.
    pub fn deferring<R>(&self, work: impl FnOnce() -> R) -> R {
        if DEFERRED.with(|held| held.borrow().is_some()) {
            return work();
        }
        DEFERRED.with(|held| *held.borrow_mut() = Some(Vec::new()));
        let result = catch_unwind(AssertUnwindSafe(work));
        let ends = DEFERRED.with(|held| held.borrow_mut().take()).unwrap_or_default();
        for (listeners, ended) in ends {
            tell(&listeners, &ended);
        }
        let later = AFTER_LOCKS.with(|list| std::mem::take(&mut *list.borrow_mut()));
        for work in later {
            work();
        }
        match result {
            Ok(result) => result,
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }

    /// Runs `work` once the [`Self::deferring`] this thread is in returns, with every lock its
    /// caller held gone; at once when this thread is in none.
    pub fn after_locks(&self, work: impl FnOnce() + 'static) {
        if DEFERRED.with(|held| held.borrow().is_some()) {
            AFTER_LOCKS.with(|list| list.borrow_mut().push(Box::new(work)));
        } else {
            work();
        }
    }

    /// A download ahead is working on this row's song: until [`Self::unhush`], its lines are
    /// kept only while the row is running.
    pub fn hush(&self, provider: &str, external_id: &str) {
        self.hushed.lock().insert(key_of(provider, external_id));
    }

    /// The download ahead is over.
    pub fn unhush(&self, provider: &str, external_id: &str) {
        self.hushed.lock().remove(&key_of(provider, external_id));
    }

    /// Subscribes to lines that arrive for a row that has already ended (lyrics, an upgrade's
    /// verdict), told the row's key outside the lock, so a saved copy of the log can catch up. A
    /// listener that panics is logged and skipped.
    pub fn subscribe_logged_after_end(&self, listener: LoggedAfterEndListener) -> u64 {
        let id = self.next_listener.fetch_add(1, Ordering::SeqCst);
        self.logged_after_end.lock().push((id, listener));
        id
    }

    /// Changes how an imported song is watched for, and the test seams.
    pub fn configure_watch(&self, change: impl FnOnce(&mut WatchSettings)) {
        change(&mut self.watch.lock());
    }

    /// Subscribes to rows ending. Told outside the lock. A listener that panics is logged and
    /// skipped, so it can never cost anyone a song.
    pub fn subscribe_ended(&self, listener: EndedListener) -> u64 {
        let id = self.next_listener.fetch_add(1, Ordering::SeqCst);
        self.listeners.lock().push((id, listener));
        id
    }

    /// Drops a listener [`Self::subscribe_ended`] added.
    pub fn unsubscribe_ended(&self, id: u64) {
        self.listeners.lock().retain(|(listener, _)| *listener != id);
    }

    fn now(&self) -> DateTime<Utc> {
        self.clock.now()
    }

    // ---------------------------------------------------------------------------------------
    // Starting
    // ---------------------------------------------------------------------------------------

    /// A star on a song was accepted. Starts an entry, or restarts one that already finished,
    /// or adds this user to one that is still running (a second heart joins the same download).
    #[allow(clippy::too_many_arguments)] // one argument per fact a row starts with
    pub fn begin(
        &self,
        provider: &str,
        external_id: &str,
        client_id: Option<&str>,
        requested_by: Option<&str>,
        artist: Option<&str>,
        title: Option<&str>,
        album: Option<&str>,
    ) {
        self.begin_kind(
            provider,
            external_id,
            client_id,
            requested_by,
            artist,
            title,
            album,
            acquisition_kinds::DOWNLOAD,
        );
    }

    /// [`Self::begin`] for a row of another kind: an upgrade, or a pick from Find songs.
    #[allow(clippy::too_many_arguments)] // one argument per fact a row starts with
    pub fn begin_kind(
        &self,
        provider: &str,
        external_id: &str,
        client_id: Option<&str>,
        requested_by: Option<&str>,
        artist: Option<&str>,
        title: Option<&str>,
        album: Option<&str>,
        kind: &str,
    ) {
        self.begin_as(
            provider,
            external_id,
            client_id,
            requested_by,
            (artist, title, album),
            kind,
            true,
        );
    }

    /// [`Self::begin`] for a row a hold opens again (a held run, a "not yet proven" hold): a person
    /// a taken-back heart hides the row from is not added back.
    #[allow(clippy::too_many_arguments)] // one argument per fact a row starts with
    pub fn begin_for_hold(
        &self,
        provider: &str,
        external_id: &str,
        client_id: Option<&str>,
        requested_by: Option<&str>,
        artist: Option<&str>,
        title: Option<&str>,
        album: Option<&str>,
    ) {
        self.begin_as(
            provider,
            external_id,
            client_id,
            requested_by,
            (artist, title, album),
            acquisition_kinds::DOWNLOAD,
            false,
        );
    }

    /// Starts or joins a row. A fresh ask (`fresh_ask`) shows the row to its asker again even
    /// when a taken-back heart hid it; a hold's own ask keeps such a person off it.
    #[allow(clippy::too_many_arguments)] // one argument per fact a row starts with
    fn begin_as(
        &self,
        provider: &str,
        external_id: &str,
        client_id: Option<&str>,
        requested_by: Option<&str>,
        (artist, title, album): (Option<&str>, Option<&str>, Option<&str>),
        kind: &str,
        fresh_ask: bool,
    ) {
        if blank(provider) || blank(external_id) {
            return;
        }
        let now = self.now();
        let stamp = self.tick();
        let mut state = self.state.lock();
        let key = key_of(provider, external_id);
        state.cancelled_keys.remove(&key);
        if fresh_ask && let Some(asker) = requested_by.filter(|user| !blank(user)) {
            state
                .taken_back
                .remove(&(key.clone(), to_lower_invariant(asker.trim())));
        }
        let hidden = hidden_of(&state, &key);
        let fresh = state.entries.get(&key).is_none_or(Entry::finished);
        let entry = open(&mut state, provider, external_id, true, now);
        if let Some(client_id) = client_id.filter(|c| !blank(c)) {
            entry.client_id = Some(client_id.to_string());
        }
        // A heart joining a pick or an upgrade does not make it a plain download.
        if fresh || kind != acquisition_kinds::DOWNLOAD {
            entry.kind = kind.to_string();
        }
        add_owner(&mut entry.owners, requested_by);
        entry
            .owners
            .retain(|owner| !hidden.contains(&to_lower_invariant(owner.trim())));
        let asked: Vec<String> = requested_by
            .filter(|user| !blank(user))
            .map(|user| user.trim().to_string())
            .into_iter()
            .collect();
        sync_wants(entry, stamp, &asked);
        name(entry, artist, title, album);
        // No name on the line: a row is shared by everyone who asked for the song, and each of
        // them reads the same log.
        if fresh {
            let text = match kind {
                acquisition_kinds::UPGRADE => "Asked for a higher quality copy",
                acquisition_kinds::PICK => "Asked for the copy you picked",
                _ => "Asked for",
            };
            add(entry, now, acquisition_event_kinds::QUEUED, text, None, None);
        }
        prune(&mut state, now);
    }

    /// An acquisition entered the hold path: its row is opened (or reopened), set searching with
    /// `note` as its line, given these owners, and held, so it never expires and never falls to
    /// the cap while a hold record of it lives. `keep_anyway` offers to keep the heard audio.
    pub fn hold_row(
        &self,
        provider: &str,
        external_id: &str,
        owners: &[String],
        note: &str,
        keep_anyway: bool,
    ) {
        self.hold_row_of(provider, external_id, owners, note, keep_anyway, None);
    }

    /// [`Self::hold_row`] for a hearted album's own row, which says it is an album's
    /// ([`acquisition_kinds::ALBUM`]) from then on, in every state it reaches.
    pub fn hold_album_row(
        &self,
        provider: &str,
        album_id: &str,
        owners: &[String],
        note: &str,
        keep_anyway: bool,
    ) {
        self.hold_row_of(
            provider,
            album_id,
            owners,
            note,
            keep_anyway,
            Some(acquisition_kinds::ALBUM),
        );
    }

    fn hold_row_of(
        &self,
        provider: &str,
        external_id: &str,
        owners: &[String],
        note: &str,
        keep_anyway: bool,
        kind: Option<&str>,
    ) {
        if blank(provider) || blank(external_id) {
            return;
        }
        let now = self.now();
        let stamp = self.tick();
        let mut state = self.state.lock();
        let hidden = hidden_of(&state, &key_of(provider, external_id));
        let fresh = state
            .entries
            .get(&key_of(provider, external_id))
            .is_none_or(Entry::finished);
        let entry = open(&mut state, provider, external_id, true, now);
        if let Some(kind) = kind {
            entry.kind = kind.to_string();
        }
        union_owners(&mut entry.owners, owners);
        entry
            .owners
            .retain(|owner| !hidden.contains(&to_lower_invariant(owner.trim())));
        sync_wants(entry, stamp, owners);
        // Someone new on the album is a new run of its end; the same people drawing the row again
        // (a track held late) are not.
        if entry.kind == acquisition_kinds::ALBUM
            && entry.told.as_ref().is_some_and(|told| {
                entry
                    .owners
                    .iter()
                    .any(|owner| !told.iter().any(|known| eq_ignore_case(known, owner)))
            })
        {
            entry.told = None;
        }
        entry.state = AcquisitionState::Searching;
        entry.progress = None;
        entry.shim_note = None;
        entry.held = true;
        entry.keep_anyway = keep_anyway;
        let note = Some(note.trim().to_string()).filter(|n| !n.is_empty());
        if fresh || entry.note != note {
            add(
                entry,
                now,
                acquisition_event_kinds::NOTE,
                note.as_deref().unwrap_or("Waiting"),
                None,
                None,
            );
        }
        entry.note = note;
        entry.updated_at = now;
        prune(&mut state, now);
    }

    /// The one line this run's row says if it ends done (what was kept, and why): shown and
    /// logged when it does, never when it fails. Nothing for a row already finished or not there.
    pub fn done_line(&self, provider: &str, external_id: &str, line: &str) {
        let line = Some(line.trim().to_string()).filter(|line| !line.is_empty());
        self.update(provider, external_id, false, |entry| entry.done_line = line);
    }

    /// Lets the row of an acquisition go back to the usual rules once `holds` keeps no record of
    /// it, whatever it waited for; a record still there keeps it held.
    pub fn release_row(&self, provider: &str, external_id: &str, holds: &SoulseekHoldStore) {
        if blank(provider) || blank(external_id) {
            return;
        }
        let still_held = holds.snapshot().iter().any(|record| {
            eq_ignore_case(record.provider.trim(), provider.trim()) && record.external_id == external_id
        });
        if still_held {
            return;
        }
        self.let_row_go(provider, external_id);
    }

    /// Lets a held row go back to the usual rules: what kept it has ended.
    pub fn let_row_go(&self, provider: &str, external_id: &str) {
        let mut state = self.state.lock();
        if let Some(entry) = state.entries.get_mut(&key_of(provider, external_id)) {
            entry.held = false;
            entry.keep_anyway = false;
            entry.shim_note = None;
        }
    }

    /// Marks the row as parked waiting on a closed folder so retention and capacity pruning keep
    /// it until the folder reopens, and sets its waiting line.
    pub fn park_row(&self, provider: &str, external_id: &str, note: &str) {
        if blank(provider) || blank(external_id) {
            return;
        }
        let now = self.now();
        let mut state = self.state.lock();
        let entry = open(&mut state, provider, external_id, false, now);
        if entry.finished() {
            return;
        }
        entry.parked = true;
        entry.state = AcquisitionState::Queued;
        entry.progress = None;
        let note = Some(note.trim().to_string()).filter(|n| !n.is_empty());
        if entry.note != note {
            add(
                entry,
                now,
                acquisition_event_kinds::NOTE,
                note.as_deref().unwrap_or("Waiting"),
                None,
                None,
            );
        }
        entry.note = note;
        entry.updated_at = now;
        prune(&mut state, now);
    }

    /// Clears the parked flag on an acquisition row once its request resumes, ends, or is taken
    /// back.
    pub fn unpark_row(&self, provider: &str, external_id: &str) {
        if blank(provider) || blank(external_id) {
            return;
        }
        let mut state = self.state.lock();
        if let Some(entry) = state.entries.get_mut(&key_of(provider, external_id)) {
            entry.parked = false;
        }
    }

    /// `user` took back their heart of an acquisition nothing holds or fetches any more: they
    /// leave its row, which goes once nobody is left on it. A row still held for someone, or one
    /// that finished, stays as it is.
    pub fn leave_row(&self, provider: &str, external_id: &str, user: &str) {
        if blank(provider) || blank(external_id) || blank(user) {
            return;
        }
        let key = key_of(provider, external_id);
        let (now, stamp) = (self.now(), self.tick());
        let ended = {
            let mut state = self.state.lock();
            let Some(entry) = state.entries.get_mut(&key) else {
                return;
            };
            if entry.held || entry.finished() {
                return;
            }
            entry.owners.retain(|owner| !eq_ignore_case(owner, user.trim()));
            if entry.owners.is_empty() {
                state.entries.remove(&key);
                return;
            }
            sync_wants(entry, stamp, &[]);
            self.settle_locked(&mut state, &key, now)
        };
        self.raise(ended);
    }

    /// The row `key` (`provider:id`, the provider in lower case) while it has not ended: what it is
    /// for and who owns it. None for no such row, and for one that is done or failed.
    pub fn open_row(&self, key: &str) -> Option<OpenRow> {
        let state = self.state.lock();
        let entry = state.entries.get(key).filter(|entry| !entry.finished())?;
        Some(OpenRow {
            kind: entry.kind.clone(),
            owners: entry.owners.clone(),
            held: entry.held,
        })
    }

    /// Whether `provider:external_id` was explicitly cancelled by an admin and not restarted since.
    pub fn was_cancelled(&self, provider: &str, external_id: &str) -> bool {
        if blank(provider) || blank(external_id) {
            return false;
        }
        self.state
            .lock()
            .cancelled_keys
            .contains_key(&key_of(provider, external_id))
    }

    /// Cancels and removes an in-progress row (or album claim) identified by `key` (`provider:id`).
    /// Finished rows (`Done` or `Failed`) are never cancelled here and return `None`.
    pub fn cancel_row(&self, key: &str) -> Option<CancelledRow> {
        let (provider, external_id) = key.trim().split_once(':')?;
        if blank(provider) || blank(external_id) {
            return None;
        }
        let now = self.now();
        let normalized = key_of(provider, external_id);
        let (cancelled, ended) = {
            let mut state = self.state.lock();
            let open_entry = state
                .entries
                .get(&normalized)
                .is_some_and(|entry| !entry.finished());
            let has_album_claim = state.albums.contains_key(&normalized);
            if !open_entry && !has_album_claim {
                return None;
            }
            state.cancelled_keys.insert(normalized.clone(), now);
            state.taken_back.retain(|(k, _)| k != &normalized);
            let album_keys: Vec<String> = state
                .albums
                .iter()
                .filter(|(_, claim)| claim.track_keys.iter().any(|k| k == &normalized))
                .map(|(album, _)| album.clone())
                .collect();
            let removed = open_entry.then(|| state.entries.remove(&normalized)).flatten();
            let claim = state.albums.remove(&normalized);
            let kind = removed
                .as_ref()
                .map(|entry| entry.kind.clone())
                .unwrap_or_else(|| acquisition_kinds::ALBUM.to_string());
            let mut owners: Vec<String> = Vec::new();
            if let Some(entry) = &removed {
                for owner in &entry.owners {
                    add_owner(&mut owners, Some(owner));
                }
            }
            let mut album_songs = Vec::new();
            if let Some(claim) = claim {
                for owner in &claim.owners {
                    add_owner(&mut owners, Some(owner));
                }
                for child_key in claim.track_keys {
                    if let Some((cp, cid)) = child_key.split_once(':') {
                        album_songs.push((cp.to_string(), cid.to_string()));
                    }
                }
            }
            let ended = removed.map(|entry| {
                let wants = entry
                    .wants
                    .iter()
                    .map(|want| WantEnd {
                        person: want.person.clone(),
                        outcome: WantOutcome::Left,
                    })
                    .collect();
                AcquisitionEnd {
                    key: normalized.clone(),
                    artist: entry.artist.clone(),
                    title: entry.title.clone(),
                    done: false,
                    library_id: None,
                    album_keys,
                    path: None,
                    already_there: false,
                    wants,
                }
            });
            (
                CancelledRow {
                    kind,
                    owners,
                    album_songs,
                },
                ended,
            )
        };
        self.raise(ended);
        Some(cancelled)
    }

    /// `user` took back their heart of an acquisition whose row stays held for someone else: they
    /// leave its owners, and a row left with nobody is removed. True when the row is gone or has
    /// nobody left on it; false for a row that is not held, one that ended, or one others still own.
    pub fn leave_owner(&self, provider: &str, external_id: &str, user: &str) -> bool {
        if blank(provider) || blank(external_id) || blank(user) {
            return false;
        }
        let key = key_of(provider, external_id);
        let stamp = self.tick();
        let mut state = self.state.lock();
        let Some(entry) = state.entries.get_mut(&key) else {
            return true;
        };
        if !entry.held || entry.finished() {
            return false;
        }
        entry.owners.retain(|owner| !eq_ignore_case(owner, user.trim()));
        if entry.owners.is_empty() {
            state.entries.remove(&key);
            return true;
        }
        // A held row is never decided here: its hold keeps it open.
        sync_wants(entry, stamp, &[]);
        false
    }

    /// `user` took back their heart of an album: the tracks a walk lists from now on are no longer
    /// theirs. Rows already listed keep their owners.
    pub fn leave_album_claim(&self, provider: &str, album_id: &str, user: &str) {
        if blank(provider) || blank(album_id) || blank(user) {
            return;
        }
        let mut state = self.state.lock();
        if let Some(claim) = state.albums.get_mut(&key_of(provider, album_id)) {
            claim.owners.retain(|owner| !eq_ignore_case(owner, user.trim()));
        }
    }

    /// Whether `user` owns the claim of the hearted album.
    pub fn claims_album(&self, provider: &str, album_id: &str, user: &str) -> bool {
        self.state
            .lock()
            .albums
            .get(&key_of(provider, album_id))
            .is_some_and(|claim| {
                claim
                    .owners
                    .iter()
                    .any(|owner| eq_ignore_case(owner, user.trim()))
            })
    }

    /// The songs the hearted album's claim lists whose rows have not ended, are not landing and are
    /// not held, in the order it lists them: the ones `user` owns, or all of them for None.
    pub fn album_songs(&self, provider: &str, album_id: &str, user: Option<&str>) -> Vec<AlbumSong> {
        let state = self.state.lock();
        let Some(claim) = state.albums.get(&key_of(provider, album_id)) else {
            return Vec::new();
        };
        claim
            .track_keys
            .iter()
            .filter_map(|key| state.entries.get(key))
            .filter(|entry| !entry.finished() && !entry.held && entry.state != AcquisitionState::Importing)
            .filter(|entry| {
                user.is_none_or(|user| {
                    entry
                        .owners
                        .iter()
                        .any(|owner| eq_ignore_case(owner, user.trim()))
                })
            })
            .map(|entry| AlbumSong {
                provider: entry.provider.clone(),
                external_id: entry.external_id.clone(),
                waits: entry.state == AcquisitionState::Queued && entry.source.is_none(),
            })
            .collect()
    }

    /// `user` took back a heart whose download still runs: the row leaves their list at once and
    /// stays off it, whatever the download files, until [`Self::unhide`]. A finished row is left
    /// as it is.
    pub fn take_back_row(&self, provider: &str, external_id: &str, user: &str) {
        if blank(provider) || blank(external_id) || blank(user) {
            return;
        }
        let key = key_of(provider, external_id);
        let (now, stamp) = (self.now(), self.tick());
        let ended = {
            let mut state = self.state.lock();
            state
                .taken_back
                .insert((key.clone(), to_lower_invariant(user.trim())));
            let Some(entry) = state.entries.get_mut(&key).filter(|entry| !entry.finished()) else {
                return;
            };
            entry.owners.retain(|owner| !eq_ignore_case(owner, user.trim()));
            sync_wants(entry, stamp, &[]);
            self.settle_locked(&mut state, &key, now)
        };
        self.raise(ended);
    }

    /// The row may show `user` again; with `add_back`, they own an unfinished row again at once.
    pub fn unhide(&self, provider: &str, external_id: &str, user: &str, add_back: bool) {
        if blank(provider) || blank(external_id) || blank(user) {
            return;
        }
        let key = key_of(provider, external_id);
        let stamp = self.tick();
        let mut state = self.state.lock();
        state
            .taken_back
            .remove(&(key.clone(), to_lower_invariant(user.trim())));
        if add_back && let Some(entry) = state.entries.get_mut(&key).filter(|entry| !entry.finished()) {
            add_owner(&mut entry.owners, Some(user));
            sync_wants(entry, stamp, &[user.trim().to_string()]);
        }
    }

    /// Whether an album claim `user` owns lists this song's row.
    pub fn claims_list(&self, provider: &str, external_id: &str, user: &str) -> bool {
        let key = key_of(provider, external_id);
        self.state.lock().albums.iter().any(|(_, claim)| {
            claim.track_keys.contains(&key)
                && claim
                    .owners
                    .iter()
                    .any(|owner| eq_ignore_case(owner, user.trim()))
        })
    }

    /// Whether a taken-back heart hides the row from `user`, for tests.
    #[cfg(test)]
    pub fn hidden(&self, provider: &str, external_id: &str, user: &str) -> bool {
        self.state
            .lock()
            .taken_back
            .contains(&(key_of(provider, external_id), to_lower_invariant(user.trim())))
    }

    /// A held acquisition runs again: its row leaves the line it waited with at once and shows
    /// the search, while its record keeps the row from being pruned until the run ends.
    pub fn resume_row(&self, provider: &str, external_id: &str) {
        if blank(provider) || blank(external_id) {
            return;
        }
        let now = self.now();
        let mut state = self.state.lock();
        if let Some(entry) = state.entries.get_mut(&key_of(provider, external_id))
            && !entry.finished()
        {
            entry.state = AcquisitionState::Searching;
            entry.progress = None;
            entry.note = None;
            entry.shim_note = None;
            entry.updated_at = now;
        }
    }

    /// The row leaves `line` when it is the line it shows now; any other line stays.
    pub fn clear_note_if(&self, provider: &str, external_id: &str, line: &str) {
        self.update(provider, external_id, true, |entry| {
            if entry.note.as_deref() == Some(line) {
                entry.note = None;
            }
        });
    }

    /// The line a row shows now, for tests.
    #[cfg(test)]
    pub fn note_of(&self, provider: &str, external_id: &str) -> Option<String> {
        self.state
            .lock()
            .entries
            .get(&key_of(provider, external_id))
            .and_then(|entry| entry.note.clone())
    }

    /// Whether the row of this acquisition is held.
    pub fn is_held(&self, provider: &str, external_id: &str) -> bool {
        self.state
            .lock()
            .entries
            .get(&key_of(provider, external_id))
            .is_some_and(|entry| entry.held)
    }

    /// Where the row of this acquisition has got to; None for no row.
    pub fn state_of(&self, provider: &str, external_id: &str) -> Option<AcquisitionState> {
        self.state
            .lock()
            .entries
            .get(&key_of(provider, external_id))
            .map(|entry| entry.state)
    }

    /// The shim's round says `note` over the row's own line (None takes it back): what is wrong
    /// while YouTube cannot be asked. The row shows it only while it is held and unfinished; the
    /// hold's own line and log are never touched. A row that is not there is left alone.
    pub fn shim_note(&self, provider: &str, external_id: &str, note: Option<&str>) {
        if blank(provider) || blank(external_id) {
            return;
        }
        let note = note
            .map(str::trim)
            .filter(|note| !note.is_empty())
            .map(str::to_string);
        let mut state = self.state.lock();
        if let Some(entry) = state.entries.get_mut(&key_of(provider, external_id)) {
            entry.shim_note = note;
        }
    }

    /// How the tracks of the hearted album `album_id`'s claim stand now: all zero and false for
    /// an album with no claim. A track whose row is gone counts as neither landed nor running.
    pub fn album_tally(&self, provider: &str, album_id: &str) -> AlbumTally {
        let state = self.state.lock();
        let Some(claim) = state.albums.get(&key_of(provider, album_id)) else {
            return AlbumTally::default();
        };
        let mut tally = AlbumTally {
            listed: claim.track_keys.len(),
            landed: claim.landed,
            ..AlbumTally::default()
        };
        for key in &claim.track_keys {
            match state.entries.get(key).map(|entry| entry.state) {
                Some(AcquisitionState::Done | AcquisitionState::Importing) => tally.landed = true,
                Some(AcquisitionState::Failed) | None => {}
                Some(_) => tally.running = true,
            }
        }
        tally
    }

    /// The song's copy plays from where it waits aside (for Lidarr's download of its artist): the
    /// row says `line` over its own, running or done, given these owners, and never expires while
    /// the copy waits. A row a restart left out comes back done with that line.
    pub fn wait_aside(&self, provider: &str, external_id: &str, owners: &[String], line: &str) {
        if blank(provider) || blank(external_id) || blank(line) {
            return;
        }
        let now = self.now();
        let mut state = self.state.lock();
        let hidden = hidden_of(&state, &key_of(provider, external_id));
        let fresh = state.entries.get(&key_of(provider, external_id)).is_none();
        let entry = open(&mut state, provider, external_id, false, now);
        if fresh {
            entry.state = AcquisitionState::Done;
        }
        union_owners(&mut entry.owners, owners);
        entry
            .owners
            .retain(|owner| !hidden.contains(&to_lower_invariant(owner.trim())));
        let line = line.trim().to_string();
        if entry.aside_line.as_deref() != Some(line.as_str()) {
            add(entry, now, acquisition_event_kinds::NOTE, &line, None, None);
        }
        entry.aside_line = Some(line);
        entry.aside = true;
        entry.updated_at = now;
        prune(&mut state, now);
    }

    /// The song's copy no longer waits aside: the row says its own line again, or keeps `last`
    /// as its last line (logged once), and goes back to the usual rules.
    pub fn end_aside(&self, provider: &str, external_id: &str, last: Option<&str>) {
        if blank(provider) || blank(external_id) {
            return;
        }
        let now = self.now();
        let mut state = self.state.lock();
        let Some(entry) = state.entries.get_mut(&key_of(provider, external_id)) else {
            return;
        };
        if !entry.aside && last.is_none() {
            return;
        }
        entry.aside = false;
        entry.aside_line = last
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string);
        if let Some(line) = entry.aside_line.clone() {
            add(entry, now, acquisition_event_kinds::NOTE, &line, None, None);
        }
        entry.updated_at = now;
    }

    /// A star on an album was accepted. Its tracks are listed as the walk reaches them.
    pub fn begin_album(&self, provider: &str, album_id: &str, requested_by: Option<&str>) {
        if blank(provider) || blank(album_id) {
            return;
        }
        let now = self.now();
        let mut state = self.state.lock();
        let key = key_of(provider, album_id);
        state.cancelled_keys.remove(&key);
        if !state.albums.contains_key(&key) {
            state.albums.set(
                key.clone(),
                AlbumClaim {
                    owners: Vec::new(),
                    track_keys: Vec::new(),
                    updated_at: now,
                    landed: false,
                },
            );
        }
        let claim = state.albums.get_mut(&key).expect("just made");
        let before = claim.owners.len();
        add_owner(&mut claim.owners, requested_by);
        claim.updated_at = now;
        // A heart after the album's row told its end starts a new run, whoever it is: someone new
        // brings what landed for the people before them and the end its row told, and the same
        // person hearting again wants it again.
        let someone_new = claim.owners.len() > before;
        let ended_before = state.entries.get(&key).is_some_and(|row| row.told.is_some());
        if someone_new || ended_before {
            if let Some(claim) = state.albums.get_mut(&key) {
                claim.landed = false;
            }
            if let Some(row) = state.entries.get_mut(&key) {
                row.told = None;
            }
        }
        prune(&mut state, now);
    }

    /// The people whose want of the song has not ended, first spellings, in the order they began.
    pub fn open_wants(&self, provider: &str, external_id: &str) -> Vec<String> {
        let state = self.state.lock();
        state
            .entries
            .get(&key_of(provider, external_id))
            .map(open_people)
            .unwrap_or_default()
    }

    /// The songs the hearted album's claim lists whose rows are open, are not held and are not
    /// landing, each with the people whose want of it has not ended: (provider, external id,
    /// person).
    pub fn album_open_wants(&self, provider: &str, album_id: &str) -> Vec<(String, String, String)> {
        let state = self.state.lock();
        let Some(claim) = state.albums.get(&key_of(provider, album_id)) else {
            return Vec::new();
        };
        claim
            .track_keys
            .iter()
            .filter_map(|key| state.entries.get(key))
            .filter(|entry| !entry.finished() && !entry.held && entry.state != AcquisitionState::Importing)
            .flat_map(|entry| {
                open_people(entry)
                    .into_iter()
                    .map(|person| (entry.provider.clone(), entry.external_id.clone(), person))
            })
            .collect()
    }

    /// Whether the hearted album `album_key`'s claim lists the song `song_key`.
    pub fn album_lists(&self, album_key: &str, song_key: &str) -> bool {
        self.state
            .lock()
            .albums
            .get(album_key)
            .is_some_and(|claim| claim.track_keys.iter().any(|key| key == song_key))
    }

    /// An album walk is about to fetch these tracks (external id, artist, title, album). They
    /// belong to whoever hearted the album, or whoever hearted the song that started the walk.
    /// A walk nobody hearted (a play in Album mode) lists nothing. A track already running or
    /// already done is left as it is; one that failed before is queued again, because this is
    /// another go at it.
    pub fn announce(
        &self,
        provider: &str,
        album_id: Option<&str>,
        parent_external_id: Option<&str>,
        tracks: &[(String, Option<String>, Option<String>, Option<String>)],
    ) {
        if blank(provider) {
            return;
        }
        let now = self.now();
        let stamp = self.tick();
        let mut state = self.state.lock();
        let mut owners = Vec::new();
        let claim_key = album_id
            .filter(|a| !blank(a))
            .map(|a| key_of(provider, a))
            .filter(|k| state.albums.contains_key(k));
        if let Some(claim) = claim_key.as_deref().and_then(|k| state.albums.get(k)) {
            union_owners(&mut owners, &claim.owners);
        }
        if let Some(parent) = parent_external_id
            .filter(|p| !blank(p))
            .and_then(|p| state.entries.get(&key_of(provider, p)))
        {
            union_owners(&mut owners, &parent.owners);
        }
        if owners.is_empty() {
            return;
        }

        for (external_id, artist, title, album) in tracks {
            if blank(external_id) {
                continue;
            }
            let key = key_of(provider, external_id);
            if let Some(claim) = claim_key.as_deref().and_then(|k| state.albums.get_mut(k))
                && !claim.track_keys.contains(&key)
            {
                claim.track_keys.push(key.clone());
            }
            let restart = state
                .entries
                .get(&key)
                .is_none_or(|existing| existing.state == AcquisitionState::Failed);
            let entry = if restart {
                open(&mut state, provider, external_id, true, now)
            } else {
                state.entries.get_mut(&key).expect("checked above")
            };
            union_owners(&mut entry.owners, &owners);
            sync_wants(entry, stamp, &owners);
            name(entry, artist.as_deref(), title.as_deref(), album.as_deref());
            if restart {
                let from = album
                    .as_deref()
                    .filter(|album| !album.is_empty())
                    .map(|album| format!("From {album}"));
                add(
                    entry,
                    now,
                    acquisition_event_kinds::QUEUED,
                    "Asked for with its album",
                    from.as_deref(),
                    None,
                );
            }
        }
        if let Some(claim) = claim_key.as_deref().and_then(|k| state.albums.get_mut(k)) {
            claim.updated_at = now;
        }
        prune(&mut state, now);
    }

    // ---------------------------------------------------------------------------------------
    // Moving along. Every one of these touches only an entry that is still running, so a stage
    // reported by a play of a song that was hearted an hour ago cannot reopen a finished row.
    // ---------------------------------------------------------------------------------------

    /// Move to a stage, and name the source when it is known. A note replaces the last one; a
    /// stage without one keeps it, so "trying YouTube" stays up while YouTube searches. A row
    /// is never ended here: Done and Failed are refused, since only the wants decide them.
    pub fn stage(
        &self,
        provider: &str,
        external_id: &str,
        state: AcquisitionState,
        source: Option<&str>,
        note: Option<&str>,
    ) {
        if matches!(state, AcquisitionState::Done | AcquisitionState::Failed) {
            debug!("A stage cannot end {provider}:{external_id}; its wants decide that");
            return;
        }
        let now = self.now();
        self.update(provider, external_id, true, |entry| {
            let was = entry.state;
            let source = source.filter(|s| !blank(s));
            let source_changed = source.is_some_and(|next| {
                entry
                    .source
                    .as_deref()
                    .is_some_and(|prev| !blank(prev) && !eq_ignore_case(prev, next))
            });
            // Back to looking means the last transfer is gone, whatever it had reached.
            if matches!(state, AcquisitionState::Queued | AcquisitionState::Searching) {
                entry.bytes_done = None;
                entry.bytes_total = None;
            }
            let reentered_search = matches!(state, AcquisitionState::Queued | AcquisitionState::Searching)
                && !matches!(was, AcquisitionState::Searching);
            if source_changed || reentered_search {
                entry.quality = None;
                entry.peer = None;
            }
            entry.state = state;
            entry.progress = None;
            if let Some(source) = source {
                entry.source = Some(source.to_string());
            }
            if let Some(note) = note.filter(|n| !blank(n) && entry.note.as_deref() != Some(n.trim())) {
                entry.note = Some(note.trim().to_string());
                add(entry, now, acquisition_event_kinds::NOTE, note.trim(), None, None);
            }
            if let Some(source) = source.filter(|s| {
                state == AcquisitionState::Searching
                    && !blank(s)
                    && !entry
                        .logged_source
                        .as_deref()
                        .is_some_and(|logged| eq_ignore_case(logged, s))
            }) {
                entry.logged_source = Some(source.to_string());
                add(
                    entry,
                    now,
                    acquisition_event_kinds::SEARCH,
                    &format!("Looking on {source}"),
                    None,
                    None,
                );
            }
            if state == AcquisitionState::Verifying && was != AcquisitionState::Verifying {
                add(
                    entry,
                    now,
                    acquisition_event_kinds::CHECK,
                    "Checking the file",
                    None,
                    None,
                );
            }
            if state == AcquisitionState::Importing && was != AcquisitionState::Importing {
                add(
                    entry,
                    now,
                    acquisition_event_kinds::TAGS,
                    "Naming, tagging and filing it",
                    None,
                    None,
                );
            }
        });
    }

    /// Fill in the names once the pipeline has them. Empty values never overwrite.
    pub fn describe(
        &self,
        provider: &str,
        external_id: &str,
        artist: Option<&str>,
        title: Option<&str>,
        album: Option<&str>,
    ) {
        self.update(provider, external_id, false, |entry| {
            name(entry, artist, title, album)
        });
    }

    /// A transfer started or moved on. Any figure may be missing; progress comes from the bytes
    /// when both are known, otherwise from the percentage. Nothing moved yet reads as unknown
    /// rather than zero: slskd reports a transfer in progress before its first byte, and a
    /// ring drawn at 0% looks like a download that died.
    pub fn transfer(
        &self,
        provider: &str,
        external_id: &str,
        bytes_done: Option<i64>,
        bytes_total: Option<i64>,
        percent_complete: Option<f64>,
        source: Option<&str>,
    ) {
        let now = self.now();
        self.update(provider, external_id, true, |entry| {
            let source = source.filter(|s| !blank(s));
            let source_changed = source.is_some_and(|next| {
                entry
                    .source
                    .as_deref()
                    .is_some_and(|prev| !blank(prev) && !eq_ignore_case(prev, next))
            });
            if source_changed {
                entry.quality = None;
                entry.peer = None;
            }
            if entry.state != AcquisitionState::Downloading {
                let from = source.map(str::to_string).or_else(|| entry.source.clone());
                let text = match (&from, &entry.peer) {
                    (None, _) => "Downloading".to_string(),
                    (Some(from), Some(who)) if from == "Soulseek" => {
                        format!("Downloading from {from} ({who})")
                    }
                    (Some(from), _) => format!("Downloading from {from}"),
                };
                let size = bytes_total.filter(|total| *total > 0).map(size_text);
                add(
                    entry,
                    now,
                    acquisition_event_kinds::TRANSFER,
                    &text,
                    size.as_deref(),
                    None,
                );
            }
            entry.state = AcquisitionState::Downloading;
            if let Some(source) = source {
                entry.source = Some(source.to_string());
            }
            entry.bytes_done = bytes_done.filter(|b| *b >= 0);
            entry.bytes_total = bytes_total.filter(|b| *b > 0);
            entry.progress = fraction_of(bytes_done, bytes_total, percent_complete).filter(|f| *f > 0.0);
        });
    }

    /// The file is in the library folder and registered. The entry reads importing until
    /// Navidrome can see the song, then done with its id; if nothing can look, or Navidrome has
    /// not shown it within a few minutes, done without one. The file is there either way.
    pub fn imported(
        self: &Arc<Self>,
        provider: &str,
        external_id: &str,
        artist: Option<&str>,
        title: Option<&str>,
        path: Option<&str>,
    ) {
        let key = key_of(provider, external_id);
        let (run, artist, title) = {
            let now = self.now();
            let stamp = self.tick();
            let mut state = self.state.lock();
            let Some(entry) = state.entries.get_mut(&key).filter(|e| !e.finished()) else {
                return;
            };
            let placed_before = entry.path.is_some();
            entry.state = AcquisitionState::Importing;
            entry.progress = None;
            entry.updated_at = now;
            if let Some(path) = path.filter(|p| !blank(p)) {
                entry.path = Some(path.to_string());
            }
            land_wants(entry, path.filter(|p| !blank(p)), stamp);
            // A file this run placed before (one the pool moved since) was told already: the row
            // says it is waiting.
            if !placed_before {
                add(
                    entry,
                    now,
                    acquisition_event_kinds::LIBRARY,
                    "In the library folder",
                    Some("Waiting for Navidrome to show it"),
                    None,
                );
            }
            // A song found already in the library arrives here before anything named it.
            let artist = artist
                .filter(|a| !blank(a))
                .map(str::to_string)
                .or_else(|| entry.artist.clone());
            let title = title
                .filter(|t| !blank(t))
                .map(str::to_string)
                .or_else(|| entry.title.clone());
            (entry.run, artist, title)
        };

        let lookup = self.resolve_lookup();
        let runtime = tokio::runtime::Handle::try_current().ok();
        match (
            lookup,
            path.filter(|p| !blank(p)),
            artist.filter(|a| !blank(a)),
            title.filter(|t| !blank(t)),
            runtime,
        ) {
            (Some(lookup), Some(path), Some(artist), Some(title), Some(runtime)) => {
                let tracker = Arc::clone(self);
                let path = path.to_string();
                runtime.spawn(async move {
                    tracker
                        .watch_until_visible(key, run, lookup, artist, title, path)
                        .await
                });
            }
            (_, path, ..) => self.finish(&key, run, None, path, &|_| true),
        }
    }

    /// [`Self::imported`] for a file that was already in the library when this run asked for it,
    /// so its end says nothing was downloaded: a heart on it is a heart on a song you have.
    pub fn already_in_library(
        self: &Arc<Self>,
        provider: &str,
        external_id: &str,
        artist: Option<&str>,
        title: Option<&str>,
        path: Option<&str>,
    ) {
        self.update(provider, external_id, false, |entry| entry.already_there = true);
        self.imported(provider, external_id, artist, title, path);
    }

    /// The Navidrome id of the song a finished row placed, while the row is kept.
    pub fn landed_library_id(&self, provider: &str, external_id: &str) -> Option<String> {
        let state = self.state.lock();
        let entry = state.entries.get(&key_of(provider, external_id))?;
        if entry.state != AcquisitionState::Done {
            return None;
        }
        entry.library_id.clone().filter(|id| !blank(id))
    }

    /// The Navidrome id of the song that landed for `person`, from their own want while the row is
    /// kept: the library copy their heart is on, never another person's. A person the row has no
    /// want of (a sign-in that names nobody) reads the row's.
    pub fn landed_library_id_for(&self, provider: &str, external_id: &str, person: &str) -> Option<String> {
        let state = self.state.lock();
        let entry = state.entries.get(&key_of(provider, external_id))?;
        match entry
            .wants
            .iter()
            .find(|want| eq_ignore_case(&want.person, person.trim()))
        {
            Some(want) => match &want.outcome {
                WantOutcome::Landed { library_id, .. } if want.landed() => {
                    library_id.clone().filter(|id| !blank(id))
                }
                _ => None,
            },
            None => entry
                .library_id
                .clone()
                .filter(|id| entry.state == AcquisitionState::Done && !blank(id)),
        }
    }

    /// In the library: every want of the song that has not ended lands, whichever library it is in.
    /// A landing whose library is only known once Navidrome shows the file is
    /// [`Self::imported`]'s.
    pub fn complete(&self, provider: &str, external_id: &str, library_id: Option<&str>) {
        let key = key_of(provider, external_id);
        let run = {
            let state = self.state.lock();
            match state.entries.get(&key) {
                Some(entry) if !entry.finished() => entry.run,
                _ => return,
            }
        };
        self.finish(&key, run, library_id, None, &|_| true);
    }

    /// [`Self::complete`] for a row closed on the library song `library_id`, known already: a want
    /// lands only when its person sees that song ([`Self::use_visibility`]), as a want the watch
    /// finds does, and one that does not stays open for a copy of its own.
    pub fn complete_in(self: &Arc<Self>, provider: &str, external_id: &str, library_id: &str) {
        let key = key_of(provider, external_id);
        let run = {
            let state = self.state.lock();
            match state.entries.get(&key) {
                Some(entry) if !entry.finished() => entry.run,
                _ => return,
            }
        };
        let asks = self.visibility.lock().is_some();
        match (asks, tokio::runtime::Handle::try_current()) {
            (true, Ok(runtime)) if !blank(library_id) => {
                let (tracker, id) = (Arc::clone(self), library_id.to_string());
                runtime.spawn(async move {
                    let seen = tracker.who_sees(&key, run, None, Some(&id)).await;
                    tracker.finish(&key, run, Some(&id), None, &|person| {
                        seen.get(&to_lower_invariant(person.trim()))
                            .copied()
                            .unwrap_or(true)
                    });
                });
            }
            _ => self.finish(&key, run, Some(library_id), None, &|_| true),
        }
    }

    /// Every want of `people` that has not ended fails with `error`, and the row is then worked
    /// out from its wants ([`Self::settle_locked`]): whoever else still wants the song keeps the
    /// row open, a song that landed, or is landing, never fails here, and a want a turn
    /// ([`Attempt`]) speaks for is left to it. A row nobody owns fails for whoever is named.
    ///
    /// A row with a hold record is waiting, not failed: it is left as it is, and whoever ends it for
    /// good releases the hold first ([`Self::release_row`]) and then fails it.
    pub fn fail_wants(&self, provider: &str, external_id: &str, people: &[String], error: Option<&str>) {
        self.end_wants(
            provider,
            external_id,
            Some(people),
            WantOutcome::Failed(failed_line(error)),
            None,
        );
    }

    /// [`Self::fail_wants`] for the songs of the hearted album's claim: the wants of `people` on
    /// each song that has not ended fail with `error`.
    pub fn fail_album_wants(&self, provider: &str, album_id: &str, people: &[String], error: Option<&str>) {
        let keys = {
            let state = self.state.lock();
            match state.albums.get(&key_of(provider, album_id)) {
                Some(claim) => claim.track_keys.clone(),
                None => return,
            }
        };
        for key in keys {
            if let Some((provider, external_id)) = key.split_once(':') {
                self.fail_wants(provider, external_id, people, error);
            }
        }
    }

    /// The hearted album's own row is done: someone's song of it landed, or still runs. Nothing for a
    /// row that is not an album's.
    pub fn album_done(&self, provider: &str, album_id: &str) {
        let key = key_of(provider, album_id);
        let run = {
            let state = self.state.lock();
            match state.entries.get(&key) {
                Some(entry) if !entry.finished() && entry.kind == acquisition_kinds::ALBUM => entry.run,
                _ => return,
            }
        };
        self.finish(&key, run, None, None, &|_| true);
    }

    /// The hearted album's own row failed with `error`: no source brought it. Nothing for a row
    /// that is not an album's.
    pub fn album_failed(&self, provider: &str, album_id: &str, error: Option<&str>) {
        let key = key_of(provider, album_id);
        let album = self
            .state
            .lock()
            .entries
            .get(&key)
            .is_some_and(|entry| entry.kind == acquisition_kinds::ALBUM);
        if album {
            self.end_wants(
                provider,
                album_id,
                None,
                WantOutcome::Failed(failed_line(error)),
                None,
            );
        }
    }

    /// Row-wide failure for tests that set one up: every want of the song fails.
    #[cfg(test)]
    pub fn fail(&self, provider: &str, external_id: &str, error: Option<&str>) {
        self.end_wants(
            provider,
            external_id,
            None,
            WantOutcome::Failed(failed_line(error)),
            None,
        );
    }

    /// [`Self::fail`] for every song of an album's claim, for tests.
    #[cfg(test)]
    pub fn fail_album(&self, provider: &str, album_id: &str, error: Option<&str>) {
        let keys = {
            let state = self.state.lock();
            match state.albums.get(&key_of(provider, album_id)) {
                Some(claim) => claim.track_keys.clone(),
                None => return,
            }
        };
        for key in keys {
            if let Some((provider, external_id)) = key.split_once(':') {
                self.fail(provider, external_id, error);
            }
        }
    }

    /// A turn is over: it lets go of the wants it spoke for, and (with `outcome`) ends the ones
    /// still open as it said. A row that started over since is left alone.
    fn turn_over(
        &self,
        provider: &str,
        external_id: &str,
        run: i32,
        people: Option<&[String]>,
        outcome: Option<WantOutcome>,
    ) {
        let key = key_of(provider, external_id);
        let released = {
            let mut state = self.state.lock();
            let Some(entry) = state.entries.get_mut(&key).filter(|entry| entry.run == run) else {
                return;
            };
            let mut released = false;
            for want in &mut entry.wants {
                if people.is_some_and(|people| people.iter().any(|who| eq_ignore_case(who, &want.person))) {
                    want.claims = want.claims.saturating_sub(1);
                    released |= want.claims == 0 && want.deferred.is_some();
                }
            }
            released
        };
        if let Some(outcome) = outcome {
            self.end_wants(provider, external_id, people, outcome, Some(run));
        } else if released {
            // A failure was left unheard for this turn and the chain that said it may be gone
            // already: nothing else would end the want.
            self.settle_by_fetches(provider, external_id);
        }
    }

    /// [`Self::settle_deferred`] by what [`Self::use_fetches`] says; nothing is ended without it.
    fn settle_by_fetches(&self, provider: &str, external_id: &str) {
        let Some(fetches) = self.fetches.lock().clone() else {
            return;
        };
        self.settle_deferred(provider, external_id, &|person| {
            fetches(provider, external_id, person)
        });
    }

    /// Sets `outcome` on the wants of `people` (every person for None) that have not ended, and
    /// works the row out. A held row is left as it is: its hold keeps every want open. A want a
    /// turn speaks for is left to that turn unless the turn itself (`turn`, the run it was born in)
    /// ends it, and one that ends as left drops its person off the row, which goes once nobody
    /// owns it.
    fn end_wants(
        &self,
        provider: &str,
        external_id: &str,
        people: Option<&[String]>,
        outcome: WantOutcome,
        turn: Option<i32>,
    ) {
        if blank(provider) || blank(external_id) {
            return;
        }
        let by_turn = turn.is_some();
        let key = key_of(provider, external_id);
        let (now, stamp) = (self.now(), self.tick());
        let ended = {
            let mut state = self.state.lock();
            let Some(entry) = state
                .entries
                .get_mut(&key)
                .filter(|e| !e.finished() && !e.held && turn.is_none_or(|run| e.run == run))
            else {
                return;
            };
            if self.stopping() {
                return;
            }
            // A row with no want at all (nobody owns it) ends for whoever is named: nobody else
            // has anything on it to keep it open.
            let everyone = people.is_none() || entry.wants.is_empty();
            let mut left: Vec<String> = Vec::new();
            if let (WantOutcome::Failed(line), false) = (&outcome, by_turn) {
                for want in entry.wants.iter_mut().filter(|want| {
                    want.open()
                        && want.claims > 0
                        && (everyone
                            || people.is_some_and(|people| {
                                people.iter().any(|who| eq_ignore_case(who, &want.person))
                            }))
                }) {
                    want.deferred = Some(line.clone());
                }
            }
            for want in entry.wants.iter_mut().filter(|want| {
                matches!(want.outcome, WantOutcome::Open | WantOutcome::Later(_))
                    && (by_turn || want.claims == 0)
                    && (everyone
                        || people
                            .is_some_and(|people| people.iter().any(|who| eq_ignore_case(who, &want.person))))
            }) {
                want.outcome = outcome.clone();
                want.at = stamp;
                if outcome == WantOutcome::Left {
                    left.push(want.person.clone());
                }
            }
            if everyone && entry.wants.is_empty() {
                entry.wants.push(Want::new("", outcome, stamp));
            }
            if !left.is_empty() {
                entry
                    .owners
                    .retain(|owner| !left.iter().any(|person| eq_ignore_case(person, owner)));
                if entry.owners.is_empty() {
                    state.entries.remove(&key);
                    return;
                }
            }
            self.settle_locked(&mut state, &key, now)
        };
        self.raise(ended);
    }

    /// The chain of the song that said a failure while a turn held the want has gone, and the turn
    /// was withdrawn since (its follow left the want to that chain): each want still open with no
    /// turn that `fetched` says nothing fetches the song for now ends with the line the chain said.
    /// A song that is landing, or held, is left. `fetched` is asked with no lock held.
    pub fn settle_deferred(&self, provider: &str, external_id: &str, fetched: &dyn Fn(&str) -> bool) {
        let key = key_of(provider, external_id);
        let waiting: Vec<(String, String)> = {
            let state = self.state.lock();
            let Some(entry) = state
                .entries
                .get(&key)
                .filter(|e| !e.finished() && !e.held && e.state != AcquisitionState::Importing)
            else {
                return;
            };
            entry
                .wants
                .iter()
                .filter(|want| want.outcome == WantOutcome::Open && want.claims == 0)
                .filter_map(|want| Some((want.person.clone(), want.deferred.clone()?)))
                .collect()
        };
        for (person, line) in waiting {
            if !person.is_empty() && !fetched(&person) {
                self.end_wants(
                    provider,
                    external_id,
                    Some(&[person]),
                    WantOutcome::Failed(line),
                    None,
                );
            }
        }
    }

    /// Works the row out from its wants, the one place a row ends. Caller holds the lock.
    ///
    /// Nothing is decided while the app stops, for a held row (its hold keeps it open), or for a
    /// song that is landing (the watch ends it). With a want still open the row stays as it is. With
    /// none open, a want that will try again by itself keeps the row open with its line; else a
    /// want that landed makes the row done, and with none the newest failure fails it with its line.
    /// The end of every want that ended and was not told yet is returned for the caller to tell once
    /// its locks are gone. Wants that all left say nothing.
    fn settle_locked(&self, state: &mut State, key: &str, now: DateTime<Utc>) -> Option<AcquisitionEnd> {
        if self.stopping() {
            return None;
        }
        let entry = state.entries.get_mut(key)?;
        if entry.finished() || entry.held || entry.state == AcquisitionState::Importing {
            return None;
        }
        if entry.wants.iter().any(|want| want.outcome == WantOutcome::Open) {
            return None;
        }
        if let Some(line) = newest_line(entry, true) {
            if entry.note.as_deref() != Some(line.as_str()) {
                add(entry, now, acquisition_event_kinds::NOTE, &line, None, None);
            }
            entry.note = Some(line);
            entry.updated_at = now;
            return None;
        }
        if entry.wants.iter().any(Want::landed) {
            mark_done(entry, now, None);
            return told_once(state, key);
        }
        let line = newest_line(entry, false)?;
        entry.shim_note = None;
        entry.parked = false;
        entry.state = AcquisitionState::Failed;
        entry.progress = None;
        entry.error = Some(line);
        entry.updated_at = now;
        let error = entry.error.clone();
        add(
            entry,
            now,
            acquisition_event_kinds::FAILED,
            "Could not get it",
            error.as_deref(),
            None,
        );
        told_once(state, key)
    }

    /// A fetcher's turn at the row's open wants ([`Attempt`]); None for a row that is not there or
    /// has ended. It never opens a row.
    pub fn attempt(self: &Arc<Self>, provider: &str, external_id: &str) -> Option<Attempt> {
        self.attempt_of(provider, external_id, None)
    }

    /// [`Self::attempt`] for the wants of `people` alone: it never speaks for anyone else's.
    pub fn attempt_for(
        self: &Arc<Self>,
        provider: &str,
        external_id: &str,
        people: &[String],
    ) -> Option<Attempt> {
        self.attempt_of(provider, external_id, Some(people))
    }

    fn attempt_of(
        self: &Arc<Self>,
        provider: &str,
        external_id: &str,
        only: Option<&[String]>,
    ) -> Option<Attempt> {
        let key = key_of(provider, external_id);
        let mut state = self.state.lock();
        let entry = state.entries.get_mut(&key).filter(|entry| !entry.finished())?;
        let mut people: Vec<String> = Vec::new();
        for want in entry.wants.iter_mut().filter(|want| want.open()) {
            if only.is_none_or(|only| only.iter().any(|person| eq_ignore_case(person, &want.person))) {
                want.claims += 1;
                want.deferred = None;
                people.push(want.person.clone());
            }
        }
        Some(Attempt {
            tracker: Arc::clone(self),
            provider: to_lower_invariant(provider.trim()),
            external_id: external_id.to_string(),
            run: entry.run,
            people: (!entry.wants.is_empty()).then_some(people),
            said: Mutex::new(None),
            withdrawn: AtomicBool::new(false),
        })
    }

    /// A heart that ended with nothing says `why` on its row: a row that already failed says `why`
    /// instead of what it failed with. A row that is not failed keeps its line.
    pub fn ended_with_nothing(&self, provider: &str, external_id: &str, why: &str) {
        if blank(provider) || blank(external_id) {
            return;
        }
        let key = key_of(provider, external_id);
        let now = self.now();
        let mut state = self.state.lock();
        let Some(entry) = state.entries.get_mut(&key) else {
            return;
        };
        if entry.state == AcquisitionState::Failed {
            entry.error = Some(why.to_string());
            entry.updated_at = now;
            add(entry, now, acquisition_event_kinds::NOTE, why, None, None);
        }
    }

    // ---------------------------------------------------------------------------------------
    // The log. Unlike the stages, a line may be added to a row that has finished: lyrics are
    // looked for after the song is in, and an upgrade's verdict comes after its download.
    // ---------------------------------------------------------------------------------------

    /// One line in a row's log, for this run of it.
    pub fn log(&self, provider: &str, external_id: &str, kind: &str, text: &str, detail: Option<&str>) {
        self.log_heard(provider, external_id, kind, text, detail, Vec::new());
    }

    /// One line in a row's log with the other recordings AcoustID heard in the file, kept only
    /// when there are any.
    pub fn log_heard(
        &self,
        provider: &str,
        external_id: &str,
        kind: &str,
        text: &str,
        detail: Option<&str>,
        heard: Vec<AcquisitionHeard>,
    ) {
        if blank(provider) || blank(external_id) || blank(text) {
            return;
        }
        let key = key_of(provider, external_id);
        let after_end = {
            let now = self.now();
            let mut state = self.state.lock();
            let Some(entry) = state.entries.get_mut(&key) else {
                return;
            };
            if entry.finished() && self.hushed.lock().contains(&key) {
                return;
            }
            add(entry, now, kind, text, detail, None);
            if !heard.is_empty()
                && let Some(line) = entry.events.last_mut()
            {
                line.heard = Some(heard);
            }
            entry.finished()
        };
        if after_end {
            let listeners: Vec<LoggedAfterEndListener> = self
                .logged_after_end
                .lock()
                .iter()
                .map(|(_, l)| l.clone())
                .collect();
            for listener in listeners {
                if catch_unwind(AssertUnwindSafe(|| listener(&key))).is_err() {
                    debug!("Acquisition log listener failed");
                }
            }
        }
    }

    /// What a search found: a line with the copies on it, best first.
    pub fn found(
        &self,
        provider: &str,
        external_id: &str,
        text: &str,
        candidates: Vec<AcquisitionCandidate>,
        detail: Option<&str>,
    ) {
        if blank(provider) || blank(external_id) {
            return;
        }
        let now = self.now();
        let mut state = self.state.lock();
        let Some(entry) = state
            .entries
            .get_mut(&key_of(provider, external_id))
            .filter(|e| !e.finished())
        else {
            return;
        };
        let kept: Vec<AcquisitionCandidate> = candidates
            .into_iter()
            .take(Self::MAX_CANDIDATES_PER_EVENT)
            .collect();
        add(
            entry,
            now,
            acquisition_event_kinds::FOUND,
            text,
            detail,
            Some(kept),
        );
    }

    /// The copy being tried now, and why it was chosen. The row shows its quality and peer from
    /// here on.
    pub fn trying(
        &self,
        provider: &str,
        external_id: &str,
        candidate: AcquisitionCandidate,
        text: &str,
        why: Option<&str>,
    ) {
        if blank(provider) || blank(external_id) {
            return;
        }
        let now = self.now();
        let mut state = self.state.lock();
        let Some(entry) = state
            .entries
            .get_mut(&key_of(provider, external_id))
            .filter(|e| !e.finished())
        else {
            return;
        };
        if entry.state != AcquisitionState::Searching {
            entry.bytes_done = None;
            entry.bytes_total = None;
            entry.progress = None;
        }
        entry.state = AcquisitionState::Searching;
        entry.quality = candidate.quality();
        entry.peer = candidate.peer.clone();
        entry.updated_at = now;
        add(
            entry,
            now,
            acquisition_event_kinds::TRY,
            text,
            why,
            Some(vec![candidate]),
        );
    }

    /// Whether the row with this key is still running.
    pub fn is_running(&self, key: &str) -> bool {
        self.state
            .lock()
            .entries
            .get(key)
            .is_some_and(|entry| !entry.finished())
    }

    /// One row with its whole log, when this user may see it (or anyone, for None).
    pub fn detail(&self, key: &str, username: Option<&str>) -> Option<AcquisitionSnapshot> {
        let saves_off = self.saves_off();
        let state = self.state.lock();
        let entry = state.entries.get(key)?;
        if let Some(username) = username
            && !entry.owners.iter().any(|o| eq_ignore_case(o, username.trim()))
        {
            return None;
        }
        let running: Vec<(i64, &Entry)> = state
            .entries
            .values()
            .filter(|other| !other.finished())
            .map(|other| (other.seq, other))
            .collect();
        let mut shown = snapshot(entry, ahead_of(entry, &running), true);
        if let Some(username) = username {
            as_wanted_by(&mut shown, entry, username);
        }
        if saves_off && waits_for_saves(entry, &shown) {
            shown.note = Some(SAVES_OFF_WAITING.to_string());
        }
        Some(shown)
    }

    /// Takes finished rows off this user's list, or the one row named. A row someone else
    /// still sees stays for them; one nobody sees goes. A row still running is never cleared,
    /// unless the user's own want of it has ended while someone else's goes on.
    /// Answers how many left this user's list.
    pub fn clear(&self, username: &str, key: Option<&str>) -> i32 {
        if blank(username) {
            return 0;
        }
        let who = username.trim();
        let mut state = self.state.lock();
        let mut cleared = 0;
        let keys: Vec<String> = state.entries.keys().cloned().collect();
        for entry_key in keys {
            if key.is_some_and(|key| key != entry_key) {
                continue;
            }
            let Some(entry) = state.entries.get_mut(&entry_key) else {
                continue;
            };
            // A row another person's want keeps running is finished for the person whose own want
            // has ended.
            let ended_for_them = entry.wants.iter().any(|want| {
                eq_ignore_case(&want.person, who)
                    && !want.open()
                    && want.landing.is_empty()
                    && want.claims == 0
            });
            if !(entry.finished() || ended_for_them) || !entry.owners.iter().any(|o| eq_ignore_case(o, who)) {
                continue;
            }
            entry.owners.retain(|o| !eq_ignore_case(o, who));
            cleared += 1;
            if entry.owners.is_empty() {
                state.entries.remove(&entry_key);
            }
        }
        cleared
    }

    /// A line for one run only, from a watcher that may outlive it.
    fn log_run(&self, key: &str, run: i32, kind: &str, text: &str) {
        let now = self.now();
        let mut state = self.state.lock();
        if let Some(entry) = state
            .entries
            .get_mut(key)
            .filter(|e| e.run == run && !e.finished())
        {
            add(entry, now, kind, text, None, None);
        }
    }

    // ---------------------------------------------------------------------------------------
    // Reading
    // ---------------------------------------------------------------------------------------

    /// Everything, newest first. For the dashboard.
    pub fn all(&self) -> Vec<AcquisitionSnapshot> {
        self.read(None)
    }

    /// Only the entries this user asked for, newest first.
    pub fn for_user(&self, username: &str) -> Vec<AcquisitionSnapshot> {
        if blank(username) {
            return Vec::new();
        }
        self.read(Some(username.trim()))
    }

    fn read(&self, username: Option<&str>) -> Vec<AcquisitionSnapshot> {
        let saves_off = self.saves_off();
        let now = self.now();
        let mut state = self.state.lock();
        prune(&mut state, now);
        let running: Vec<(i64, &Entry)> = state
            .entries
            .values()
            .filter(|entry| !entry.finished())
            .map(|entry| (entry.seq, entry))
            .collect();
        let mut rows: Vec<&Entry> = state
            .entries
            .values()
            .filter(|entry| username.is_none_or(|u| entry.owners.iter().any(|o| eq_ignore_case(o, u))))
            .collect();
        // OrderByDescending(StartedAt), stable.
        rows.sort_by_key(|row| std::cmp::Reverse(row.started_at));
        rows.into_iter()
            .map(|entry| {
                let mut shown = snapshot(entry, ahead_of(entry, &running), false);
                if let Some(username) = username {
                    as_wanted_by(&mut shown, entry, username);
                }
                if saves_off && waits_for_saves(entry, &shown) {
                    shown.note = Some(SAVES_OFF_WAITING.to_string());
                }
                shown
            })
            .collect()
    }

    // ---------------------------------------------------------------------------------------
    // Helpers
    // ---------------------------------------------------------------------------------------

    fn update(&self, provider: &str, external_id: &str, touch: bool, change: impl FnOnce(&mut Entry)) {
        if blank(provider) || blank(external_id) {
            return;
        }
        let now = self.now();
        let mut state = self.state.lock();
        let Some(entry) = state
            .entries
            .get_mut(&key_of(provider, external_id))
            .filter(|e| !e.finished())
        else {
            return;
        };
        change(entry);
        if touch {
            entry.updated_at = now;
        }
    }

    /// A file placed for the row is in `library_id` (None when Navidrome never showed it). `path` is
    /// the file whose watch found it, None for a row that is in the library whichever file. Each
    /// want that waited on that file lands in it when its person sees it (`sees`); one that does
    /// not goes back to being open, for its own fetch. The row is done once no want is open.
    fn finish(
        &self,
        key: &str,
        run: i32,
        library_id: Option<&str>,
        path: Option<&str>,
        sees: &dyn Fn(&str) -> bool,
    ) {
        let ended = {
            let now = self.now();
            let stamp = self.tick();
            let mut state = self.state.lock();
            let Some(entry) = state
                .entries
                .get_mut(key)
                .filter(|e| !e.finished() && e.run == run)
            else {
                return;
            };
            let library_id = library_id.filter(|l| !blank(l));
            let placed = path.map(str::to_string).or_else(|| entry.path.clone());
            for want in &mut entry.wants {
                let waiting = match path {
                    Some(path) => want.landing.iter().any(|known| known == path),
                    None => !want.landing.is_empty() || want.open(),
                };
                if !waiting {
                    continue;
                }
                let sees_it = library_id.is_none() || want.person.is_empty() || sees(&want.person);
                if sees_it {
                    want.outcome = WantOutcome::Landed {
                        path: placed.clone(),
                        library_id: library_id.map(str::to_string),
                    };
                    want.landing.clear();
                    want.deferred = None;
                } else {
                    want.landing.retain(|known| Some(known.as_str()) != path);
                    if want.landing.is_empty() {
                        want.outcome = WantOutcome::Open;
                    }
                }
                want.at = stamp;
            }
            close_up(&mut state, key, now, library_id)
        };
        self.raise(ended);
    }

    /// The open wants of the row whose person `sees` the library song `library_id` land in it, as
    /// a copy placed for them since the row's file was judged makes it theirs to see. Wants that
    /// wait on a file are left to its watch.
    fn land_seen(&self, key: &str, run: i32, library_id: &str, sees: &dyn Fn(&str) -> bool) {
        let ended = {
            let now = self.now();
            let stamp = self.tick();
            let mut state = self.state.lock();
            let Some(entry) = state
                .entries
                .get_mut(key)
                .filter(|e| !e.finished() && e.run == run)
            else {
                return;
            };
            let placed = entry.path.clone();
            for want in entry
                .wants
                .iter_mut()
                .filter(|want| want.open() && !want.person.is_empty() && sees(&want.person))
            {
                want.outcome = WantOutcome::Landed {
                    path: placed.clone(),
                    library_id: Some(library_id.to_string()),
                };
                want.at = stamp;
                want.deferred = None;
            }
            close_up(&mut state, key, now, Some(library_id))
        };
        self.raise(ended);
    }

    /// The download of the song has been settled in the family pool, which gave the members who
    /// asked their copies and may have moved the file into the shared library, to `moved_to`.
    /// A want that went back to open because its person saw nothing of the first landing lands in
    /// the library the file is in when its person has a copy now, and a file that moved is looked
    /// for in Navidrome again for the wants still open, so a joined request ends for everyone it
    /// names although it had one landing.
    ///
    /// The watch of a landing that is still looking when this is told looks again when it ends
    /// ([`Self::reconsider`]), so the answer is the same whichever of the two comes first.
    pub async fn settled(self: &Arc<Self>, provider: &str, external_id: &str, moved_to: Option<&str>) {
        let key = key_of(provider, external_id);
        let moved = {
            let mut state = self.state.lock();
            let Some(entry) = state.entries.get_mut(&key).filter(|entry| !entry.finished()) else {
                return;
            };
            entry.settled = true;
            entry.moved_to = moved_to.map(str::to_string);
            // The file the wants waited on is gone with the move: a want that waited on it waits
            // on the file where it is now, so a person the watch of the new place does not land
            // goes back to open at once and never waits out the watch of the old one.
            if let (Some(old), Some(moved)) = (
                entry.path.clone(),
                moved_to.filter(|moved| entry.path.as_deref() != Some(*moved)),
            ) {
                for want in &mut entry.wants {
                    let before = want.landing.len();
                    want.landing.retain(|known| *known != old);
                    if want.landing.len() != before && !want.landing.iter().any(|known| known == moved) {
                        want.landing.push(moved.to_string());
                    }
                }
            }
            // Wants still waiting on a file the pool moved are not open, so [`Self::reconsider`]
            // leaves them alone and nothing looks for the file that is gone: it is looked for where
            // it is now, at once.
            moved_to
                .filter(|moved| entry.path.as_deref() != Some(*moved))
                .filter(|_| {
                    !entry.wants.iter().any(Want::open)
                        && entry.wants.iter().any(|want| !want.landing.is_empty())
                })
                .map(str::to_string)
        };
        if let Some(moved) = moved {
            self.imported(provider, external_id, None, None, Some(&moved));
        }
        self.reconsider(&key).await;
    }

    /// Looks again at the wants of the row that went back to open, once the pool has settled its
    /// file: each lands in a library its person sees now, and what is still open waits on the file
    /// where the pool moved it, when it did.
    async fn reconsider(self: &Arc<Self>, key: &str) {
        let (run, provider, external_id, path, libraries) = {
            let state = self.state.lock();
            let Some(entry) = state.entries.get(key).filter(|entry| !entry.finished()) else {
                return;
            };
            if !entry.settled
                || !entry
                    .wants
                    .iter()
                    .any(|want| want.open() && !want.person.is_empty())
            {
                return;
            }
            let mut libraries: Vec<String> = Vec::new();
            for want in &entry.wants {
                if let WantOutcome::Landed {
                    library_id: Some(id), ..
                } = &want.outcome
                    && want.landed()
                    && !libraries.contains(id)
                {
                    libraries.push(id.clone());
                }
            }
            let path = entry
                .moved_to
                .clone()
                .filter(|moved| entry.path.as_deref() != Some(moved.as_str()));
            (
                entry.run,
                entry.provider.clone(),
                entry.external_id.clone(),
                path,
                libraries,
            )
        };
        for library_id in libraries {
            let seen = self.who_sees(key, run, None, Some(&library_id)).await;
            self.land_seen(key, run, &library_id, &|person| {
                seen.get(&to_lower_invariant(person.trim()))
                    .copied()
                    .unwrap_or(false)
            });
        }
        let open = {
            let state = self.state.lock();
            state.entries.get(key).is_some_and(|entry| {
                !entry.finished() && entry.run == run && entry.wants.iter().any(|want| want.open())
            })
        };
        if let (Some(path), true) = (path, open) {
            self.imported(&provider, &external_id, None, None, Some(&path));
        }
    }

    /// The people of the file at `path` that the row's watch is still looking for (with no `path`,
    /// every person whose want is open or waits on a file), as `finish` asks whether each sees
    /// `library_id`. Asked before the lock is taken, since the answer may need the family's index.
    async fn who_sees(
        &self,
        key: &str,
        run: i32,
        path: Option<&str>,
        library_id: Option<&str>,
    ) -> HashMap<String, bool> {
        let mut seen = HashMap::new();
        let (Some(library_id), Some(visibility)) = (library_id, self.visibility.lock().clone()) else {
            return seen;
        };
        let people: Vec<String> = {
            let state = self.state.lock();
            match state.entries.get(key).filter(|entry| entry.run == run) {
                Some(entry) => entry
                    .wants
                    .iter()
                    .filter(|want| {
                        !want.person.is_empty()
                            && match path {
                                Some(path) => want.landing.iter().any(|known| known == path),
                                None => want.open() || !want.landing.is_empty(),
                            }
                    })
                    .map(|want| want.person.clone())
                    .collect(),
                None => Vec::new(),
            }
        };
        for person in people {
            let answer = AssertUnwindSafe(visibility(
                person.clone(),
                key.to_string(),
                library_id.to_string(),
            ))
            .catch_unwind()
            .await
            .unwrap_or(true);
            seen.insert(to_lower_invariant(person.trim()), answer);
        }
        seen
    }

    /// Tells the listeners of an end, now, or when the [`Self::deferring`] this thread runs in
    /// returns.
    fn raise(&self, ended: Option<AcquisitionEnd>) {
        let Some(ended) = ended else { return };
        let listeners: Vec<EndedListener> = self.listeners.lock().iter().map(|(_, l)| l.clone()).collect();
        let deferred = DEFERRED.with(|held| match held.borrow_mut().as_mut() {
            Some(held) => {
                held.push((listeners.clone(), ended.clone()));
                true
            }
            None => false,
        });
        if !deferred {
            tell(&listeners, &ended);
        }
    }

    /// Looks for the placed file in Navidrome until it shows or the tries run out. Each try asks
    /// by the file's own artist and title first, since Navidrome lists a song by its tags, then by
    /// the request's names when they differ.
    async fn watch_until_visible(
        self: Arc<Self>,
        key: String,
        run: i32,
        lookup: LibraryLookup,
        artist: String,
        title: String,
        path: String,
    ) {
        let watch = self.watch.lock().clone();
        let names = names_to_ask(own_names(&path).await, artist, title);
        let fast = watch.visibility_attempts.max(1);
        let total = fast + watch.slow_visibility_attempts.max(0);
        for attempt in 0..total {
            if attempt > 0 {
                tokio::time::sleep(if attempt < fast {
                    watch.visibility_poll
                } else {
                    watch.slow_visibility_poll
                })
                .await;
            }
            {
                // Restarted or finished by something else while this waited, or the file moved
                // and the row looks for it where it is now: not ours any more.
                let state = self.state.lock();
                match state.entries.get(&key) {
                    Some(entry) if entry.run == run && !entry.finished() && waited_on(entry, &path) => {}
                    _ => return,
                }
            }
            if attempt > 0 && attempt == watch.rescan_after_attempts {
                self.log_run(
                    &key,
                    run,
                    acquisition_event_kinds::LIBRARY,
                    "Navidrome had not shown it yet, so Octo asked it to scan again",
                );
                self.rescan_once(&path, watch.rescan.clone()).await;
            }
            if let Some(id) = look_up(&lookup, &names, &path).await {
                let seen = self.who_sees(&key, run, Some(&path), Some(&id)).await;
                self.finish(&key, run, Some(&id), Some(&path), &|person| {
                    seen.get(&to_lower_invariant(person.trim()))
                        .copied()
                        .unwrap_or(true)
                });
                // A want this landing sent back to open may have a copy of its own the pool made
                // while the file was being looked for.
                self.reconsider(&key).await;
                return;
            }
        }
        // Registered and in the folder; Navidrome is just slow to say so. Done is still the
        // truth, and the app finds the song on its own from here.
        self.finish(&key, run, None, Some(&path), &|_| true);
    }

    async fn rescan_once(&self, path: &str, rescan: Option<Rescan>) {
        let Some(rescan) = rescan.or_else(|| self.resolve_rescan()) else {
            return;
        };
        info!("{path} is not in Navidrome yet; asking it to scan again");
        if AssertUnwindSafe(rescan()).catch_unwind().await.is_err() {
            debug!("Rescan for {path} failed");
        }
    }

    fn resolve_rescan(&self) -> Option<Rescan> {
        let library = self.services.as_ref()?.library.clone();
        Some(Arc::new(move || {
            let library = library.clone();
            async move {
                library.trigger_library_scan(true).await;
            }
            .boxed()
        }))
    }

    fn resolve_lookup(&self) -> Option<LibraryLookup> {
        if let Some(lookup) = self.watch.lock().library_lookup.clone() {
            return Some(lookup);
        }
        let services = self.services.as_ref()?;
        // Without an admin identity the resolver can never answer, so waiting would only hold
        // the ring on "importing" for minutes for nothing.
        services.identity.get_scan_auth()?;
        let resolver = services.resolver.clone();
        Some(Arc::new(move |artist, title, path| {
            let resolver = resolver.clone();
            async move { Ok(resolver.find_id_by_path(&artist, &title, &path).await) }.boxed()
        }))
    }
}

/// The entry for this song, made or restarted as needed. Caller holds the lock.
fn open<'a>(
    state: &'a mut State,
    provider: &str,
    external_id: &str,
    restart_finished: bool,
    now: DateTime<Utc>,
) -> &'a mut Entry {
    let key = key_of(provider, external_id);
    state.seq += 1;
    let seq = state.seq;
    if let Some(entry) = state.entries.get(&key) {
        if !(restart_finished && entry.finished()) {
            // Not restarted: the sequence number taken above was not used.
            state.seq -= 1;
            return state.entries.get_mut(&key).expect("checked above");
        }
        let entry = state.entries.get_mut(&key).expect("checked above");
        entry.run += 1;
        entry.owners.clear();
        entry.source = None;
        entry.progress = None;
        entry.bytes_done = None;
        entry.bytes_total = None;
        entry.error = None;
        entry.library_id = None;
        entry.note = None;
        entry.done_line = None;
        entry.kind = acquisition_kinds::DOWNLOAD.to_string();
        entry.quality = None;
        entry.peer = None;
        entry.logged_source = None;
        entry.events.clear();
        entry.path = None;
        entry.already_there = false;
        entry.held = false;
        entry.keep_anyway = false;
        entry.aside_line = None;
        entry.aside = false;
        entry.parked = false;
        entry.shim_note = None;
        entry.settled = false;
        entry.moved_to = None;
        entry.wants.clear();
    } else {
        state.entries.set(
            key.clone(),
            Entry {
                provider: to_lower_invariant(provider.trim()),
                external_id: external_id.to_string(),
                client_id: None,
                artist: None,
                title: None,
                album: None,
                owners: Vec::new(),
                source: None,
                state: AcquisitionState::Queued,
                progress: None,
                bytes_done: None,
                bytes_total: None,
                started_at: now,
                updated_at: now,
                error: None,
                library_id: None,
                note: None,
                seq,
                run: 0,
                kind: acquisition_kinds::DOWNLOAD.to_string(),
                quality: None,
                peer: None,
                events: Vec::new(),
                logged_source: None,
                path: None,
                already_there: false,
                held: false,
                keep_anyway: false,
                done_line: None,
                aside_line: None,
                aside: false,
                parked: false,
                shim_note: None,
                wants: Vec::new(),
                told: None,
                settled: false,
                moved_to: None,
            },
        );
    }
    let entry = state.entries.get_mut(&key).expect("made or restarted above");
    entry.state = AcquisitionState::Queued;
    entry.seq = seq;
    entry.started_at = now;
    entry.updated_at = now;
    entry
}

/// The line a failed want carries for an error the pipeline reported.
fn failed_line(error: Option<&str>) -> String {
    user_safe(error).unwrap_or_else(|| "The download failed.".to_string())
}

/// The people whose want of the row has not ended, in the order they began.
fn open_people(entry: &Entry) -> Vec<String> {
    entry
        .wants
        .iter()
        .filter(|want| want.outcome == WantOutcome::Open && !want.person.is_empty())
        .map(|want| want.person.clone())
        .collect()
}

/// The line of the newest want that will try again (`later`) or that failed.
fn newest_line(entry: &Entry, later: bool) -> Option<String> {
    entry
        .wants
        .iter()
        .filter_map(|want| match &want.outcome {
            WantOutcome::Later(line) if later => Some((want.at, line)),
            WantOutcome::Failed(line) if !later => Some((want.at, line)),
            _ => None,
        })
        .max_by_key(|(at, _)| *at)
        .map(|(_, line)| line.clone())
}

/// Whether the row still waits on the file at `path`: it is the row's file, or a want waits on it.
fn waited_on(entry: &Entry, path: &str) -> bool {
    entry.path.as_deref() == Some(path)
        || entry
            .wants
            .iter()
            .any(|want| want.landing.iter().any(|known| known == path))
}

/// A file is placed at `path`: every want that has not ended waits for the library the file lands
/// in, and one that waits on another file waits on this one too. The want reads landed meanwhile,
/// so no turn of the song's own fails it.
fn land_wants(entry: &mut Entry, path: Option<&str>, stamp: i64) {
    let placed = path.map(str::to_string).or_else(|| entry.path.clone());
    let waited_on = placed.clone().unwrap_or_default();
    for want in &mut entry.wants {
        if want.open() || !want.landing.is_empty() {
            want.outcome = WantOutcome::Landed {
                path: placed.clone(),
                library_id: None,
            };
            want.at = stamp;
            want.deferred = None;
            if !want.landing.contains(&waited_on) {
                want.landing.push(waited_on.clone());
            }
        }
    }
}

/// What a landing leaves the row: still looked for while a want waits on another file, open for
/// the wants nothing has landed, else done. The hearted albums that list the song count it landed
/// once any want did. Answers the end to tell, for the caller to tell once its locks are gone.
/// Caller holds the lock.
fn close_up(
    state: &mut State,
    key: &str,
    now: DateTime<Utc>,
    library_id: Option<&str>,
) -> Option<AcquisitionEnd> {
    let entry = state.entries.get_mut(key)?;
    let landing_elsewhere = entry.wants.iter().any(|want| !want.landing.is_empty());
    let open = entry.wants.iter().any(Want::open);
    let landed = entry.wants.iter().any(Want::landed);
    if landing_elsewhere {
        // Another file of the row is still being looked for: it ends the row.
    } else if open {
        // A copy of someone else's landed: this one's want is still to be fetched.
        if entry.state == AcquisitionState::Importing {
            entry.state = AcquisitionState::Searching;
        }
        entry.updated_at = now;
    } else {
        mark_done(entry, now, library_id);
    }
    if landed || !(landing_elsewhere || open) {
        for claim in state.albums.values_mut() {
            if claim.track_keys.iter().any(|track| track == key) {
                claim.landed = true;
            }
        }
    }
    told_once(state, key)
}

/// The row is in the library: its state, its line and its log say so, and its library is the
/// first one a want landed in (or `library_id`, when none says).
fn mark_done(entry: &mut Entry, now: DateTime<Utc>, library_id: Option<&str>) {
    entry.state = AcquisitionState::Done;
    entry.progress = None;
    entry.error = None;
    entry.parked = false;
    entry.shim_note = None;
    entry.note = entry.done_line.clone();
    entry.library_id = entry
        .wants
        .iter()
        .find_map(|want| match &want.outcome {
            WantOutcome::Landed {
                library_id: Some(id), ..
            } if want.landed() => Some(id.clone()),
            _ => None,
        })
        .or_else(|| library_id.map(str::to_string))
        .or_else(|| entry.library_id.clone());
    entry.updated_at = now;
    let not_shown = entry
        .library_id
        .is_none()
        .then_some("Navidrome has not shown it yet; it appears after its next scan");
    add(
        entry,
        now,
        acquisition_event_kinds::DONE,
        "In your library",
        not_shown,
        None,
    );
    if let Some(line) = entry.done_line.clone() {
        add(entry, now, acquisition_event_kinds::NOTE, &line, None, None);
    }
}

/// The end of what the row `key` has just ended, for the caller to tell once its locks are gone.
/// A hearted album's row tells each end once: one that ended already tells nothing more. A song's
/// row tells every want that landed, and (once nothing is open) every want that failed, each once.
/// Caller holds the lock.
fn told_once(state: &mut State, key: &str) -> Option<AcquisitionEnd> {
    let entry = state.entries.get(key)?;
    if entry.kind == acquisition_kinds::ALBUM || entry.wants.is_empty() {
        let ended = end_of(state, key)?;
        let entry = state.entries.get_mut(key)?;
        if entry.kind == acquisition_kinds::ALBUM {
            if entry.told.is_some() {
                return None;
            }
            entry.told = Some(ended.wants.iter().map(|want| want.person.clone()).collect());
        }
        return Some(ended);
    }
    let settled = !entry
        .wants
        .iter()
        .any(|want| want.open() || !want.landing.is_empty());
    let entry = state.entries.get_mut(key)?;
    let mut ended_wants = Vec::new();
    for want in &mut entry.wants {
        let tells = match want.outcome {
            WantOutcome::Landed { .. } => want.landing.is_empty(),
            WantOutcome::Failed(_) => settled,
            _ => false,
        };
        if tells && !want.told {
            want.told = true;
            ended_wants.push(WantEnd {
                person: want.person.clone(),
                outcome: want.outcome.clone(),
            });
        }
    }
    if ended_wants.is_empty() {
        return None;
    }
    let mut ended = end_of(state, key)?;
    let landed = ended_wants.iter().find_map(|want| match &want.outcome {
        WantOutcome::Landed { path, library_id } => Some((library_id.clone(), path.clone())),
        _ => None,
    });
    ended.done = ended.done || landed.is_some();
    ended.library_id = landed.as_ref().and_then(|(library_id, _)| library_id.clone());
    if let Some((_, Some(path))) = &landed {
        ended.path = Some(path.clone());
    }
    ended.wants = ended_wants;
    Some(ended)
}

/// Tells each listener of an end. A listener that panics is logged and skipped.
fn tell(listeners: &[EndedListener], ended: &AcquisitionEnd) {
    for listener in listeners {
        if catch_unwind(AssertUnwindSafe(|| listener(ended))).is_err() {
            debug!("Acquisition end listener failed");
        }
    }
}

/// A fetcher's turn at a row's open wants, born by [`AcquisitionTracker::attempt`]. It says how
/// the turn went ([`Self::later`], [`Self::failed`]) and settles when it is dropped: a turn
/// dropped without saying (a panic, a dropped future) ends its wants with [`UNSAID_LINE`]. It
/// speaks for the wants that were open when it began, never for one born after.
pub struct Attempt {
    tracker: Arc<AcquisitionTracker>,
    provider: String,
    external_id: String,
    /// The run of the row it was born in: a row that started over is no longer its to end.
    run: i32,
    /// Whose wants it speaks for; None for a row nobody owns.
    people: Option<Vec<String>>,
    said: Mutex<Option<WantOutcome>>,
    /// The turn leaves its wants as they are when it ends.
    withdrawn: AtomicBool,
}

impl Attempt {
    /// This fetcher will try again by itself: the row stays open, saying `line`.
    pub fn later(&self, line: &str) {
        *self.said.lock() = Some(WantOutcome::Later(line.trim().to_string()));
    }

    /// Nothing this fetcher tried got the song: the row says `line`, as written, once nobody else
    /// still wants it. It replaces what the fetcher said before.
    pub fn failed(&self, line: &str) {
        *self.said.lock() = Some(WantOutcome::Failed(line.trim().to_string()));
    }

    /// The people this fetcher served took their heart back: their wants end as left.
    pub fn left(&self) {
        *self.said.lock() = Some(WantOutcome::Left);
    }

    /// Something else decides these wants (a file that is landing): this turn ends without
    /// touching them.
    pub fn withdraw(&self) {
        self.withdrawn.store(true, Ordering::SeqCst);
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        let withdrawn = self.withdrawn.load(Ordering::SeqCst);
        let outcome = self
            .said
            .lock()
            .take()
            .unwrap_or_else(|| WantOutcome::Failed(UNSAID_LINE.to_string()));
        self.tracker.turn_over(
            &self.provider,
            &self.external_id,
            self.run,
            self.people.as_deref(),
            (!withdrawn).then_some(outcome),
        );
    }
}

/// Caller holds the lock.
fn end_of(state: &State, key: &str) -> Option<AcquisitionEnd> {
    let entry = state.entries.get(key)?;
    let done = entry.state == AcquisitionState::Done;
    Some(AcquisitionEnd {
        wants: entry
            .wants
            .iter()
            .map(|want| WantEnd {
                person: want.person.clone(),
                outcome: want.outcome.clone(),
            })
            .collect(),
        key: key.to_string(),
        artist: entry.artist.clone(),
        title: entry.title.clone(),
        done,
        library_id: if done { entry.library_id.clone() } else { None },
        album_keys: state
            .albums
            .iter()
            .filter(|(_, claim)| claim.track_keys.iter().any(|k| k == key))
            .map(|(album, _)| album.clone())
            .collect(),
        path: entry.path.clone(),
        already_there: entry.already_there,
    })
}

/// Drop what has expired, then the oldest past the cap. A held row, one whose copy waits aside,
/// and the album claim a held row is listed under, never go: they wait for work, not for time.
/// Caller holds the lock.
fn prune(state: &mut State, now: DateTime<Utc>) {
    // The songs a hearted album listed wait with its own held row: while the album is held for an
    // answer, the rows of its songs that have not ended are kept as the row itself is.
    let listed_under_hold: std::collections::HashSet<String> = state
        .albums
        .iter()
        .filter(|(album, _)| state.entries.get(album.as_str()).is_some_and(|row| row.held))
        .flat_map(|(_, claim)| claim.track_keys.iter().cloned())
        .collect();
    let expired: Vec<String> = state
        .entries
        .iter()
        .filter(|(key, entry)| {
            let age = now - entry.updated_at;
            if entry.waits() || (!entry.finished() && listed_under_hold.contains(key.as_str())) {
                false
            } else if entry.finished() {
                age >= AcquisitionTracker::FINISHED_RETENTION
            } else {
                age >= AcquisitionTracker::STALLED_RETENTION
            }
        })
        .map(|(key, _)| key.clone())
        .collect();
    for key in expired {
        state.entries.remove(&key);
    }
    let held: std::collections::HashSet<&str> = state
        .entries
        .iter()
        .filter(|(_, entry)| entry.held)
        .map(|(key, _)| key.as_str())
        .collect();
    let stale: Vec<String> = state
        .albums
        .iter()
        .filter(|(_, claim)| now - claim.updated_at >= AcquisitionTracker::STALLED_RETENTION)
        .filter(|(album, claim)| {
            !state.entries.get(album.as_str()).is_some_and(|row| row.held)
                && !claim.track_keys.iter().any(|key| held.contains(key.as_str()))
        })
        .map(|(key, _)| key.clone())
        .collect();
    for key in stale {
        state.albums.remove(&key);
    }
    state
        .cancelled_keys
        .retain(|_, cancelled_at| now - *cancelled_at < AcquisitionTracker::STALLED_RETENTION);

    if state.entries.len() <= AcquisitionTracker::CAPACITY {
        return;
    }
    // Finished rows go first: a running download is the one somebody is watching.
    let mut order: Vec<(bool, DateTime<Utc>, String)> = state
        .entries
        .iter()
        .filter(|(_, entry)| !entry.waits())
        .map(|(key, entry)| (!entry.finished(), entry.updated_at, key.clone()))
        .collect();
    order.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    let excess = state.entries.len() - AcquisitionTracker::CAPACITY;
    for (_, _, key) in order.into_iter().take(excess) {
        state.entries.remove(&key);
    }
}

/// Adds a line. Caller holds the lock. Past the cap the oldest lines after the first go, so the
/// log still says how it began.
fn add(
    entry: &mut Entry,
    now: DateTime<Utc>,
    kind: &str,
    text: &str,
    detail: Option<&str>,
    candidates: Option<Vec<AcquisitionCandidate>>,
) {
    entry.events.push(AcquisitionEvent {
        at: now,
        kind: kind.to_string(),
        text: text.trim().to_string(),
        detail: detail.filter(|d| !blank(d)).map(|d| d.trim().to_string()),
        candidates: candidates.filter(|copies| !copies.is_empty()),
        heard: None,
    });
    if entry.events.len() > AcquisitionTracker::MAX_EVENTS {
        entry.events.remove(1);
    }
}

/// "31.4 MB".
pub fn size_text(bytes: i64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{} MB", dotnet::format_fixed(bytes as f64 / 1_048_576.0, 1))
    } else {
        format!("{} KB", (bytes / 1024).max(1))
    }
}

fn snapshot(entry: &Entry, ahead: Option<i32>, with_events: bool) -> AcquisitionSnapshot {
    let mut owners = entry.owners.clone();
    owners.sort_by(|a, b| compare_ordinal_ignore_case(a, b));
    AcquisitionSnapshot {
        id: entry
            .client_id
            .clone()
            .unwrap_or_else(|| entry.external_id.clone()),
        provider: entry.provider.clone(),
        external_id: entry.external_id.clone(),
        artist: entry.artist.clone(),
        title: entry.title.clone(),
        album: entry.album.clone(),
        requested_by: owners,
        source: entry.source.clone(),
        state: entry.state,
        progress: entry.progress,
        bytes_done: entry.bytes_done,
        bytes_total: entry.bytes_total,
        started_at: entry.started_at,
        updated_at: entry.updated_at,
        error: entry.error.clone(),
        library_id: entry.library_id.clone(),
        ahead,
        note: entry
            .aside_line
            .clone()
            .or_else(|| {
                entry
                    .shim_note
                    .clone()
                    .filter(|_| entry.held && !entry.finished())
            })
            .or_else(|| entry.note.clone()),
        key: key_of(&entry.provider, &entry.external_id),
        kind: entry.kind.clone(),
        quality: entry.quality.clone(),
        peer: entry.peer.clone(),
        log_lines: entry.events.len() as i32,
        events: with_events.then(|| entry.events.clone()),
        keep_anyway: entry.held && entry.keep_anyway,
        held_tracks: None,
        waits_aside: entry.aside,
        parked: entry.parked,
        removable: false,
    }
}

fn waits_for_saves(entry: &Entry, shown: &AcquisitionSnapshot) -> bool {
    (entry.held || matches!(entry.state, AcquisitionState::Queued))
        && !matches!(shown.state, AcquisitionState::Done | AcquisitionState::Failed)
}

/// The row as `person` sees it: where their own want stands, not the row's. A want that landed
/// reads done with the library it landed in, one that failed reads failed with its line, and
/// one still open reads as the row does.
fn as_wanted_by(shown: &mut AcquisitionSnapshot, entry: &Entry, person: &str) {
    let Some(want) = entry
        .wants
        .iter()
        .find(|want| eq_ignore_case(&want.person, person.trim()))
    else {
        return;
    };
    match &want.outcome {
        WantOutcome::Landed { library_id, .. } if want.landed() => {
            shown.state = AcquisitionState::Done;
            shown.progress = None;
            shown.error = None;
            shown.library_id = library_id.clone();
        }
        WantOutcome::Failed(line) => {
            shown.state = AcquisitionState::Failed;
            shown.progress = None;
            shown.error = Some(line.clone());
        }
        _ => {}
    }
}

/// How many downloads, anyone's, are ahead of a queued one. Octo fetches one song at a
/// time, so every running entry that arrived first is in front of it. Only a count leaves
/// here, never whose they are. `None` once it is past the queue.
fn ahead_of(entry: &Entry, running: &[(i64, &Entry)]) -> Option<i32> {
    (entry.state == AcquisitionState::Queued).then(|| {
        running
            .iter()
            .filter(|(seq, other)| !std::ptr::eq(*other, entry) && *seq < entry.seq)
            .count() as i32
    })
}

#[cfg(test)]
#[path = "acquisition_tracker_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "acquisition_tracker_wait_tests.rs"]
mod wait_tests;
