use super::*;

#[test]
fn versions_read_as_navidrome_reports_them() {
    let v065 = NavidromeVersion::new(0, 65, 0);
    assert_eq!(NavidromeVersion::parse("0.65.0 (b2debbb3)"), Some(v065));
    assert_eq!(NavidromeVersion::parse("v0.65.0"), Some(v065));
    assert_eq!(NavidromeVersion::parse("0.65.0-SNAPSHOT"), Some(v065));
    assert_eq!(NavidromeVersion::parse("0.65"), None);
    assert_eq!(NavidromeVersion::parse("0.65.0.1"), None);
    assert_eq!(NavidromeVersion::parse(""), None);
    assert_eq!(v065.to_string(), "0.65.0");
}

#[test]
fn each_version_gets_the_nearest_lower_table() {
    let v = NavidromeVersion::new;
    assert_eq!(table_for(None), TableFit::Ported(&RULE_TABLES[1]));
    assert_eq!(table_for(Some(v(0, 64, 2))), TableFit::Ported(&RULE_TABLES[0]));
    assert_eq!(table_for(Some(v(0, 64, 9))), TableFit::Ported(&RULE_TABLES[0]));
    assert_eq!(table_for(Some(v(0, 65, 0))), TableFit::Ported(&RULE_TABLES[1]));
    assert_eq!(
        table_for(Some(v(0, 65, 1))),
        TableFit::NewerThanPort(&RULE_TABLES[1])
    );
    assert_eq!(
        table_for(Some(v(1, 0, 0))),
        TableFit::NewerThanPort(&RULE_TABLES[1])
    );
    assert_eq!(table_for(Some(v(0, 64, 1))), TableFit::OlderThanFloor);
    assert_eq!(table_for(Some(v(0, 64, 1))).table(), None);
    assert!(
        RULE_TABLES
            .windows(2)
            .all(|pair| pair[0].version < pair[1].version)
    );
}

#[test]
fn navidrome_settings_fill_what_a_stored_copy_lacks() {
    let stored: NavidromeSettings =
        serde_json::from_str(r#"{"artist_joiner":" / ","recently_added_by":"modtime"}"#).expect("reads");
    assert_eq!(stored.artist_joiner, " / ");
    assert_eq!(stored.recently_added_by, RecentlyAddedBy::ModTime);
    assert_eq!(stored.pid_album, newest_table().album);
    assert!(stored.follow_symlinks);
    let text = serde_json::to_string(&stored).expect("writes");
    let back: NavidromeSettings = serde_json::from_str(&text).expect("reads back");
    assert_eq!(back, stored);
}
