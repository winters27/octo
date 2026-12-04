use super::*;
use crate::facts::SongFacts;

fn facts(title: &str, suffix: &str, pid: &str) -> SongFacts {
    SongFacts {
        title: title.to_owned(),
        album: "Album".to_owned(),
        suffix: suffix.to_owned(),
        track_pid: pid.to_owned(),
        track_number: 1,
        disc_number: 1,
        ..SongFacts::default()
    }
}

fn row(key: MatchKey, path: &str, facts: &SongFacts, size: i64) -> MatchRow {
    MatchRow::new(key, 1, LibPath::from_text(path), facts, size, 1_000)
}

#[test]
fn an_unchanged_file_at_a_new_path_is_exact() {
    let f = facts("Song", "mp3", "p");
    let pairings = pair(
        &[row(MatchKey::Row(1), "a/t1.mp3", &f, 10)],
        &[row(MatchKey::File(0), "b/renamed.mp3", &f, 10)],
        &[],
    );
    assert_eq!(
        pairings,
        vec![Pairing {
            missing: MatchKey::Row(1),
            fresh: MatchKey::File(0),
            branch: Branch::Exact
        }]
    );
}

#[test]
fn equals_covers_size_and_facts_but_not_ids_or_links() {
    let a = facts("Song", "mp3", "p1");
    let mut b = a.clone();
    b.track_pid = "p2".to_owned();
    b.album_id = "other".to_owned();
    b.genres = vec!["Rock".to_owned()];
    assert_eq!(equals_key(&a, 10), equals_key(&b, 10));
    assert_ne!(equals_key(&a, 10), equals_key(&a, 11));
    let mut c = a.clone();
    c.codec = "FLAC".to_owned();
    assert_ne!(equals_key(&a, 10), equals_key(&c, 10));
}

#[test]
fn one_missing_and_one_fresh_in_a_group_pair_whatever_they_are() {
    let mp3 = facts("Song", "mp3", "p");
    let flac = facts("Song", "flac", "p");
    let pairings = pair(
        &[row(MatchKey::Row(1), "a/x.mp3", &mp3, 10)],
        &[row(MatchKey::File(0), "a/other-name.flac", &flac, 99)],
        &[],
    );
    assert_eq!(pairings[0].branch, Branch::Single);
}

#[test]
fn exact_beats_equivalent_and_equivalent_takes_the_last_seen() {
    // s11f: d1 and d2 duplicates; d1 moved (exact), d2 replaced by a flac of the same base name.
    let d = facts("Dup", "mp3", "p");
    let flac = facts("Dup", "flac", "p");
    let pairings = pair(
        &[
            row(MatchKey::Row(1), "a/d1.mp3", &d, 10),
            row(MatchKey::Row(2), "a/d2.mp3", &d, 10),
        ],
        &[
            row(MatchKey::File(0), "b/d1.mp3", &d, 10),
            row(MatchKey::File(1), "a/d2.flac", &flac, 20),
        ],
        &[],
    );
    let mut branches: Vec<_> = pairings.iter().map(|p| p.branch).collect();
    branches.sort();
    assert_eq!(branches, vec![Branch::Exact, Branch::Equivalent]);
    assert!(pairings.contains(&Pairing {
        missing: MatchKey::Row(2),
        fresh: MatchKey::File(1),
        branch: Branch::Equivalent
    }));

    let one = facts("One", "flac", "q");
    let first = row(MatchKey::File(0), "x/song.flac", &one, 30);
    let last = row(MatchKey::File(1), "y/song.flac", &one, 31);
    let missing = [
        row(MatchKey::Row(5), "a/song.mp3", &facts("One", "mp3", "q"), 1),
        row(MatchKey::Row(6), "a/zzz.mp3", &facts("One", "mp3", "q"), 2),
    ];
    let pairings = pair(&missing, &[first, last], &[]);
    assert_eq!(pairings[0].fresh, MatchKey::File(1), "the last equivalent wins");
}

#[test]
fn each_fresh_row_is_used_once_and_ties_go_by_key() {
    // s07c: two identical duplicates, one deleted and one moved: the lower key takes the file.
    let d = facts("Dup", "mp3", "p");
    let pairings = pair(
        &[
            row(MatchKey::Row(2), "a/d2.mp3", &d, 10),
            row(MatchKey::Row(1), "a/d1.mp3", &d, 10),
        ],
        &[row(MatchKey::File(0), "m/d2.mp3", &d, 10)],
        &[],
    );
    assert_eq!(pairings.len(), 1);
    assert_eq!(pairings[0].missing, MatchKey::Row(1));
}

#[test]
fn rows_with_no_pid_are_never_matched() {
    let f = facts("Song", "mp3", "");
    assert!(
        pair(
            &[row(MatchKey::Row(1), "a.mp3", &f, 1)],
            &[row(MatchKey::File(0), "b.mp3", &f, 1)],
            &[]
        )
        .is_empty()
    );
}

#[test]
fn cross_library_tiers_run_only_for_groups_with_no_match() {
    let f = facts("Song", "mp3", "p");
    let mut other = row(MatchKey::Row(9), "x.mp3", &f, 10);
    other.library_id = 2;
    other.created_ms = 2_000;
    other.track_pid = "p-in-two".to_owned();
    // Matched in its own library: never tried across.
    let pairings = pair(
        &[row(MatchKey::Row(1), "x.mp3", &f, 10)],
        &[row(MatchKey::File(0), "y.mp3", &f, 10)],
        std::slice::from_ref(&other),
    );
    assert_eq!(pairings.len(), 1);
    assert_eq!(pairings[0].branch, Branch::Exact);
    // No match in its library: the properties tier takes the other library's newer row.
    let pairings = pair(
        &[row(MatchKey::Row(1), "x.mp3", &f, 10)],
        &[],
        std::slice::from_ref(&other),
    );
    assert_eq!(pairings[0].branch, Branch::CrossLibrary);
    assert_eq!(pairings[0].fresh, MatchKey::Row(9));
    // Older than the missing row, or another suffix (s11i): no match.
    let mut older = other.clone();
    older.created_ms = 500;
    assert!(pair(&[row(MatchKey::Row(1), "x.mp3", &f, 10)], &[], &[older]).is_empty());
    let mut flac = other.clone();
    flac.suffix = "flac".to_owned();
    assert!(pair(&[row(MatchKey::Row(1), "x.mp3", &f, 10)], &[], &[flac]).is_empty());
}

#[test]
fn the_mbid_tier_needs_the_same_id_and_suffix() {
    let mut f = facts("Song", "mp3", "p");
    f.mbz_release_track_id = "mbid-1".to_owned();
    let mut moved = facts("Song retagged", "mp3", "p2");
    moved.mbz_release_track_id = "mbid-1".to_owned();
    let mut other = row(MatchKey::Row(9), "z/x.mp3", &moved, 10);
    other.library_id = 2;
    other.created_ms = 2_000;
    let pairings = pair(&[row(MatchKey::Row(1), "x.mp3", &f, 10)], &[], &[other]);
    assert_eq!(pairings[0].branch, Branch::CrossLibrary);
}
