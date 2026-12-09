//! Pool files of the Family pool and the members' own files of them. A member whose library could
//! link a pool file holds a link; one whose library could not holds a copy. An edit of the pool
//! file edits the file the links name and, one by one, each copy, unless the copy's audio changed
//! since it was made.

use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use octo_media::tags::{Format, TagFile};

use crate::services::family::pool::FamilyPool;
use crate::services::gate::file_lock::audio_start;
use crate::services::gate::gated_fs::{self, PassSet};
use crate::services::gate::library_read::hold_paths;

/// One pool file, the members' copies of it, and the members' links to it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Group {
    pub pool: PathBuf,
    pub copies: Vec<PathBuf>,
    pub links: Vec<PathBuf>,
}

const CHUNK: usize = 64 * 1024;

/// The pool file `abs` stands for, with every member's copy and link of it: `abs` itself when it
/// is in the pool, or the pool file a member's link or copy at `abs` stands for when the pool's
/// record lists that member. None for any other file, and while the pool is off.
pub fn expand_group(passes: &PassSet, family: &FamilyPool, abs: &Path) -> Option<Group> {
    if !family.active() {
        return None;
    }
    let text = abs.to_str()?;
    let pool = if abs.starts_with(family.pool_root_path()) {
        text.to_owned()
    } else {
        let rest = abs.strip_prefix(family.members_root()).ok()?;
        let user = rest.components().next()?.as_os_str().to_str()?.to_owned();
        let pool = family.pool_path_of_link(&user, text)?;
        let record = family.store().get(&pool)?;
        if !record.refs.iter().any(|member| member == &user) {
            return None;
        }
        pool
    };
    let record = family.store().get(&pool)?;
    let mut group = Group {
        pool: PathBuf::from(&pool),
        ..Group::default()
    };
    for member in &record.refs {
        let Some(link) = family.link_path(&pool, member) else {
            continue;
        };
        match gated_fs::lstat(passes, &link) {
            Ok(stat) if stat.is_symlink() => group.links.push(PathBuf::from(link)),
            Ok(stat) if stat.is_file() => group.copies.push(PathBuf::from(link)),
            _ => {}
        }
    }
    Some(group)
}

/// The members' links to the pool file at `pool` as they are now.
pub fn links_of(passes: &PassSet, family: &FamilyPool, pool: &Path) -> Vec<PathBuf> {
    expand_group(passes, family, pool)
        .map(|group| group.links)
        .unwrap_or_default()
}

/// Whether a member's copy differs from its pool file: a different audio length, or different
/// audio bytes from each file's audio start, read 64 KiB at a time to the first difference. A
/// file that cannot be read counts as different, so it is left as it is. Both files are held on
/// their shared side for the whole compare, so a tag write in place never lands mid-read. Call it
/// on a blocking thread.
pub fn diverged(passes: &PassSet, pool: &Path, copy: &Path) -> bool {
    let _held = hold_paths(&[pool, copy]);
    let compare = || -> io::Result<bool> {
        let mut a = gated_fs::open_read(passes, pool).map_err(|error| io::Error::other(error.to_string()))?;
        let mut b = gated_fs::open_read(passes, copy).map_err(|error| io::Error::other(error.to_string()))?;
        let (a_format, a_size) = format_and_size(pool, &mut a)?;
        let (b_format, b_size) = format_and_size(copy, &mut b)?;
        audio_differs(&mut a, a_size, a_format, &mut b, b_size, b_format)
    };
    compare().unwrap_or(true)
}

/// The file's format and size. Only [`diverged`] calls it, while it holds both files.
fn format_and_size(path: &Path, file: &mut std::fs::File) -> io::Result<(Format, u64)> {
    let size = file.seek(SeekFrom::End(0))?;
    file.seek(SeekFrom::Start(0))?;
    let format = TagFile::open_handle(path, &mut *file)
        .map(|tags| tags.format())
        .map_err(|error| io::Error::other(error.to_string()))?;
    Ok((format, size))
}

/// The audio comparison of [`diverged`], over any two readers.
pub fn audio_differs<A: Read + Seek, B: Read + Seek>(
    a: &mut A,
    a_size: u64,
    a_format: Format,
    b: &mut B,
    b_size: u64,
    b_format: Format,
) -> io::Result<bool> {
    let a_start = audio_start(a, a_format, a_size)?.min(a_size);
    let b_start = audio_start(b, b_format, b_size)?.min(b_size);
    if a_size - a_start != b_size - b_start {
        return Ok(true);
    }
    a.seek(SeekFrom::Start(a_start))?;
    b.seek(SeekFrom::Start(b_start))?;
    let mut left = a_size - a_start;
    let mut a_buf = vec![0u8; CHUNK];
    let mut b_buf = vec![0u8; CHUNK];
    while left > 0 {
        let n = usize::try_from(left.min(CHUNK as u64)).unwrap_or(CHUNK);
        a.read_exact(&mut a_buf[..n])?;
        b.read_exact(&mut b_buf[..n])?;
        if a_buf[..n] != b_buf[..n] {
            return Ok(true);
        }
        left -= n as u64;
    }
    Ok(false)
}
