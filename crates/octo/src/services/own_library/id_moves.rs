//! How album and artist ids follow their songs. Each commit unit snapshots its songs' album and
//! credits before it writes and compares them at its end: a song that left album A for album B,
//! or a credit that went from artist X to artist Y, is a move kept in `id_leaving`. A key's
//! moves are dropped once it gains a present song or loses one to missing or trash. A key left
//! with no present songs whose every leaving song moved merges into the key most of them went
//! to, and the merge is queued in `id_merge` for the carry worker.

use std::collections::{BTreeMap, BTreeSet};

use octo_library::ids::{self, UNKNOWN_ARTIST, VARIOUS_ARTISTS};
use rusqlite::{Connection, OptionalExtension, params};

use super::error::LibraryError;
use super::id_authority::{self, IdKind};
use super::rows;

/// The origin of merges a scan writes.
pub const SCAN: &str = "scan";

/// The origin of merges a door commit writes when no run asked for it.
pub const DOOR: &str = "octo";

/// What wrote a merge: an edit run's id, [`SCAN`], or a door's label; and the reverse merges an
/// Undo run asks not to queue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Origin {
    pub label: String,
    pub suppress: Vec<Suppressed>,
}

/// A merge the emptied rule still makes but does not queue: the rows merge and the alias is
/// written, and no `id_merge` row moves user data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Suppressed {
    pub kind: IdKind,
    pub old_id: String,
    pub new_id: String,
}

impl Origin {
    pub fn scan() -> Origin {
        Origin::door(SCAN)
    }

    pub fn run(id: &str) -> Origin {
        Origin::door(id)
    }

    pub fn door(label: &str) -> Origin {
        Origin {
            label: label.to_owned(),
            suppress: Vec::new(),
        }
    }

    fn suppresses(&self, kind: IdKind, old_id: &str, new_id: &str) -> bool {
        self.suppress
            .iter()
            .any(|s| s.kind == kind && s.old_id == old_id && s.new_id == new_id)
    }
}

/// A queued merge's kind, as `id_merge.kind` stores it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergeKind {
    Album,
    Artist,
    Song,
    UndoCarry,
}

impl MergeKind {
    pub fn name(self) -> &'static str {
        match self {
            MergeKind::Album => "album",
            MergeKind::Artist => "artist",
            MergeKind::Song => "song",
            MergeKind::UndoCarry => "undo_carry",
        }
    }

    fn of(kind: IdKind) -> MergeKind {
        match kind {
            IdKind::Album => MergeKind::Album,
            IdKind::Artist => MergeKind::Artist,
            IdKind::Song => MergeKind::Song,
        }
    }
}

/// `id_leaving.kind` of an album or artist key.
fn leaving_kind(kind: IdKind) -> &'static str {
    match kind {
        IdKind::Album => "album",
        IdKind::Artist => "artist",
        IdKind::Song => "song",
    }
}

/// One song as a unit saw it: present or not, its album, and its credits as
/// `(role, sub_role, artist key)`, position left out.
#[derive(Clone, Debug, PartialEq, Eq)]
struct SongState {
    present: bool,
    album: Option<i64>,
    credits: BTreeSet<(String, String, i64)>,
}

fn snapshot(conn: &Connection, sk: i64) -> Result<Option<SongState>, LibraryError> {
    let row: Option<(bool, Option<i64>)> = conn
        .prepare_cached("SELECT rel_path IS NOT NULL, album_fk FROM song WHERE sk = ?1")?
        .query_row([sk], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?;
    let Some((present, album)) = row else {
        return Ok(None);
    };
    let credits = conn
        .prepare_cached("SELECT role, sub_role, rk FROM song_artist WHERE sk = ?1")?
        .query_map([sk], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<rusqlite::Result<BTreeSet<(String, String, i64)>>>()?;
    Ok(Some(SongState {
        present,
        album,
        credits,
    }))
}

/// The songs one commit writes, as they were before it wrote. The first snapshot of a song wins.
#[derive(Clone, Debug, Default)]
pub struct Unit {
    before: BTreeMap<i64, Option<SongState>>,
}

impl Unit {
    pub fn new() -> Unit {
        Unit::default()
    }

    /// Snapshots these songs now, before the commit writes them.
    pub fn add(&mut self, conn: &Connection, sks: &[i64]) -> Result<(), LibraryError> {
        for sk in sks {
            if !self.before.contains_key(sk) {
                let state = snapshot(conn, *sk)?;
                self.before.insert(*sk, state);
            }
        }
        Ok(())
    }

    /// A song the commit created: it had no row before.
    pub fn add_new(&mut self, sk: i64) {
        self.before.entry(sk).or_insert(None);
    }

    pub fn is_empty(&self) -> bool {
        self.before.is_empty()
    }
}

/// What a unit's comparison found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Recorded {
    /// Albums a song moved away from.
    pub album_from: BTreeSet<i64>,
    /// Artists a credit moved away from.
    pub artist_from: BTreeSet<i64>,
    /// Every artist the unit's songs credited before or after.
    pub artist_keys: BTreeSet<i64>,
}

/// The artists that stand for no one: their credits never move and they never merge.
fn placeholder_artists(conn: &Connection) -> Result<BTreeSet<i64>, LibraryError> {
    Ok(conn
        .prepare_cached("SELECT rk FROM artist WHERE name_key IN (?1, ?2)")?
        .query_map(
            params![ids::go_lower(VARIOUS_ARTISTS), ids::go_lower(UNKNOWN_ARTIST)],
            |row| row.get(0),
        )?
        .collect::<rusqlite::Result<_>>()?)
}

type ByRole = BTreeMap<(String, String), BTreeSet<i64>>;

fn by_role(credits: &BTreeSet<(String, String, i64)>) -> ByRole {
    let mut grouped = ByRole::new();
    for (role, sub_role, rk) in credits {
        grouped
            .entry((role.clone(), sub_role.clone()))
            .or_default()
            .insert(*rk);
    }
    grouped
}

/// What one present song's credits did between two snapshots.
#[derive(Default)]
struct Credits {
    moves: BTreeMap<(i64, i64), i64>,
    from: BTreeSet<i64>,
    gained: BTreeSet<i64>,
    lost: BTreeSet<i64>,
}

/// Per (role, sub_role): exactly one artist removed and one added is a move from the first to the
/// second. Every added artist gained a present song. A removed artist the song no longer credits
/// in any role, and that is not the source of a move, lost one.
fn compare_credits(was: &SongState, now: &SongState, placeholders: &BTreeSet<i64>, out: &mut Credits) {
    let before = by_role(&was.credits);
    let after = by_role(&now.credits);
    let still: BTreeSet<i64> = now.credits.iter().map(|(_, _, rk)| *rk).collect();
    let empty = BTreeSet::new();
    let roles: BTreeSet<&(String, String)> = before.keys().chain(after.keys()).collect();
    let mut removed_all: BTreeSet<i64> = BTreeSet::new();
    let mut sources: BTreeSet<i64> = BTreeSet::new();
    for role in roles {
        let b = before.get(role).unwrap_or(&empty);
        let a = after.get(role).unwrap_or(&empty);
        let removed: Vec<i64> = b.difference(a).copied().collect();
        let added: Vec<i64> = a.difference(b).copied().collect();
        out.gained.extend(added.iter().copied());
        removed_all.extend(removed.iter().copied());
        if let ([x], [y]) = (removed.as_slice(), added.as_slice())
            && !placeholders.contains(x)
        {
            *out.moves.entry((*x, *y)).or_insert(0) += 1;
            out.from.insert(*x);
            sources.insert(*x);
        }
    }
    for rk in removed_all {
        if !still.contains(&rk) && !sources.contains(&rk) {
            out.lost.insert(rk);
        }
    }
}

fn end_episodes(conn: &Connection, kind: &str, keys: &BTreeSet<i64>) -> Result<(), LibraryError> {
    let mut delete = conn.prepare_cached("DELETE FROM id_leaving WHERE kind = ?1 AND from_key = ?2")?;
    for key in keys {
        delete.execute(params![kind, key])?;
    }
    Ok(())
}

fn add_leaving(
    conn: &Connection,
    kind: &str,
    from: i64,
    to: i64,
    n: i64,
    at: i64,
) -> Result<(), LibraryError> {
    if from == to {
        return Ok(());
    }
    conn.prepare_cached(
        "INSERT INTO id_leaving (kind, from_key, to_key, n, at) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(kind, from_key, to_key) DO UPDATE SET n = n + excluded.n, at = max(at, excluded.at)",
    )?
    .execute(params![kind, from, to, n, at])?;
    Ok(())
}

/// Compares the unit's songs now with their snapshots and writes the moves. Keys that gained a
/// present song lose their earlier moves first; keys that lost one to missing lose every move,
/// this unit's included. A song whose row is gone (merged into another, or purged) is neither.
pub fn record(conn: &Connection, unit: &Unit, now_ms: i64) -> Result<Recorded, LibraryError> {
    let placeholders = placeholder_artists(conn)?;
    let mut recorded = Recorded::default();
    let mut album_moves: BTreeMap<(i64, i64), i64> = BTreeMap::new();
    let mut album_gained: BTreeSet<i64> = BTreeSet::new();
    let mut album_lost: BTreeSet<i64> = BTreeSet::new();
    let mut credits = Credits::default();
    for (sk, before) in &unit.before {
        let after = snapshot(conn, *sk)?;
        for state in before.iter().chain(after.iter()) {
            recorded
                .artist_keys
                .extend(state.credits.iter().map(|(_, _, rk)| *rk));
        }
        let Some(after) = after else {
            continue;
        };
        let was = before.as_ref().filter(|state| state.present);
        match (was, after.present) {
            (Some(was), true) => {
                match (was.album, after.album) {
                    (Some(a), Some(b)) if a != b => {
                        *album_moves.entry((a, b)).or_insert(0) += 1;
                        recorded.album_from.insert(a);
                        album_gained.insert(b);
                    }
                    (None, Some(b)) => {
                        album_gained.insert(b);
                    }
                    (Some(a), None) => {
                        album_lost.insert(a);
                    }
                    _ => {}
                }
                compare_credits(was, &after, &placeholders, &mut credits);
            }
            (None, true) => {
                album_gained.extend(after.album);
                credits.gained.extend(after.credits.iter().map(|(_, _, rk)| *rk));
            }
            (Some(was), false) => {
                album_lost.extend(was.album);
                credits.lost.extend(was.credits.iter().map(|(_, _, rk)| *rk));
            }
            (None, false) => {}
        }
    }
    end_episodes(conn, "album", &album_gained)?;
    end_episodes(conn, "artist", &credits.gained)?;
    for ((from, to), n) in &album_moves {
        add_leaving(conn, "album", *from, *to, *n, now_ms)?;
    }
    for ((from, to), n) in &credits.moves {
        add_leaving(conn, "artist", *from, *to, *n, now_ms)?;
    }
    end_episodes(conn, "album", &album_lost)?;
    end_episodes(conn, "artist", &credits.lost)?;
    recorded.artist_from = credits.from;
    Ok(recorded)
}

fn has_present(conn: &Connection, kind: IdKind, key: i64) -> Result<bool, LibraryError> {
    let sql = match kind {
        IdKind::Album => "SELECT EXISTS (SELECT 1 FROM song WHERE album_fk = ?1 AND rel_path IS NOT NULL)",
        IdKind::Artist => {
            "SELECT EXISTS (SELECT 1 FROM song_artist sa JOIN song s ON s.sk = sa.sk
                 WHERE sa.rk = ?1 AND s.rel_path IS NOT NULL)"
        }
        IdKind::Song => "SELECT EXISTS (SELECT 1 FROM song WHERE sk = ?1 AND rel_path IS NOT NULL)",
    };
    Ok(conn.prepare_cached(sql)?.query_row([key], |row| row.get(0))?)
}

/// The key `key`'s leaving songs mostly went to: the largest count, then the oldest key, then
/// the smallest. A target that is gone, is the key itself, has no present songs, or (for
/// artists) stands for no one is passed over.
fn best_target(
    conn: &Connection,
    kind: IdKind,
    key: i64,
    placeholders: &BTreeSet<i64>,
) -> Result<Option<i64>, LibraryError> {
    let sql = format!(
        "SELECT l.to_key FROM id_leaving l JOIN {table} t ON t.{column} = l.to_key
         WHERE l.kind = ?1 AND l.from_key = ?2 AND l.to_key != ?2
         ORDER BY l.n DESC, t.created_utc ASC, l.to_key ASC",
        table = kind.table(),
        column = kind.key(),
    );
    let targets = conn
        .prepare_cached(&sql)?
        .query_map(params![leaving_kind(kind), key], |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<i64>>>()?;
    for target in targets {
        if kind == IdKind::Artist && placeholders.contains(&target) {
            continue;
        }
        if has_present(conn, kind, target)? {
            return Ok(Some(target));
        }
    }
    Ok(None)
}

/// Merges `old` into `target` and carries its story: the target keeps the earlier dates, moves
/// that went to `old` now go to `target` (summed, self moves dropped), `old`'s own moves go, and
/// the merge is queued unless the origin suppresses it. Answers the queued row.
fn merge_key(
    conn: &Connection,
    kind: IdKind,
    old: i64,
    target: i64,
    origin: &Origin,
    now_ms: i64,
) -> Result<Option<i64>, LibraryError> {
    let old_id = id_authority::current_id(conn, kind, old)?.ok_or(LibraryError::Changed)?;
    let new_id = id_authority::current_id(conn, kind, target)?.ok_or(LibraryError::Changed)?;
    match kind {
        IdKind::Album => {
            conn.execute(
                "UPDATE album SET
                     created_utc = min(created_utc, (SELECT created_utc FROM album WHERE ak = ?1)),
                     birth_utc = coalesce(
                         min(birth_utc, (SELECT birth_utc FROM album WHERE ak = ?1)),
                         birth_utc,
                         (SELECT birth_utc FROM album WHERE ak = ?1))
                 WHERE ak = ?2",
                params![old, target],
            )?;
        }
        IdKind::Artist => {
            conn.execute(
                "UPDATE artist SET created_utc = min(created_utc, (SELECT created_utc FROM artist WHERE rk = ?1))
                 WHERE rk = ?2",
                params![old, target],
            )?;
        }
        IdKind::Song => {}
    }
    id_authority::merge_into(conn, kind, old, target)?;
    let name = leaving_kind(kind);
    let inbound = conn
        .prepare_cached("SELECT from_key, n, at FROM id_leaving WHERE kind = ?1 AND to_key = ?2")?
        .query_map(params![name, old], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<(i64, i64, i64)>>>()?;
    conn.prepare_cached("DELETE FROM id_leaving WHERE kind = ?1 AND (to_key = ?2 OR from_key = ?2)")?
        .execute(params![name, old])?;
    for (from, n, at) in inbound {
        add_leaving(conn, name, from, target, n, at)?;
    }
    if origin.suppresses(kind, &old_id, &new_id) {
        return Ok(None);
    }
    Ok(Some(insert_merge(
        conn,
        MergeKind::of(kind),
        &old_id,
        &new_id,
        &origin.label,
        now_ms,
        None,
    )?))
}

fn emptied(
    conn: &Connection,
    kind: IdKind,
    keys: BTreeSet<i64>,
    origin: &Origin,
    now_ms: i64,
) -> Result<Vec<i64>, LibraryError> {
    let placeholders = placeholder_artists(conn)?;
    let mut queued = Vec::new();
    let mut waiting = keys;
    // A key whose moves all point at another emptied key has no target until that key merges on
    // and its moves are re-pointed past it, so the rule runs again over the keys left waiting
    // until a round merges nothing.
    loop {
        let mut next = BTreeSet::new();
        let mut merged = false;
        for key in waiting {
            if id_authority::current_id(conn, kind, key)?.is_none() {
                continue;
            }
            if kind == IdKind::Artist && placeholders.contains(&key) {
                continue;
            }
            if has_present(conn, kind, key)? {
                continue;
            }
            let Some(target) = best_target(conn, kind, key, &placeholders)? else {
                next.insert(key);
                continue;
            };
            queued.extend(merge_key(conn, kind, key, target, origin, now_ms)?);
            merged = true;
        }
        if !merged || next.is_empty() {
            return Ok(queued);
        }
        waiting = next;
    }
}

/// The emptied rule over these albums. Answers the `id_merge` rows written.
pub fn emptied_albums(
    conn: &Connection,
    keys: &BTreeSet<i64>,
    origin: &Origin,
    now_ms: i64,
) -> Result<Vec<i64>, LibraryError> {
    emptied(conn, IdKind::Album, keys.clone(), origin, now_ms)
}

/// The emptied rule over these artists; `None` is every artist with moves recorded.
pub fn emptied_artists(
    conn: &Connection,
    keys: Option<&BTreeSet<i64>>,
    origin: &Origin,
    now_ms: i64,
) -> Result<Vec<i64>, LibraryError> {
    let keys = match keys {
        Some(keys) => keys.clone(),
        None => conn
            .prepare_cached(
                "SELECT DISTINCT from_key FROM id_leaving WHERE kind = 'artist' ORDER BY from_key",
            )?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<BTreeSet<i64>>>()?,
    };
    emptied(conn, IdKind::Artist, keys, origin, now_ms)
}

/// The end of a door commit, after its album refresh: the unit's moves, its artists re-checked
/// for missing, then the emptied rule over the albums and artists its songs left.
pub fn finish_door(
    conn: &Connection,
    unit: &Unit,
    origin: &Origin,
    now_ms: i64,
) -> Result<Recorded, LibraryError> {
    let recorded = record(conn, unit, now_ms)?;
    rows::prune_missing_artists_for(conn, &recorded.artist_keys, now_ms)?;
    emptied_albums(conn, &recorded.album_from, origin, now_ms)?;
    emptied_artists(conn, Some(&recorded.artist_from), origin, now_ms)?;
    Ok(recorded)
}

/// Queues one merge for the carry worker. Answers its `seq`.
pub fn insert_merge(
    conn: &Connection,
    kind: MergeKind,
    old_id: &str,
    new_id: &str,
    origin: &str,
    now_ms: i64,
    target_seq: Option<i64>,
) -> Result<i64, LibraryError> {
    conn.prepare_cached(
        "INSERT INTO id_merge (kind, old_id, new_id, origin, at, carried, target_seq)
         VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6)",
    )?
    .execute(params![kind.name(), old_id, new_id, origin, now_ms, target_seq])?;
    Ok(conn.last_insert_rowid())
}

/// Song `from` merges into song `into` and the merge is queued.
pub fn merge_song(
    conn: &Connection,
    from: i64,
    into: i64,
    origin: &str,
    now_ms: i64,
) -> Result<(), LibraryError> {
    let old_id = id_authority::current_id(conn, IdKind::Song, from)?.ok_or(LibraryError::Changed)?;
    let new_id = id_authority::current_id(conn, IdKind::Song, into)?.ok_or(LibraryError::Changed)?;
    id_authority::merge_into(conn, IdKind::Song, from, into)?;
    insert_merge(conn, MergeKind::Song, &old_id, &new_id, origin, now_ms, None)?;
    Ok(())
}

/// Before a song is purged: one `purge_log` row per id it answers to (its live id and every
/// alias), so the carry worker removes them from user data.
pub fn log_purge(conn: &Connection, sk: i64, now_ms: i64) -> Result<(), LibraryError> {
    conn.prepare_cached(
        "INSERT INTO purge_log (song_id, at, cleaned)
         SELECT id, ?2, 0 FROM song WHERE sk = ?1
         UNION SELECT id, ?2, 0 FROM song_alias WHERE sk = ?1",
    )?
    .execute(params![sk, now_ms])?;
    Ok(())
}

/// Before an album or artist row is purged: the moves that name it go.
pub fn purged_key(conn: &Connection, kind: IdKind, key: i64) -> Result<(), LibraryError> {
    conn.prepare_cached("DELETE FROM id_leaving WHERE kind = ?1 AND (from_key = ?2 OR to_key = ?2)")?
        .execute(params![leaving_kind(kind), key])?;
    Ok(())
}

#[cfg(test)]
#[path = "id_moves_tests.rs"]
mod tests;
