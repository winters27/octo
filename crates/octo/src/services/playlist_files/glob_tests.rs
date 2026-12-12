use super::{folder_allowed, matches, valid};

#[test]
fn an_empty_setting_takes_every_folder() {
    assert!(folder_allowed("", ""));
    assert!(folder_allowed("", "Rock/Album"));
}

#[test]
fn the_root_folder_reads_as_a_dot() {
    assert!(folder_allowed(".", ""));
    assert!(!folder_allowed(".", "Playlists"));
    assert!(folder_allowed("*", ""));
}

#[test]
fn a_star_stays_inside_one_folder_and_two_stars_cross_folders() {
    assert!(matches("Playlists/*", "Playlists/Mixes"));
    assert!(!matches("Playlists/*", "Playlists/Mixes/Old"));
    assert!(matches("Playlists/**", "Playlists/Mixes/Old"));
    assert!(matches("Playlists/**", "Playlists"));
    assert!(matches("**/Mixes", "a/b/c/Mixes"));
    assert!(matches("**", "anything/at/all"));
}

#[test]
fn several_patterns_split_on_the_list_separator() {
    let setting = format!("Playlists{}Other/**", super::LIST_SEPARATOR);
    assert!(folder_allowed(&setting, "Playlists"));
    assert!(folder_allowed(&setting, "Other/Deep/Down"));
    assert!(!folder_allowed(&setting, "Rock"));
}

#[test]
fn classes_alternatives_and_single_characters_match() {
    assert!(matches("Mix[0-9]", "Mix7"));
    assert!(!matches("Mix[!0-9]", "Mix7"));
    assert!(matches("{Lists,Playlists}/*", "Lists/Car"));
    assert!(matches("{Lists,Playlists}/*", "Playlists/Car"));
    assert!(!matches("{Lists,Playlists}/*", "Albums/Car"));
    assert!(matches("Car?", "Car1"));
    assert!(!matches("Car?", "Car12"));
}

#[test]
fn a_broken_pattern_is_not_valid() {
    assert!(valid("Playlists/**"));
    assert!(!valid("Playlists/[abc"));
    assert!(!valid("{a,b"));
}
