//! `Lang`, the CLDR rule, numbers, sentences, plurals, fallbacks and the debug guards.

use super::catalog::{FILES, Tables, parse};
use super::words::{self, Arg, PluralForm, Words, fill, placeholders, plural_form};
use super::{Key, Lang, brands, latin_left};
use crate::key;

const SAMPLE_EN: &str = "Anna: this answer is in your language.";
const SAMPLE_RU: &str = "Anna: этот ответ на вашем языке.";

fn anna() -> [(&'static str, Arg); 1] {
    [("name", "Anna".into())]
}

#[test]
fn a_header_value_names_its_language_by_the_primary_subtag_ignoring_case() {
    let cases: [(&str, Option<Lang>); 12] = [
        ("en", Some(Lang::En)),
        ("EN", Some(Lang::En)),
        ("en-GB", Some(Lang::En)),
        ("ru", Some(Lang::Ru)),
        ("Ru-RU", Some(Lang::Ru)),
        (" ru_RU ", Some(Lang::Ru)),
        ("ru-", Some(Lang::Ru)),
        ("", None),
        ("de", None),
        ("russian", None),
        ("r", None),
        ("ru, en", None),
    ];
    for (value, lang) in cases {
        assert_eq!(Lang::parse(value), lang, "{value:?}");
    }
}

#[test]
fn every_catalog_language_reads_back_from_its_code_and_english_is_the_default() {
    assert_eq!(Lang::default(), Lang::En);
    assert_eq!(Lang::CATALOGS, [Lang::En, Lang::Ru]);
    for lang in Lang::CATALOGS {
        assert_eq!(Lang::parse(lang.code()), Some(lang));
    }
    assert_eq!(Lang::Ru.code(), "ru");
}

#[cfg(feature = "pseudo-lang")]
#[test]
fn the_pseudo_language_wraps_english_and_reads_back_from_qps() {
    assert_eq!(Lang::parse("qps-ploc"), Some(Lang::Pseudo));
    assert_eq!(Lang::Pseudo.code(), "qps");
    assert_eq!(
        words::t(Lang::Pseudo, key!("shared.probe.sample"), &anna()),
        format!("\u{27e6}{SAMPLE_EN}\u{27e7}")
    );
    assert_eq!(
        words::plural(Lang::Pseudo, key!("shared.probe.songs"), 5661, &[]),
        "\u{27e6}5,661 songs are ready.\u{27e7}"
    );
}

#[cfg(not(feature = "pseudo-lang"))]
#[test]
fn without_the_feature_qps_is_a_language_octo_does_not_speak() {
    assert_eq!(Lang::parse("qps"), None);
}

#[test]
fn russian_forms_follow_the_cldr_rule_and_english_has_one_and_other() {
    let ru: [(u64, PluralForm); 16] = [
        (0, PluralForm::Many),
        (1, PluralForm::One),
        (2, PluralForm::Few),
        (4, PluralForm::Few),
        (5, PluralForm::Many),
        (11, PluralForm::Many),
        (12, PluralForm::Many),
        (14, PluralForm::Many),
        (21, PluralForm::One),
        (22, PluralForm::Few),
        (25, PluralForm::Many),
        (101, PluralForm::One),
        (111, PluralForm::Many),
        (112, PluralForm::Many),
        (1001, PluralForm::One),
        (u64::MAX, PluralForm::Many),
    ];
    for (n, form) in ru {
        assert_eq!(plural_form(Lang::Ru, n), form, "ru {n}");
    }
    for (n, form) in [
        (0, PluralForm::Other),
        (1, PluralForm::One),
        (2, PluralForm::Other),
        (21, PluralForm::Other),
    ] {
        assert_eq!(plural_form(Lang::En, n), form, "en {n}");
    }
    assert_eq!(PluralForm::Few.as_str(), "few");
}

#[test]
fn numbers_group_thousands_with_a_comma_in_english_and_a_no_break_space_in_russian() {
    let cases: [(u64, &str, &str); 6] = [
        (0, "0", "0"),
        (999, "999", "999"),
        (1000, "1,000", "1\u{a0}000"),
        (5661, "5,661", "5\u{a0}661"),
        (12_345_678, "12,345,678", "12\u{a0}345\u{a0}678"),
        (
            u64::MAX,
            "18,446,744,073,709,551,615",
            "18\u{a0}446\u{a0}744\u{a0}073\u{a0}709\u{a0}551\u{a0}615",
        ),
    ];
    for (n, en, ru) in cases {
        assert_eq!(words::num(Lang::En, n), en);
        assert_eq!(words::num(Lang::Ru, n), ru);
    }
}

#[test]
fn a_sentence_is_said_in_the_language_asked_for() {
    assert_eq!(
        words::t(Lang::En, key!("shared.probe.sample"), &anna()),
        SAMPLE_EN
    );
    assert_eq!(
        words::t(Lang::Ru, key!("shared.probe.sample"), &anna()),
        SAMPLE_RU
    );
}

#[test]
fn a_plural_picks_the_form_and_writes_the_grouped_count() {
    let cases: [(Lang, u64, &str); 9] = [
        (Lang::En, 1, "1 song is ready."),
        (Lang::En, 2, "2 songs are ready."),
        (Lang::En, 5661, "5,661 songs are ready."),
        (Lang::Ru, 1, "1 трек готов."),
        (Lang::Ru, 2, "2 трека готовы."),
        (Lang::Ru, 5, "5 треков готовы."),
        (Lang::Ru, 21, "21 трек готов."),
        (Lang::Ru, 12, "12 треков готовы."),
        (Lang::Ru, 5661, "5\u{a0}661 трек готов."),
    ];
    for (lang, n, said) in cases {
        assert_eq!(
            words::plural(lang, key!("shared.probe.songs"), n, &[]),
            said,
            "{lang:?} {n}"
        );
    }
}

#[test]
fn words_keep_their_key_and_values_until_the_language_is_known() {
    let words = Words::new(key!("shared.probe.sample")).arg("name", "Anna");
    assert_eq!(words.key(), key!("shared.probe.sample"));
    assert_eq!(words.render(Lang::En), SAMPLE_EN);
    assert_eq!(words.render(Lang::Ru), SAMPLE_RU);
    let songs = Words::plural(key!("shared.probe.songs"), 3);
    assert_eq!(songs.render(Lang::En), "3 songs are ready.");
    assert_eq!(songs.render(Lang::Ru), "3 трека готовы.");
}

#[test]
fn a_sentence_missing_in_russian_is_the_english_one_and_a_number_follows_its_language() {
    let tables = Tables::from_files(&[
        (
            Lang::En,
            r#"{"strings":{"shared.x":"Kept {n}."},"plurals":{"shared.y":{"one":"{count} list","other":"{count} lists"}}}"#,
        ),
        (Lang::Ru, r#"{"strings":{},"plurals":{}}"#),
    ]);
    assert_eq!(
        tables.sentence(Lang::Ru, "shared.x"),
        Some(("Kept {n}.", Lang::En))
    );
    assert_eq!(tables.sentence(Lang::En, "shared.nope"), None);
    let (forms, lang) = tables
        .plural_forms(Lang::Ru, "shared.y")
        .expect("the English forms");
    assert_eq!((forms["other"].as_str(), lang), ("{count} lists", Lang::En));
    assert_eq!(
        fill(Lang::En, "shared.x", "Kept {n}.", &[("n", 5661_u64.into())], None),
        "Kept 5,661."
    );
}

#[test]
fn a_catalog_that_does_not_parse_adds_nothing() {
    let tables = Tables::from_files(&[
        (Lang::En, "{not json"),
        (Lang::Ru, r#"{"strings":{"a.b":"В"},"plurals":{}}"#),
    ]);
    assert_eq!(tables.sentence(Lang::En, "a.b"), None);
    assert_eq!(tables.sentence(Lang::Ru, "a.b"), Some(("В", Lang::Ru)));
}

#[test]
fn every_compiled_in_catalog_parses() {
    assert_eq!(FILES.len(), 8);
    for (lang, surface, raw) in FILES {
        assert!(parse(raw).is_ok(), "{surface}/{}.json", lang.code());
    }
}

#[test]
fn filling_is_one_pass_and_leaves_what_is_not_a_placeholder() {
    let args = [("a", Arg::from("{b}")), ("b", Arg::from("B"))];
    assert_eq!(fill(Lang::En, "k", "{a} {b}", &args, None), "{b} B");
    assert_eq!(fill(Lang::En, "k", "{not a name} {", &[], None), "{not a name} {");
    assert_eq!(placeholders("{a} {b c} {a} {}"), ["a", "a"]);
    assert_eq!(placeholders("Плейлистов: {lists}, {count}"), ["lists", "count"]);
}

#[test]
#[should_panic(expected = "k: no value for {name}")]
fn a_missing_value_panics() {
    let _ = fill(Lang::En, "k", "Hi {name}.", &[], None);
}

#[test]
#[should_panic(expected = "k: {name} is not in the sentence")]
fn an_unused_value_panics() {
    let _ = fill(Lang::En, "k", "Hi.", &anna(), None);
}

#[test]
#[should_panic(expected = "k: plural sets {count} itself")]
fn a_plural_given_its_own_count_panics() {
    let _ = fill(
        Lang::En,
        "k",
        "{count} songs",
        &[("count", 2_u64.into())],
        Some(2),
    );
}

#[test]
#[should_panic(expected = "shared.nope is not a sentence in the English catalog")]
fn a_key_missing_in_english_panics() {
    let _ = words::t(Lang::En, Key::from_literal("shared.nope"), &[]);
}

#[test]
#[should_panic(expected = "shared.probe.sample is not a plural in the English catalog")]
fn a_sentence_key_asked_for_as_a_plural_panics() {
    let _ = words::plural(Lang::En, key!("shared.probe.sample"), 2, &[]);
}

#[test]
#[should_panic(expected = "more than one count agrees with a word")]
fn two_russian_counts_that_both_agree_panic() {
    let args = [("songs", Arg::from(5_u64)), ("lists", Arg::from(2_u64))];
    let _ = fill(Lang::Ru, "k", "{songs} треков в {lists} плейлистах", &args, None);
}

#[test]
#[should_panic(expected = "more than one count agrees with a word")]
fn a_second_russian_count_beside_the_plural_count_panics() {
    let _ = fill(
        Lang::Ru,
        "k",
        "{count} треков из {lists} плейлистов",
        &[("lists", 2_u64.into())],
        Some(5),
    );
}

#[test]
fn russian_counts_in_the_label_form_do_not_agree() {
    let args = [("songs", Arg::from(5_u64)), ("lists", Arg::from(2_u64))];
    assert_eq!(
        fill(Lang::Ru, "k", "{songs} треков. Плейлистов: {lists}", &args, None),
        "5 треков. Плейлистов: 2"
    );
    assert_eq!(
        fill(Lang::Ru, "k", "Треков: {songs}, плейлистов: {lists}", &args, None),
        "Треков: 5, плейлистов: 2"
    );
    assert_eq!(
        fill(
            Lang::Ru,
            "k",
            "{count} треков. Плейлистов: {lists}",
            &[("lists", 2_u64.into())],
            Some(5)
        ),
        "5 треков. Плейлистов: 2"
    );
    assert_eq!(
        fill(Lang::En, "k", "{songs} songs in {lists} lists", &args, None),
        "5 songs in 2 lists"
    );
}

#[test]
fn the_brand_list_is_read_and_brands_and_placeholders_are_not_latin_words() {
    let brands = brands();
    assert!(brands.iter().any(|brand| brand == "Octo"), "{brands:?}");
    assert!(brands.iter().any(|brand| brand == "YouTube Music"), "{brands:?}");
    assert_eq!(
        latin_left("Откройте YouTube Music в Octo, {name}.", &brands),
        None
    );
    assert_eq!(
        latin_left("Откройте {name} и нажмите Save", &brands),
        Some("Save".to_string())
    );
    assert_eq!(latin_left("Octopus", &brands), Some("pus".to_string()));
    assert_eq!(latin_left("незакрытая {скобка", &brands), None);
    assert_eq!(latin_left("незакрытая {bad", &brands), Some("bad".to_string()));
}
