//! Adoption in Navidrome mode: every song Navidrome lists in the library takes Navidrome's id by
//! its exact path, in one transaction that first records how Octo's own decisions compare. Rows
//! trading ids go through temporary ids; every id a row gives up stays an alias of it, and an
//! alias is never written for an id live elsewhere.

use std::collections::{BTreeMap, HashMap, HashSet};

use octo_library::{LibPath, SongFacts};
use octo_store::StoreError;
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OptionalExtension, Row, params, params_from_iter};

use super::error::LibraryError;
use super::facts_sql::{SONG_FACT_COLUMNS, columns_sql, placeholders_sql, song_fact_values};
use super::id_authority::{self, AliasWrite, IdKind};
use super::kinds::{CreatedSource, IdOrigin, PairingOutcome};
use super::reports::{AdoptionReport, AlbumCreated, time_text};

/// Rows handled between two checks of the store's lease.
pub const BATCH: usize = 500;

#[derive(Debug, thiserror::Error)]
pub enum AdoptError {
    #[error(transparent)]
    Library(#[from] LibraryError),
    /// The store's lease was lost or the store began closing; nothing may commit.
    #[error(transparent)]
    Store(StoreError),
}

impl From<rusqlite::Error> for AdoptError {
    fn from(error: rusqlite::Error) -> Self {
        AdoptError::Library(LibraryError::Sql(error))
    }
}

/// A song as Navidrome lists it, its path made relative to this library's root.
#[derive(Clone, Debug)]
pub struct NdSong {
    pub id: String,
    pub rel_path: LibPath,
    pub missing: bool,
    pub updated_ms: i64,
    pub birth_ms: Option<i64>,
    pub created_ms: Option<i64>,
    /// What to insert when Octo has no row at the path; kept only for rows the walk found none for.
    pub insert: Option<Box<NewMissing>>,
}

#[derive(Clone, Debug)]
pub struct NewMissing {
    pub facts: SongFacts,
    pub size: i64,
}

#[derive(Clone, Debug)]
pub struct NdAlbum {
    pub id: String,
    pub created_ms: Option<i64>,
}

pub struct AdoptInput {
    pub lib: i64,
    pub walk: i64,
    pub now_ms: i64,
    /// No adoption ran for this library before.
    pub first: bool,
    /// Track ids by path only: Navidrome is older than Octo's rule tables.
    pub path_only: bool,
    pub songs: Vec<NdSong>,
    pub albums: Vec<NdAlbum>,
    /// Navidrome album ids to keep as aliases of Octo album rows.
    pub album_aliases: Vec<(String, i64)>,
    /// Navidrome artist ids to keep as aliases of Octo artist rows.
    pub artist_aliases: Vec<(String, i64)>,
    /// The highest album key when adoption first ran; none before the first.
    pub album_mark: Option<i64>,
}

pub struct AdoptOutcome {
    pub report: AdoptionReport,
    /// Outcomes recorded by this adoption, by name.
    pub checked: BTreeMap<String, u64>,
    /// Recorded changes Navidrome has not scanned yet.
    pub waiting: u64,
    pub album_created: AlbumCreated,
    pub album_mark: i64,
}

/// Calls the checkpoint every [`BATCH`] steps and after every id assignment.
struct Steps<'a> {
    taken: usize,
    checkpoint: &'a mut dyn FnMut() -> Result<(), StoreError>,
}

impl Steps<'_> {
    fn step(&mut self) -> Result<(), AdoptError> {
        self.taken += 1;
        if self.taken.is_multiple_of(BATCH) {
            (self.checkpoint)().map_err(AdoptError::Store)?;
        }
        Ok(())
    }

    fn now(&mut self) -> Result<(), AdoptError> {
        (self.checkpoint)().map_err(AdoptError::Store)
    }
}

#[derive(Clone, Debug)]
struct OctoRow {
    sk: i64,
    id: String,
    present: bool,
    origin: IdOrigin,
    created_pass: Option<i64>,
}

fn octo_row(row: &Row<'_>) -> rusqlite::Result<OctoRow> {
    Ok(OctoRow {
        sk: row.get(0)?,
        id: row.get(1)?,
        present: row.get(2)?,
        origin: row.get(3)?,
        created_pass: row.get(4)?,
    })
}

/// The row at a path: the present one, else the missing row whose claim on it stands (the
/// latest gone first, then the lowest key), as a pass revives one.
fn row_at(conn: &Connection, lib: i64, path: &LibPath) -> rusqlite::Result<Option<OctoRow>> {
    let present = conn
        .prepare_cached(
            "SELECT sk, id, rel_path IS NOT NULL, id_source, created_pass FROM song
             WHERE lib = ?1 AND rel_path = ?2",
        )?
        .query_row(params![lib, path.as_bytes()], octo_row)
        .optional()?;
    if present.is_some() {
        return Ok(present);
    }
    conn.prepare_cached(
        "SELECT sk, id, rel_path IS NOT NULL, id_source, created_pass FROM song
         WHERE lib = ?1 AND rel_path IS NULL AND last_rel_path = ?2 AND claim_released = 0
         ORDER BY missing_since DESC, sk LIMIT 1",
    )?
    .query_row(params![lib, path.as_bytes()], octo_row)
    .optional()
}

/// The row holding `id` live: its key, whether it is present, and its library.
fn holder(conn: &Connection, id: &str) -> rusqlite::Result<Option<(i64, bool, i64)>> {
    conn.prepare_cached("SELECT sk, rel_path IS NOT NULL, lib FROM song WHERE id = ?1")?
        .query_row([id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .optional()
}

/// Adopts Navidrome's ids, dates and aliases for one library. Every write happens in the caller's
/// transaction; `checkpoint` answers an error when the transaction must not commit.
pub fn adopt(
    conn: &Connection,
    input: &AdoptInput,
    checkpoint: &mut dyn FnMut() -> Result<(), StoreError>,
) -> Result<AdoptOutcome, AdoptError> {
    let mut steps = Steps { taken: 0, checkpoint };
    let mut report = AdoptionReport {
        walk: input.walk,
        first: input.first,
        path_only: input.path_only,
        ..AdoptionReport::default()
    };
    let album_mark = match input.album_mark {
        Some(mark) => mark,
        None => conn.query_row("SELECT coalesce(max(ak), 0) FROM album", [], |row| row.get(0))?,
    };

    let (winners, losers) = one_per_path(&input.songs, &mut report);
    let mut matched: Vec<(&NdSong, OctoRow)> = Vec::new();
    let mut unmatched: Vec<&NdSong> = Vec::new();
    for song in &winners {
        steps.step()?;
        match row_at(conn, input.lib, &song.rel_path)? {
            Some(row) => matched.push((song, row)),
            None => unmatched.push(song),
        }
    }
    report.matched = matched.len() as u64;

    // Octo's own decisions are recorded while every row still holds the id Octo gave it.
    let (checked, waiting) = record_outcomes(conn, input, &winners, &matched, &mut steps)?;

    let behind = take_ids(conn, &matched, &mut report, &mut steps)?;
    for (song, row) in &matched {
        steps.step()?;
        if song.missing && row.present {
            report
                .missing_file_present
                .add(|| song.rel_path.display().into_owned());
        }
        if !row.present {
            report.adopted_missing += 1;
        }
        if behind.contains(&row.sk) {
            continue;
        }
        if write_dates(conn, row.sk, song)? {
            report.dates_adopted += 1;
        }
    }
    insert_missing(conn, input, &unmatched, &mut report, &mut steps)?;
    alias_losers(conn, input.lib, &losers, &mut report, &mut steps)?;
    let mut album_created = AlbumCreated::default();
    if !input.path_only {
        group_aliases(conn, input, &mut report, &mut steps)?;
        album_dates(
            conn,
            input,
            album_mark,
            &mut album_created,
            &mut report,
            &mut steps,
        )?;
    }
    Ok(AdoptOutcome {
        report,
        checked,
        waiting,
        album_created,
        album_mark,
    })
}

/// One Navidrome row per path: a present row before a missing one, then the one updated last,
/// then the lower id. Answers the winners and each other row with the winner of its path.
fn one_per_path<'a>(
    songs: &'a [NdSong],
    report: &mut AdoptionReport,
) -> (Vec<&'a NdSong>, Vec<(&'a NdSong, &'a NdSong)>) {
    let mut by_path: BTreeMap<&[u8], Vec<&NdSong>> = BTreeMap::new();
    for song in songs {
        by_path.entry(song.rel_path.as_bytes()).or_default().push(song);
    }
    let mut winners = Vec::with_capacity(by_path.len());
    let mut losers = Vec::new();
    for (_, mut rows) in by_path {
        rows.sort_by(|a, b| {
            a.missing
                .cmp(&b.missing)
                .then(b.updated_ms.cmp(&a.updated_ms))
                .then_with(|| a.id.cmp(&b.id))
        });
        let winner = rows[0];
        for loser in &rows[1..] {
            report.duplicate_paths.add(|| {
                format!(
                    "{}: {} kept, {} its alias",
                    winner.rel_path.display(),
                    winner.id,
                    loser.id
                )
            });
            losers.push((*loser, winner));
        }
        winners.push(winner);
    }
    (winners, losers)
}

/// Fills Navidrome's side of every unchecked change of the library whose path Navidrome now
/// lists present, and records a row for each song Octo minted an id for since the last
/// adoption. Answers the outcomes by name and the changes still waiting.
fn record_outcomes(
    conn: &Connection,
    input: &AdoptInput,
    winners: &[&NdSong],
    matched: &[(&NdSong, OctoRow)],
    steps: &mut Steps<'_>,
) -> Result<(BTreeMap<String, u64>, u64), AdoptError> {
    let at_path: HashMap<&[u8], &NdSong> = winners
        .iter()
        .map(|song| (song.rel_path.as_bytes(), *song))
        .collect();
    let mut checked: BTreeMap<String, u64> = BTreeMap::new();
    let mut waiting = 0u64;
    let unchecked: Vec<(i64, Option<Vec<u8>>, String, Option<i64>, bool)> = conn
        .prepare(
            "SELECT p.pk, p.to_path, p.octo_id, s.sk, coalesce(s.rel_path IS NOT NULL, 0)
             FROM pairing p LEFT JOIN song s ON s.sk = p.sk
             WHERE p.lib = ?1 AND p.outcome IS NULL ORDER BY p.pk",
        )?
        .query_map([input.lib], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (pk, to_path, octo_id, song, present) in unchecked {
        steps.step()?;
        let navidrome = to_path
            .as_deref()
            .and_then(|path| at_path.get(path))
            .filter(|song| !song.missing);
        let outcome = if song.is_none() || !present {
            PairingOutcome::NotComparable
        } else if let Some(theirs) = navidrome {
            if input.first {
                PairingOutcome::NotComparable
            } else if theirs.id == octo_id {
                PairingOutcome::Same
            } else {
                match id_authority::resolve(conn, IdKind::Song, &theirs.id)? {
                    Some(found) if Some(found.key) == song => PairingOutcome::Same,
                    Some(_) => PairingOutcome::OrderDiffers,
                    None => PairingOutcome::OctoKeptNavidromeLost,
                }
            }
        } else {
            waiting += 1;
            continue;
        };
        conn.execute(
            "UPDATE pairing SET navidrome_id = ?2, outcome = ?3, checked_walk = ?4, checked_utc = ?5
             WHERE pk = ?1",
            params![
                pk,
                navidrome.map(|song| song.id.as_str()),
                outcome,
                input.walk,
                input.now_ms
            ],
        )?;
        *checked.entry(outcome.name().to_owned()).or_default() += 1;
    }
    if !input.first {
        for (song, row) in matched {
            steps.step()?;
            if row.origin != IdOrigin::Minted || row.id == song.id {
                continue;
            }
            let outcome = if id_authority::resolve(conn, IdKind::Song, &song.id)?.is_some() {
                PairingOutcome::OctoLostNavidromeKept
            } else {
                PairingOutcome::BothNew
            };
            conn.execute(
                "INSERT INTO pairing (lib, sk, from_path, to_path, octo_id, navidrome_id, outcome,
                     pass, at_utc, checked_walk, checked_utc)
                 VALUES (?1, ?2, NULL, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?8)",
                params![
                    input.lib,
                    row.sk,
                    song.rel_path.as_bytes(),
                    row.id,
                    song.id,
                    outcome,
                    row.created_pass.unwrap_or(0),
                    input.now_ms,
                    input.walk
                ],
            )?;
            *checked.entry(outcome.name().to_owned()).or_default() += 1;
        }
    }
    Ok((checked, waiting))
}

struct Change<'a> {
    sk: i64,
    id: &'a str,
    song: &'a NdSong,
}

fn find_root(parent: &mut [usize], mut at: usize) -> usize {
    while parent[at] != at {
        parent[at] = parent[parent[at]];
        at = parent[at];
    }
    at
}

/// Gives each matched row Navidrome's id. A change whose id a present row outside the trades
/// holds is left (Navidrome has not scanned that file's move); a missing holder outside the
/// trades is merged into the row taking its id. Rows trading ids among themselves are assigned in
/// one call. Answers the rows left with their own id.
fn take_ids(
    conn: &Connection,
    matched: &[(&NdSong, OctoRow)],
    report: &mut AdoptionReport,
    steps: &mut Steps<'_>,
) -> Result<HashSet<i64>, AdoptError> {
    let mut changes: Vec<Change<'_>> = Vec::new();
    let mut holders: HashMap<i64, (i64, bool, i64)> = HashMap::new();
    for (song, row) in matched {
        if row.id == song.id {
            continue;
        }
        steps.step()?;
        if let Some(held) = holder(conn, &song.id)? {
            holders.insert(row.sk, held);
        }
        changes.push(Change {
            sk: row.sk,
            id: &song.id,
            song,
        });
    }
    let mut behind: HashSet<i64> = HashSet::new();
    loop {
        let trading: HashSet<i64> = changes.iter().map(|change| change.sk).collect();
        let before = changes.len();
        changes.retain(|change| match holders.get(&change.sk) {
            Some((held_by, true, _)) if !trading.contains(held_by) => {
                behind.insert(change.sk);
                false
            }
            _ => true,
        });
        if changes.len() == before {
            break;
        }
    }
    for (song, row) in matched {
        if behind.contains(&row.sk) {
            report.navidrome_behind.add(|| {
                format!(
                    "{}: Navidrome's {} is still on another file",
                    song.rel_path.display(),
                    song.id
                )
            });
        }
    }
    let trading: HashSet<i64> = changes.iter().map(|change| change.sk).collect();
    for change in &changes {
        if let Some((held_by, false, _)) = holders.get(&change.sk)
            && !trading.contains(held_by)
        {
            steps.step()?;
            id_authority::merge_into(conn, IdKind::Song, *held_by, change.sk)?;
            conn.execute(
                "UPDATE pairing SET sk = ?2 WHERE sk = ?1",
                params![held_by, change.sk],
            )?;
            report
                .merged
                .add(|| format!("{}: took {}", change.song.rel_path.display(), change.id));
        }
    }
    let place: HashMap<i64, usize> = changes
        .iter()
        .enumerate()
        .map(|(at, change)| (change.sk, at))
        .collect();
    let mut parent: Vec<usize> = (0..changes.len()).collect();
    for (at, change) in changes.iter().enumerate() {
        if let Some((held_by, _, _)) = holders.get(&change.sk)
            && let Some(&other) = place.get(held_by)
        {
            let (a, b) = (find_root(&mut parent, at), find_root(&mut parent, other));
            if a != b {
                parent[a] = b;
            }
        }
    }
    let mut groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for at in 0..changes.len() {
        let root = find_root(&mut parent, at);
        groups.entry(root).or_default().push(at);
    }
    let mut chunk: Vec<(i64, String)> = Vec::new();
    for members in groups.into_values() {
        if !chunk.is_empty() && chunk.len() + members.len() > BATCH {
            id_authority::assign_ids(conn, IdKind::Song, &chunk)?;
            steps.now()?;
            chunk.clear();
        }
        chunk.extend(
            members
                .into_iter()
                .map(|at| (changes[at].sk, changes[at].id.to_owned())),
        );
    }
    if !chunk.is_empty() {
        id_authority::assign_ids(conn, IdKind::Song, &chunk)?;
        steps.now()?;
    }
    report.ids_taken = changes.len() as u64;
    Ok(behind)
}

/// Navidrome's birth and creation times and the adopted id source, written only where they
/// differ, so a row with nothing new keeps its generation. Answers whether the row changed.
fn write_dates(conn: &Connection, sk: i64, song: &NdSong) -> rusqlite::Result<bool> {
    let changed = conn.execute(
        "UPDATE song SET id_source = 'adopted',
             birth_utc = coalesce(?2, birth_utc),
             created_utc = coalesce(?3, created_utc),
             created_source = CASE WHEN ?2 IS NULL AND ?3 IS NULL THEN created_source
                                   ELSE 'adopted' END
         WHERE sk = ?1
           AND (id_source != 'adopted'
                OR birth_utc != coalesce(?2, birth_utc)
                OR created_utc != coalesce(?3, created_utc)
                OR (created_source != 'adopted' AND (?2 IS NOT NULL OR ?3 IS NOT NULL)))",
        params![sk, song.birth_ms, song.created_ms],
    )?;
    Ok(changed > 0)
}

/// Navidrome's rows at paths Octo has no row for: a missing row holding the id takes the path as
/// its claim; an id Octo keeps as an alias is left; the rest are inserted as missing.
fn insert_missing(
    conn: &Connection,
    input: &AdoptInput,
    unmatched: &[&NdSong],
    report: &mut AdoptionReport,
    steps: &mut Steps<'_>,
) -> Result<(), AdoptError> {
    let insert = format!(
        "INSERT INTO song (id, id_source, lib, rel_path, last_rel_path, missing_since, birth_utc,
             created_utc, created_source, updated_utc, size, {columns})
         VALUES (?1, 'adopted', ?2, NULL, ?3, ?4, ?5, ?6, 'adopted', ?4, ?7, {values})",
        columns = columns_sql(SONG_FACT_COLUMNS),
        values = placeholders_sql(SONG_FACT_COLUMNS, 8),
    );
    for song in unmatched {
        steps.step()?;
        let path = song.rel_path.display().into_owned();
        match holder(conn, &song.id)? {
            Some((sk, false, lib)) if lib == input.lib => {
                conn.execute(
                    "UPDATE song SET last_rel_path = ?2, claim_released = 0
                     WHERE sk = ?1 AND (last_rel_path != ?2 OR claim_released != 0)",
                    params![sk, song.rel_path.as_bytes()],
                )?;
                write_dates(conn, sk, song)?;
                report.adopted_missing += 1;
                continue;
            }
            Some(_) => {
                report
                    .navidrome_behind
                    .add(|| format!("{path}: Navidrome's {} is still on another file", song.id));
                continue;
            }
            None => {}
        }
        if let Some(found) = id_authority::resolve(conn, IdKind::Song, &song.id)? {
            report
                .missing_as_alias
                .add(|| format!("{path}: {} names {}", song.id, found.live_id));
            continue;
        }
        let Some(new) = song.insert.as_deref() else {
            report.changed_during_walk.add(|| path.clone());
            continue;
        };
        let mut values: Vec<SqlValue> = vec![
            SqlValue::Text(song.id.clone()),
            SqlValue::Integer(input.lib),
            SqlValue::Blob(song.rel_path.as_bytes().to_vec()),
            SqlValue::Integer(input.now_ms),
            SqlValue::Integer(song.birth_ms.or(song.created_ms).unwrap_or(input.now_ms)),
            SqlValue::Integer(song.created_ms.unwrap_or(input.now_ms)),
            SqlValue::Integer(new.size),
        ];
        values.extend(song_fact_values(&new.facts));
        conn.execute(&insert, params_from_iter(values))?;
        let sk = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO pairing (lib, sk, from_path, to_path, octo_id, navidrome_id, outcome, pass,
                 at_utc, checked_walk, checked_utc)
             VALUES (?1, ?2, NULL, ?3, ?4, ?4, 'not-comparable', 0, ?5, ?6, ?5)",
            params![
                input.lib,
                sk,
                song.rel_path.as_bytes(),
                song.id,
                input.now_ms,
                input.walk
            ],
        )?;
        report.inserted_missing.add(|| path.clone());
    }
    Ok(())
}

/// The ids of the other Navidrome rows on a path become aliases of the row at it; a missing row
/// holding one is merged into it; an id live on a present row elsewhere is skipped and reported.
fn alias_losers(
    conn: &Connection,
    lib: i64,
    losers: &[(&NdSong, &NdSong)],
    report: &mut AdoptionReport,
    steps: &mut Steps<'_>,
) -> Result<(), AdoptError> {
    for (loser, winner) in losers {
        steps.step()?;
        let path = winner.rel_path.display().into_owned();
        let Some(into) = row_at(conn, lib, &winner.rel_path)? else {
            report
                .skipped_aliases
                .add(|| format!("{path}: no song for {}", loser.id));
            continue;
        };
        match holder(conn, &loser.id)? {
            Some((sk, _, _)) if sk == into.sk => {}
            Some((sk, false, _)) => {
                id_authority::merge_into(conn, IdKind::Song, sk, into.sk)?;
                conn.execute("UPDATE pairing SET sk = ?2 WHERE sk = ?1", params![sk, into.sk])?;
                report.merged.add(|| format!("{path}: took {}", loser.id));
            }
            Some((_, true, _)) => report
                .skipped_aliases
                .add(|| format!("{path}: {} is live on another song", loser.id)),
            None => match id_authority::add_alias(conn, IdKind::Song, into.sk, &loser.id)? {
                AliasWrite::Written => {}
                AliasWrite::SkippedLive | AliasWrite::SkippedTemporary => report
                    .skipped_aliases
                    .add(|| format!("{path}: {} is live on another song", loser.id)),
            },
        }
    }
    Ok(())
}

/// Navidrome's album and artist ids as aliases of the Octo rows the walk paired them with.
fn group_aliases(
    conn: &Connection,
    input: &AdoptInput,
    report: &mut AdoptionReport,
    steps: &mut Steps<'_>,
) -> Result<(), AdoptError> {
    for (id, ak) in &input.album_aliases {
        steps.step()?;
        let lib: Option<i64> = conn
            .query_row("SELECT lib FROM album WHERE ak = ?1", [ak], |row| row.get(0))
            .optional()?;
        if lib != Some(input.lib) {
            report.changed_during_walk.add(|| format!("album {id}"));
            continue;
        }
        if id_authority::live_key(conn, IdKind::Album, id)? == Some(*ak) {
            continue;
        }
        match id_authority::add_alias(conn, IdKind::Album, *ak, id)? {
            AliasWrite::Written => report.album_aliases += 1,
            AliasWrite::SkippedLive | AliasWrite::SkippedTemporary => report
                .skipped_aliases
                .add(|| format!("album {id} is live on another album")),
        }
    }
    for (id, rk) in &input.artist_aliases {
        steps.step()?;
        let there: Option<i64> = conn
            .query_row("SELECT rk FROM artist WHERE rk = ?1", [rk], |row| row.get(0))
            .optional()?;
        if there.is_none() {
            report.changed_during_walk.add(|| format!("artist {id}"));
            continue;
        }
        if id_authority::live_key(conn, IdKind::Artist, id)? == Some(*rk) {
            continue;
        }
        match id_authority::add_alias(conn, IdKind::Artist, *rk, id)? {
            AliasWrite::Written => report.artist_aliases += 1,
            AliasWrite::SkippedLive | AliasWrite::SkippedTemporary => report
                .skipped_aliases
                .add(|| format!("artist {id} is live on another artist")),
        }
    }
    Ok(())
}

/// Navidrome's `createdAt` for the library's albums. Albums Octo inserted after the first
/// adoption (keys above the mark) and not adopted yet are compared first.
fn album_dates(
    conn: &Connection,
    input: &AdoptInput,
    album_mark: i64,
    created: &mut AlbumCreated,
    report: &mut AdoptionReport,
    steps: &mut Steps<'_>,
) -> Result<(), AdoptError> {
    for album in &input.albums {
        steps.step()?;
        let Some(created_ms) = album.created_ms else {
            continue;
        };
        let Some(found) = id_authority::resolve(conn, IdKind::Album, &album.id)? else {
            report.albums_unmatched.add(|| album.id.clone());
            continue;
        };
        let (lib, created_utc, source): (i64, i64, CreatedSource) = conn.query_row(
            "SELECT lib, created_utc, created_source FROM album WHERE ak = ?1",
            [found.key],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        if lib != input.lib {
            continue;
        }
        if found.key > album_mark && source != CreatedSource::Adopted {
            created.compared += 1;
            if created_utc != created_ms {
                created.differ.add(|| {
                    format!(
                        "{}: Octo {}, Navidrome {}",
                        found.live_id,
                        time_text(created_utc),
                        time_text(created_ms)
                    )
                });
            }
        }
        let changed = conn.execute(
            "UPDATE album SET created_utc = ?2, created_source = 'adopted'
             WHERE ak = ?1 AND (created_utc != ?2 OR created_source != 'adopted')",
            params![found.key, created_ms],
        )?;
        if changed > 0 {
            report.albums_dated += 1;
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "adoption_tests.rs"]
mod tests;
