//! The seam every tag write goes through. The host decides how a commit reaches the disk.

use std::path::Path;

use super::tag_file::{TagError, TagFile};

/// Commits one tag edit to the file at `path`. `apply` changes the opened tags; the committer
/// opens the file, runs `apply` once, and writes the result its own way. A committer that finds
/// the edit changed nothing writes nothing.
pub trait TagCommitter: Send + Sync {
    fn commit(
        &self,
        path: &Path,
        apply: &mut dyn FnMut(&mut TagFile) -> Result<(), TagError>,
    ) -> Result<(), TagError>;
}

/// Saves straight onto a fixture file, keeping a missing ID3v1 tag missing as the host's commit
/// does. For tests only.
#[cfg(any(test, feature = "fixtures"))]
pub struct FixtureCommitter;

#[cfg(any(test, feature = "fixtures"))]
impl TagCommitter for FixtureCommitter {
    fn commit(
        &self,
        path: &Path,
        apply: &mut dyn FnMut(&mut TagFile) -> Result<(), TagError>,
    ) -> Result<(), TagError> {
        let mut file = TagFile::open(path)?;
        apply(&mut file)?;
        file.keep_id3v1_as_found(true);
        file.save_fixture()
    }
}
