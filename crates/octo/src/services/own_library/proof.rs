//! The mount proof: what a pass's listing proves, the re-stat of proof files before the
//! reconcile, witnesses spread over the top-level folders, and the probe's witness check.

use std::collections::BTreeMap;

use octo_library::LibPath;

use super::kinds::PassKind;
use super::meta::{MAX_WITNESSES, Witness, WitnessSet};
use super::seam::{RootSeam, is_not_found};
use super::seam_types::{SeamError, SlotClass};

/// What the listing showed of the proof set.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProofCounts {
    /// Present, untainted rows when the pass started (the proof set C).
    pub proof_set: usize,
    /// Proof-set rows found with their stored size and modification time, at their path or by
    /// the size, time and name match.
    pub proof_found: usize,
    /// Present rows when the pass started.
    pub present: usize,
    /// Present rows tainted `seen` outside an in-place re-read, found with their stored size
    /// and time.
    pub sound_row_found: bool,
    /// Present rows tainted `seen` by an in-place re-read, found with their stored size and time.
    pub in_place_found: usize,
}

/// What the witnesses showed a watcher pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WitnessCheck {
    /// The `none` flag: the store held no present row.
    NoneFlag,
    /// Witnesses stored and at least one stats with its stored size and time.
    Found,
    /// Witnesses stored and none does; or an empty list; or none stored.
    Gone,
}

/// The pass's proof outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Proof {
    /// Absences are judged.
    Proven,
    /// Proven only because the proof set was empty: no absence is judged; they are held.
    ProvenEmpty,
    /// Nothing proves the root: nothing is marked.
    Unproven,
    /// The listing proved, but the re-stat before the reconcile found the proof files gone.
    Withdrawn,
    /// A watcher pass whose witnesses are gone: nothing judged, a whole proof pass is asked for.
    NotJudged,
}

impl Proof {
    pub fn proven(self) -> bool {
        matches!(self, Proof::Proven | Proof::ProvenEmpty)
    }

    pub fn judges(self) -> bool {
        self == Proof::Proven
    }
}

/// The mount proof for a whole pass; `recheck` is whether a re-stated proof file still matched (`None` when
/// nothing was re-stated).
pub fn decide_whole(counts: &ProofCounts, recheck: Option<bool>) -> Proof {
    let listed = if counts.proof_set > 0 {
        if counts.proof_found > 0 {
            Proof::Proven
        } else {
            Proof::Unproven
        }
    } else if counts.present == 0 || counts.sound_row_found || counts.in_place_found * 2 > counts.present {
        Proof::ProvenEmpty
    } else {
        Proof::Unproven
    };
    match (listed, recheck) {
        (Proof::Proven | Proof::ProvenEmpty, Some(false)) => Proof::Withdrawn,
        (outcome, _) => outcome,
    }
}

/// The mount proof for a watcher pass on a root the last whole pass proved.
pub fn decide_watcher(witnesses: &WitnessCheck) -> Proof {
    match witnesses {
        WitnessCheck::NoneFlag | WitnessCheck::Found => Proof::Proven,
        WitnessCheck::Gone => Proof::NotJudged,
    }
}

/// The kind of pass a request runs as: a watcher pass on a root not proven by the last whole
/// pass, or whose target is the root, runs whole.
pub fn effective_kind(requested: PassKind, root_proven: bool, targets_root: bool) -> PassKind {
    match requested {
        PassKind::Watcher if !root_proven || targets_root => PassKind::Whole,
        other => other,
    }
}

/// Up to [`MAX_WITNESSES`] of `rows` (sorted by path), spread over the top-level folders: the
/// first of each folder in turn, then the second, and so on.
pub fn spread(rows: &[Witness]) -> Vec<Witness> {
    spread_n(rows, MAX_WITNESSES)
}

/// Up to `limit` of `rows` (sorted by path), spread round-robin over the top-level folders.
pub fn spread_n(rows: &[Witness], limit: usize) -> Vec<Witness> {
    if limit == 0 || rows.is_empty() {
        return Vec::new();
    }
    let mut by_top: BTreeMap<Vec<u8>, Vec<&Witness>> = BTreeMap::new();
    for row in rows {
        let top = row
            .path
            .components()
            .next()
            .map(|first| first.to_vec())
            .unwrap_or_default();
        let top = if row.path.parent().is_some_and(|p| p.is_root()) {
            Vec::new()
        } else {
            top
        };
        by_top.entry(top).or_default().push(row);
    }
    let mut picked = Vec::new();
    let mut round = 0;
    while picked.len() < limit {
        let mut any = false;
        for rows in by_top.values() {
            if let Some(row) = rows.get(round) {
                any = true;
                picked.push((*row).clone());
                if picked.len() == limit {
                    break;
                }
            }
        }
        if !any {
            break;
        }
        round += 1;
    }
    picked
}

fn precision_unit(ns: i64) -> i64 {
    if ns.rem_euclid(1_000_000_000) == 0 {
        1_000_000_000
    } else if ns.rem_euclid(1_000_000) == 0 {
        1_000_000
    } else if ns.rem_euclid(1_000) == 0 {
        1_000
    } else {
        1
    }
}

/// Compares a stored mtime against a disk mtime at the coarser precision of the two values
/// (`10^9`, `10^6`, `10^3`, or `1` nanosecond). Zero timestamps never match.
pub fn mtime_matches_stored(stored_ns: i64, disk_ns: i64) -> bool {
    if stored_ns == 0 || disk_ns == 0 {
        return false;
    }
    let unit = precision_unit(stored_ns).max(precision_unit(disk_ns));
    stored_ns.checked_sub(stored_ns.rem_euclid(unit)) == disk_ns.checked_sub(disk_ns.rem_euclid(unit))
}

/// Reports whether a live `stat` satisfies a stored witness (non-zero size and mtime, exact size
/// match, and coarser-precision mtime match).
pub fn witness_matches_stat(witness: &Witness, size: u64, mtime_ns: i64) -> bool {
    witness.size > 0
        && witness.mtime_ns != 0
        && i64::try_from(size).ok() == Some(witness.size)
        && mtime_matches_stored(witness.mtime_ns, mtime_ns)
}

/// Re-stats files against their stored size and time on the pass's slots. Answers how many
/// still match; a call that cannot tell stops the pass.
pub async fn restat(seam: &RootSeam, files: &[Witness]) -> Result<usize, SeamError> {
    Ok(restat_matching(seam, files).await?.len())
}

/// Re-stats `files` on the pass's slots and returns the witnesses that still match on disk,
/// carrying the freshly read size and mtime.
pub async fn restat_matching(seam: &RootSeam, files: &[Witness]) -> Result<Vec<Witness>, SeamError> {
    let mut matched = Vec::new();
    for file in files {
        match seam.stat(SlotClass::Pass, &file.path).await {
            Ok(stat) if witness_matches_stat(file, stat.size, stat.mtime_ns) => {
                if let Ok(size) = i64::try_from(stat.size) {
                    matched.push(Witness {
                        path: file.path.clone(),
                        size,
                        mtime_ns: stat.mtime_ns,
                    });
                }
            }
            Ok(_) => {}
            Err(error) if is_not_found(&error) => {}
            Err(SeamError::Io(_)) => {}
            Err(other) => return Err(other),
        }
    }
    Ok(matched)
}

/// The witness check of a watcher pass.
pub async fn check_witnesses(
    seam: &RootSeam,
    stored: Option<&WitnessSet>,
) -> Result<WitnessCheck, SeamError> {
    match stored {
        Some(WitnessSet::NoneFlag) => Ok(WitnessCheck::NoneFlag),
        Some(WitnessSet::List(list)) if !list.is_empty() => {
            if restat(seam, list).await? > 0 {
                Ok(WitnessCheck::Found)
            } else {
                Ok(WitnessCheck::Gone)
            }
        }
        _ => Ok(WitnessCheck::Gone),
    }
}

/// Whether a witness's path lies under one of the targets.
pub fn under_any(path: &LibPath, targets: &[LibPath]) -> bool {
    targets
        .iter()
        .any(|target| target.is_root() || path == target || path.starts_with(target))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(path: &str) -> Witness {
        Witness {
            path: LibPath::from_text(path),
            size: 1,
            mtime_ns: 1,
        }
    }

    #[test]
    fn decide_whole_follows_d8() {
        let c = |proof_set, proof_found, present, sound, in_place_found| ProofCounts {
            proof_set,
            proof_found,
            present,
            sound_row_found: sound,
            in_place_found,
        };
        assert_eq!(decide_whole(&c(10, 1, 10, true, 0), None), Proof::Proven);
        assert_eq!(
            decide_whole(&c(10, 0, 10, true, 0), None),
            Proof::Unproven,
            "C not empty: only C proves"
        );
        assert_eq!(
            decide_whole(&c(0, 0, 0, false, 0), None),
            Proof::ProvenEmpty,
            "a new store"
        );
        assert_eq!(decide_whole(&c(0, 0, 5, true, 0), None), Proof::ProvenEmpty);
        assert_eq!(decide_whole(&c(0, 0, 5, false, 0), None), Proof::Unproven);
        assert_eq!(
            decide_whole(&c(0, 0, 5, false, 1), None),
            Proof::Unproven,
            "a single in-place re-read does not prove over absent rows"
        );
        assert_eq!(
            decide_whole(&c(0, 0, 5, false, 3), None),
            Proof::ProvenEmpty,
            "a majority of in-place re-reads recovers a whole retag"
        );
        assert_eq!(
            decide_whole(&c(10, 3, 10, true, 0), Some(false)),
            Proof::Withdrawn
        );
        assert_eq!(decide_whole(&c(10, 3, 10, true, 0), Some(true)), Proof::Proven);
        assert!(!Proof::ProvenEmpty.judges());
    }

    #[test]
    fn witnesses_spread_over_top_folders() {
        let rows: Vec<Witness> = ["A/1", "A/2", "A/3", "B/1", "C/1", "C/2", "root.flac"]
            .iter()
            .map(|p| w(p))
            .collect();
        let picked: Vec<String> = spread(&rows)
            .iter()
            .map(|w| w.path.display().into_owned())
            .collect();
        assert_eq!(
            picked,
            vec!["root.flac", "A/1", "B/1", "C/1", "A/2", "C/2", "A/3"]
        );
        let many: Vec<Witness> = (0..20).map(|i| w(&format!("X/{i:02}"))).collect();
        assert_eq!(spread(&many).len(), MAX_WITNESSES);
    }

    #[test]
    fn a_watcher_pass_on_an_unproven_root_or_at_the_root_runs_whole() {
        assert_eq!(effective_kind(PassKind::Watcher, true, false), PassKind::Watcher);
        assert_eq!(effective_kind(PassKind::Watcher, false, false), PassKind::Whole);
        assert_eq!(effective_kind(PassKind::Watcher, true, true), PassKind::Whole);
        assert_eq!(effective_kind(PassKind::Reread, false, false), PassKind::Reread);
    }
}
