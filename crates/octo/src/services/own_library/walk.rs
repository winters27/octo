//! A pass's listing: folders listed in parallel through the seam from the
//! root or the targets, each folder's watch added before it is listed, skips and ignore files
//! applied, symlinked folders followed as Navidrome follows them with the chain of ancestors as
//! the only loop guard, and every audio file stat'd.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use futures::stream::{FuturesUnordered, StreamExt};
use octo_library::LibPath;
use tokio_util::sync::CancellationToken;

use super::seam::{RootSeam, is_not_found};
use super::seam_types::{FsKind, FsStat, SeamError, SlotClass};
use super::skips::{IgnoreStack, NDIGNORE, NOMEDIA, SkipRules, folder_lines, stack_for};

/// A folder the listing reached.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FolderSeen {
    pub mtime_ns: i64,
    /// Image file names in the folder, sorted.
    pub images: Vec<String>,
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

struct Job {
    dir: LibPath,
    stack: Arc<IgnoreStack>,
    /// (dev, ino) of the folders above, for the symlink loop guard.
    chain: Arc<Vec<(u64, u64)>>,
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
    let Job { dir, stack, chain } = job;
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
    let own = match seam.stat(SlotClass::Pass, &dir).await {
        Ok(stat) => stat,
        Err(error) if is_not_found(&error) => return Ok(folder),
        Err(SeamError::Io(_)) => {
            folder.failed = true;
            return Ok(folder);
        }
        Err(other) => return Err(WalkStop::Seam(other)),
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
    chain_here.push((own.dev, own.ino));
    let chain_here = Arc::new(chain_here);
    let mut images = Vec::new();
    for entry in entries {
        let rel = dir.join(&entry.name);
        let mut stat = None;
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
                if chain_here.contains(&(target.dev, target.ino)) {
                    tracing::warn!("own library: symlink loop at {}", rel.display());
                    continue;
                }
            }
            folder.subfolders.push(Job {
                dir: rel,
                stack: Arc::clone(&stack),
                chain: Arc::clone(&chain_here),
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
            images.push(entry.name.display().into_owned());
        }
    }
    folder.seen = Some(FolderSeen {
        mtime_ns: own.mtime_ns,
        images,
    });
    Ok(folder)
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
