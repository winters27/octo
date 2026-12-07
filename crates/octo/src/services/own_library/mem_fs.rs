//! A filesystem in memory for the library's tests: inode modes, birth times, faults, calls that
//! hang until released, call counters, and the events a non-recursive watch would raise.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::Arc;

use octo_library::LibPath;
use parking_lot::{Condvar, Mutex};
use tokio::sync::mpsc;

use super::seam_types::{FsEntry, FsFile, FsKind, FsStat, MountFacts, RootFs};
use super::watcher::{FsEvent, FsEventKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InodeMode {
    /// A rename keeps the inode (local filesystems).
    Kept,
    /// The inode is a hash of the path (FUSE remotes): a rename changes it.
    PathHash,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    List,
    Stat,
    Open,
    Read,
    Watch,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counters {
    pub lists: u64,
    pub stats: u64,
    pub opens: u64,
    /// Block reads (each `read` on an open file).
    pub reads: u64,
    pub bytes: u64,
    pub watches: u64,
}

#[derive(Clone, Debug)]
enum Kind {
    File(Arc<Vec<u8>>),
    Dir,
    Symlink(LibPath),
}

#[derive(Clone, Debug)]
struct Node {
    kind: Kind,
    mtime_ns: i64,
    ctime_ns: i64,
    birth_ns: Option<i64>,
    ino: u64,
}

struct Fault {
    path: LibPath,
    op: Op,
    error: io::ErrorKind,
    times: Option<usize>,
}

struct Inner {
    nodes: BTreeMap<LibPath, Node>,
    tick: i64,
    next_ino: u64,
    dev: u64,
    inodes: InodeMode,
    births: bool,
    faults: Vec<Fault>,
    hung: BTreeSet<LibPath>,
    hang_everything: bool,
    counters: Counters,
    watched: BTreeSet<LibPath>,
    watch_limit: Option<usize>,
    events: Option<mpsc::UnboundedSender<FsEvent>>,
    /// The tree an unmount took, for `put_tree`.
    stash: Option<BTreeMap<LibPath, Node>>,
}

struct Shared {
    inner: Mutex<Inner>,
    released: Condvar,
}

/// The filesystem; `Clone` shares it.
#[derive(Clone)]
pub struct MemFs {
    shared: Arc<Shared>,
}

/// A time far enough after the epoch to look like a file's.
pub const START_NS: i64 = 1_700_000_000_000_000_000;

fn path_hash(path: &LibPath) -> u64 {
    // FNV-1a over the path bytes; never 0.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in path.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash | 1
}

impl Default for MemFs {
    fn default() -> Self {
        MemFs::new()
    }
}

impl MemFs {
    pub fn new() -> MemFs {
        let mut nodes = BTreeMap::new();
        nodes.insert(
            LibPath::root(),
            Node {
                kind: Kind::Dir,
                mtime_ns: START_NS,
                ctime_ns: START_NS,
                birth_ns: None,
                ino: 1,
            },
        );
        MemFs {
            shared: Arc::new(Shared {
                inner: Mutex::new(Inner {
                    nodes,
                    tick: START_NS,
                    next_ino: 2,
                    dev: 1,
                    inodes: InodeMode::Kept,
                    births: false,
                    faults: Vec::new(),
                    hung: BTreeSet::new(),
                    hang_everything: false,
                    counters: Counters::default(),
                    watched: BTreeSet::new(),
                    watch_limit: None,
                    events: None,
                    stash: None,
                }),
                released: Condvar::new(),
            }),
        }
    }

    pub fn set_inode_mode(&self, mode: InodeMode) {
        self.shared.inner.lock().inodes = mode;
    }

    pub fn set_birth_times(&self, on: bool) {
        self.shared.inner.lock().births = on;
    }

    pub fn set_events(&self, sink: mpsc::UnboundedSender<FsEvent>) {
        self.shared.inner.lock().events = Some(sink);
    }

    pub fn set_watch_limit(&self, limit: Option<usize>) {
        self.shared.inner.lock().watch_limit = limit;
    }

    pub fn watched(&self) -> BTreeSet<LibPath> {
        self.shared.inner.lock().watched.clone()
    }

    /// Drops every watch, as a remount does to inotify's watches.
    pub fn drop_watches(&self) {
        self.shared.inner.lock().watched.clear();
    }

    pub fn counters(&self) -> Counters {
        self.shared.inner.lock().counters
    }

    pub fn reset_counters(&self) {
        self.shared.inner.lock().counters = Counters::default();
    }

    /// The next file time: one millisecond after the last.
    pub fn next_time(&self) -> i64 {
        let mut inner = self.shared.inner.lock();
        inner.tick += 1_000_000;
        inner.tick
    }

    /// Fails `op` on `path` with `error`, `times` times (or always).
    pub fn fail(&self, path: &str, op: Op, error: io::ErrorKind, times: Option<usize>) {
        self.shared.inner.lock().faults.push(Fault {
            path: LibPath::from_text(path),
            op,
            error,
            times,
        });
    }

    pub fn clear_faults(&self) {
        self.shared.inner.lock().faults.clear();
    }

    /// Calls naming `path` (and reads of it) block until [`MemFs::release_all`].
    pub fn hang(&self, path: &str) {
        self.shared.inner.lock().hung.insert(LibPath::from_text(path));
    }

    /// Every call blocks until [`MemFs::release_all`]: a hung root.
    pub fn hang_everything(&self) {
        self.shared.inner.lock().hang_everything = true;
    }

    pub fn release_all(&self) {
        let mut inner = self.shared.inner.lock();
        inner.hung.clear();
        inner.hang_everything = false;
        self.shared.released.notify_all();
    }

    /// Takes every node but the root, as an unmount leaves a bare mount point; `put_tree` puts
    /// a taken tree back.
    pub fn take_tree(&self) -> Vec<(LibPath, String)> {
        let mut inner = self.shared.inner.lock();
        let taken: Vec<LibPath> = inner.nodes.keys().filter(|p| !p.is_root()).cloned().collect();
        let mut tree = Vec::new();
        let mut kept = BTreeMap::new();
        for path in taken {
            let node = inner.nodes.remove(&path).expect("listed");
            kept.insert(path.clone(), node);
        }
        for (path, node) in &kept {
            if let Kind::File(body) = &node.kind {
                tree.push((path.clone(), String::from_utf8_lossy(body).into_owned()));
            }
        }
        inner.stash = Some(kept);
        tree
    }

    /// Puts back the tree [`MemFs::take_tree`] took, replacing what is there.
    pub fn put_tree(&self) {
        let mut inner = self.shared.inner.lock();
        let kept = inner.stash.take().expect("a tree was taken");
        inner.nodes.retain(|path, _| path.is_root());
        inner.nodes.extend(kept);
    }

    fn emit(inner: &Inner, kind: FsEventKind, path: &LibPath) {
        let Some(sink) = &inner.events else {
            return;
        };
        let parent = path.parent().unwrap_or_else(LibPath::root);
        if inner.watched.contains(&parent) {
            let _ = sink.send(FsEvent {
                kind,
                paths: vec![path.clone()],
            });
        }
    }

    fn ino_for(inner: &mut Inner, path: &LibPath) -> u64 {
        match inner.inodes {
            InodeMode::PathHash => path_hash(path),
            InodeMode::Kept => {
                inner.next_ino += 1;
                inner.next_ino
            }
        }
    }

    fn mkdirs(inner: &mut Inner, dir: &LibPath) {
        let mut chain = Vec::new();
        let mut at = Some(dir.clone());
        while let Some(path) = at {
            if path.is_root() || inner.nodes.contains_key(&path) {
                break;
            }
            at = path.parent();
            chain.push(path);
        }
        for path in chain.into_iter().rev() {
            inner.tick += 1_000_000;
            let ino = MemFs::ino_for(inner, &path);
            let now = inner.tick;
            let birth = inner.births.then_some(now);
            inner.nodes.insert(
                path.clone(),
                Node {
                    kind: Kind::Dir,
                    mtime_ns: now,
                    ctime_ns: now,
                    birth_ns: birth,
                    ino,
                },
            );
            MemFs::emit(inner, FsEventKind::Create, &path);
        }
    }

    pub fn mkdir_all(&self, dir: &str) {
        let mut inner = self.shared.inner.lock();
        MemFs::mkdirs(&mut inner, &LibPath::from_text(dir));
    }

    /// Writes a file (creating its folders) with this modification time.
    pub fn write(&self, path: &str, body: &str, mtime_ns: i64) {
        self.write_bytes(&LibPath::from_text(path), body.as_bytes(), mtime_ns);
    }

    /// Writes a file with the next file time.
    pub fn put(&self, path: &str, body: &str) -> i64 {
        let mtime = self.next_time();
        self.write(path, body, mtime);
        mtime
    }

    pub fn write_bytes(&self, path: &LibPath, body: &[u8], mtime_ns: i64) {
        let mut inner = self.shared.inner.lock();
        if let Some(parent) = path.parent() {
            MemFs::mkdirs(&mut inner, &parent);
        }
        inner.tick += 1_000_000;
        let now = inner.tick;
        let existing = inner.nodes.get(path).cloned();
        let (ino, birth, created) = match &existing {
            Some(node) => (node.ino, node.birth_ns, false),
            None => {
                let ino = MemFs::ino_for(&mut inner, path);
                (ino, inner.births.then_some(now), true)
            }
        };
        inner.nodes.insert(
            path.clone(),
            Node {
                kind: Kind::File(Arc::new(body.to_vec())),
                mtime_ns,
                ctime_ns: now,
                birth_ns: birth,
                ino,
            },
        );
        if created {
            MemFs::emit(&inner, FsEventKind::Create, path);
        } else {
            MemFs::emit(&inner, FsEventKind::ModifyData, path);
        }
        MemFs::emit(&inner, FsEventKind::CloseWrite, path);
    }

    /// Sets a file's modification time (a `touch -d`), moving its change time.
    pub fn set_mtime(&self, path: &str, mtime_ns: i64) {
        let mut inner = self.shared.inner.lock();
        inner.tick += 1_000_000;
        let now = inner.tick;
        let path = LibPath::from_text(path);
        let node = inner.nodes.get_mut(&path).expect("the file is there");
        node.mtime_ns = mtime_ns;
        node.ctime_ns = now;
        MemFs::emit(&inner, FsEventKind::ModifyMetadata, &path);
    }

    pub fn symlink(&self, path: &str, target: &str) {
        let mut inner = self.shared.inner.lock();
        let path = LibPath::from_text(path);
        if let Some(parent) = path.parent() {
            MemFs::mkdirs(&mut inner, &parent);
        }
        inner.tick += 1_000_000;
        let now = inner.tick;
        let ino = MemFs::ino_for(&mut inner, &path);
        inner.nodes.insert(
            path.clone(),
            Node {
                kind: Kind::Symlink(LibPath::from_text(target)),
                mtime_ns: now,
                ctime_ns: now,
                birth_ns: None,
                ino,
            },
        );
        MemFs::emit(&inner, FsEventKind::Create, &path);
    }

    /// Renames a file or a folder with everything under it; the stat is kept but the change
    /// time (and, under path-hash inodes, the inode).
    pub fn rename(&self, from: &str, to: &str) {
        let from = LibPath::from_text(from);
        let to = LibPath::from_text(to);
        let mut inner = self.shared.inner.lock();
        if let Some(parent) = to.parent() {
            MemFs::mkdirs(&mut inner, &parent);
        }
        inner.tick += 1_000_000;
        let now = inner.tick;
        let moving: Vec<LibPath> = inner
            .nodes
            .keys()
            .filter(|path| *path == &from || path.starts_with(&from))
            .cloned()
            .collect();
        assert!(!moving.is_empty(), "nothing at {}", from.display());
        let mut moved = Vec::new();
        for path in moving {
            let mut node = inner.nodes.remove(&path).expect("listed");
            let rest = path.strip_prefix(&from).expect("under from");
            let target = if rest.is_root() {
                to.clone()
            } else {
                to.join(&rest)
            };
            if path == from {
                node.ctime_ns = now;
            }
            if inner.inodes == InodeMode::PathHash {
                node.ino = path_hash(&target);
            }
            moved.push((target, node));
        }
        let watched_moving: Vec<LibPath> = inner
            .watched
            .iter()
            .filter(|w| *w == &from || w.starts_with(&from))
            .cloned()
            .collect();
        for path in watched_moving {
            inner.watched.remove(&path);
            let rest = path.strip_prefix(&from).expect("under from");
            inner.watched.insert(if rest.is_root() {
                to.clone()
            } else {
                to.join(&rest)
            });
        }
        inner.nodes.extend(moved);
        MemFs::emit(&inner, FsEventKind::ModifyName, &from);
        MemFs::emit(&inner, FsEventKind::ModifyName, &to);
    }

    /// Copies a file: a new file with the same body and modification time.
    pub fn copy(&self, from: &str, to: &str) {
        let (body, mtime) = {
            let inner = self.shared.inner.lock();
            let node = inner
                .nodes
                .get(&LibPath::from_text(from))
                .expect("the file is there");
            let Kind::File(body) = &node.kind else {
                panic!("not a file: {from}");
            };
            (Arc::clone(body), node.mtime_ns)
        };
        self.write_bytes(&LibPath::from_text(to), &body, mtime);
    }

    /// Removes a file, or a folder with everything under it.
    pub fn remove(&self, path: &str) {
        let path = LibPath::from_text(path);
        let mut inner = self.shared.inner.lock();
        let mut gone: Vec<LibPath> = inner
            .nodes
            .keys()
            .filter(|p| *p == &path || p.starts_with(&path))
            .cloned()
            .collect();
        assert!(!gone.is_empty(), "nothing at {}", path.display());
        gone.sort_by(|a, b| b.cmp(a));
        for p in &gone {
            inner.nodes.remove(p);
            MemFs::emit(&inner, FsEventKind::Remove, p);
        }
        inner.watched.retain(|w| !(w == &path || w.starts_with(&path)));
    }

    pub fn exists(&self, path: &str) -> bool {
        self.shared
            .inner
            .lock()
            .nodes
            .contains_key(&LibPath::from_text(path))
    }

    pub fn body_of(&self, path: &str) -> String {
        let inner = self.shared.inner.lock();
        match &inner.nodes.get(&LibPath::from_text(path)).expect("there").kind {
            Kind::File(body) => String::from_utf8_lossy(body).into_owned(),
            _ => panic!("not a file: {path}"),
        }
    }

    /// The stat, uncounted (for tests).
    pub fn stat_of(&self, path: &str) -> FsStat {
        let inner = self.shared.inner.lock();
        let path = LibPath::from_text(path);
        MemFs::stat_node(&inner, &path, inner.nodes.get(&path).expect("there"))
    }

    fn stat_node(inner: &Inner, _path: &LibPath, node: &Node) -> FsStat {
        let (kind, size) = match &node.kind {
            Kind::File(body) => (FsKind::File, body.len() as u64),
            Kind::Dir => (FsKind::Dir, 0),
            Kind::Symlink(_) => (FsKind::Symlink, 0),
        };
        FsStat {
            kind,
            size,
            mtime_ns: node.mtime_ns,
            ctime_ns: node.ctime_ns,
            birth_ns: node.birth_ns,
            dev: inner.dev,
            ino: node.ino,
        }
    }

    /// Waits while the path is hung, then applies a fault if one is set.
    fn enter(&self, path: &LibPath, op: Op) -> io::Result<parking_lot::MutexGuard<'_, Inner>> {
        let mut inner = self.shared.inner.lock();
        while inner.hang_everything || inner.hung.iter().any(|h| h == path || path.starts_with(h)) {
            self.shared.released.wait(&mut inner);
        }
        match op {
            Op::List => inner.counters.lists += 1,
            Op::Stat => inner.counters.stats += 1,
            Op::Open => inner.counters.opens += 1,
            Op::Read => inner.counters.reads += 1,
            Op::Watch => inner.counters.watches += 1,
        }
        if let Some(index) = inner
            .faults
            .iter()
            .position(|fault| fault.op == op && (&fault.path == path || path.starts_with(&fault.path)))
        {
            let error = inner.faults[index].error;
            if let Some(times) = &mut inner.faults[index].times {
                *times -= 1;
                if *times == 0 {
                    inner.faults.remove(index);
                }
            }
            return Err(io::Error::new(error, format!("injected {error:?}")));
        }
        Ok(inner)
    }

    fn resolve(inner: &Inner, path: &LibPath) -> io::Result<LibPath> {
        let mut at = path.clone();
        for _ in 0..40 {
            match inner.nodes.get(&at).map(|node| &node.kind) {
                Some(Kind::Symlink(target)) => at = target.clone(),
                Some(_) => return Ok(at),
                None => {
                    // A symlink in a parent folder.
                    let mut prefix = at.parent();
                    let mut found = None;
                    while let Some(p) = prefix {
                        if p.is_root() {
                            break;
                        }
                        if let Some(Kind::Symlink(target)) = inner.nodes.get(&p).map(|n| &n.kind) {
                            found = Some((p.clone(), target.clone()));
                            break;
                        }
                        prefix = p.parent();
                    }
                    let Some((link, target)) = found else {
                        return Err(io::Error::from(io::ErrorKind::NotFound));
                    };
                    let rest = at.strip_prefix(&link).expect("under the link");
                    at = target.join(&rest);
                }
            }
        }
        Err(io::Error::other("too many levels of symbolic links"))
    }
}

struct MemFile {
    fs: MemFs,
    path: LibPath,
    body: Arc<Vec<u8>>,
    stat: FsStat,
    pos: u64,
}

impl Read for MemFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut inner = self.fs.enter(&self.path, Op::Read)?;
        let start = (self.pos as usize).min(self.body.len());
        let count = buf.len().min(self.body.len() - start);
        buf[..count].copy_from_slice(&self.body[start..start + count]);
        self.pos += count as u64;
        inner.counters.bytes += count as u64;
        Ok(count)
    }
}

impl Seek for MemFile {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let target = match to {
            SeekFrom::Start(at) => i128::from(at),
            SeekFrom::End(delta) => self.body.len() as i128 + i128::from(delta),
            SeekFrom::Current(delta) => i128::from(self.pos) + i128::from(delta),
        };
        self.pos = u64::try_from(target).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        Ok(self.pos)
    }
}

impl FsFile for MemFile {
    fn stat(&self) -> io::Result<FsStat> {
        let _inner = self.fs.enter(&self.path, Op::Stat)?;
        Ok(self.stat)
    }
}

impl RootFs for MemFs {
    fn list(&self, dir: &LibPath) -> io::Result<Vec<FsEntry>> {
        let inner = self.enter(dir, Op::List)?;
        let target = MemFs::resolve(&inner, dir)?;
        match inner.nodes.get(&target).map(|node| &node.kind) {
            Some(Kind::Dir) => {}
            Some(_) => return Err(io::Error::from(io::ErrorKind::NotADirectory)),
            None => return Err(io::Error::from(io::ErrorKind::NotFound)),
        }
        let mut entries = Vec::new();
        for (path, node) in inner.nodes.range(target.clone()..) {
            if path == &target {
                continue;
            }
            if !path.starts_with(&target) {
                break;
            }
            if path.parent().as_ref() != Some(&target) {
                continue;
            }
            entries.push(FsEntry {
                name: LibPath::from_bytes(path.file_name().to_vec()),
                kind: Some(match node.kind {
                    Kind::File(_) => FsKind::File,
                    Kind::Dir => FsKind::Dir,
                    Kind::Symlink(_) => FsKind::Symlink,
                }),
                stat: None,
            });
        }
        Ok(entries)
    }

    fn stat(&self, path: &LibPath) -> io::Result<FsStat> {
        let inner = self.enter(path, Op::Stat)?;
        let target = MemFs::resolve(&inner, path)?;
        let node = inner.nodes.get(&target).ok_or(io::ErrorKind::NotFound)?;
        Ok(MemFs::stat_node(&inner, &target, node))
    }

    fn lstat(&self, path: &LibPath) -> io::Result<FsStat> {
        let inner = self.enter(path, Op::Stat)?;
        let node = inner.nodes.get(path).ok_or(io::ErrorKind::NotFound)?;
        Ok(MemFs::stat_node(&inner, path, node))
    }

    fn open(&self, path: &LibPath) -> io::Result<Box<dyn FsFile>> {
        let inner = self.enter(path, Op::Open)?;
        let target = MemFs::resolve(&inner, path)?;
        let node = inner.nodes.get(&target).ok_or(io::ErrorKind::NotFound)?;
        let Kind::File(body) = &node.kind else {
            return Err(io::Error::from(io::ErrorKind::IsADirectory));
        };
        let stat = MemFs::stat_node(&inner, &target, node);
        let body = Arc::clone(body);
        drop(inner);
        Ok(Box::new(MemFile {
            fs: self.clone(),
            path: path.clone(),
            body,
            stat,
            pos: 0,
        }))
    }

    fn watch(&self, dir: &LibPath) -> io::Result<()> {
        let mut inner = self.enter(dir, Op::Watch)?;
        if let Some(limit) = inner.watch_limit
            && inner.watched.len() >= limit
            && !inner.watched.contains(dir)
        {
            return Err(io::Error::new(io::ErrorKind::StorageFull, "watch limit"));
        }
        inner.watched.insert(dir.clone());
        Ok(())
    }

    fn mount_facts(&self) -> io::Result<MountFacts> {
        let inner = self.shared.inner.lock();
        Ok(MountFacts {
            fs_type: "memfs".to_owned(),
            inodes_kept_across_renames: inner.inodes == InodeMode::Kept,
            birth_times: inner.births,
        })
    }
}
