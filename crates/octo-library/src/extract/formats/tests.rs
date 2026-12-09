//! The TagLib port against Navidrome's own reader (`taglib.wasm`): every test file, under its own
//! name and under a name that leaves the type to the content, and the seeded damaged copies of
//! each, read by both and compared whole; then the extractor around the port: large files read in
//! small pieces, deadlines, handle errors, shutdown and the names it refuses.

use std::io::{self, Cursor, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use super::corpus::mutants;
use super::*;
use crate::extract::oracle::{oracle, read_fixture};
use crate::read::{ErrorClass, ExtractSource, PICTURE_EDGE_BYTES};

/// The test file folders under `testdata`, with how many files each holds.
const SETS: [(&str, usize); 4] = [
    ("taglib", 15),
    ("taglib-tests", 115),
    ("formats", 105),
    ("t3", 10),
];

/// Files in the folders that are not test files.
const NOT_TEST_FILES: [&str; 2] = ["NOTICE", "LICENSE-taglib"];

/// The most a read of a large file may pull through its handle.
const SMALL_READ: u64 = 1 << 20;

fn files(set: &str) -> Vec<(String, Vec<u8>)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata").join(set);
    let mut paths: Vec<_> = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("testdata/{set} lists: {e}"))
        .map(|entry| entry.expect("a folder entry").path())
        .filter(|path| path.is_file())
        .collect();
    paths.sort();
    paths
        .into_iter()
        .map(|path| {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .expect("a UTF-8 file name")
                .to_owned();
            let bytes = std::fs::read(&path).expect("the test file reads");
            (name, bytes)
        })
        .filter(|(name, _)| !NOT_TEST_FILES.contains(&name.as_str()))
        .collect()
}

/// `f` with RIFF INFO text read as TagLib reads it, the one place Octo's reader means to differ.
fn with_taglib_info_text<T>(f: impl FnOnce() -> T) -> T {
    super::riff::TAGLIB_INFO_TEXT.with(|flag| flag.set(true));
    let out = f();
    super::riff::TAGLIB_INFO_TEXT.with(|flag| flag.set(false));
    out
}

/// The port's read of bytes under a file name, with no deadline, its INFO text read as TagLib
/// reads it.
fn ours(bytes: &[u8], name: &str) -> Option<TaglibRead> {
    with_taglib_info_text(|| ours_as_octo(bytes, name))
}

/// The port's read of bytes under a file name, with no deadline.
fn ours_as_octo(bytes: &[u8], name: &str) -> Option<TaglibRead> {
    let budget = ParseBudget::new();
    let mut file = Cursor::new(bytes);
    let mut stream = Stream::new(&mut file, bytes.len() as u64, &budget, None);
    read_taglib(&mut stream, name.as_bytes()).expect("a read from memory never stops")
}

/// Navidrome's reader's read of the same bytes under the same name.
fn theirs(bytes: &[u8], name: &str) -> Option<TaglibRead> {
    oracle()
        .read(Box::new(Cursor::new(bytes.to_vec())), bytes.len() as u64, name)
        .expect("the oracle reads without a trap")
}

/// The names a test file is read under: its own; `audio`, which leaves the type to the content;
/// and for an ID3 tag file, the `.mp3` name of an MPEG file holding that tag.
fn names(name: &str) -> Vec<String> {
    let mut names = vec![name.to_owned(), "audio".to_owned()];
    if let Some(stem) = name.strip_suffix(".id3") {
        names.push(format!("{stem}.mp3"));
    }
    names
}

/// The names a damaged copy is read under: the file's own, and `.mp3` for an ID3 tag file.
fn mutant_names(name: &str) -> Vec<String> {
    let mut names = vec![name.to_owned()];
    if let Some(stem) = name.strip_suffix(".id3") {
        names.push(format!("{stem}.mp3"));
    }
    names
}

/// Compares one read; a difference is described in a line.
fn compare(label: &str, bytes: &[u8], name: &str, differences: &mut Vec<String>) {
    let (a, b) = (ours(bytes, name), theirs(bytes, name));
    if a != b {
        let line = format!("{label} as {name}: ours {a:?}, the oracle {b:?}");
        let line: String = line.chars().take(800).collect();
        differences.push(line);
    }
}

fn assert_none(what: &str, compared: usize, differences: &[String]) {
    assert!(
        differences.is_empty(),
        "{what}: {} of {compared} reads differ from the oracle; the first:\n{}",
        differences.len(),
        differences
            .iter()
            .take(20)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[test]
fn every_test_file_reads_as_navidromes_reader_reads_it() {
    let mut differences = Vec::new();
    let mut compared = 0;
    for (set, count) in SETS {
        let files = files(set);
        assert_eq!(files.len(), count, "testdata/{set} holds its test files");
        for (name, bytes) in &files {
            for read_as in names(name) {
                compare(&format!("{set}/{name}"), bytes, &read_as, &mut differences);
                compared += 1;
            }
        }
    }
    assert_none("test files", compared, &differences);
}

fn damaged_copies_read_as_navidromes_reader_reads_them(sets: &[&str]) {
    let mut differences = Vec::new();
    let mut compared = 0;
    for set in sets {
        for (name, bytes) in files(set) {
            let copies = mutants(&name, &bytes);
            assert!(!copies.is_empty(), "{set}/{name} has damaged copies");
            for (label, copy) in copies {
                for read_as in mutant_names(&name) {
                    compare(
                        &format!("{set}/{name}.{label}"),
                        &copy,
                        &read_as,
                        &mut differences,
                    );
                    compared += 1;
                }
            }
        }
    }
    assert_none("damaged copies", compared, &differences);
}

#[test]
fn damaged_copies_of_go_taglibs_files_read_as_navidromes_reader_reads_them() {
    damaged_copies_read_as_navidromes_reader_reads_them(&["taglib"]);
}

#[test]
fn damaged_copies_of_taglibs_test_files_read_as_navidromes_reader_reads_them() {
    damaged_copies_read_as_navidromes_reader_reads_them(&["taglib-tests"]);
}

#[test]
fn damaged_copies_of_the_edge_case_files_read_as_navidromes_reader_reads_them() {
    damaged_copies_read_as_navidromes_reader_reads_them(&["formats", "t3"]);
}

/// A file of `len` bytes, zeros except for the pieces placed in it; it counts the bytes read.
#[derive(Clone)]
struct Sparse {
    pieces: Arc<Vec<(u64, Vec<u8>)>>,
    len: u64,
    pos: u64,
    read: Arc<AtomicU64>,
}

impl Sparse {
    fn new(pieces: Vec<(u64, Vec<u8>)>, len: u64) -> Sparse {
        Sparse {
            pieces: Arc::new(pieces),
            len,
            pos: 0,
            read: Arc::new(AtomicU64::new(0)),
        }
    }
}

impl Read for Sparse {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.len.saturating_sub(self.pos);
        let n = usize::try_from(left).unwrap_or(usize::MAX).min(buf.len());
        let out = &mut buf[..n];
        out.fill(0);
        let (start, end) = (self.pos, self.pos + n as u64);
        for (at, bytes) in self.pieces.iter() {
            let piece_end = at + bytes.len() as u64;
            if piece_end <= start || *at >= end {
                continue;
            }
            let from = start.max(*at);
            let to = end.min(piece_end);
            let src = &bytes[usize::try_from(from - at).expect("in memory")
                ..usize::try_from(to - at).expect("in memory")];
            let dst = usize::try_from(from - start).expect("in memory");
            out[dst..dst + src.len()].copy_from_slice(src);
        }
        self.pos = end;
        self.read.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

impl Seek for Sparse {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let target = match to {
            SeekFrom::Start(at) => i128::from(at),
            SeekFrom::End(delta) => i128::from(self.len) + i128::from(delta),
            SeekFrom::Current(delta) => i128::from(self.pos) + i128::from(delta),
        };
        self.pos = u64::try_from(target)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "before the start"))?;
        Ok(self.pos)
    }
}

/// Reads a large file with both readers and through the extractor; the reads must be equal and
/// the extractor must pull less than [`SMALL_READ`] through the handle.
fn assert_small_equal_read(file: &Sparse, name: &str, container: Container) {
    let budget = ParseBudget::new();
    let mut ours_file = file.clone();
    ours_file.read = Arc::new(AtomicU64::new(0));
    let mut stream = Stream::new(&mut ours_file, file.len, &budget, None);
    let read = read_taglib(&mut stream, name.as_bytes())
        .expect("the read ends")
        .expect("TagLib opens it");
    let pulled = ours_file.read.load(Ordering::Relaxed);
    assert!(pulled < SMALL_READ, "{name}: {pulled} bytes read of {}", file.len);
    let mut oracle_file = file.clone();
    oracle_file.read = Arc::new(AtomicU64::new(0));
    let expected = oracle()
        .read(Box::new(oracle_file), file.len, name)
        .expect("no trap")
        .expect("the oracle opens it");
    assert_eq!(read, expected, "{name}");
    let mut extract_file = file.clone();
    extract_file.read = Arc::new(AtomicU64::new(0));
    let raw = RustExtractor::new(None)
        .extract(
            &mut extract_file,
            &LibPath::from_text(name),
            file.len,
            &ParseBudget::new(),
        )
        .expect("the extractor reads it");
    assert_eq!(raw.container, container);
    assert_eq!(raw.source, ExtractSource::Rust);
    assert!(extract_file.read.load(Ordering::Relaxed) < SMALL_READ);
}

fn test_file(set: &str, name: &str) -> Vec<u8> {
    std::fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("testdata")
            .join(set)
            .join(name),
    )
    .expect("the test file reads")
}

#[test]
fn a_two_gigabyte_flac_is_read_from_its_metadata_alone() {
    let head = test_file("taglib-tests", "no-tags.flac");
    let file = Sparse::new(vec![(0, head)], (2 << 30) + 4096);
    assert_small_equal_read(&file, "large.flac", Container::Flac);
}

/// The top-level atoms of an MP4 file: offset, size and type.
fn top_atoms(bytes: &[u8]) -> Vec<(usize, usize, [u8; 4])> {
    let mut atoms = Vec::new();
    let mut at = 0;
    while at + 8 <= bytes.len() {
        let size = u32::from_be_bytes(bytes[at..at + 4].try_into().expect("4 bytes")) as usize;
        let kind: [u8; 4] = bytes[at + 4..at + 8].try_into().expect("4 bytes");
        assert!(size >= 8, "a plain 32-bit atom size");
        atoms.push((at, size, kind));
        at += size;
    }
    atoms
}

#[test]
fn a_two_gigabyte_mp4_with_its_movie_at_the_end_is_read_past_its_media_data() {
    let source = test_file("taglib-tests", "flac96.m4a");
    let atoms = top_atoms(&source);
    let kinds: Vec<&[u8; 4]> = atoms.iter().map(|(_, _, kind)| kind).collect();
    assert_eq!(
        kinds,
        [b"ftyp", b"free", b"mdat", b"moov"],
        "the movie follows the media data"
    );
    let (mdat_at, _, _) = atoms[2];
    let (moov_at, moov_size, _) = atoms[3];
    let payload: u64 = 2 << 30;
    let mut header = source[..mdat_at].to_vec();
    header.extend_from_slice(&1_u32.to_be_bytes());
    header.extend_from_slice(b"mdat");
    header.extend_from_slice(&(payload + 16).to_be_bytes());
    let moov = source[moov_at..moov_at + moov_size].to_vec();
    let moov_offset = header.len() as u64 + payload;
    let len = moov_offset + moov.len() as u64;
    let file = Sparse::new(vec![(0, header), (moov_offset, moov)], len);
    assert_small_equal_read(&file, "large.m4a", Container::Mp4);
}

/// A handle over bytes that runs an action once, on the read that reaches an offset.
struct Trip {
    inner: Cursor<Vec<u8>>,
    at: u64,
    action: Option<Box<dyn FnOnce() + Send>>,
    /// The bytes read so far.
    read: u64,
}

impl Trip {
    fn new(bytes: Vec<u8>, at: u64, action: impl FnOnce() + Send + 'static) -> Trip {
        Trip {
            inner: Cursor::new(bytes),
            at,
            action: Some(Box::new(action)),
            read: 0,
        }
    }
}

impl Read for Trip {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let start = self.inner.position();
        let n = self.inner.read(buf)?;
        self.read += n as u64;
        if start <= self.at
            && self.at < start + n as u64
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

/// A handle whose reads fail as a disk error does.
struct Failing;

impl Read for Failing {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Err(io::Error::other("the disk answered with an error"))
    }
}

impl Seek for Failing {
    fn seek(&mut self, _: SeekFrom) -> io::Result<u64> {
        Ok(0)
    }
}

#[test]
fn a_read_through_the_extractor_is_stored_as_the_oracles_read_is() {
    let extractor = RustExtractor::new(None);
    for (name, bytes) in files("taglib") {
        let path = LibPath::from_text(&name);
        let expected = read_fixture(&name).map(TaglibRead::into_raw_read);
        let read = with_taglib_info_text(|| {
            extractor.extract(
                &mut Cursor::new(bytes.clone()),
                &path,
                bytes.len() as u64,
                &ParseBudget::new(),
            )
        });
        match expected {
            Some(expected) => {
                let mut read = read.expect("the extractor reads it");
                // TagLib reads no picture marks; `picture_marks_tests` checks them.
                read.picture_marks = None;
                assert_eq!(read, expected, "{name}");
            }
            None => {
                let error = read.expect_err("TagLib cannot open it");
                assert_eq!(error.class, ErrorClass::Permanent, "{name}");
                assert!(!error.parse_deadline, "{name}");
            }
        }
    }
}

#[test]
fn a_deadline_during_a_read_stops_it_as_a_deadline() {
    let bytes = test_file("taglib", "eg.flac");
    let len = bytes.len() as u64;
    let budget = ParseBudget::new();
    let expire = budget.clone();
    let mut file = Trip::new(bytes, 0, move || expire.expire());
    let error = RustExtractor::new(None)
        .extract(&mut file, &LibPath::from_text("eg.flac"), len, &budget)
        .expect_err("the read stops");
    assert!(error.parse_deadline);
    assert_eq!(error.class, ErrorClass::Permanent);
}

#[test]
fn a_deadline_stops_a_long_block_read_part_way() {
    // fLaC and the STREAMINFO block of no-tags.flac, marked as not the last block, then a
    // VORBIS_COMMENT block (0x84) that claims 16 MB, which must be read and therefore trips
    // the chunked deadline check part-way.
    let mut bytes = test_file("taglib-tests", "no-tags.flac")[..42].to_vec();
    bytes[4] &= 0x7f;
    bytes.extend_from_slice(&[0x84, 0xff, 0xff, 0xff]);
    bytes.resize(bytes.len() + 0x00ff_ffff, 0);
    let len = bytes.len() as u64;
    let budget = ParseBudget::new();
    let expire = budget.clone();
    let mut file = Trip::new(bytes, 2 << 20, move || expire.expire());
    let error = RustExtractor::new(None)
        .extract(&mut file, &LibPath::from_text("long.flac"), len, &budget)
        .expect_err("the read stops");
    assert!(error.parse_deadline);
    assert!(
        file.read < 4 << 20,
        "{} bytes read after the deadline passed",
        file.read
    );
}

#[test]
fn a_large_flac_picture_block_is_validated_by_seeking_without_reading_payload() {
    // fLaC + STREAMINFO + a 16 MB PICTURE block (0x86): metadata scan validates only the
    // header fields via seek and skips megabytes of embedded image payload.
    let mut bytes = test_file("taglib-tests", "no-tags.flac")[..42].to_vec();
    bytes[4] &= 0x7f;
    bytes.extend_from_slice(&[0x86, 0xff, 0xff, 0xff]);
    bytes.resize(bytes.len() + 0x00ff_ffff, 0);
    let len = bytes.len() as u64;
    let budget = ParseBudget::new();
    let mut file = Trip::new(bytes, 2 << 20, || {});
    let _ = RustExtractor::new(None)
        .extract(&mut file, &LibPath::from_text("big-art.flac"), len, &budget)
        .expect("large picture block parses via header seek");
    assert!(
        file.read < 4096 + 2 * PICTURE_EDGE_BYTES as u64,
        "expected header-only picture validation and the picture's two marked ends, read {} bytes",
        file.read
    );
}

#[test]
fn a_handle_error_is_transient_and_never_taken_for_the_end_of_the_file() {
    let error = RustExtractor::new(None)
        .extract(
            &mut Failing,
            &LibPath::from_text("song.flac"),
            4096,
            &ParseBudget::new(),
        )
        .expect_err("the read fails");
    assert_eq!(error.class, ErrorClass::Transient);
    assert!(!error.parse_deadline);
    assert!(
        error.reason.contains("the disk answered with an error"),
        "{}",
        error.reason
    );
}

#[test]
fn a_shutdown_ends_reads_in_flight_and_refuses_later_ones() {
    let extractor = RustExtractor::new(None);
    let bytes = test_file("taglib", "eg.flac");
    let len = bytes.len() as u64;
    let path = LibPath::from_text("eg.flac");
    assert!(
        extractor
            .extract(&mut Cursor::new(bytes.clone()), &path, len, &ParseBudget::new())
            .is_ok()
    );
    let stopping = Arc::clone(&extractor);
    let mut file = Trip::new(bytes.clone(), 0, move || stopping.shutdown());
    let error = extractor
        .extract(&mut file, &path, len, &ParseBudget::new())
        .expect_err("the read stops");
    assert_eq!(error.class, ErrorClass::Transient);
    assert!(!error.parse_deadline);
    let later = extractor
        .extract(&mut Cursor::new(bytes), &path, len, &ParseBudget::new())
        .expect_err("refused");
    assert_eq!(later.class, ErrorClass::Transient);
}

#[test]
fn a_file_taglib_cannot_open_is_permanent_when_there_is_no_ffprobe() {
    let bytes = b"this is not audio at all".to_vec();
    let error = RustExtractor::new(None)
        .extract(
            &mut Cursor::new(bytes.clone()),
            &LibPath::from_text("song.tak"),
            bytes.len() as u64,
            &ParseBudget::new(),
        )
        .expect_err("no reader opens it");
    assert_eq!(error.class, ErrorClass::Permanent);
    assert!(!error.parse_deadline);
}

#[test]
fn tracker_modules_have_no_container_and_are_refused() {
    let extractor = RustExtractor::new(None);
    for name in [
        "a.mod",
        "a.module",
        "a.nst",
        "a.wow",
        "a.s3m",
        "a.it",
        "Folder/A.XM",
    ] {
        let path = LibPath::from_text(name);
        assert_eq!(extractor.container_of(&path), None, "{name}");
        let error = extractor
            .extract(
                &mut Cursor::new(vec![0_u8; 2048]),
                &path,
                2048,
                &ParseBudget::new(),
            )
            .expect_err("refused");
        assert_eq!(error.class, ErrorClass::Permanent, "{name}");
    }
    for (name, container) in [
        ("a.mp3", Container::Mpeg),
        ("a.it.flac", Container::Flac),
        ("a.tak", Container::Other),
    ] {
        assert_eq!(
            extractor.container_of(&LibPath::from_text(name)),
            Some(container),
            "{name}"
        );
    }
    assert_eq!(
        extractor.extract_version(Container::Flac),
        extract_version(Container::Flac)
    );
}

#[test]
fn riff_info_text_is_utf8_or_windows_1252_and_never_a_replacement_character() {
    assert_eq!(info_text(b"Aufl\xf6sen\0\0"), "Auflösen");
    assert_eq!(info_text("Auflösen".as_bytes()), "Auflösen");
    assert_eq!(info_text(b"Don\x92t"), "Don\u{2019}t");
    assert_eq!(info_text(b"\x80 \x9f"), "\u{20ac} \u{178}");
    assert_eq!(
        info_text(b"\x81\x8d\x8f\x90\x9d"),
        "\u{81}\u{8d}\u{8f}\u{90}\u{9d}"
    );
    assert_eq!(info_text(b"A\0\xffB"), "A");
    assert!(!info_text(b"\xc3\x28").contains('\u{fffd}'));
}

#[test]
fn a_latin1_info_title_reads_with_its_real_letters() {
    let name = "eg-latin1-info.wav";
    let bytes = test_file("taglib", name);
    let read = ours_as_octo(&bytes, name).expect("TagLib opens it");
    assert_eq!(read.tags.get("TITLE"), Some(&vec!["Auflösen".to_owned()]));
    let fields = wav_info_fields(&mut Cursor::new(bytes.clone()), bytes.len() as u64);
    assert_eq!(fields, vec![(*b"INAM", "Auflösen".to_owned())]);
}

#[test]
fn the_editors_info_read_is_the_scanners_on_every_damaged_copy() {
    let name = "eg-latin1-info.wav";
    let bytes = test_file("taglib", name);
    let copies = mutants(name, &bytes);
    assert!(!copies.is_empty(), "{name} has damaged copies");
    for (label, copy) in copies {
        let scanner = ours_as_octo(&copy, name)
            .and_then(|read| read.tags.get("TITLE").and_then(|titles| titles.first().cloned()));
        let editor = wav_info_fields(&mut Cursor::new(copy.clone()), copy.len() as u64)
            .into_iter()
            .find(|(id, _)| id == b"INAM")
            .map(|(_, text)| text);
        assert_eq!(
            editor, scanner,
            "{label}: the editor seeds what the scanner shows"
        );
    }
}
