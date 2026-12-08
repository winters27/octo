//! A pass's reconcile: one write transaction that re-checks the pass's absences against
//! writes since the listing, runs the ported matcher over the library's missing rows
//! and the pass's fresh rows and files, across libraries both ways, marks or holds the absences
//! under the mount proof, purges per `PurgeMissing`, settles taint, witnesses and the proof counter on a whole
//! pass, refreshes folders and albums, and closes or keeps the pass.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use octo_library::LibPath;
use octo_library::ids::IdSource;
use octo_library::matcher::{self, Branch, MatchKey, MatchRow, Pairing, Tiers};
use octo_library::rules::PurgeMissing;
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, ToSql, params};

use super::error::LibraryError;
use super::id_authority::{self, IdKind};
use super::id_moves::{self, Origin, Unit};
use super::kinds::{IdOrigin, PassKind, Taint};
use super::meta::{self, HeldAbsences, LastWholePass, LibraryRow, Witness, WitnessSet};
use super::proof::{self, Proof};
use super::rows::{self, NewSong, TaintWrite};
use super::scanner::{AcceptMode, ReadFile, ReaderSet, WatchWindow, watch_window_key};
use super::walk::FolderSeen;

/// Everything the reconcile of one pass works from.
pub struct ReconcileInput {
    pub lib: i64,
    pub pass: i64,
    pub kind: PassKind,
    /// Rows created in a pass at or after this one are fresh (the pass, or its watcher window's
    /// first pass).
    pub floor: i64,
    pub now_ms: i64,
    pub proof: Proof,
    pub accept: AcceptMode,
    pub full: bool,
    pub present_at_start: usize,
    /// Present rows not listed whose path stat'd "not there", with their generation.
    pub confirmed_absent: Vec<(i64, i64)>,
    /// Files with no row whose PID group waits on the matcher.
    pub pending: Vec<ReadFile>,
    pub listed: Vec<LibPath>,
    pub folders: BTreeMap<LibPath, FolderSeen>,
    pub scope: Vec<LibPath>,
    pub failed: Vec<LibPath>,
    /// Rows the pass's batches wrote.
    pub touched: Vec<i64>,
    pub readers: Arc<ReaderSet>,
    pub ids: Arc<Mutex<Box<dyn IdSource>>>,
    pub reserved: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    pub closes_window: bool,
    pub opens_window: bool,
    /// True when an Octo change hook moved the witness sequence number after the pass listed.
    pub hook_changes_since_listing: bool,
    /// Re-stated witness candidates when `hook_changes_since_listing` is true.
    pub restated_witnesses: Option<Vec<Witness>>,
    /// Re-stated reserve candidates when `hook_changes_since_listing` is true.
    pub restated_reserve: Option<Vec<Witness>>,
    /// True when this whole pass's listing matched an inherited witness on disk.
    pub inherited_matched: bool,
    /// Paths an open move or replacement holds (a held folder holds what is under it); never
    /// chosen as witnesses.
    pub held: super::pending_move::Held,
}

/// The meta key of the last pass that judged absences in a library.
pub fn last_judged_pass_key(lib: i64) -> String {
    format!("last_judged_pass:{lib}")
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReconcileOutput {
    pub proven: bool,
    /// The proof counter after a proven whole pass.
    pub proof_epoch: Option<i64>,
    /// One entry per pairing, and one `Purge` per purged row.
    pub branches: Vec<Branch>,
    pub marked: u64,
    pub held: u64,
    pub purged: u64,
    pub inserted: usize,
    pub accepted: bool,
    /// Files still wait for a whole pass to judge their group's absences; the pass stays open.
    pub unfinished: bool,
    /// Count of present rows in `song` at the end of a proven whole pass.
    pub present_rows: i64,
    /// Witness set persisted on a proven whole pass.
    pub witnesses: Option<WitnessSet>,
    /// Reserve witnesses persisted on a proven whole pass.
    pub reserve: Vec<Witness>,
    /// Whether this pass may clear `inherited` witnesses on the witness copy.
    pub drop_inherited: bool,
}

fn keys(conn: &Connection, sql: &str, values: &[&dyn ToSql]) -> Result<Vec<i64>, LibraryError> {
    let mut statement = conn.prepare_cached(sql)?;
    let rows = statement
        .query_map(values, |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<i64>>>()?;
    Ok(rows)
}

struct Applied<'a> {
    input: &'a ReconcileInput,
    pending: &'a [&'a ReadFile],
    touched: BTreeSet<i64>,
    albums: BTreeSet<i64>,
    used: BTreeSet<MatchKey>,
    paired_old: BTreeSet<i64>,
    branches: Vec<Branch>,
    /// The reconcile commit's songs before it wrote them, under Octo rules.
    unit: Option<Unit>,
}

impl Applied<'_> {
    /// The missing row takes the fresh file or merges the fresh row; a `pairing` row records it.
    fn apply(&mut self, conn: &Connection, pairing: &Pairing) -> Result<(), LibraryError> {
        let MatchKey::Row(old) = pairing.missing else {
            return Ok(());
        };
        if !self.used.insert(pairing.fresh) {
            return Ok(());
        }
        if let Some(unit) = &mut self.unit {
            unit.add(conn, &[old])?;
            if let MatchKey::Row(young) = pairing.fresh {
                unit.add(conn, &[young])?;
            }
        }
        let (octo_id, from_path): (String, Vec<u8>) = conn
            .query_row(
                "SELECT id, COALESCE(rel_path, last_rel_path) FROM song WHERE sk = ?1",
                [old],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
            .ok_or(LibraryError::Changed)?;
        self.albums.extend(rows::albums_of(conn, &[old])?);
        let to_path = match pairing.fresh {
            MatchKey::File(index) => {
                let file = self.pending[index as usize];
                conn.execute(
                    "UPDATE song SET lib = ?1 WHERE sk = ?2 AND lib != ?1",
                    params![self.input.lib, old],
                )?;
                rows::take_file(
                    conn,
                    old,
                    file,
                    self.input.now_ms,
                    TaintWrite::Set(Taint::Seen, self.input.pass),
                )?;
                file.path.clone()
            }
            MatchKey::Row(young) => {
                self.albums.extend(rows::albums_of(conn, &[young])?);
                let path: Vec<u8> = conn
                    .query_row("SELECT rel_path FROM song WHERE sk = ?1", [young], |row| {
                        row.get(0)
                    })
                    .optional()?
                    .ok_or(LibraryError::Changed)?;
                if self.unit.is_some() {
                    rows::merge_young_with(conn, young, old, id_moves::SCAN, self.input.now_ms)?;
                } else {
                    rows::merge_young(conn, young, old, self.input.now_ms)?;
                }
                self.touched.remove(&young);
                LibPath::from_bytes(path)
            }
        };
        rows::record_pairing(
            conn,
            old,
            Some(&LibPath::from_bytes(from_path)),
            &to_path,
            &octo_id,
            self.input.pass,
            self.input.now_ms,
        )?;
        self.touched.insert(old);
        self.paired_old.insert(old);
        self.branches.push(pairing.branch);
        Ok(())
    }
}

/// Runs the reconcile inside the caller's write transaction.
pub fn apply(conn: &Connection, input: &ReconcileInput) -> Result<ReconcileOutput, LibraryError> {
    let lib = input.lib;
    let pass = input.pass;
    let now = input.now_ms;
    let open: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM pass_open WHERE lib = ?1 AND pass = ?2)",
        params![lib, pass],
        |row| row.get(0),
    )?;
    if !open {
        return Err(LibraryError::Changed);
    }
    let library: LibraryRow = meta::library(conn, lib)?.ok_or(LibraryError::Changed)?;
    let mut out = ReconcileOutput::default();

    // accept-root: the listing becomes the library.
    let mut proof_now = input.proof;
    if input.kind == PassKind::Whole
        && input.accept == AcceptMode::Apply
        && matches!(proof_now, Proof::Unproven | Proof::ProvenEmpty)
    {
        proof_now = Proof::Proven;
        out.accepted = true;
    }
    let judge = proof_now.judges();

    // An absence another writer changed since the listing is not judged here.
    let mut absent: BTreeSet<i64> = BTreeSet::new();
    for (sk, generation) in &input.confirmed_absent {
        let still: Option<(i64, bool)> = conn
            .query_row(
                "SELECT generation, rel_path IS NOT NULL FROM song WHERE sk = ?1",
                [sk],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if still == Some((*generation, true)) {
            absent.insert(*sk);
        }
    }
    let mut pending: Vec<&ReadFile> = Vec::new();
    for file in &input.pending {
        let taken: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM song WHERE lib = ?1 AND rel_path = ?2)",
            params![lib, file.path.as_bytes()],
            |row| row.get(0),
        )?;
        if !taken {
            pending.push(file);
        }
    }

    // The matcher: the library's missing rows (and the judged absences) against its fresh rows and files.
    let mut missing_keys = keys(
        conn,
        "SELECT sk FROM song WHERE lib = ?1 AND rel_path IS NULL AND track_pid != '' ORDER BY sk",
        &[&lib],
    )?;
    // No present row at the start and no missing row waiting for a twin: nothing this pass
    // leaves unjudged could ever pair, so a proven pass over it counts as judged for the stem
    // tier's mark (a new library's first pass proves empty and judges nothing).
    let nothing_to_pair = input.present_at_start == 0 && missing_keys.is_empty();
    if judge {
        missing_keys.extend(absent.iter().copied());
    }
    let missing_rows = rows::match_rows(conn, &missing_keys)?;
    let young: Vec<i64> = keys(
        conn,
        "SELECT sk FROM song WHERE lib = ?1 AND rel_path IS NOT NULL AND created_pass >= ?2 ORDER BY sk",
        &[&lib, &input.floor],
    )?
    .into_iter()
    .filter(|sk| !absent.contains(sk))
    .collect();
    let mut fresh: Vec<MatchRow> = rows::match_rows(conn, &young)?;
    for (index, file) in pending.iter().enumerate() {
        let index = u32::try_from(index).map_err(|_| LibraryError::Changed)?;
        fresh.push(rows::match_file(&library, index, file, now));
    }
    let libraries: i64 = conn.query_row("SELECT COUNT(*) FROM library", [], |row| row.get(0))?;
    let since = meta::get_json::<LastWholePass>(conn, &meta::keys::last_whole_pass(lib))?
        .map_or(0, |last| last.ended_ms);
    let across = if libraries > 1 {
        let candidates = keys(
            conn,
            "SELECT sk FROM song WHERE lib != ?1 AND rel_path IS NOT NULL AND created_utc >= ?2 ORDER BY sk",
            &[&lib, &since],
        )?;
        rows::match_rows(conn, &candidates)?
    } else {
        Vec::new()
    };
    // When the server started in Octo mode the release track id tier takes any suffix, and a
    // pass that judges runs the stem tier over this pass's fresh rows and the rows created since
    // the last pass that judged (a container change seen by an unjudged pass is paired by the
    // next judged one).
    let octo = input.readers.octo_ids;
    let tiers = Tiers {
        release_any_suffix: octo,
        stem: octo && judge,
    };
    let wide: Vec<MatchRow> = match (tiers.stem, meta::get_i64(conn, &last_judged_pass_key(lib))?) {
        (true, Some(last)) => {
            let wide_keys: Vec<i64> = keys(
                conn,
                "SELECT sk FROM song WHERE lib = ?1 AND rel_path IS NOT NULL
                   AND created_pass > ?2 AND created_pass < ?3 ORDER BY sk",
                &[&lib, &last, &input.floor],
            )?
            .into_iter()
            .filter(|sk| !absent.contains(sk))
            .collect();
            rows::match_rows(conn, &wide_keys)?
        }
        _ => Vec::new(),
    };
    let mut applied = Applied {
        input,
        pending: &pending,
        touched: input.touched.iter().copied().collect(),
        albums: BTreeSet::new(),
        used: BTreeSet::new(),
        paired_old: BTreeSet::new(),
        branches: Vec::new(),
        unit: octo.then(Unit::new),
    };
    for pairing in matcher::pair_with(&missing_rows, &fresh, &wide, &across, tiers) {
        applied.apply(conn, &pairing)?;
    }
    // The other way: rows other libraries lost since this library's last whole pass, against
    // this pass's fresh rows and files no pairing took.
    if libraries > 1 {
        let left: Vec<MatchRow> = fresh
            .iter()
            .filter(|row| !applied.used.contains(&row.key))
            .cloned()
            .collect();
        if !left.is_empty() {
            let lost = keys(
                conn,
                "SELECT sk FROM song WHERE lib != ?1 AND rel_path IS NULL AND missing_since >= ?2 ORDER BY sk",
                &[&lib, &since],
            )?;
            let lost_rows = rows::match_rows(conn, &lost)?;
            let lost_refs: Vec<&MatchRow> = lost_rows.iter().collect();
            for pairing in matcher::pair_across_with(&lost_refs, &left, tiers) {
                applied.apply(conn, &pairing)?;
            }
        }
    }

    // Unpaired files: inserted, or waiting while an unjudged absence shares their PID.
    let unpaired_absent: Vec<i64> = absent
        .iter()
        .copied()
        .filter(|sk| !applied.paired_old.contains(sk))
        .collect();
    let mut absent_pids: BTreeSet<String> = BTreeSet::new();
    if !judge {
        for sk in &unpaired_absent {
            let pid: String =
                conn.query_row("SELECT track_pid FROM song WHERE sk = ?1", [sk], |row| row.get(0))?;
            if !pid.is_empty() {
                absent_pids.insert(pid);
            }
        }
    }
    let mut handled: Vec<&LibPath> = Vec::new();
    for (index, file) in pending.iter().enumerate() {
        let key = MatchKey::File(u32::try_from(index).map_err(|_| LibraryError::Changed)?);
        if applied.used.contains(&key) {
            handled.push(&file.path);
            continue;
        }
        if absent_pids.contains(&file.facts.track_pid) {
            out.unfinished = true;
            continue;
        }
        let id = {
            let mut source = input.ids.lock();
            rows::mint_song_id(conn, input.reserved.as_ref(), source.as_mut())?
        };
        let sk = rows::insert_song(
            conn,
            lib,
            file,
            NewSong {
                id: &id,
                id_source: IdOrigin::Minted,
                created_pass: Some(pass),
                now_ms: now,
                taint: TaintWrite::Set(Taint::Seen, pass),
            },
        )?;
        applied.touched.insert(sk);
        if let Some(unit) = &mut applied.unit {
            unit.add_new(sk);
        }
        handled.push(&file.path);
        out.inserted += 1;
    }

    // Absences: marked, or held when more than the threshold go at once.
    let held_key = meta::keys::held(lib);
    let held_before: Option<HeldAbsences> = meta::get_json(conn, &held_key)?;
    if judge {
        let threshold = 50usize.max(input.present_at_start / 5);
        let confirmed = out.accepted
            || (input.kind == PassKind::Whole && held_before.is_some_and(|held| held.since_pass < pass));
        if unpaired_absent.len() > threshold && !confirmed {
            out.held = unpaired_absent.len() as u64;
            let files = held_sample_paths(conn, &unpaired_absent, super::reports::EXAMPLES)?;
            meta::set_json(
                conn,
                &held_key,
                &HeldAbsences {
                    count: unpaired_absent.len() as i64,
                    since_pass: pass,
                    files,
                },
            )?;
        } else {
            applied.albums.extend(rows::albums_of(conn, &unpaired_absent)?);
            if let Some(unit) = &mut applied.unit {
                unit.add(conn, &unpaired_absent)?;
            }
            for sk in &unpaired_absent {
                rows::mark_missing(conn, *sk, now)?;
            }
            out.marked = unpaired_absent.len() as u64;
            if input.kind == PassKind::Whole {
                conn.execute("DELETE FROM meta WHERE key = ?1", [&held_key])?;
            }
        }
    } else if proof_now == Proof::ProvenEmpty && !unpaired_absent.is_empty() {
        out.held = unpaired_absent.len() as u64;
        let files = held_sample_paths(conn, &unpaired_absent, super::reports::EXAMPLES)?;
        meta::set_json(
            conn,
            &held_key,
            &HeldAbsences {
                count: unpaired_absent.len() as i64,
                since_pass: held_before.map_or(pass, |held| held.since_pass),
                files,
            },
        )?;
    }

    // PurgeMissing, after the matcher, on a proven pass.
    let purge = match input.readers.settings.purge_missing {
        PurgeMissing::Never => false,
        PurgeMissing::Always => true,
        PurgeMissing::Full => input.full,
    };
    if purge && proof_now.proven() {
        let gone = keys(
            conn,
            "SELECT sk FROM song WHERE lib = ?1 AND rel_path IS NULL ORDER BY sk",
            &[&lib],
        )?;
        applied.albums.extend(rows::albums_of(conn, &gone)?);
        for sk in &gone {
            if octo {
                id_moves::log_purge(conn, *sk, now)?;
            }
            if id_authority::purge(conn, IdKind::Song, *sk)? {
                applied.branches.push(Branch::Purge);
                applied.touched.remove(sk);
                out.purged += 1;
            }
        }
    }

    // Folders: times and images of the listed ones; unreached ones go missing on a judged pass.
    for (dir, seen) in &input.folders {
        rows::update_folder(conn, &library, dir, seen)?;
    }
    if judge {
        let known: Vec<Vec<u8>> = conn
            .prepare_cached("SELECT rel_path FROM folder WHERE lib = ?1 AND missing_since IS NULL")?
            .query_map([lib], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let gone: Vec<LibPath> = known
            .into_iter()
            .map(LibPath::from_bytes)
            .filter(|dir| {
                proof::under_any(dir, &input.scope)
                    && !input.folders.contains_key(dir)
                    && !proof::under_any(dir, &input.failed)
            })
            .collect();
        rows::mark_folders_missing(conn, lib, &gone, now)?;
    }

    // Albums and artists of every song this pass wrote, moved, marked or purged.
    let songs: Vec<i64> = applied.touched.iter().copied().collect();
    let albums: Vec<i64> = applied.albums.iter().copied().collect();
    rows::refresh_albums(conn, &input.readers, lib, &songs, &albums, now)?;
    // The pass's end: artists were pruned by the refresh above, so an artist the pass emptied is
    // judged here and nowhere earlier.
    if let Some(unit) = applied.unit.take() {
        let recorded = id_moves::record(conn, &unit, now)?;
        id_moves::emptied_albums(conn, &recorded.album_from, &Origin::scan(), now)?;
        id_moves::emptied_artists(conn, None, &Origin::scan(), now)?;
    }
    if octo && (judge || (proof_now.proven() && nothing_to_pair)) {
        meta::set(conn, &last_judged_pass_key(lib), &pass.to_string())?;
    }
    if purge && proof_now.proven() {
        let empty = keys(
            conn,
            "SELECT ak FROM album WHERE lib = ?1 AND missing_since IS NOT NULL
               AND NOT EXISTS (SELECT 1 FROM song WHERE song.album_fk = album.ak) ORDER BY ak",
            &[&lib],
        )?;
        for ak in empty {
            if octo {
                id_moves::purged_key(conn, IdKind::Album, ak)?;
            }
            id_authority::purge(conn, IdKind::Album, ak)?;
        }
    }

    // Taint, witnesses and the proof counter: a whole pass's.
    if input.kind == PassKind::Whole {
        let last = |proven: bool| LastWholePass {
            pass,
            ended_ms: now,
            proven,
        };
        if proof_now.proven() {
            conn.execute(
                "CREATE TEMP TABLE IF NOT EXISTS listed_path (rel_path BLOB PRIMARY KEY)",
                [],
            )?;
            conn.execute("DELETE FROM temp.listed_path", [])?;
            {
                let mut insert =
                    conn.prepare_cached("INSERT OR IGNORE INTO temp.listed_path (rel_path) VALUES (?1)")?;
                for path in &input.listed {
                    insert.execute([path.as_bytes()])?;
                }
            }
            conn.execute(
                "UPDATE song SET taint = NULL, taint_pass = NULL
                 WHERE lib = ?1 AND taint IS NOT NULL
                   AND rel_path IN (SELECT rel_path FROM temp.listed_path)",
                [lib],
            )?;
            conn.execute(
                "DELETE FROM octo_written WHERE lib = ?1 AND rel_path IN (SELECT rel_path FROM temp.listed_path)",
                [lib],
            )?;
            conn.execute("DELETE FROM temp.listed_path", [])?;
            let present: i64 = conn.query_row(
                "SELECT COUNT(*) FROM song WHERE lib = ?1 AND rel_path IS NOT NULL",
                [lib],
                |row| row.get(0),
            )?;
            out.present_rows = present;
            let (set_to, reserve) = if present == 0 {
                (WitnessSet::NoneFlag, Vec::new())
            } else if input.hook_changes_since_listing
                && let Some(restated) = input.restated_witnesses.as_ref()
                && !restated.is_empty()
            {
                let primary: Vec<Witness> = restated
                    .iter()
                    .filter(|w| !input.held.contains(&w.path))
                    .take(meta::MAX_WITNESSES)
                    .cloned()
                    .collect();
                let reserve: Vec<Witness> = input
                    .restated_reserve
                    .as_ref()
                    .map(|list| {
                        list.iter()
                            .filter(|w| !input.held.contains(&w.path))
                            .filter(|w| !primary.iter().any(|p| p.path == w.path))
                            .take(meta::MAX_WITNESS_RESERVE)
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default();
                (WitnessSet::List(primary), reserve)
            } else {
                let sound: Vec<Witness> = conn
                    .prepare_cached(
                        "SELECT rel_path, size, mtime_ns FROM song
                         WHERE lib = ?1 AND rel_path IS NOT NULL AND taint IS NULL
                           AND read_error_kind IS NULL
                           AND size > 0 AND mtime_ns != 0
                         ORDER BY rel_path",
                    )?
                    .query_map([lib], |row| {
                        Ok(Witness {
                            path: LibPath::from_bytes(row.get::<_, Vec<u8>>(0)?),
                            size: row.get(1)?,
                            mtime_ns: row.get(2)?,
                        })
                    })?
                    .collect::<rusqlite::Result<_>>()?;
                let sound: Vec<Witness> = sound
                    .into_iter()
                    .filter(|witness| !input.held.contains(&witness.path))
                    .collect();
                let primary = proof::spread(&sound);
                let remaining: Vec<Witness> = sound
                    .into_iter()
                    .filter(|w| !primary.iter().any(|p| p.path == w.path))
                    .collect();
                let reserve = proof::spread_n(&remaining, meta::MAX_WITNESS_RESERVE);
                (WitnessSet::List(primary), reserve)
            };
            meta::set_witnesses(conn, lib, &set_to)?;
            meta::set_witness_reserve(conn, lib, &reserve)?;
            out.witnesses = Some(set_to);
            out.reserve = reserve;
            out.drop_inherited = proof_now == Proof::Proven
                || out.accepted
                || (proof_now == Proof::ProvenEmpty && present > 0 && input.inherited_matched);
            out.proof_epoch = Some(meta::bump_proof_epoch(conn, lib)?);
            meta::set_json(conn, &meta::keys::last_whole_pass(lib), &last(true))?;
        } else {
            if proof_now == Proof::Unproven {
                conn.execute(
                    "UPDATE song SET taint = ?1 WHERE lib = ?2 AND taint = ?3 AND taint_pass = ?4",
                    params![Taint::Unproven, lib, Taint::Seen, pass],
                )?;
            }
            meta::set_json(conn, &meta::keys::last_whole_pass(lib), &last(false))?;
        }
    }

    // The watcher window.
    let window_key = watch_window_key(lib);
    if input.closes_window {
        conn.execute("DELETE FROM meta WHERE key = ?1", [&window_key])?;
    } else if input.opens_window && meta::get(conn, &window_key)?.is_none() {
        meta::set_json(conn, &window_key, &WatchWindow { first_pass: pass })?;
    }

    // The pass: closed, or kept open with the files still waiting.
    if out.unfinished {
        let mut drop_row =
            conn.prepare_cached("DELETE FROM pass_pending WHERE lib = ?1 AND pass = ?2 AND rel_path = ?3")?;
        for path in handled {
            drop_row.execute(params![lib, pass, path.as_bytes()])?;
        }
    } else {
        conn.execute(
            "DELETE FROM pass_open WHERE lib = ?1 AND pass = ?2",
            params![lib, pass],
        )?;
    }
    out.proven = proof_now.proven();
    out.branches = applied.branches;
    Ok(out)
}

fn held_sample_paths(conn: &Connection, sks: &[i64], limit: usize) -> Result<Vec<String>, LibraryError> {
    let mut statement =
        conn.prepare_cached("SELECT rel_path FROM song WHERE sk = ?1 AND rel_path IS NOT NULL")?;
    let mut paths = Vec::new();
    for &sk in sks {
        if let Some(bytes) = statement
            .query_row([sk], |row| row.get::<_, Vec<u8>>(0))
            .optional()?
        {
            paths.push(LibPath::from_bytes(bytes).display().into_owned());
        }
    }
    paths.sort();
    paths.truncate(limit);
    Ok(paths)
}

#[cfg(test)]
#[path = "pass_ids_tests.rs"]
mod pass_ids_tests;
