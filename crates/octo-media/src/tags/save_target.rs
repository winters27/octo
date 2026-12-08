//! What a tag save may write through.

use std::io::Cursor;
#[cfg(any(test, feature = "fixtures"))]
use std::io::{Read, Seek, SeekFrom, Write};

pub use lofty::io::{FileLike, Length, Truncate};

/// A handle a [`TagFile`](super::TagFile) save may write through. In-memory buffers, test
/// fixtures and the handles a host marks as its own staged copies implement it. A plain
/// `std::fs::File` does not, so a save can never land on a library file directly.
pub trait SaveTarget: FileLike {}

impl SaveTarget for Cursor<Vec<u8>> {}

/// A fixture file opened read-write for a test save.
#[cfg(any(test, feature = "fixtures"))]
pub struct FixtureTarget(pub std::fs::File);

#[cfg(any(test, feature = "fixtures"))]
impl Read for FixtureTarget {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(buf)
    }
}

#[cfg(any(test, feature = "fixtures"))]
impl Write for FixtureTarget {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

#[cfg(any(test, feature = "fixtures"))]
impl Seek for FixtureTarget {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.0.seek(pos)
    }
}

#[cfg(any(test, feature = "fixtures"))]
impl Truncate for FixtureTarget {
    fn truncate(&mut self, new_len: u64) -> std::io::Result<()> {
        self.0.set_len(new_len)
    }
}

#[cfg(any(test, feature = "fixtures"))]
impl Length for FixtureTarget {
    fn len(&self) -> std::io::Result<u64> {
        self.0.metadata().map(|m| m.len())
    }
}

#[cfg(any(test, feature = "fixtures"))]
impl SaveTarget for FixtureTarget {}
