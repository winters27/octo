//! The album rule a library uses in Navidrome mode. Each candidate rule is tested song by song
//! against the album id Navidrome reports; a stored rule changes only when another candidate
//! matches more songs on two walks in a row.

use octo_library::rules::{ALBUM_LEGACY, LibraryRules, RULE_TABLES, RuleSource, RuleTable};
use serde::{Deserialize, Serialize};

/// Folder grouping, alone and behind the release id.
pub const FOLDER_RULES: [&str; 2] = ["folder", "musicbrainz_albumid|folder"];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Candidate {
    pub album: String,
    pub group_album_releases: bool,
    pub source: RuleSource,
}

impl Candidate {
    /// Whether this candidate gives the same ids as `album` with `group`: grouping releases
    /// changes ids only under the legacy rule.
    pub fn same_rule(&self, album: &str, group: bool) -> bool {
        self.album == album && (self.album != ALBUM_LEGACY || self.group_album_releases == group)
    }

    pub fn rules(&self, track: &str, track_source: RuleSource) -> LibraryRules {
        LibraryRules {
            album: self.album.clone(),
            album_source: self.source,
            track: track.to_owned(),
            track_source,
            group_album_releases: self.group_album_releases,
        }
    }
}

/// What the rule is chosen from.
#[derive(Clone, Copy, Debug)]
pub struct RuleInputs<'a> {
    pub stored: Option<&'a LibraryRules>,
    /// The library's own `pidAlbum` and `pidTrack`, when Navidrome lists them.
    pub library_album: Option<&'a str>,
    pub library_track: Option<&'a str>,
    /// `PID.Album` and `PID.Track` from Navidrome's config, when it gave them.
    pub config_album: Option<&'a str>,
    pub config_track: Option<&'a str>,
    pub group_album_releases: bool,
    /// The rule table of the Navidrome version.
    pub table: &'static RuleTable,
}

fn named(value: Option<&str>) -> Option<&str> {
    value.filter(|rule| !rule.trim().is_empty())
}

/// The track rule: the library's own, else the config's, else the version's default.
pub fn track_rule(inputs: &RuleInputs<'_>) -> (String, RuleSource) {
    if let Some(rule) = named(inputs.library_track) {
        return (rule.to_owned(), RuleSource::Property);
    }
    if let Some(rule) = named(inputs.config_track) {
        return (rule.to_owned(), RuleSource::Config);
    }
    (inputs.table.track.to_owned(), RuleSource::Default)
}

/// The album rule the library or config names, else the version's default, with its source.
fn named_album(inputs: &RuleInputs<'_>) -> Candidate {
    let (album, source) = if let Some(rule) = named(inputs.library_album) {
        (rule, RuleSource::Property)
    } else if let Some(rule) = named(inputs.config_album) {
        (rule, RuleSource::Config)
    } else {
        (inputs.table.album, RuleSource::Default)
    };
    Candidate {
        album: album.to_owned(),
        group_album_releases: inputs.group_album_releases,
        source,
    }
}

/// Every candidate in tie order: the stored rule, the library's, the config's, the version's
/// default, every table's default newest first, the folder rules, then the legacy rule with
/// releases apart and grouped. A rule listed earlier is not listed again.
pub fn candidates(inputs: &RuleInputs<'_>) -> Vec<Candidate> {
    let group = inputs.group_album_releases;
    let mut list: Vec<Candidate> = Vec::new();
    let mut push = |album: &str, group: bool, source: RuleSource| {
        if album.trim().is_empty() || list.iter().any(|known| known.same_rule(album, group)) {
            return;
        }
        list.push(Candidate {
            album: album.to_owned(),
            group_album_releases: group,
            source,
        });
    };
    if let Some(stored) = inputs.stored {
        push(&stored.album, stored.group_album_releases, stored.album_source);
    }
    if let Some(rule) = named(inputs.library_album) {
        push(rule, group, RuleSource::Property);
    }
    if let Some(rule) = named(inputs.config_album) {
        push(rule, group, RuleSource::Config);
    }
    push(inputs.table.album, group, RuleSource::Default);
    for table in RULE_TABLES.iter().rev() {
        push(table.album, group, RuleSource::Tested);
    }
    for rule in FOLDER_RULES {
        push(rule, group, RuleSource::Tested);
    }
    push(ALBUM_LEGACY, false, RuleSource::Tested);
    push(ALBUM_LEGACY, true, RuleSource::Tested);
    list
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Decision {
    /// No song could be tested; the rule is the stored one, else the named one.
    Untested,
    /// The stored rule matches at least as many songs as any other.
    Kept,
    /// No rule was stored; the winner matched at least half the songs.
    Taken,
    /// Another candidate matched more songs than the stored rule once; the next walk confirms.
    Challenged,
    /// The same candidate matched more songs on two walks in a row and is the rule now.
    Switched,
    /// No candidate matched half the songs.
    NoneFits,
}

/// A candidate that beat the stored rule, with the walks in a row it did.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Challenger {
    pub album: String,
    pub group_album_releases: bool,
    pub walks: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleOutcome {
    pub rules: LibraryRules,
    pub decision: Decision,
    pub challenger: Option<Challenger>,
    /// The report line when no rule fits.
    pub line: Option<String>,
    /// Walk again at once to confirm the challenger.
    pub confirm_now: bool,
}

pub fn none_fits_line(best: u64, total: u64) -> String {
    format!("no album rule fits: {best} of {total}")
}

/// Decides the rule from the songs each candidate matched (`counts`, in `candidates`' order) out
/// of `total` songs tested. Ties go to the earliest candidate, which puts the stored rule first.
pub fn decide(
    inputs: &RuleInputs<'_>,
    candidates: &[Candidate],
    counts: &[u64],
    total: u64,
    challenger: Option<&Challenger>,
) -> RuleOutcome {
    let (track, track_source) = track_rule(inputs);
    let best_count = counts.iter().copied().max().unwrap_or(0);
    let best = counts.iter().position(|count| *count == best_count);
    let fits = best_count.saturating_mul(2) >= total;
    let outcome = |rules: LibraryRules, decision: Decision| RuleOutcome {
        rules,
        decision,
        challenger: None,
        line: None,
        confirm_now: false,
    };
    let Some(stored) = inputs.stored else {
        let fallback = named_album(inputs).rules(&track, track_source);
        if total == 0 {
            return outcome(fallback, Decision::Untested);
        }
        return match best {
            Some(at) if fits => outcome(candidates[at].rules(&track, track_source), Decision::Taken),
            _ => RuleOutcome {
                line: Some(none_fits_line(best_count, total)),
                ..outcome(fallback, Decision::NoneFits)
            },
        };
    };
    let kept = LibraryRules {
        track: track.clone(),
        track_source,
        ..stored.clone()
    };
    if total == 0 {
        return RuleOutcome {
            challenger: challenger.cloned(),
            ..outcome(kept, Decision::Untested)
        };
    }
    if !fits {
        return RuleOutcome {
            line: Some(none_fits_line(best_count, total)),
            ..outcome(kept, Decision::NoneFits)
        };
    }
    let stored_count = candidates
        .iter()
        .position(|candidate| candidate.same_rule(&stored.album, stored.group_album_releases))
        .map_or(0, |at| counts[at]);
    let Some(at) = best.filter(|_| stored_count < best_count) else {
        return outcome(kept, Decision::Kept);
    };
    let winner = &candidates[at];
    let walks = challenger
        .filter(|known| winner.same_rule(&known.album, known.group_album_releases))
        .map_or(0, |known| known.walks);
    if walks >= 1 {
        return outcome(winner.rules(&track, track_source), Decision::Switched);
    }
    RuleOutcome {
        challenger: Some(Challenger {
            album: winner.album.clone(),
            group_album_releases: winner.group_album_releases,
            walks: 1,
        }),
        confirm_now: true,
        ..outcome(kept, Decision::Challenged)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateCount {
    pub album: String,
    pub group_album_releases: bool,
    pub source: RuleSource,
    pub songs: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlbumRuleReport {
    pub walk: i64,
    /// Songs tested.
    pub songs: u64,
    pub candidates: Vec<CandidateCount>,
    pub rule: String,
    pub source: RuleSource,
    pub group_album_releases: bool,
    pub decision: Decision,
    pub line: Option<String>,
    pub challenger: Option<Challenger>,
}

pub fn report(
    walk: i64,
    candidates: &[Candidate],
    counts: &[u64],
    total: u64,
    outcome: &RuleOutcome,
) -> AlbumRuleReport {
    AlbumRuleReport {
        walk,
        songs: total,
        candidates: candidates
            .iter()
            .zip(counts)
            .map(|(candidate, songs)| CandidateCount {
                album: candidate.album.clone(),
                group_album_releases: candidate.group_album_releases,
                source: candidate.source,
                songs: *songs,
            })
            .collect(),
        rule: outcome.rules.album.clone(),
        source: outcome.rules.album_source,
        group_album_releases: outcome.rules.group_album_releases,
        decision: outcome.decision,
        line: outcome.line.clone(),
        challenger: outcome.challenger.clone(),
    }
}

#[cfg(test)]
#[path = "album_rule_tests.rs"]
mod tests;
