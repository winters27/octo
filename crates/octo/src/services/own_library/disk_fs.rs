//! The real filesystem under one library root, and its file events: one non-recursive notify
//! watch per folder, added through the seam, events handed to the root's watcher.

use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use notify::event::{AccessKind, AccessMode, ModifyKind};
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use octo_library::LibPath;
use parking_lot::Mutex;
use tokio::sync::mpsc;

use super::seam_types::{FsEntry, FsFile, FsKind, FsStat, MountFacts, RootFs};
use super::watcher::{FsEvent, FsEventKind};

pub struct DiskFs {
    root: PathBuf,
    events: Option<mpsc::UnboundedSender<FsEvent>>,
    watcher: Mutex<Option<RecommendedWatcher>>,
}

impl DiskFs {
    /// The filesystem under `root`; with `events`, watches added through [`RootFs::watch`]
    /// send their events there, paths relative to the root.
    pub fn new(root: PathBuf, events: Option<mpsc::UnboundedSender<FsEvent>>) -> DiskFs {
        DiskFs {
            root,
            events,
            watcher: Mutex::new(None),
        }
    }

    fn abs(&self, path: &LibPath) -> PathBuf {
        if path.is_root() {
            self.root.clone()
        } else {
            self.root.join(path.to_os_string())
        }
    }

    fn start_watcher(&self) -> io::Result<RecommendedWatcher> {
        let Some(sink) = self.events.clone() else {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "no event sink"));
        };
        let root = self.root.clone();
        notify::recommended_watcher(move |result: notify::Result<notify::Event>| {
            let event = match result {
                Ok(event) => event,
                Err(error) => {
                    tracing::warn!("own library: watcher error: {error}");
                    let _ = sink.send(FsEvent {
                        kind: FsEventKind::Rescan,
                        paths: Vec::new(),
                    });
                    return;
                }
            };
            if let Some(event) = map_event(&root, &event) {
                let _ = sink.send(event);
            }
        })
        .map_err(watch_error)
    }
}

/// The events the watcher maps; any other kind is dropped unless it asks for a rescan.
pub fn map_event(root: &Path, event: &notify::Event) -> Option<FsEvent> {
    let kind = if event.need_rescan() {
        FsEventKind::Rescan
    } else {
        match event.kind {
            EventKind::Create(_) => FsEventKind::Create,
            EventKind::Remove(_) => FsEventKind::Remove,
            EventKind::Modify(ModifyKind::Name(_)) => FsEventKind::ModifyName,
            EventKind::Modify(ModifyKind::Data(_)) => FsEventKind::ModifyData,
            EventKind::Modify(ModifyKind::Metadata(_)) => FsEventKind::ModifyMetadata,
            EventKind::Access(AccessKind::Close(AccessMode::Write)) => FsEventKind::CloseWrite,
            _ => return None,
        }
    };
    let paths = event
        .paths
        .iter()
        .filter_map(|path| path.strip_prefix(root).ok())
        .map(|relative| LibPath::from_os(relative.as_os_str()))
        .collect();
    Some(FsEvent { kind, paths })
}

fn watch_error(error: notify::Error) -> io::Error {
    match error.kind {
        notify::ErrorKind::MaxFilesWatch => {
            io::Error::new(io::ErrorKind::StorageFull, "the system's watch limit is reached")
        }
        notify::ErrorKind::Io(io) => io,
        notify::ErrorKind::PathNotFound => io::Error::new(io::ErrorKind::NotFound, "no such folder"),
        other => io::Error::other(format!("{other:?}")),
    }
}

fn nanos(time: io::Result<std::time::SystemTime>) -> Option<i64> {
    let time = time.ok()?;
    let since = time.duration_since(UNIX_EPOCH).ok()?;
    i64::try_from(since.as_nanos()).ok()
}

fn kind_of(file_type: fs::FileType) -> FsKind {
    if file_type.is_symlink() {
        FsKind::Symlink
    } else if file_type.is_dir() {
        FsKind::Dir
    } else if file_type.is_file() {
        FsKind::File
    } else {
        FsKind::Other
    }
}

#[cfg(unix)]
fn to_stat(meta: &fs::Metadata) -> FsStat {
    use std::os::unix::fs::MetadataExt;
    FsStat {
        kind: kind_of(meta.file_type()),
        size: meta.size(),
        mtime_ns: meta.mtime() * 1_000_000_000 + meta.mtime_nsec(),
        ctime_ns: meta.ctime() * 1_000_000_000 + meta.ctime_nsec(),
        birth_ns: nanos(meta.created()),
        dev: meta.dev(),
        ino: meta.ino(),
    }
}

#[cfg(not(unix))]
fn to_stat(meta: &fs::Metadata) -> FsStat {
    let mtime_ns = nanos(meta.modified()).unwrap_or(0);
    FsStat {
        kind: kind_of(meta.file_type()),
        size: meta.len(),
        mtime_ns,
        ctime_ns: mtime_ns,
        birth_ns: nanos(meta.created()),
        dev: 0,
        ino: 0,
    }
}

struct DiskFile(fs::File);

impl Read for DiskFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl Seek for DiskFile {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.0.seek(to)
    }
}

impl FsFile for DiskFile {
    fn stat(&self) -> io::Result<FsStat> {
        Ok(to_stat(&self.0.metadata()?))
    }
}

impl RootFs for DiskFs {
    fn list(&self, dir: &LibPath) -> io::Result<Vec<FsEntry>> {
        let mut entries = Vec::new();
        for entry in fs::read_dir(self.abs(dir))? {
            let entry = entry?;
            let ft = entry.file_type().ok();
            let kind = ft.map(kind_of);
            // Collect inline metadata inside the same directory-listing worker for non-symlinks.
            // On Windows, `FindNextFileW` already provides size/mtime; on Linux, batching stat per
            // folder avoids 100k+ individual async permit + spawn_blocking hops during walks.
            let stat = match kind {
                Some(FsKind::File | FsKind::Dir) => entry.metadata().ok().map(|m| to_stat(&m)),
                _ => None,
            };
            entries.push(FsEntry {
                name: LibPath::from_os(&entry.file_name()),
                kind,
                stat,
            });
        }
        Ok(entries)
    }

    fn stat(&self, path: &LibPath) -> io::Result<FsStat> {
        Ok(to_stat(&fs::metadata(self.abs(path))?))
    }

    fn lstat(&self, path: &LibPath) -> io::Result<FsStat> {
        Ok(to_stat(&fs::symlink_metadata(self.abs(path))?))
    }

    fn open(&self, path: &LibPath) -> io::Result<Box<dyn FsFile>> {
        Ok(Box::new(DiskFile(fs::File::open(self.abs(path))?)))
    }

    fn watch(&self, dir: &LibPath) -> io::Result<()> {
        let mut watcher = self.watcher.lock();
        if watcher.is_none() {
            *watcher = Some(self.start_watcher()?);
        }
        watcher
            .as_mut()
            .expect("started above")
            .watch(&self.abs(dir), RecursiveMode::NonRecursive)
            .map_err(watch_error)
    }

    fn mount_facts(&self) -> io::Result<MountFacts> {
        let birth_times = fs::metadata(&self.root)?.created().is_ok();
        let fs_type = mount_type(&self.root);
        Ok(MountFacts {
            inodes_kept_across_renames: cfg!(target_os = "linux") && !fs_type.starts_with("fuse"),
            fs_type,
            birth_times,
        })
    }

    fn canonical_path(&self, path: &LibPath) -> io::Result<Option<PathBuf>> {
        Ok(fs::canonicalize(self.abs(path)).ok())
    }

    fn uses_root_dir(&self) -> bool {
        true
    }
}

#[cfg(target_os = "linux")]
fn mount_type(root: &Path) -> String {
    let Ok(text) = fs::read_to_string("/proc/self/mountinfo") else {
        return String::new();
    };
    let mounts = octo_store::parse_mountinfo(&text);
    let root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    octo_store::mount_of(&mounts, &root.to_string_lossy())
        .map(|mount| mount.fstype.clone())
        .unwrap_or_default()
}

#[cfg(not(target_os = "linux"))]
fn mount_type(_root: &Path) -> String {
    String::new()
}
