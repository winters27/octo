use super::*;

fn t(artist: &str, title: &str, listeners: Option<i64>) -> SimilarTrack {
    SimilarTrack::new(artist, title, 1.0).with_listeners(listeners)
}

fn rank(query: &str, tracks: Vec<SimilarTrack>) -> Vec<(String, String)> {
    LastFmSearchRanking::rank(query, tracks)
        .into_iter()
        .map(|track| (track.artist, track.title))
        .collect()
}

fn pairs(rows: &[(&str, &str)]) -> Vec<(String, String)> {
    rows.iter()
        .map(|(artist, title)| (artist.to_string(), title.to_string()))
        .collect()
}

#[test]
fn adele_puts_the_biggest_hits_first_not_last_fms_fuzzy_order() {
    // Last.fm's own order for "adele", with the listener counts measured on 2026-10-06.
    let rows = rank(
        "adele",
        vec![
            t("Adele", "Skyfall", Some(1_430_000)),
            t("<Unknown>", "Adele - Hello", Some(346)),
            t("Adele", "Chasing Pavements", Some(1_650_000)),
            t("Adele", "Someone Like You", Some(2_200_000)),
            t("Adele", "Rolling in the Deep", Some(2_680_000)),
        ],
    );

    assert_eq!(
        rows,
        pairs(&[
            ("Adele", "Rolling in the Deep"),
            ("Adele", "Someone Like You"),
            ("Adele", "Chasing Pavements"),
            ("Adele", "Skyfall"),
            ("<Unknown>", "Adele - Hello"),
        ])
    );
}

#[test]
fn hello_puts_adele_first() {
    let rows = rank(
        "hello",
        vec![
            t("Lionel Richie", "Hello", Some(900_000)),
            t("Adele", "Hello", Some(1_070_000)),
            t("Martin Solveig", "Hello", Some(200_000)),
        ],
    );

    assert_eq!(rows[0], ("Adele".to_string(), "Hello".to_string()));
}

#[test]
fn same_listeners_keep_last_fms_order_and_rows_without_a_count_go_last() {
    let rows = rank(
        "song",
        vec![
            t("A", "No count", None),
            t("B", "First", Some(100)),
            t("C", "Second", Some(100)),
            t("D", "Bigger", Some(500)),
        ],
    );

    assert_eq!(
        rows,
        pairs(&[
            ("D", "Bigger"),
            ("B", "First"),
            ("C", "Second"),
            ("A", "No count")
        ])
    );
}

#[test]
fn ranking_is_stable_over_many_equal_rows() {
    let input: Vec<SimilarTrack> = (0..40)
        .map(|i| t("Artist", &format!("Song {i}"), Some(10)))
        .collect();
    let titles: Vec<String> = input.iter().map(|track| track.title.clone()).collect();

    let ranked: Vec<String> = LastFmSearchRanking::rank("artist", input)
        .into_iter()
        .map(|track| track.title)
        .collect();

    assert_eq!(ranked, titles);
}

#[test]
fn a_cyrillic_row_is_listed_after_the_latin_rows_for_a_latin_query() {
    let rows = rank(
        "adele hello",
        vec![
            t("Адель", "Привет", Some(3_000_000)),
            t("Adele", "Hello", Some(1_070_000)),
            t("Adele", "Skyfall", Some(20)),
        ],
    );

    assert_eq!(
        rows,
        pairs(&[("Adele", "Hello"), ("Adele", "Skyfall"), ("Адель", "Привет")])
    );
}

#[test]
fn other_scripts_are_listed_after_the_latin_rows_for_a_latin_query() {
    for (artist, title) in [
        ("田中", "こんにちは"), // CJK and kana
        ("العربي", "مرحبا"),    // Arabic
        ("안녕", "하세요"),     // Hangul
        ("שלום", "הי"),         // Hebrew
        ("สวัสดี", "ครับ"),        // Thai
        ("Αλέξης", "Τραγούδι"), // Greek
    ] {
        let rows = rank(
            "hello",
            vec![t(artist, title, Some(5_000_000)), t("Adele", "Hello", Some(10))],
        );

        assert_eq!(rows, pairs(&[("Adele", "Hello"), (artist, title)]), "{artist}");
    }
}

#[test]
fn rows_in_another_script_are_ranked_by_listeners_among_themselves() {
    let rows = rank(
        "yorushika",
        vec![
            t("ヨルシカ", "だから僕は音楽を辞めた", Some(200_000)),
            t("ヨルシカ", "ただ君に晴れ", Some(500_000)),
            t("Yorushika", "Say It", Some(1_000)),
        ],
    );

    assert_eq!(
        rows,
        pairs(&[
            ("Yorushika", "Say It"),
            ("ヨルシカ", "ただ君に晴れ"),
            ("ヨルシカ", "だから僕は音楽を辞めた"),
        ])
    );
}

#[test]
fn a_latin_title_with_a_greek_letter_is_kept() {
    // Damso's Ipseite is titled with Greek letters in front of French words.
    let rows = rank(
        "damso",
        vec![
            t("Damso", "Θ. Macarena", Some(90_000)),
            t("Damso", "Ε. Signaler", Some(80_000)),
            t("Damso", "Γ. Mosaïque solitaire", Some(70_000)),
        ],
    );

    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].1, "Θ. Macarena");
}

#[test]
fn a_cyrillic_query_keeps_cyrillic_rows_in_listener_order() {
    let rows = rank(
        "привет",
        vec![
            t("Adele", "Hello", Some(1_070_000)),
            t("Адель", "Привет", Some(3_000_000)),
        ],
    );

    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].1, "Привет");
}

#[test]
fn versions_of_one_song_are_one_row_the_most_listened() {
    for variant in [
        "Hello - Live",
        "Hello (Live at the Royal Albert Hall)",
        "Hello (2011 Remaster)",
        "Hello - Remastered 2011",
        "Hello [Mono Version]",
        "Hello (Radio Edit)",
        "Hello (Stereo)",
        "Hello (Demo)",
        "Hello (Acoustic)",
        "Hello (Live) (Remastered)",
    ] {
        let rows = rank(
            "hello",
            vec![
                t("Adele", variant, Some(50_000)),
                t("Adele", "Hello", Some(1_000_000)),
            ],
        );
        assert_eq!(rows, pairs(&[("Adele", "Hello")]), "{variant}");

        // The variant wins when it is the one people listen to.
        let reversed = rank(
            "hello",
            vec![
                t("Adele", variant, Some(3_000_000)),
                t("Adele", "Hello", Some(1_000_000)),
            ],
        );
        assert_eq!(reversed, pairs(&[("Adele", variant)]), "{variant}");
    }
}

#[test]
fn remixes_and_features_are_other_songs_and_stay() {
    for other in [
        "Hello (Skrillex Remix)",
        "Hello - Skrillex Remix",
        "Hello (Extended Mix)",
        "Hello (feat. Someone)",
        "Hello (Live Remix)",
        "Hello (Sped Up)",
        "Hello (Instrumental)",
    ] {
        let rows = rank(
            "hello",
            vec![
                t("Adele", "Hello", Some(1_000_000)),
                t("Adele", other, Some(50_000)),
            ],
        );

        assert_eq!(rows.len(), 2, "{other}");
    }
}

#[test]
fn the_same_title_by_two_artists_is_two_rows() {
    let rows = rank(
        "hello",
        vec![
            t("Adele", "Hello", Some(1_070_000)),
            t("Adele", "Hello (Live)", Some(90_000)),
            t("Lionel Richie", "Hello (Live)", Some(80_000)),
        ],
    );

    assert_eq!(
        rows,
        pairs(&[("Adele", "Hello"), ("Lionel Richie", "Hello (Live)")])
    );
}

#[test]
fn empty_stays_empty() {
    assert!(LastFmSearchRanking::rank("x", Vec::new()).is_empty());
}

#[test]
fn letters_decide_the_script_not_digits_or_marks() {
    assert!(!LastFmSearchRanking::is_mostly_non_latin(""));
    assert!(!LastFmSearchRanking::is_mostly_non_latin("1999 !!"));
    assert!(!LastFmSearchRanking::is_mostly_non_latin("Beyoncé Ｈｅｌｌｏ"));
    assert!(LastFmSearchRanking::is_mostly_non_latin("Привет 2024"));
}

#[test]
fn a_query_naming_a_version_keeps_the_version_asked_for() {
    let rows = rank(
        "love story taylor's version",
        vec![
            t("Taylor Swift", "Love Story", Some(2_000_000)),
            t("Taylor Swift", "Love Story (Taylor's Version)", Some(800_000)),
            t("Taylor Swift", "Love Story - Live", Some(10_000)),
        ],
    );

    // Nothing is folded, and the take typed in full is the exact match, so it leads.
    assert_eq!(
        rows,
        pairs(&[
            ("Taylor Swift", "Love Story (Taylor's Version)"),
            ("Taylor Swift", "Love Story"),
            ("Taylor Swift", "Love Story - Live"),
        ])
    );
}

#[test]
fn an_exact_title_beats_a_famous_song_that_only_contains_the_words() {
    // Last.fm's own order and counts for "On the Side" (issue #158, 2026.11.15): yit's song is
    // Last.fm's first row and was 24th after the listener sort.
    let rows = rank(
        "On the Side",
        vec![
            t("yit", "On the Side", Some(4_100)),
            t("Nujabes", "Dawn On The Side", Some(310_000)),
            t("The Black Keys", "On the Side of the Road", Some(52_000)),
            t("Ladytron", "Seventeen (On the Side)", Some(40_000)),
            t("Lost Kings", "On The Side", Some(1_200)),
        ],
    );

    assert_eq!(
        rows,
        pairs(&[
            ("yit", "On the Side"),
            ("Lost Kings", "On The Side"),
            ("Nujabes", "Dawn On The Side"),
            ("The Black Keys", "On the Side of the Road"),
            ("Ladytron", "Seventeen (On the Side)"),
        ])
    );
}

#[test]
fn an_exact_cyrillic_title_leads_its_longer_namesakes() {
    // "А я кайфую" (issue #158): Last.fm's first row came 19th behind "А я кайфую с ней".
    let rows = rank(
        "А я кайфую",
        vec![
            t("Арсен Шахунц", "А я кайфую", Some(9_000)),
            t("Ramil'", "А я кайфую с ней", Some(250_000)),
            t("Kambulat", "Я кайфую", Some(120_000)),
        ],
    );

    assert_eq!(rows[0], ("Арсен Шахунц".to_string(), "А я кайфую".to_string()));
    assert_eq!(
        rows[1..],
        pairs(&[("Ramil'", "А я кайфую с ней"), ("Kambulat", "Я кайфую")])
    );
}

#[test]
fn artist_and_title_typed_together_in_either_order_are_exact() {
    for query in [
        "yit on the side",
        "on the side yit",
        "yit - On The Side",
        "On the Side, yit",
    ] {
        let rows = rank(
            query,
            vec![
                t("Nujabes", "Dawn On The Side", Some(310_000)),
                t("yit", "On the Side", Some(4_100)),
            ],
        );

        assert_eq!(rows[0], ("yit".to_string(), "On the Side".to_string()), "{query}");
    }
}

#[test]
fn exact_titles_are_ranked_by_listeners_among_themselves() {
    // PR #81's case: every song titled "Hello" is exact, so Adele still leads them.
    let rows = rank(
        "hello",
        vec![
            t("Hello Seahorse!", "Bombay", Some(2_000_000)),
            t("Lionel Richie", "Hello", Some(900_000)),
            t("Adele", "Hello", Some(1_070_000)),
        ],
    );

    assert_eq!(
        rows,
        pairs(&[
            ("Adele", "Hello"),
            ("Lionel Richie", "Hello"),
            ("Hello Seahorse!", "Bombay"),
        ])
    );
}

#[test]
fn songs_by_the_artist_typed_go_before_songs_that_only_mention_it() {
    let rows = rank(
        "adele",
        vec![
            t("Various", "Adele's Song", Some(5_000_000)),
            t("Adele", "Skyfall", Some(1_430_000)),
            t("Adele feat. Someone", "Duet", Some(10_000)),
        ],
    );

    assert_eq!(
        rows,
        pairs(&[
            ("Adele", "Skyfall"),
            ("Adele feat. Someone", "Duet"),
            ("Various", "Adele's Song"),
        ])
    );
}

#[test]
fn an_exact_title_with_a_version_marker_is_exact() {
    assert_eq!(
        LastFmSearchRanking::match_of("hello", "Adele", "Hello (Live)"),
        MatchTier::Exact
    );
    assert_eq!(
        LastFmSearchRanking::match_of("ON THE SIDE", "yit", "On the Side!"),
        MatchTier::Exact
    );
    assert_eq!(
        LastFmSearchRanking::match_of("adele", "Adele", "Skyfall"),
        MatchTier::Artist
    );
    assert_eq!(
        LastFmSearchRanking::match_of("on the side", "Nujabes", "Dawn On The Side"),
        MatchTier::Other
    );
}

#[test]
fn an_exact_title_with_a_guest_credit_is_exact() {
    assert_eq!(
        LastFmSearchRanking::match_of(
            "after the storm kali uchis",
            "Kali Uchis",
            "After The Storm (feat. Tyler, The Creator & Bootsy Collins)"
        ),
        MatchTier::Exact
    );
    assert_eq!(
        LastFmSearchRanking::match_of("hello", "Adele", "Hello (feat. Someone)"),
        MatchTier::Exact
    );
    // A remix is another song, so its credit is part of its title.
    assert_eq!(
        LastFmSearchRanking::match_of("hello", "Adele", "Hello (Skrillex Remix)"),
        MatchTier::Other
    );
}

#[test]
fn a_query_without_letters_matches_nothing() {
    assert_eq!(LastFmSearchRanking::match_of("", "", ""), MatchTier::Other);
    assert_eq!(
        LastFmSearchRanking::match_of("  ", "Adele", "Hello"),
        MatchTier::Other
    );
}

#[test]
fn the_exact_match_still_goes_after_latin_rows_when_it_is_in_another_script() {
    // The other-script rule stays the outer one: a row mostly in another script goes after the
    // Latin rows even when its title is the query.
    let rows = rank(
        "hello",
        vec![
            t("Адель Адкинс", "Hello", Some(3_000_000)),
            t("Someone", "Hello There", Some(10)),
        ],
    );

    assert_eq!(rows[0], ("Someone".to_string(), "Hello There".to_string()));
}

#[test]
fn a_version_whose_marker_shares_a_word_with_the_query_keeps_its_row() {
    let rows = rank(
        "love story taylor's",
        vec![
            t("Taylor Swift", "Love Story", Some(2_000_000)),
            t("Taylor Swift", "Love Story (Taylor's Version)", Some(800_000)),
            t("Taylor Swift", "Love Story - Live", Some(10_000)),
        ],
    );

    // The marker the query names stays, and first, since it holds the query's last word; one
    // the query does not name is still folded away.
    assert_eq!(
        rows,
        pairs(&[
            ("Taylor Swift", "Love Story (Taylor's Version)"),
            ("Taylor Swift", "Love Story"),
        ])
    );
}

#[test]
fn a_title_and_artist_typed_together_put_that_artists_song_first() {
    // Every "After the Storm" track.search finds for the query, the better-known ones first.
    // Ordered by listeners alone, Kali Uchis's song was under all of them.
    let rows = rank(
        "after the storm kali uchis",
        vec![
            t("Mumford & Sons", "After the Storm", Some(900_000)),
            t("Bethel Music", "After the Storm", Some(300_000)),
            t("Aaron Smith", "After The Storm", Some(120_000)),
            t(
                "Kali Uchis",
                "After The Storm (feat. Tyler, The Creator & Bootsy Collins)",
                Some(80_000),
            ),
            t("Kali Uchis", "Telepatía", Some(1_500_000)),
        ],
    );

    assert_eq!(
        rows,
        pairs(&[
            (
                "Kali Uchis",
                "After The Storm (feat. Tyler, The Creator & Bootsy Collins)"
            ),
            ("Mumford & Sons", "After the Storm"),
            ("Bethel Music", "After the Storm"),
            ("Aaron Smith", "After The Storm"),
            ("Kali Uchis", "Telepatía"),
        ])
    );
}

#[test]
fn a_whole_title_named_goes_before_longer_titles_that_hold_it() {
    let rows = rank(
        "stay",
        vec![
            t("Sam Smith", "Stay With Me", Some(2_500_000)),
            t("The Kid LAROI", "Stay", Some(1_800_000)),
            t("Rihanna", "Stay", Some(1_600_000)),
        ],
    );

    assert_eq!(
        rows,
        pairs(&[
            ("The Kid LAROI", "Stay"),
            ("Rihanna", "Stay"),
            ("Sam Smith", "Stay With Me"),
        ])
    );
}

#[test]
fn a_misspelt_word_leaves_the_rest_of_the_query_to_decide() {
    // No row holds "deap"; the rows that hold the other words still go first.
    let rows = rank(
        "rolling in the deap adele",
        vec![
            t("Adele", "Skyfall", Some(1_430_000)),
            t("Aretha Franklin", "Rolling in the Deep", Some(200_000)),
            t("Adele", "Rolling in the Deep", Some(2_680_000)),
        ],
    );

    assert_eq!(rows[0], ("Adele".to_string(), "Rolling in the Deep".to_string()));
}

/// Every order `rows` can be in.
fn permutations<T: Clone>(rows: &[T]) -> Vec<Vec<T>> {
    if rows.len() <= 1 {
        return vec![rows.to_vec()];
    }
    let mut all = Vec::new();
    for at in 0..rows.len() {
        let mut rest = rows.to_vec();
        let first = rest.remove(at);
        for mut tail in permutations(&rest) {
            tail.insert(0, first.clone());
            all.push(tail);
        }
    }
    all
}

/// Ranks `rows` (artist, title, listeners) for `query` from every order they could arrive in and
/// checks each answer is `expected`. Only for rows whose order their own match and listeners fix:
/// rows that tie in every part keep the order they came in, so they would differ by input.
fn assert_ranked_from_every_order(
    query: &str,
    rows: &[(&str, &str, Option<i64>)],
    expected: &[(&str, &str)],
) {
    let expected = pairs(expected);
    for order in permutations(rows) {
        let tracks = order
            .iter()
            .map(|(artist, title, listeners)| t(artist, title, *listeners))
            .collect();

        assert_eq!(rank(query, tracks), expected, "{order:?}");
    }
}

#[test]
fn a_misspelt_word_is_decided_by_the_words_left_not_by_listeners() {
    // The row that holds the most of the words has the fewest listeners of the three.
    assert_ranked_from_every_order(
        "rolling in the deap adele",
        &[
            ("Aretha Franklin", "Rolling in the Deep", Some(2_000_000)),
            ("Adele", "Skyfall", Some(1_430_000)),
            ("Adele", "Rolling in the Deep", Some(200_000)),
        ],
        &[
            ("Adele", "Rolling in the Deep"),
            ("Aretha Franklin", "Rolling in the Deep"),
            ("Adele", "Skyfall"),
        ],
    );
}

#[test]
fn songs_by_the_artist_typed_stay_above_a_bigger_song_that_only_has_her_as_a_guest() {
    // The guest row holds the query's one word just as Skyfall does, and has more listeners.
    assert_ranked_from_every_order(
        "adele",
        &[
            ("Someone feat. Adele", "Hit", Some(5_000_000)),
            ("Adele", "Skyfall", Some(1_430_000)),
            ("Adele", "Hello", Some(1_070_000)),
        ],
        &[
            ("Adele", "Skyfall"),
            ("Adele", "Hello"),
            ("Someone feat. Adele", "Hit"),
        ],
    );
}

#[test]
fn an_artist_and_title_typed_with_no_space_are_exact_in_any_script() {
    // One run of letters is one word to a word match, so only the whole-key tier can see that
    // the first row is the artist and title typed together.
    assert_ranked_from_every_order(
        "周杰倫七里香",
        &[
            ("林俊傑", "七里香", Some(900_000)),
            ("周杰倫", "七里香", Some(10_000)),
            ("周杰倫", "夜曲", Some(2_000_000)),
        ],
        &[("周杰倫", "七里香"), ("周杰倫", "夜曲"), ("林俊傑", "七里香")],
    );
}

#[test]
fn the_whole_query_tier_comes_before_the_word_match() {
    // "acdc" is one word to the query and two ("ac", "dc") in "AC/DC", so the tribute act's row
    // names more of the query's words; the artist and title typed together still lead.
    assert_ranked_from_every_order(
        "acdc highway to hell",
        &[
            ("ACDC Tribute", "Highway to Hell", Some(2_000_000)),
            ("AC/DC", "Highway to Hell", Some(1_000)),
        ],
        &[("AC/DC", "Highway to Hell"), ("ACDC Tribute", "Highway to Hell")],
    );
}

#[test]
fn rows_whose_keys_all_differ_come_out_in_one_order_however_they_arrive() {
    assert_ranked_from_every_order(
        "after the storm kali uchis",
        &[
            ("Mumford & Sons", "After the Storm", Some(900_000)),
            ("Bethel Music", "After the Storm", Some(300_000)),
            ("Aaron Smith", "After The Storm", Some(120_000)),
            (
                "Kali Uchis",
                "After The Storm (feat. Tyler, The Creator & Bootsy Collins)",
                Some(80_000),
            ),
            ("Kali Uchis", "Telepatía", Some(1_500_000)),
        ],
        &[
            (
                "Kali Uchis",
                "After The Storm (feat. Tyler, The Creator & Bootsy Collins)",
            ),
            ("Mumford & Sons", "After the Storm"),
            ("Bethel Music", "After the Storm"),
            ("Aaron Smith", "After The Storm"),
            ("Kali Uchis", "Telepatía"),
        ],
    );
    assert_ranked_from_every_order(
        "stay",
        &[
            ("Sam Smith", "Stay With Me", Some(2_500_000)),
            ("The Kid LAROI", "Stay", Some(1_800_000)),
            ("Rihanna", "Stay", Some(1_600_000)),
        ],
        &[
            ("The Kid LAROI", "Stay"),
            ("Rihanna", "Stay"),
            ("Sam Smith", "Stay With Me"),
        ],
    );
}

/// `order_catalog_rows` over (artist, title, catalog length) rows, as the Deezer paths hold them.
fn catalog_order(
    query: &str,
    rows: Vec<(&'static str, &'static str, Option<i32>)>,
) -> Vec<(&'static str, &'static str)> {
    LastFmSearchRanking::order_catalog_rows(query, rows, |row| (row.0, row.1))
        .into_iter()
        .map(|row| (row.0, row.1))
        .collect()
}

#[test]
fn catalog_rows_put_the_named_artists_song_first_and_keep_the_catalog_order_between_equal_rows() {
    let ordered = catalog_order(
        "after the storm kali uchis",
        vec![
            ("Mumford & Sons", "After the Storm", Some(200)),
            ("Bethel Music", "After the Storm", Some(201)),
            (
                "Kali Uchis",
                "After The Storm (feat. Tyler, The Creator & Bootsy Collins)",
                Some(202),
            ),
            ("Aaron Smith", "After the Storm", None),
        ],
    );

    assert_eq!(
        ordered,
        [
            (
                "Kali Uchis",
                "After The Storm (feat. Tyler, The Creator & Bootsy Collins)"
            ),
            ("Mumford & Sons", "After the Storm"),
            ("Bethel Music", "After the Storm"),
            ("Aaron Smith", "After the Storm"),
        ]
    );
}

#[test]
fn catalog_rows_that_match_alike_keep_the_catalog_order() {
    let rows = vec![("A", "One", Some(1)), ("B", "Two", Some(2)), ("C", "Three", None)];

    assert_eq!(
        catalog_order("zzz", rows),
        [("A", "One"), ("B", "Two"), ("C", "Three")]
    );
}

#[test]
fn catalog_rows_by_the_band_typed_stand_level_with_songs_titled_its_name() {
    // "rush" is the band and a title of several other artists' songs: the band's songs keep the
    // places the catalog gave them among those songs, and a longer title goes after both.
    let ordered = catalog_order(
        "rush",
        vec![
            ("Rush Hour Crew", "Rush Hour", None),
            ("Rush", "Tom Sawyer", None),
            ("Ayumi Hamasaki", "Rush", None),
            ("Rush", "Limelight", None),
            ("Sean Paul", "Rush", None),
            ("Rush", "YYZ", None),
        ],
    );

    assert_eq!(
        ordered,
        [
            ("Rush", "Tom Sawyer"),
            ("Ayumi Hamasaki", "Rush"),
            ("Rush", "Limelight"),
            ("Sean Paul", "Rush"),
            ("Rush", "YYZ"),
            ("Rush Hour Crew", "Rush Hour"),
        ]
    );
}

#[test]
fn catalog_rows_in_another_script_go_last_for_a_latin_query() {
    // The first row is exact but mostly Cyrillic, so only the script step puts it last.
    let ordered = catalog_order(
        "hello",
        vec![("Адель Адкинс", "Hello", None), ("Someone", "Hello There", None)],
    );

    assert_eq!(ordered, [("Someone", "Hello There"), ("Адель Адкинс", "Hello")]);
}

#[test]
fn catalog_rows_whose_keys_all_differ_come_out_in_one_order_however_they_arrive() {
    let rows = vec![
        ("Адель", "Привет", None),
        ("Foo", "Bar", None),
        ("Kali Uchis", "Telepatía", None),
        ("Mumford & Sons", "After the Storm", None),
        (
            "Kali Uchis",
            "After The Storm (feat. Tyler, The Creator & Bootsy Collins)",
            None,
        ),
    ];
    let expected = [
        (
            "Kali Uchis",
            "After The Storm (feat. Tyler, The Creator & Bootsy Collins)",
        ),
        ("Mumford & Sons", "After the Storm"),
        ("Kali Uchis", "Telepatía"),
        ("Foo", "Bar"),
        ("Адель", "Привет"),
    ];

    for order in permutations(&rows) {
        assert_eq!(
            catalog_order("after the storm kali uchis", order.clone()),
            expected,
            "{order:?}"
        );
    }
}

#[test]
fn mixed_script_query_does_not_demote_native_script_and_folds_chinese_forms() {
    let rows = rank(
        "Mayday 派对动物",
        vec![
            t("Mayday", "Party Rock", Some(9_000_000)),
            t("Mayday", "派對動物", Some(500_000)),
            t("五月天", "派對動物", Some(800_000)),
        ],
    );
    assert_eq!(
        rows,
        pairs(&[
            ("Mayday", "派對動物"),
            ("五月天", "派對動物"),
            ("Mayday", "Party Rock"),
        ])
    );

    let catalog = catalog_order(
        "Mayday 派对动物",
        vec![("Mayday", "Party Rock", None), ("Mayday", "派對動物", None)],
    );
    assert_eq!(catalog, [("Mayday", "派對動物"), ("Mayday", "Party Rock")]);
}
