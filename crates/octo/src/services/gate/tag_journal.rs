//! Durable tag-write intents and their backups, under Octo's data folder. A record is on disk
//! (fsynced, its folder fsynced) before any music byte changes, and is removed when the write is
//! done.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

/// How a tag write reaches the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Tier {
    /// The tag region rewritten in place, same length.
    Region,
    /// Same length, only differing byte runs below the audio written.
    Runs,
    /// A verified copy renamed onto the path.
    Rename,
    /// The whole file written in place (a hard link outside the libraries).
    InPlace,
}

/// How far a write had gone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Step {
    /// The intent is recorded; the music file is unchanged.
    Begun,
    /// The backup is on disk and fsynced.
    BackedUp,
    /// The copy was renamed onto the path; other links may still need repointing.
    Renamed,
}

/// One write's intent: enough for start-up recovery to finish or undo it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagIntent {
    pub tier: Tier,
    pub run: String,
    pub path: PathBuf,
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    /// The staged copy (tiers Rename and InPlace).
    pub temp: Option<PathBuf>,
    /// Other library paths that are hard links to the same file.
    pub links: Vec<PathBuf>,
    /// Byte runs as `(offset, length)` written in place (tiers Region and Runs).
    pub runs: Vec<(u64, u64)>,
    pub step: Step,
    /// The staged copy's (dev, ino) once it is made (tier Rename); recovery repoints a path
    /// only while it still holds this file. `None` in an intent recorded without it.
    #[serde(default)]
    pub temp_dev: Option<u64>,
    #[serde(default)]
    pub temp_ino: Option<u64>,
}

/// Where tag-write intents are kept. L1 keeps them as files; L2 keeps them as `edit_file` rows.
pub trait TagJournal: Send + Sync {
    /// Records a new intent durably and answers its key.
    fn begin(&self, intent: &TagIntent) -> io::Result<u64>;
    /// Records the intent of a staged edit copy, which the edit's own intent follows while it is
    /// still open. A journal that keeps one intent per edited item keeps this one apart.
    fn begin_copy(&self, intent: &TagIntent) -> io::Result<u64> {
        self.begin(intent)
    }
    /// Moves a recorded intent to `step`, durably.
    fn step(&self, key: u64, step: Step) -> io::Result<()>;
    /// Removes a finished intent and its backups.
    fn done(&self, key: u64) -> io::Result<()>;
    /// Every intent still recorded, oldest first.
    fn open_intents(&self) -> io::Result<Vec<(u64, TagIntent)>>;
    /// Writes a backup for `key` durably; `suffix` is `region` or `orig`.
    fn write_backup(&self, key: u64, suffix: &str, bytes: &mut dyn io::Read) -> io::Result<()>;
    /// Opens a backup for reading.
    fn read_backup(&self, key: u64, suffix: &str) -> io::Result<fs::File>;
    /// The folder backups are written in, for the free space check.
    fn backup_dir(&self) -> &Path;

    /// The name of the staged copy a write in `run` makes beside the file whose lock key is `ino`;
    /// `seq` is the funnel's process-unique number, so two keys that collide never share a name.
    fn temp_name(&self, run: &str, ino: u64, seq: u64) -> String {
        format!(".octo-edit-{run}-{ino}-{seq}")
    }
}

/// The L1 journal: one JSON file per intent in `<data>/tag-writes/`, backups in
/// `<data>/edit-runs/<run>/f<key>.<suffix>`.
pub struct FileTagJournal {
    intents: PathBuf,
    runs: PathBuf,
    next: AtomicU64,
}

static JOURNAL_TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn create_unique_temp(dir: &Path, stem: &str) -> io::Result<(PathBuf, fs::File)> {
    let pid = std::process::id();
    let mut last_err = None;
    for _ in 0..8 {
        let seq = JOURNAL_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = dir.join(format!("{stem}.octo-tmp-{pid}-{seq}.tmp"));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
        {
            Ok(file) => return Ok((tmp_path, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                last_err = Some(err);
            }
            Err(err) => return Err(err),
        }
    }
    Err(last_err.expect("at least one attempt ran"))
}

fn quarantine_corrupt_intent(path: &Path) {
    let mut corrupt_os = path.as_os_str().to_os_string();
    corrupt_os.push(".corrupt");
    let corrupt = PathBuf::from(corrupt_os);
    if let Err(err) = fs::rename(path, &corrupt) {
        tracing::warn!(
            "Could not quarantine corrupt tag-write intent {} to {}: {err}",
            path.display(),
            corrupt.display()
        );
    }
}

impl FileTagJournal {
    pub fn open(data_dir: &Path) -> io::Result<FileTagJournal> {
        let intents = data_dir.join("tag-writes");
        let runs = data_dir.join("edit-runs");
        fs::create_dir_all(&intents)?;
        fs::create_dir_all(&runs)?;
        let mut last = 0;
        for entry in fs::read_dir(&intents)? {
            let path = entry?.path();
            let name = path.file_name();
            if let Some(key) = name
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_suffix(".json"))
                .and_then(|n| n.parse::<u64>().ok())
            {
                last = last.max(key);
            } else if path.extension().is_some_and(|e| e == "tmp") {
                let _ = fs::remove_file(&path);
            }
        }
        Ok(FileTagJournal {
            intents,
            runs,
            next: AtomicU64::new(last + 1),
        })
    }

    fn record_path(&self, key: u64) -> PathBuf {
        self.intents.join(format!("{key}.json"))
    }

    /// A backup's path. The `f` keeps these apart from the edit journal's `<pk>` backups, which
    /// share the run folder.
    fn backup_path(&self, run: &str, key: u64, suffix: &str) -> PathBuf {
        self.runs.join(run).join(format!("f{key}.{suffix}"))
    }

    fn run_of(&self, key: u64) -> io::Result<String> {
        let bytes = fs::read(self.record_path(key))?;
        let intent: TagIntent = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        Ok(intent.run)
    }

    fn write_record(&self, key: u64, intent: &TagIntent) -> io::Result<()> {
        let bytes = serde_json::to_vec(intent).map_err(io::Error::other)?;
        let path = self.record_path(key);
        let (tmp, mut file) = create_unique_temp(&self.intents, &format!("{key}.json"))?;
        if let Err(err) = file.write_all(&bytes).and_then(|()| file.sync_all()) {
            drop(file);
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
        drop(file);
        if let Err(err) = fs::rename(&tmp, &path) {
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
        sync_dir(&self.intents)
    }
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        fs::File::open(dir)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

impl TagJournal for FileTagJournal {
    fn begin(&self, intent: &TagIntent) -> io::Result<u64> {
        let key = self.next.fetch_add(1, Ordering::SeqCst);
        self.write_record(key, intent)?;
        Ok(key)
    }

    fn step(&self, key: u64, step: Step) -> io::Result<()> {
        let bytes = fs::read(self.record_path(key))?;
        let mut intent: TagIntent = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        intent.step = step;
        self.write_record(key, &intent)
    }

    fn done(&self, key: u64) -> io::Result<()> {
        let run = self.run_of(key)?;
        for suffix in ["region", "orig"] {
            match fs::remove_file(self.backup_path(&run, key, suffix)) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
        let run_dir = self.runs.join(&run);
        if fs::read_dir(&run_dir)
            .map(|mut d| d.next().is_none())
            .unwrap_or(false)
        {
            let _ = fs::remove_dir(&run_dir);
        }
        fs::remove_file(self.record_path(key))?;
        sync_dir(&self.intents)
    }

    fn open_intents(&self) -> io::Result<Vec<(u64, TagIntent)>> {
        let mut found = Vec::new();
        for entry in fs::read_dir(&self.intents)? {
            let path = entry?.path();
            let Some(key) = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_suffix(".json"))
                .and_then(|n| n.parse::<u64>().ok())
            else {
                continue;
            };
            let bytes = match fs::read(&path) {
                Ok(bytes) => bytes,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => {
                    tracing::warn!(
                        "Skipping unreadable tag-write intent {}: {err}",
                        path.display()
                    );
                    quarantine_corrupt_intent(&path);
                    continue;
                }
            };
            let intent: TagIntent = match serde_json::from_slice(&bytes) {
                Ok(intent) => intent,
                Err(err) => {
                    tracing::warn!("Skipping corrupt tag-write intent {}: {err}", path.display());
                    quarantine_corrupt_intent(&path);
                    continue;
                }
            };
            found.push((key, intent));
        }
        found.sort_by_key(|(key, _)| *key);
        Ok(found)
    }

    fn write_backup(&self, key: u64, suffix: &str, bytes: &mut dyn io::Read) -> io::Result<()> {
        let run = self.run_of(key)?;
        let dir = self.runs.join(&run);
        fs::create_dir_all(&dir)?;
        let path = self.backup_path(&run, key, suffix);
        let stem = format!("f{key}.{suffix}");
        let (tmp, mut file) = match create_unique_temp(&dir, &stem) {
            Ok(pair) => pair,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                fs::create_dir_all(&dir)?;
                create_unique_temp(&dir, &stem)?
            }
            Err(err) => return Err(err),
        };
        if let Err(err) = io::copy(bytes, &mut file).and_then(|_| file.sync_all()) {
            drop(file);
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
        drop(file);
        if let Err(err) = fs::rename(&tmp, &path) {
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
        sync_dir(&dir)
    }

    fn read_backup(&self, key: u64, suffix: &str) -> io::Result<fs::File> {
        let run = self.run_of(key)?;
        fs::File::open(self.backup_path(&run, key, suffix))
    }

    fn backup_dir(&self) -> &Path {
        &self.runs
    }
}
