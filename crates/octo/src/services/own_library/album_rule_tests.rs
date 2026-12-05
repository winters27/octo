use octo_library::rules::{ALBUM_LEGACY, LibraryRules, RULE_TABLES, RuleSource};

use super::*;

fn table() -> &'static octo_library::rules::RuleTable {
    &RULE_TABLES[0]
}

fn inputs(stored: Option<&LibraryRules>) -> RuleInputs<'_> {
    RuleInputs {
        stored,
        library_album: None,
        library_track: None,
        config_album: Some(RULE_TABLES[0].album),
        config_track: None,
        group_album_releases: false,
        table: table(),
    }
}

fn stored(album: &str, source: RuleSource) -> LibraryRules {
    LibraryRules {
        album: album.to_owned(),
        album_source: source,
        ..LibraryRules::defaults(table())
    }
}

/// Counts with `winner` at `at` and `rest` everywhere else.
fn counts(len: usize, at: usize, winner: u64, rest: u64) -> Vec<u64> {
    (0..len).map(|i| if i == at { winner } else { rest }).collect()
}

fn index_of(list: &[Candidate], album: &str, group: bool) -> usize {
    list.iter()
        .position(|candidate| candidate.same_rule(album, group))
        .expect("a candidate")
}

#[test]
fn candidates_come_in_tie_order_with_no_rule_twice() {
    let kept = stored("folder", RuleSource::Tested);
    let mut with_library = inputs(Some(&kept));
    with_library.library_album = Some("musicbrainz_albumid|folder");
    let list = candidates(&with_library);
    let albums: Vec<(&str, bool, RuleSource)> = list
        .iter()
        .map(|c| (c.album.as_str(), c.group_album_releases, c.source))
        .collect();
    assert_eq!(
        albums,
        [
            ("folder", false, RuleSource::Tested),
            ("musicbrainz_albumid|folder", false, RuleSource::Property),
            (RULE_TABLES[0].album, false, RuleSource::Config),
            (RULE_TABLES[1].album, false, RuleSource::Tested),
            (ALBUM_LEGACY, false, RuleSource::Tested),
            (ALBUM_LEGACY, true, RuleSource::Tested),
        ]
    );
}

#[test]
fn a_first_walk_takes_a_winner_matching_half_the_songs() {
    let list = candidates(&inputs(None));
    let folder = index_of(&list, "folder", false);
    let outcome = decide(
        &inputs(None),
        &list,
        &counts(list.len(), folder, 50, 10),
        100,
        None,
    );
    assert_eq!(outcome.decision, Decision::Taken);
    assert_eq!(outcome.rules.album, "folder");
    assert_eq!(outcome.rules.album_source, RuleSource::Tested);
    assert_eq!(outcome.rules.track_source, RuleSource::Default);
    assert!(outcome.line.is_none());
}

#[test]
fn a_first_walk_where_none_fits_stores_the_named_rule_with_its_source() {
    let list = candidates(&inputs(None));
    let outcome = decide(&inputs(None), &list, &counts(list.len(), 3, 40, 10), 100, None);
    assert_eq!(outcome.decision, Decision::NoneFits);
    assert_eq!(outcome.rules.album, RULE_TABLES[0].album);
    assert_eq!(outcome.rules.album_source, RuleSource::Config);
    assert_eq!(outcome.line.as_deref(), Some("no album rule fits: 40 of 100"));
}

#[test]
fn three_albums_of_a_thousand_differing_keep_the_rule() {
    let kept = stored(RULE_TABLES[0].album, RuleSource::Config);
    let list = candidates(&inputs(Some(&kept)));
    let outcome = decide(
        &inputs(Some(&kept)),
        &list,
        &counts(list.len(), 0, 997, 400),
        1_000,
        None,
    );
    assert_eq!(outcome.decision, Decision::Kept);
    assert_eq!(outcome.rules.album, kept.album);
    assert!(outcome.challenger.is_none());
}

#[test]
fn a_tie_keeps_the_stored_rule() {
    let kept = stored("folder", RuleSource::Tested);
    let list = candidates(&inputs(Some(&kept)));
    let config = index_of(&list, RULE_TABLES[0].album, false);
    let mut tied = counts(list.len(), 0, 600, 0);
    tied[config] = 600;
    let outcome = decide(&inputs(Some(&kept)), &list, &tied, 1_000, None);
    assert_eq!(outcome.decision, Decision::Kept);
    assert_eq!(outcome.rules.album, "folder");
}

#[test]
fn a_better_candidate_on_one_walk_does_not_switch() {
    let kept = stored(RULE_TABLES[0].album, RuleSource::Config);
    let list = candidates(&inputs(Some(&kept)));
    let legacy = index_of(&list, ALBUM_LEGACY, true);
    let mut walk = counts(list.len(), legacy, 900, 0);
    walk[0] = 800;
    let outcome = decide(&inputs(Some(&kept)), &list, &walk, 1_000, None);
    assert_eq!(outcome.decision, Decision::Challenged);
    assert_eq!(outcome.rules.album, kept.album);
    assert!(outcome.confirm_now);
    let challenger = outcome.challenger.expect("a challenger");
    assert_eq!(
        (
            challenger.album.as_str(),
            challenger.group_album_releases,
            challenger.walks
        ),
        (ALBUM_LEGACY, true, 1)
    );

    // Another candidate winning the next walk starts over.
    let folder = index_of(&list, "folder", false);
    let mut other = counts(list.len(), folder, 900, 0);
    other[0] = 800;
    let next = decide(&inputs(Some(&kept)), &list, &other, 1_000, Some(&challenger));
    assert_eq!(next.decision, Decision::Challenged);
    assert_eq!(next.challenger.expect("a challenger").album, "folder");
}

#[test]
fn the_same_candidate_winning_two_walks_in_a_row_switches() {
    let kept = stored(RULE_TABLES[0].album, RuleSource::Config);
    let list = candidates(&inputs(Some(&kept)));
    let legacy = index_of(&list, ALBUM_LEGACY, true);
    let mut walk = counts(list.len(), legacy, 900, 0);
    walk[0] = 800;
    let first = decide(&inputs(Some(&kept)), &list, &walk, 1_000, None);
    let second = decide(
        &inputs(Some(&kept)),
        &list,
        &walk,
        1_000,
        first.challenger.as_ref(),
    );
    assert_eq!(second.decision, Decision::Switched);
    assert_eq!(second.rules.album, ALBUM_LEGACY);
    assert!(second.rules.group_album_releases);
    assert_eq!(second.rules.album_source, RuleSource::Tested);
    assert!(second.challenger.is_none());
    assert!(!second.confirm_now);
}

#[test]
fn under_half_keeps_the_rule_and_says_none_fits() {
    let kept = stored(RULE_TABLES[0].album, RuleSource::Config);
    let list = candidates(&inputs(Some(&kept)));
    let challenger = Challenger {
        album: "folder".to_owned(),
        group_album_releases: false,
        walks: 1,
    };
    let outcome = decide(
        &inputs(Some(&kept)),
        &list,
        &counts(list.len(), 2, 300, 100),
        1_000,
        Some(&challenger),
    );
    assert_eq!(outcome.decision, Decision::NoneFits);
    assert_eq!(outcome.rules.album, kept.album);
    assert!(outcome.challenger.is_none());
    assert_eq!(outcome.line.as_deref(), Some("no album rule fits: 300 of 1000"));
}

#[test]
fn no_song_tested_keeps_everything() {
    let kept = stored("folder", RuleSource::Tested);
    let list = candidates(&inputs(Some(&kept)));
    let challenger = Challenger {
        album: ALBUM_LEGACY.to_owned(),
        group_album_releases: false,
        walks: 1,
    };
    let outcome = decide(
        &inputs(Some(&kept)),
        &list,
        &vec![0; list.len()],
        0,
        Some(&challenger),
    );
    assert_eq!(outcome.decision, Decision::Untested);
    assert_eq!(outcome.rules.album, "folder");
    assert_eq!(outcome.challenger, Some(challenger));
}

#[test]
fn the_track_rule_is_the_librarys_then_the_configs_then_the_default() {
    let mut chosen = inputs(None);
    assert_eq!(
        track_rule(&chosen),
        (table().track.to_owned(), RuleSource::Default)
    );
    chosen.config_track = Some("musicbrainz_trackid|title");
    assert_eq!(track_rule(&chosen).1, RuleSource::Config);
    chosen.library_track = Some("title");
    assert_eq!(track_rule(&chosen), ("title".to_owned(), RuleSource::Property));
}
