//! The running server's side of Needs attention: what a snapshot reads and the door each fix
//! goes through.

use std::collections::BTreeSet;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;

use chrono::Utc;
use futures::FutureExt;
use futures::future::BoxFuture;
use octo_library::LibPath;
use tokio_util::sync::CancellationToken;

use super::host::{
    AppTrashRow, AttentionHost, Caller, ChangedFile, Done, Effect, HealthFindings, InterruptedRun,
    LibraryRead, PoolTrashRow, RunTrashRow, Sources, SplitRow, SweepSong, TrashList, UpgradeRow,
};
use super::{CopyRow, Dismissal, Refusal, plural, sql, words};
use crate::app::AppState;
use crate::services::health::health_fixes;
use crate::services::health::library_health_service::{HealthSnapshot, Row, cross_library};
use crate::services::library::library_action_policy::{LibraryActionPolicy, RunCaller};
use crate::services::library::library_identity_sweep::{TagFinding, VersionRow};
use crate::services::library::{TrashedSong, UpgradeAsk, UpgradeJob, UpgradeStates};
use crate::services::manage::app_trash::AppTrashed;
use crate::services::manage::errors::ManageError;
use crate::services::manage::service::{FileSummary, ManageService, RunSummary};

/// Run trash rows read per call, and the most one list holds.
const TRASH_PAGE: usize = 500;
const TRASH_MAX: usize = 100_000;
/// What a "Get a better copy" from this list is recorded as, like the dashboard's own asks.
const UPGRADE_ORIGIN: &str = "page";

pub struct AppHost {
    state: AppState,
}

impl AppHost {
    pub fn new(state: AppState) -> AppHost {
        AppHost { state }
    }

    fn manage(&self) -> Result<&Arc<ManageService>, Refusal> {
        self.state.manage.as_ref().ok_or_else(Refusal::not_ready)
    }

    async fn sweep_songs(&self) -> (Vec<SweepSong>, Vec<SweepSong>) {
        let sweep = Arc::clone(&self.state.library_identity_sweep);
        let read = tokio::task::spawn_blocking(move || {
            let tags = sweep.listed().iter().map(tag_song).collect::<Vec<_>>();
            let versions = sweep.version_findings().iter().map(version_song).collect();
            (tags, versions)
        })
        .await;
        read.unwrap_or_else(|error| {
            tracing::warn!("Needs attention could not read the identity sweep: {error}");
            (Vec::new(), Vec::new())
        })
    }

    async fn library_findings(&self, ids: Vec<String>) -> LibraryRead {
        let Some(store) = self.state.own_library.live_store() else {
            return LibraryRead::NotOpen;
        };
        library_read(store.read(move |conn| sql::read_all(conn, &ids)).await)
    }

    async fn trash_list(&self) -> Result<TrashList, Refusal> {
        let edits = Arc::clone(&self.state.library_edits);
        let app = tokio::task::spawn_blocking(move || edits.trash())
            .await
            .map_err(|_| Refusal::failed(words::TRY_AGAIN))?;
        let mut run = Vec::new();
        let mut pool = Vec::new();
        if let Some(manage) = self.state.manage.as_ref() {
            let mut after = None;
            loop {
                let page = manage.trashed(after, TRASH_PAGE).await;
                let full = page.len() == TRASH_PAGE;
                after = page.last().map(|row| row.pk);
                run.extend(page.iter().map(run_trash_row));
                if !full || run.len() >= TRASH_MAX {
                    break;
                }
            }
            // Family trash no app removal names; the actions that read this are admin only
            pool = manage.app_trashed().await.iter().map(pool_trash_row).collect();
        }
        Ok(TrashList {
            run,
            app: app.iter().map(app_trash_row).collect(),
            pool,
        })
    }

    /// Whether the song still has its kind's problem after a fresh read.
    async fn still_listed(&self, kind: &'static str, id: String) -> Result<bool, Refusal> {
        let store = self
            .state
            .own_library
            .live_store()
            .ok_or_else(|| Refusal::failed(words::NOT_OPEN))?;
        store
            .read(move |conn| sql::still_listed(conn, kind, &id))
            .await
            .map_err(|error| {
                tracing::warn!("Needs attention could not read the song again: {error}");
                Refusal::failed(words::TRY_AGAIN)
            })
    }

    /// The songs' absolute paths, in the order asked.
    async fn song_paths(&self, ids: Vec<String>) -> Result<Vec<String>, Refusal> {
        let store = self
            .state
            .own_library
            .live_store()
            .ok_or_else(|| Refusal::failed(words::NOT_OPEN))?;
        store
            .read(move |conn| sql::song_paths(conn, &ids))
            .await
            .map_err(|error| {
                tracing::warn!("Needs attention could not read song paths: {error}");
                Refusal::failed(words::TRY_AGAIN)
            })
    }

    async fn run_effect(&self, effect: Effect, caller: Caller) -> Result<Done, Refusal> {
        let state = &self.state;
        match effect {
            Effect::LookFor { lib, dir } => {
                if state.own_library.ingest_of(lib).is_none() {
                    return Err(Refusal::failed(words::NOT_OPEN));
                }
                state
                    .own_library
                    .scoped_pass(lib, BTreeSet::from([LibPath::from_bytes(dir)]));
                Ok(Done::words(words::LOOKING_THERE))
            }
            Effect::Forget { lib, id } => {
                let ingest = state
                    .own_library
                    .ingest_of(lib)
                    .ok_or_else(|| Refusal::failed(words::NOT_OPEN))?;
                match ingest.purge(&id).await {
                    Ok(true) => Ok(Done::fixed(words::REMOVED)),
                    Ok(false) => Err(Refusal::changed()),
                    Err(error) => Err(Refusal::failed(error.to_string())),
                }
            }
            Effect::ReadAgain { lib, rel, id, kind } => {
                let ingest = state
                    .own_library
                    .ingest_of(lib)
                    .ok_or_else(|| Refusal::failed(words::NOT_OPEN))?;
                ingest
                    .ingest(&LibPath::from_bytes(rel))
                    .await
                    .map_err(|error| Refusal::failed(error.to_string()))?;
                if self.still_listed(kind, id).await? {
                    Err(Refusal::failed(words::STILL_THERE))
                } else {
                    Ok(Done::fixed(words::READ_DONE))
                }
            }
            Effect::Upgrade { id } => {
                let queue = Arc::clone(&state.upgrade_queue);
                let by = caller.username.clone();
                let (jobs, refused) = tokio::task::spawn_blocking(move || {
                    queue.add(vec![UpgradeAsk::new(id)], &by, UPGRADE_ORIGIN, None)
                })
                .await
                .map_err(|_| Refusal::failed(words::TRY_AGAIN))?;
                match (jobs.is_empty(), refused) {
                    (true, Some(why)) => Err(Refusal::failed(why)),
                    _ => Ok(Done::words(words::LOOKING_BETTER)),
                }
            }
            Effect::CancelUpgrade { id } => {
                let queue = Arc::clone(&state.upgrade_queue);
                let cancelled = tokio::task::spawn_blocking(move || queue.cancel(&[id]))
                    .await
                    .map_err(|_| Refusal::failed(words::TRY_AGAIN))?;
                if cancelled > 0 {
                    Ok(Done::fixed(words::CANCELLED))
                } else {
                    Err(Refusal::changed())
                }
            }
            Effect::Trash { ids } => self
                .manage()?
                .remove_songs(&caller.principal, ids, None)
                .await
                .map(|run| Done::run(run, words::MOVING_TO_TRASH))
                .map_err(refusal_of),
            Effect::KeepThis { keep, others } => self
                .manage()?
                .remove_songs(&caller.principal, others, Some(keep))
                .await
                .map(|run| Done::run(run, words::KEEPING_ONE))
                .map_err(refusal_of),
            Effect::KeepVersion { id } => {
                let sweep = Arc::clone(&state.library_identity_sweep);
                let kept = tokio::task::spawn_blocking(move || sweep.keep_versions(&[id]))
                    .await
                    .map_err(|_| Refusal::failed(words::TRY_AGAIN))?;
                if kept > 0 {
                    Ok(Done::fixed(words::KEPT))
                } else {
                    Err(Refusal::changed())
                }
            }
            Effect::Join { lead, moving } => self
                .manage()?
                .join_album(&caller.principal, lead, moving)
                .await
                .map(|run| Done::run(run, words::JOINING))
                .map_err(refusal_of),
            Effect::FindLyrics { ids } => {
                let paths = self.song_paths(ids).await?;
                if paths.is_empty() {
                    return Err(Refusal::changed());
                }
                // Spawned so a closed request never stops a lyrics write half way; the player's
                // Stop ends the loop between batches.
                let worker = Arc::clone(&state.lyrics_library_worker);
                let batch =
                    tokio::spawn(async move { worker.find_for(&paths, &CancellationToken::new()).await })
                        .await
                        .map_err(|_| Refusal::failed(words::TRY_AGAIN))?
                        .ok_or_else(|| Refusal::failed(words::LYRICS_BUSY))?;
                Ok(Done {
                    counts: Some((batch.found, batch.looked)),
                    ..Done::words(format!(
                        "Found lyrics for {} of {}.",
                        batch.found,
                        plural(batch.looked, "song", "songs")
                    ))
                })
            }
            Effect::CheckNow => {
                state.own_library.request_proof_pass();
                Ok(Done::words(words::CHECKING))
            }
            Effect::Retry { user, key, another } => {
                let source = state.attention.failure_source().ok_or_else(Refusal::not_ready)?;
                source
                    .retry(user, key, another, caller.username)
                    .await
                    .map(Done::words)
            }
            Effect::PutBackApp { id } => {
                // Spawned so a closed request never stops a restore half way.
                let edits = Arc::clone(&state.library_edits);
                let policy = LibraryActionPolicy::for_run(
                    &RunCaller::App {
                        user: Some(caller.username.clone()),
                    },
                    &state.settings.current().library_actions,
                );
                let by = caller.username;
                let outcome = tokio::spawn(async move { edits.restore(&id, &by, &policy).await })
                    .await
                    .map_err(|_| Refusal::failed(words::TRY_AGAIN))?;
                if outcome.state == "applied" {
                    Ok(Done::fixed(words::PUT_BACK))
                } else {
                    Err(Refusal::failed(
                        outcome.detail.unwrap_or_else(|| words::TRY_AGAIN.to_string()),
                    ))
                }
            }
            Effect::AllowDownloads { key } => {
                let journal = Arc::clone(&state.library_action_journal);
                let (allowed, saved) = tokio::task::spawn_blocking(move || {
                    let allowed = journal.allow_downloads(&key);
                    (allowed, journal.flush())
                })
                .await
                .map_err(|_| Refusal::failed(words::TRY_AGAIN))?;
                match (allowed, saved) {
                    (0, _) => Err(Refusal::failed(words::NOT_KEPT)),
                    (_, false) => Err(Refusal::failed(words::TRY_AGAIN)),
                    _ => Ok(Done::fixed(words::ALLOWED)),
                }
            }
            Effect::PutBackPool { path } => {
                let manage = Arc::clone(self.manage()?);
                let principal = caller.principal;
                // Spawned so a closed request never stops a restore half way.
                tokio::spawn(async move { manage.restore_app_trashed(&principal, &path).await })
                    .await
                    .map_err(|_| Refusal::failed(words::TRY_AGAIN))?
                    .map_err(refusal_of)?;
                Ok(Done::fixed(words::PUT_BACK))
            }
            Effect::EmptyTrash { items, pool, app } => {
                // Every door is checked before any deletes, so a missing one deletes nothing.
                let sweep = if app > 0 {
                    Some(state.attention.trash_sweep().ok_or_else(Refusal::not_ready)?)
                } else {
                    None
                };
                let manage = if items.is_empty() && pool.is_empty() {
                    None
                } else {
                    Some(Arc::clone(self.manage()?))
                };
                let mut deleted = 0_usize;
                if let Some(manage) = manage {
                    // The Family files go first: the app trash sweep below clears the same
                    // folders, and L2 counts a Family file as deleted only by its own purge.
                    if !pool.is_empty() {
                        let purged = manage
                            .purge_app_trashed(&caller.principal, &pool)
                            .await
                            .map_err(refusal_of)?;
                        deleted += usize::try_from(purged).unwrap_or(usize::MAX);
                    }
                    if !items.is_empty() {
                        let purged = manage
                            .purge_trashed(&caller.principal, &items)
                            .await
                            .map_err(refusal_of)?;
                        deleted = deleted.saturating_add(usize::try_from(purged).unwrap_or(usize::MAX));
                    }
                }
                if let Some(sweep) = sweep {
                    // Spawned so a closed request never stops a delete half way.
                    let report = tokio::spawn(async move { sweep.empty_all().await })
                        .await
                        .map_err(|_| Refusal::failed(words::TRY_AGAIN))?;
                    if !report.failed.is_empty() {
                        return Err(Refusal::failed(words::NOT_ALL_DELETED));
                    }
                    deleted = deleted.saturating_add(app);
                }
                Ok(Done::fixed(format!(
                    "Deleted {} for good.",
                    plural(deleted, "song", "songs")
                )))
            }
        }
    }
}

impl AttentionHost for AppHost {
    fn key(&self) -> BoxFuture<'_, u64> {
        async move {
            let mut hasher = DefaultHasher::new();
            // Every root's commits, member libraries too, and the health check's last read.
            self.state.own_library.total_commits().hash(&mut hasher);
            self.state
                .library_snapshot
                .read_at_utc()
                .map(|at| at.timestamp_millis())
                .hash(&mut hasher);
            self.state
                .identity_sweep_store
                .read_versioned(|_| ())
                .0
                .hash(&mut hasher);
            for job in self.state.upgrade_queue.snapshot() {
                (&job.navidrome_id, &job.state, job.updated_utc.timestamp_millis()).hash(&mut hasher);
            }
            hasher.finish()
        }
        .boxed()
    }

    fn gather(&self) -> BoxFuture<'_, Sources> {
        async move {
            let (tags, versions) = self.sweep_songs().await;
            let health = self
                .state
                .library_health
                .report(false)
                .await
                .map(|snapshot| health_findings(&snapshot));
            let upgrades = self
                .state
                .upgrade_queue
                .snapshot()
                .iter()
                .filter(|job| {
                    UpgradeStates::open(&job.state)
                        || job.state == UpgradeStates::FAILED
                        || job.state == UpgradeStates::NOT_FOUND
                })
                .map(upgrade_row)
                .collect();
            let failures = match self.state.attention.failure_source() {
                Some(source) => source.failures().await,
                None => Ok(Vec::new()),
            };
            let (runs, changed) = match self.state.manage.as_ref() {
                Some(manage) => (
                    manage.interrupted_runs().await.iter().map(run_row).collect(),
                    manage
                        .changed_outside()
                        .await
                        .iter()
                        .filter_map(changed_row)
                        .collect(),
                ),
                None => (Vec::new(), Vec::new()),
            };
            let mut ids: Vec<String> = tags
                .iter()
                .chain(&versions)
                .map(|song: &SweepSong| song.id.clone())
                .collect();
            if let Some(health) = &health {
                ids.extend(health.duplicates.iter().flatten().map(|copy| copy.id.clone()));
                for split in &health.splits {
                    ids.push(split.lead.clone());
                    ids.extend(split.moving.iter().cloned());
                }
            }
            ids.sort();
            ids.dedup();
            let library = self.library_findings(ids).await;
            let trash = self.trash_list().await.unwrap_or_else(|refusal| {
                tracing::warn!("Needs attention could not read the trash: {}", refusal.words);
                TrashList::default()
            });
            Sources {
                library,
                health,
                tags,
                versions,
                upgrades,
                failures,
                runs,
                changed,
                trash,
                now_ms: self.now_ms(),
            }
        }
        .boxed()
    }

    fn trash(&self) -> BoxFuture<'_, Result<TrashList, Refusal>> {
        self.trash_list().boxed()
    }

    fn dismiss(&self, mark: Dismissal) -> BoxFuture<'_, Result<(), Refusal>> {
        async move {
            let store = self
                .state
                .own_library
                .live_store()
                .ok_or_else(|| Refusal::failed(words::NOT_OPEN))?;
            store
                .write(move |ctx| {
                    sql::dismiss(ctx, &mark)?;
                    Ok(())
                })
                .await
                .map_err(|error| {
                    tracing::warn!("Needs attention could not save a mark: {error}");
                    Refusal::failed(words::TRY_AGAIN)
                })
        }
        .boxed()
    }

    fn undismiss(&self, kind: String, key: String) -> BoxFuture<'_, Result<bool, Refusal>> {
        async move {
            let store = self
                .state
                .own_library
                .live_store()
                .ok_or_else(|| Refusal::failed(words::NOT_OPEN))?;
            store
                .write(move |ctx| Ok(sql::undismiss(ctx, &kind, &key)?))
                .await
                .map_err(|error| {
                    tracing::warn!("Needs attention could not lift a mark: {error}");
                    Refusal::failed(words::TRY_AGAIN)
                })
        }
        .boxed()
    }

    fn apply(&self, effect: Effect, caller: Caller) -> BoxFuture<'_, Result<Done, Refusal>> {
        self.run_effect(effect, caller).boxed()
    }

    fn now_ms(&self) -> i64 {
        Utc::now().timestamp_millis()
    }
}

fn refusal_of(error: ManageError) -> Refusal {
    Refusal {
        // Subsonic codes are small and positive; 0 is Subsonic's generic error.
        code: u32::try_from(error.code).unwrap_or(0),
        octo_code: error.octo_code,
        words: error.message,
    }
}

fn library_read<E: std::fmt::Display>(read: Result<sql::LibraryFindings, E>) -> LibraryRead {
    match read {
        Ok(found) => LibraryRead::Read(found),
        Err(error) => {
            tracing::warn!("Needs attention could not read the library: {error}");
            LibraryRead::Failed
        }
    }
}

fn tag_song(finding: &TagFinding) -> SweepSong {
    SweepSong {
        id: finding.id.clone(),
        title: finding.title.clone(),
        artist: finding.artist.clone(),
        album: finding.album.clone(),
        stamp: finding.stamp.clone(),
        why: finding
            .findings
            .iter()
            .map(|(_, said)| said.trim())
            .filter(|said| !said.is_empty())
            .collect::<Vec<_>>()
            .join(" "),
        // Only versions pair songs by recording; a tag finding has none.
        is_id: String::new(),
    }
}

fn version_song(row: &VersionRow) -> SweepSong {
    SweepSong {
        id: row.id.clone(),
        title: row.title.clone(),
        artist: row.artist.clone(),
        album: row.album.clone(),
        stamp: row.stamp.clone(),
        why: row.version.words.clone(),
        is_id: row.version.is_id.clone().unwrap_or_default(),
    }
}

fn copy_row(row: &Row, best: bool) -> CopyRow {
    CopyRow {
        id: row.id.clone(),
        title: row.title.clone(),
        artist: row.artist.clone(),
        album: row.album.clone().unwrap_or_default(),
        path: row.path.clone(),
        suffix: row.suffix.clone(),
        bit_rate: row.bit_rate,
        best,
    }
}

/// Duplicate sets (best copy first) and the split albums one library holds; a split with an
/// empty first part has no song to join onto and is left out.
fn health_findings(snapshot: &HealthSnapshot) -> HealthFindings {
    let duplicates = snapshot
        .report
        .duplicates
        .iter()
        .map(|set| {
            set.copies
                .iter()
                .enumerate()
                .map(|(at, row)| copy_row(row, at == 0))
                .collect()
        })
        .collect();
    let splits = snapshot
        .report
        .split_albums
        .iter()
        .filter(|album| album.parts.len() > 1 && !cross_library(album))
        .filter(|album| album.parts.first().is_some_and(|part| !part.songs.is_empty()))
        .map(|album| {
            let join = health_fixes::album_join(album);
            SplitRow {
                title: album.title.clone(),
                artist: album.artist.clone(),
                album_ids: album.parts.iter().map(|part| part.album_id.clone()).collect(),
                lead: join.lead.id.clone(),
                moving: join.moving.iter().map(|row| row.id.clone()).collect(),
                does: join.words(),
            }
        })
        .collect();
    HealthFindings { duplicates, splits }
}

fn upgrade_row(job: &UpgradeJob) -> UpgradeRow {
    UpgradeRow {
        id: job.navidrome_id.clone(),
        title: job.title.clone().unwrap_or_default(),
        artist: job.artist.clone().unwrap_or_default(),
        album: job.album.clone().unwrap_or_default(),
        state: job.state.clone(),
        detail: job.detail.clone(),
        checks: job
            .result
            .as_ref()
            .map(|result| result.checks.clone())
            .unwrap_or_default(),
        updated_ms: job.updated_utc.timestamp_millis(),
    }
}

fn run_row(run: &RunSummary) -> InterruptedRun {
    InterruptedRun {
        run_id: run.run_id.clone(),
        label: run.label.clone(),
        started_by: run.started_by.clone(),
        at_ms: run.created_at,
        done: run.done,
        total: run.total,
    }
}

/// A changed file whose song the run no longer names has nothing to open; it is left out.
fn changed_row(file: &FileSummary) -> Option<ChangedFile> {
    Some(ChangedFile {
        run_id: file.run_id.clone(),
        pk: file.pk,
        song_id: file.song_id.clone()?,
        title: file.title.clone(),
        artist: file.artist.clone(),
        at_ms: file.at,
    })
}

fn run_trash_row(row: &crate::services::manage::service::TrashedSong) -> RunTrashRow {
    RunTrashRow {
        pk: row.pk,
        run_id: row.run.clone(),
        song_id: row.song_id.clone(),
        title: row.title.clone(),
        artist: row.artist.clone(),
        album: row.album.clone(),
        removed_by: row.removed_by.clone(),
        removed_ms: row.removed_at,
    }
}

fn app_trash_row(row: &TrashedSong) -> AppTrashRow {
    AppTrashRow {
        id: row.id.clone(),
        title: row.title.clone(),
        artist: row.artist.clone(),
        album: row.album.clone(),
        removed_by: row.username.clone(),
        removed_ms: row.removed_utc.timestamp_millis(),
        key: row.key.clone(),
        blocks_downloads: row.blocks_downloads,
    }
}

fn pool_trash_row(row: &AppTrashed) -> PoolTrashRow {
    PoolTrashRow {
        path: row.trash_path.clone(),
        title: row.title.clone(),
        artist: row.artist.clone(),
        album: row.album.clone(),
        removed_by: row.removed_by.clone(),
        removed_ms: row.removed_at,
    }
}

#[cfg(test)]
#[path = "app_host_tests.rs"]
mod tests;
