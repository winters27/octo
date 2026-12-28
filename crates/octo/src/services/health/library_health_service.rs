//! Library health on the server, for the dashboard.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Instant;

use chrono::{DateTime, TimeDelta, Utc};
use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use indexmap::IndexMap;
use octo_core::common::Clock;
use octo_core::common::dotnet::eq_ignore_case;
use octo_core::settings::{LibraryAction, SettingsStore};
use octo_subsonic::SubsonicCredential;
use octo_subsonic::subsonic_response_builder::{MAX_SPLIT_NOTES, SPLIT_NOTE_CROSS_LIBRARY, SplitNote};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tracing::{debug, error, info, warn};

use super::health_fixes::{
    self as fixes, FixAnswer, FixOutcome, FixStep, RunSorted, TagChange, fix_actions as actions,
};
use super::health_words::{self as words, ActionOff, Blockers, Refusal, count_text};
use super::keep_marks::{self, KeepMarks};
use super::library_health::{self as health, HealthCheck, HealthReport, IHealthFields};
use super::server_song_fields::ServerSongFields;
use crate::services::family::library_index::row_full_path;
use crate::services::family::{LibraryScope, ScopeResolver};
use crate::services::library::duplicate_fixer::{DuplicateFixAnswer, DuplicateFixer};
use crate::services::library::library_action_policy::LibraryActionPolicy;
use crate::services::library::library_tag_edits::{self as tag_edits, song_tag_fields};
use crate::services::library::{
    LibraryActionExecutor, LibraryActionRequest, LibraryActionState, LibraryAlbumIndex, LibraryEditOutcome,
    LibraryEditService, LibraryRescan, LibrarySnapshot, LibrarySongRow, SongLookup, UpgradeSources,
};

/// One song of the library as the report holds it.
pub type Row = Arc<LibrarySongRow>;

/// Whether a split album's songs are in two or more libraries, so no join can make it one album.
pub fn cross_library(album: &health::SplitAlbum<Row>) -> bool {
    let libraries: HashSet<i64> = album
        .parts
        .iter()
        .flat_map(|part| part.songs.iter().filter_map(|song| song.library_id))
        .collect();
    libraries.len() > 1
}

/// Which library Library health checks and acts on.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HealthScope {
    /// The shared library (or the whole library when Family has no personal libraries).
    #[default]
    Shared,
    /// One Family member's personal library, named by their canonical username.
    Member(String),
}

impl HealthScope {
    pub const SHARED: &'static str = "shared";
    pub const MEMBER_PREFIX: &'static str = "member:";

    pub fn id(&self) -> String {
        match self {
            HealthScope::Shared => Self::SHARED.to_string(),
            HealthScope::Member(user) => format!("{}{}", Self::MEMBER_PREFIX, user),
        }
    }

    pub fn parse(raw: Option<&str>) -> Option<Self> {
        let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
            return Some(HealthScope::Shared);
        };
        if eq_ignore_case(raw, Self::SHARED) {
            return Some(HealthScope::Shared);
        }
        let rest = raw.strip_prefix(Self::MEMBER_PREFIX)?;
        let user = rest.trim();
        if user.is_empty() {
            return None;
        }
        Some(HealthScope::Member(user.to_string()))
    }

    pub fn is_shared(&self) -> bool {
        matches!(self, HealthScope::Shared)
    }
}

/// One entry in the dashboard's Library health scope selector.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthLibraryOption {
    pub id: String,
    pub label: String,
    pub songs: usize,
}

/// The report on the library as last read, with the songs fixed here left out.
#[derive(Clone)]
pub struct HealthSnapshot {
    pub scope: HealthScope,
    pub libraries: Vec<HealthLibraryOption>,
    pub report: HealthReport<Row>,
    pub songs: Vec<Row>,
    pub fields: Arc<ServerSongFields>,
    pub read_utc: DateTime<Utc>,
}

/// One song a lookup found tags for, or nothing for.
#[derive(Debug, Clone)]
pub struct HealthLookup {
    pub id: String,
    pub title: String,
    pub state: String,
    pub detail: Option<String>,
    pub origin: Option<String>,
    pub changes: Vec<(TagChange, bool)>,
}

/// How a run is going or went: the part of `HealthRun` that changes while it runs.
#[derive(Debug, Clone)]
pub struct RunProgress {
    pub done: usize,
    /// running, done, stopped or failed.
    pub state: String,
    pub finished_utc: Option<DateTime<Utc>>,
    pub current: Option<String>,
    pub outcome: Option<FixOutcome>,
    pub error: Option<String>,
}

/// Why a dashboard admin cannot fix anything from Library health: the server has no Navidrome
/// admin account to change files with.
pub const CANNOT_CHANGE_FILES: &str =
    "Octo needs a Navidrome admin account to change files. Add one on Music server.";

/// A run of fixes or lookups, and how it is going or went.
#[derive(Debug)]
pub struct HealthRun {
    pub id: String,
    /// fix, lookup or undo.
    pub kind: String,
    pub label: String,
    pub check: Option<HealthCheck>,
    pub scope: HealthScope,
    pub user: String,
    pub total: usize,
    pub started_utc: DateTime<Utc>,
    progress: Mutex<RunProgress>,
    /// Added to while the run goes.
    lookups: Mutex<Vec<HealthLookup>>,
    stop_asked: AtomicBool,
    /// What a fix or undo run may do; None for a lookup, which changes no file.
    pub policy: Option<LibraryActionPolicy>,
}

impl HealthRun {
    #[allow(clippy::too_many_arguments)]
    fn new(
        kind: &str,
        label: String,
        check: Option<HealthCheck>,
        scope: HealthScope,
        user: &str,
        total: usize,
        now: DateTime<Utc>,
        policy: Option<LibraryActionPolicy>,
    ) -> Self {
        let id = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
        HealthRun {
            id,
            kind: kind.to_string(),
            label,
            check,
            scope,
            user: user.to_string(),
            total,
            started_utc: now,
            progress: Mutex::new(RunProgress {
                done: 0,
                state: "running".to_string(),
                finished_utc: None,
                current: None,
                outcome: None,
                error: None,
            }),
            lookups: Mutex::new(Vec::new()),
            stop_asked: AtomicBool::new(false),
            policy,
        }
    }

    /// How it is going now, copied.
    pub fn progress(&self) -> RunProgress {
        self.progress.lock().clone()
    }

    /// The lookups so far, copied.
    pub fn lookups_now(&self) -> Vec<HealthLookup> {
        self.lookups.lock().clone()
    }

    pub fn is_running(&self) -> bool {
        self.progress.lock().state == "running"
    }

    fn stop_asked(&self) -> bool {
        self.stop_asked.load(Ordering::SeqCst)
    }

    fn step(&self, current: Option<String>) {
        self.progress.lock().current = current;
    }

    fn one_done(&self) {
        self.progress.lock().done += 1;
    }
}

/// What the page may offer: the same flags the app's library actions answer gives.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthAbilities {
    pub remove: bool,
    pub edit: bool,
    pub join_albums: bool,
    pub look_up: bool,
    pub add_cover: bool,
    pub restore: bool,
    pub upgrade: bool,
    pub dry_run: bool,
    pub keep_days: i32,
    /// The banner over the findings: what an admin has to turn on to fix anything from the page.
    pub why: Option<String>,
    /// Library actions are on.
    pub enabled: bool,
    /// The admin is on the allowed list.
    pub allowed: bool,
    /// The Delete action is on.
    pub delete_on: bool,
    /// The Better quality action is on.
    pub better_quality_on: bool,
    /// A source Better quality looks in is set up, and where it looks, in words.
    pub source_ready: bool,
    pub upgrade_sources: String,
}

impl HealthAbilities {
    /// What an admin has to change under Library actions for a check whose fix needs `action`.
    pub fn blockers(&self, action: Option<ActionOff>) -> Blockers {
        Blockers {
            off: !self.enabled,
            action: match action {
                Some(ActionOff::Delete) if !self.delete_on => Some(ActionOff::Delete),
                Some(ActionOff::BetterQuality) if !self.better_quality_on => Some(ActionOff::BetterQuality),
                _ => None,
            },
            not_listed: !self.allowed,
            rehearsal: self.dry_run,
        }
    }

    /// Why the admin on the page cannot fix `check` from it, or None when they can.
    pub fn refusal(&self, check: HealthCheck) -> Option<Refusal> {
        let action = match check {
            HealthCheck::Duplicates => Some(ActionOff::Delete),
            HealthCheck::NoLength => Some(ActionOff::BetterQuality),
            _ => None,
        };
        let blockers = self.blockers(action);
        if !blockers.is_empty() {
            return Some(Refusal::AdminBlockers(blockers));
        }
        match check {
            HealthCheck::Duplicates if !self.remove => Some(Refusal::CannotRemove),
            HealthCheck::NoLength if !self.source_ready => Some(Refusal::no_source(&self.upgrade_sources)),
            HealthCheck::NoCover if !self.add_cover => Some(Refusal::CannotCovers),
            HealthCheck::SplitAlbums if !self.join_albums => Some(Refusal::CannotTags),
            HealthCheck::NoTrackNumber if !self.look_up => Some(Refusal::CannotTags),
            HealthCheck::NoAlbumArtist | HealthCheck::NoYear | HealthCheck::NoGenre if !self.edit => {
                Some(Refusal::CannotTags)
            }
            _ => None,
        }
    }
}

/// The services a run uses, each optional: the tests run with none of them.
#[derive(Default, Clone)]
pub struct HealthServices {
    pub edits: Option<Arc<LibraryEditService>>,
    pub executor: Option<Arc<LibraryActionExecutor>>,
    pub upgrade_sources: Option<Arc<UpgradeSources>>,
    /// Fixing duplicates so the best sound ends up in the copy people marked.
    pub keep_marks: Option<Arc<KeepMarks>>,
    /// With Family on, Library health keeps to the shared library: members' own libraries are
    /// never checked or fixed here.
    pub scope: Option<ScopeResolver>,
}

/// How one step is sent; tests answer here instead of touching files.
pub type SendFn = Arc<dyn Fn(FixStep, String) -> BoxFuture<'static, anyhow::Result<FixAnswer>> + Send + Sync>;

/// How one song is looked up; tests answer here.
pub type LookFn = Arc<dyn Fn(String) -> BoxFuture<'static, anyhow::Result<SongLookup>> + Send + Sync>;

/// The test seams (`Send`, `Look`).
#[derive(Default, Clone)]
pub struct HealthSeams {
    pub send: Option<SendFn>,
    pub look: Option<LookFn>,
}

type Checking = Shared<BoxFuture<'static, Option<Arc<HealthSnapshot>>>>;

/// The report of a library read for one scope, kept while that read and scope partition are current.
struct Checked {
    index: Arc<LibraryAlbumIndex>,
    filter_key: (bool, Vec<(i64, String)>),
    libraries: Vec<HealthLibraryOption>,
    report: HealthReport<Row>,
    fields: Arc<ServerSongFields>,
    read_utc: DateTime<Utc>,
}

#[derive(Default)]
struct State {
    checked: HashMap<HealthScope, Checked>,
    checking: HashMap<HealthScope, Checking>,
    checking_since: Option<DateTime<Utc>>,
    // Songs fixed here: by check, each with when; and songs removed here, with when.
    settled: IndexMap<HealthCheck, HashMap<String, DateTime<Utc>>>,
    removed: HashMap<String, DateTime<Utc>>,
    run: Option<Arc<HealthRun>>,
    undo: Option<UndoOffer>,
}

/// The page's Undo the last change: who ran the fix, the steps that put it back (the last
/// first), the run's id, and which library scope it ran on.
type UndoOffer = (String, Vec<FixStep>, String, HealthScope);

/// How an undo step answers when its change was already put back another way, or its trash is
/// gone: it is skipped and the run goes on.
const NOTHING_TO_PUT_BACK: &str = "There is nothing to put back.";

/// `<config>/health-undo.json`: the page's Undo the last change, kept across a restart.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct SavedUndo {
    user: String,
    run_id: String,
    #[serde(default)]
    scope: HealthScope,
    steps: Vec<SavedStep>,
}

/// One step of a saved offer, as [`FixStep`] holds it.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct SavedStep {
    action: String,
    id: String,
    title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    with: Option<IndexMap<String, String>>,
}

/// Writes `offer` to `path` atomically, or removes `path` when there is none.
fn save_offer(path: &Path, offer: Option<&UndoOffer>) -> std::io::Result<()> {
    let Some((user, steps, run_id, scope)) = offer else {
        return match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    };
    let saved = SavedUndo {
        user: user.clone(),
        run_id: run_id.clone(),
        scope: scope.clone(),
        steps: steps
            .iter()
            .map(|step| SavedStep {
                action: step.action.clone(),
                id: step.id.clone(),
                title: step.title.clone(),
                with: step.with.clone(),
            })
            .collect(),
    };
    let text = serde_json::to_vec_pretty(&saved).map_err(std::io::Error::other)?;
    crate::services::state_file::write_atomic(path, &text)
}

/// The offer saved at `path`: None when there is no file or it holds no step, Err with why when
/// it cannot be read or parsed.
fn read_offer(path: &Path) -> Result<Option<UndoOffer>, String> {
    let text = match std::fs::read(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    let saved: SavedUndo = serde_json::from_slice(&text).map_err(|e| e.to_string())?;
    let steps: Vec<FixStep> = saved
        .steps
        .into_iter()
        .map(|step| FixStep {
            action: step.action,
            id: step.id,
            title: step.title,
            with: step.with,
        })
        .collect();
    Ok((!steps.is_empty()).then_some((saved.user, steps, saved.run_id, saved.scope)))
}

/// A save of the offer held, for tests: it tells `reached` and waits for `release`.
#[cfg(test)]
struct SaveHold {
    reached: std::sync::mpsc::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

/// Library health on the server, for the dashboard: the same checks as the Octo app over the
/// library snapshot (Navidrome's own song list, read with Octo's admin sign-in and kept a few
/// minutes), and the same fixes, run one song at a time through the same services the app's
/// libraryAction calls, as the signed-in admin. One run at a time, never tied to a request, and
/// one Navidrome scan at its end. Songs fixed here are left out of their finding until a read of
/// the library from after Navidrome's scan shows them as they are now.
pub struct LibraryHealthService {
    snapshot: Arc<LibrarySnapshot>,
    rescan: Arc<LibraryRescan>,
    /// The library action settings, read at use.
    settings: Arc<SettingsStore>,
    services: HealthServices,
    clock: Clock,
    /// How long after a fix a library read is still taken to be from before Navidrome's scan.
    settle_for: Mutex<TimeDelta>,
    seams: Mutex<HealthSeams>,
    state: Mutex<State>,
    /// Fixes asked for from a star or an action playlist, waiting for the run going now.
    pending: Mutex<Vec<PendingFix>>,
    /// Where the page's Undo the last change is kept across a restart; None keeps it in memory
    /// only.
    undo_file: Option<PathBuf>,
    /// Held by each write or removal of `undo_file`, which reads the offer only once it holds it.
    undo_file_lock: Mutex<()>,
    #[cfg(test)]
    save_hold: Mutex<Option<SaveHold>>,
}

/// One song's copies to fix, asked for from a star or an action playlist.
struct PendingFix {
    user: String,
    title: String,
    copies: Vec<String>,
    steps: Vec<FixStep>,
    policy: LibraryActionPolicy,
}

impl LibraryHealthService {
    /// Most steps one run takes.
    pub const MAX_STEPS: usize = 5000;

    /// The default settle time: ninety seconds.
    pub const SETTLE_FOR: TimeDelta = TimeDelta::seconds(90);

    pub fn new(
        snapshot: Arc<LibrarySnapshot>,
        rescan: Arc<LibraryRescan>,
        settings: Arc<SettingsStore>,
        services: HealthServices,
        clock: Clock,
    ) -> Self {
        LibraryHealthService {
            snapshot,
            rescan,
            settings,
            services,
            clock,
            settle_for: Mutex::new(Self::SETTLE_FOR),
            seams: Mutex::new(HealthSeams::default()),
            state: Mutex::new(State::default()),
            pending: Mutex::new(Vec::new()),
            undo_file: None,
            undo_file_lock: Mutex::new(()),
            #[cfg(test)]
            save_hold: Mutex::new(None),
        }
    }

    /// Keeps the page's Undo the last change in `path` across a restart, and offers what it holds
    /// now. A file that cannot be read offers nothing, warns, and is left as it is until the next
    /// change of the offer replaces it.
    pub fn with_undo_file(mut self, path: PathBuf) -> Self {
        match read_offer(&path) {
            Ok(offer) => self.state.get_mut().undo = offer,
            Err(why) => warn!(
                "Library health could not read {} ({why}), so it offers no undo until the next fix.",
                path.display()
            ),
        }
        self.undo_file = Some(path);
        self
    }

    /// Sets the test seams.
    pub fn configure(&self, change: impl FnOnce(&mut HealthSeams)) {
        change(&mut self.seams.lock());
    }

    pub fn settle_for(&self) -> TimeDelta {
        *self.settle_for.lock()
    }

    pub fn set_settle_for(&self, settle_for: TimeDelta) {
        *self.settle_for.lock() = settle_for;
    }

    /// Fixing duplicates so the best sound ends up in the copy people marked, when this server
    /// can.
    pub fn keep_marks(&self) -> Option<&Arc<KeepMarks>> {
        self.services.keep_marks.as_ref()
    }

    /// The run going now or last, for the page and the activity toasts.
    pub fn run(&self) -> Option<Arc<HealthRun>> {
        self.state.lock().run.clone()
    }

    /// When the library check now running began, or None.
    pub fn checking_since(&self) -> Option<DateTime<Utc>> {
        self.state.lock().checking_since
    }

    /// Whether the last finished run can be undone, and how many songs that touches.
    pub fn undo_count(&self) -> usize {
        self.state
            .lock()
            .undo
            .as_ref()
            .map_or(0, |(_, steps, _, _)| steps.len())
    }

    /// Which library scope the last finished undoable run acted on, if any.
    pub fn undo_scope(&self) -> Option<HealthScope> {
        self.state
            .lock()
            .undo
            .as_ref()
            .map(|(_, _, _, scope)| scope.clone())
    }

    /// Why the library could not be read, as a sentence, when the last read failed.
    pub fn failure_words(&self) -> Option<String> {
        self.snapshot.failure_words()
    }

    /// The report for the shared library, checking the library first when it changed since: `fresh`
    /// reads it again from Navidrome (the page's Check again). None when Navidrome cannot be read.
    pub async fn report(self: &Arc<Self>, fresh: bool) -> Option<HealthSnapshot> {
        self.report_for(&HealthScope::Shared, fresh).await
    }

    /// The report for `scope`, checking the library first when it changed since.
    pub async fn report_for(self: &Arc<Self>, scope: &HealthScope, fresh: bool) -> Option<HealthSnapshot> {
        if fresh {
            {
                let mut state = self.state.lock();
                if state.checking_since.is_none() {
                    state.checking_since = Some(self.clock.now());
                }
            }
            // A read from now on; the check below then finds it as the current one.
            let _done = RefreshDone(self);
            self.snapshot.refresh().await;
        }
        let checking = {
            let mut state = self.state.lock();
            match state.checking.get(scope) {
                Some(checking) => checking.clone(),
                None => {
                    let service = Arc::clone(self);
                    let target = scope.clone();
                    let task = tokio::spawn(async move { service.check(target).await });
                    let checking: Checking = task.map(Result::unwrap_or_default).boxed().shared();
                    state.checking.insert(scope.clone(), checking.clone());
                    checking
                }
            }
        };
        let found = checking.await?;
        Some(self.settled(&found))
    }

    async fn check(self: Arc<Self>, scope: HealthScope) -> Option<Arc<HealthSnapshot>> {
        tokio::task::yield_now().await;
        {
            let mut state = self.state.lock();
            if state.checking_since.is_none() {
                state.checking_since = Some(self.clock.now());
            }
        }
        let _done = CheckDone(&self, scope.clone());
        // The snapshot's `current` holds only the shared library while Family keeps members'
        // libraries apart; a member's scope must read the view that adds their own songs.
        let index = match &scope {
            HealthScope::Shared => self.snapshot.current().await?,
            HealthScope::Member(user) => {
                self.snapshot
                    .current_for(&LibraryScope::Viewer(user.clone()))
                    .await?
            }
        };
        // The selector counts every library, so the partition reads the whole last read when
        // Family made one: the shared index alone holds no member's own songs.
        let whole = self.snapshot.latest().unwrap_or_else(|| Arc::clone(&index));
        let read_utc = self.snapshot.read_at_utc().unwrap_or_else(|| self.clock.now());
        let filter_key = self.scope_filter_key();
        {
            let state = self.state.lock();
            if let Some(known) = state.checked.get(&scope)
                && Arc::ptr_eq(&known.index, &index)
                && known.filter_key == filter_key
            {
                let (songs, _) = self.partition_rows(whole.rows(), &scope);
                return Some(Arc::new(HealthSnapshot {
                    scope: scope.clone(),
                    libraries: known.libraries.clone(),
                    report: known.report.clone(),
                    songs,
                    fields: Arc::clone(&known.fields),
                    read_utc: known.read_utc,
                }));
            }
        }
        let started = Instant::now();
        let (scoped_rows, libraries) = self.partition_rows(whole.rows(), &scope);
        let rows = in_search_order(&scoped_rows);
        let checked = tokio::task::spawn_blocking(move || {
            let fields = ServerSongFields::new(rows.iter().map(|row| &**row));
            let report = health::check(&rows, &fields);
            (report, fields, rows)
        })
        .await;
        let (report, fields, rows) = match checked {
            Ok(checked) => checked,
            Err(e) => {
                warn!("Library health could not check the library: {e}");
                return None;
            }
        };
        let findings: Vec<String> = report
            .findings()
            .into_iter()
            .map(|check| format!("{} {}", check.name(), report.count(check)))
            .collect();
        info!(
            "Library health ({}) checked {} songs in {} ms: {}",
            scope.id(),
            report.checked,
            started.elapsed().as_millis(),
            findings.join(", ")
        );
        let fields = Arc::new(fields);
        self.state.lock().checked.insert(
            scope.clone(),
            Checked {
                index,
                filter_key,
                libraries: libraries.clone(),
                report: report.clone(),
                fields: Arc::clone(&fields),
                read_utc,
            },
        );
        Some(Arc::new(HealthSnapshot {
            scope,
            libraries,
            report,
            songs: rows,
            fields,
            read_utc,
        }))
    }

    fn scope_filter_key(&self) -> (bool, Vec<(i64, String)>) {
        match self.services.scope.as_ref().filter(|s| s.keeps_shared()) {
            Some(scope) => {
                let mut libs = scope.personal_libraries();
                libs.sort_by(|a, b| a.1.to_lowercase().cmp(&b.1.to_lowercase()).then(a.0.cmp(&b.0)));
                (true, libs)
            }
            None => (false, Vec::new()),
        }
    }

    /// Partitions `rows` across `Shared` and each member's personal library, returning the rows
    /// for `target` and the library selector options computed from the same snapshot.
    fn partition_rows(&self, rows: &[Row], target: &HealthScope) -> (Vec<Row>, Vec<HealthLibraryOption>) {
        let Some(scope) = self.services.scope.as_ref().filter(|s| s.keeps_shared()) else {
            let selected = if target.is_shared() {
                rows.to_vec()
            } else {
                Vec::new()
            };
            return (selected, Vec::new());
        };
        let view = scope.shared_view();
        let mut personal = scope.personal_libraries();
        personal.sort_by(|a, b| a.1.to_lowercase().cmp(&b.1.to_lowercase()).then(a.0.cmp(&b.0)));
        let mut shared_count: usize = 0;
        let mut member_counts: HashMap<String, usize> = HashMap::new();
        let mut selected: Vec<Row> = Vec::new();
        for row in rows {
            let full = row_full_path(row.library_path.as_deref(), &row.path);
            match view.owner_of_row(row.library_id, &row.id, &full) {
                None => {
                    shared_count += 1;
                    if target.is_shared() {
                        selected.push(Arc::clone(row));
                    }
                }
                Some(owner) if owner.is_empty() => {
                    // Pool or kept-aside internal file: excluded from every scope.
                }
                Some(owner) => {
                    if let Some((_, canonical)) =
                        personal.iter().find(|(_, name)| eq_ignore_case(name, &owner))
                    {
                        *member_counts.entry(canonical.clone()).or_insert(0) += 1;
                        if let HealthScope::Member(wanted) = target
                            && eq_ignore_case(canonical, wanted)
                        {
                            selected.push(Arc::clone(row));
                        }
                    }
                }
            }
        }
        let mut libraries = Vec::with_capacity(1 + personal.len());
        libraries.push(HealthLibraryOption {
            id: HealthScope::SHARED.to_string(),
            label: "Shared library".to_string(),
            songs: shared_count,
        });
        for (_, username) in personal {
            let songs = member_counts.get(&username).copied().unwrap_or(0);
            libraries.push(HealthLibraryOption {
                id: HealthScope::Member(username.clone()).id(),
                label: format!("{username}'s library"),
                songs,
            });
        }
        (selected, libraries)
    }

    /// The report with what was fixed here left out, while the library read is older than the fix.
    fn settled(&self, found: &HealthSnapshot) -> HealthSnapshot {
        let settle_for = self.settle_for();
        let mut state = self.state.lock();
        let stale = |at: &DateTime<Utc>| found.read_utc < *at + settle_for;
        state.removed.retain(|_, at| stale(at));
        for ids in state.settled.values_mut() {
            ids.retain(|_, at| stale(at));
        }
        let fields: &ServerSongFields = &found.fields;
        let removed: HashSet<String> = state.removed.keys().cloned().collect();
        let mut report = found.report.without(&removed, fields);
        for (check, ids) in &state.settled {
            let ids: HashSet<String> = ids.keys().cloned().collect();
            report = report.settled_for(*check, &ids, fields);
        }
        HealthSnapshot {
            report,
            ..found.clone()
        }
    }

    // ---- who may, and what ------------------------------------------------------------------

    /// What `policy`'s run may do from the page, the same flags the app reads. A dashboard
    /// policy is on, listed and never rehearses, so only what the server can do limits it.
    pub fn abilities(&self, policy: &LibraryActionPolicy) -> HealthAbilities {
        self.abilities_for_scope(policy, &HealthScope::Shared)
    }

    /// [`Self::abilities`] for a specific dashboard `scope`: Better quality upgrades run on the
    /// shared library only, so `upgrade` is disabled on member scopes.
    pub fn abilities_for_scope(&self, policy: &LibraryActionPolicy, scope: &HealthScope) -> HealthAbilities {
        let edits = self.services.edits.as_ref();
        let allowed = policy.listed();
        let real = policy.may_run() && !policy.rehearse();
        let upgrade_ready = self
            .services
            .upgrade_sources
            .as_ref()
            .is_some_and(|sources| sources.ready());
        let banner = Blockers {
            off: !policy.on(),
            action: None,
            not_listed: !allowed,
            rehearsal: policy.rehearse(),
        };
        let why = if !banner.is_empty() {
            Some(words::banner_text(&banner))
        } else if edits.is_none() {
            Some(if policy.from_dashboard() {
                CANNOT_CHANGE_FILES.to_string()
            } else {
                words::refusal_text(&Refusal::CannotTags, words::fix_verb(None))
            })
        } else {
            None
        };
        // A dashboard upgrade is replaced by the executor; the app path keeps its own checks.
        let executor_ready = !policy.from_dashboard() || self.services.executor.is_some();
        HealthAbilities {
            remove: real && policy.action_on(LibraryAction::Delete) && self.services.executor.is_some(),
            edit: real && edits.is_some(),
            join_albums: real && edits.is_some(),
            look_up: real && edits.is_some(),
            add_cover: real && edits.is_some_and(|edits| edits.has_cover_finder()),
            restore: real && edits.is_some(),
            upgrade: scope.is_shared()
                && real
                && policy.action_on(LibraryAction::BetterQuality)
                && upgrade_ready
                && executor_ready,
            dry_run: policy.rehearse(),
            keep_days: self
                .settings
                .current()
                .library_actions
                .effective_quarantine_retention_days(),
            why,
            enabled: policy.on(),
            allowed,
            delete_on: policy.action_on(LibraryAction::Delete),
            better_quality_on: policy.action_on(LibraryAction::BetterQuality),
            source_ready: upgrade_ready,
            upgrade_sources: self
                .services
                .upgrade_sources
                .as_ref()
                .map(|sources| sources.name())
                .unwrap_or_default(),
        }
    }

    /// Why `policy`'s run may not change files, or None when it may.
    pub fn refusal(&self, policy: &LibraryActionPolicy) -> Option<String> {
        match &self.services.edits {
            None => Some("This server cannot change library files.".to_string()),
            Some(edits) => edits.refusal(policy, true),
        }
    }

    /// Why these steps are not ones the page may send, or None.
    pub fn invalid(steps: &[FixStep]) -> Option<String> {
        if steps.is_empty() {
            return Some("Nothing to do.".to_string());
        }
        if steps.len() > Self::MAX_STEPS {
            return Some(format!(
                "At most {} changes at a time.",
                words::n0(Self::MAX_STEPS as i64)
            ));
        }
        for step in steps {
            if step.id.trim().is_empty() {
                return Some("A change names no song.".to_string());
            }
            if !actions::ALL.contains(&step.action.as_str()) {
                return Some(format!("Unknown change \"{}\".", step.action));
            }
            if step.action == actions::RETAG {
                let mut params = step.params();
                params.shift_remove(actions::FILE_STAMP);
                if params.is_empty() {
                    return Some(format!("No tags to write for {}.", step.title));
                }
                if let Some(unknown) = params
                    .keys()
                    .find(|key| song_tag_fields::canonical(key).is_none())
                {
                    return Some(format!("Unknown tag \"{unknown}\"."));
                }
                let changes: IndexMap<String, Option<String>> = params
                    .iter()
                    .filter_map(|(key, value)| {
                        song_tag_fields::canonical(key).map(|tag| (tag.to_string(), Some(value.clone())))
                    })
                    .collect();
                if let Some(bad) = tag_edits::invalid(&changes) {
                    return Some(bad);
                }
            }
            if step.action == actions::MOVE_SOUND {
                let from = step.param("from").map(str::trim).unwrap_or("");
                if from.is_empty() || from == step.id.trim() {
                    return Some(format!("No copy to move the sound from for {}.", step.title));
                }
                let params = step.params();
                if let Some(unknown) = keep_marks::unknown_tag(&params) {
                    return Some(format!("Unknown tag \"{unknown}\"."));
                }
                let changes: IndexMap<String, Option<String>> = params
                    .iter()
                    .filter_map(|(key, value)| {
                        song_tag_fields::canonical(key).map(|tag| (tag.to_string(), Some(value.clone())))
                    })
                    .collect();
                // A move with no tags to write besides is a move all the same.
                if !changes.is_empty()
                    && let Some(bad) = tag_edits::invalid(&changes)
                {
                    return Some(bad);
                }
            }
            if step.action == actions::JOIN_ALBUM
                && step.param("like").is_none_or(|like| like.trim().is_empty())
            {
                return Some(format!("No album to join for {}.", step.title));
            }
        }
        None
    }

    // ---- runs ---------------------------------------------------------------------------------

    /// Starts a run of fix steps as `user`; the run going now, when one is.
    pub fn start_fix(
        self: &Arc<Self>,
        label: &str,
        check: Option<HealthCheck>,
        steps: Vec<FixStep>,
        user: &str,
        policy: LibraryActionPolicy,
    ) -> Option<Arc<HealthRun>> {
        self.start_fix_in(label, check, steps, user, policy, HealthScope::Shared)
    }

    /// Starts a run of fix steps as `user` in `scope`; the run going now, when one is.
    pub fn start_fix_in(
        self: &Arc<Self>,
        label: &str,
        check: Option<HealthCheck>,
        steps: Vec<FixStep>,
        user: &str,
        policy: LibraryActionPolicy,
        scope: HealthScope,
    ) -> Option<Arc<HealthRun>> {
        self.start_fix_as(label, check, steps, user, None, policy, scope)
    }

    /// `undo_of`: for an undo run, the id of the run whose offer it puts back.
    #[allow(clippy::too_many_arguments)]
    fn start_fix_as(
        self: &Arc<Self>,
        label: &str,
        check: Option<HealthCheck>,
        steps: Vec<FixStep>,
        user: &str,
        undo_of: Option<String>,
        policy: LibraryActionPolicy,
        scope: HealthScope,
    ) -> Option<Arc<HealthRun>> {
        let is_undo = undo_of.is_some();
        let run = {
            let mut state = self.state.lock();
            if let Some(busy) = state.run.as_ref().filter(|run| run.is_running()) {
                return Some(Arc::clone(busy));
            }
            let kind = if is_undo { "undo" } else { "fix" };
            let run = Arc::new(HealthRun::new(
                kind,
                label.to_string(),
                check,
                scope,
                user,
                steps.len(),
                self.clock.now(),
                Some(policy.clone()),
            ));
            state.run = Some(Arc::clone(&run));
            if is_undo {
                state.undo = None;
            }
            run
        };
        info!(
            "{user} started Library health \"{label}\" from the dashboard: {} change(s)",
            steps.len()
        );
        let service = Arc::clone(self);
        tokio::spawn(async move {
            // The saved offer goes before any step runs, so a restart during this run never
            // offers an undo of a library the run has changed since. Memory keeps a fix run's
            // older offer while it runs, and the run's end saves what memory holds then.
            service.remove_saved_undo().await;
            let job = tokio::spawn({
                let service = Arc::clone(&service);
                let run = Arc::clone(&run);
                async move { service.fix(run, steps, check, undo_of, policy).await }
            });
            if let Err(e) = job.await {
                error!("Library health run \"{}\" failed: {e}", run.label);
                // The run ended before its own save: the file goes back to what memory holds,
                // while the run still reads as running, so no later run's start can race it.
                service.save_undo().await;
                let _state = service.state.lock();
                let mut progress = run.progress.lock();
                progress.outcome = Some(FixOutcome {
                    stopped: true,
                    ..FixOutcome::default()
                });
                progress.state = "failed".to_string();
                progress.error = Some(e.to_string());
                progress.finished_utc = Some(service.clock.now());
            }
        });
        None
    }

    /// Starts a lookup of these songs, one after another (each a fingerprint and a catalog search,
    /// a few seconds apiece); the run going now, when one is.
    pub fn start_lookup(
        self: &Arc<Self>,
        songs: Vec<(String, String)>,
        check: Option<HealthCheck>,
        user: &str,
    ) -> Option<Arc<HealthRun>> {
        self.start_lookup_in(songs, check, user, HealthScope::Shared)
    }

    /// Starts a lookup of these songs in `scope`; the run going now, when one is.
    pub fn start_lookup_in(
        self: &Arc<Self>,
        songs: Vec<(String, String)>,
        check: Option<HealthCheck>,
        user: &str,
        scope: HealthScope,
    ) -> Option<Arc<HealthRun>> {
        let run = {
            let mut state = self.state.lock();
            if let Some(busy) = state.run.as_ref().filter(|run| run.is_running()) {
                return Some(Arc::clone(busy));
            }
            let label = if songs.len() == 1 {
                words::LOOK_UP_TAGS.to_string()
            } else {
                format!("Looking up {}", count_text(songs.len(), "song", "songs"))
            };
            let run = Arc::new(HealthRun::new(
                "lookup",
                label,
                check,
                scope,
                user,
                songs.len(),
                self.clock.now(),
                None,
            ));
            state.run = Some(Arc::clone(&run));
            run
        };
        let service = Arc::clone(self);
        tokio::spawn(async move {
            let job = tokio::spawn({
                let service = Arc::clone(&service);
                let run = Arc::clone(&run);
                async move { service.lookup(run, songs).await }
            });
            if let Err(e) = job.await {
                error!("Library health lookup failed: {e}");
                let _state = service.state.lock();
                let mut progress = run.progress.lock();
                progress.state = "failed".to_string();
                progress.error = Some(e.to_string());
                progress.finished_utc = Some(service.clock.now());
            }
        });
        None
    }

    /// Puts back everything the last finished run did. None when it started; else why not.
    pub fn start_undo(self: &Arc<Self>, user: &str, policy: LibraryActionPolicy) -> Option<String> {
        let (undo, run_id, scope) = {
            let state = self.state.lock();
            if state.run.as_ref().is_some_and(|run| run.is_running()) {
                return Some("A fix is still running. Undo once it is done.".to_string());
            }
            let Some((_, steps, run_id, scope)) = &state.undo else {
                return Some("There is nothing to undo.".to_string());
            };
            (steps.clone(), run_id.clone(), scope.clone())
        };
        self.start_fix_as(
            "Undoing the last change",
            None,
            undo,
            user,
            Some(run_id),
            policy,
            scope,
        )
        .map(|_| "A fix is still running.".to_string())
    }

    /// Whether a step of an undo run still has something to put back: the steps of an offer are
    /// what to try, never proof, since a change can be put back another way (the Trash page, an
    /// app) or its trash swept. A Restore needs its song in the trash, a Move back its move, an
    /// Undo the run's own edit as the song's newest one not undone. A Remove runs as it is and
    /// answers for itself, and so does a step whose service this server lacks.
    async fn still_to_undo(&self, step: &FixStep, run_id: &str) -> bool {
        match step.action.as_str() {
            actions::RESTORE => match &self.services.edits {
                Some(edits) => edits.in_trash(&step.id).await,
                None => true,
            },
            actions::MOVE_BACK => match &self.services.keep_marks {
                Some(keep) => keep.has_move(&step.id).await,
                None => true,
            },
            actions::UNDO => self
                .services
                .edits
                .as_ref()
                .is_none_or(|edits| edits.has_undo(&step.id, run_id)),
            _ => true,
        }
    }

    /// Writes the offer as memory holds it now into the undo file, or removes the file when there
    /// is none. Each save reads the offer only once it holds the file's lock, so the file ends on
    /// the newest offer whatever order two saves run in. A failed write only warns: the offer
    /// stays in memory.
    async fn save_undo(self: &Arc<Self>) {
        self.write_undo_file(true).await;
    }

    /// Removes the undo file, whatever memory holds.
    async fn remove_saved_undo(self: &Arc<Self>) {
        self.write_undo_file(false).await;
    }

    async fn write_undo_file(self: &Arc<Self>, keep_offer: bool) {
        let Some(path) = self.undo_file.clone() else {
            return;
        };
        let service = Arc::clone(self);
        let written = tokio::task::spawn_blocking(move || {
            let _file = service.undo_file_lock.lock();
            let offer = if keep_offer {
                service.state.lock().undo.clone()
            } else {
                None
            };
            #[cfg(test)]
            service.hold_save();
            save_offer(&path, offer.as_ref())
        })
        .await;
        let failed = match written {
            Ok(result) => result.err().map(|e| e.to_string()),
            Err(e) => Some(e.to_string()),
        };
        if let Some(why) = failed {
            warn!("Library health could not save its undo of the last change ({why}).");
        }
    }

    /// Holds the next save of the offer once it has read it: answers the receiver that hears it
    /// is held, and the sender that lets it go on.
    #[cfg(test)]
    fn hold_next_save(&self) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (reached, heard) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        *self.save_hold.lock() = Some(SaveHold {
            reached,
            release: released,
        });
        (heard, release)
    }

    #[cfg(test)]
    fn hold_save(&self) {
        let hold = self.save_hold.lock().take();
        if let Some(hold) = hold {
            let _ = hold.reached.send(());
            let _ = hold.release.recv_timeout(std::time::Duration::from_secs(60));
        }
    }

    /// Ends the run going now after the song it is on.
    pub fn stop(&self) -> bool {
        let state = self.state.lock();
        match state.run.as_ref().filter(|run| run.is_running()) {
            Some(run) => {
                run.stop_asked.store(true, Ordering::SeqCst);
                true
            }
            None => false,
        }
    }

    async fn fix(
        self: Arc<Self>,
        run: Arc<HealthRun>,
        steps: Vec<FixStep>,
        check: Option<HealthCheck>,
        undo_of: Option<String>,
        policy: LibraryActionPolicy,
    ) {
        let mut sorted = RunSorted::default();
        let mut stopped = false;
        if let Some(keep) = &self.services.keep_marks {
            keep.begin_run();
        }
        {
            let _hold = self.rescan.hold();
            for step in steps {
                if run.stop_asked() {
                    stopped = true;
                    break;
                }
                run.step(Some(step.title.clone()));
                let stale = match undo_of.as_deref() {
                    Some(run_id) => !self.still_to_undo(&step, run_id).await,
                    None => false,
                };
                let answer = if stale {
                    FixAnswer {
                        unchanged: true,
                        ..FixAnswer::new("skipped", Some(NOTHING_TO_PUT_BACK))
                    }
                } else {
                    match self.send(&step, &run.user, &run.id, &policy).await {
                        Ok(answer) => answer,
                        Err(e) => FixAnswer::new("failed", Some(&e.to_string())),
                    }
                };
                sorted.sort(step, &answer);
                run.one_done();
            }
        }
        let mut notes = self
            .finish_moves(&run, &mut sorted.done, &mut sorted.failed)
            .await;
        if sorted.kept_rated > 0 {
            notes.insert(
                0,
                format!(
                    "Kept {} someone starred or rated since the preview, or whose marks could not be read.",
                    words::count_text(sorted.kept_rated, "copy", "copies")
                ),
            );
        }
        let any_done = !sorted.done.is_empty();
        // Songs a join gave the album's tags and that still show apart: not settled out of the report.
        let still_apart = std::mem::take(&mut sorted.still_apart);
        let outcome = sorted.outcome(stopped, notes);
        let now = self.clock.now();
        {
            let mut state = self.state.lock();
            for id in outcome.removed() {
                state.removed.insert(id, now);
            }
            for step in outcome.done.iter().filter(|step| step.action == actions::RESTORE) {
                state.removed.remove(&step.id);
            }
            // The copy whose sound moved is gone from the library; put back, it is there again.
            for step in &outcome.done {
                let Some(from) = step.param("from").filter(|from| !from.is_empty()) else {
                    continue;
                };
                if step.action == actions::MOVE_SOUND {
                    state.removed.insert(from.to_string(), now);
                } else if step.action == actions::MOVE_BACK {
                    state.removed.remove(from);
                }
            }
            if let Some(check) = check {
                let ids = state.settled.entry(check).or_default();
                for step in outcome.done.iter().filter(|step| {
                    [actions::RETAG, actions::JOIN_ALBUM, actions::COVER].contains(&step.action.as_str())
                        && !still_apart.contains(&step.id)
                }) {
                    ids.insert(step.id.clone(), now);
                }
            }
            // An undo puts songs back as they were, so they belong in their findings again.
            if run.kind == "undo" {
                for ids in state.settled.values_mut() {
                    for step in outcome.done.iter().filter(|step| step.action == actions::UNDO) {
                        ids.remove(&step.id);
                    }
                }
            }
            let undo = outcome.undo_steps();
            if run.kind != "undo" && !undo.is_empty() {
                state.undo = Some((run.user.clone(), undo, run.id.clone(), run.scope.clone()));
            }
        }
        // The saved offer ends on what memory holds (this run's, or the older one when it had
        // nothing to undo) while the run still reads as running, so no later run's start can
        // remove the file before this save lands.
        self.save_undo().await;
        {
            let _state = self.state.lock();
            let mut progress = run.progress.lock();
            progress.outcome = Some(outcome.clone());
            progress.state = if stopped { "stopped" } else { "done" }.to_string();
            progress.finished_utc = Some(now);
            progress.current = None;
        }
        info!(
            "{} ran Library health \"{}\": {}",
            run.user,
            run.label,
            outcome.summary()
        );
        if any_done {
            self.schedule_read(run.scope.clone());
        }
        self.start_pending();
    }

    /// The end of a run: each move of sound between copies is checked until Navidrome keeps the
    /// song as the same one, and one it does not keep was put back, so it counts as failed. Songs
    /// put back get their playlist places back. Answers what is worth saying, the marks carried
    /// over included.
    async fn finish_moves(
        &self,
        run: &HealthRun,
        done: &mut Vec<FixStep>,
        failed: &mut Vec<(FixStep, String)>,
    ) -> Vec<String> {
        let Some(keep) = &self.services.keep_marks else {
            return Vec::new();
        };
        let ids = |action: &str| -> Vec<String> {
            done.iter()
                .filter(|step| step.action == action)
                .map(|step| step.id.clone())
                .collect()
        };
        let (moved, back) = (ids(actions::MOVE_SOUND), ids(actions::MOVE_BACK));
        if !moved.is_empty() || !back.is_empty() {
            run.step(Some(keep_marks::CHECKING.to_string()));
        }
        // Also waits for the playlist places of copies put back, and says what the carries left.
        let (put_back, notes) = keep.finish_run(&moved).await;
        for (id, why) in put_back {
            if let Some(at) = done
                .iter()
                .position(|step| step.action == actions::MOVE_SOUND && step.id == id)
            {
                failed.push((done.remove(at), why));
            }
        }
        notes
    }

    // ---- fixes asked for from any app ---------------------------------------------------------

    /// Fixes every copy of the song `song_id` is one of, as `user` asked from a star or an action
    /// playlist: the same plan Fix these copies makes, keeping every rated copy while Keep every
    /// rated copy is on, run as a fix of its own once no other run is going. `credential` is the
    /// sign-in of a star rating that asked; that rating is taken off first, so it never counts as
    /// a mark that keeps the copy.
    pub async fn fix_copies_of(
        self: &Arc<Self>,
        song_id: &str,
        user: &str,
        credential: Option<&SubsonicCredential>,
        policy: &LibraryActionPolicy,
    ) -> DuplicateFixAnswer {
        let waiting = self
            .pending
            .lock()
            .iter()
            .any(|fix| fix.copies.iter().any(|copy| copy == song_id));
        if waiting {
            return DuplicateFixAnswer::said(
                LibraryActionState::Applied,
                "The copies of this song are waiting to be fixed already.",
            );
        }
        let keep = self.services.keep_marks.clone();
        if let (Some(credential), Some(keep)) = (credential, &keep) {
            keep.clear_rating_as(credential, song_id).await;
        }
        let Some(found) = self.report(false).await else {
            return DuplicateFixAnswer::said(
                LibraryActionState::Failed,
                self.failure_words()
                    .unwrap_or_else(|| "Octo could not read your library from Navidrome.".to_string()),
            );
        };
        let Some(set) = found
            .report
            .duplicates
            .iter()
            .find(|set| set.copies.iter().any(|copy| copy.id == song_id))
        else {
            return DuplicateFixAnswer::said(
                LibraryActionState::Skipped,
                "Octo does not see another copy of this song.",
            );
        };
        let can = self.abilities(policy);
        if !can.remove {
            return DuplicateFixAnswer::said(
                LibraryActionState::Skipped,
                can.why.unwrap_or_else(|| {
                    "Removing songs is off: turn on the Delete action under Library actions.".to_string()
                }),
            );
        }
        let keep_rated = self.settings.current().library_actions.keep_rated_copies;
        let keeper = keep.filter(|_| can.edit);
        let (uses, marks) = match &keeper {
            Some(keep) => (
                keep.playlist_uses().await.unwrap_or_default(),
                Some(keep.read_set(set).await),
            ),
            None => (keep_marks::PlaylistUses::default(), None),
        };
        // Without a way to read who starred or rated each copy, none can be promised to stay.
        if keep_rated && marks.is_none() {
            return DuplicateFixAnswer::said(
                LibraryActionState::Skipped,
                "This server cannot read who starred or rated each copy.",
            );
        }
        let copies: Vec<String> = set.copies.iter().map(|copy| copy.id.clone()).collect();
        let title = set.best().title.clone();
        let planned = {
            let fields: &dyn IHealthFields<Row> = &*found.fields;
            keep_marks::plan_with_marks(set, fields, marks.as_ref(), &uses, keep_rated, None).map(|fix| {
                let mut steps = fixes::duplicate_steps(&fix, fields, None);
                if keep_rated {
                    fixes::only_unrated(&mut steps);
                }
                (steps, fix.remove.len() + usize::from(fix.audio.is_some()))
            })
        };
        let Some((steps, gone)) = planned else {
            return DuplicateFixAnswer {
                state: LibraryActionState::Applied,
                detail: words::ALL_RATED.to_string(),
                copies,
                all_kept: true,
            };
        };
        info!(
            "{user} asked from an app to fix the {} copies of {title}: {gone} to go",
            copies.len()
        );
        self.pending.lock().push(PendingFix {
            user: user.to_string(),
            title: title.clone(),
            copies: copies.clone(),
            steps,
            policy: policy.clone(),
        });
        self.start_pending();
        DuplicateFixAnswer {
            state: LibraryActionState::Applied,
            detail: format!(
                "Fixing the copies of {title}: {} to the trash.",
                count_text(gone, "copy goes", "copies go")
            ),
            copies,
            all_kept: false,
        }
    }

    /// Starts the fixes asked for from apps, one person's at a time, once no run is going.
    fn start_pending(self: &Arc<Self>) {
        if self.run().is_some_and(|run| run.is_running()) {
            return;
        }
        let taken: Vec<PendingFix> = {
            let mut pending = self.pending.lock();
            let Some(user) = pending.first().map(|fix| fix.user.clone()) else {
                return;
            };
            let mut taken: Vec<PendingFix> = Vec::new();
            let mut steps = 0;
            let mut index = 0;
            while index < pending.len() {
                let fits = taken.is_empty() || steps + pending[index].steps.len() <= Self::MAX_STEPS;
                if eq_ignore_case(&pending[index].user, &user) && fits {
                    steps += pending[index].steps.len();
                    taken.push(pending.remove(index));
                } else {
                    index += 1;
                }
            }
            taken
        };
        let user = taken[0].user.clone();
        let policy = taken[0].policy.clone();
        let label = match taken.as_slice() {
            [one] => format!("Fixing the copies of {}", one.title),
            many => format!(
                "Fixing the copies of {} asked for from apps",
                count_text(many.len(), "song", "songs")
            ),
        };
        let steps: Vec<FixStep> = taken.iter().flat_map(|fix| fix.steps.clone()).collect();
        if self
            .start_fix(&label, Some(HealthCheck::Duplicates), steps, &user, policy)
            .is_some()
        {
            // Another run started first: these wait for its end.
            let mut pending = self.pending.lock();
            for (at, fix) in taken.into_iter().enumerate() {
                pending.insert(at, fix);
            }
        }
    }

    async fn lookup(self: Arc<Self>, run: Arc<HealthRun>, songs: Vec<(String, String)>) {
        let look = self.seams.lock().look.clone();
        let edits = self.services.edits.clone();
        for (id, title) in songs {
            if run.stop_asked() {
                break;
            }
            run.step(Some(title.clone()));
            let looked = match (&look, &edits) {
                (Some(look), _) => look(id.clone()).await,
                (None, Some(edits)) => Ok(edits.lookup(&id).await),
                (None, None) => Err(anyhow::anyhow!("This server cannot change library files.")),
            };
            let lookup = looked.unwrap_or_else(|e| SongLookup::said("failed", e.to_string()));
            let found = lookup.state == "found";
            let entry = HealthLookup {
                id,
                state: lookup.state.clone(),
                detail: if found {
                    None
                } else {
                    Some(
                        lookup
                            .detail
                            .clone()
                            .filter(|detail| !detail.is_empty())
                            .unwrap_or_else(|| format!("Nothing was found for {title}.")),
                    )
                },
                origin: found.then(|| fixes::origin(&lookup)),
                changes: if found {
                    fixes::changes(&lookup)
                } else {
                    Vec::new()
                },
                title,
            };
            run.lookups.lock().push(entry);
            run.one_done();
        }
        let _state = self.state.lock();
        let mut progress = run.progress.lock();
        progress.state = if run.stop_asked() && progress.done < run.total {
            "stopped"
        } else {
            "done"
        }
        .to_string();
        progress.finished_utc = Some(self.clock.now());
        progress.current = None;
    }

    /// One step: the test seam when set, else the same service the app's libraryAction uses.
    async fn send(
        &self,
        step: &FixStep,
        user: &str,
        run_id: &str,
        policy: &LibraryActionPolicy,
    ) -> anyhow::Result<FixAnswer> {
        let seam = self.seams.lock().send.clone();
        match seam {
            Some(send) => send(step.clone(), user.to_string()).await,
            None => self.send_in_run(step, user, Some(run_id), policy).await,
        }
    }

    /// One step, through the same service the app's libraryAction uses.
    pub async fn send_through_services(
        &self,
        step: &FixStep,
        user: &str,
        policy: &LibraryActionPolicy,
    ) -> anyhow::Result<FixAnswer> {
        self.send_in_run(step, user, None, policy).await
    }

    /// [`Self::send_through_services`], for a step of the run `run_id`: its tag edits carry the
    /// run's id, so the run's Undo the last change undoes only the run's own edits.
    async fn send_in_run(
        &self,
        step: &FixStep,
        user: &str,
        run_id: Option<&str>,
        policy: &LibraryActionPolicy,
    ) -> anyhow::Result<FixAnswer> {
        if step.action == actions::MOVE_SOUND || step.action == actions::MOVE_BACK {
            let Some(keep) = &self.services.keep_marks else {
                return Ok(FixAnswer::new(
                    "skipped",
                    Some("This server cannot move songs between copies."),
                ));
            };
            return Ok(if step.action == actions::MOVE_SOUND {
                keep.move_sound(
                    &step.id,
                    step.param("from").unwrap_or(""),
                    user,
                    &step.params(),
                    policy,
                )
                .await
            } else {
                keep.move_back(&step.id, user, policy).await
            });
        }
        if step.action == actions::REMOVE {
            let Some(executor) = &self.services.executor else {
                return Ok(FixAnswer::new("skipped", Some("Library actions are off.")));
            };
            let copy = matches!(step.param("copy"), Some("true" | "1"));
            // A copy removed for another names the copy that stays, which takes its marks.
            let into = step
                .param(keep_marks::INTO)
                .map(str::trim)
                .filter(|into| !into.is_empty() && *into != step.id);
            let only_unrated = keep_marks::flag(step.param(keep_marks::UNRATED_ONLY));
            let keep = self.services.keep_marks.as_ref();
            let marks = match keep {
                Some(keep) if into.is_some() || only_unrated => Some(keep.marks(&step.id).await),
                _ => None,
            };
            if only_unrated && let Some(why) = marks.as_deref().and_then(keep_marks::kept_because) {
                return Ok(FixAnswer::new("skipped", Some(why)));
            }
            let mut request =
                LibraryActionRequest::new(LibraryAction::Delete, step.id.clone(), user, policy.clone())
                    .with_by_person(true);
            request.only_a_copy = copy;
            let outcome = executor.apply(request).await?;
            // The executor never asks for a scan itself; the run's one scan covers it.
            if outcome.state == LibraryActionState::Applied {
                self.rescan.soon();
                if let (Some(keep), Some(into), Some(marks)) = (keep, into, marks.as_deref()) {
                    // The carry's undo goes in the removed copy's trash note.
                    keep.carry(
                        &step.id,
                        &step.title,
                        into,
                        marks,
                        outcome.quarantine_path.as_deref(),
                        policy,
                    )
                    .await;
                }
            }
            let state = action_state_name(outcome.state);
            return Ok(FixAnswer::new(state, outcome.detail.as_deref()));
        }
        let Some(edits) = &self.services.edits else {
            return Ok(FixAnswer::new(
                "skipped",
                Some("This server cannot change library files."),
            ));
        };
        let result: LibraryEditOutcome = match step.action.as_str() {
            actions::RETAG => {
                let mut params = step.params();
                let expected_stamp = params
                    .shift_remove(actions::FILE_STAMP)
                    .filter(|stamp| !stamp.trim().is_empty());
                let changes: IndexMap<String, Option<String>> = params
                    .into_iter()
                    .map(|(key, value)| {
                        let tag = song_tag_fields::canonical(&key).map_or(key, str::to_string);
                        (tag, Some(value))
                    })
                    .collect();
                match run_id {
                    Some(run_id) => {
                        edits
                            .retag_in_run(&step.id, user, changes, expected_stamp.as_deref(), run_id, policy)
                            .await
                    }
                    None => {
                        edits
                            .retag_unchanged(&step.id, user, changes, expected_stamp.as_deref(), policy)
                            .await
                    }
                }
            }
            actions::JOIN_ALBUM => {
                // The page reads what a join says of the albums, so it asks for the join by tags.
                let like = step.param("like").unwrap_or("");
                match run_id {
                    Some(run_id) => {
                        edits
                            .join_album_in_run(&step.id, like, user, true, run_id, policy)
                            .await
                    }
                    None => edits.join_album(&step.id, like, user, true, policy).await,
                }
            }
            actions::COVER => match run_id {
                Some(run_id) => edits.add_cover_in_run(&step.id, user, run_id, policy).await,
                None => edits.add_cover(&step.id, user, false, policy).await,
            },
            actions::UNDO => edits.undo(&step.id, user, policy).await,
            // A copy back again takes off the copy that stayed what its removal put there: the
            // restore hands the removed copy's trash note to keep-marks, from every route.
            actions::RESTORE => edits.restore(&step.id, user, policy).await,
            other => LibraryEditOutcome::new("failed", format!("Unknown change \"{other}\".")),
        };
        Ok(FixAnswer {
            state: result.state,
            detail: result.detail,
            unchanged: result.unchanged,
            merges: result.merges,
            merge_reason: result.merge_reason,
        })
    }

    /// The split albums of the last finished check whose songs are in two or more Navidrome
    /// libraries, so they cannot become one album there: each with every song's id. Songs fixed
    /// here since are left out, as the page leaves them out. Never starts a check or waits for one;
    /// None until one has finished. At most [`MAX_SPLIT_NOTES`].
    pub fn split_notes(&self) -> Option<Vec<SplitNote>> {
        let found = {
            let state = self.state.lock();
            let known = state.checked.get(&HealthScope::Shared)?;
            HealthSnapshot {
                scope: HealthScope::Shared,
                libraries: known.libraries.clone(),
                report: HealthReport {
                    checked: known.report.checked,
                    duplicates: Vec::new(),
                    split_albums: known.report.split_albums.clone(),
                    no_length: Vec::new(),
                    missing: Default::default(),
                },
                songs: Vec::new(),
                fields: Arc::clone(&known.fields),
                read_utc: known.read_utc,
            }
        };
        let settled = self.settled(&found);
        Some(
            settled
                .report
                .split_albums
                .iter()
                .filter(|album| cross_library(album))
                .take(MAX_SPLIT_NOTES)
                .map(|album| SplitNote {
                    songs: album
                        .parts
                        .iter()
                        .flat_map(|part| part.songs.iter().map(|song| song.id.clone()))
                        .collect(),
                    reason: SPLIT_NOTE_CROSS_LIBRARY.to_string(),
                })
                .collect(),
        )
    }

    /// A read of the library a little after Navidrome's scan, so the page catches up by itself.
    fn schedule_read(self: &Arc<Self>, scope: HealthScope) {
        let service = Arc::clone(self);
        let wait = self.settle_for().to_std().unwrap_or_default();
        tokio::spawn(async move {
            tokio::time::sleep(wait).await;
            if service.report_for(&scope, true).await.is_none() {
                debug!("Library health re-read failed: the library could not be read");
            }
        });
    }
}

/// Library health's duplicate fix, for the Fix duplicates action of the stars and action
/// playlists.
pub struct HealthDuplicateFixer(Weak<LibraryHealthService>);

impl HealthDuplicateFixer {
    pub fn new(health: &Arc<LibraryHealthService>) -> Self {
        HealthDuplicateFixer(Arc::downgrade(health))
    }
}

impl DuplicateFixer for HealthDuplicateFixer {
    fn fix_copies_of<'a>(
        &'a self,
        navidrome_id: &'a str,
        user: &'a str,
        credential: Option<&'a SubsonicCredential>,
        policy: &'a LibraryActionPolicy,
    ) -> BoxFuture<'a, DuplicateFixAnswer> {
        Box::pin(async move {
            match self.0.upgrade() {
                Some(health) => health.fix_copies_of(navidrome_id, user, credential, policy).await,
                None => DuplicateFixAnswer::said(
                    LibraryActionState::Skipped,
                    "This server cannot fix duplicates.",
                ),
            }
        })
    }
}

/// The songs in the order the apps read them (Navidrome's search3 lists them as they were added),
/// so where a finding names one song of several, like the song that ties a split album's parts
/// together, it names the same one the apps do.
pub fn in_search_order(rows: &[Row]) -> Vec<Row> {
    let mut rows = rows.to_vec();
    // By when each was added: stable, unknown last.
    rows.sort_by_key(|row| (row.added_utc.is_none(), row.added_utc));
    rows
}

/// After a Check again, however it ends: clears when the check began, unless another is running.
struct RefreshDone<'a>(&'a LibraryHealthService);

impl Drop for RefreshDone<'_> {
    fn drop(&mut self) {
        let mut state = self.0.state.lock();
        if state.checking.is_empty() {
            state.checking_since = None;
        }
    }
}

/// Clears one scope's in-flight check future when it ends, and `checking_since` when none remain.
struct CheckDone<'a>(&'a LibraryHealthService, HealthScope);

impl Drop for CheckDone<'_> {
    fn drop(&mut self) {
        let mut state = self.0.state.lock();
        state.checking.remove(&self.1);
        if state.checking.is_empty() {
            state.checking_since = None;
        }
    }
}

#[cfg(test)]
impl LibraryHealthService {
    /// The policy a music app's request for `user` has, over the settings as they are now.
    pub(crate) fn app_policy(&self, user: &str) -> LibraryActionPolicy {
        LibraryActionPolicy::for_run(
            &crate::services::library::library_action_policy::RunCaller::App {
                user: Some(user.to_string()),
            },
            &self.settings.current().library_actions,
        )
    }

    pub(crate) fn app_abilities(&self, user: &str) -> HealthAbilities {
        self.abilities(&self.app_policy(user))
    }

    pub(crate) fn app_start_fix(
        self: &Arc<Self>,
        label: &str,
        check: Option<HealthCheck>,
        steps: Vec<FixStep>,
        user: &str,
    ) -> Option<Arc<HealthRun>> {
        self.start_fix(label, check, steps, user, self.app_policy(user))
    }

    pub(crate) fn app_start_undo(self: &Arc<Self>, user: &str) -> Option<String> {
        self.start_undo(user, self.app_policy(user))
    }
}

/// Maps a library action outcome state to the Health fix state string.
pub(crate) fn action_state_name(state: LibraryActionState) -> &'static str {
    match state {
        LibraryActionState::Applied => "applied",
        LibraryActionState::Rehearsed => "rehearsed",
        LibraryActionState::Skipped => "skipped",
        LibraryActionState::Unresolved => "unresolved",
        LibraryActionState::FolderUnavailable => "folderunavailable",
        LibraryActionState::Pending => "pending",
        LibraryActionState::Failed | LibraryActionState::Restored => "failed",
    }
}

#[cfg(test)]
#[path = "library_health_server_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "library_health_split_notes_tests.rs"]
mod split_notes_tests;

#[cfg(test)]
#[path = "library_health_undo_file_tests.rs"]
mod undo_file_tests;
