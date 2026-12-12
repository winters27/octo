use super::{M3u, decode, extension, parse};

fn audio(entry: &str) -> bool {
    matches!(extension(entry).as_deref(), Some("mp3" | "flac" | "m4a"))
}

#[test]
fn extended_lines_are_skipped_and_the_order_and_repeats_are_kept() {
    let text = "#EXTM3U\n#EXTINF:251,Radiohead - Airbag\nRadiohead/01 Airbag.mp3\n\n  b.flac  \r\nRadiohead/01 Airbag.mp3\rcover.jpg\n";
    let read = parse(text, &audio);
    assert_eq!(
        read,
        M3u {
            name: None,
            picture: None,
            entries: vec![
                "Radiohead/01 Airbag.mp3".to_string(),
                "b.flac".to_string(),
                "Radiohead/01 Airbag.mp3".to_string(),
            ],
        }
    );
}

#[test]
fn the_playlist_line_names_it_and_the_picture_line_is_kept() {
    let read = parse(
        "#PLAYLIST:Late Night Drive\n#EXTALBUMARTURL: https://example.com/a.jpg \na.mp3\n",
        &audio,
    );
    assert_eq!(read.name.as_deref(), Some("Late Night Drive"));
    assert_eq!(read.picture.as_deref(), Some("https://example.com/a.jpg"));
    assert_eq!(read.entries, ["a.mp3"]);
}

#[test]
fn file_urls_are_percent_decoded_and_a_malformed_one_is_skipped() {
    let read = parse(
        "file:///music/Sigur%20R%C3%B3s/01%20Svefn.mp3\nfile:///music/bad%zz.mp3\nfile:///music/a+b.mp3\n",
        &audio,
    );
    assert_eq!(read.entries, ["/music/Sigur Rós/01 Svefn.mp3", "/music/a+b.mp3"]);
}

#[test]
fn extensions_compare_without_case() {
    let read = parse("A.MP3\nB.Flac\nC.txt\nnoext\n", &audio);
    assert_eq!(read.entries, ["A.MP3", "B.Flac"]);
}

#[test]
fn byte_order_marks_are_read() {
    assert_eq!(decode(b"\xEF\xBB\xBFa.mp3"), "a.mp3");
    let mut le = vec![0xFF, 0xFE];
    for unit in "ü.mp3".encode_utf16() {
        le.extend_from_slice(&unit.to_le_bytes());
    }
    assert_eq!(decode(&le), "ü.mp3");
    let mut be = vec![0xFE, 0xFF];
    for unit in "ü.mp3".encode_utf16() {
        be.extend_from_slice(&unit.to_be_bytes());
    }
    assert_eq!(decode(&be), "ü.mp3");
    assert_eq!(decode(b"caf\xE9.mp3"), "caf\u{FFFD}.mp3");
}
