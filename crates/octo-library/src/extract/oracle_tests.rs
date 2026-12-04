use super::oracle::{Oracle, read_fixture};
use super::*;

fn fixture(name: &str) -> TaglibRead {
    read_fixture(name).unwrap_or_else(|| panic!("the oracle opens {name}"))
}

#[test]
fn the_oracle_reads_eg_flac_as_go_taglib_does() {
    let read = fixture("eg.flac");
    assert_eq!(read.format, TaglibFormat::Flac);
    let props = &read.properties;
    assert_eq!(
        (
            props.length_ms,
            props.bitrate,
            props.sample_rate,
            props.channels,
            props.bits_per_sample
        ),
        (1000, 1460, 48_000, 2, 24)
    );
    assert_eq!(props.images, 2);
    assert_eq!(props.codec, "");
}

#[test]
fn the_oracle_gives_go_taglibs_formats_bit_depths_and_codecs() {
    let formats = [
        ("eg.mp3", TaglibFormat::Mpeg),
        ("eg.m4a", TaglibFormat::Mp4),
        ("eg.ogg", TaglibFormat::OggVorbis),
        ("eg.opus", TaglibFormat::OggOpus),
        ("eg.wav", TaglibFormat::Wav),
        ("eg.aiff", TaglibFormat::Aiff),
        ("eg.wma", TaglibFormat::Asf),
        ("eg.mka", TaglibFormat::Matroska),
    ];
    for (name, format) in formats {
        assert_eq!(fixture(name).format, format, "{name}");
    }
    // go-taglib's TestPropertiesBitsPerSample and TestPropertiesCodec.
    let bits = [
        ("eg.wav", 16),
        ("eg.m4a", 16),
        ("eg.mp3", 0),
        ("eg.ogg", 0),
        ("eg.mka", 32),
    ];
    for (name, expected) in bits {
        assert_eq!(fixture(name).properties.bits_per_sample, expected, "{name}");
    }
    let codecs = [
        ("eg.mp3", "MP3"),
        ("eg.m4a", "AAC"),
        ("eg.wma", "WMA2"),
        ("eg.ogg", ""),
        ("eg.wav", ""),
        ("eg.aiff", ""),
        ("eg.mka", "A_VORBIS"),
    ];
    for (name, expected) in codecs {
        assert_eq!(fixture(name).properties.codec, expected, "{name}");
    }
}

#[test]
fn the_fast_read_style_gives_tiny_files_navidromes_lengths() {
    assert_eq!(fixture("eg.ogg").properties.length_ms, 0);
    assert_eq!(fixture("eg.m4a").properties.length_ms, 24);
}

#[test]
fn a_stored_read_keeps_raw_tags_under_their_prefix_and_lyrics_apart() {
    let raw = fixture("eg_lyrics.mp3").into_raw_read();
    assert_eq!(raw.container, Container::Mpeg);
    assert!(raw.lyrics.keys().any(|key| key.starts_with("raw\tUSLT:")));
    assert!(raw.tags.keys().all(|key| !is_lyrics_key(key)));
    assert!(raw.tags.keys().any(|key| key.starts_with(RAW_PREFIX)));
    let (tags, raw_tags) = split_stored(&raw);
    assert!(raw_tags.keys().any(|key| key.starts_with("USLT:")));
    assert!(tags.keys().all(|key| !key.starts_with(RAW_PREFIX)));
    let flac = fixture("eg.flac").into_raw_read();
    assert!(flac.tags.keys().all(|key| !key.starts_with(RAW_PREFIX)));
}

#[test]
fn a_module_with_other_imports_is_refused() {
    // A module whose one import is `x.y`, a function of no arguments.
    let module: [u8; 23] = [
        0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00, 0x01, 0x04, 0x01, 0x60, 0x00, 0x00, 0x02, 0x07, 0x01,
        0x01, b'x', 0x01, b'y', 0x00, 0x00,
    ];
    let error = Oracle::from_bytes(&module).err().expect("refused");
    assert!(error.contains("imports differ"), "{error}");
}

#[test]
fn file_names_pick_taglibs_containers() {
    let cases = [
        ("a/b/Song.FLAC", Container::Flac),
        ("x.m4b", Container::Mp4),
        ("x.opus", Container::Ogg),
        ("x.dff", Container::Other),
        ("x.webm", Container::Matroska),
        ("dotted.folder/no-extension", Container::Other),
        ("noext", Container::Other),
    ];
    for (name, container) in cases {
        assert_eq!(container_for_name(&LibPath::from_text(name)), container, "{name}");
    }
    assert_eq!(extract_version(Container::Dsf), 1);
}
