use serde_json::json;

use super::*;

fn artist(name: &str, sort: &str, country: &str, others: &[&str]) -> KnownArtist {
    KnownArtist {
        id: "id".into(),
        name: name.into(),
        sort_name: sort.into(),
        country: country.into(),
        other_names: others.iter().map(|name| name.to_string()).collect(),
    }
}

fn home(name: &str, country: &str) -> Home {
    artist(name, "", country, &[])
        .home()
        .expect("a home with a script of its own")
}

fn jay_chou() -> KnownArtist {
    artist(
        "周杰倫",
        "Chou, Jay",
        "TW",
        &[
            "Jay",
            "Jay Chou",
            "Zhou Jielun",
            "ジェイ・チョウ",
            "周杰伦",
            "주걸륜",
        ],
    )
}

/// 稻香 as the music database writes it, its releases kept to one of each kind.
fn rice_field() -> RecordingNames {
    let capricorn = |title: &str, status: &str, country: &str| {
        json!({
            "title": title, "status": status, "country": country,
            "release-group": {"id": "277e7c44", "title": "魔杰座", "aliases": []},
        })
    };
    RecordingNames::read(&json!({
        "id": "15fa43de-d2eb-41ac-9144-219362319908",
        "title": "稻香",
        "length": 223453,
        "artist-credit": [{
            "name": "周杰倫",
            "artist": {
                "id": "a223958d-5c56-4b2c-a30a-87e357bc121b",
                "name": "周杰倫", "sort-name": "Chou, Jay", "country": "TW",
                "aliases": [{"name": "Jay Chou", "sort-name": "Chou, Jay"}, {"name": "周杰伦"}],
            },
        }],
        "releases": [
            capricorn("魔杰座", "Official", "TW"),
            capricorn("魔杰座 Capricorn", "Pseudo-Release", ""),
            capricorn("Capricorn", "Official", "US"),
            {"title": "巨星金曲", "status": "Official",
             "release-group": {"id": "7271a7a7", "title": "巨星金曲"}},
        ],
    }))
    .expect("a recording")
}

#[test]
fn a_title_is_taken_only_in_the_script_of_the_artists_home() {
    let cases = [
        ("Rice Field", "稻香", home("周杰倫", "TW"), Some("稻香")),
        ("Lemon", "Lemon", home("米津玄師", "JP"), None),
        (
            "Zenzenzense",
            "前前前世",
            home("RADWIMPS", "JP"),
            Some("前前前世"),
        ),
        (
            "Yoru ni Kakeru",
            "夜に駆ける",
            home("YOASOBI", "JP"),
            Some("夜に駆ける"),
        ),
        ("Spring Day", "봄날", home("BTS", "KR"), Some("봄날")),
        (
            "Gruppa krovi",
            "Группа крови",
            home("Кино", "SU"),
            Some("Группа крови"),
        ),
        (
            "Tamally Maak",
            "تملى معاك",
            home("عمرو دياب", "EG"),
            Some("تملى معاك"),
        ),
        ("Tum Hi Ho", "Tum Hi Ho", home("Arijit Singh", "IN"), None),
        (
            "Tum Hi Ho",
            "तुम ही हो",
            home("Arijit Singh", "IN"),
            Some("तुम ही हो"),
        ),
        ("Rice Field", "Rice Field", home("周杰倫", "TW"), None),
        ("稻香", "稻香", home("周杰倫", "TW"), None),
        ("Rice Field", "ライスフィールド", home("周杰倫", "TW"), None),
        ("Spring Day", "スプリング・デイ", home("BTS", "KR"), None),
    ];
    for (catalog, offered, home, expected) in cases {
        assert_eq!(
            own_title(catalog, offered, &home).as_deref(),
            expected,
            "{catalog} / {offered}"
        );
    }
}

#[test]
fn a_western_artist_has_no_home_to_be_renamed_for() {
    for (name, country, others) in [
        ("Taylor Swift", "US", &["テイラー・スウィフト", "泰勒丝"][..]),
        ("Queen", "GB", &["クイーン"]),
        ("The Beatles", "GB", &["ザ・ビートルズ", "Битлз"]),
        ("Björk", "IS", &[]),
        ("Stromae", "BE", &[]),
    ] {
        let known = artist(name, name, country, others);
        assert!(known.home().is_none(), "{name}");
        assert!(known.own_name().is_none(), "{name}");
        assert_eq!(known.own_spellings().count(), 0, "{name}");
    }
}

#[test]
fn the_take_and_the_guests_the_catalog_names_stay_on_the_title() {
    let taiwan = home("周杰倫", "TW");
    let japan = home("米津玄師", "JP");
    for (catalog, offered, home, expected) in [
        (
            "Blue and White Porcelain (Live)",
            "青花瓷",
            &taiwan,
            Some("青花瓷 (Live)"),
        ),
        (
            "Blue and White Porcelain (Live)",
            "青花瓷 (Live)",
            &taiwan,
            Some("青花瓷 (Live)"),
        ),
        ("Blue and White Porcelain", "青花瓷 (Live)", &taiwan, None),
        (
            "Faraway (feat. Fei Yu-Ching)",
            "千里之外",
            &taiwan,
            Some("千里之外 (feat. Fei Yu-Ching)"),
        ),
        (
            "Faraway (feat. Fei Yu-Ching)",
            "千里之外 (feat. 費玉清)",
            &taiwan,
            Some("千里之外 (feat. 費玉清)"),
        ),
        ("Uchiage Hanabi", "打上花火 (Instrumental)", &japan, None),
    ] {
        assert_eq!(
            own_title(catalog, offered, home).as_deref(),
            expected,
            "{catalog} / {offered}"
        );
    }
}

#[test]
fn an_album_is_named_only_when_one_of_its_releases_has_the_catalogs_name() {
    let recording = rice_field();
    let taiwan = home("周杰倫", "TW");
    assert_eq!(recording.seconds, Some(223));
    assert_eq!(
        recording.own_album("Capricorn", &taiwan).as_deref(),
        Some("魔杰座")
    );
    assert_eq!(recording.own_album("Greatest Hits", &taiwan), None);
    assert_eq!(recording.own_album("魔杰座", &taiwan), None);
    assert_eq!(recording.own_album("", &taiwan), None);
}

#[test]
fn a_single_named_after_its_song_takes_the_songs_own_name() {
    let single = RecordingNames::read(&json!({
        "id": "x", "title": "紅蓮華",
        "releases": [{"title": "紅蓮華", "status": "Official",
                      "release-group": {"id": "g", "title": "紅蓮華"}}],
    }))
    .expect("a recording");
    assert_eq!(
        single
            .own_single("Gurenge - Single", "Gurenge", "紅蓮華")
            .as_deref(),
        Some("紅蓮華")
    );
    assert_eq!(single.own_single("LEO-NiNE", "Gurenge", "紅蓮華"), None);
}

#[test]
fn an_artist_goes_by_each_name_the_music_database_lists() {
    let jay = jay_chou();
    for name in ["Jay Chou", "jay chou", "周杰倫", "周杰伦", "Chou Jay"] {
        assert!(jay.goes_by(name), "{name}");
    }
    assert!(!jay.goes_by("JJ Lin"));
    assert!(!jay.goes_by(""));
    assert_eq!(jay.own_name(), Some("周杰倫"));
    assert_eq!(jay.own_spellings().collect::<Vec<_>>(), ["周杰伦"]);
}

#[test]
fn every_artist_of_a_credit_is_renamed_and_nothing_else_of_it() {
    let names = |name: &str| match name {
        "Jay Chou" => Some("周杰倫".to_string()),
        "Fei Yu-Ching" => Some("費玉清".to_string()),
        _ => None,
    };
    for (credit, expected) in [
        ("Jay Chou", Some("周杰倫")),
        ("Jay Chou, Fei Yu-Ching", Some("周杰倫, 費玉清")),
        ("Jay Chou & Taylor Swift", Some("周杰倫 & Taylor Swift")),
        ("Taylor Swift", None),
        ("Various Artists", None),
        ("周杰倫", None),
        ("", None),
    ] {
        assert_eq!(renamed_credit(credit, names).as_deref(), expected, "{credit}");
    }
}

#[test]
fn singapore_han_artist_keeps_home_script_and_zh_cn_language() {
    let jj = artist("林俊傑", "Lin, JJ", "SG", &["JJ Lin"]);
    assert_eq!(jj.home().as_ref().and_then(|home| home.language), Some("zh-CN"));
    assert_eq!(jj.own_name(), Some("林俊傑"));
}
