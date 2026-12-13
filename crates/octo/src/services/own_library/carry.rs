//! The carry worker. After the library merges one id into another (an album or artist emptied by
//! moves, a young song row paired with its old one, a known replacement, a re-key), it moves every
//! person's stars, ratings and plays from the id that went onto the id that kept the item, and for
//! songs every saved place that names it, in `userdata.db`, strictly in the order the merges were
//! written. An Undo's restore row puts each field back only where nobody changed it since. The
//! worker also clears a removed song's ids out of playlists, queues, bookmarks and annotations,
//! and on start writes a merge for every song id user data still names through an alias.
//!
//! Each merge row is carried in one `userdata.db` transaction (song rows up to [`CHUNK`] at a time)
//! that also writes its `carry_log` rows; one `library.db` commit then marks the rows carried. A
//! row whose `seq` is already in `carry_log` was carried before a crash and is only marked.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "carry worker wake and drain counter; holds no gate lock"
)]

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use octo_store::{Store, StoreError};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::clock::Clock;
use super::error::LibraryError;
use super::id_authority::{self, IdKind};
use super::id_moves::{self, MergeKind};
use super::state::WatchCell;
use crate::services::user_data::utc::{earlier_utc, later_utc};
use crate::services::user_data::{UserDataError, UserDataService};

/// The most merge or purge rows one `userdata.db` transaction carries.
pub const CHUNK: usize = 500;
/// How long the worker waits for a wake before it looks again anyway.
pub const SAFETY_TICK: Duration = Duration::from_secs(60);
/// The origin of the merges written for user data that names a song through an alias.
pub const REKEY_ORIGIN: &str = "rekey";
/// Completed carry/purge/album-move rows older than 90 days are pruned periodically.
pub const HISTORY_RETENTION_MS: i64 = 90 * 24 * 60 * 60 * 1_000;
const HISTORY_PRUNE_INTERVAL_MS: i64 = 24 * 60 * 60 * 1_000;

/// Every person's annotation of one item.
pub(crate) const ANNOTATIONS_OF: &str =
    "SELECT username, starred, starred_utc, rating, play_count, last_played_utc, rated_utc
     FROM annotation WHERE item_type = ?1 AND item_id = ?2";
pub(crate) const BOOKMARKS_OF: &str =
    "SELECT username, position_ms, comment, created_utc, updated_utc FROM bookmark WHERE song_id = ?1";
pub(crate) const REKEY_PLAYLIST: &str = "UPDATE playlist_track SET song_id = ?2 WHERE song_id = ?1";
pub(crate) const REKEY_SCROBBLES: &str = "UPDATE scrobble_history SET song_id = ?2 WHERE song_id = ?1";
pub(crate) const REKEY_BOUND: &str = "UPDATE external_track SET bound_song_id = ?2 WHERE bound_song_id = ?1";
pub(crate) const REKEY_QUEUE_CURRENT: &str = "UPDATE play_queue SET current_id = ?2 WHERE current_id = ?1";

#[derive(Debug, thiserror::Error)]
pub enum CarryError {
    #[error("the library store: {0}")]
    Library(StoreError),
    #[error("the user data store: {0}")]
    UserData(StoreError),
    #[error("the user data store did not open: {0}")]
    Open(UserDataError),
}

/// Tells the worker a commit wrote a merge or purge row. A wake that comes while the worker is
/// busy is kept for its next wait.
pub struct CarryWake {
    notify: Notify,
}

impl CarryWake {
    pub fn new() -> Arc<CarryWake> {
        Arc::new(CarryWake {
            notify: Notify::new(),
        })
    }

    pub fn wake(&self) {
        self.notify.notify_one();
    }
}

/// What one drain did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DrainOutcome {
    /// Merge rows marked carried (replayed rows included).
    pub merges: usize,
    /// Purge rows marked cleaned.
    pub purges: usize,
    /// `userdata.db` transactions committed.
    pub userdata_commits: usize,
}

/// What one retention prune removed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PruneOutcome {
    pub id_merges: usize,
    pub carry_logs: usize,
    pub purge_logs: usize,
    pub album_moved: usize,
}

/// One person's annotation of one item, as `carry_log` keeps it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AnnRow {
    pub starred: bool,
    pub starred_utc: Option<String>,
    pub rating: i32,
    pub play_count: i64,
    pub last_played_utc: Option<String>,
    #[serde(default)]
    pub rated_utc: Option<String>,
}

impl AnnRow {
    fn is_blank(&self) -> bool {
        !self.starred && self.rating == 0 && self.play_count == 0 && self.last_played_utc.is_none()
    }
}

/// A bookmark dropped because both ids had one for the same person.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BookmarkRow {
    pub username: String,
    pub song_id: String,
    pub position_ms: i64,
    pub comment: String,
    pub created_utc: String,
    pub updated_utc: String,
}

/// An `id_merge` row not yet carried.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OpenMerge {
    pub seq: i64,
    pub kind: String,
    pub old_id: String,
    pub new_id: String,
    pub origin: String,
    pub target_seq: Option<i64>,
}

/// What the user data transaction does for one merge row.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Step {
    /// Move the old id's annotations (and for songs every saved place) onto the new id.
    Carry {
        seq: i64,
        item_type: &'static str,
        old_id: String,
        new_id: String,
        song: bool,
    },
    /// Put back what the merge `target_seq` carried, field by field.
    Restore {
        seq: i64,
        target_seq: i64,
        item_type: &'static str,
        old_id: String,
        new_id: String,
    },
    /// Nothing to move: only the marker is written.
    Done { seq: i64 },
}

impl Step {
    fn seq(&self) -> i64 {
        match self {
            Step::Carry { seq, .. } | Step::Restore { seq, .. } | Step::Done { seq } => *seq,
        }
    }
}

/// Who a user data transaction changed, for the in-memory versions.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Applied {
    pub users: BTreeSet<String>,
    pub playlists: bool,
}

pub struct CarryWorker {
    library: Store,
    user_data: Arc<UserDataService>,
    wake: Arc<CarryWake>,
    clock: Arc<dyn Clock>,
    /// Drains finished since start.
    drains: WatchCell<u64>,
    last_prune_ms: AtomicI64,
    #[cfg(test)]
    fail_after_userdata: std::sync::atomic::AtomicBool,
}

impl CarryWorker {
    pub fn new(
        library: Store,
        user_data: Arc<UserDataService>,
        wake: Arc<CarryWake>,
        clock: Arc<dyn Clock>,
    ) -> Arc<CarryWorker> {
        Arc::new(CarryWorker {
            library,
            user_data,
            wake,
            clock,
            drains: WatchCell::new(0),
            last_prune_ms: AtomicI64::new(i64::MIN),
            #[cfg(test)]
            fail_after_userdata: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// The worker: re-keys aliased song ids once at start, then drains, and drains again on every
    /// wake (and every [`SAFETY_TICK`]) until `stopping`.
    pub async fn run(self: Arc<Self>, stopping: CancellationToken) -> anyhow::Result<()> {
        if let Err(error) = self.rekey_aliases().await {
            warn!("Octo could not move saved songs off old song ids: {error}");
        }
        while !stopping.is_cancelled() {
            if let Err(error) = self.drain().await {
                warn!("Octo could not move stars and plays after a library change: {error}");
            }
            if let Err(error) = self.prune_history_if_due().await {
                warn!("Octo could not prune old carry history: {error}");
            }
            self.drains.modify(|count| *count += 1);
            let woken = self.wake.notify.notified();
            tokio::select! {
                _ = stopping.cancelled() => break,
                _ = woken => {}
                _ = tokio::time::sleep(SAFETY_TICK) => {}
            }
        }
        Ok(())
    }

    /// Runs retention cleanup at most once every 24 hours.
    pub async fn prune_history_if_due(&self) -> Result<PruneOutcome, CarryError> {
        let now_ms = self.clock.now_ms();
        let last = self.last_prune_ms.load(Ordering::Relaxed);
        if last != i64::MIN && now_ms.saturating_sub(last) < HISTORY_PRUNE_INTERVAL_MS {
            return Ok(PruneOutcome::default());
        }
        let outcome = self.prune_history().await?;
        self.last_prune_ms.store(now_ms, Ordering::Relaxed);
        Ok(outcome)
    }

    /// Prunes completed `id_merge` (`carried = 1`) not referenced by open `undo_carry` rows or
    /// live `edit_run` rows, matching `carry_log` rows in `userdata.db`, completed `purge_log`
    /// (`cleaned = 1`), and `album_moved` rows older than 90 days.
    pub async fn prune_history(&self) -> Result<PruneOutcome, CarryError> {
        let cutoff = self.clock.now_ms().saturating_sub(HISTORY_RETENTION_MS);
        let mut out = PruneOutcome::default();
        let mut after_seq = i64::MIN;
        loop {
            let cursor = after_seq;
            let seqs: Vec<i64> = self
                .library
                .read(move |conn| {
                    let mut stmt = conn.prepare(
                        "SELECT seq FROM id_merge
                         WHERE seq > ?1 AND carried = 1 AND at < ?2
                           AND NOT EXISTS (
                             SELECT 1 FROM id_merge u
                             WHERE u.carried = 0 AND u.target_seq = id_merge.seq
                           )
                           AND NOT EXISTS (
                             SELECT 1 FROM edit_run r
                             WHERE r.run = id_merge.origin
                           )
                         ORDER BY seq ASC
                         LIMIT ?3",
                    )?;
                    let list = stmt
                        .query_map(params![cursor, cutoff, CHUNK as i64], |r| r.get(0))?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    Ok(list)
                })
                .await
                .map_err(CarryError::Library)?;
            let Some(&last_seq) = seqs.last() else {
                break;
            };
            let batch_len = seqs.len();
            after_seq = last_seq;
            let deleted_seqs: Vec<i64> = self
                .library
                .write(move |tx| {
                    let mut stmt = tx.prepare(
                        "DELETE FROM id_merge
                         WHERE seq = ?1 AND carried = 1
                           AND NOT EXISTS (
                             SELECT 1 FROM id_merge u
                             WHERE u.carried = 0 AND u.target_seq = id_merge.seq
                           )
                           AND NOT EXISTS (
                             SELECT 1 FROM edit_run r
                             WHERE r.run = id_merge.origin
                           )
                         RETURNING seq",
                    )?;
                    let mut deleted = Vec::with_capacity(seqs.len());
                    for seq in seqs {
                        if let Some(removed) = stmt.query_row([seq], |r| r.get::<_, i64>(0)).optional()? {
                            deleted.push(removed);
                        }
                    }
                    Ok(deleted)
                })
                .await
                .map_err(CarryError::Library)?;
            out.id_merges += deleted_seqs.len();
            if !deleted_seqs.is_empty() && self.user_data.exists_or_open() {
                let userdata = self.userdata().await?;
                let deleted_logs: usize = userdata
                    .write(move |tx| {
                        let mut stmt = tx.prepare("DELETE FROM carry_log WHERE seq = ?1")?;
                        let mut count = 0usize;
                        for seq in deleted_seqs {
                            count += stmt.execute([seq])?;
                        }
                        Ok(count)
                    })
                    .await
                    .map_err(CarryError::UserData)?;
                out.carry_logs += deleted_logs;
            }
            if batch_len < CHUNK {
                break;
            }
        }
        let (purge_logs, album_moved): (usize, usize) = self
            .library
            .write(move |tx| {
                let purged = tx.execute("DELETE FROM purge_log WHERE cleaned = 1 AND at < ?1", [cutoff])?;
                let moved = tx.execute("DELETE FROM album_moved WHERE at_utc < ?1", [cutoff])?;
                Ok((purged, moved))
            })
            .await
            .map_err(CarryError::Library)?;
        out.purge_logs = purge_logs;
        out.album_moved = album_moved;
        Ok(out)
    }

    /// Drains finished since start.
    pub fn drain_count(&self) -> u64 {
        self.drains.get()
    }

    /// Waits until at least `at_least` drains have finished; answers the count.
    pub async fn wait_drains(&self, at_least: u64) -> u64 {
        let mut receiver = self.drains.subscribe();
        *receiver
            .wait_for(|count| *count >= at_least)
            .await
            .expect("the worker holds its sender")
    }

    async fn userdata(&self) -> Result<Store, CarryError> {
        if let Some(store) = self.user_data.live_store() {
            return Ok(store);
        }
        self.user_data.open_store().await.map_err(CarryError::Open)?;
        self.user_data
            .live_store()
            .ok_or(CarryError::UserData(StoreError::Closed))
    }

    #[cfg(test)]
    fn stops_after_userdata(&self) -> bool {
        self.fail_after_userdata.load(std::sync::atomic::Ordering::SeqCst)
    }

    #[cfg(not(test))]
    fn stops_after_userdata(&self) -> bool {
        false
    }

    fn announce(&self, applied: &Applied) {
        for user in &applied.users {
            self.user_data.annotation_changed(user);
        }
        if applied.playlists {
            self.user_data.playlists_changed();
        }
    }

    /// Carries every open merge row in `seq` order, then clears every open purge row.
    pub async fn drain(&self) -> Result<DrainOutcome, CarryError> {
        let mut out = DrainOutcome::default();
        loop {
            let open = self
                .library
                .read(|conn| open_merges(conn, CHUNK))
                .await
                .map_err(CarryError::Library)?;
            if open.is_empty() {
                break;
            }
            let chunk = leading_chunk(open);
            let looked = chunk.clone();
            let steps = self
                .library
                .read(move |conn| plan_steps(conn, &looked))
                .await
                .map_err(CarryError::Library)?;
            let userdata = self.userdata().await?;
            let applied = userdata
                .write(move |tx| {
                    let conn: &Connection = tx;
                    Ok(apply_steps(conn, &steps)?)
                })
                .await
                .map_err(CarryError::UserData)?;
            out.userdata_commits += 1;
            self.announce(&applied);
            if self.stops_after_userdata() {
                return Err(CarryError::Library(StoreError::Cancelled));
            }
            let seqs: Vec<i64> = chunk.iter().map(|row| row.seq).collect();
            out.merges += seqs.len();
            self.library
                .write(move |tx| {
                    let conn: &Connection = tx;
                    mark_carried(conn, &seqs)?;
                    Ok(())
                })
                .await
                .map_err(CarryError::Library)?;
        }
        loop {
            let open = self
                .library
                .read(|conn| open_purges(conn, CHUNK))
                .await
                .map_err(CarryError::Library)?;
            if open.is_empty() {
                break;
            }
            let ids: Vec<String> = open.iter().map(|(_, id)| id.clone()).collect();
            let userdata = self.userdata().await?;
            let applied = userdata
                .write(move |tx| {
                    let conn: &Connection = tx;
                    Ok(clear_purged(conn, &ids)?)
                })
                .await
                .map_err(CarryError::UserData)?;
            out.userdata_commits += 1;
            self.announce(&applied);
            let seqs: Vec<i64> = open.iter().map(|(seq, _)| *seq).collect();
            out.purges += seqs.len();
            self.library
                .write(move |tx| {
                    let conn: &Connection = tx;
                    mark_cleaned(conn, &seqs)?;
                    Ok(())
                })
                .await
                .map_err(CarryError::Library)?;
        }
        Ok(out)
    }

    /// Writes one song merge per id user data names that the library knows only as an alias and
    /// that no open merge row carries yet. Runs at every start, so an alias written by an old
    /// client after an earlier start is carried too. Answers how many rows it wrote.
    pub async fn rekey_aliases(&self) -> Result<usize, CarryError> {
        let userdata = self.userdata().await?;
        let ids = userdata
            .read(userdata_song_ids)
            .await
            .map_err(CarryError::UserData)?;
        if ids.is_empty() {
            return Ok(0);
        }
        let found = self
            .library
            .read(move |conn| aliased_only(conn, &ids))
            .await
            .map_err(CarryError::Library)?;
        if found.is_empty() {
            return Ok(0);
        }
        let now_ms = self.clock.now_ms();
        let written = self
            .library
            .write(move |tx| {
                let conn: &Connection = tx;
                let open = open_song_olds(conn)?;
                let mut written = 0usize;
                for (old_id, live_id) in &found {
                    if open.contains(old_id) || id_authority::live_key(conn, IdKind::Song, old_id)?.is_some()
                    {
                        continue;
                    }
                    id_moves::insert_merge(
                        conn,
                        MergeKind::Song,
                        old_id,
                        live_id,
                        REKEY_ORIGIN,
                        now_ms,
                        None,
                    )
                    .map_err(into_store)?;
                    written += 1;
                }
                Ok(written)
            })
            .await
            .map_err(CarryError::Library)?;
        if written > 0 {
            self.wake.wake();
        }
        Ok(written)
    }
}

fn into_store(error: LibraryError) -> StoreError {
    match error {
        LibraryError::Sql(error) => StoreError::Sql(error),
        other => StoreError::Refused(other.to_string()),
    }
}

fn to_json<T: Serialize>(value: &T) -> rusqlite::Result<String> {
    serde_json::to_string(value).map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}

fn id_list(text: &str) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(text).unwrap_or_default()
}

/// The annotation item type of a merge kind; `None` for a kind that moves no annotation.
fn item_type_of(kind: &str) -> Option<&'static str> {
    match kind {
        "album" => Some("album"),
        "artist" => Some("artist"),
        "song" => Some("song"),
        _ => None,
    }
}

pub(crate) fn open_merges(conn: &Connection, limit: usize) -> rusqlite::Result<Vec<OpenMerge>> {
    let mut statement = conn.prepare_cached(
        "SELECT seq, kind, old_id, new_id, origin, target_seq FROM id_merge
         WHERE carried = 0 ORDER BY seq LIMIT ?1",
    )?;
    let rows = statement
        .query_map([i64::try_from(limit).unwrap_or(i64::MAX)], |row| {
            Ok(OpenMerge {
                seq: row.get(0)?,
                kind: row.get(1)?,
                old_id: row.get(2)?,
                new_id: row.get(3)?,
                origin: row.get(4)?,
                target_seq: row.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// The rows the next transaction carries: the leading run of song rows, or the one leading row
/// of any other kind, so rows are always carried in `seq` order.
fn leading_chunk(open: Vec<OpenMerge>) -> Vec<OpenMerge> {
    let song = open.first().is_some_and(|row| row.kind == "song");
    if !song {
        return open.into_iter().take(1).collect();
    }
    open.into_iter().take_while(|row| row.kind == "song").collect()
}

fn plan_steps(conn: &Connection, rows: &[OpenMerge]) -> rusqlite::Result<Vec<Step>> {
    let mut steps = Vec::with_capacity(rows.len());
    for row in rows {
        if row.kind == "undo_carry" {
            steps.push(plan_restore(conn, row)?);
            continue;
        }
        match item_type_of(&row.kind) {
            Some(item_type) if row.old_id != row.new_id => steps.push(Step::Carry {
                seq: row.seq,
                item_type,
                old_id: row.old_id.clone(),
                new_id: row.new_id.clone(),
                song: row.kind == "song",
            }),
            _ => steps.push(Step::Done { seq: row.seq }),
        }
    }
    Ok(steps)
}

/// An Undo's restore row. When the same Undo wrote the reverse merge of the merge it undoes, that
/// reverse merge carries everything back and the restore is only marked.
fn plan_restore(conn: &Connection, row: &OpenMerge) -> rusqlite::Result<Step> {
    let done = Step::Done { seq: row.seq };
    let Some(target_seq) = row.target_seq else {
        return Ok(done);
    };
    let target: Option<(String, String, String)> = conn
        .query_row(
            "SELECT kind, old_id, new_id FROM id_merge WHERE seq = ?1",
            [target_seq],
            |found| Ok((found.get(0)?, found.get(1)?, found.get(2)?)),
        )
        .optional()?;
    let Some((kind, old_id, new_id)) = target else {
        return Ok(done);
    };
    let Some(item_type) = item_type_of(&kind) else {
        return Ok(done);
    };
    let reversed: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM id_merge
             WHERE origin = ?1 AND kind = ?2 AND old_id = ?3 AND new_id = ?4)",
        params![row.origin, kind, new_id, old_id],
        |found| found.get(0),
    )?;
    if reversed {
        return Ok(done);
    }
    Ok(Step::Restore {
        seq: row.seq,
        target_seq,
        item_type,
        old_id,
        new_id,
    })
}

fn logged(conn: &Connection, seq: i64) -> rusqlite::Result<bool> {
    conn.prepare_cached("SELECT EXISTS (SELECT 1 FROM carry_log WHERE seq = ?1)")?
        .query_row([seq], |row| row.get(0))
}

fn log_row(
    conn: &Connection,
    seq: i64,
    user: &str,
    item_type: &str,
    old_row: Option<&str>,
    new_row: Option<&str>,
) -> rusqlite::Result<()> {
    conn.prepare_cached(
        "INSERT OR REPLACE INTO carry_log (seq, user, item_type, old_row, new_row)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?
    .execute(params![seq, user, item_type, old_row, new_row])?;
    Ok(())
}

/// The marker every carried row gets, so a replay finds the row even when it moved nothing.
fn log_done(conn: &Connection, seq: i64) -> rusqlite::Result<()> {
    conn.prepare_cached(
        "INSERT OR IGNORE INTO carry_log (seq, user, item_type, old_row, new_row)
         VALUES (?1, '', 'done', NULL, NULL)",
    )?
    .execute([seq])?;
    Ok(())
}

fn apply_steps(conn: &Connection, steps: &[Step]) -> rusqlite::Result<Applied> {
    let mut applied = Applied::default();
    let mut song_pairs: Vec<(String, String)> = Vec::new();
    for step in steps {
        let seq = step.seq();
        if logged(conn, seq)? {
            continue;
        }
        match step {
            Step::Carry {
                item_type,
                old_id,
                new_id,
                song,
                ..
            } => {
                carry_annotations(conn, seq, item_type, old_id, new_id, &mut applied)?;
                if *song {
                    rekey_song(conn, seq, old_id, new_id, &mut applied)?;
                    song_pairs.push((old_id.clone(), new_id.clone()));
                }
            }
            Step::Restore {
                target_seq,
                item_type,
                old_id,
                new_id,
                ..
            } => restore(conn, *target_seq, item_type, old_id, new_id, &mut applied)?,
            Step::Done { .. } => {}
        }
        log_done(conn, seq)?;
    }
    if !song_pairs.is_empty() {
        rewrite_lists(conn, &chain_map(&song_pairs))?;
    }
    Ok(applied)
}

fn ann_from(row: &rusqlite::Row<'_>, at: usize) -> rusqlite::Result<AnnRow> {
    Ok(AnnRow {
        starred: row.get::<_, i64>(at)? != 0,
        starred_utc: row.get(at + 1)?,
        rating: row.get(at + 2)?,
        play_count: row.get(at + 3)?,
        last_played_utc: row.get(at + 4)?,
        rated_utc: row.get(at + 5)?,
    })
}

fn annotations_of(conn: &Connection, item_type: &str, id: &str) -> rusqlite::Result<Vec<(String, AnnRow)>> {
    let mut statement = conn.prepare_cached(ANNOTATIONS_OF)?;
    let rows = statement
        .query_map(params![item_type, id], |row| {
            Ok((row.get::<_, String>(0)?, ann_from(row, 1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub(crate) fn annotation_of(
    conn: &Connection,
    user: &str,
    item_type: &str,
    id: &str,
) -> rusqlite::Result<Option<AnnRow>> {
    conn.prepare_cached(
        "SELECT starred, starred_utc, rating, play_count, last_played_utc, rated_utc FROM annotation
         WHERE username = ?1 AND item_type = ?2 AND item_id = ?3",
    )?
    .query_row(params![user, item_type, id], |row| ann_from(row, 0))
    .optional()
}

fn write_annotation(
    conn: &Connection,
    user: &str,
    item_type: &str,
    id: &str,
    row: &AnnRow,
) -> rusqlite::Result<()> {
    conn.prepare_cached(
        "INSERT INTO annotation (username, item_type, item_id, starred, starred_utc, rating,
             play_count, last_played_utc, rated_utc)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT(username, item_type, item_id) DO UPDATE SET
             starred = excluded.starred, starred_utc = excluded.starred_utc,
             rating = excluded.rating, play_count = excluded.play_count,
             last_played_utc = excluded.last_played_utc, rated_utc = excluded.rated_utc",
    )?
    .execute(params![
        user,
        item_type,
        id,
        i64::from(row.starred),
        row.starred_utc,
        row.rating,
        row.play_count,
        row.last_played_utc,
        row.rated_utc
    ])?;
    Ok(())
}

fn delete_annotation(conn: &Connection, user: &str, item_type: &str, id: &str) -> rusqlite::Result<()> {
    conn.prepare_cached("DELETE FROM annotation WHERE username = ?1 AND item_type = ?2 AND item_id = ?3")?
        .execute(params![user, item_type, id])?;
    Ok(())
}

/// Two rows as one: a star keeps its earliest time, the higher rating wins with the date it was
/// given, plays add and the later last play stays.
pub(crate) fn merged(old: &AnnRow, new: &AnnRow) -> AnnRow {
    let starred_utc = match (old.starred, new.starred) {
        (true, true) => earlier_utc(old.starred_utc.clone(), new.starred_utc.clone()),
        (true, false) => old.starred_utc.clone(),
        (false, true) => new.starred_utc.clone(),
        (false, false) => None,
    };
    let rated_utc = match old.rating.cmp(&new.rating) {
        std::cmp::Ordering::Greater => old.rated_utc.clone(),
        std::cmp::Ordering::Less => new.rated_utc.clone(),
        std::cmp::Ordering::Equal => later_utc(old.rated_utc.clone(), new.rated_utc.clone()),
    };
    AnnRow {
        starred: old.starred || new.starred,
        starred_utc,
        rating: old.rating.max(new.rating),
        play_count: old.play_count.saturating_add(new.play_count),
        last_played_utc: later_utc(old.last_played_utc.clone(), new.last_played_utc.clone()),
        rated_utc,
    }
}

/// Moves every person's annotation of `old_id` onto `new_id`, each snapshot logged first.
fn carry_annotations(
    conn: &Connection,
    seq: i64,
    item_type: &str,
    old_id: &str,
    new_id: &str,
    applied: &mut Applied,
) -> rusqlite::Result<()> {
    for (user, old) in annotations_of(conn, item_type, old_id)? {
        let new = annotation_of(conn, &user, item_type, new_id)?;
        let old_text = to_json(&old)?;
        let new_text = new.as_ref().map(to_json).transpose()?;
        log_row(conn, seq, &user, item_type, Some(&old_text), new_text.as_deref())?;
        match new {
            None => {
                conn.prepare_cached(
                    "UPDATE annotation SET item_id = ?4
                     WHERE username = ?1 AND item_type = ?2 AND item_id = ?3",
                )?
                .execute(params![user, item_type, old_id, new_id])?;
            }
            Some(new) => {
                write_annotation(conn, &user, item_type, new_id, &merged(&old, &new))?;
                delete_annotation(conn, &user, item_type, old_id)?;
            }
        }
        applied.users.insert(user);
    }
    Ok(())
}

/// Re-keys every saved place that names the song `old_id`; the two id lists are rewritten once
/// per transaction by [`rewrite_lists`].
fn rekey_song(
    conn: &Connection,
    seq: i64,
    old_id: &str,
    new_id: &str,
    applied: &mut Applied,
) -> rusqlite::Result<()> {
    if conn
        .prepare_cached(REKEY_PLAYLIST)?
        .execute(params![old_id, new_id])?
        > 0
    {
        applied.playlists = true;
    }
    conn.prepare_cached(REKEY_QUEUE_CURRENT)?
        .execute(params![old_id, new_id])?;
    rekey_bookmarks(conn, seq, old_id, new_id)?;
    conn.prepare_cached(REKEY_SCROBBLES)?
        .execute(params![old_id, new_id])?;
    conn.prepare_cached(REKEY_BOUND)?
        .execute(params![old_id, new_id])?;
    Ok(())
}

/// A person with a bookmark on both ids keeps the one updated last; the other is logged and
/// deleted.
fn rekey_bookmarks(conn: &Connection, seq: i64, old_id: &str, new_id: &str) -> rusqlite::Result<()> {
    let olds: Vec<BookmarkRow> = conn
        .prepare_cached(BOOKMARKS_OF)?
        .query_map([old_id], |row| {
            Ok(BookmarkRow {
                username: row.get(0)?,
                song_id: old_id.to_owned(),
                position_ms: row.get(1)?,
                comment: row.get(2)?,
                created_utc: row.get(3)?,
                updated_utc: row.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for old in olds {
        let theirs: Option<BookmarkRow> = conn
            .prepare_cached(
                "SELECT position_ms, comment, created_utc, updated_utc FROM bookmark
                 WHERE username = ?1 AND song_id = ?2",
            )?
            .query_row(params![old.username, new_id], |row| {
                Ok(BookmarkRow {
                    username: old.username.clone(),
                    song_id: new_id.to_owned(),
                    position_ms: row.get(0)?,
                    comment: row.get(1)?,
                    created_utc: row.get(2)?,
                    updated_utc: row.get(3)?,
                })
            })
            .optional()?;
        let Some(theirs) = theirs else {
            conn.prepare_cached("UPDATE bookmark SET song_id = ?3 WHERE username = ?1 AND song_id = ?2")?
                .execute(params![old.username, old_id, new_id])?;
            continue;
        };
        let dropped = if old.updated_utc > theirs.updated_utc {
            conn.prepare_cached("DELETE FROM bookmark WHERE username = ?1 AND song_id = ?2")?
                .execute(params![old.username, new_id])?;
            conn.prepare_cached("UPDATE bookmark SET song_id = ?3 WHERE username = ?1 AND song_id = ?2")?
                .execute(params![old.username, old_id, new_id])?;
            theirs
        } else {
            conn.prepare_cached("DELETE FROM bookmark WHERE username = ?1 AND song_id = ?2")?
                .execute(params![old.username, old_id])?;
            old
        };
        let text = to_json(&dropped)?;
        log_row(conn, seq, &dropped.username, "bookmark", Some(&text), None)?;
    }
    Ok(())
}

/// Each old id mapped to where its chain of merges ends inside one transaction.
fn chain_map(pairs: &[(String, String)]) -> HashMap<String, String> {
    let mut map: HashMap<String, String> = HashMap::new();
    for (old, new) in pairs {
        for target in map.values_mut() {
            if target == old {
                *target = new.clone();
            }
        }
        map.insert(old.clone(), new.clone());
    }
    map
}

fn rekeyed(ids: &[String], map: &HashMap<String, String>) -> Option<Vec<String>> {
    if !ids.iter().any(|id| map.contains_key(id)) {
        return None;
    }
    Some(
        ids.iter()
            .map(|id| map.get(id).cloned().unwrap_or_else(|| id.clone()))
            .collect(),
    )
}

/// Rewrites the id lists of every play queue and share.
fn rewrite_lists(conn: &Connection, map: &HashMap<String, String>) -> rusqlite::Result<()> {
    let queues: Vec<(String, String)> = conn
        .prepare_cached("SELECT username, song_ids_json FROM play_queue")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (user, text) in queues {
        if let Some(next) = rekeyed(&id_list(&text), map) {
            conn.prepare_cached("UPDATE play_queue SET song_ids_json = ?1 WHERE username = ?2")?
                .execute(params![to_json(&next)?, user])?;
        }
    }
    let shares: Vec<(String, String)> = conn
        .prepare_cached("SELECT id, entry_ids_json FROM share")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (id, text) in shares {
        if let Some(next) = rekeyed(&id_list(&text), map) {
            conn.prepare_cached("UPDATE share SET entry_ids_json = ?1 WHERE id = ?2")?
                .execute(params![to_json(&next)?, id])?;
        }
    }
    Ok(())
}

/// Undoes what merge `target_seq` carried, from its `carry_log` snapshots: the old id gets its
/// snapshot back (merged into anything it gained since), and on the target the plays carried in
/// come off while star, rating and last play go back only where they still hold the merged value.
fn restore(
    conn: &Connection,
    target_seq: i64,
    item_type: &str,
    old_id: &str,
    new_id: &str,
    applied: &mut Applied,
) -> rusqlite::Result<()> {
    let logged: Vec<(String, Option<String>, Option<String>)> = conn
        .prepare_cached("SELECT user, old_row, new_row FROM carry_log WHERE seq = ?1 AND item_type = ?2")?
        .query_map(params![target_seq, item_type], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (user, old_text, new_text) in logged {
        let Some(old) = old_text.and_then(|text| serde_json::from_str::<AnnRow>(&text).ok()) else {
            continue;
        };
        let before = new_text.and_then(|text| serde_json::from_str::<AnnRow>(&text).ok());
        let revived = match annotation_of(conn, &user, item_type, old_id)? {
            Some(since) => merged(&old, &since),
            None => old.clone(),
        };
        write_annotation(conn, &user, item_type, old_id, &revived)?;
        if let Some(now) = annotation_of(conn, &user, item_type, new_id)? {
            let base = before.clone().unwrap_or_default();
            let carried_in = match &before {
                Some(before) => merged(&old, before),
                None => old.clone(),
            };
            let mut next = now.clone();
            next.play_count = now.play_count.saturating_sub(old.play_count).max(0);
            if now.starred == carried_in.starred && now.starred_utc == carried_in.starred_utc {
                next.starred = base.starred;
                next.starred_utc = base.starred_utc.clone();
            }
            if now.rating == carried_in.rating {
                next.rating = base.rating;
                next.rated_utc = base.rated_utc.clone();
            }
            if now.last_played_utc == carried_in.last_played_utc {
                next.last_played_utc = base.last_played_utc.clone();
            }
            if before.is_none() && next.is_blank() {
                delete_annotation(conn, &user, item_type, new_id)?;
            } else {
                write_annotation(conn, &user, item_type, new_id, &next)?;
            }
        }
        applied.users.insert(user);
    }
    Ok(())
}

fn mark_carried(conn: &Connection, seqs: &[i64]) -> rusqlite::Result<()> {
    let mut statement =
        conn.prepare_cached("UPDATE id_merge SET carried = 1 WHERE seq = ?1 AND carried = 0")?;
    for seq in seqs {
        statement.execute([seq])?;
    }
    Ok(())
}

pub(crate) fn open_purges(conn: &Connection, limit: usize) -> rusqlite::Result<Vec<(i64, String)>> {
    let mut statement =
        conn.prepare_cached("SELECT seq, song_id FROM purge_log WHERE cleaned = 0 ORDER BY seq LIMIT ?1")?;
    let rows = statement
        .query_map([i64::try_from(limit).unwrap_or(i64::MAX)], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn mark_cleaned(conn: &Connection, seqs: &[i64]) -> rusqlite::Result<()> {
    let mut statement = conn.prepare_cached("UPDATE purge_log SET cleaned = 1 WHERE seq = ?1")?;
    for seq in seqs {
        statement.execute([seq])?;
    }
    Ok(())
}

/// Takes removed song ids out of playlists (positions closed up), play queues (the current song
/// cleared when it was one of them), bookmarks and annotations. Play history keeps them.
pub(crate) fn clear_purged(conn: &Connection, ids: &[String]) -> rusqlite::Result<Applied> {
    let gone: HashSet<&str> = ids.iter().map(String::as_str).collect();
    let mut applied = Applied::default();
    let mut lists: BTreeSet<String> = BTreeSet::new();
    {
        let mut statement =
            conn.prepare_cached("SELECT DISTINCT playlist_id FROM playlist_track WHERE song_id = ?1")?;
        for id in ids {
            for list in statement.query_map([id], |row| row.get::<_, String>(0))? {
                lists.insert(list?);
            }
        }
    }
    for list in &lists {
        let tracks: Vec<(String, String)> = conn
            .prepare_cached(
                "SELECT song_id, added_utc FROM playlist_track WHERE playlist_id = ?1 ORDER BY position",
            )?
            .query_map([list], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        conn.prepare_cached("DELETE FROM playlist_track WHERE playlist_id = ?1")?
            .execute([list])?;
        let mut position = 0i64;
        for (song_id, added_utc) in tracks {
            if gone.contains(song_id.as_str()) {
                continue;
            }
            conn.prepare_cached(
                "INSERT INTO playlist_track (playlist_id, position, song_id, added_utc) VALUES (?1, ?2, ?3, ?4)",
            )?
            .execute(params![list, position, song_id, added_utc])?;
            position += 1;
        }
        applied.playlists = true;
    }
    let queues: Vec<(String, Option<String>, Option<i64>, String)> = conn
        .prepare_cached("SELECT username, current_id, current_index, song_ids_json FROM play_queue")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (user, current, index, text) in queues {
        let list = id_list(&text);
        let current_gone = current.as_deref().is_some_and(|id| gone.contains(id));
        if !current_gone && !list.iter().any(|id| gone.contains(id.as_str())) {
            continue;
        }
        let kept: Vec<String> = list
            .iter()
            .filter(|id| !gone.contains(id.as_str()))
            .cloned()
            .collect();
        if kept.is_empty() {
            conn.prepare_cached("DELETE FROM play_queue WHERE username = ?1")?
                .execute([&user])?;
            continue;
        }
        let (current, index) = if current_gone {
            (None, None)
        } else {
            let index = index.map(|at| {
                let upto = usize::try_from(at).unwrap_or(0).min(list.len());
                let before = list[..upto]
                    .iter()
                    .filter(|id| gone.contains(id.as_str()))
                    .count();
                at - i64::try_from(before).unwrap_or(0)
            });
            (current, index)
        };
        conn.prepare_cached(
            "UPDATE play_queue SET current_id = ?1, current_index = ?2, song_ids_json = ?3 WHERE username = ?4",
        )?
        .execute(params![current, index, to_json(&kept)?, user])?;
    }
    for id in ids {
        conn.prepare_cached("DELETE FROM bookmark WHERE song_id = ?1")?
            .execute([id])?;
        let users: Vec<String> = conn
            .prepare_cached("SELECT username FROM annotation WHERE item_type = 'song' AND item_id = ?1")?
            .query_map([id], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if !users.is_empty() {
            conn.prepare_cached("DELETE FROM annotation WHERE item_type = 'song' AND item_id = ?1")?
                .execute([id])?;
            applied.users.extend(users);
        }
    }
    Ok(applied)
}

/// Every song id user data names anywhere.
pub(crate) fn userdata_song_ids(conn: &Connection) -> rusqlite::Result<BTreeSet<String>> {
    let mut ids = BTreeSet::new();
    for sql in [
        "SELECT DISTINCT item_id FROM annotation WHERE item_type = 'song'",
        "SELECT DISTINCT song_id FROM playlist_track",
        "SELECT DISTINCT current_id FROM play_queue WHERE current_id IS NOT NULL",
        "SELECT DISTINCT song_id FROM bookmark",
        "SELECT DISTINCT song_id FROM scrobble_history",
        "SELECT DISTINCT bound_song_id FROM external_track WHERE bound_song_id IS NOT NULL",
    ] {
        let mut statement = conn.prepare(sql)?;
        for id in statement.query_map([], |row| row.get::<_, String>(0))? {
            ids.insert(id?);
        }
    }
    for sql in [
        "SELECT song_ids_json FROM play_queue",
        "SELECT entry_ids_json FROM share",
    ] {
        let mut statement = conn.prepare(sql)?;
        for text in statement.query_map([], |row| row.get::<_, String>(0))? {
            ids.extend(id_list(&text?));
        }
    }
    Ok(ids)
}

/// The old ids of song merges still waiting to be carried.
fn open_song_olds(conn: &Connection) -> rusqlite::Result<HashSet<String>> {
    conn.prepare_cached("SELECT old_id FROM id_merge WHERE kind = 'song' AND carried = 0")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect()
}

/// The ids among `ids` that name a song only through an alias, with the id the song has now,
/// leaving out ids an open merge row already carries.
fn aliased_only(conn: &Connection, ids: &BTreeSet<String>) -> rusqlite::Result<Vec<(String, String)>> {
    let open = open_song_olds(conn)?;
    let mut found = Vec::new();
    for id in ids {
        if open.contains(id) {
            continue;
        }
        if let Some(resolved) = id_authority::resolve(conn, IdKind::Song, id)?
            && resolved.via_alias
        {
            found.push((id.clone(), resolved.live_id));
        }
    }
    Ok(found)
}

#[cfg(test)]
#[path = "carry_tests.rs"]
mod tests;
