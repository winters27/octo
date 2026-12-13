//! Tag-write intents of Manage runs, kept as `edit_file` rows of the library database, and their
//! backups under `<data>/edit-runs/<run>/<pk>.region` and `<pk>.orig`. A run arms its current
//! item before it commits the item's file; every write of a run that armed nothing goes to the
//! file journal. Every method blocks on the library store: the tag funnel calls them on blocking
//! threads only.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use octo_store::rusqlite::{self, Connection, OptionalExtension, params};
use octo_store::{StoreError, WriteCtx, WriteOptions};
use parking_lot::Mutex;

use crate::services::gate::tag_journal::{FileTagJournal, Step, TagIntent, TagJournal, Tier};
use crate::services::library::own_library_api::LibraryStore;
use crate::services::manage::errors::words;

/// The bit that marks a key as an `edit_file` row; the rest of the key is the row's `pk`. File
/// journal keys count up from 1 and never reach it.
pub const EDIT_KEY: u64 = 1 << 63;

/// The key of `edit_file` row `pk`.
pub fn key_of(pk: i64) -> u64 {
    (pk as u64) | EDIT_KEY
}

/// The `edit_file` row a key names, if it names one.
pub fn pk_of(key: u64) -> Option<i64> {
    (key & EDIT_KEY != 0).then_some((key & !EDIT_KEY) as i64)
}

fn tier_name(tier: Tier) -> &'static str {
    match tier {
        Tier::Region => "region",
        Tier::Runs => "runs",
        Tier::Rename => "rename",
        Tier::InPlace => "inplace",
    }
}

fn step_name(step: Step) -> &'static str {
    match step {
        Step::Begun => "begun",
        Step::BackedUp => "backed_up",
        Step::Renamed => "renamed",
    }
}

/// A file id as SQLite's signed integer, bit for bit.
fn stored(value: u64) -> i64 {
    value as i64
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

/// A run id names a folder: letters, digits, `_` and `-` only.
fn checked_run(run: &str) -> io::Result<&str> {
    if !run.is_empty()
        && run
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    {
        Ok(run)
    } else {
        Err(io::Error::other(format!("{run:?} is not a run id")))
    }
}

fn checked_suffix(suffix: &str) -> io::Result<&str> {
    match suffix {
        "region" | "orig" => Ok(suffix),
        other => Err(io::Error::other(format!("{other:?} is not a backup kind"))),
    }
}

#[derive(Clone, Copy, Debug)]
struct Armed {
    pk: i64,
    batched: bool,
}

/// The journal the tag funnel uses in Octo mode.
pub struct EditJournal {
    files: FileTagJournal,
    library: LibraryStore,
    runtime: tokio::runtime::Handle,
    runs: PathBuf,
    armed: Mutex<HashMap<String, Armed>>,
    /// Items of batched runs whose write is finished and whose record waits for the batch commit.
    held: Mutex<HashMap<String, Vec<i64>>>,
    #[cfg(test)]
    durability: Mutex<Vec<bool>>,
}

/// Disarms its item when dropped.
pub struct ArmGuard {
    journal: Arc<EditJournal>,
    run: String,
    pk: i64,
}

impl Drop for ArmGuard {
    fn drop(&mut self) {
        let mut armed = self.journal.armed.lock();
        if armed.get(&self.run).is_some_and(|found| found.pk == self.pk) {
            armed.remove(&self.run);
        }
    }
}

impl EditJournal {
    /// Backups go under `<data_dir>/edit-runs/`, beside the file journal's.
    pub fn open(
        data_dir: &Path,
        files: FileTagJournal,
        library: LibraryStore,
        runtime: tokio::runtime::Handle,
    ) -> io::Result<EditJournal> {
        let runs = crate::services::config_folder::at(data_dir, "edit-runs");
        fs::create_dir_all(&runs)?;
        Ok(EditJournal {
            files,
            library,
            runtime,
            runs,
            armed: Mutex::new(HashMap::new()),
            held: Mutex::new(HashMap::new()),
            #[cfg(test)]
            durability: Mutex::new(Vec::new()),
        })
    }

    /// Arms item `pk` of `run`: the next intent the funnel begins for `run` is that row. A
    /// batched item's record stays open after its write until [`EditJournal::finish_in`] runs
    /// in the batch commit; [`EditJournal::take_held`] lists those items.
    pub fn arm(self: &Arc<Self>, run: &str, pk: i64, batched: bool) -> ArmGuard {
        self.armed.lock().insert(run.to_string(), Armed { pk, batched });
        ArmGuard {
            journal: Arc::clone(self),
            run: run.to_string(),
            pk,
        }
    }

    /// The items of `run` whose writes finished and whose records wait for the batch commit;
    /// the list is emptied.
    pub fn take_held(&self, run: &str) -> Vec<i64> {
        self.held.lock().remove(run).unwrap_or_default()
    }

    /// Item `pk` of `run` ended outside a batch commit. When its write finished and waits in the
    /// list (its record already closed by the caller), it leaves the list and its backups are
    /// removed. An item whose write never finished keeps its backups: its open record still
    /// names them for recovery.
    pub fn drop_held(&self, run: &str, pk: i64) -> io::Result<()> {
        let was_held = {
            let mut held = self.held.lock();
            let found = held.get_mut(run).is_some_and(|pks| {
                let before = pks.len();
                pks.retain(|held_pk| *held_pk != pk);
                pks.len() != before
            });
            if held.get(run).is_some_and(Vec::is_empty) {
                held.remove(run);
            }
            found
        };
        if was_held {
            self.drop_backups(run, &[pk])
        } else {
            Ok(())
        }
    }

    /// Closes item `pk`'s journal record inside the caller's transaction (the batch commit that
    /// also moves the item to `done`).
    pub fn finish_in(conn: &Connection, pk: i64) -> rusqlite::Result<()> {
        conn.execute("UPDATE edit_file SET intent = NULL WHERE pk = ?1", params![pk])?;
        Ok(())
    }

    /// Removes the backups of `pks` and, when nothing else is left in it, the run's folder.
    pub fn drop_backups(&self, run: &str, pks: &[i64]) -> io::Result<()> {
        let dir = self.runs.join(checked_run(run)?);
        for pk in pks {
            for suffix in ["region", "orig"] {
                match fs::remove_file(dir.join(format!("{pk}.{suffix}"))) {
                    Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                    _ => {}
                }
            }
        }
        if fs::read_dir(&dir)
            .map(|mut entries| entries.next().is_none())
            .unwrap_or(false)
        {
            let _ = fs::remove_dir(&dir);
        }
        Ok(())
    }

    /// The folder of one run's backups and kept covers.
    pub fn run_dir(&self, run: &str) -> io::Result<PathBuf> {
        Ok(self.runs.join(checked_run(run)?))
    }

    fn write<T, F>(&self, work: F) -> io::Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut WriteCtx<'_>) -> Result<T, StoreError> + Send + 'static,
    {
        let store = (self.library)().ok_or_else(|| io::Error::other(words::NOT_OPEN))?;
        let options = WriteOptions { durable: true };
        #[cfg(test)]
        self.durability.lock().push(options.durable);
        self.runtime
            .block_on(store.write_with(options, work))
            .map_err(io::Error::other)
    }

    fn read<T, F>(&self, work: F) -> io::Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
    {
        let store = (self.library)().ok_or_else(|| io::Error::other(words::NOT_OPEN))?;
        self.runtime.block_on(store.read(work)).map_err(io::Error::other)
    }

    fn run_of(&self, pk: i64) -> io::Result<String> {
        if let Some(run) = self
            .armed
            .lock()
            .iter()
            .find_map(|(run, armed)| (armed.pk == pk).then(|| run.clone()))
        {
            return Ok(run);
        }
        self.read(move |conn| {
            conn.query_row("SELECT run FROM edit_file WHERE pk = ?1", params![pk], |row| {
                row.get::<_, String>(0)
            })
            .optional()
        })?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("no edit item {pk}")))
    }

    fn intent_of(&self, pk: i64) -> io::Result<TagIntent> {
        let text = self
            .read(move |conn| {
                conn.query_row("SELECT intent FROM edit_file WHERE pk = ?1", params![pk], |row| {
                    row.get::<_, Option<String>>(0)
                })
                .optional()
            })?
            .flatten()
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("no open intent on edit item {pk}"),
                )
            })?;
        serde_json::from_str(&text).map_err(io::Error::other)
    }

    fn backup_path(&self, pk: i64, suffix: &str) -> io::Result<PathBuf> {
        let run = self.run_of(pk)?;
        Ok(self
            .runs
            .join(checked_run(&run)?)
            .join(format!("{pk}.{}", checked_suffix(suffix)?)))
    }

    #[cfg(test)]
    pub(crate) fn durability(&self) -> Vec<bool> {
        self.durability.lock().clone()
    }
}

impl TagJournal for EditJournal {
    fn begin(&self, intent: &TagIntent) -> io::Result<u64> {
        let armed = self.armed.lock().get(&intent.run).copied();
        let Some(armed) = armed else {
            return self.files.begin(intent);
        };
        let pk = armed.pk;
        let text = serde_json::to_string(intent).map_err(io::Error::other)?;
        let links = serde_json::to_string(&intent.links).map_err(io::Error::other)?;
        let (tier, step) = (tier_name(intent.tier), step_name(intent.step));
        let (dev, ino, size) = (stored(intent.dev), stored(intent.ino), stored(intent.size));
        let (new_dev, new_ino) = (intent.temp_dev.map(stored), intent.temp_ino.map(stored));
        let changed = self.write(move |ctx| {
            Ok(ctx.execute(
                "UPDATE edit_file SET state = 'intent', tier = ?1, step = ?2, old_dev = ?3, old_ino = ?4,
                     size = ?5, repoint = ?6, intent = ?7, new_dev = ?9, new_ino = ?10
                 WHERE pk = ?8 AND state IN ('queued', 'intent') AND intent IS NULL",
                params![tier, step, dev, ino, size, links, text, pk, new_dev, new_ino],
            )?)
        })?;
        if changed == 0 {
            return Err(io::Error::other(format!(
                "edit item {pk} is not waiting to be written"
            )));
        }
        Ok(key_of(pk))
    }

    fn begin_copy(&self, intent: &TagIntent) -> io::Result<u64> {
        // The item's row holds the edit's own intent, which follows this one.
        self.files.begin(intent)
    }

    fn step(&self, key: u64, step: Step) -> io::Result<()> {
        let Some(pk) = pk_of(key) else {
            return self.files.step(key, step);
        };
        let mut intent = self.intent_of(pk)?;
        intent.step = step;
        let text = serde_json::to_string(&intent).map_err(io::Error::other)?;
        let name = step_name(step);
        self.write(move |ctx| {
            ctx.execute(
                "UPDATE edit_file SET step = ?1, intent = ?2 WHERE pk = ?3 AND intent IS NOT NULL",
                params![name, text, pk],
            )?;
            Ok(())
        })
    }

    fn done(&self, key: u64) -> io::Result<()> {
        let Some(pk) = pk_of(key) else {
            return self.files.done(key);
        };
        let run = self.run_of(pk)?;
        let batched = self
            .armed
            .lock()
            .get(&run)
            .is_some_and(|armed| armed.batched && armed.pk == pk);
        if batched {
            self.held.lock().entry(run).or_default().push(pk);
            return Ok(());
        }
        // The record closes first: a stop between the two leaves only a stray backup, never an
        // open record whose backup is gone.
        self.write(move |ctx| {
            EditJournal::finish_in(ctx, pk)?;
            Ok(())
        })?;
        self.drop_backups(&run, &[pk])
    }

    fn open_intents(&self) -> io::Result<Vec<(u64, TagIntent)>> {
        let mut found = self.files.open_intents()?;
        let held: HashSet<i64> = self.held.lock().values().flatten().copied().collect();
        let rows: Vec<(i64, String)> = self.read(|conn| {
            let mut statement =
                conn.prepare("SELECT pk, intent FROM edit_file WHERE intent IS NOT NULL ORDER BY pk")?;
            statement
                .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)))?
                .collect()
        })?;
        for (pk, text) in rows {
            if held.contains(&pk) {
                continue;
            }
            let intent: TagIntent = serde_json::from_str(&text).map_err(io::Error::other)?;
            found.push((key_of(pk), intent));
        }
        Ok(found)
    }

    fn write_backup(&self, key: u64, suffix: &str, bytes: &mut dyn Read) -> io::Result<()> {
        let Some(pk) = pk_of(key) else {
            return self.files.write_backup(key, suffix, bytes);
        };
        let path = self.backup_path(pk, suffix)?;
        let dir = path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.runs.clone());
        let fresh = !dir.exists();
        fs::create_dir_all(&dir)?;
        let mut file = fs::File::create(&path)?;
        io::copy(bytes, &mut file)?;
        file.sync_all()?;
        sync_dir(&dir)?;
        if fresh {
            sync_dir(&self.runs)?;
        }
        Ok(())
    }

    fn read_backup(&self, key: u64, suffix: &str) -> io::Result<fs::File> {
        let Some(pk) = pk_of(key) else {
            return self.files.read_backup(key, suffix);
        };
        fs::File::open(self.backup_path(pk, suffix)?)
    }

    fn backup_dir(&self) -> &Path {
        &self.runs
    }

    fn temp_name(&self, run: &str, ino: u64, seq: u64) -> String {
        match self.armed.lock().get(run) {
            Some(armed) => format!(".octo-edit-{run}-{}", armed.pk),
            None => self.files.temp_name(run, ino, seq),
        }
    }
}
