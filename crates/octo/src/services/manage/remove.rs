//! Remove and Put back. A removed song's file moves to its library's trash,
//! `<root>/.octo-trash/<run>/<rel_path>`, the same place pool removals use; the scanner skips that
//! folder. Its row stays, marked missing as trashed, so Put back revives the same id.

use std::path::{Path, PathBuf};

use octo_library::LibPath;

use crate::services::gate::gated_fs::{self, GatedFsError, PassSet};

pub const TRASH_DIR: &str = ".octo-trash";

/// The trash place, relative to the library's root, of `rel` removed by `run`.
pub fn trash_rel(run: &str, rel: &LibPath) -> LibPath {
    LibPath::from_text(TRASH_DIR)
        .join(&LibPath::from_text(run))
        .join(rel)
}

pub fn abs_of(root: &Path, rel: &LibPath) -> PathBuf {
    root.join(rel.to_os_string())
}

/// What a move did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Moved {
    Done,
    /// Nothing at the place the move starts from.
    Missing,
    /// Something already at the place the move goes to.
    Taken,
}

/// Moves `from` to `to` under `passes`, making `to`'s folders first. Refuses to replace a file.
pub fn move_file(passes: &PassSet, from: &Path, to: &Path) -> Result<Moved, GatedFsError> {
    match gated_fs::lstat(passes, from) {
        Ok(_) => {}
        Err(error) if error.is_not_found() => return Ok(Moved::Missing),
        Err(error) => return Err(error),
    }
    match gated_fs::lstat(passes, to) {
        Ok(_) => return Ok(Moved::Taken),
        Err(error) if error.is_not_found() => {}
        Err(error) => return Err(error),
    }
    if let Some(parent) = to.parent() {
        gated_fs::create_dir_all(passes, parent)?;
    }
    gated_fs::rename(passes, from, to)?;
    Ok(Moved::Done)
}

/// `move_file`, where a file already moved (nothing at `from`, a file at `to`) counts as done, so
/// a run resumed after a stop between the rename and its done row finishes the item.
pub fn settle_move(passes: &PassSet, from: &Path, to: &Path) -> Result<Moved, GatedFsError> {
    match move_file(passes, from, to)? {
        Moved::Missing if gated_fs::is_file(passes, to)? => Ok(Moved::Done),
        moved => Ok(moved),
    }
}

/// Deletes a trashed file for good. A file already gone counts as deleted.
pub fn delete_trashed(passes: &PassSet, trashed: &Path) -> Result<(), GatedFsError> {
    match gated_fs::remove_file(passes, trashed) {
        Err(error) if !error.is_not_found() => Err(error),
        _ => Ok(()),
    }
}

/// A remove run that keeps one copy of a song: the songs it moved to the trash pass their stars,
/// ratings, plays and playlist places to the kept copy, through the own library's carry worker, and a put
/// back takes them off again. Each function works inside the caller's library write.
pub mod keep_marks {
    use rusqlite::{Connection, params};
    use serde_json::{Value, json};

    use super::super::ledger::{self, run_kind};
    use crate::services::own_library::id_moves::{MergeKind, insert_merge};

    /// The `set_json` note of a remove run that keeps `kept`.
    pub fn note(kept: &str) -> Value {
        json!({ "keep": kept })
    }

    /// The kept copy a remove run's note names.
    pub fn kept_of(set_json: Option<&str>) -> Option<String> {
        ledger::object_of(set_json)
            .get("keep")
            .and_then(Value::as_str)
            .map(str::to_string)
    }

    fn to_sql(error: impl std::fmt::Display) -> rusqlite::Error {
        rusqlite::Error::ToSqlConversionFailure(error.to_string().into())
    }

    /// One song merge onto `kept`, under `run`'s origin, for each song `run` moved to the trash
    /// that has none yet. Answers how many it queued.
    pub fn carry(conn: &Connection, run: &str, kept: &str, now_ms: i64) -> rusqlite::Result<usize> {
        let mut queued = 0;
        for removed in ledger::removed_song_ids(conn, run)? {
            if removed == kept {
                continue;
            }
            let known: i64 = conn.query_row(
                "SELECT count(*) FROM id_merge WHERE origin = ?1 AND kind = 'song' AND old_id = ?2 AND new_id = ?3",
                params![run, removed, kept],
                |row| row.get(0),
            )?;
            if known > 0 {
                continue;
            }
            insert_merge(conn, MergeKind::Song, &removed, kept, run, now_ms, None).map_err(to_sql)?;
            queued += 1;
        }
        Ok(queued)
    }

    /// One `undo_carry` row for each song put back by Undo run `undo_run` whose removal by
    /// `target_run` carried its marks, naming that merge. Answers how many it queued.
    pub fn uncarry(
        conn: &Connection,
        undo_run: &str,
        target_run: &str,
        now_ms: i64,
    ) -> rusqlite::Result<usize> {
        let mut statement = conn.prepare(
            "SELECT m.seq, m.old_id, m.new_id
             FROM edit_file u
             JOIN edit_file f ON f.pk = u.undo_of
             JOIN id_merge m ON m.origin = ?2 AND m.kind = 'song' AND m.old_id = f.song_id
             WHERE u.run = ?1 AND u.state = 'done' AND u.changed = 1
               AND NOT EXISTS (SELECT 1 FROM id_merge x
                               WHERE x.kind = 'undo_carry' AND x.origin = ?1 AND x.target_seq = m.seq)
             ORDER BY m.seq",
        )?;
        let merges: Vec<(i64, String, String)> = statement
            .query_map(params![undo_run, target_run], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        for (seq, old_id, new_id) in &merges {
            insert_merge(
                conn,
                MergeKind::UndoCarry,
                old_id,
                new_id,
                undo_run,
                now_ms,
                Some(*seq),
            )
            .map_err(to_sql)?;
        }
        Ok(merges.len())
    }

    /// What `run` owes a kept copy as it stands: a remove run that keeps one carries the songs it
    /// moved so far; a put back of such a run takes off the songs it put back. Safe to call again:
    /// a song is queued once. Answers how many merge rows it queued.
    pub fn settle(conn: &Connection, run: &str, now_ms: i64) -> rusqlite::Result<usize> {
        let Some(row) = ledger::run(conn, run)? else {
            return Ok(0);
        };
        match row.kind.as_str() {
            run_kind::REMOVE => match kept_of(row.set_json.as_deref()) {
                Some(kept) => carry(conn, run, &kept, now_ms),
                None => Ok(0),
            },
            run_kind::UNDO => {
                let Some(target) = row.target_run else {
                    return Ok(0);
                };
                match ledger::run(conn, &target)? {
                    Some(removed)
                        if removed.kind == run_kind::REMOVE
                            && kept_of(removed.set_json.as_deref()).is_some() =>
                    {
                        uncarry(conn, run, &target, now_ms)
                    }
                    _ => Ok(0),
                }
            }
            _ => Ok(0),
        }
    }
}

#[cfg(test)]
mod settle_move_tests {
    use std::path::Path;

    use super::{Moved, settle_move};
    use crate::services::gate::check::{GateCancel, PointOneOutcome, TargetSet};
    use crate::services::gate::gated_fs::PassSet;
    use crate::services::gate::test_kit::TestGate;

    async fn passes_for(root: &Path) -> PassSet {
        let tg = TestGate::new(root, root.join(".unused-pool"));
        let mut unlocked = tg.mint_unlocked();
        match tg
            .gate
            .point_one(&mut unlocked, TargetSet::music_root(), &GateCancel::none())
            .await
        {
            PointOneOutcome::Pass(pass) => pass.into_passes(),
            other => panic!("expected pass, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_move_already_made_before_a_stop_counts_as_done() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let passes = passes_for(root).await;
        let (from, to) = (root.join("A/song.mp3"), root.join(".octo-trash/run-1/A/song.mp3"));
        std::fs::create_dir_all(to.parent().expect("a folder")).expect("folders");
        std::fs::write(&to, b"moved before the stop").expect("trashed");
        assert_eq!(settle_move(&passes, &from, &to).expect("moves"), Moved::Done);
        assert_eq!(std::fs::read(&to).expect("still there"), b"moved before the stop");
    }

    #[tokio::test]
    async fn nothing_at_either_end_is_still_missing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let passes = passes_for(root).await;
        let (from, to) = (root.join("A/song.mp3"), root.join(".octo-trash/run-1/A/song.mp3"));
        assert_eq!(settle_move(&passes, &from, &to).expect("moves"), Moved::Missing);
    }
}
