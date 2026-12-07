//! Generations of the library database, wherever an owner file keeps the store (every folder that is not a local
//! disk, and any folder where the lock call failed).
//!
//! There a server that takes the store over from a stopped one cannot fence a commit the stopped server
//! already has under way. So it never writes the file that server had open: it copies that generation to a new one
//! (`library.<n>.db`), checks the copy, records it in `library.gen`, and only then writes. A late commit of the
//! stopped server lands in the old generation, which no server opens again.
//!
//! - **Names.** Generation 0 is the name the store was opened with, so a folder that never needed a copy keeps its
//!   file. A copy is written under a temporary name that carries the copier's instance and gets its final name only
//!   after it passed its check, so a final name always holds a checked copy.
//! - **The record comes first.** With no `library.gen` the live generation is 0, and numbered files in the folder are
//!   neither opened nor removed: a numbered name is trusted only beside a record this program wrote. Before its first
//!   copy a server writes `library.gen` naming the current generation, so a finished copy always has a record beside
//!   it.
//! - **The live generation**, once a record exists, is the higher of the number in `library.gen` and the highest
//!   final name in the folder, so a copier that stopped after naming its copy, or a late `library.gen` write of a
//!   stopped copier, never sends the store back to an older generation.
//! - **A new number** is one above every generation named in the folder, unfinished copies included, so two copiers
//!   never share a name.

use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use rusqlite::backup::{Backup, StepResult};
use rusqlite::ffi::ErrorCode;

use crate::conn;
use crate::host::{FileStamp, StoreHost};

/// The files SQLite keeps beside a database file.
pub(crate) const COMPANIONS: [&str; 3] = ["-wal", "-shm", "-journal"];

/// The first line of `library.gen`.
const GEN_HEAD: &str = "octo-store-generation 1";

/// The file names of one store's generations.
#[derive(Debug, Clone)]
pub(crate) struct Names {
    base: String,
    stem: String,
    ext: Option<String>,
}

impl Names {
    pub(crate) fn new(db_name: &str) -> Names {
        let (stem, ext) = match db_name.rsplit_once('.') {
            Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => {
                (stem.to_string(), Some(ext.to_string()))
            }
            _ => (db_name.to_string(), None),
        };
        Names {
            base: db_name.to_string(),
            stem,
            ext,
        }
    }

    /// The file of `generation`: the opened name for 0, `<stem>.<n>.<ext>` after it.
    pub(crate) fn file(&self, generation: u64) -> String {
        if generation == 0 {
            return self.base.clone();
        }
        match &self.ext {
            Some(ext) => format!("{}.{generation}.{ext}", self.stem),
            None => format!("{}.{generation}", self.stem),
        }
    }

    /// `<stem>.gen`, which records the live generation.
    pub(crate) fn gen_file(&self) -> String {
        format!("{}.gen", self.stem)
    }

    fn gen_temp_prefix(&self) -> String {
        format!("{}.tmp.", self.gen_file())
    }

    /// The temporary name a server writes `library.gen` under.
    pub(crate) fn gen_temp(&self, instance: &str) -> String {
        format!("{}{instance}", self.gen_temp_prefix())
    }

    /// The temporary name a server copies `generation` under.
    pub(crate) fn copy_temp(&self, generation: u64, instance: &str) -> String {
        format!("{}.copy.{instance}", self.file(generation))
    }

    /// The generation a finished database file (not a companion) holds.
    pub(crate) fn finished(&self, name: &str) -> Option<u64> {
        if name == self.base {
            return Some(0);
        }
        let rest = name.strip_prefix(self.stem.as_str())?.strip_prefix('.')?;
        let digits = match &self.ext {
            Some(ext) => rest.strip_suffix(ext.as_str())?.strip_suffix('.')?,
            None => rest,
        };
        if digits.is_empty() || digits.starts_with('0') || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        digits.parse().ok()
    }

    /// The generation a database file or one of its companions belongs to.
    pub(crate) fn generation_of(&self, name: &str) -> Option<u64> {
        let core = COMPANIONS
            .iter()
            .find_map(|end| name.strip_suffix(end))
            .unwrap_or(name);
        self.finished(core)
    }

    /// The generation an unfinished copy (or one of its companions) is for, and its copier's instance.
    pub(crate) fn copy_temp_of(&self, name: &str) -> Option<(u64, String)> {
        let (file, rest) = name.rsplit_once(".copy.")?;
        let generation = self.finished(file).filter(|generation| *generation > 0)?;
        let instance = COMPANIONS
            .iter()
            .find_map(|end| rest.strip_suffix(end))
            .unwrap_or(rest);
        (!instance.is_empty()).then(|| (generation, instance.to_string()))
    }

    /// The instance that writes an unfinished `library.gen` record.
    pub(crate) fn gen_temp_of(&self, name: &str) -> Option<String> {
        name.strip_prefix(self.gen_temp_prefix().as_str())
            .filter(|instance| !instance.is_empty())
            .map(str::to_string)
    }
}

/// `path` with `end` after its file name (`-wal`, `-shm`).
pub(crate) fn companion(path: &Path, end: &str) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_default();
    name.push(end);
    path.with_file_name(name)
}

/// The text of `library.gen`.
pub(crate) fn gen_text(generation: u64) -> String {
    format!("{GEN_HEAD}\n{generation}\n")
}

/// The generation a `library.gen` text records.
pub(crate) fn parse_gen(bytes: &[u8]) -> Option<u64> {
    let text = std::str::from_utf8(bytes).ok()?;
    let mut lines = text.lines();
    if lines.next()? != GEN_HEAD {
        return None;
    }
    lines.next()?.trim().parse().ok()
}

/// The generation `library.gen` in `folder` records; None when there is no such file.
pub(crate) fn recorded(host: &dyn StoreHost, folder: &Path, names: &Names) -> io::Result<Option<u64>> {
    let path = folder.join(names.gen_file());
    match host.read(&path) {
        Ok(bytes) => parse_gen(&bytes).map(Some).ok_or_else(|| {
            io::Error::new(
                ErrorKind::InvalidData,
                format!("{} records no generation", path.display()),
            )
        }),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Resolves the live generation SQLite file path for a base store path (e.g. `library.db`),
/// consulting `<stem>.gen` and finished `<stem>.<n>.db` files in the same folder when present.
pub fn resolve_live_generation_path(base_path: &Path) -> std::path::PathBuf {
    let Some(folder) = base_path.parent() else {
        return base_path.to_path_buf();
    };
    let Some(file_name) = base_path.file_name().and_then(|n| n.to_str()) else {
        return base_path.to_path_buf();
    };
    let names = Names::from_db(file_name);
    let gen_path = folder.join(names.gen_file());
    let Ok(bytes) = std::fs::read(&gen_path) else {
        return base_path.to_path_buf();
    };
    let Some(rec) = parse_gen(&bytes) else {
        return base_path.to_path_buf();
    };
    let listing: Vec<String> = std::fs::read_dir(folder)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    let active = live(&names, Some(rec), &listing);
    let candidate = folder.join(names.db_file(active));
    if candidate.is_file() {
        candidate
    } else {
        base_path.to_path_buf()
    }
}

/// The live generation: 0 with no record, whatever numbered files `listing` holds; with one, the higher of the
/// recorded number and the highest finished file in `listing`.
pub(crate) fn live(names: &Names, recorded: Option<u64>, listing: &[String]) -> u64 {
    let Some(recorded) = recorded else {
        return 0;
    };
    listing
        .iter()
        .filter_map(|name| names.finished(name))
        .fold(recorded, u64::max)
}

/// The number for a new generation: one above every generation named in `listing` or recorded.
pub(crate) fn next(names: &Names, recorded: Option<u64>, listing: &[String]) -> u64 {
    listing
        .iter()
        .filter_map(|name| {
            names
                .generation_of(name)
                .or_else(|| names.copy_temp_of(name).map(|(generation, _)| generation))
        })
        .chain(recorded)
        .max()
        .unwrap_or(0)
        + 1
}

/// How a database file and its write-ahead log stand: the header's change counter, both files' size and change
/// time, and the log's header (which a log that starts over rewrites).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Marks {
    db: Option<FileStamp>,
    counter: Vec<u8>,
    wal: Option<FileStamp>,
    wal_head: Vec<u8>,
}

fn head_or_empty(host: &dyn StoreHost, path: &Path, len: usize) -> io::Result<Vec<u8>> {
    match host.head(path, len) {
        Ok(bytes) => Ok(bytes),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

/// The marks of `db` and its write-ahead log.
pub(crate) fn marks(host: &dyn StoreHost, db: &Path) -> io::Result<Marks> {
    let wal = companion(db, "-wal");
    Ok(Marks {
        db: host.stamp(db)?,
        counter: head_or_empty(host, db, 28)?
            .get(24..28)
            .map(<[u8]>::to_vec)
            .unwrap_or_default(),
        wal: host.stamp(&wal)?,
        wal_head: head_or_empty(host, &wal, 32)?,
    })
}

/// SQLite answered that the file is damaged.
pub(crate) fn is_corrupt(e: &rusqlite::Error) -> bool {
    matches!(
        e.sqlite_error_code(),
        Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
    )
}

/// SQLite answered that the disk is full.
pub(crate) fn is_full(e: &rusqlite::Error) -> bool {
    e.sqlite_error_code() == Some(ErrorCode::DiskFull)
}

/// How a copy ended.
pub(crate) enum CopyEnd<S> {
    Done,
    /// The work between two steps stopped it.
    Stopped(S),
    /// The source or the copy was locked.
    Busy,
    Sql(rusqlite::Error),
}

/// A copy of one generation to a temporary file, through SQLite's backup.
pub(crate) struct Copying {
    source: Connection,
    dest: Connection,
}

impl Copying {
    /// Opens the source and the new file. The source is read once here, so its write-ahead log is open before the
    /// caller takes the marks the copy is judged by.
    pub(crate) fn open(
        source: &Path,
        dest: &Path,
        vfs: Option<&str>,
        exclusive: bool,
    ) -> rusqlite::Result<Copying> {
        let source = conn::open_copy_source(source, vfs, exclusive)?;
        let _: i64 = source.query_row("SELECT count(*) FROM sqlite_master", [], |row| row.get(0))?;
        let dest = conn::open_copy_dest(dest, vfs)?;
        Ok(Copying { source, dest })
    }

    /// Copies `step_pages` pages at a time and runs `between` after every step that leaves more. A step that took
    /// longer than one heartbeat interval halves the next ones, so the beats between them keep their pace.
    pub(crate) fn run<S>(
        &mut self,
        step_pages: u32,
        host: &dyn StoreHost,
        interval_ms: u64,
        between: &mut dyn FnMut() -> Result<(), S>,
    ) -> CopyEnd<S> {
        let backup = match Backup::new(&self.source, &mut self.dest) {
            Ok(backup) => backup,
            Err(e) => return CopyEnd::Sql(e),
        };
        let mut pages = step_pages.max(1);
        let mut step: u32 = 0;
        loop {
            step = step.saturating_add(1);
            if let Some(e) = host.copy_step_fault(step) {
                return CopyEnd::Sql(e);
            }
            let started = host.boot_ms();
            match backup.step(i32::try_from(pages).unwrap_or(i32::MAX)) {
                Ok(StepResult::Done) => return CopyEnd::Done,
                Ok(StepResult::More) => {}
                Ok(_) => return CopyEnd::Busy,
                Err(e) => return CopyEnd::Sql(e),
            }
            if host.boot_ms().saturating_sub(started) > interval_ms {
                pages = (pages / 2).max(1);
            }
            if let Err(stop) = between() {
                return CopyEnd::Stopped(stop);
            }
        }
    }
}
