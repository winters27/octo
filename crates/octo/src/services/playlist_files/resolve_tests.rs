use super::{Library, absolute, clean, find_library};

#[test]
fn paths_clean_as_go_cleans_them() {
    assert_eq!(clean("/music//a/./b/../c.mp3"), "/music/a/c.mp3");
    assert_eq!(clean("/../a.mp3"), "/a.mp3");
    assert_eq!(clean("a/../../b"), "../b");
    assert_eq!(clean(""), ".");
}

#[test]
fn a_relative_entry_joins_the_playlist_folder() {
    assert_eq!(
        absolute("../Songs/abc.mp3", "/music/Playlists"),
        "/music/Songs/abc.mp3"
    );
    assert_eq!(absolute("/other/x.mp3", "/music/Playlists"), "/other/x.mp3");
}

#[test]
fn the_longest_root_holding_a_path_wins() {
    let libraries = vec![
        Library {
            lib: 1,
            root: "/music".to_string(),
        },
        Library {
            lib: 2,
            root: "/music/classical".to_string(),
        },
    ];
    let (library, rel) = find_library(&libraries, "/music/classical/Bach/1.flac").expect("found");
    assert_eq!((library.lib, rel.as_str()), (2, "Bach/1.flac"));
    let (library, rel) = find_library(&libraries, "/music/Rock/1.flac").expect("found");
    assert_eq!((library.lib, rel.as_str()), (1, "Rock/1.flac"));
    assert!(find_library(&libraries, "/musical/1.flac").is_none());
    assert!(find_library(&libraries, "/elsewhere/1.flac").is_none());
}
