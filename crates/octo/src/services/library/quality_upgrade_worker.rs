//! The weekly quality upgrade (#70), its memory (`<config>/quality-upgrade.json`), and the
//! Navidrome song-list parser `NavidromePlaylistApi::walk_songs` uses.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use futures::FutureExt;
use futures::future::BoxFuture;
use octo_core::common::Clock;
use octo_core::common::dotnet;
use octo_core::json::datetime;
use octo_core::settings::{LibraryAction, LibraryActionSettings, SettingsStore};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use super::album_rule::{AlbumColumns, AlbumLevel};
use super::duplicate_scan_worker::is_lossless_file;
use super::library_action_executor::{LibraryActionCodes, LibraryActionExecutor, LibraryActionRequest};
use super::library_action_policy::{LibraryActionPolicy, RunCaller};
use super::navidrome_song_walk::{WORKER_RETRY_AFTER_DEEP, WalkFailure};
use super::upgrade_queue::{
    ApplyFn, HoldOverFn, MornyeHold, OfflineFn, apply_with, mornye_hold_over_with, soulseek_offline_with,
};
use super::{LibraryActionOutcome, LibraryActionState, UpgradeQueue, UpgradeSources};
use crate::services::common::IAcquisitionActivity;
use crate::services::framework::DotnetDictionary;
use crate::services::library::library_api::LibraryApi;
use crate::services::outside_music::{OutsideMusicRefused, outside_saves};
use crate::services::soulseek::ISoulseekLink;
use crate::services::state_file;
use crate::services::subsonic::NavidromeIdentityService;

#[derive(Debug, Clone, PartialEq)]
pub struct LibrarySongRow {
    pub id: String,
    pub path: String,
    pub library_path: Option<String>,
    pub size: i64,
    pub suffix: String,
    pub bit_rate: i32,
    pub title: String,
    pub artist: String,
    pub duration: Option<i32>,
    pub album: Option<String>,
    /// The album the song is filed under, its album artist and its ISRCs, for album ownership.
    pub album_id: Option<String>,
    pub album_artist: Option<String>,
    pub isrcs: Vec<String>,

    // What Library health reads besides, all from the same row of Navidrome's own song list.
    /// The length as Navidrome keeps it, in seconds with a fraction (301.37).
    pub seconds: Option<f64>,
    pub genres: Vec<String>,
    pub year: Option<i32>,
    pub track: Option<i32>,
    pub disc: Option<i32>,
    pub bit_depth: Option<i32>,
    pub sample_rate: Option<i32>,
    /// A picture inside the file itself.
    pub has_cover: bool,
    /// MusicBrainz recording, release (album) and release group ids.
    pub recording_id: Option<String>,
    pub release_id: Option<String>,
    pub release_group_id: Option<String>,
    pub barcode: Option<String>,
    pub labels: Vec<String>,
    /// Every artist the song credits, and every album artist, as Navidrome lists them.
    pub artists: Vec<String>,
    pub album_artists: Vec<String>,
    /// When Navidrome first saw the file: the order its Subsonic song list (search3) gives.
    pub added_utc: Option<DateTime<Utc>>,
    /// The tempo in the file's BPM tag, when it has one (Navidrome sends 0 for none).
    pub bpm: Option<i32>,

    // What the album rule reads.
    /// The library the song is in, when Navidrome says (it has several from 0.55).
    pub library_id: Option<i64>,
    pub release_date: Option<String>,
    /// The album version tag (`albumversion`).
    pub album_version: Option<String>,
    /// When Navidrome last read the file, as it sends it.
    pub updated_at: Option<String>,
    /// What the song says about its album, shared by the rows of one album where a read
    /// interns it.
    pub album_level: Arc<AlbumLevel>,
    /// The `disctotal` tag: Navidrome has no column for it.
    pub disc_total: Option<i32>,
}

impl LibrarySongRow {
    /// The row's own album level, to change (tests).
    pub fn album_level_mut(&mut self) -> &mut AlbumLevel {
        Arc::make_mut(&mut self.album_level)
    }
}

impl Default for LibrarySongRow {
    /// A song is taken to have a cover until the list says not.
    fn default() -> Self {
        LibrarySongRow {
            id: String::new(),
            path: String::new(),
            library_path: None,
            size: 0,
            suffix: String::new(),
            bit_rate: 0,
            title: String::new(),
            artist: String::new(),
            duration: None,
            album: None,
            album_id: None,
            album_artist: None,
            isrcs: Vec::new(),
            seconds: None,
            genres: Vec::new(),
            year: None,
            track: None,
            disc: None,
            bit_depth: None,
            sample_rate: None,
            has_cover: true,
            recording_id: None,
            release_id: None,
            release_group_id: None,
            barcode: None,
            labels: Vec::new(),
            artists: Vec::new(),
            album_artists: Vec::new(),
            added_utc: None,
            bpm: None,
            library_id: None,
            release_date: None,
            album_version: None,
            updated_at: None,
            album_level: Arc::new(AlbumLevel::default()),
            disc_total: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct QualityUpgradeAttempt {
    #[serde(default = "datetime::min_value", with = "datetime::utc")]
    pub at_utc: DateTime<Utc>,
    #[serde(default, deserialize_with = "state_file::null_as_default")]
    pub outcome: String,
    #[serde(default)]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct QualityUpgradeState {
    #[serde(default, with = "datetime::utc_option")]
    pub last_run_utc: Option<DateTime<Utc>>,
    #[serde(default)]
    pub last_outcome: Option<String>,
    #[serde(default, with = "super::state_dictionary")]
    pub attempts: DotnetDictionary<QualityUpgradeAttempt>,
    /// Songs Mornye's check kept, by file, with that pause: passed over until it ends or its
    /// checks pass, so the run goes on with the other songs.
    #[serde(
        default,
        with = "super::state_dictionary",
        skip_serializing_if = "DotnetDictionary::is_empty"
    )]
    pub mornye_holds: DotnetDictionary<MornyeHold>,
}

/// Why the weekly upgrade is not running: the words, and the dashboard tab that fixes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhyOff {
    pub words: String,
    pub tab: Option<&'static str>,
}

/// No download source is ready for Better quality: the sources it would take, in words, and the
/// tab that sets up the first of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceGap {
    pub names: String,
    pub tab: &'static str,
}

/// What the Better quality page shows of the weekly run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QualityUpgradeStatus {
    pub per_week: i32,
    pub off: Option<String>,
    pub last_run_utc: Option<DateTime<Utc>>,
    pub last_outcome: Option<String>,
    pub next_due_utc: Option<DateTime<Utc>>,
    /// While a failed walk holds the next run: why (the failure's words).
    pub reason: Option<String>,
    pub tried: usize,
    /// The tab that fixes what `off` names.
    pub off_tab: Option<String>,
    /// Running, and each run only rehearses.
    pub rehearsing: bool,
}

/// What the weekly upgrade has tried, by file. Written straight away on every change: there is
/// about one a day, and a restart must not forget a run and start a second one early.
pub struct QualityUpgradeStore {
    path: Option<PathBuf>,
    state: Mutex<QualityUpgradeState>,
}

impl Default for QualityUpgradeStore {
    fn default() -> Self {
        Self::new()
    }
}

impl QualityUpgradeStore {
    /// A store in memory only (`new QualityUpgradeStore()`).
    pub fn new() -> Self {
        Self::with_path(None)
    }

    /// A store kept in `path`, read now. A file that cannot be read is logged and the store
    /// starts empty.
    pub fn with_path(path: Option<PathBuf>) -> Self {
        let path = path.filter(|p| !dotnet::is_blank(&p.to_string_lossy()));
        let state = match &path {
            Some(path) => Self::load(path).unwrap_or_else(|e| {
                warn!("quality upgrade state could not be read: {e}");
                QualityUpgradeState::default()
            }),
            None => QualityUpgradeState::default(),
        };
        QualityUpgradeStore {
            path,
            state: Mutex::new(state),
        }
    }

    fn load(path: &Path) -> anyhow::Result<QualityUpgradeState> {
        let Some(text) = state_file::read_text(path)? else {
            return Ok(QualityUpgradeState::default());
        };
        Ok(serde_json::from_str::<Option<QualityUpgradeState>>(&text)?.unwrap_or_default())
    }

    pub fn snapshot(&self) -> QualityUpgradeState {
        self.state.lock().clone()
    }

    /// Changes the state and writes it. Serialized inside the lock, written outside it.
    pub fn update(&self, change: impl FnOnce(&mut QualityUpgradeState)) {
        let json = {
            let mut state = self.state.lock();
            change(&mut state);
            octo_core::json::to_string(&*state)
        };
        let Some(path) = &self.path else {
            return;
        };
        if let Err(e) = state_file::save_atomic(path, &json) {
            warn!("quality upgrade state could not be written: {e}");
        }
    }
}

/// One walk of the library: the songs, whether the walk reached the end, and when it did not, why
/// and whether any page was read first.
#[derive(Debug, Clone)]
pub struct SongsWalked {
    pub songs: Vec<LibrarySongRow>,
    pub complete: bool,
    pub failure: Option<(WalkFailure, bool)>,
}

impl SongsWalked {
    /// A walk with no failure to report.
    pub fn of(songs: Vec<LibrarySongRow>, complete: bool) -> Self {
        SongsWalked {
            songs,
            complete,
            failure: None,
        }
    }
}

pub type ListSongsFn = Arc<dyn Fn() -> BoxFuture<'static, SongsWalked> + Send + Sync>;

/// The worker's seams, which tests replace, the same way `SoulseekClient` exposes its clock and
/// poll interval.
#[derive(Clone)]
pub struct QualityUpgradeSeams {
    pub clock: Clock,
    pub acquisitions_idle: Arc<dyn Fn() -> bool + Send + Sync>,
    pub has_admin_identity: Arc<dyn Fn() -> bool + Send + Sync>,
    pub apply: ApplyFn,
    pub list_songs: ListSongsFn,
    pub soulseek_offline: OfflineFn,
    /// Whether a held song's Mornye pause may end early: its checks pass, or the Mornye that
    /// paused is switched off or moved.
    pub mornye_hold_over: HoldOverFn,
    /// None while a download source is ready; else what is missing.
    pub missing_source: Arc<dyn Fn() -> Option<SourceGap> + Send + Sync>,
}

impl QualityUpgradeSeams {
    /// Seams that do nothing: idle, an admin, no songs, Soulseek up, a source ready, and an
    /// apply that fails. Tests set the ones they drive.
    pub fn idle() -> Self {
        QualityUpgradeSeams {
            clock: Clock::system(),
            acquisitions_idle: Arc::new(|| true),
            has_admin_identity: Arc::new(|| true),
            apply: Arc::new(|_| {
                async { Ok(LibraryActionOutcome::new(LibraryActionState::Failed, None)) }.boxed()
            }),
            list_songs: Arc::new(|| async { SongsWalked::of(Vec::new(), true) }.boxed()),
            soulseek_offline: Arc::new(|| async { false }.boxed()),
            mornye_hold_over: Arc::new(|_| async { false }.boxed()),
            missing_source: Arc::new(|| None),
        }
    }
}

/// What a tick did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tick {
    Off,
    NotDue,
    Busy,
    Offline,
    Unreachable,
    NothingToDo,
    Ran,
}

/// How long the Better quality page's lossy rows are kept, from when their listing started.
pub const LOSSY_FOR: Duration = Duration::from_secs(5 * 60);

/// The lossy rows of one listing that reached the end of the library: when it started, its
/// number (listings are numbered as they start), and the rows.
struct KeptLossy {
    started: tokio::time::Instant,
    listing: u64,
    rows: Arc<Vec<LibrarySongRow>>,
}

/// Trickles lossy songs through Better quality, a few a week (#70). Every safety the action has
/// applies unchanged, because this only ever calls it: the allowlist, dry run, the quarantine,
/// and putting the original back when the new file is not really better, and the upgraded song
/// keeps its place in Navidrome, with its plays, favorites and playlist entries.
pub struct QualityUpgradeWorker {
    store: Arc<QualityUpgradeStore>,
    settings: Arc<SettingsStore>,
    upgrades: Option<Arc<UpgradeQueue>>,
    last_unreachable_warning: Mutex<Option<DateTime<Utc>>>,
    /// After a walk that read pages and then failed: when the list is asked for again, and the
    /// failure's words. Cleared by a walk that succeeds.
    walk_hold: Mutex<Option<(DateTime<Utc>, String)>>,
    seams: Mutex<QualityUpgradeSeams>,
    /// The Better quality page's lossy rows, shared by every visit for [`LOSSY_FOR`].
    lossy: Arc<Mutex<Option<KeptLossy>>>,
    /// The next lossy listing's number.
    lossy_listings: std::sync::atomic::AtomicU64,
}

impl QualityUpgradeWorker {
    /// A song that found nothing is not looked for again for four weeks, so a small library
    /// does not search for the same missing song every few hours.
    pub const RETRY_AFTER: TimeDelta = TimeDelta::days(28);
    const FIRST_CHECK: Duration = Duration::from_secs(5 * 60);
    const CHECK_INTERVAL: Duration = Duration::from_secs(60);
    const UNREACHABLE_WARNING_EVERY: TimeDelta = TimeDelta::hours(1);

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        store: Arc<QualityUpgradeStore>,
        executor: Arc<LibraryActionExecutor>,
        activity: Arc<dyn IAcquisitionActivity>,
        navidrome: Arc<dyn LibraryApi>,
        identity: NavidromeIdentityService,
        settings: Arc<SettingsStore>,
        soulseek: Option<Arc<dyn ISoulseekLink>>,
        upgrades: Option<Arc<UpgradeQueue>>,
        sources: Option<Arc<UpgradeSources>>,
    ) -> Self {
        let ready_sources = sources.clone();
        let seams = QualityUpgradeSeams {
            clock: Clock::system(),
            acquisitions_idle: Arc::new(move || !activity.is_busy()),
            has_admin_identity: Arc::new(move || identity.has_admin_identity()),
            apply: apply_with(executor),
            list_songs: Arc::new(move || {
                let navidrome = navidrome.clone();
                async move { Self::walk(navidrome.as_ref()).await }.boxed()
            }),
            // Out only when every source is: a Soulseek outage leaves Lidarr when it is set up.
            soulseek_offline: soulseek_offline_with(sources.clone(), soulseek),
            mornye_hold_over: mornye_hold_over_with(sources),
            missing_source: Arc::new(move || {
                ready_sources.as_ref().filter(|s| !s.ready()).map(|s| SourceGap {
                    names: s.missing_source_names(),
                    tab: s.setup_tab(),
                })
            }),
        };
        Self::with_seams(store, settings, upgrades, seams)
    }

    /// A worker over the given seams (tests).
    pub fn with_seams(
        store: Arc<QualityUpgradeStore>,
        settings: Arc<SettingsStore>,
        upgrades: Option<Arc<UpgradeQueue>>,
        seams: QualityUpgradeSeams,
    ) -> Self {
        QualityUpgradeWorker {
            store,
            settings,
            upgrades,
            last_unreachable_warning: Mutex::new(None),
            walk_hold: Mutex::new(None),
            seams: Mutex::new(seams),
            lossy: Arc::new(Mutex::new(None)),
            lossy_listings: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// While members have libraries of their own (Family on, or turned off with their libraries
    /// still there), the weekly upgrade keeps to the shared library: songs in members' own
    /// libraries are left out of the walk.
    pub fn with_library_scope(self, scope: crate::services::family::ScopeResolver) -> Self {
        self.configure(|seams| {
            let walk = seams.list_songs.clone();
            seams.list_songs = Arc::new(move || {
                let walk = walk.clone();
                let scope = scope.clone();
                async move {
                    let mut walked = walk().await;
                    if !scope.keeps_shared() {
                        return walked;
                    }
                    let view = scope.shared_view();
                    walked.songs.retain(|row| {
                        let full = crate::services::family::library_index::row_full_path(
                            row.library_path.as_deref(),
                            &row.path,
                        );
                        view.allows(
                            &crate::services::family::LibraryScope::Shared,
                            Some(&row.id),
                            Some(&full),
                        )
                    });
                    walked
                }
                .boxed()
            });
        });
        self
    }

    /// Changes a seam after construction (tests).
    pub fn configure(&self, change: impl FnOnce(&mut QualityUpgradeSeams)) {
        change(&mut self.seams.lock());
    }

    fn seams(&self) -> QualityUpgradeSeams {
        self.seams.lock().clone()
    }

    /// A week spread over `per_week` runs; None when it is off.
    pub fn interval(per_week: i32) -> Option<TimeDelta> {
        if per_week <= 0 {
            return None;
        }
        const WEEK_TICKS: i64 = 7 * 24 * 3600 * 10_000_000;
        Some(TimeDelta::nanoseconds(
            WEEK_TICKS / i64::from(per_week.clamp(1, 500)) * 100,
        ))
    }

    /// The policy each weekly run acts under: unattended, for the first person on the allowed
    /// list, or for nobody while the list is empty.
    pub fn run_policy(settings: &LibraryActionSettings) -> LibraryActionPolicy {
        let as_user = LibraryActionPolicy::for_run(&RunCaller::Unattended { as_user: None }, settings)
            .roster()
            .and_then(|roster| roster.first());
        LibraryActionPolicy::for_run(&RunCaller::Unattended { as_user }, settings)
    }

    /// The first thing that keeps the weekly upgrade from running, and its tab, or None.
    pub fn why_off(
        policy: &LibraryActionPolicy,
        per_week: i32,
        has_admin: bool,
        missing_source: Option<&SourceGap>,
    ) -> Option<WhyOff> {
        let off = |words: &str, tab: &'static str| {
            Some(WhyOff {
                words: words.to_string(),
                tab: Some(tab),
            })
        };
        if per_week <= 0 {
            Some(WhyOff {
                words: "Off.".to_string(),
                tab: None,
            })
        }
        // Every try would fail and be stamped as tried for four weeks.
        else if let Some(gap) = missing_source {
            Some(WhyOff {
                words: format!(
                    "Better quality has no download source set up. Set up {} first.",
                    gap.names
                ),
                tab: Some(gap.tab),
            })
        } else if !policy.on() {
            off(
                "Library actions are off. The weekly upgrade runs only while they are on.",
                "libraryactions/library-actions-enable",
            )
        } else if !policy.action_on(LibraryAction::BetterQuality) {
            off(
                "The Better quality action is off under Library actions.",
                "libraryactions/library-actions-list",
            )
        } else if policy.user().is_none() {
            off(
                "Nobody is on the Library actions allowed list, so the weekly upgrade has no one to act for.",
                "libraryactions/library-actions-users",
            )
        } else if !has_admin {
            off(
                "Octo needs a Navidrome admin account to read the library. Add one on Music server.",
                "subsonic/navidrome-admin",
            )
        } else {
            None
        }
    }

    fn outside_off(refused: OutsideMusicRefused) -> WhyOff {
        let mode = if refused.0.shows_outside() {
            "Stream only"
        } else {
            "off"
        };
        WhyOff {
            words: format!("Outside music is {mode}, so this server doesn't save songs found online."),
            tab: Some("search/outside-music"),
        }
    }

    /// The library path and size, never the Navidrome id: ids change when a file moves, and
    /// Navidrome 0.64 changed all of them. A failed upgrade puts the original back unchanged, so
    /// its key holds. A successful one turns it into a FLAC, which is never picked.
    pub fn key_of(song: &LibrarySongRow) -> String {
        let mut path = song.path.replace('\\', "/");
        let root = song.library_path.as_deref().unwrap_or("").replace('\\', "/");
        let root = root.trim_end_matches('/');
        if !root.is_empty() && path.starts_with(&format!("{root}/")) {
            path = path[root.len() + 1..].to_string();
        }
        format!("{}|{}", path.trim_start_matches('/'), song.size)
    }

    /// Never tried first, then the longest ago. A rehearsal counts as a try only while dry run
    /// is on, so turning dry run off starts again from the top.
    pub fn pick<'a>(
        songs: &'a [LibrarySongRow],
        state: &QualityUpgradeState,
        now: DateTime<Utc>,
        dry_run: bool,
    ) -> Option<&'a LibrarySongRow> {
        let mut candidates: Vec<(&LibrarySongRow, Option<&QualityUpgradeAttempt>, String)> = songs
            .iter()
            .filter(|song| !is_lossless_file(&song.suffix, song.bit_rate))
            .filter(|song| !state.mornye_holds.contains_key(&Self::key_of(song)))
            .map(|song| {
                let key = Self::key_of(song);
                let tried = state
                    .attempts
                    .get(&key)
                    .filter(|a| dry_run || a.outcome != LibraryActionState::Rehearsed.name());
                (song, tried, key)
            })
            .filter(|(_, tried, _)| tried.is_none_or(|a| now - a.at_utc >= Self::RETRY_AFTER))
            .collect();
        candidates.sort_by(|a, b| {
            a.1.is_some()
                .cmp(&b.1.is_some())
                .then_with(|| {
                    let at =
                        |t: &Option<&QualityUpgradeAttempt>| t.map_or(datetime::min_value(), |a| a.at_utc);
                    at(&a.1).cmp(&at(&b.1))
                })
                .then_with(|| compare_ordinal(&a.2, &b.2))
        });
        candidates.first().map(|(song, _, _)| *song)
    }

    /// One minute's check: off, not due, busy, Soulseek out, Navidrome silent, nothing left, or
    /// one song tried.
    pub async fn tick(&self) -> Tick {
        if outside_saves(&self.settings.current()).is_err() {
            return Tick::Off;
        }
        let settings = self.settings.current().library_actions.clone();
        let seams = self.seams();
        let policy = Self::run_policy(&settings);
        let missing = (seams.missing_source)();
        if Self::why_off(
            &policy,
            settings.effective_upgrade_per_week(),
            (seams.has_admin_identity)(),
            missing.as_ref(),
        )
        .is_some()
        {
            return Tick::Off;
        }
        let now = seams.clock.now();
        let mut state = self.store.snapshot();
        if let (Some(last), Some(interval)) = (
            state.last_run_utc,
            Self::interval(settings.effective_upgrade_per_week()),
        ) && now - last < interval
        {
            return Tick::NotDue;
        }
        // Never queue ahead of a person: a heart, star or play in flight means try again next minute.
        if !(seams.acquisitions_idle)() {
            return Tick::Busy;
        }
        // Songs someone asked to upgrade go first, and the weekly run never competes with them.
        if self.upgrades.as_ref().is_some_and(|u| u.open_count() > 0) {
            return Tick::Busy;
        }
        // An upgrade during a Soulseek outage finds nothing and would not look at that song again
        // for four weeks. Not stamped, so the run happens once slskd is back.
        if (seams.soulseek_offline)().await {
            return Tick::Offline;
        }

        // A walk that read pages and then failed is not asked for again until the hour is up:
        // each try is a thousand-row page a few dozen times over.
        if self.walk_hold.lock().as_ref().is_some_and(|(at, _)| now < *at) {
            return Tick::Unreachable;
        }
        let SongsWalked {
            songs,
            complete,
            failure,
        } = (seams.list_songs)().await;
        if !complete && songs.is_empty() {
            // Navidrome did not answer. Stamping the run would spend the week's slot on a
            // library nobody could read, so it is tried again next minute instead, or in an hour
            // after a walk that had read pages.
            let deep = failure.as_ref().is_some_and(|(_, deep)| *deep);
            if deep {
                let words = failure
                    .as_ref()
                    .map(|(failure, _)| failure.words())
                    .unwrap_or_default();
                *self.walk_hold.lock() = Some((now + WORKER_RETRY_AFTER_DEEP, words));
            }
            let why = failure
                .as_ref()
                .map_or_else(|| "no answer".to_string(), |(failure, _)| failure.to_string());
            let again = if deep { "in an hour" } else { "every minute" };
            let mut warned = self.last_unreachable_warning.lock();
            if warned.is_none_or(|at| now - at >= Self::UNREACHABLE_WARNING_EVERY) {
                *warned = Some(now);
                warn!("Quality upgrade: Navidrome did not list the library ({why}); trying again {again}");
            } else {
                debug!("Quality upgrade: Navidrome still did not list the library ({why})");
            }
            return Tick::Unreachable;
        }
        *self.walk_hold.lock() = None;
        // A song Mornye's check kept is passed over until that pause ends, its checks pass, or
        // the Mornye that paused is switched off or moved.
        let mut over: Vec<String> = Vec::new();
        for (key, hold) in state.mornye_holds.iter() {
            if now >= hold.until_utc || (seams.mornye_hold_over)(hold.clone()).await {
                over.push(key.clone());
            }
        }
        if !over.is_empty() {
            self.store.update(|s| {
                for key in &over {
                    s.mornye_holds.remove(key);
                }
            });
            state = self.store.snapshot();
        }
        let pick = Self::pick(&songs, &state, now, policy.rehearse()).cloned();
        self.store.update(|s| {
            // Stamped before the attempt, so a crash or restart mid-download cannot cause a burst.
            s.last_run_utc = Some(now);
            if complete {
                let present: std::collections::HashSet<String> = songs.iter().map(Self::key_of).collect();
                let gone: Vec<String> = s
                    .attempts
                    .keys()
                    .filter(|k| !present.contains(*k))
                    .cloned()
                    .collect();
                for key in gone {
                    s.attempts.remove(&key);
                }
            }
            if pick.is_none() {
                s.last_outcome = Some("Nothing".to_string());
            }
        });
        let Some(pick) = pick else {
            return Tick::NothingToDo;
        };

        info!(
            "Quality upgrade: trying '{} - {}' ({})",
            pick.artist, pick.title, pick.suffix
        );
        let user = policy.user().unwrap_or_default().to_string();
        let outcome = match (seams.apply)(LibraryActionRequest::new(
            LibraryAction::BetterQuality,
            &pick.id,
            user,
            policy.clone(),
        ))
        .await
        {
            Ok(outcome) => outcome,
            Err(e) => LibraryActionOutcome::new(LibraryActionState::Failed, Some(e.to_string())),
        };
        // Mornye's check kept the song from Mornye: nothing was tried, so it is not stamped for
        // four weeks; it is passed over until its pause ends or its checks pass.
        if LibraryActionCodes::waits_on_mornye(outcome.code.as_deref()) {
            info!(
                "Quality upgrade: '{} - {}' waits for Mornye's check",
                pick.artist, pick.title
            );
            let hold = outcome
                .mornye_wait
                .as_deref()
                .map(MornyeHold::of)
                .unwrap_or_else(|| MornyeHold::until(seams.clock.now()));
            let key = Self::key_of(&pick);
            self.store.update(|s| {
                s.last_outcome = Some("Waiting for Mornye's check".to_string());
                s.mornye_holds.set(key, hold);
            });
            return Tick::Offline;
        }

        let key = Self::key_of(&pick);
        let at = seams.clock.now();
        let kept_elsewhere = outcome.code.as_deref() == Some(LibraryActionCodes::KEPT_ELSEWHERE);
        self.store.update(|s| {
            if kept_elsewhere {
                s.last_run_utc = state.last_run_utc;
            }
            s.attempts.set(
                key,
                QualityUpgradeAttempt {
                    at_utc: at,
                    outcome: outcome.state.name().to_string(),
                    detail: outcome.detail.clone(),
                },
            );
            s.last_outcome = Some(outcome.state.name().to_string());
        });
        Tick::Ran
    }

    /// `ListSongs`: one walk of the library, and whether it reached the end. The Better quality
    /// page's list (`GET /api/admin/lossy`) reads it through [`Self::lossy_rows`].
    pub async fn list_songs(&self) -> SongsWalked {
        let list = self.seams().list_songs;
        list().await
    }

    /// The Better quality page's list: the library's songs that are not lossless. A listing that
    /// reached the end is kept [`LOSSY_FOR`] from when it started and shared by every visit, and
    /// it goes when its time is up, visited again or not; `refresh` lists again. A listing that
    /// did not reach the end is answered but not kept, and a listing never replaces the rows of
    /// one that started after it. `Err` with the words to show when Navidrome listed nothing and
    /// did not reach the end (the walk's own words when it failed, else a plain sentence).
    pub async fn lossy_rows(&self, refresh: bool) -> Result<Arc<Vec<LibrarySongRow>>, String> {
        if !refresh {
            let kept = self.lossy.lock();
            if let Some(kept) = kept.as_ref()
                && kept.started.elapsed() < LOSSY_FOR
            {
                return Ok(Arc::clone(&kept.rows));
            }
        }
        let started = tokio::time::Instant::now();
        let listing = self
            .lossy_listings
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let walked = self.list_songs().await;
        if !walked.complete && walked.songs.is_empty() {
            return Err(walked
                .failure
                .as_ref()
                .map(|(failure, _)| failure.words())
                .unwrap_or_else(|| "Navidrome did not list the library.".to_string()));
        }
        let rows: Arc<Vec<LibrarySongRow>> = Arc::new(
            walked
                .songs
                .into_iter()
                .filter(|song| !is_lossless_file(&song.suffix, song.bit_rate))
                .collect(),
        );
        if walked.complete {
            self.keep_lossy(KeptLossy {
                started,
                listing,
                rows: Arc::clone(&rows),
            });
        }
        Ok(rows)
    }

    /// Keeps a listing's rows unless a later listing's are kept, and lets them go [`LOSSY_FOR`]
    /// after their listing started unless newer rows took their place.
    fn keep_lossy(&self, kept: KeptLossy) {
        let (listing, until) = (kept.listing, kept.started + LOSSY_FOR);
        {
            let mut slot = self.lossy.lock();
            if slot.as_ref().is_some_and(|newer| newer.listing > listing) {
                return;
            }
            *slot = Some(kept);
        }
        let slot = Arc::clone(&self.lossy);
        tokio::spawn(async move {
            tokio::time::sleep_until(until).await;
            let mut kept = slot.lock();
            if kept.as_ref().is_some_and(|rows| rows.listing == listing) {
                *kept = None;
            }
        });
    }

    /// The lossy rows kept now (tests).
    #[cfg(test)]
    pub fn kept_lossy(&self) -> Option<Arc<Vec<LibrarySongRow>>> {
        self.lossy.lock().as_ref().map(|kept| Arc::clone(&kept.rows))
    }

    /// What the weekly run has tried, by file, for the Better quality page.
    pub fn tried(&self) -> QualityUpgradeState {
        self.store.snapshot()
    }

    pub fn status(&self) -> QualityUpgradeStatus {
        let settings = self.settings.current().library_actions.clone();
        let seams = self.seams();
        let state = self.store.snapshot();
        let policy = Self::run_policy(&settings);
        let missing = (seams.missing_source)();
        let off = match outside_saves(&self.settings.current()) {
            Err(refused) if settings.effective_upgrade_per_week() > 0 => Some(Self::outside_off(refused)),
            _ => Self::why_off(
                &policy,
                settings.effective_upgrade_per_week(),
                (seams.has_admin_identity)(),
                missing.as_ref(),
            ),
        };
        let next = match (
            off.is_none(),
            Self::interval(settings.effective_upgrade_per_week()),
        ) {
            (true, Some(interval)) => Some(
                state
                    .last_run_utc
                    .map_or_else(|| seams.clock.now(), |last| last + interval),
            ),
            _ => None,
        };
        // While a failed walk holds the run, the hold's end is the next run and its words the why.
        let hold = self
            .walk_hold
            .lock()
            .clone()
            .filter(|(at, _)| *at > seams.clock.now());
        let (next, reason) = match (next, hold) {
            (Some(next), Some((at, words))) => (Some(next.max(at)), Some(words)),
            (next, _) => (next, None),
        };
        QualityUpgradeStatus {
            per_week: settings.effective_upgrade_per_week(),
            off: off.as_ref().map(|why| why.words.clone()),
            last_run_utc: state.last_run_utc,
            last_outcome: state.last_outcome.clone(),
            next_due_utc: next,
            reason,
            tried: state.attempts.len(),
            off_tab: off.as_ref().and_then(|why| why.tab).map(str::to_string),
            rehearsing: off.is_none() && policy.rehearse(),
        }
    }

    /// The worker loop, until the host stops.
    pub async fn run(self: Arc<Self>, stopping: CancellationToken) -> anyhow::Result<()> {
        let mut wait = Self::FIRST_CHECK;
        while !stopping.is_cancelled() {
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = stopping.cancelled() => break,
            }
            wait = Self::CHECK_INTERVAL;
            // Per-tick catch: a tick that panics never stops the worker.
            let tick = tokio::select! {
                tick = std::panic::AssertUnwindSafe(self.tick()).catch_unwind() => tick,
                _ = stopping.cancelled() => break,
            };
            if tick.is_err() {
                error!("Quality upgrade tick failed");
            }
        }
        Ok(())
    }

    /// One walk of the whole list: every song, or none and why (never a partial list).
    async fn walk(api: &dyn LibraryApi) -> SongsWalked {
        match api.list_all_songs().await {
            Ok(songs) => SongsWalked::of(songs, true),
            Err(failure) => SongsWalked {
                songs: Vec::new(),
                complete: false,
                failure: Some(failure),
            },
        }
    }
}

/// A song's ISRCs: Navidrome files them among its tags, as a list; one written as a single
/// string is read as a list of one.
fn isrcs_of(song: &Value) -> Vec<String> {
    fn read(value: &Value, found: &mut Vec<String>) {
        match value {
            Value::String(one) if !one.is_empty() => found.push(one.clone()),
            Value::Array(items) => items.iter().for_each(|item| read(item, found)),
            _ => {}
        }
    }
    let mut found = Vec::new();
    if let Some(tagged) = song
        .get("tags")
        .filter(|tags| tags.is_object())
        .and_then(|tags| tags.get("isrc"))
    {
        read(tagged, &mut found);
    }
    if let Some(direct) = song.get("isrc") {
        read(direct, &mut found);
    }
    found
}

/// Ordinal comparison: UTF-16 code unit order.
pub(crate) fn compare_ordinal(a: &str, b: &str) -> Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/// The rows of one page of Navidrome's native song list, with how many it held, or `None` when
/// it is not a list. `Err` for a size or bit rate that is not a number.
pub fn parse_songs(root: &Value) -> Result<Option<(Vec<LibrarySongRow>, usize)>, String> {
    let Value::Array(songs) = root else {
        return Ok(None);
    };
    let mut rows = Vec::new();
    let mut count = 0;
    for song in songs {
        count += 1;
        if song.get("missing") == Some(&Value::Bool(true)) {
            continue;
        }
        let (Some(id), Some(path)) = (text(song, "id"), text(song, "path")) else {
            continue;
        };
        if id.is_empty() || path.is_empty() {
            continue;
        }
        // A float in Navidrome's native API, unlike Subsonic's whole seconds.
        let seconds = match song.get("duration") {
            Some(Value::Number(n)) => n.as_f64(),
            _ => None,
        };
        rows.push(LibrarySongRow {
            id,
            path,
            library_path: text(song, "libraryPath"),
            size: number(song, "size")?.and_then(|n| n.as_i64()).unwrap_or(0),
            suffix: text(song, "suffix").unwrap_or_default(),
            bit_rate: int(song, "bitRate").unwrap_or(0),
            title: text(song, "title").unwrap_or_default(),
            artist: text(song, "artist").unwrap_or_default(),
            duration: seconds.map(|length| dotnet::round(length, 0) as i32),
            album: text(song, "album"),
            album_id: text(song, "albumId"),
            album_artist: text(song, "albumArtist"),
            isrcs: isrcs_of(song),
            seconds,
            genres: genres_of(song),
            year: int(song, "year"),
            track: int(song, "trackNumber"),
            disc: int(song, "discNumber"),
            bit_depth: int(song, "bitDepth"),
            sample_rate: int(song, "sampleRate"),
            // Older Navidrome leaves it out; a song is then taken to have one, as before.
            has_cover: song.get("hasCoverArt") != Some(&Value::Bool(false)),
            recording_id: text(song, "mbzRecordingID").or_else(|| text(song, "mbzRecordingId")),
            release_id: text(song, "mbzAlbumId"),
            release_group_id: text(song, "mbzReleaseGroupId"),
            barcode: tag_values(song, "barcode").into_iter().next(),
            labels: tag_values(song, "recordlabel"),
            artists: participants(song, "artist"),
            album_artists: participants(song, "albumartist"),
            added_utc: text(song, "createdAt").and_then(|created| added_utc(&created)),
            bpm: int(song, "bpm").filter(|&bpm| bpm > 0),
            library_id: library_id_of(song),
            release_date: text(song, "releaseDate").filter(|date| !date.is_empty()),
            album_version: tag_values(song, "albumversion").into_iter().next(),
            updated_at: text(song, "updatedAt"),
            album_level: Arc::new(AlbumLevel::new(album_columns_of(song), tags_of(song))),
            disc_total: tag_values(song, "disctotal")
                .first()
                .and_then(|total| total.trim().parse().ok()),
        });
    }
    Ok(Some((rows, count)))
}

fn text(element: &Value, name: &str) -> Option<String> {
    match element.get(name)? {
        Value::String(s) => Some(s.clone()),
        _ => None,
    }
}

/// A member that is a whole number fitting an `i32`: None for anything else, a fraction or a
/// number past an `i32`.
fn int(element: &Value, name: &str) -> Option<i32> {
    match element.get(name)? {
        Value::Number(n) => n.as_i64().and_then(|n| i32::try_from(n).ok()),
        _ => None,
    }
}

/// A song's genres: the list when Navidrome gives one, else its one genre.
fn genres_of(song: &Value) -> Vec<String> {
    let mut found: Vec<String> = match song.get("genres") {
        Some(Value::Array(genres)) => genres
            .iter()
            .filter_map(|genre| text(genre, "name"))
            .filter(|name| !name.is_empty())
            .collect(),
        _ => Vec::new(),
    };
    if found.is_empty()
        && let Some(one) = text(song, "genre").filter(|one| !dotnet::is_blank(one))
    {
        found.push(one);
    }
    found
}

/// The values of one of the song's tags, as Navidrome files them.
fn tag_values(song: &Value, tag: &str) -> Vec<String> {
    match song
        .get("tags")
        .and_then(|tags| tags.as_object())
        .and_then(|tags| tags.get(tag))
    {
        Some(Value::Array(values)) => values
            .iter()
            .filter_map(|value| value.as_str())
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

/// The names in one of the song's roles ("artist", "albumartist").
fn participants(song: &Value, role: &str) -> Vec<String> {
    match song
        .get("participants")
        .and_then(|all| all.as_object())
        .and_then(|all| all.get(role))
    {
        Some(Value::Array(people)) => people
            .iter()
            .filter_map(|person| text(person, "name"))
            .filter(|name| !name.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

/// The library a song is in: the number Navidrome sends, or its text.
fn library_id_of(song: &Value) -> Option<i64> {
    match song.get("libraryId")? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// Every tag in the song's tag map, by name, each with its non-empty values. A value sent as one
/// string reads as a list of one; anything else is left out.
fn tags_of(song: &Value) -> BTreeMap<String, Vec<String>> {
    let Some(tags) = song.get("tags").and_then(|tags| tags.as_object()) else {
        return BTreeMap::new();
    };
    tags.iter()
        .filter_map(|(name, values)| {
            let values: Vec<String> = match values {
                Value::String(one) => vec![one.clone()],
                Value::Array(items) => items
                    .iter()
                    .filter_map(|item| item.as_str())
                    .map(str::to_string)
                    .collect(),
                _ => Vec::new(),
            }
            .into_iter()
            .filter(|value| !value.is_empty())
            .collect();
            (!values.is_empty()).then(|| (name.to_lowercase(), values))
        })
        .collect()
}

/// The columns of the song's row that say something about its album.
fn album_columns_of(song: &Value) -> AlbumColumns {
    let column = |name: &str| text(song, name).unwrap_or_default();
    AlbumColumns {
        album: column("album"),
        album_artist: column("albumArtist"),
        catalog_num: column("catalogNum"),
        original_date: column("originalDate"),
        release_date: column("releaseDate"),
        date: column("date"),
        mbz_release_group_id: column("mbzReleaseGroupId"),
        sort_album_name: column("sortAlbumName"),
        sort_album_artist_name: column("sortAlbumArtistName"),
        compilation: song.get("compilation") == Some(&Value::Bool(true)),
    }
}

/// Navidrome's `created` time as UTC (a time without a zone taken as UTC), its nine fraction
/// digits rounded to 100 ns ticks.
fn added_utc(created: &str) -> Option<DateTime<Utc>> {
    let parsed = datetime::parse_utc(created)?;
    let nanos = (parsed.timestamp_subsec_nanos() + 50) / 100 * 100;
    let (seconds, nanos) = if nanos >= 1_000_000_000 {
        (parsed.timestamp() + 1, nanos - 1_000_000_000)
    } else {
        (parsed.timestamp(), nanos)
    };
    DateTime::from_timestamp(seconds, nanos)
}

/// A numeric member: absent is fine, a number is read, and any other kind is an error.
fn number<'a>(element: &'a Value, name: &str) -> Result<Option<&'a serde_json::Number>, String> {
    match element.get(name) {
        None => Ok(None),
        Some(Value::Number(n)) => Ok(Some(n)),
        Some(_) => Err(format!(
            "The requested operation requires an element of type 'Number' ({name})."
        )),
    }
}

#[cfg(test)]
#[path = "quality_upgrade_tests.rs"]
mod tests;
