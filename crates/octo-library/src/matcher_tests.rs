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

fn timed(title: &str, suffix: &str, pid: &str, seconds: f32) -> SongFacts {
    SongFacts {
        duration: seconds,
        ..facts(title, suffix, pid)
    }
}

const OCTO: Tiers = Tiers {
    release_any_suffix: true,
    stem: true,
};

fn stem_pair(missing: &MatchRow, fresh: &[MatchRow]) -> Vec<Pairing> {
    pair_with(std::slice::from_ref(missing), fresh, &[], &[], OCTO)
}

#[test]
fn the_stem_tier_pairs_a_new_container_beside_it() {
    // 1b: mp3 replaced by a flac with MusicBrainz ids added, so the track PID moved.
    let old = row(
        MatchKey::Row(1),
        "A/Album/01 Song.mp3",
        &timed("Song", "mp3", "p-old", 200.0),
        10,
    );
    let new = row(
        MatchKey::Row(2),
        "A/Album/01 Song.flac",
        &timed("Song", "flac", "p-new", 200.4),
        30,
    );
    assert_eq!(
        stem_pair(&old, std::slice::from_ref(&new)),
        vec![Pairing {
            missing: MatchKey::Row(1),
            fresh: MatchKey::Row(2),
            branch: Branch::Stem
        }]
    );
    // 2c: a curly apostrophe straightened in the same container change.
    let old = row(
        MatchKey::Row(3),
        "A/Album/02 Dont.mp3",
        &timed("Don\u{2019}t", "mp3", "p2", 180.0),
        10,
    );
    let new = row(
        MatchKey::File(0),
        "A/Album/02 Dont.m4a",
        &timed("Don't", "m4a", "p3", 181.5),
        20,
    );
    assert_eq!(stem_pair(&old, std::slice::from_ref(&new)).len(), 1);
    // The wide side: a row from an earlier, unjudged pass.
    let wide = row(
        MatchKey::Row(9),
        "A/Album/02 Dont.m4a",
        &timed("Don't", "m4a", "p3", 181.5),
        20,
    );
    let pairings = pair_with(
        std::slice::from_ref(&old),
        &[],
        std::slice::from_ref(&wide),
        &[],
        OCTO,
    );
    assert_eq!(pairings[0].fresh, MatchKey::Row(9));
    assert_eq!(Branch::Stem.golden_name(), "STEM");
}

#[test]
fn stem_negatives_stay_apart() {
    let old = row(
        MatchKey::Row(1),
        "A/Album/01 Intro.mp3",
        &timed("Intro", "mp3", "p1", 60.0),
        10,
    );
    let cases = [
        (
            "n1 other folder",
            row(
                MatchKey::Row(2),
                "A/Other/01 Intro.flac",
                &timed("Intro", "flac", "q", 60.0),
                1,
            ),
        ),
        (
            "n2 other name",
            row(
                MatchKey::Row(2),
                "A/Album/01 Intro (live).flac",
                &timed("Intro", "flac", "q", 60.0),
                1,
            ),
        ),
        (
            "n4 length 2.5 s off",
            row(
                MatchKey::Row(2),
                "A/Album/01 Intro.flac",
                &timed("Intro", "flac", "q", 62.5),
                1,
            ),
        ),
        (
            "n5 same length, unrelated title",
            row(
                MatchKey::Row(2),
                "A/Album/01 Intro.flac",
                &timed("Outro", "flac", "q", 60.0),
                1,
            ),
        ),
        (
            "n6 same title, 6 s off",
            row(
                MatchKey::Row(2),
                "A/Album/01 Intro.flac",
                &timed("Intro", "flac", "q", 66.0),
                1,
            ),
        ),
        (
            "2d retitled remaster, 3 s off",
            row(
                MatchKey::Row(2),
                "A/Album/01 Intro.flac",
                &timed("Intro (Remastered)", "flac", "q", 63.0),
                1,
            ),
        ),
        (
            "same suffix",
            row(
                MatchKey::Row(2),
                "A/Album/01 Intro.MP3",
                &timed("Intro", "mp3", "q", 60.0),
                1,
            ),
        ),
    ];
    for (name, fresh) in cases {
        assert!(stem_pair(&old, std::slice::from_ref(&fresh)).is_empty(), "{name}");
    }
    // n3: two twins beside it; neither is taken and both rows stay.
    let a = row(
        MatchKey::Row(2),
        "A/Album/01 Intro.flac",
        &timed("Intro", "flac", "q", 60.0),
        1,
    );
    let b = row(
        MatchKey::Row(3),
        "A/Album/01 Intro.m4a",
        &timed("Intro", "m4a", "r", 60.0),
        1,
    );
    assert!(stem_pair(&old, &[a, b]).is_empty(), "n3");
    // Without Octo's tiers the stem twin is never paired.
    let twin = row(
        MatchKey::Row(2),
        "A/Album/01 Intro.flac",
        &timed("Intro", "flac", "q", 60.0),
        1,
    );
    assert!(pair(std::slice::from_ref(&old), std::slice::from_ref(&twin), &[]).is_empty());
}

#[test]
fn release_track_id_takes_any_suffix_only_with_octo_tiers() {
    let mut old_facts = timed("Song", "mp3", "p-member", 200.0);
    old_facts.mbz_release_track_id = "rt-1".to_owned();
    let mut new_facts = timed("Song", "flac", "p-pool", 200.0);
    new_facts.mbz_release_track_id = "rt-1".to_owned();
    let old = MatchRow::new(
        MatchKey::Row(1),
        2,
        LibPath::from_text("Album/01 Song.mp3"),
        &old_facts,
        10,
        1_000,
    );
    let new = MatchRow::new(
        MatchKey::Row(7),
        1,
        LibPath::from_text("Album/01 Song.flac"),
        &new_facts,
        30,
        2_000,
    );
    assert!(pair_across(&[&old], std::slice::from_ref(&new)).is_empty());
    assert_eq!(
        pair_across_with(&[&old], std::slice::from_ref(&new), OCTO),
        vec![Pairing {
            missing: MatchKey::Row(1),
            fresh: MatchKey::Row(7),
            branch: Branch::CrossLibrary
        }]
    );
}

#[test]
fn pid_tiers_win_and_navidrome_pairing_is_unchanged() {
    // One missing and one fresh row in a PID group stay `Single` with the stem tier on.
    let old = row(
        MatchKey::Row(1),
        "A/Album/01 Song.mp3",
        &timed("Song", "mp3", "p", 200.0),
        10,
    );
    let new = row(
        MatchKey::Row(2),
        "A/Album/01 Song.flac",
        &timed("Song", "flac", "p", 200.0),
        30,
    );
    let with = pair_with(
        std::slice::from_ref(&old),
        std::slice::from_ref(&new),
        &[],
        &[],
        OCTO,
    );
    let without = pair(std::slice::from_ref(&old), std::slice::from_ref(&new), &[]);
    assert_eq!(with, without);
    assert_eq!(with[0].branch, Branch::Single);

    let twin = row(
        MatchKey::Row(3),
        "A/Album/01 Song.m4a",
        &timed("Song", "m4a", "q", 200.0),
        20,
    );
    assert!(
        pair(std::slice::from_ref(&old), std::slice::from_ref(&twin), &[]).is_empty(),
        "Navidrome's pairing has no stem tier"
    );
    assert_eq!(
        pair_with(
            std::slice::from_ref(&old),
            std::slice::from_ref(&twin),
            &[],
            &[],
            OCTO,
        )
        .iter()
        .map(|pairing| pairing.branch)
        .collect::<Vec<_>>(),
        vec![Branch::Stem]
    );

    let mut gone_facts = timed("Song", "mp3", "p-gone", 200.0);
    gone_facts.mbz_release_track_id = "rt-1".to_owned();
    let gone = MatchRow::new(
        MatchKey::Row(4),
        2,
        LibPath::from_text("B/01 Song.mp3"),
        &gone_facts,
        10,
        1_000,
    );
    let mut other_facts = timed("Song", "flac", "p-other", 200.0);
    other_facts.mbz_release_track_id = "rt-1".to_owned();
    let other = MatchRow::new(
        MatchKey::Row(5),
        1,
        LibPath::from_text("C/01 Song.flac"),
        &other_facts,
        30,
        2_000,
    );
    assert!(
        pair(std::slice::from_ref(&gone), &[], std::slice::from_ref(&other)).is_empty(),
        "Navidrome's release track id tier keeps to one suffix"
    );
    assert_eq!(
        pair_with(
            std::slice::from_ref(&gone),
            &[],
            &[],
            std::slice::from_ref(&other),
            OCTO,
        )
        .iter()
        .map(|pairing| pairing.branch)
        .collect::<Vec<_>>(),
        vec![Branch::CrossLibrary]
    );
}
