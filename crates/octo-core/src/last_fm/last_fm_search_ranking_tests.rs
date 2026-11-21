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
        SearchMatch::Exact
    );
    assert_eq!(
        LastFmSearchRanking::match_of("ON THE SIDE", "yit", "On the Side!"),
        SearchMatch::Exact
    );
    assert_eq!(
        LastFmSearchRanking::match_of("adele", "Adele", "Skyfall"),
        SearchMatch::Artist
    );
    assert_eq!(
        LastFmSearchRanking::match_of("on the side", "Nujabes", "Dawn On The Side"),
        SearchMatch::Other
    );
}

#[test]
fn a_query_without_letters_matches_nothing() {
    assert_eq!(LastFmSearchRanking::match_of("", "", ""), SearchMatch::Other);
    assert_eq!(
        LastFmSearchRanking::match_of("  ", "Adele", "Hello"),
        SearchMatch::Other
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

    // The marker the query names stays; one it does not is still folded away.
    assert_eq!(
        rows,
        pairs(&[
            ("Taylor Swift", "Love Story"),
            ("Taylor Swift", "Love Story (Taylor's Version)"),
        ])
    );
}
