//! A pass's listing: folders listed in parallel through the seam from the
//! root or the targets, each folder's watch added before it is listed, skips and ignore files
//! applied, symlinked folders followed as Navidrome follows them with the chain of ancestors as
//! the only loop guard, and every audio file stat'd.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;

use futures::stream::{FuturesUnordered, StreamExt};
use octo_library::LibPath;
use tokio_util::sync::CancellationToken;

use super::cover_v;
use super::seam::{RootSeam, is_not_found};
use super::seam_types::{FsKind, FsStat, SeamError, SlotClass};
use super::skips::{IgnoreStack, NDIGNORE, NOMEDIA, SkipRules, folder_lines, stack_for};

/// A folder the listing reached.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FolderSeen {
    pub mtime_ns: i64,
    /// Image file names in the folder, sorted.
    pub images: Vec<String>,
    /// Names of the sidecar lyric files in the folder without their extension, sorted, once each.
    pub lyrics: Vec<String>,
    /// The version of the image `cover.rs` shows for the folder.
    pub sidecar: SidecarSeen,
}

/// A folder's sidecar cover as a listing saw it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum SidecarSeen {
    /// Not looked at: the stored version stays.
    #[default]
    Unread,
    /// Looked at: the version of the image `cover.rs` ranks first, or none with no image.
    Read(Option<String>),
}

/// The image `cover.rs` ranks first among those a listing offers, with the stat the listing gave.
#[derive(Debug, Default)]
pub(crate) struct TopImage {
    best: Option<((usize, String), String, LibPath, Option<FsStat>)>,
}

impl TopImage {
    /// Offers a listed image; of two with the same rank the earlier stays first, as `cover.rs`'s
    /// stable sort of the sorted names keeps it.
    pub(crate) fn offer(&mut self, name: &str, rel: &LibPath, stat: Option<FsStat>) {
        let rank = cover_v::sidecar_rank(name);
        if self.best.as_ref().is_none_or(|(best, ..)| rank < *best) {
            self.best = Some((rank, name.to_owned(), rel.clone(), stat));
        }
    }

    /// The version of the first-ranked image, stat'd when the listing gave no stat for it.
    pub(crate) async fn seen(self, seam: &RootSeam, class: SlotClass) -> Result<SidecarSeen, SeamError> {
        let Some((_, name, rel, stat)) = self.best else {
            return Ok(SidecarSeen::Read(None));
        };
        let stat = match stat {
            Some(stat) => stat,
            None => seam.stat(class, &rel).await?,
        };
        Ok(SidecarSeen::Read(Some(cover_v::sidecar(
            &name,
            stat.size,
            stat.mtime_ns,
        ))))
    }
}

#[derive(Clone, Debug, Default)]
pub struct Listing {
    /// Every audio file found, with its stat.
    pub files: BTreeMap<LibPath, FsStat>,
    pub folders: BTreeMap<LibPath, FolderSeen>,
    /// Folders whose listing failed with an error other than "not there": nothing under them is
    /// judged.
    pub failed: BTreeSet<LibPath>,
    /// Starts that are skipped or ignored: everything under them is absent.
    pub excluded: BTreeSet<LibPath>,
}

impl Listing {
    /// Whether a path lies under a failed listing.
    pub fn under_failed(&self, path: &LibPath) -> bool {
        self.failed
            .iter()
            .any(|failed| failed.is_root() || path == failed || path.starts_with(failed))
    }
}

/// Why a listing stopped: the root stopped answering, or the pass was cancelled.
#[derive(Debug)]
pub enum WalkStop {
    Seam(SeamError),
    Cancelled,
}

/// Identity of an ancestor directory for symlink-loop detection.
/// On Unix, `(dev, ino)` uniquely identifies each folder with zero extra syscalls.
/// On Windows (where `dev == 0 && ino == 0`), we fall back to the resolved canonical path so
/// valid symlinked folders are never falsely treated as loops.
#[derive(Clone, Debug, PartialEq, Eq)]
enum FolderId {
    DevIno(u64, u64),
    Canonical(PathBuf),
}

async fn folder_id_for(seam: &RootSeam, path: &LibPath, stat: FsStat) -> Result<Option<FolderId>, WalkStop> {
    if stat.dev != 0 || stat.ino != 0 {
        return Ok(Some(FolderId::DevIno(stat.dev, stat.ino)));
    }
    match seam.canonical_path(SlotClass::Pass, path).await {
        Ok(Some(canon)) => Ok(Some(FolderId::Canonical(canon))),
        Ok(None) => Ok(None),
        Err(error) => {
            stop_for(error)?;
            Ok(None)
        }
    }
}

struct Job {
    dir: LibPath,
    stack: Arc<IgnoreStack>,
    /// Identities of the folders above, for the symlink loop guard.
    chain: Arc<Vec<FolderId>>,
    /// Inline stat collected by the parent folder listing, avoiding an extra `seam.stat` call.
    own_stat: Option<FsStat>,
}

struct Folder {
    dir: LibPath,
    seen: Option<FolderSeen>,
    failed: bool,
    files: Vec<(LibPath, FsStat)>,
    subfolders: Vec<Job>,
}

fn stop_for(error: SeamError) -> Result<(), WalkStop> {
    match error {
        SeamError::Io(_) => Ok(()),
        other => Err(WalkStop::Seam(other)),
    }
}

async fn add_watch(seam: &RootSeam, dir: &LibPath) -> Result<(), WalkStop> {
    if seam.watches_full() {
        return Ok(());
    }
    match seam.watch(SlotClass::Pass, dir).await {
        Ok(()) => Ok(()),
        Err(SeamError::Io(error)) if error.kind() == std::io::ErrorKind::StorageFull => {
            seam.note_watches_full();
            Ok(())
        }
        Err(SeamError::Io(error)) => {
            tracing::debug!("own library: no watch on {}: {error}", dir.display());
            Ok(())
        }
        Err(other) => Err(WalkStop::Seam(other)),
    }
}

async fn list_folder(seam: &RootSeam, rules: &SkipRules, job: Job) -> Result<Folder, WalkStop> {
    let Job {
        dir,
        stack,
        chain,
        own_stat,
    } = job;
    let mut folder = Folder {
        dir: dir.clone(),
        seen: None,
        failed: false,
        files: Vec::new(),
        subfolders: Vec::new(),
    };
    if rules.watch {
        add_watch(seam, &dir).await?;
    }
    let own = match own_stat {
        Some(stat) => stat,
        None => match seam.stat(SlotClass::Pass, &dir).await {
            Ok(stat) => stat,
            Err(error) if is_not_found(&error) => return Ok(folder),
            Err(SeamError::Io(_)) => {
                folder.failed = true;
                return Ok(folder);
            }
            Err(other) => return Err(WalkStop::Seam(other)),
        },
    };
    let mut entries = match seam.list(SlotClass::Pass, &dir).await {
        Ok(entries) => entries,
        Err(error) if is_not_found(&error) => return Ok(folder),
        Err(SeamError::Io(error)) => {
            tracing::warn!("own library: {} not listed: {error}", dir.display());
            folder.failed = true;
            return Ok(folder);
        }
        Err(other) => return Err(WalkStop::Seam(other)),
    };
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    let has = |name: &str| {
        entries
            .iter()
            .any(|entry| entry.name.as_bytes() == name.as_bytes())
    };
    let lines = folder_lines(
        seam,
        rules,
        SlotClass::Pass,
        &dir,
        Some(has(NDIGNORE)),
        Some(has(NOMEDIA)),
    )
    .await
    .map_err(WalkStop::Seam)?;
    let stack = stack.push(&lines);
    let mut chain_here = (*chain).clone();
    if let Some(id) = folder_id_for(seam, &dir, own).await? {
        chain_here.push(id);
    }
    let chain_here = Arc::new(chain_here);
    let mut images = Vec::new();
    let mut lyrics = Vec::new();
    let mut top_image = TopImage::default();
    for entry in entries {
        let rel = dir.join(&entry.name);
        let mut stat = entry.stat;
        let linked = entry.kind == Some(FsKind::Symlink);
        let kind = match entry.kind {
            Some(kind) if kind != FsKind::Symlink => kind,
            _ => match seam.stat(SlotClass::Pass, &rel).await {
                Ok(found) => {
                    stat = Some(found);
                    found.kind
                }
                Err(error) => {
                    stop_for(error)?;
                    continue;
                }
            },
        };
        let is_dir = kind == FsKind::Dir;
        if rules.skip_entry(&rel, is_dir) || stack.should_ignore(&rel) {
            continue;
        }
        if is_dir {
            if linked {
                if !rules.follow_symlinks {
                    continue;
                }
                let target = stat.expect("a symlink was stat'd");
                if let Some(target_id) = folder_id_for(seam, &rel, target).await?
                    && chain_here.contains(&target_id)
                {
                    tracing::warn!("own library: symlink loop at {}", rel.display());
                    continue;
                }
            }
            folder.subfolders.push(Job {
                dir: rel,
                stack: Arc::clone(&stack),
                chain: Arc::clone(&chain_here),
                own_stat: stat,
            });
            continue;
        }
        if kind != FsKind::File {
            continue;
        }
        if rules.is_audio(&rel) {
            let stat = match stat {
                Some(stat) => stat,
                None => match seam.stat(SlotClass::Pass, &rel).await {
                    Ok(found) => found,
                    Err(error) => {
                        stop_for(error)?;
                        continue;
                    }
                },
            };
            folder.files.push((rel, stat));
        } else if rules.is_image(&rel) {
            let name = entry.name.display().into_owned();
            top_image.offer(&name, &rel, stat);
            images.push(name);
        } else if rules.is_lyrics(&rel) {
            lyrics.push(stem_of(&entry.name.display()));
        }
    }
    lyrics.sort();
    lyrics.dedup();
    let sidecar = match top_image.seen(seam, SlotClass::Pass).await {
        Ok(seen) => seen,
        Err(error) => {
            stop_for(error)?;
            SidecarSeen::Unread
        }
    };
    folder.seen = Some(FolderSeen {
        mtime_ns: own.mtime_ns,
        images,
        lyrics,
        sidecar,
    });
    Ok(folder)
}

/// A file name without its last extension; a name with no dot past its first byte stays whole.
pub(crate) fn stem_of(name: &str) -> String {
    match name.rfind('.') {
        Some(dot) if dot > 0 => name[..dot].to_string(),
        _ => name.to_string(),
    }
}

/// Lists the root (`starts` = the root) or the targets, `threads` folders at a time.
/// `on_files` is told the running count of files found.
pub async fn walk(
    seam: &RootSeam,
    rules: &SkipRules,
    starts: &[LibPath],
    threads: usize,
    cancel: &CancellationToken,
    on_files: &(dyn Fn(u64) + Send + Sync),
) -> Result<Listing, WalkStop> {
    let mut listing = Listing::default();
    let mut queue: Vec<Job> = Vec::new();
    for start in starts {
        match stack_for(seam, rules, SlotClass::Pass, start).await {
            Ok(Some(stack)) => queue.push(Job {
                dir: start.clone(),
                stack,
                chain: Arc::new(Vec::new()),
                own_stat: None,
            }),
            Ok(None) => {
                listing.excluded.insert(start.clone());
            }
            Err(SeamError::Io(_)) => {
                listing.failed.insert(start.clone());
            }
            Err(other) => return Err(WalkStop::Seam(other)),
        }
    }
    queue.reverse();
    let threads = threads.max(1);
    let mut running = FuturesUnordered::new();
    loop {
        if cancel.is_cancelled() {
            return Err(WalkStop::Cancelled);
        }
        while running.len() < threads {
            let Some(job) = queue.pop() else {
                break;
            };
            running.push(list_folder(seam, rules, job));
        }
        let Some(done) = running.next().await else {
            break;
        };
        let folder = done?;
        if folder.failed {
            listing.failed.insert(folder.dir.clone());
        }
        if let Some(seen) = folder.seen {
            listing.folders.insert(folder.dir.clone(), seen);
        }
        listing.files.extend(folder.files);
        on_files(listing.files.len() as u64);
        for job in folder.subfolders.into_iter().rev() {
            queue.push(job);
        }
    }
    Ok(listing)
}

#[cfg(test)]
mod zero_inode_symlink_tests {
    use super::*;
    use std::io;
    use std::path::PathBuf;
    use std::sync::Arc;

    use octo_core::settings::OwnLibrarySettings;
    use octo_library::rules::NavidromeSettings;

    use crate::services::own_library::clock::SystemClock;
    use crate::services::own_library::seam::{RootSeam, SeamConfig};
    use crate::services::own_library::seam_types::{FsEntry, FsFile, MountFacts, RootFs};
    use crate::services::own_library::state::LibraryStateCell;

    /// Simulates Windows where every stat reports `(dev: 0, ino: 0)` and canonical paths
    /// distinguish valid symlinked folders from genuine ancestor loops.
    struct WindowsLikeFs;

    impl RootFs for WindowsLikeFs {
        fn list(&self, dir: &LibPath) -> io::Result<Vec<FsEntry>> {
            match dir.display().as_ref() {
                "" => Ok(vec![
                    FsEntry {
                        name: LibPath::from_os(std::ffi::OsStr::new("linked_album")),
                        kind: Some(FsKind::Symlink),
                        stat: None,
                    },
                    FsEntry {
                        name: LibPath::from_os(std::ffi::OsStr::new("loop_to_root")),
                        kind: Some(FsKind::Symlink),
                        stat: None,
                    },
                ]),
                "linked_album" => Ok(vec![FsEntry {
                    name: LibPath::from_os(std::ffi::OsStr::new("track.flac")),
                    kind: Some(FsKind::File),
                    stat: None,
                }]),
                _ => Ok(Vec::new()),
            }
        }

        fn stat(&self, path: &LibPath) -> io::Result<FsStat> {
            let kind = match path.display().as_ref() {
                "" | "linked_album" | "loop_to_root" => FsKind::Dir,
                "linked_album/track.flac" => FsKind::File,
                _ => return Err(io::Error::new(io::ErrorKind::NotFound, "missing")),
            };
            Ok(FsStat {
                kind,
                size: 1234,
                mtime_ns: 1_000,
                ctime_ns: 1_000,
                birth_ns: None,
                dev: 0,
                ino: 0,
            })
        }

        fn lstat(&self, path: &LibPath) -> io::Result<FsStat> {
            self.stat(path)
        }

        fn open(&self, _path: &LibPath) -> io::Result<Box<dyn FsFile>> {
            Err(io::Error::new(io::ErrorKind::NotFound, "unused"))
        }

        fn watch(&self, _dir: &LibPath) -> io::Result<()> {
            Ok(())
        }

        fn mount_facts(&self) -> io::Result<MountFacts> {
            Ok(MountFacts {
                fs_type: "ntfs".into(),
                inodes_kept_across_renames: false,
                birth_times: true,
            })
        }

        fn canonical_path(&self, path: &LibPath) -> io::Result<Option<PathBuf>> {
            let resolved = match path.display().as_ref() {
                "" | "loop_to_root" => PathBuf::from("/music/root"),
                "linked_album" => PathBuf::from("/music/other/album"),
                other => PathBuf::from(format!("/music/root/{other}")),
            };
            Ok(Some(resolved))
        }
    }

    #[tokio::test]
    async fn zero_inode_symlinks_follow_valid_targets_and_stop_canonical_loops() {
        let seam = RootSeam::new(
            Arc::new(WindowsLikeFs),
            Arc::new(SystemClock),
            LibraryStateCell::new(),
            SeamConfig::from_settings(&OwnLibrarySettings::default()),
        );
        let mut rules = SkipRules::new(&NavidromeSettings::default(), None, None, false);
        rules.follow_symlinks = true;
        let cancel = CancellationToken::new();
        let listing = walk(&seam, &rules, &[LibPath::root()], 2, &cancel, &|_| {})
            .await
            .expect("walk completes");

        assert!(
            listing
                .files
                .keys()
                .any(|p| p.display() == "linked_album/track.flac"),
            "valid Windows symlinked folder must be walked, got: {:?}",
            listing.files.keys().collect::<Vec<_>>()
        );
        assert!(
            !listing.folders.keys().any(|p| p.display() == "loop_to_root"),
            "canonical ancestor loop must be skipped"
        );
    }
}
