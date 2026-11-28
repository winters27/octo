//! The genre backfill's undo journal (`genre-backfill-journal.jsonl`).

use std::collections::HashMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::{DateTime, Utc};
use octo_core::common::dotnet::is_blank;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

use crate::services::journal_lines::{self, Compacted, JournalLines};
#[cfg(test)]
use crate::services::journal_lines::{JournalPause, PauseHook};
use crate::services::state_file::{self, null_as_default};

/// One changed genre frame. Short property names because this file gets one line per changed
/// file and a whole-library run writes thousands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GenreJournalEntry {
    #[serde(rename = "p", default, deserialize_with = "null_as_default")]
    pub path: String,
    #[serde(rename = "b", default, deserialize_with = "null_as_default")]
    pub before: Vec<String>,
    #[serde(rename = "a", default, deserialize_with = "null_as_default")]
    pub after: Vec<String>,
    #[serde(
        rename = "t",
        with = "octo_core::json::datetime::utc",
        default = "octo_core::json::datetime::min_value"
    )]
    pub at_utc: DateTime<Utc>,
    #[serde(rename = "r", default, deserialize_with = "null_as_default")]
    pub run_id: String,
}

impl GenreJournalEntry {
    pub fn new(
        path: impl Into<String>,
        before: Vec<String>,
        after: Vec<String>,
        at_utc: DateTime<Utc>,
        run_id: impl Into<String>,
    ) -> Self {
        Self {
            path: path.into(),
            before,
            after,
            at_utc,
            run_id: run_id.into(),
        }
    }
}

/// Append-only record of every genre frame the backfill changed, and the only thing that makes
/// an apply reversible in practice rather than in principle.
///
/// One JSON object per line rather than one array, so an interrupted run leaves a readable
/// file instead of an unparseable one, and appending never rewrites what is already there.
/// A torn final line is skipped on read rather than failing the whole journal.
///
/// What this CANNOT undo, and the UI has to say so:
///  - Saving a file's tags rewrites the whole tag block. Anything it does not round-trip was lost
///    on the first save and no amount of journal replay brings it back.
///  - Entries are keyed by path, so a file moved or renamed since the run stays rewritten.
///  - No journal, no undo. /app/config is a bind mount the user may not back up.
pub struct GenreBackfillJournal {
    path: Option<PathBuf>,
    lock: Mutex<()>,
    /// Set once a compaction met a line it could not read, so that is said once.
    unreadable_warned: AtomicBool,
    #[cfg(test)]
    pause_hook: Mutex<Option<PauseHook>>,
    #[cfg(test)]
    fail_read: AtomicBool,
}

impl GenreBackfillJournal {
    /// `path` None (or blank) records nothing.
    pub fn new(path: Option<PathBuf>) -> Self {
        Self {
            path: path.filter(|path| !is_blank(&path.to_string_lossy())),
            lock: Mutex::new(()),
            unreadable_warned: AtomicBool::new(false),
            #[cfg(test)]
            pause_hook: Mutex::new(None),
            #[cfg(test)]
            fail_read: AtomicBool::new(false),
        }
    }

    pub fn exists(&self) -> bool {
        self.path.as_ref().is_some_and(|path| path.exists())
    }

    pub fn append(&self, entry: &GenreJournalEntry) {
        let Some(path) = &self.path else {
            return;
        };
        let line = octo_core::json::to_string(entry) + "\n";
        let appended = {
            let _guard = self.lock.lock();
            path.parent()
                .filter(|dir| !dir.as_os_str().is_empty())
                .map_or(Ok(()), std::fs::create_dir_all)
                .and_then(|()| std::fs::OpenOptions::new().create(true).append(true).open(path))
                .and_then(|mut file| file.write_all(line.as_bytes()))
        };
        if let Err(error) = appended {
            // A journal write that fails costs the undo for that one file. It must never stop
            // the run, but it is a Warning because it silently reduces what can be recovered.
            warn!("genre backfill journal could not record {}: {error}", entry.path);
        }
    }

    /// Newest first, which is the order an undo replays them in: if a file was changed twice,
    /// the oldest entry holds the frame it started with, so the LAST one applied wins.
    pub fn read_all(&self) -> Vec<GenreJournalEntry> {
        let Some(path) = self.path.as_ref().filter(|path| path.exists()) else {
            return Vec::new();
        };

        let mut entries = Vec::new();
        let mut skipped = 0;
        let text = {
            let _guard = self.lock.lock();
            state_file::read_all_text(path)
        };
        let text = match text {
            Ok(text) => text,
            Err(error) => {
                warn!("genre backfill journal could not be read: {error}");
                return entries;
            }
        };
        for line in state_file::lines(&text) {
            if is_blank(line) {
                continue;
            }
            match serde_json::from_str::<Option<GenreJournalEntry>>(line) {
                Ok(Some(entry)) if !entry.path.is_empty() => entries.push(entry),
                Ok(_) => {}
                Err(_) => skipped += 1,
            }
        }

        // A run killed mid-append leaves a partial last line. Skipping it costs the undo for
        // one file; refusing to parse the file would cost the undo for all of them.
        if skipped > 0 {
            warn!("genre backfill journal had {skipped} unreadable line(s), skipped");
        }

        entries.reverse();
        entries
    }

    /// Replace the journal with these entries, oldest first. Used after a partial undo, so what
    /// was not restored stays undoable instead of vanishing with the entries that were. Written
    /// to a temporary file and moved into place, so a crash mid-write leaves the old journal.
    pub fn rewrite(&self, oldest_first: &[GenreJournalEntry]) {
        let Some(path) = &self.path else {
            return;
        };
        if oldest_first.is_empty() {
            self.clear();
            return;
        }

        let written = {
            let _guard = self.lock.lock();
            write_entries(path, oldest_first)
        };
        if let Err(error) = written {
            warn!("genre backfill journal could not be rewritten: {error}");
        }
    }

    /// Follow a folder the library tidy moved, so an undo of a genre run still finds its
    /// files. Answers how many entries followed.
    pub fn move_paths(&self, from: &str, to: &str) -> usize {
        self.move_paths_batch(&[(from.to_string(), to.to_string())])
    }

    /// [`Self::move_paths`] for each `(from, to)` in order, so `a` to `b` then `b` to `c` ends at
    /// `c`, with the journal read and rewritten once under one hold of its lock. Answers how many
    /// entries followed, each move counted on its own; a journal that cannot be read follows
    /// nothing.
    pub fn move_paths_batch(&self, moves: &[(String, String)]) -> usize {
        if moves.is_empty() {
            return 0;
        }
        let Some(path) = &self.path else {
            return 0;
        };
        let _guard = self.lock.lock();
        let mut oldest_first = match self.read_locked(path) {
            Ok(Some(read)) => read.entries,
            Ok(None) => return 0,
            Err(error) => {
                warn!("genre backfill journal could not be read: {error}");
                return 0;
            }
        };
        let mut moved = 0;
        for (from, to) in moves {
            for entry in &mut oldest_first {
                if let Some(now) = octo_core::common::PathHelper::moved_path(&entry.path, from, to) {
                    entry.path = now;
                    moved += 1;
                }
            }
        }
        if moved > 0 {
            #[cfg(test)]
            self.paused_at(JournalPause::Move);
            if let Err(error) = write_entries(path, &oldest_first) {
                warn!("genre backfill journal could not be rewritten: {error}");
            }
        }
        moved
    }

    /// Rewrites the journal with one entry per file: the oldest entry's `before`, which Undo
    /// ends on, with the newest entry's `after`. The lock is held from the read to the write, so
    /// an entry appended or a path a tidy moves meanwhile waits and lands on the rewritten
    /// journal. A journal that cannot be read, holds a line Octo cannot read, or has nothing to
    /// merge is left exactly as it is.
    pub(crate) fn compact(&self) -> Compacted {
        let Some(path) = &self.path else {
            return Compacted::Unchanged;
        };
        let _guard = self.lock.lock();
        let read = match self.read_locked(path) {
            Ok(Some(read)) => read,
            Ok(None) => return Compacted::Unchanged,
            Err(error) => {
                warn!("genre backfill journal could not be read to compact it: {error}");
                return Compacted::Failed;
            }
        };
        #[cfg(test)]
        self.paused_at(JournalPause::Compact);
        if read.unreadable > 0 {
            if !self.unreadable_warned.swap(true, Ordering::SeqCst) {
                warn!(
                    "genre backfill journal holds {} line(s) Octo cannot read, so it was left as it is",
                    read.unreadable
                );
            }
            return Compacted::Unreadable;
        }
        let mut at: HashMap<&str, usize> = HashMap::new();
        let mut kept: Vec<GenreJournalEntry> = Vec::new();
        for entry in &read.entries {
            match at.get(entry.path.as_str()) {
                Some(&first) => kept[first].after = entry.after.clone(),
                None => {
                    at.insert(&entry.path, kept.len());
                    kept.push(entry.clone());
                }
            }
        }
        if kept.len() == read.entries.len() {
            return Compacted::Unchanged;
        }
        match write_entries(path, &kept) {
            Ok(()) => {
                let (from, to) = (read.entries.len(), kept.len());
                debug!("genre backfill journal compacted from {from} to {to} entries");
                Compacted::Written { from, to }
            }
            Err(error) => {
                warn!("genre backfill journal could not be compacted: {error}");
                Compacted::Failed
            }
        }
    }

    /// The journal's entries, oldest first, for a rewrite; the caller holds the lock. Entries
    /// with no path are left out, as [`Self::read_all`] leaves them out.
    fn read_locked(&self, path: &Path) -> io::Result<Option<JournalLines<GenreJournalEntry>>> {
        #[cfg(test)]
        if self.fail_read.swap(false, Ordering::SeqCst) {
            return Err(io::Error::other("the test failed this read"));
        }
        let mut read = journal_lines::read::<GenreJournalEntry>(path)?;
        if let Some(read) = read.as_mut() {
            read.entries.retain(|entry| !entry.path.is_empty());
        }
        Ok(read)
    }

    /// A test's hook between a read and a write, called with the lock held.
    #[cfg(test)]
    pub(crate) fn pause_with(&self, hook: PauseHook) {
        *self.pause_hook.lock() = Some(hook);
    }

    /// Makes the next read for a rewrite fail, once.
    #[cfg(test)]
    pub(crate) fn fail_the_next_read(&self) {
        self.fail_read.store(true, Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(crate) fn warned_unreadable(&self) -> bool {
        self.unreadable_warned.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    fn paused_at(&self, at: JournalPause) {
        let hook = self.pause_hook.lock().clone();
        if let Some(hook) = hook {
            hook(at);
        }
    }

    pub fn clear(&self) {
        let Some(path) = &self.path else {
            return;
        };
        let _guard = self.lock.lock();
        if path.exists()
            && let Err(error) = std::fs::remove_file(path)
        {
            warn!("genre backfill journal could not be cleared: {error}");
        }
    }
}

/// Oldest first, every line ending in a line break (as `File.WriteAllLines` wrote them),
/// written to a temporary file and moved into place.
fn write_entries(path: &Path, oldest_first: &[GenreJournalEntry]) -> io::Result<()> {
    let text: String = oldest_first
        .iter()
        .map(|entry| octo_core::json::to_string(entry) + "\n")
        .collect();
    state_file::write_atomic(path, text.as_bytes())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::services::journal_lines::{hold_at, run_beside};

    fn journal() -> (tempfile::TempDir, PathBuf, GenreBackfillJournal) {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("genre-backfill-journal.jsonl");
        let journal = GenreBackfillJournal::new(Some(path.clone()));
        (dir, path, journal)
    }

    fn entry(path: &str, before: &[&str], after: &[&str]) -> GenreJournalEntry {
        GenreJournalEntry::new(
            path,
            before.iter().map(|value| value.to_string()).collect(),
            after.iter().map(|value| value.to_string()).collect(),
            Utc::now(),
            "r1",
        )
    }

    fn fixture() -> String {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/rust-migration/fixtures/state/genre-backfill-journal.jsonl"
        );
        std::fs::read_to_string(path).expect("the fixture is in the repo")
    }

    /// Every line of the fixture reads and writes back byte for byte, and a rewrite of what
    /// was read reproduces the whole file.
    #[test]
    fn genre_backfill_journal_fixture_round_trips_byte_for_byte() {
        let text = fixture();
        for line in text.lines() {
            let entry: GenreJournalEntry = serde_json::from_str(line).expect("a line reads");
            assert_eq!(octo_core::json::to_string(&entry), line);
        }

        let (_dir, path, journal) = journal();
        std::fs::write(&path, &text).expect("copied");
        let mut entries = journal.read_all();
        assert_eq!(entries.len(), 2);
        assert!(entries[0].before.is_empty(), "newest first");
        entries.reverse();
        journal.rewrite(&entries);
        assert_eq!(std::fs::read_to_string(&path).expect("rewritten"), text);
    }

    #[test]
    fn read_all_returns_newest_first() {
        let (_dir, _path, journal) = journal();
        journal.append(&entry("/music/a.flac", &["Music"], &["Pop"]));
        journal.append(&entry("/music/b.flac", &[], &["Rock"]));

        let entries = journal.read_all();
        assert_eq!(entries.len(), 2);
        // Newest first, so an undo replaying in order applies the OLDEST entry last and a
        // file changed twice ends up with the frame it originally had.
        assert_eq!(entries[0].path, "/music/b.flac");
        assert_eq!(entries[1].path, "/music/a.flac");
        assert_eq!(entries[1].before, ["Music"]);
    }

    #[test]
    fn read_all_torn_final_line_is_skipped_not_fatal() {
        let (_dir, path, journal) = journal();
        journal.append(&entry("/music/a.flac", &["Music"], &["Pop"]));
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("opened");
        file.write_all(b"{\"p\":\"/music/b.flac\",\"b\":[\"Ro")
            .expect("appended");

        let entries = journal.read_all();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, "/music/a.flac");
    }

    #[test]
    fn clear_removes_the_journal_and_with_it_the_undo() {
        let (_dir, _path, journal) = journal();
        journal.append(&entry("/music/a.flac", &["Music"], &["Pop"]));
        assert!(journal.exists());

        journal.clear();
        assert!(!journal.exists());
        assert!(journal.read_all().is_empty());
    }

    #[test]
    fn read_all_no_journal_is_empty_rather_than_throwing() {
        let (_dir, _path, journal) = journal();
        assert!(journal.read_all().is_empty());
    }

    /// An empty `before` means the file had no genre frame, so undo clears it.
    #[test]
    fn entry_empty_before_round_trips() {
        let (_dir, _path, journal) = journal();
        journal.append(&entry("/music/a.flac", &[], &["Pop"]));

        let entries = journal.read_all();
        assert_eq!(entries.len(), 1);
        assert!(entries[0].before.is_empty());
    }

    #[test]
    fn blank_null_and_pathless_lines_are_passed_over_and_an_empty_rewrite_clears() {
        let (_dir, path, journal) = journal();
        std::fs::write(
            &path,
            "\n  \r\nnull\n{\"p\":\"\",\"b\":[],\"a\":[],\"t\":\"2026-10-03T14:25:00Z\",\"r\":\"x\"}\r{\"p\":\"/m/a.flac\"}\n5\n",
        )
        .expect("written");
        let entries = journal.read_all();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, "/m/a.flac");

        journal.rewrite(&[]);
        assert!(!journal.exists());
        // Without a path nothing is recorded or read.
        let nowhere = GenreBackfillJournal::new(None);
        nowhere.append(&entry("/m/a.flac", &[], &[]));
        assert!(!nowhere.exists() && nowhere.read_all().is_empty());
    }

    // ---- Compaction -------------------------------------------------------------------------

    /// A journal in a fresh folder where two runs changed one file (Rock to Pop, then Pop to
    /// Jazz) and one run another.
    fn journal_of_two_runs() -> (tempfile::TempDir, PathBuf, Arc<GenreBackfillJournal>) {
        let (dir, path, journal) = journal();
        let journal = Arc::new(journal);
        journal.append(&entry("/music/old/a.flac", &["Rock"], &["Pop"]));
        journal.append(&entry("/music/old/b.flac", &[], &["Metal"]));
        journal.append(&entry("/music/old/a.flac", &["Pop"], &["Jazz"]));
        (dir, path, journal)
    }

    /// One entry per file: the oldest entry's `before`, which Undo ends on, with the newest
    /// entry's `after`, in the order the files first appear.
    #[test]
    fn compaction_keeps_the_first_before_and_the_last_after_of_each_file() {
        let (_dir, _path, journal) = journal_of_two_runs();

        assert_eq!(journal.compact(), Compacted::Written { from: 3, to: 2 });

        let mut kept = journal.read_all();
        kept.reverse();
        let summary: Vec<(&str, &[String], &[String])> = kept
            .iter()
            .map(|entry| {
                (
                    entry.path.as_str(),
                    entry.before.as_slice(),
                    entry.after.as_slice(),
                )
            })
            .collect();
        let (rock, jazz, metal) = (["Rock".to_string()], ["Jazz".to_string()], ["Metal".to_string()]);
        assert_eq!(
            summary,
            [
                ("/music/old/a.flac", &rock[..], &jazz[..]),
                ("/music/old/b.flac", &[][..], &metal[..]),
            ]
        );
        assert_eq!(journal.compact(), Compacted::Unchanged);
    }

    /// A tidy that moves the folder while a compaction is between its read and its write (and a
    /// compaction while the tidy is between its own) waits for the other: the entries left name
    /// the new folder.
    #[test]
    fn a_tidy_move_beside_a_compaction_ends_on_the_new_path() {
        for at in [JournalPause::Compact, JournalPause::Move] {
            let (_dir, _path, journal) = journal_of_two_runs();
            let hold = hold_at(at);
            journal.pause_with(hold.hook.clone());
            let (compacting, moving) = (journal.clone(), journal.clone());
            let compact = move || {
                compacting.compact();
            };
            let tidy = move || {
                moving.move_paths("/music/old", "/music/new");
            };

            let ended_while_held = match at {
                JournalPause::Compact => run_beside(hold, compact, tidy),
                JournalPause::Move => run_beside(hold, tidy, compact),
            };

            assert!(!ended_while_held, "{at:?}: the other call waited");
            let mut paths: Vec<String> = journal.read_all().into_iter().map(|entry| entry.path).collect();
            paths.sort();
            assert_eq!(paths, ["/music/new/a.flac", "/music/new/b.flac"], "{at:?}");
        }
    }

    /// A read that fails compacts nothing, and the next one, whose read works, compacts.
    #[test]
    fn a_journal_that_cannot_be_read_is_left_as_it_is() {
        let (_dir, path, journal) = journal_of_two_runs();
        let before = std::fs::read(&path).expect("written");

        journal.fail_the_next_read();
        assert_eq!(journal.compact(), Compacted::Failed);

        assert_eq!(std::fs::read(&path).expect("still there"), before);
        assert_eq!(journal.compact(), Compacted::Written { from: 3, to: 2 });
    }

    /// A journal of blank lines holds no entry, so compaction leaves the file as it is (it
    /// never clears it, as an Undo that put everything back does).
    #[test]
    fn an_empty_journal_is_never_rewritten() {
        let (_dir, path, journal) = journal();
        std::fs::write(&path, "\n  \r\n\n").expect("written");
        let written_at = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .expect("a time");

        assert_eq!(journal.compact(), Compacted::Unchanged);

        assert_eq!(std::fs::read(&path).expect("still there"), b"\n  \r\n\n");
        assert_eq!(
            std::fs::metadata(&path)
                .and_then(|m| m.modified())
                .expect("a time"),
            written_at
        );
    }

    /// A line Octo cannot read in the middle (or a whole last line, with its line break) stops
    /// compaction: nothing is written, and it is warned about.
    #[test]
    fn a_line_octo_cannot_read_stops_compaction() {
        for last in [false, true] {
            let (_dir, path, journal) = journal_of_two_runs();
            let text = std::fs::read_to_string(&path).expect("written");
            let mut lines: Vec<&str> = text.lines().collect();
            let unreadable = "{\"p\":\"/music/old/a.flac\",\"b\":\"Rock\",\"a\":[],\"r\":\"x\"}";
            if last {
                lines.push(unreadable);
            } else {
                lines.insert(1, unreadable);
            }
            let written = lines.join("\n") + "\n";
            std::fs::write(&path, &written).expect("written");

            assert_eq!(journal.compact(), Compacted::Unreadable, "last={last}");

            assert_eq!(std::fs::read_to_string(&path).expect("still there"), written);
            assert!(journal.warned_unreadable());
        }
    }

    /// Half a line at the end with no line break after it is an append a stop cut short:
    /// compaction goes on and the half line goes with the rewrite.
    #[test]
    fn a_torn_last_line_does_not_stop_compaction() {
        let (_dir, path, journal) = journal_of_two_runs();
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("opened");
        file.write_all(b"{\"p\":\"/music/b.flac\",\"b\":[\"Ro")
            .expect("appended");
        drop(file);

        assert_eq!(journal.compact(), Compacted::Written { from: 3, to: 2 });

        let text = std::fs::read_to_string(&path).expect("rewritten");
        assert_eq!(text.lines().count(), 2);
        assert!(!text.contains("\"/music/b.flac\""));
        assert!(!journal.warned_unreadable());
    }
}
