//! A reference model of song ids over whole passes: Navidrome's matcher, a missing row's claim
//! on its path, the mount proof, taint and hold, pending files and unfinished passes, the size,
//! time and name match, and young-id aliases, over plain values with no store, filesystem or
//! reader. The library's model test compares the real library with it after every pass.

use std::collections::{BTreeMap, BTreeSet};

use crate::matcher::{self, MatchKey, MatchRow};
use crate::path::LibPath;

/// A file a whole pass lists and reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeenFile {
    pub path: LibPath,
    pub size: i64,
    pub mtime_ns: i64,
    /// The file as the matcher sees it; its key and path are set by the model.
    pub row: MatchRow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelTaint {
    Seen,
    Unproven,
}

#[derive(Clone, Debug)]
pub struct ModelRow {
    pub id: u64,
    /// `None` while missing.
    pub path: Option<LibPath>,
    pub last_path: LibPath,
    pub size: i64,
    pub mtime_ns: i64,
    pub file: MatchRow,
    pub created_pass: i64,
    pub taint: Option<ModelTaint>,
    /// The pass that set the taint.
    pub taint_pass: i64,
    /// Order in which rows went missing; a path claim revives the latest first.
    pub missing_seq: Option<u64>,
}

/// What one whole pass did, for the test's checks.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PassResult {
    pub pass: i64,
    pub proven: bool,
    /// Rows the pass marked missing, by model id.
    pub marked: Vec<u64>,
    pub held: usize,
    /// Ids minted by the pass, by path.
    pub minted: Vec<(LibPath, u64)>,
    /// Whether files still wait for the pass's absences to be judged.
    pub unfinished: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Model {
    pub rows: BTreeMap<i64, ModelRow>,
    /// Ids given up by merges, and the row holding each.
    pub aliases: BTreeMap<u64, i64>,
    next_key: i64,
    next_id: u64,
    next_missing: u64,
    last_pass: i64,
    unfinished: Option<i64>,
    held_since: Option<i64>,
}

impl Model {
    pub fn new() -> Model {
        Model::default()
    }

    /// The row an id names: a live id, then an alias.
    pub fn resolve(&self, id: u64) -> Option<i64> {
        self.rows
            .iter()
            .find(|(_, row)| row.id == id)
            .map(|(key, _)| *key)
            .or_else(|| self.aliases.get(&id).copied())
    }

    pub fn id_at(&self, path: &LibPath) -> Option<u64> {
        self.rows
            .values()
            .find(|row| row.path.as_ref() == Some(path))
            .map(|row| row.id)
    }

    pub fn is_missing(&self, id: u64) -> bool {
        self.resolve(id)
            .and_then(|key| self.rows.get(&key))
            .is_some_and(|row| row.path.is_none())
    }

    fn mint(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn insert(&mut self, file: &SeenFile, pass: i64) -> (i64, u64) {
        self.next_key += 1;
        let id = self.mint();
        let key = self.next_key;
        self.rows.insert(
            key,
            ModelRow {
                id,
                path: Some(file.path.clone()),
                last_path: file.path.clone(),
                size: file.size,
                mtime_ns: file.mtime_ns,
                file: file.row.clone(),
                created_pass: pass,
                taint: Some(ModelTaint::Seen),
                taint_pass: pass,
                missing_seq: None,
            },
        );
        (key, id)
    }

    fn take(&mut self, key: i64, file: &SeenFile, pass: i64) {
        let row = self.rows.get_mut(&key).expect("the row is there");
        row.path = Some(file.path.clone());
        row.last_path = file.path.clone();
        row.size = file.size;
        row.mtime_ns = file.mtime_ns;
        row.file = file.row.clone();
        row.taint = Some(ModelTaint::Seen);
        row.taint_pass = pass;
        row.missing_seq = None;
    }

    /// A file changed at its row's own path: the row takes it and leaves the proof set as
    /// `seen` with pass `-1` (an in-place re-read), which an unproven pass does not turn
    /// `unproven`; an `unproven` row stays so.
    fn take_in_place(&mut self, key: i64, file: &SeenFile) {
        let row = self.rows.get_mut(&key).expect("the row is there");
        row.size = file.size;
        row.mtime_ns = file.mtime_ns;
        row.file = file.row.clone();
        if row.taint != Some(ModelTaint::Unproven) {
            row.taint = Some(ModelTaint::Seen);
            row.taint_pass = -1;
        }
    }

    /// One whole pass over `files` (the listing, every file read), on a root the pass lists
    /// without an error. Mirrors the library's whole pass step for step.
    pub fn whole_pass(&mut self, files: &[SeenFile]) -> PassResult {
        let pass = match self.unfinished.take() {
            Some(pass) => pass,
            None => {
                self.last_pass += 1;
                self.last_pass
            }
        };
        let mut files: Vec<SeenFile> = files.to_vec();
        files.sort_by(|a, b| a.path.cmp(&b.path));
        for file in &mut files {
            file.row.path = file.path.clone();
        }
        let listed: BTreeMap<LibPath, &SeenFile> =
            files.iter().map(|file| (file.path.clone(), file)).collect();
        let present_at_start = self.rows.values().filter(|row| row.path.is_some()).count();
        let proof_set: BTreeSet<i64> = self
            .rows
            .iter()
            .filter(|(_, row)| row.path.is_some() && row.taint.is_none())
            .map(|(key, _)| *key)
            .collect();
        let intact_at_start: BTreeMap<i64, bool> = self
            .rows
            .iter()
            .filter(|(_, row)| row.path.is_some())
            .map(|(key, row)| {
                let path = row.path.as_ref().expect("present");
                let intact = listed
                    .get(path)
                    .is_some_and(|f| f.size == row.size && f.mtime_ns == row.mtime_ns);
                (*key, intact)
            })
            .collect();
        let seen_at_start: BTreeMap<i64, i64> = self
            .rows
            .iter()
            .filter(|(_, row)| row.taint == Some(ModelTaint::Seen))
            .map(|(key, row)| (*key, row.taint_pass))
            .collect();

        // Found rows, changed rows (re-read), absences, new paths.
        let mut found = BTreeSet::new();
        let mut absent = BTreeSet::new();
        for (key, row) in &self.rows {
            if let Some(path) = &row.path {
                if listed.contains_key(path) {
                    found.insert(*key);
                } else {
                    absent.insert(*key);
                }
            }
        }
        for key in found.clone() {
            let path = self.rows[&key].path.clone().expect("present");
            let file = listed[&path];
            let row = &self.rows[&key];
            if row.size != file.size || row.mtime_ns != file.mtime_ns {
                self.take_in_place(key, file);
            }
        }
        let new_files: Vec<&SeenFile> = files
            .iter()
            .filter(|file| {
                !self
                    .rows
                    .values()
                    .any(|row| row.path.as_ref() == Some(&file.path))
            })
            .collect();

        // An absent row and a new path with the same size, time and name, one each.
        let mut identity_found = BTreeSet::new();
        for key in &absent {
            let row = &self.rows[key];
            let matches: Vec<&&SeenFile> = new_files
                .iter()
                .filter(|f| {
                    f.size == row.size
                        && f.mtime_ns == row.mtime_ns
                        && f.path.file_name() == row.last_path.file_name()
                })
                .collect();
            if let [only] = matches.as_slice() {
                let rivals = absent
                    .iter()
                    .filter(|other| {
                        let other = &self.rows[*other];
                        other.size == only.size
                            && other.mtime_ns == only.mtime_ns
                            && other.last_path.file_name() == only.path.file_name()
                    })
                    .count();
                if rivals == 1 {
                    identity_found.insert(*key);
                }
            }
        }

        // A missing row's claim on the path first, then pending or insert.
        let mut minted = Vec::new();
        let mut pending: Vec<SeenFile> = Vec::new();
        let missing_pids: BTreeSet<String> = self
            .rows
            .values()
            .filter(|row| row.path.is_none())
            .map(|row| row.file.track_pid.clone())
            .collect();
        let absent_pids: BTreeSet<String> = absent
            .iter()
            .map(|key| self.rows[key].file.track_pid.clone())
            .collect();
        for file in new_files {
            let claimant = self
                .rows
                .iter()
                .filter(|(_, row)| row.path.is_none() && row.last_path == file.path)
                .max_by_key(|(key, row)| (row.missing_seq, std::cmp::Reverse(**key)))
                .map(|(key, _)| *key);
            if let Some(key) = claimant {
                self.take(key, file, pass);
                found.insert(key);
                continue;
            }
            let pid = &file.row.track_pid;
            if !pid.is_empty() && (missing_pids.contains(pid) || absent_pids.contains(pid)) {
                pending.push(file.clone());
            } else {
                let (key, id) = self.insert(file, pass);
                found.insert(key);
                minted.push((file.path.clone(), id));
            }
        }

        // The mount proof.
        let c_found = proof_set
            .iter()
            .any(|key| intact_at_start.get(key) == Some(&true) || identity_found.contains(key));
        let (proven, empty_proof) = if !proof_set.is_empty() {
            (c_found, false)
        } else if present_at_start == 0 {
            (true, true)
        } else {
            let is_found =
                |key: &i64| intact_at_start.get(key) == Some(&true) || identity_found.contains(key);
            let any_added = seen_at_start
                .iter()
                .any(|(key, taint_pass)| *taint_pass >= 0 && is_found(key));
            let in_place_found = seen_at_start
                .iter()
                .filter(|(key, taint_pass)| **taint_pass < 0 && is_found(key))
                .count();
            (any_added || in_place_found * 2 > present_at_start, true)
        };
        let judge = proven && !empty_proof;

        // The matcher over the missing rows.
        let mut missing_rows: Vec<MatchRow> = Vec::new();
        for (key, row) in &self.rows {
            let is_missing = row.path.is_none();
            if is_missing || (judge && absent.contains(key)) {
                let mut m = row.file.clone();
                m.key = MatchKey::Row(*key);
                m.path = row.last_path.clone();
                missing_rows.push(m);
            }
        }
        let mut fresh: Vec<MatchRow> = Vec::new();
        for (key, row) in &self.rows {
            if row.path.is_some() && row.created_pass >= pass && !absent.contains(key) {
                let mut m = row.file.clone();
                m.key = MatchKey::Row(*key);
                fresh.push(m);
            }
        }
        for (index, file) in pending.iter().enumerate() {
            let mut m = file.row.clone();
            m.key = MatchKey::File(u32::try_from(index).expect("fits"));
            fresh.push(m);
        }
        let mut paired_files = BTreeSet::new();
        let mut paired_absent = BTreeSet::new();
        for pairing in matcher::pair(&missing_rows, &fresh, &[]) {
            let MatchKey::Row(old) = pairing.missing else {
                continue;
            };
            match pairing.fresh {
                MatchKey::File(index) => {
                    let file = pending[index as usize].clone();
                    self.take(old, &file, pass);
                    paired_files.insert(index);
                }
                MatchKey::Row(young) => {
                    let young_row = self.rows.remove(&young).expect("the young row");
                    let file = SeenFile {
                        path: young_row.path.clone().expect("present"),
                        size: young_row.size,
                        mtime_ns: young_row.mtime_ns,
                        row: young_row.file.clone(),
                    };
                    self.take(old, &file, pass);
                    for holder in self.aliases.values_mut() {
                        if *holder == young {
                            *holder = old;
                        }
                    }
                    self.aliases.insert(young_row.id, old);
                    found.remove(&young);
                }
            }
            if absent.contains(&old) {
                paired_absent.insert(old);
            }
            found.insert(old);
        }
        let mut still_pending = false;
        for (index, file) in pending.iter().enumerate() {
            if paired_files.contains(&(u32::try_from(index).expect("fits"))) {
                continue;
            }
            let waits_on_absent = !judge
                && absent.iter().any(|key| {
                    self.rows
                        .get(key)
                        .is_some_and(|r| r.file.track_pid == file.row.track_pid)
                });
            if waits_on_absent {
                still_pending = true;
                continue;
            }
            let (key, id) = self.insert(file, pass);
            found.insert(key);
            minted.push((file.path.clone(), id));
        }

        // Absences.
        let mut marked = Vec::new();
        let mut held = 0;
        let unpaired: Vec<i64> = absent
            .iter()
            .copied()
            .filter(|key| !paired_absent.contains(key) && self.rows.contains_key(key))
            .collect();
        if judge {
            let threshold = 50usize.max(present_at_start / 5);
            let confirmed = self.held_since.is_some_and(|since| since < pass);
            if unpaired.len() > threshold && !confirmed {
                held = unpaired.len();
                self.held_since = Some(pass);
            } else {
                // Rows a pass marks go missing at the same time: a path claim then takes the lowest key.
                self.next_missing += 1;
                for key in unpaired {
                    let row = self.rows.get_mut(&key).expect("the row");
                    row.path = None;
                    row.missing_seq = Some(self.next_missing);
                    marked.push(row.id);
                }
                self.held_since = None;
            }
        } else if proven && !unpaired.is_empty() {
            held = unpaired.len();
            self.held_since.get_or_insert(pass);
        }

        // Taint.
        if proven {
            for key in &found {
                if let Some(row) = self.rows.get_mut(key)
                    && row.path.is_some()
                {
                    row.taint = None;
                }
            }
        } else {
            for row in self.rows.values_mut() {
                if row.taint == Some(ModelTaint::Seen) && row.taint_pass == pass {
                    row.taint = Some(ModelTaint::Unproven);
                }
            }
        }
        if still_pending {
            self.unfinished = Some(pass);
        }
        PassResult {
            pass,
            proven,
            marked,
            held,
            minted,
            unfinished: still_pending,
        }
    }

    /// A pass stopped before its reconcile (a restart, the breaker, a failed write): what it
    /// committed stays, and the next whole pass resumes under its number.
    pub fn stopped_pass(&mut self, files_read_before_stop: &[SeenFile]) {
        let pass = match self.unfinished {
            Some(pass) => pass,
            None => {
                self.last_pass += 1;
                self.last_pass
            }
        };
        let missing_pids: BTreeSet<String> = self
            .rows
            .values()
            .filter(|row| row.path.is_none())
            .map(|row| row.file.track_pid.clone())
            .collect();
        let listed: BTreeSet<&LibPath> = files_read_before_stop.iter().map(|f| &f.path).collect();
        let absent_pids: BTreeSet<String> = self
            .rows
            .values()
            .filter(|row| row.path.as_ref().is_some_and(|p| !listed.contains(p)))
            .map(|row| row.file.track_pid.clone())
            .collect();
        for file in files_read_before_stop {
            let mut seen = file.clone();
            seen.row.path = seen.path.clone();
            // A changed file at its row's own path was re-read and committed in place.
            let at_row = self
                .rows
                .iter()
                .find(|(_, row)| row.path.as_ref() == Some(&file.path))
                .map(|(key, row)| (*key, row.size != file.size || row.mtime_ns != file.mtime_ns));
            if let Some((key, changed)) = at_row {
                if changed {
                    self.take_in_place(key, &seen);
                }
                continue;
            }
            let claimant = self
                .rows
                .iter()
                .filter(|(_, row)| row.path.is_none() && row.last_path == file.path)
                .max_by_key(|(key, row)| (row.missing_seq, std::cmp::Reverse(**key)))
                .map(|(key, _)| *key);
            if let Some(key) = claimant {
                self.take(key, &seen, pass);
                continue;
            }
            let pid = &file.row.track_pid;
            if !pid.is_empty() && (missing_pids.contains(pid) || absent_pids.contains(pid)) {
                continue;
            }
            self.insert(&seen, pass);
        }
        self.unfinished = Some(pass);
    }
}
