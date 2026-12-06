//! What the tidy did, one line per change, written and synced to disk BEFORE the change is
//! made. A change nobody wrote down is a change nobody can undo, so a line that cannot be
//! written stops the run. One JSON object per line: a run killed mid-write leaves a torn last
//! line, which costs that one line rather than the whole journal.

use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tracing::warn;

use super::planner::TidyTags;
use super::store::TidyTask;
use crate::services::state_file;

/// Maximum number of tidy runs retained in the journal (newest run always preserved intact).
const MAX_JOURNAL_RUNS: usize = 20;
/// Maximum serialized journal size before older prior runs are compacted on `Begin`.
const MAX_JOURNAL_BYTES: usize = 16 * 1024 * 1024;

/// One change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum TidyJournalEntry {
    /// A run is about to change the library: what it is, so Undo says what it puts back. Fields
    /// this Octo does not know (an `album` of earlier lines) are read past.
    Begin {
        run: String,
        task: TidyTask,
        at: DateTime<Utc>,
    },
    /// A file's artist tags are about to be rewritten.
    Tags {
        path: String,
        before: TidyTags,
        after: TidyTags,
        run: String,
        at: DateTime<Utc>,
    },
    /// The file as the rewrite left it: a move only goes ahead while it is still exactly this.
    Stamp {
        path: String,
        size: u64,
        modified: DateTime<Utc>,
        run: String,
    },
    /// A folder (or, with `file`, one file; with `pool`, a family pool file and every member's
    /// link to it) is about to move.
    Move {
        from: String,
        to: String,
        run: String,
        at: DateTime<Utc>,
        #[serde(default)]
        file: bool,
        #[serde(default)]
        pool: bool,
    },
    /// A cover is about to be copied into a folder an album moved into.
    Copy {
        from: String,
        to: String,
        run: String,
        at: DateTime<Utc>,
    },
    /// A playlist file is about to be rewritten; its text before.
    Playlist {
        path: String,
        before: String,
        run: String,
        at: DateTime<Utc>,
    },
}

impl TidyJournalEntry {
    pub fn run(&self) -> &str {
        match self {
            TidyJournalEntry::Begin { run, .. }
            | TidyJournalEntry::Tags { run, .. }
            | TidyJournalEntry::Stamp { run, .. }
            | TidyJournalEntry::Move { run, .. }
            | TidyJournalEntry::Copy { run, .. }
            | TidyJournalEntry::Playlist { run, .. } => run,
        }
    }
}

/// The journal. With no path it lives in memory (tests).
pub struct TidyJournal {
    path: Option<PathBuf>,
    memory: Mutex<Vec<TidyJournalEntry>>,
    lock: Mutex<()>,
    /// Cached `(run, task)` of the newest entry (`None` = uncached, `Some(None)` = empty journal).
    /// Lock order: `self.lock -> self.memory`, `self.lock -> self.last_run_meta` (never nested together).
    last_run_meta: Mutex<Option<Option<(String, TidyTask)>>>,
    /// Tests: every write fails, as on a full or read-only disk.
    refuse_writes: AtomicBool,
}

impl TidyJournal {
    pub fn new(path: Option<PathBuf>) -> Self {
        Self {
            path,
            memory: Mutex::new(Vec::new()),
            lock: Mutex::new(()),
            last_run_meta: Mutex::new(None),
            refuse_writes: AtomicBool::new(false),
        }
    }

    /// Tests: make every later write fail.
    pub fn refuse_writes(&self) {
        self.refuse_writes.store(true, Ordering::SeqCst);
    }

    /// Whether there is anything to undo.
    pub fn exists(&self) -> bool {
        match &self.path {
            None => !self.memory.lock().is_empty(),
            Some(path) => std::fs::metadata(path).is_ok_and(|meta| meta.len() > 0),
        }
    }

    /// Record one change and sync it to disk. An error means the change must not be made.
    pub fn append(&self, entry: &TidyJournalEntry) -> io::Result<()> {
        if self.refuse_writes.load(Ordering::SeqCst) {
            return Err(io::Error::other("the journal refuses writes"));
        }
        let _guard = self.lock.lock();
        if matches!(entry, TidyJournalEntry::Begin { .. }) {
            self.compact_prior_runs_unlocked();
        }
        match &self.path {
            None => {
                self.memory.lock().push(entry.clone());
            }
            Some(path) => {
                if let Some(dir) = path.parent() {
                    std::fs::create_dir_all(dir)?;
                }
                let mut file = std::fs::OpenOptions::new()
                    .create(true)
                    .read(true)
                    .append(true)
                    .open(path)?;
                let mut line = String::new();
                // A torn last line gets its own line ended first, so this entry is never joined to it.
                if file.metadata()?.len() > 0 {
                    let mut last = [0u8; 1];
                    file.seek(SeekFrom::End(-1))?;
                    file.read_exact(&mut last)?;
                    if last[0] != b'\n' {
                        line.push('\n');
                    }
                }
                line.push_str(&serde_json::to_string(entry).map_err(io::Error::other)?);
                line.push('\n');
                file.write_all(line.as_bytes())?;
                file.sync_all()?;
            }
        }
        match entry {
            TidyJournalEntry::Begin { run, task, .. } => {
                *self.last_run_meta.lock() = Some(Some((run.clone(), *task)));
            }
            other => {
                let mut meta = self.last_run_meta.lock();
                let same_run = matches!(
                    meta.as_ref(),
                    Some(Some((cached_run, _))) if cached_run == other.run()
                );
                if !same_run {
                    *meta = None;
                }
            }
        }
        Ok(())
    }

    /// Every entry, oldest first. A line that does not read (a torn last line) is skipped.
    pub fn read_all(&self) -> Vec<TidyJournalEntry> {
        let _guard = self.lock.lock();
        self.read_all_unlocked()
    }

    fn read_all_unlocked(&self) -> Vec<TidyJournalEntry> {
        let Some(path) = &self.path else {
            return self.memory.lock().clone();
        };
        let text = match state_file::read_text(path) {
            Ok(Some(text)) => text,
            Ok(None) => return Vec::new(),
            Err(error) => {
                warn!("tidy journal could not be read: {error}");
                return Vec::new();
            }
        };
        let mut skipped = 0;
        let entries: Vec<TidyJournalEntry> = text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .filter_map(|line| match serde_json::from_str(line) {
                Ok(entry) => Some(entry),
                Err(_) => {
                    skipped += 1;
                    None
                }
            })
            .collect();
        if skipped > 0 {
            warn!("tidy journal had {skipped} unreadable line(s), skipped");
        }
        entries
    }

    fn rewrite_unlocked(&self, oldest_first: &[TidyJournalEntry]) -> io::Result<()> {
        let Some(path) = &self.path else {
            *self.memory.lock() = oldest_first.to_vec();
            return Ok(());
        };
        if oldest_first.is_empty() {
            return match std::fs::remove_file(path) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
                _ => Ok(()),
            };
        }
        let mut text = String::new();
        for entry in oldest_first {
            text.push_str(&serde_json::to_string(entry).map_err(io::Error::other)?);
            text.push('\n');
        }
        state_file::write_atomic(path, text.as_bytes())
    }

    /// Trims oldest prior runs before a new `Begin` entry so at most `MAX_JOURNAL_RUNS - 1`
    /// prior runs and `MAX_JOURNAL_BYTES` remain (keeping at least 1 prior run intact if a single
    /// run exceeds the byte limit). Rewrite errors are best-effort so appending `Begin` proceeds.
    fn compact_prior_runs_unlocked(&self) {
        let entries = self.read_all_unlocked();
        if entries.is_empty() {
            return;
        }
        let mut run_order: Vec<String> = Vec::new();
        let mut run_bytes: HashMap<String, usize> = HashMap::new();
        let mut total_bytes: usize = 0;
        for entry in &entries {
            let run = entry.run();
            let size = serde_json::to_string(entry).map_or(0, |line| line.len() + 1);
            total_bytes = total_bytes.saturating_add(size);
            *run_bytes.entry(run.to_string()).or_default() += size;
            if let Some(pos) = run_order.iter().position(|r| r == run) {
                let moved = run_order.remove(pos);
                run_order.push(moved);
            } else {
                run_order.push(run.to_string());
            }
        }
        let max_prior_runs = MAX_JOURNAL_RUNS.saturating_sub(1);
        let mut dropped = false;
        while run_order.len() > max_prior_runs || (total_bytes > MAX_JOURNAL_BYTES && run_order.len() > 1) {
            let oldest = run_order.remove(0);
            total_bytes = total_bytes.saturating_sub(run_bytes.get(&oldest).copied().unwrap_or(0));
            dropped = true;
        }
        if !dropped {
            return;
        }
        let keep: HashSet<String> = run_order.into_iter().collect();
        let kept: Vec<TidyJournalEntry> = entries
            .into_iter()
            .filter(|entry| keep.contains(entry.run()))
            .collect();
        if let Err(error) = self.rewrite_unlocked(&kept) {
            warn!("tidy journal could not be compacted before new run: {error}");
        }
    }

    fn cached_last_run_meta(&self) -> Option<(String, TidyTask)> {
        if let Some(cached) = self.last_run_meta.lock().clone() {
            return cached;
        }
        let _guard = self.lock.lock();
        if let Some(cached) = self.last_run_meta.lock().clone() {
            return cached;
        }
        let entries = self.read_all_unlocked();
        let computed = compute_last_run_meta(&entries);
        *self.last_run_meta.lock() = Some(computed.clone());
        computed
    }

    /// The run of the newest entry: what Undo puts back unless asked for everything.
    pub fn last_run(&self) -> Option<String> {
        self.cached_last_run_meta().map(|(run, _)| run)
    }

    /// What the newest run did, by its first entry: a run journaled before the File layout task
    /// was the Artists task's.
    pub fn last_run_task(&self) -> Option<TidyTask> {
        self.cached_last_run_meta().map(|(_, task)| task)
    }
}

fn compute_last_run_meta(entries: &[TidyJournalEntry]) -> Option<(String, TidyTask)> {
    let run = entries.last()?.run().to_string();
    Some((run.clone(), task_of(entries, &run)))
}

/// The task of `run`, from its Begin entry; Artists when it has none.
pub fn task_of(entries: &[TidyJournalEntry], run: &str) -> TidyTask {
    entries
        .iter()
        .find_map(|entry| match entry {
            TidyJournalEntry::Begin { run: of, task, .. } if of == run => Some(*task),
            _ => None,
        })
        .unwrap_or_default()
}

impl TidyJournal {
    /// Replace the journal with these entries, oldest first: what an undo could not put back
    /// stays undoable. Written to a temporary file and moved into place.
    pub fn rewrite(&self, oldest_first: &[TidyJournalEntry]) -> io::Result<()> {
        let _guard = self.lock.lock();
        self.rewrite_unlocked(oldest_first)?;
        *self.last_run_meta.lock() = Some(compute_last_run_meta(oldest_first));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tags(at: &str) -> TidyJournalEntry {
        TidyJournalEntry::Tags {
            path: at.to_string(),
            before: TidyTags {
                artist: vec!["Beyonce".into()],
                ..TidyTags::default()
            },
            after: TidyTags {
                artist: vec!["Beyonc\u{e9}".into()],
                artists: vec!["Beyonc\u{e9}".into(), "Jay-Z".into()],
                ..TidyTags::default()
            },
            run: "r1".into(),
            at: Utc::now(),
        }
    }

    #[test]
    fn a_torn_last_line_is_skipped_not_fatal() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("tidy-journal.jsonl");
        let journal = TidyJournal::new(Some(path.clone()));
        journal.append(&tags("/m/a.flac")).expect("written");
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .and_then(|mut file| file.write_all(b"{\"kind\":\"tags\",\"path\":\"/m/c.fl"))
            .expect("torn");

        let entries = journal.read_all();
        assert_eq!(entries.len(), 1);
        assert!(matches!(&entries[0], TidyJournalEntry::Tags { path, .. } if path == "/m/a.flac"));
    }

    #[test]
    fn an_entry_after_a_torn_last_line_is_written_on_a_line_of_its_own() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("tidy-journal.jsonl");
        let journal = TidyJournal::new(Some(path.clone()));
        journal.append(&tags("/m/a.flac")).expect("written");
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .and_then(|mut file| file.write_all(b"{\"kind\":\"tags\",\"path\":\"/m/c.fl"))
            .expect("torn");

        journal.append(&tags("/m/b.flac")).expect("written");

        let paths: Vec<String> = journal
            .read_all()
            .into_iter()
            .filter_map(|entry| match entry {
                TidyJournalEntry::Tags { path, .. } => Some(path),
                _ => None,
            })
            .collect();
        assert_eq!(paths, ["/m/a.flac", "/m/b.flac"]);
    }

    #[test]
    fn tags_round_trip_and_the_last_run_is_the_newest() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let journal = TidyJournal::new(Some(dir.path().join("j.jsonl")));
        let first = tags("/m/a.flac");
        let second = TidyJournalEntry::Move {
            from: "/m/A".into(),
            to: "/m/B".into(),
            run: "r2".into(),
            at: Utc::now(),
            file: false,
            pool: false,
        };
        journal.append(&first).expect("written");
        journal.append(&second).expect("written");

        let back = TidyJournal::new(Some(dir.path().join("j.jsonl"))).read_all();
        assert_eq!(back.len(), 2);
        assert_eq!(back[0].run(), "r1");
        assert_eq!(journal.last_run().as_deref(), Some("r2"));

        journal.rewrite(&[]).expect("emptied");
        assert!(!journal.exists());
    }

    /// A Begin line that names an album, as earlier lines did, reads back with its run and task.
    #[test]
    fn a_begin_line_naming_an_album_reads_back() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("tidy-journal.jsonl");
        std::fs::write(
            &path,
            "{\"kind\":\"begin\",\"run\":\"r1\",\"task\":\"FileLayout\",\"album\":\"/m/A/One\",\"at\":\"2026-11-01T00:00:00Z\"}\n",
        )
        .expect("written");

        let journal = TidyJournal::new(Some(path));

        assert!(matches!(
            &journal.read_all()[..],
            [TidyJournalEntry::Begin { run, task: TidyTask::FileLayout, .. }] if run == "r1"
        ));
        assert_eq!(journal.last_run_task(), Some(TidyTask::FileLayout));
    }

    #[test]
    fn a_journal_that_cannot_be_written_says_so() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let blocker = dir.path().join("not-a-folder");
        std::fs::write(&blocker, "").expect("written");
        let journal = TidyJournal::new(Some(blocker.join("j.jsonl")));
        assert!(journal.append(&tags("/m/a.flac")).is_err());
        assert!(!journal.exists());
    }

    fn begin_entry(run: &str, task: TidyTask) -> TidyJournalEntry {
        TidyJournalEntry::Begin {
            run: run.to_string(),
            task,
            at: Utc::now(),
        }
    }

    #[test]
    fn appending_many_runs_compacts_disk_and_memory_journals_to_max_runs() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("tidy-journal.jsonl");
        let disk_journal = TidyJournal::new(Some(path.clone()));
        let mem_journal = TidyJournal::new(None);

        for i in 0..30 {
            let run = format!("run-{i:02}");
            let task = if i % 2 == 0 {
                TidyTask::Artists
            } else {
                TidyTask::FileLayout
            };
            let begin = begin_entry(&run, task);
            let mut change = tags(&format!("/m/{i}.flac"));
            if let TidyJournalEntry::Tags { run: r, .. } = &mut change {
                *r = run.clone();
            }
            disk_journal.append(&begin).expect("begin disk");
            disk_journal.append(&change).expect("change disk");
            mem_journal.append(&begin).expect("begin mem");
            mem_journal.append(&change).expect("change mem");
        }

        for journal in [&disk_journal, &mem_journal] {
            let entries = journal.read_all();
            let distinct_runs: Vec<String> = {
                let mut seen = Vec::new();
                for e in &entries {
                    if !seen.iter().any(|r| r == e.run()) {
                        seen.push(e.run().to_string());
                    }
                }
                seen
            };
            assert_eq!(distinct_runs.len(), MAX_JOURNAL_RUNS);
            assert_eq!(distinct_runs.first().map(String::as_str), Some("run-10"));
            assert_eq!(distinct_runs.last().map(String::as_str), Some("run-29"));
            assert_eq!(journal.last_run().as_deref(), Some("run-29"));
            assert_eq!(journal.last_run_task(), Some(TidyTask::FileLayout));
        }

        // Verify disk file itself was compacted (reloading from scratch sees 20 runs).
        let reloaded = TidyJournal::new(Some(path));
        assert_eq!(reloaded.read_all().len(), MAX_JOURNAL_RUNS * 2);
        assert_eq!(reloaded.last_run().as_deref(), Some("run-29"));
        assert_eq!(reloaded.last_run_task(), Some(TidyTask::FileLayout));
    }

    #[test]
    fn last_run_and_task_cache_tracks_append_and_rewrite() {
        let journal = TidyJournal::new(None);
        assert_eq!(journal.last_run(), None);
        assert_eq!(journal.last_run_task(), None);

        journal
            .append(&begin_entry("r1", TidyTask::FileLayout))
            .expect("begin");
        assert_eq!(journal.last_run().as_deref(), Some("r1"));
        assert_eq!(journal.last_run_task(), Some(TidyTask::FileLayout));

        // Same-run entry preserves cached (run, task).
        let mut t1 = tags("/m/a.flac");
        if let TidyJournalEntry::Tags { run, .. } = &mut t1 {
            *run = "r1".into();
        }
        journal.append(&t1).expect("tags");
        assert_eq!(journal.last_run().as_deref(), Some("r1"));
        assert_eq!(journal.last_run_task(), Some(TidyTask::FileLayout));

        // Rewriting to a different run updates the cache immediately.
        journal
            .rewrite(&[begin_entry("r2", TidyTask::Artists)])
            .expect("rewrite");
        assert_eq!(journal.last_run().as_deref(), Some("r2"));
        assert_eq!(journal.last_run_task(), Some(TidyTask::Artists));

        // Rewriting empty clears the cache to Some(None).
        journal.rewrite(&[]).expect("clear");
        assert_eq!(journal.last_run(), None);
        assert_eq!(journal.last_run_task(), None);
    }
}
