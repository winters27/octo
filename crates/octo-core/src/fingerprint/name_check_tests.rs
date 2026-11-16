//! The one name rule, case by case.

use super::NameDecision::{Agree, CantTell, Differ};
use super::*;

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| value.to_string()).collect()
}

fn titled(mb_titles: &[&str]) -> AskedIdentity {
    AskedIdentity {
        mb_titles: strings(mb_titles),
        ..Default::default()
    }
}

/// The shipped checks' artist decision with no routing title.
fn artist(
    identity: &AskedIdentity,
    asked: &str,
    joined: &str,
    credits: &[&str],
    ids: &[&str],
) -> NameDecision {
    artist_decision(
        identity,
        asked,
        "",
        joined,
        &strings(credits),
        &strings(ids),
        ArtistTest::Shipped,
    )
}

/// Each case of the rule with the answer it must give: names in two scripts never refuse, names in
/// one script still do, digits alone compare with anything but digits beside another script's
/// letters, a difference only at a conflicted character class can't tell, a clean class agrees,
/// an R recording title agrees in its own script, and an id-only recording never agrees by names.
#[test]
fn name_check_cases() {
    let none = AskedIdentity::default();
    let title = |asked: &str, got: &str| title_decision(&none, asked, got, Against::Recording);

    assert_eq!(title("LOVE Machine", "LOVEマシーン"), CantTell);
    assert_eq!(title("Sakura Drops", "SAKURAドロップス"), CantTell);
    assert_eq!(title("1999", "Gold"), Differ);
    assert_eq!(title("2002", "2002年"), CantTell);
    assert_eq!(title("发如雪", "髮如雪"), CantTell);
    assert_eq!(
        title("说好的幸福呢", "說好的幸福呢"),
        CantTell,
        "a conflicted class"
    );
    assert_eq!(title("踴", "踊"), Agree, "a clean class");
    assert_eq!(title("Odoritakunaru", "踊りたくなる"), CantTell);
    assert_eq!(
        title_decision(
            &titled(&["踊りたくなる"]),
            "Odoritakunaru",
            "踊りたくなる",
            Against::Recording
        ),
        Agree,
        "R's own recording title"
    );

    assert_eq!(
        artist(
            &none,
            "Yuki Chiba",
            "千葉雄喜 feat. KOHH",
            &["千葉雄喜", "KOHH"],
            &[]
        ),
        CantTell
    );
    assert_eq!(
        artist(
            &none,
            "Yuki Chiba",
            "千葉雄喜 feat. Megan Thee Stallion",
            &["千葉雄喜", "Megan Thee Stallion"],
            &[]
        ),
        CantTell
    );
    assert_eq!(
        artist(&none, "Jung Kook", "정국, Latto", &["정국", "Latto"], &[]),
        CantTell
    );
    assert_eq!(
        artist(&none, "Maignardi", "Taylor Swift", &["Taylor Swift"], &[]),
        Differ
    );

    // An id-only recording: no title, no credited name.
    assert_eq!(title("Teardrop", ""), CantTell);
    assert_eq!(artist(&none, "Massive Attack", "", &[], &[]), CantTell);
    assert_eq!(
        artist(
            &none,
            "Massive Attack",
            "",
            &[],
            &["10adbe5e-a2c0-4bf3-8249-2b4cbf6e6ca8"]
        ),
        CantTell
    );
}

/// Decisive ids on both sides with none shared: names in one script that differ refuse, names in
/// other scripts can't tell, and names that agree only soften to can't tell. A shared id agrees
/// whatever the names; Various Artists and `[unknown]` decide nothing; a searched id agrees when a
/// credit carries it and never refuses.
#[test]
fn decisive_ids_refuse_names_soften() {
    let ids = AskedIdentity {
        artist_ids: strings(&["a-1"]),
        ..Default::default()
    };
    assert_eq!(
        artist(&ids, "Yuki Chiba", "Somebody Else", &["Somebody Else"], &["A-1"]),
        Agree
    );
    assert_eq!(
        artist(&ids, "Taylor Swift", "Maignardi", &["Maignardi"], &["b-2"]),
        Differ
    );
    assert_eq!(
        artist(&ids, "Yuki Chiba", "千葉雄喜", &["千葉雄喜"], &["b-2"]),
        CantTell
    );
    assert_eq!(
        artist(&ids, "Taylor Swift", "Taylor Swift", &["Taylor Swift"], &["b-2"]),
        CantTell
    );
    assert_eq!(
        artist_decision(
            &ids,
            "Taylor Swift",
            "",
            "Taylor Swift",
            &strings(&["Taylor Swift"]),
            &strings(&["b-2"]),
            ArtistTest::Heart
        ),
        CantTell
    );

    let various = AskedIdentity {
        artist_ids: strings(&[VARIOUS_ARTISTS_ID]),
        ..Default::default()
    };
    assert_eq!(
        artist(
            &various,
            "Taylor Swift",
            "Taylor Swift",
            &["Taylor Swift"],
            &[UNKNOWN_ARTIST_ID]
        ),
        Agree
    );

    let searched = AskedIdentity {
        searched_artist_ids: strings(&["s-1"]),
        ..Default::default()
    };
    assert_eq!(
        artist(&searched, "Yuki Chiba", "千葉雄喜", &["千葉雄喜"], &["S-1"]),
        Agree
    );
    assert_eq!(
        artist(&searched, "Yuki Chiba", "千葉雄喜", &["千葉雄喜"], &["b-2"]),
        CantTell
    );
}

/// An R recording title that disagrees with the routing title in the same script is not an asked
/// title (it would let another song agree), and neither is one that adds a version; one in another
/// script stays.
#[test]
fn a_disagreeing_mb_title_is_dropped() {
    let identity = titled(&["Yesterday", "Help! (Live)", "ヘルプ"]);
    assert_eq!(asked_titles(&identity, "Help!"), strings(&["Help!", "ヘルプ"]));
    assert_eq!(
        title_decision(&identity, "Help!", "Yesterday", Against::Recording),
        Differ
    );
    assert_eq!(
        title_decision(&identity, "Help!", "ヘルプ", Against::Recording),
        Agree
    );
}
