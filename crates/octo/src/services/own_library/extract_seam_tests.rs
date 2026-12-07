//! The Rust extractor reading large files through the counted seam: a 2 GB FLAC and a 2 GB MP4
//! whose movie follows its media data are each read in under 1 MB of counted blocks.

use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use octo_library::LibPath;
use octo_library::extract::RustExtractor;
use octo_library::read::{Container, ExtractSource, Extractor, RawRead};

use super::clock::{Clock, ManualClock};
use super::seam::{RootSeam, SeamConfig};
use super::seam_types::{FsEntry, FsFile, FsKind, FsStat, MountFacts, RootFs, SlotClass};
use super::state::LibraryStateCell;

/// The most a read of a large file may pull through the seam.
const SMALL_READ: u64 = 1 << 20;

/// Two gibibytes.
const LARGE: u64 = 2 << 30;

/// The bytes of a file, zeros except for the pieces placed in them.
struct Sparse {
    pieces: Vec<(u64, Vec<u8>)>,
    len: u64,
}

/// A root holding one sparse file; it counts the bytes its file handles give.
struct SparseFs {
    path: LibPath,
    file: Arc<Sparse>,
    read: Arc<AtomicU64>,
}

struct SparseFile {
    file: Arc<Sparse>,
    pos: u64,
    read: Arc<AtomicU64>,
}

fn file_stat(len: u64) -> FsStat {
    FsStat {
        kind: FsKind::File,
        size: len,
        mtime_ns: 1_700_000_000_000_000_000,
        ctime_ns: 1_700_000_000_000_000_000,
        birth_ns: None,
        dev: 1,
        ino: 2,
    }
}

impl Read for SparseFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.file.len.saturating_sub(self.pos);
        let n = usize::try_from(left).unwrap_or(usize::MAX).min(buf.len());
        let out = &mut buf[..n];
        out.fill(0);
        let (start, end) = (self.pos, self.pos + n as u64);
        for (at, bytes) in &self.file.pieces {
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

impl Seek for SparseFile {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let target = match to {
            SeekFrom::Start(at) => i128::from(at),
            SeekFrom::End(delta) => i128::from(self.file.len) + i128::from(delta),
            SeekFrom::Current(delta) => i128::from(self.pos) + i128::from(delta),
        };
        self.pos = u64::try_from(target)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "before the start"))?;
        Ok(self.pos)
    }
}

impl FsFile for SparseFile {
    fn stat(&self) -> io::Result<FsStat> {
        Ok(file_stat(self.file.len))
    }
}

impl SparseFs {
    fn stat_of(&self, path: &LibPath) -> io::Result<FsStat> {
        if *path == self.path {
            Ok(file_stat(self.file.len))
        } else {
            Err(io::Error::from(io::ErrorKind::NotFound))
        }
    }
}

impl RootFs for SparseFs {
    fn list(&self, _dir: &LibPath) -> io::Result<Vec<FsEntry>> {
        Ok(vec![FsEntry {
            name: self.path.clone(),
            kind: Some(FsKind::File),
            stat: None,
        }])
    }

    fn stat(&self, path: &LibPath) -> io::Result<FsStat> {
        self.stat_of(path)
    }

    fn lstat(&self, path: &LibPath) -> io::Result<FsStat> {
        self.stat_of(path)
    }

    fn open(&self, path: &LibPath) -> io::Result<Box<dyn FsFile>> {
        self.stat_of(path)?;
        Ok(Box::new(SparseFile {
            file: Arc::clone(&self.file),
            pos: 0,
            read: Arc::clone(&self.read),
        }))
    }

    fn watch(&self, _dir: &LibPath) -> io::Result<()> {
        Ok(())
    }

    fn mount_facts(&self) -> io::Result<MountFacts> {
        Ok(MountFacts {
            fs_type: "ext4".to_owned(),
            inodes_kept_across_renames: true,
            birth_times: false,
        })
    }
}

fn library_test_file(name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../octo-library/testdata/taglib-tests")
        .join(name);
    std::fs::read(path).expect("octo-library's test file reads")
}

/// Reads the root's one file with the Rust extractor as a pass does; answers the read and the
/// bytes the seam pulled from the file.
async fn read_through_the_seam(name: &str, file: Sparse) -> (RawRead, u64) {
    let path = LibPath::from_text(name);
    let read = Arc::new(AtomicU64::new(0));
    let fs = SparseFs {
        path: path.clone(),
        file: Arc::new(file),
        read: Arc::clone(&read),
    };
    let seam = RootSeam::new(
        Arc::new(fs) as Arc<dyn RootFs>,
        ManualClock::new(0) as Arc<dyn Clock>,
        LibraryStateCell::new(),
        SeamConfig {
            watchdog: Duration::from_secs(600),
            parse_deadline: Duration::from_secs(600),
            racy_window: Duration::from_secs(2),
        },
    );
    let extractor = RustExtractor::new(None);
    let raw = seam
        .run(SlotClass::Pass, true, move |ctx| {
            let mut file = ctx.open(&path)?;
            let len = file.stat()?.size;
            extractor
                .extract(&mut file, &path, len, ctx.budget())
                .map_err(io::Error::other)
        })
        .await
        .expect("the seam runs the read")
        .expect("the extractor reads the file");
    (raw, read.load(Ordering::Relaxed))
}

#[tokio::test]
async fn a_two_gigabyte_flac_is_read_in_under_a_megabyte_at_the_seam() {
    let head = library_test_file("no-tags.flac");
    let (raw, pulled) = read_through_the_seam(
        "Album/large.flac",
        Sparse {
            pieces: vec![(0, head)],
            len: LARGE + 4096,
        },
    )
    .await;
    assert_eq!(raw.container, Container::Flac);
    assert_eq!(raw.source, ExtractSource::Rust);
    assert!(pulled < SMALL_READ, "{pulled} bytes pulled");
}

#[tokio::test]
async fn a_two_gigabyte_mp4_with_its_movie_at_the_end_is_read_in_under_a_megabyte_at_the_seam() {
    let source = library_test_file("flac96.m4a");
    // flac96.m4a's top-level atoms are ftyp, free, mdat and moov, in that order.
    let mut atoms = Vec::new();
    let mut at = 0;
    while at + 8 <= source.len() {
        let size = u32::from_be_bytes(source[at..at + 4].try_into().expect("4 bytes")) as usize;
        atoms.push((at, size, source[at + 4..at + 8].to_vec()));
        at += size;
    }
    let kinds: Vec<&[u8]> = atoms.iter().map(|(_, _, kind)| kind.as_slice()).collect();
    assert_eq!(kinds, [b"ftyp".as_slice(), b"free", b"mdat", b"moov"]);
    let (mdat_at, _, _) = atoms[2];
    let (moov_at, moov_size, _) = atoms[3];
    let mut header = source[..mdat_at].to_vec();
    header.extend_from_slice(&1_u32.to_be_bytes());
    header.extend_from_slice(b"mdat");
    header.extend_from_slice(&(LARGE + 16).to_be_bytes());
    let moov = source[moov_at..moov_at + moov_size].to_vec();
    let moov_offset = header.len() as u64 + LARGE;
    let len = moov_offset + moov.len() as u64;
    let (raw, pulled) = read_through_the_seam(
        "Album/large.m4a",
        Sparse {
            pieces: vec![(0, header), (moov_offset, moov)],
            len,
        },
    )
    .await;
    assert_eq!(raw.container, Container::Mp4);
    assert!(raw.audio.duration_ms > 0);
    assert!(pulled < SMALL_READ, "{pulled} bytes pulled");
}
