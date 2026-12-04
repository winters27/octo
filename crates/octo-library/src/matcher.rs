//! Navidrome's move matcher as a pure function over rows: the rules of
//! `scanner/phase_2_missing_tracks.go` and `persistence/mediafile_repository.go`, identical in
//! Navidrome 0.64.2 and 0.65.0. Where Navidrome's own order decides (rows that tie on track PID
//! and hash), rows are taken by key.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use crate::facts::SongFacts;
use crate::path::LibPath;

/// A row or a file the matcher sees.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub enum MatchKey {
    /// A stored row, by its key.
    Row(i64),
    /// A file read in this pass that has no row yet, by its index in the caller's list (the
    /// caller numbers files in path order).
    File(u32),
}

/// What the matcher reads of a row or file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MatchRow {
    pub key: MatchKey,
    /// Navidrome's library id of the row.
    pub library_id: i64,
    pub track_pid: String,
    pub path: LibPath,
    /// [`equals_key`] of the row's facts and size: Navidrome's `MediaFile.Hash`.
    pub equals: String,
    pub mbz_release_track_id: String,
    pub suffix: String,
    pub size: i64,
    pub title: String,
    pub album: String,
    pub disc_number: i64,
    pub track_number: i64,
    /// When the row was created; the cross-library tiers take only rows created after the
    /// missing row.
    pub created_ms: i64,
}

impl MatchRow {
    pub fn new(
        key: MatchKey,
        library_id: i64,
        path: LibPath,
        facts: &SongFacts,
        size: i64,
        created_ms: i64,
    ) -> MatchRow {
        MatchRow {
            key,
            library_id,
            track_pid: facts.track_pid.clone(),
            path,
            equals: equals_key(facts, size),
            mbz_release_track_id: facts.mbz_release_track_id.clone(),
            suffix: facts.suffix.clone(),
            size,
            title: facts.title.clone(),
            album: facts.album.clone(),
            disc_number: facts.disc_number,
            track_number: facts.track_number,
            created_ms,
        }
    }

    /// Navidrome's `IsEquivalent`: the same file name without its extension, folder ignored.
    pub fn is_equivalent(&self, other: &MatchRow) -> bool {
        self.path.go_base_name() == other.path.go_base_name()
    }
}

/// Navidrome's `MediaFile.Hash` as text: every hashed fact and the size. The track PID, the album
/// id and the links are not hashed (Navidrome ignores the ids, and the links follow from the
/// tags, which are hashed).
pub fn equals_key(facts: &SongFacts, size: i64) -> String {
    let mut hashed = facts.clone();
    hashed.track_pid.clear();
    hashed.album_id.clear();
    hashed.genres.clear();
    hashed.credits.clear();
    let mut key = serde_json::to_string(&hashed).expect("facts serialize");
    key.push('\n');
    key.push_str(&size.to_string());
    key
}

/// The matcher branch that kept an id, named as the golden replay names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub enum Branch {
    Exact,
    Single,
    Equivalent,
    CrossLibrary,
    /// A missing row deleted by `PurgeMissing`; not a pairing, reported beside them.
    Purge,
}

impl Branch {
    pub fn golden_name(self) -> &'static str {
        match self {
            Branch::Exact => "EXACT",
            Branch::Single => "SINGLE",
            Branch::Equivalent => "EQUIV",
            Branch::CrossLibrary => "CROSSLIB",
            Branch::Purge => "PURGE",
        }
    }
}

/// The missing row keeps its id and takes the fresh row's file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pairing {
    pub missing: MatchKey,
    pub fresh: MatchKey,
    pub branch: Branch,
}

/// One library's matcher run. `missing` are its missing rows (rows already missing and the
/// absences this pass judges); `fresh` are its rows created in the current pass and its files
/// read in this pass that have no row; `across` are the other libraries' present rows (empty
/// when the server has one library). Groups are by track PID; a missing row with no PID is never
/// matched.
pub fn pair(missing: &[MatchRow], fresh: &[MatchRow], across: &[MatchRow]) -> Vec<Pairing> {
    let mut groups: BTreeMap<&str, (Vec<&MatchRow>, Vec<&MatchRow>)> = BTreeMap::new();
    for row in missing {
        if !row.track_pid.is_empty() {
            groups.entry(row.track_pid.as_str()).or_default().0.push(row);
        }
    }
    for row in fresh {
        if let Some(group) = groups.get_mut(row.track_pid.as_str()) {
            group.1.push(row);
        }
    }
    let mut pairings = Vec::new();
    let mut unmatched: Vec<&MatchRow> = Vec::new();
    for (_, (mut group_missing, mut group_fresh)) in groups {
        group_missing.sort_by_key(|row| row.key);
        group_fresh.sort_by_key(|row| row.key);
        let mut used = BTreeSet::new();
        let mut any = false;
        for ms in &group_missing {
            let mut exact = None;
            let mut equivalent = None;
            for mt in &group_fresh {
                if used.contains(&mt.key) {
                    continue;
                }
                if ms.equals == mt.equals {
                    exact = Some(*mt);
                    break;
                }
                if ms.is_equivalent(mt) {
                    equivalent = Some(*mt);
                }
            }
            let chosen = if let Some(mt) = exact {
                Some((mt, Branch::Exact))
            } else if group_missing.len() == 1
                && group_fresh.len() == 1
                && !used.contains(&group_fresh[0].key)
            {
                Some((group_fresh[0], Branch::Single))
            } else {
                equivalent.map(|mt| (mt, Branch::Equivalent))
            };
            if let Some((mt, branch)) = chosen {
                used.insert(mt.key);
                any = true;
                pairings.push(Pairing {
                    missing: ms.key,
                    fresh: mt.key,
                    branch,
                });
            }
        }
        if !any {
            unmatched.extend(group_missing.iter().copied());
        }
    }
    unmatched.sort_by_key(|row| row.key);
    pairings.extend(pair_across(&unmatched, across));
    pairings
}

/// The cross-library tiers for missing rows whose PID group found no match: by MusicBrainz
/// release track id (same suffix), else by title, size, suffix, disc, track and album among rows
/// with no such id; each tier takes an equal row first, else its only candidate when that one is
/// equivalent. Candidates are rows of another library created after the missing row, each used
/// once.
pub fn pair_across(missing: &[&MatchRow], candidates: &[MatchRow]) -> Vec<Pairing> {
    let mut sorted: Vec<&MatchRow> = candidates.iter().collect();
    sorted.sort_by_key(|row| row.key);
    let mut used = BTreeSet::new();
    let mut pairings = Vec::new();
    for ms in missing {
        let pick = |pool: &[&MatchRow]| -> Option<MatchKey> {
            if let Some(row) = pool.iter().find(|row| row.equals == ms.equals) {
                return Some(row.key);
            }
            match pool {
                [only] if ms.is_equivalent(only) => Some(only.key),
                _ => None,
            }
        };
        let other = |row: &&MatchRow| {
            !used.contains(&row.key)
                && row.library_id != ms.library_id
                && row.suffix == ms.suffix
                && row.created_ms > ms.created_ms
        };
        let mut chosen = None;
        if !ms.mbz_release_track_id.is_empty() {
            let pool: Vec<&MatchRow> = sorted
                .iter()
                .copied()
                .filter(other)
                .filter(|row| row.mbz_release_track_id == ms.mbz_release_track_id)
                .collect();
            chosen = pick(&pool);
        }
        if chosen.is_none() {
            let pool: Vec<&MatchRow> = sorted
                .iter()
                .copied()
                .filter(other)
                .filter(|row| {
                    row.mbz_release_track_id.is_empty()
                        && row.title == ms.title
                        && row.size == ms.size
                        && row.disc_number == ms.disc_number
                        && row.track_number == ms.track_number
                        && row.album == ms.album
                })
                .collect();
            chosen = pick(&pool);
        }
        if let Some(fresh) = chosen {
            used.insert(fresh);
            pairings.push(Pairing {
                missing: ms.key,
                fresh,
                branch: Branch::CrossLibrary,
            });
        }
    }
    pairings
}

#[cfg(test)]
#[path = "matcher_tests.rs"]
mod tests;
