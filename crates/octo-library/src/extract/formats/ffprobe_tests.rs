use std::io::Cursor;

use super::*;
use crate::extract::formats::RustExtractor;
use crate::read::{ErrorClass, Extractor};

const PROBED: &str = r#"{
  "streams": [
    {"index": 0, "codec_name": "tak", "codec_type": "audio", "sample_rate": "48000", "channels": 2,
     "bits_per_sample": 0, "bits_per_raw_sample": "24", "duration": "12.5", "bit_rate": "900000",
     "disposition": {"attached_pic": 0},
     "tags": {"title": "Stream Title", "ARTIST": "Stream Artist", "comment": "from the stream"}},
    {"index": 1, "codec_name": "mjpeg", "codec_type": "video", "disposition": {"attached_pic": 1}}
  ],
  "format": {"duration": "12.345678", "bit_rate": "1411200",
             "tags": {"Title": "Format Title", "album": "Format Album", "lyrics": "la la\u0000hidden",
                      "with\ttab": "left out", "TRACK": 7}}
}"#;

#[test]
fn ffprobes_json_becomes_a_taglib_shaped_read() {
    let read = probe_read(PROBED.as_bytes()).expect("a read");
    assert_eq!(read.format, TaglibFormat::Unknown);
    let tags: Vec<(&str, Vec<&str>)> = read
        .tags
        .iter()
        .map(|(k, v)| (k.as_str(), v.iter().map(String::as_str).collect()))
        .collect();
    assert_eq!(
        tags,
        [
            ("ALBUM", vec!["Format Album"]),
            ("ARTIST", vec!["Stream Artist"]),
            ("COMMENT", vec!["from the stream"]),
            ("LYRICS", vec!["la la"]),
            ("TITLE", vec!["Format Title"]),
        ]
    );
    assert!(read.raw.is_empty());
    let props = &read.properties;
    assert_eq!(
        (
            props.length_ms,
            props.bitrate,
            props.sample_rate,
            props.channels,
            props.bits_per_sample,
            props.images
        ),
        (12_346, 1411, 48_000, 2, 24, 1)
    );
    assert_eq!(props.codec, "TAK");
    let raw = read.into_raw_read();
    assert!(raw.lyrics.contains_key("LYRICS"));
    assert!(!raw.tags.contains_key("LYRICS"));
}

#[test]
fn a_stream_with_no_container_numbers_gives_its_own() {
    let json = r#"{"streams": [{"codec_type": "audio", "codec_name": "mp3", "duration": 3.5, "bit_rate": 128000,
                   "sample_rate": 44100, "channels": 1, "bits_per_sample": 16}], "format": {}}"#;
    let props = probe_read(json.as_bytes()).expect("a read").properties;
    assert_eq!(
        (
            props.length_ms,
            props.bitrate,
            props.sample_rate,
            props.channels,
            props.bits_per_sample,
            props.images
        ),
        (3_500, 128, 44_100, 1, 16, 0)
    );
}

#[test]
fn output_with_no_audio_stream_or_no_json_is_refused() {
    let picture_only =
        r#"{"streams": [{"codec_type": "video", "disposition": {"attached_pic": 1}}], "format": {}}"#;
    assert!(probe_read(picture_only.as_bytes()).is_err());
    assert!(probe_read(b"").is_err());
    assert!(probe_read(b"not json").is_err());
}

#[test]
fn ffprobe_that_cannot_start_is_transient() {
    let extractor = RustExtractor::new(Some(PathBuf::from("/nonexistent/octo-test/ffprobe")));
    let bytes = b"not something TagLib opens".to_vec();
    let error = extractor
        .extract(
            &mut Cursor::new(bytes.clone()),
            &LibPath::from_text("a.tak"),
            bytes.len() as u64,
            &ParseBudget::new(),
        )
        .expect_err("no ffprobe");
    assert_eq!(error.class, ErrorClass::Transient);
    assert!(
        error.reason.contains("ffprobe could not start"),
        "{}",
        error.reason
    );
}

#[cfg(unix)]
mod process {
    use std::io::{self, Read, Seek, SeekFrom};
    use std::sync::Arc;

    use super::*;
    use crate::read::Container;

    fn extractor(script: &str) -> Arc<RustExtractor> {
        Arc::new(RustExtractor::with_ffprobe(Some(Ffprobe::script(script))))
    }

    /// A file TagLib cannot open: one mebibyte of the same byte, which no reader's header matches.
    fn unknown_file() -> Vec<u8> {
        vec![0x55; 1 << 20]
    }

    /// A handle over bytes that runs an action once, on the read that reaches an offset past
    /// anything TagLib's readers look at, so the action happens while ffprobe is fed.
    struct Trip {
        inner: Cursor<Vec<u8>>,
        action: Option<Box<dyn FnOnce() + Send>>,
    }

    const TRIP_AT: u64 = 512 << 10;

    impl Read for Trip {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let start = self.inner.position();
            let n = self.inner.read(buf)?;
            if start <= TRIP_AT
                && TRIP_AT < start + n as u64
                && let Some(action) = self.action.take()
            {
                action();
            }
            Ok(n)
        }
    }

    impl Seek for Trip {
        fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
            self.inner.seek(to)
        }
    }

    #[test]
    fn ffprobes_answer_is_an_octo_only_read() {
        let extractor = extractor(&format!(
            "cat >/dev/null; printf '%s' '{}'",
            PROBED.replace('\'', "")
        ));
        let bytes = unknown_file();
        let raw = extractor
            .extract(
                &mut Cursor::new(bytes.clone()),
                &LibPath::from_text("Album/01.tak"),
                bytes.len() as u64,
                &ParseBudget::new(),
            )
            .expect("ffprobe reads it");
        assert_eq!(raw.source, ExtractSource::Ffprobe);
        assert_eq!(raw.container, Container::Other);
        assert_eq!(raw.audio.duration_ms, 12_346);
        assert_eq!(raw.audio.codec, "TAK");
        assert!(raw.has_picture);
        assert_eq!(raw.tags["TITLE"], ["Format Title"]);
        assert_eq!(extractor.children.len(), 0);
    }

    #[test]
    fn the_installed_ffprobe_reads_a_file_taglib_cannot_open() {
        // A Sun AU file: one second of 16-bit mono silence at 8 kHz, a type TagLib has no reader for.
        let mut bytes = b".snd".to_vec();
        for field in [24_u32, 16_000, 3, 8_000, 1] {
            bytes.extend_from_slice(&field.to_be_bytes());
        }
        bytes.resize(24 + 16_000, 0);
        let extractor = RustExtractor::new(Some(PathBuf::from("ffprobe")));
        let raw = extractor
            .extract(
                &mut Cursor::new(bytes.clone()),
                &LibPath::from_text("Album/tone.tak"),
                bytes.len() as u64,
                &ParseBudget::new(),
            )
            .expect("ffprobe reads it");
        assert_eq!(raw.source, ExtractSource::Ffprobe);
        assert_eq!(raw.container, Container::Other);
        assert_eq!(
            (
                raw.audio.duration_ms,
                raw.audio.bit_rate,
                raw.audio.sample_rate,
                raw.audio.channels
            ),
            (1_000, 128, 8_000, 1)
        );
        assert_eq!(raw.audio.bit_depth, Some(16));
        assert_eq!(raw.audio.codec, "PCM_S16BE");
        assert!(!raw.has_picture);
    }

    #[test]
    fn ffprobe_failing_on_a_file_is_permanent_with_its_reason() {
        let extractor =
            extractor("cat >/dev/null; echo 'Invalid data found when processing input' >&2; exit 1");
        let bytes = unknown_file();
        let error = extractor
            .extract(
                &mut Cursor::new(bytes.clone()),
                &LibPath::from_text("a.tak"),
                bytes.len() as u64,
                &ParseBudget::new(),
            )
            .expect_err("ffprobe fails");
        assert_eq!(error.class, ErrorClass::Permanent);
        assert!(error.reason.contains("Invalid data found"), "{}", error.reason);
        assert_eq!(extractor.children.len(), 0);
    }

    #[test]
    fn ffprobe_stopping_early_is_not_a_read_error() {
        let extractor = extractor(
            r#"head -c 100 >/dev/null; printf '%s' '{"streams":[{"codec_type":"audio"}],"format":{}}'"#,
        );
        let bytes = unknown_file();
        let raw = extractor
            .extract(
                &mut Cursor::new(bytes.clone()),
                &LibPath::from_text("a.tak"),
                bytes.len() as u64,
                &ParseBudget::new(),
            )
            .expect("ffprobe read what it needed");
        assert_eq!(raw.source, ExtractSource::Ffprobe);
    }

    #[test]
    fn a_deadline_kills_an_ffprobe_that_never_ends() {
        let extractor = extractor("cat >/dev/null; exec sleep 100000");
        let budget = ParseBudget::new();
        let expire = budget.clone();
        let bytes = unknown_file();
        let len = bytes.len() as u64;
        let mut file = Trip {
            inner: Cursor::new(bytes),
            action: Some(Box::new(move || expire.expire())),
        };
        let error = extractor
            .extract(&mut file, &LibPath::from_text("a.tak"), len, &budget)
            .expect_err("killed");
        assert!(error.parse_deadline);
        assert_eq!(extractor.children.len(), 0);
    }

    #[test]
    fn a_shutdown_kills_ffprobe_and_refuses_later_reads() {
        let extractor = extractor("cat >/dev/null; exec sleep 100000");
        let stopping = Arc::clone(&extractor);
        let bytes = unknown_file();
        let len = bytes.len() as u64;
        let mut file = Trip {
            inner: Cursor::new(bytes.clone()),
            action: Some(Box::new(move || stopping.shutdown())),
        };
        let path = LibPath::from_text("a.tak");
        let error = extractor
            .extract(&mut file, &path, len, &ParseBudget::new())
            .expect_err("killed");
        assert_eq!(error.class, ErrorClass::Transient);
        assert!(!error.parse_deadline);
        assert_eq!(extractor.children.len(), 0);
        let later = extractor
            .extract(&mut Cursor::new(bytes), &path, len, &ParseBudget::new())
            .expect_err("refused");
        assert_eq!(later.class, ErrorClass::Transient);
    }
}
