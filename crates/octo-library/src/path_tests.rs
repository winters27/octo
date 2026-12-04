use super::*;

#[test]
fn joins_parents_and_prefixes_work_on_names_not_bytes() {
    let album = LibPath::from_text("Artist/Album");
    let song = album.join(&LibPath::from_text("01.flac"));
    assert_eq!(song, LibPath::from_text("Artist/Album/01.flac"));
    assert_eq!(song.parent(), Some(album.clone()));
    assert_eq!(LibPath::from_text("one").parent(), Some(LibPath::root()));
    assert_eq!(LibPath::root().parent(), None);
    assert_eq!(LibPath::root().join(&album), album);
    assert!(song.starts_with(&album));
    assert!(song.starts_with(&LibPath::root()));
    assert!(!LibPath::from_text("Artist/Album2/x").starts_with(&album));
    assert_eq!(song.strip_prefix(&album), Some(LibPath::from_text("01.flac")));
    assert_eq!(album.strip_prefix(&album), Some(LibPath::root()));
    assert_eq!(LibPath::from_text("Artist/Album2").strip_prefix(&album), None);
    assert_eq!(song.file_name(), b"01.flac");
    assert_eq!(
        song.components().collect::<Vec<_>>(),
        vec![&b"Artist"[..], &b"Album"[..], &b"01.flac"[..]]
    );
}

#[test]
fn base_names_and_extensions_follow_go() {
    let cases: [(&str, &[u8], &[u8]); 7] = [
        ("a/b.tar.gz", b"b.tar", b".gz"),
        ("a/song", b"song", b""),
        (".hidden", b"", b".hidden"),
        ("x/...And Justice for All", b"..", b".And Justice for All"),
        ("dir/", b"dir", b""),
        ("", b"", b"."),
        ("Album/01. Intro.mp3", b"01. Intro", b".mp3"),
    ];
    for (path, base_name, ext) in cases {
        let path = LibPath::from_text(path);
        assert_eq!(path.go_base_name(), base_name, "{path:?}");
        assert_eq!(path.go_ext(), ext, "{path:?}");
    }
}

#[test]
fn paths_that_are_not_utf8_keep_their_bytes_when_stored() {
    let odd = LibPath::from_bytes(vec![b'f', 0xff, b'/', b'x']);
    let text = serde_json::to_string(&odd).expect("serializes");
    assert_eq!(text, r#"{"bytes":"Zv8veA=="}"#);
    let back: LibPath = serde_json::from_str(&text).expect("reads");
    assert_eq!(back, odd);
    let plain = LibPath::from_text("Beyoncé/Halo.flac");
    let text = serde_json::to_string(&plain).expect("serializes");
    assert_eq!(text, r#""Beyoncé/Halo.flac""#);
    assert_eq!(serde_json::from_str::<LibPath>(&text).expect("reads"), plain);
}
