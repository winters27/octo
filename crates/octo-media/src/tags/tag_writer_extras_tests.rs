//! Every new field lands in the exact frame Picard writes and the library server reads, on an
//! MP3 and on a FLAC: the raw frames are read back, not TagLib's properties, since four of
//! TagLib's own names differ from Picard's. A new ID3 tag is version 4 so the original date has
//! its own frame; a tag a file arrived with keeps its version.

use std::path::{Path, PathBuf};

use super::id3::Id3Tag;
use super::tag_file::TagFile;
use super::tag_writer_extras::{self as extras, TagFields};
use super::test_support::{flac, mp3, write};

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| value.to_string()).collect()
}

fn new_mp3(dir: &Path) -> PathBuf {
    write(dir, "song.mp3", &mp3())
}

fn new_flac(dir: &Path) -> PathBuf {
    write(dir, "song.flac", &flac())
}

fn open(path: &Path) -> TagFile {
    TagFile::open(path).expect("the file opens")
}

fn write_the_set(path: &Path) {
    let mut file = open(path);
    file.set_title(Some("Teardrop"));
    extras::set_text(&mut file, TagFields::ISRC, Some("GBAAA9800001"));
    extras::set_text(&mut file, TagFields::LABEL, Some("Virgin"));
    extras::set_text(&mut file, TagFields::CATALOG_NUMBER, Some("CDV 2851"));
    extras::set_text(&mut file, TagFields::BARCODE, Some("724384559922"));
    extras::set_multi(&mut file, TagFields::RELEASE_TYPE, &strings(&["album"]));
    extras::set_text(&mut file, TagFields::RELEASE_STATUS, Some("official"));
    extras::set_text(&mut file, TagFields::RELEASE_COUNTRY, Some("GB"));
    extras::set_original_date(&mut file, Some("1998-04-20"));
    extras::set_release_track_id(&mut file, Some("t-mezz-3"));
    extras::set_multi(&mut file, TagFields::ALBUM_ARTIST_ID, &strings(&["a-ma"]));
    extras::set_multi(&mut file, TagFields::ARTIST_ID, &strings(&["a-ma", "a-ef"]));
    extras::set_text(&mut file, TagFields::FINGERPRINT_ID, Some("acoustid-1"));
    extras::set_replay_gain(&mut file, Some(-6.52), Some(0.891251), None, None);
    file.save_fixture().expect("saved");
}

fn txxx(id3: &Id3Tag, description: &str) -> Option<String> {
    id3.user_text(description, true)
        .and_then(|values| values.into_iter().next())
}

fn text(id3: &Id3Tag, frame: &str) -> Option<String> {
    id3.text_values(frame).into_iter().next()
}

#[test]
fn mp3_every_field_lands_in_picards_frame_and_the_new_tag_is_version4() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = new_mp3(dir.path());
    write_the_set(&path);

    let file = open(&path);
    let id3 = file.id3v2.as_ref().expect("an ID3v2 tag");
    assert_eq!(id3.version, 4);
    assert_eq!(text(id3, "TSRC").as_deref(), Some("GBAAA9800001"));
    assert_eq!(text(id3, "TPUB").as_deref(), Some("Virgin"));
    assert_eq!(txxx(id3, "CATALOGNUMBER").as_deref(), Some("CDV 2851"));
    assert_eq!(txxx(id3, "BARCODE").as_deref(), Some("724384559922"));
    assert_eq!(txxx(id3, "MusicBrainz Album Type").as_deref(), Some("album"));
    assert_eq!(txxx(id3, "MusicBrainz Album Status").as_deref(), Some("official"));
    assert_eq!(
        txxx(id3, "MusicBrainz Album Release Country").as_deref(),
        Some("GB")
    );
    assert_eq!(text(id3, "TDOR").as_deref(), Some("1998-04-20"));
    assert_eq!(
        txxx(id3, "MusicBrainz Release Track Id").as_deref(),
        Some("t-mezz-3")
    );
    assert_eq!(txxx(id3, "MusicBrainz Album Artist Id").as_deref(), Some("a-ma"));
    assert_eq!(
        id3.user_text("MusicBrainz Artist Id", true),
        Some(strings(&["a-ma", "a-ef"]))
    );
    assert_eq!(txxx(id3, "Acoustid Id").as_deref(), Some("acoustid-1"));
    assert_eq!(txxx(id3, "REPLAYGAIN_TRACK_GAIN").as_deref(), Some("-6.52 dB"));
    assert_eq!(txxx(id3, "REPLAYGAIN_TRACK_PEAK").as_deref(), Some("0.891251"));
    assert_eq!(txxx(id3, "REPLAYGAIN_ALBUM_GAIN"), None);
    // TagLib's own readers agree on the fields it names the same way.
    assert_eq!(file.isrc().as_deref(), Some("GBAAA9800001"));
    assert_eq!(file.publisher().as_deref(), Some("Virgin"));
}

#[test]
fn flac_every_field_lands_in_picards_vorbis_name() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = new_flac(dir.path());
    write_the_set(&path);

    let file = open(&path);
    let xiph = file.xiph.as_ref().expect("a Vorbis comment");
    let first = |key: &str| xiph.first_field(key);
    assert_eq!(first("ISRC").as_deref(), Some("GBAAA9800001"));
    assert_eq!(first("LABEL").as_deref(), Some("Virgin"));
    assert_eq!(first("CATALOGNUMBER").as_deref(), Some("CDV 2851"));
    assert_eq!(first("BARCODE").as_deref(), Some("724384559922"));
    assert_eq!(first("RELEASETYPE").as_deref(), Some("album"));
    assert_eq!(first("RELEASESTATUS").as_deref(), Some("official"));
    assert_eq!(first("RELEASECOUNTRY").as_deref(), Some("GB"));
    assert_eq!(first("ORIGINALDATE").as_deref(), Some("1998-04-20"));
    assert_eq!(first("ORIGINALYEAR").as_deref(), Some("1998"));
    assert_eq!(first("MUSICBRAINZ_RELEASETRACKID").as_deref(), Some("t-mezz-3"));
    assert_eq!(first("MUSICBRAINZ_ALBUMARTISTID").as_deref(), Some("a-ma"));
    assert_eq!(xiph.field("MUSICBRAINZ_ARTISTID"), strings(&["a-ma", "a-ef"]));
    assert_eq!(first("ACOUSTID_ID").as_deref(), Some("acoustid-1"));
    assert_eq!(first("REPLAYGAIN_TRACK_GAIN").as_deref(), Some("-6.52 dB"));
    assert_eq!(first("REPLAYGAIN_TRACK_PEAK").as_deref(), Some("0.891251"));
    // Not TagLib's own spellings, which Picard does not read.
    assert_eq!(first("ORGANIZATION"), None);
    assert_eq!(first("MUSICBRAINZ_ALBUMTYPE"), None);
}

/// A peer's version 3 tag stays version 3 and gets the original year in TORY.
#[test]
fn mp3_existing_version3_tag_keeps_its_version_and_gets_tory() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = new_mp3(dir.path());
    {
        let mut file = open(&path);
        file.id3v2.as_mut().expect("an MP3 has an ID3v2 tag").version = 3;
        file.set_title(Some("From a peer"));
        file.save_fixture().expect("saved");
    }
    {
        let mut file = open(&path);
        extras::set_original_date(&mut file, Some("1998-04-20"));
        extras::set_text(&mut file, TagFields::LABEL, Some("Virgin"));
        file.save_fixture().expect("saved");
    }

    let reopened = open(&path);
    let tag = reopened.id3v2.as_ref().expect("an ID3v2 tag");
    assert_eq!(tag.version, 3);
    // TagLib reads a version 3 TORY back under its version 4 id, so the frame on disk is what
    // proves the version 3 spelling: the bytes carry TORY, not TDOR.
    assert_eq!(text(tag, "TDOR").as_deref(), Some("1998"));
    assert_eq!(text(tag, "TPUB").as_deref(), Some("Virgin"));
    let bytes = std::fs::read(&path).expect("read");
    let head = String::from_utf8_lossy(&bytes[..2048.min(bytes.len())]).into_owned();
    assert!(head.contains("TORY"));
    assert!(!head.contains("TDOR"));
}

#[test]
fn set_text_empty_value_writes_nothing() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = new_flac(dir.path());
    {
        let mut file = open(&path);
        extras::set_text(&mut file, TagFields::LABEL, Some("Peer's Label"));
        file.save_fixture().expect("saved");
    }
    {
        let mut file = open(&path);
        extras::set_text(&mut file, TagFields::LABEL, Some(""));
        extras::set_text(&mut file, TagFields::BARCODE, None);
        extras::set_replay_gain(&mut file, None, None, None, None);
        file.save_fixture().expect("saved");
    }
    let reopened = open(&path);
    assert_eq!(
        extras::read_text(&reopened, TagFields::LABEL).as_deref(),
        Some("Peer's Label")
    );
    assert_eq!(extras::read_text(&reopened, TagFields::BARCODE), None);
    assert_eq!(extras::read_text(&reopened, TagFields::TRACK_GAIN), None);
}

#[test]
fn gain_text_always_signed_two_decimals_and_a_dot() {
    for (gain, expected) in [(-6.52, "-6.52 dB"), (3.1, "+3.10 dB"), (0.0, "+0.00 dB")] {
        assert_eq!(extras::gain_text(gain), expected, "gain {gain}");
    }
}

#[test]
fn peak_text_six_decimals() {
    assert_eq!(extras::peak_text(0.966051), "0.966051");
}

#[test]
fn read_facts_round_trips_what_was_written() {
    for format in ["mp3", "flac"] {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = if format == "mp3" {
            new_mp3(dir.path())
        } else {
            new_flac(dir.path())
        };
        {
            let mut file = open(&path);
            file.set_title(Some("Teardrop"));
            file.set_performers(&strings(&["Massive Attack"]));
            file.set_album(Some("Mezzanine"));
            file.set_album_artists(&strings(&["Massive Attack"]));
            file.set_year(1998);
            file.set_track(3);
            file.set_disc(1);
            file.set_music_brainz_release_id(Some("r-mezz"));
            extras::set_text(&mut file, TagFields::ISRC, Some("GBAAA9800001"));
            extras::set_text(&mut file, TagFields::LABEL, Some("Virgin"));
            extras::set_text(&mut file, TagFields::CATALOG_NUMBER, Some("CDV 2851"));
            extras::set_text(&mut file, TagFields::BARCODE, Some("724384559922"));
            extras::set_recording_id(&mut file, "rec-teardrop");
            extras::set_compilation(&mut file, true);
            file.save_fixture().expect("saved");
        }

        let facts = extras::read_facts(path.to_str().expect("a UTF-8 path"), true);

        assert!(facts.tags_are_evidence, "{format}");
        assert_eq!(facts.extension, format!(".{format}"));
        assert_eq!(facts.title.as_deref(), Some("Teardrop"), "{format}");
        assert_eq!(facts.artist.as_deref(), Some("Massive Attack"), "{format}");
        assert_eq!(facts.album.as_deref(), Some("Mezzanine"), "{format}");
        assert_eq!(facts.album_artist.as_deref(), Some("Massive Attack"), "{format}");
        assert_eq!(facts.year, Some(1998), "{format}");
        assert_eq!(facts.track, Some(3), "{format}");
        assert_eq!(facts.disc, Some(1), "{format}");
        assert_eq!(facts.isrcs, strings(&["GBAAA9800001"]), "{format}");
        assert_eq!(facts.barcode.as_deref(), Some("724384559922"), "{format}");
        assert_eq!(facts.catalog_number.as_deref(), Some("CDV 2851"), "{format}");
        assert_eq!(facts.label.as_deref(), Some("Virgin"), "{format}");
        assert_eq!(facts.recording_id.as_deref(), Some("rec-teardrop"), "{format}");
        assert_eq!(facts.release_id.as_deref(), Some("r-mezz"), "{format}");
        assert!(facts.is_compilation, "{format}");
        assert_eq!(facts.sample_rate, 44100, "{format}");
    }
}

/// An uploader's name is not a credit: a staged upload gives only its length and format.
#[test]
fn read_facts_tags_not_evidence_reads_only_length_and_format() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = new_mp3(dir.path());
    {
        let mut file = open(&path);
        file.set_title(Some("Some Channel - Song"));
        file.set_album(Some("Some Channel"));
        file.save_fixture().expect("saved");
    }

    let facts = extras::read_facts(path.to_str().expect("a UTF-8 path"), false);

    assert!(!facts.tags_are_evidence);
    assert_eq!(facts.title, None);
    assert_eq!(facts.album, None);
    assert_eq!(facts.extension, ".mp3");
}

#[test]
fn read_facts_unreadable_file_is_unknown_not_a_throw() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = write(dir.path(), "garbage.flac", &[1, 2, 3]);
    let facts = extras::read_facts(path.to_str().expect("a UTF-8 path"), true);
    assert_eq!(facts.duration_seconds, 0);
    assert!(!facts.tags_are_evidence);
}

/// `TagWriterExtras` is the release identifier's `FileFactsReader`.
#[test]
fn the_facts_reader_is_read_facts() {
    use octo_core::tagging::FileFactsReader;
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = new_flac(dir.path());
    let facts = extras::TagWriterExtras.read_facts(path.to_str().expect("a UTF-8 path"), false);
    // The fixture has no audio after its STREAMINFO, so it has no length, as TagLib# read it.
    assert_eq!(
        (
            facts.duration_seconds,
            facts.sample_rate,
            facts.extension.as_str()
        ),
        (0, 44100, ".flac")
    );
}

/// A FLAC has its STREAMINFO length only when audio follows the metadata. TagLib#'s
/// `StreamHeader.Duration` is zero for an empty stream, which the download tagging tests'
/// fixture is, and lofty would otherwise read the two seconds STREAMINFO claims.
#[test]
fn a_flac_has_a_length_only_when_it_has_audio() {
    crate::audio::test_support::require_ffmpeg!();
    let dir = tempfile::tempdir().expect("a temp dir");
    crate::audio::test_support::run_ffmpeg(
        dir.path(),
        "-f lavfi -i sine=frequency=440:duration=2 -c:a flac tone.flac",
    );
    assert_eq!(open(&dir.path().join("tone.flac")).duration_seconds(), 2);
    assert_eq!(open(&new_flac(dir.path())).duration_seconds(), 0);
}

// ---- The recording id and the artists ---------------------------------------------------------

/// TagLib# after 2.3.0 writes Tag.MusicBrainzTrackId as the release TRACK id on ID3. Writing the
/// UFID frame directly keeps the recording id where Navidrome reads it whatever the package.
#[test]
fn set_recording_id_mp3_writes_the_music_brainz_org_ufid() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = new_mp3(dir.path());
    let mut file = open(&path);
    extras::set_recording_id(&mut file, "rec-1");
    file.save_fixture().expect("saved");

    let mut read = open(&path);
    let id3 = read.id3v2.as_ref().expect("an ID3v2 tag");
    assert_eq!(id3.ufid("http://musicbrainz.org"), Some(&b"rec-1"[..]));
    assert_eq!(extras::read_recording_id(&mut read).as_deref(), Some("rec-1"));
}

#[test]
fn set_recording_id_flac_writes_musicbrainz_trackid() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = new_flac(dir.path());
    let mut file = open(&path);
    extras::set_recording_id(&mut file, "rec-1");
    file.save_fixture().expect("saved");

    let read = open(&path);
    let xiph = read.xiph.as_ref().expect("a Vorbis comment");
    assert_eq!(xiph.first_field("MUSICBRAINZ_TRACKID").as_deref(), Some("rec-1"));
}

#[test]
fn set_multi_value_writes_one_value_per_artist() {
    for name in ["t.mp3", "t.flac"] {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = if name.ends_with(".mp3") {
            write(dir.path(), name, &mp3())
        } else {
            write(dir.path(), name, &flac())
        };
        let mut file = open(&path);
        extras::set_multi_value(&mut file, "ARTISTS", &strings(&["Bizarrap", "Rauw Alejandro"]));
        file.save_fixture().expect("saved");

        let read = open(&path);
        let values = if name.ends_with(".mp3") {
            read.id3v2
                .as_ref()
                .and_then(|id3| id3.user_text("ARTISTS", false))
                .expect("a user text frame")
        } else {
            read.xiph.as_ref().expect("a Vorbis comment").field("ARTISTS")
        };
        assert_eq!(values, strings(&["Bizarrap", "Rauw Alejandro"]), "{name}");
    }
}

// ---- Clearing a field takes it off the file -------------------------------------------------

/// Clearing an ISRC, and undoing an ISRC retag, takes the code off the file: `set_or_clear_text`
/// takes it off under every container's name for it, and an empty value given to `set_text` still
/// leaves a peer's value alone.
#[test]
fn clearing_an_isrc_takes_it_off_the_file() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let mut paths = vec![new_mp3(dir.path()), new_flac(dir.path())];
    if crate::audio::test_support::tools_ready(&["ffmpeg"]) {
        crate::audio::test_support::run_ffmpeg(
            dir.path(),
            "-f lavfi -i sine=frequency=440:duration=1 -c:a aac -b:a 128k song.m4a",
        );
        paths.push(dir.path().join("song.m4a"));
    }
    for path in paths {
        {
            let mut file = open(&path);
            extras::set_text(&mut file, TagFields::ISRC, Some("GBAAA9800001"));
            file.save_fixture().expect("saved");
        }
        {
            let mut file = open(&path);
            extras::set_text(&mut file, TagFields::ISRC, None);
            extras::set_text(&mut file, TagFields::ISRC, Some("  "));
            file.save_fixture().expect("saved");
        }
        assert_eq!(
            extras::read_text(&open(&path), TagFields::ISRC).as_deref(),
            Some("GBAAA9800001"),
            "set_text never clears: {path:?}"
        );
        {
            let mut file = open(&path);
            extras::set_or_clear_text(&mut file, TagFields::ISRC, Some(" GBAAA9800002 "));
            file.save_fixture().expect("saved");
        }
        assert_eq!(
            extras::read_text(&open(&path), TagFields::ISRC).as_deref(),
            Some("GBAAA9800002"),
            "{path:?}"
        );
        {
            let mut file = open(&path);
            extras::set_or_clear_text(&mut file, TagFields::ISRC, Some(""));
            file.save_fixture().expect("saved");
        }
        let file = open(&path);
        assert_eq!(extras::read_text(&file, TagFields::ISRC), None, "{path:?}");
        assert_eq!(file.isrc(), None, "{path:?}");
        if let Some(id3) = &file.id3v2 {
            assert!(!id3.has_frames("TSRC"), "{path:?}");
        }
    }
}

/// A TXXX field is cleared whatever case it was written in, and the other fields stay.
#[test]
fn clearing_a_txxx_field_leaves_the_rest() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = new_mp3(dir.path());
    {
        let mut file = open(&path);
        extras::set_text(&mut file, TagFields::BARCODE, Some("724384559922"));
        extras::set_text(&mut file, TagFields::CATALOG_NUMBER, Some("CDV 2851"));
        extras::id3_for(&mut file)
            .expect("an ID3v2 tag")
            .set_user_text("barcode", &strings(&["0000"]), true);
        file.save_fixture().expect("saved");
    }
    {
        let mut file = open(&path);
        extras::set_or_clear_text(&mut file, TagFields::BARCODE, None);
        file.save_fixture().expect("saved");
    }
    let file = open(&path);
    assert_eq!(extras::read_text(&file, TagFields::BARCODE), None);
    let id3: &Id3Tag = file.id3v2.as_ref().expect("an ID3v2 tag");
    assert_eq!(id3.user_text("barcode", false), None);
    assert_eq!(
        extras::read_text(&file, TagFields::CATALOG_NUMBER).as_deref(),
        Some("CDV 2851")
    );
}

// ---- reading artist fields back --------------------------------------------------------------

#[test]
fn artists_and_artist_ids_read_back_from_mp3_and_flac() {
    let dir = tempfile::tempdir().expect("a temp dir");
    for path in [new_mp3(dir.path()), new_flac(dir.path())] {
        let mut file = open(&path);
        extras::set_multi_value(&mut file, "ARTISTS", &strings(&["Bizarrap", "Rauw Alejandro"]));
        extras::set_multi(
            &mut file,
            TagFields::ARTIST_ID,
            &strings(&["11111111-2222-3333-4444-555555555555/AAAAAAAA-2222-3333-4444-555555555555"]),
        );
        file.save_fixture().expect("saved");

        let file = open(&path);
        assert_eq!(
            extras::read_values(&file, TagFields::ARTISTS),
            ["Bizarrap", "Rauw Alejandro"]
        );
        assert_eq!(
            extras::read_artist_ids(&file),
            [
                "11111111-2222-3333-4444-555555555555",
                "aaaaaaaa-2222-3333-4444-555555555555"
            ]
        );

        let mut file = open(&path);
        extras::set_or_clear_text(&mut file, TagFields::ARTISTS, None);
        file.save_fixture().expect("saved");
        assert!(extras::read_values(&open(&path), TagFields::ARTISTS).is_empty());
    }
}

#[test]
fn an_id3v23_artist_frame_with_a_slash_is_seen() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = new_mp3(dir.path());
    let mut file = open(&path);
    file.set_performers(&strings(&["AC/DC"]));
    file.save_fixture().expect("saved");

    let file = open(&path);
    assert_eq!(file.performers(), ["AC", "DC"]);
    assert!(extras::artist_frame_splits_on_slash(&file));
    let flac = new_flac(dir.path());
    let mut file = open(&flac);
    file.set_performers(&strings(&["AC/DC"]));
    file.save_fixture().expect("saved");
    assert!(!extras::artist_frame_splits_on_slash(&open(&flac)));
}

#[test]
fn sort_names_write_across_id3_xiph_and_mp4() {
    use octo_core::common::CatalogNames;
    use octo_core::models::domain::Song;

    use super::song_tags::{GenreWrite, write_song};
    use super::test_support::fixtures;

    let song = Song {
        title: "稻香".into(),
        artist: "周杰倫".into(),
        album: "魔杰座".into(),
        album_artist: Some("周杰倫".into()),
        catalog_names: Some(Box::new(CatalogNames {
            title: "Rice Field".into(),
            artist: "Jay Chou".into(),
            album: "Capricorn".into(),
            album_artist: "Jay Chou".into(),
            artist_sort: "Chou, Jay".into(),
            album_artist_sort: "Chou, Jay".into(),
        })),
        ..Default::default()
    };

    let dir = tempfile::tempdir().expect("a temp dir");
    for format in ["mp3", "flac", "opus", "m4a"] {
        let src = fixtures().join("input").join(format!("input.{format}"));
        let dst = dir.path().join(format!("own.{format}"));
        std::fs::copy(&src, &dst).expect("copied");
        let mut file = open(&dst);
        write_song(&mut file, &song, &GenreWrite::Keep, false);
        file.save_fixture().expect("saved");

        let reopened = open(&dst);
        match format {
            "mp3" => {
                let id3 = reopened.id3v2.as_ref().expect("id3");
                assert_eq!(text(id3, "TSOT").as_deref(), Some("Rice Field"));
                assert_eq!(text(id3, "TSOA").as_deref(), Some("Capricorn"));
                assert_eq!(text(id3, "TSOP").as_deref(), Some("Chou, Jay"));
                assert_eq!(text(id3, "TSO2").as_deref(), Some("Chou, Jay"));
            }
            "flac" | "opus" => {
                let xiph = reopened.xiph.as_ref().expect("xiph");
                assert_eq!(
                    xiph.first_field("TITLESORT").as_deref(),
                    Some("Rice Field"),
                    "{format}"
                );
                assert_eq!(
                    xiph.first_field("ALBUMSORT").as_deref(),
                    Some("Capricorn"),
                    "{format}"
                );
                assert_eq!(
                    xiph.first_field("ARTISTSORT").as_deref(),
                    Some("Chou, Jay"),
                    "{format}"
                );
                assert_eq!(
                    xiph.first_field("ALBUMARTISTSORT").as_deref(),
                    Some("Chou, Jay"),
                    "{format}"
                );
            }
            "m4a" => {
                let apple = reopened.apple.as_ref().expect("apple");
                assert_eq!(apple.first_text(*b"sonm").as_deref(), Some("Rice Field"));
                assert_eq!(apple.first_text(*b"soal").as_deref(), Some("Capricorn"));
                assert_eq!(apple.first_text(*b"soar").as_deref(), Some("Chou, Jay"));
                assert_eq!(apple.first_text(*b"soaa").as_deref(), Some("Chou, Jay"));
            }
            _ => unreachable!(),
        }
    }
}

#[test]
fn sort_names_upgrade_an_id3v23_mp3_and_stay_readable_by_the_library() {
    use octo_core::common::CatalogNames;
    use octo_core::models::domain::Song;
    use octo_library::LibPath;
    use octo_library::derive::NavidromeDeriver;
    use octo_library::extract::RustExtractor;
    use octo_library::read::{DeriveInput, Deriver, Extractor, ParseBudget};
    use octo_library::rules::{LibraryRules, NavidromeSettings, newest_table};

    use super::song_tags::{GenreWrite, write_song};
    use super::test_support::fixtures;

    let dir = tempfile::tempdir().expect("a temp dir");
    let dst = dir.path().join("arrived_v23.mp3");
    std::fs::copy(fixtures().join("input").join("input.mp3"), &dst).expect("copied");

    {
        let mut seed = open(&dst);
        seed.id3v2.as_mut().expect("id3").version = 3;
        seed.set_title(Some("Rice Field"));
        seed.set_performers(&strings(&["Jay Chou"]));
        seed.save_fixture().expect("saved v2.3");
    }

    let on_disk = open(&dst);
    assert_eq!(on_disk.id3v2.as_ref().expect("id3").version, 3);

    let song = Song {
        title: "稻香".into(),
        artist: "周杰倫".into(),
        album: "魔杰座".into(),
        album_artist: Some("周杰倫".into()),
        catalog_names: Some(Box::new(CatalogNames {
            title: "Rice Field".into(),
            artist: "Jay Chou".into(),
            album: "Capricorn".into(),
            album_artist: "Jay Chou".into(),
            artist_sort: "Chou, Jay".into(),
            album_artist_sort: "Chou, Jay".into(),
        })),
        ..Default::default()
    };

    let mut writing = open(&dst);
    write_song(&mut writing, &song, &GenreWrite::Keep, false);
    writing.save_fixture().expect("saved with sort names");

    let reopened = open(&dst);
    let id3 = reopened.id3v2.as_ref().expect("id3");
    assert_eq!(id3.version, 4);
    assert_eq!(text(id3, "TSOT").as_deref(), Some("Rice Field"));
    assert_eq!(text(id3, "TSOA").as_deref(), Some("Capricorn"));
    assert_eq!(text(id3, "TSOP").as_deref(), Some("Chou, Jay"));
    assert_eq!(text(id3, "TSO2").as_deref(), Some("Chou, Jay"));

    let size = std::fs::metadata(&dst).expect("stat").len();
    let mut handle = std::fs::File::open(&dst).expect("open");
    let lib_path = LibPath::from_text("arrived_v23.mp3");
    let raw = RustExtractor::new(None)
        .extract(&mut handle, &lib_path, size, &ParseBudget::new())
        .expect("extract");
    let facts = NavidromeDeriver::new()
        .derive(
            &DeriveInput {
                raw: &raw,
                navidrome_path: &lib_path,
                navidrome_library_id: 1,
            },
            &NavidromeSettings::default(),
            &LibraryRules::defaults(newest_table()),
        )
        .expect("derive");
    assert_eq!(facts.title, "稻香");
    assert_eq!(facts.artist, "周杰倫");
    assert_eq!(facts.album, "魔杰座");
    assert_eq!(facts.sort_title, "Rice Field");
    assert_eq!(facts.sort_album_name, "Capricorn");
    assert_eq!(facts.sort_artist_name, "Chou, Jay");
    assert_eq!(facts.sort_album_artist_name, "Chou, Jay");
}
