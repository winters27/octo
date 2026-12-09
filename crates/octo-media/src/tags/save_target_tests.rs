//! Handle-only saves, the FLAC head reads, ID3v1 as found, BPM and ARTISTS field fixes.

use std::io::{Cursor, Read, Seek, SeekFrom, Write};

use super::committer::{FixtureCommitter, TagCommitter};
use super::save_target::{Length, SaveTarget, Truncate};
use super::tag_file::TagFile;
use super::tag_writer_extras::{self as extras, TagFields};
use super::test_support::{flac, mp3, write};

/// A buffer that counts the bytes read through it.
struct Counting {
    inner: Cursor<Vec<u8>>,
    read: u64,
}

impl Read for Counting {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read += n as u64;
        Ok(n)
    }
}
impl Write for Counting {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.inner.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl Seek for Counting {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(pos)
    }
}
impl Truncate for Counting {
    fn truncate(&mut self, new_len: u64) -> std::io::Result<()> {
        self.inner.get_mut().truncate(new_len as usize);
        Ok(())
    }
}
impl Length for Counting {
    fn len(&self) -> std::io::Result<u64> {
        Ok(self.inner.get_ref().len() as u64)
    }
}
impl SaveTarget for Counting {}

/// A FLAC with a 4 KiB padding block and `audio` bytes standing in for frames.
fn flac_with_audio(audio: usize) -> Vec<u8> {
    let mut bytes = flac();
    bytes[4] &= 0x7f;
    bytes.push(0x81);
    bytes.extend_from_slice(&(4096u32).to_be_bytes()[1..]);
    bytes.resize(bytes.len() + 4096, 0);
    bytes.resize(bytes.len() + audio, 0x55);
    bytes
}

#[test]
fn handle_only_saves_write_the_same_bytes_as_a_fixture_save() {
    let dir = tempfile::tempdir().expect("dir");
    let path = write(dir.path(), "a.flac", &flac_with_audio(70_000));
    let mut on_disk = TagFile::open(&path).expect("open");
    on_disk.set_title(Some("Handle"));
    on_disk.save_fixture().expect("fixture save");

    let mut memory = Cursor::new(flac_with_audio(70_000));
    let mut tags = TagFile::open_handle(&path, &mut memory).expect("open memory");
    tags.set_title(Some("Handle"));
    tags.save_to_handle(&mut memory).expect("memory save");

    assert_eq!(memory.into_inner(), std::fs::read(&path).expect("read"));
}

#[test]
fn flac_padding_pass_reads_the_metadata_never_the_audio() {
    let audio = 4 * 1024 * 1024;
    let mut target = Counting {
        inner: Cursor::new(flac_with_audio(audio)),
        read: 0,
    };
    let mut tags = TagFile::open_handle("a.flac", &mut target).expect("open");
    target.read = 0;
    tags.set_title(Some("Small"));
    tags.save_to_handle(&mut target).expect("save");
    // Reverting to the whole-file read reads the audio twice: over 8 MiB.
    assert!(target.read < 256 * 1024, "read {} bytes", target.read);
    assert_eq!(
        target.inner.get_ref().len(),
        flac_with_audio(audio).len(),
        "padding absorbed the edit"
    );
}

#[test]
fn flac_edit_past_the_padding_keeps_the_audio_byte_for_byte() {
    let audio = 4 * 1024 * 1024;
    let original = flac_with_audio(audio);
    let mut target = Counting {
        inner: Cursor::new(original.clone()),
        read: 0,
    };
    let mut tags = TagFile::open_handle("a.flac", &mut target).expect("open");
    target.read = 0;
    let long = "x".repeat(8 * 1024);
    tags.set_title(Some(&long));
    tags.save_to_handle(&mut target).expect("save");
    // The audio moves once, for the one splice.
    assert!(
        target.read < audio as u64 + 256 * 1024,
        "read {} bytes",
        target.read
    );
    let after = target.inner.into_inner();
    assert_eq!(
        flac_audio_start(&original) + audio,
        original.len(),
        "the seed's audio follows its last block"
    );
    let audio_start = flac_audio_start(&after);
    assert!(audio_start > flac_audio_start(&original), "the metadata grew");
    assert_eq!(
        after.len(),
        audio_start + audio,
        "the audio starts right after the last metadata block"
    );
    assert_eq!(
        &after[audio_start..],
        &original[original.len() - audio..],
        "the audio is byte for byte the same"
    );
    let mut reader = Cursor::new(after);
    let reread = TagFile::open_handle("a.flac", &mut reader).expect("reopen");
    assert_eq!(reread.title().as_deref(), Some(long.as_str()));
}

fn flac_audio_start(bytes: &[u8]) -> usize {
    assert_eq!(&bytes[..4], b"fLaC", "the stream marker comes first");
    let mut position = 4;
    loop {
        let header = &bytes[position..position + 4];
        let size = usize::from(header[1]) << 16 | usize::from(header[2]) << 8 | usize::from(header[3]);
        position += 4 + size;
        if header[0] & 0x80 != 0 {
            return position;
        }
    }
}

/// A target whose writes stop partway, as a crash would leave it.
struct StopsAfter {
    inner: Cursor<Vec<u8>>,
    left: usize,
}

impl Read for StopsAfter {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.inner.read(buf)
    }
}
impl Write for StopsAfter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.left == 0 {
            return Err(std::io::Error::other("stopped"));
        }
        let n = buf.len().min(self.left);
        self.left -= n;
        self.inner.write(&buf[..n])
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl Seek for StopsAfter {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(pos)
    }
}
impl Truncate for StopsAfter {
    fn truncate(&mut self, new_len: u64) -> std::io::Result<()> {
        self.inner.get_mut().truncate(new_len as usize);
        Ok(())
    }
}
impl Length for StopsAfter {
    fn len(&self) -> std::io::Result<u64> {
        Ok(self.inner.get_ref().len() as u64)
    }
}
impl SaveTarget for StopsAfter {}

#[test]
fn a_flac_save_that_stops_partway_reports_it() {
    let audio = 256 * 1024;
    for left in [0, 1, 4096, 128 * 1024] {
        let mut target = StopsAfter {
            inner: Cursor::new(flac_with_audio(audio)),
            left: usize::MAX,
        };
        let mut tags = TagFile::open_handle("a.flac", &mut target).expect("open");
        tags.set_title(Some(&"x".repeat(8 * 1024)));
        target.left = left;
        assert!(
            tags.save_to_handle(&mut target).is_err(),
            "a save stopped after {left} bytes says so"
        );
    }
}

#[test]
fn id3v1_is_kept_as_found_on_edits() {
    let dir = tempfile::tempdir().expect("dir");
    let path = write(dir.path(), "a.mp3", &mp3());
    let before = std::fs::metadata(&path).expect("stat").len();
    FixtureCommitter
        .commit(&path, &mut |file| {
            file.set_title(Some("No v1"));
            Ok(())
        })
        .expect("commit");
    let bytes = std::fs::read(&path).expect("read");
    assert_ne!(
        &bytes[bytes.len() - 128..bytes.len() - 125],
        b"TAG",
        "no ID3v1 was added"
    );
    // The ID3v2 tag at the front grows the file; the end is still the last audio frame.
    assert!(bytes.len() as u64 > before);
    assert_eq!(
        &bytes[bytes.len() - 417..bytes.len() - 413],
        &[0xFF, 0xFB, 0x90, 0x64]
    );
}

#[test]
fn id3v1_present_stays_present() {
    let dir = tempfile::tempdir().expect("dir");
    let mut bytes = mp3();
    let mut v1 = [0u8; 128];
    v1[..3].copy_from_slice(b"TAG");
    v1[3..8].copy_from_slice(b"Title");
    v1[127] = 255;
    bytes.extend_from_slice(&v1);
    let path = write(dir.path(), "b.mp3", &bytes);
    FixtureCommitter
        .commit(&path, &mut |file| {
            file.set_title(Some("Kept"));
            Ok(())
        })
        .expect("commit");
    let after = std::fs::read(&path).expect("read");
    assert_eq!(&after[after.len() - 128..after.len() - 125], b"TAG");
}

#[test]
fn vorbis_bpm_writes_bpm_and_removes_tempo() {
    let dir = tempfile::tempdir().expect("dir");
    let path = write(dir.path(), "a.flac", &flac_with_audio(1000));
    let mut file = TagFile::open(&path).expect("open");
    file.xiph.as_mut().expect("xiph").set_field("TEMPO", &["120"]);
    file.save_fixture().expect("save");
    let mut file = TagFile::open(&path).expect("reopen");
    assert_eq!(file.bpm(), 120);
    file.set_bpm(128);
    file.save_fixture().expect("save");
    let file = TagFile::open(&path).expect("reopen");
    let xiph = file.xiph.as_ref().expect("xiph");
    assert_eq!(xiph.first_field("BPM").as_deref(), Some("128"));
    assert_eq!(xiph.first_field("TEMPO"), None, "TEMPO is removed");
}

#[test]
fn id3v23_artist_edits_write_artists_too() {
    let dir = tempfile::tempdir().expect("dir");
    let path = write(dir.path(), "a.mp3", &mp3());
    // An ID3v2.3 tag on disk first: a tag a save creates where there was none is v2.4.
    let mut file = TagFile::open(&path).expect("open");
    file.id3v2.as_mut().expect("id3").version = 3;
    file.set_title(Some("Song"));
    file.save_fixture().expect("save");
    let mut file = TagFile::open(&path).expect("reopen");
    assert_eq!(
        file.id3v2.as_ref().expect("id3").version,
        3,
        "the tag on disk is v2.3"
    );
    let artists = vec!["One".to_string(), "Two".to_string()];
    extras::set_artists_with_multi(&mut file, &artists);
    extras::set_album_artists_with_multi(&mut file, &artists);
    file.save_fixture().expect("save");
    let file = TagFile::open(&path).expect("reopen");
    assert_eq!(extras::read_values(&file, TagFields::ARTISTS), artists);
    assert_eq!(extras::read_values(&file, TagFields::ALBUM_ARTISTS), artists);
}

#[test]
fn open_handle_reads_from_any_seekable_reader() {
    let mut memory = Cursor::new(mp3());
    let file = TagFile::open_handle("x.mp3", &mut memory).expect("open from memory");
    assert!(file.duration().as_millis() > 0);
}
