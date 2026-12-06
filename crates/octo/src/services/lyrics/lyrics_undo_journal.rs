//! The lyrics undo journal (`lyrics-undo.jsonl`): every write a Save made, so Undo can put it
//! back.

use std::collections::HashMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::{DateTime, Utc};
use octo_core::common::dotnet::is_blank;
use octo_core::lyrics::SongLyrics;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

use crate::services::gate::{UNROOTED, UnrootedGuard, gated_fs};
use crate::services::journal_lines::{self, Compacted, JournalLines};
#[cfg(test)]
use crate::services::journal_lines::{JournalPause, PauseHook};
use crate::services::state_file::{self, null_as_default};

/// One write a Save made. `Kind` is [`LyricsUndoJournal::BESIDE`] (`Path` is the lyrics file,
/// `Before` its earlier text or None when there was none) or
/// [`LyricsUndoJournal::INSIDE`] (`Path` is the song, `Before` its earlier lyrics tag). Written
/// with full property names, unlike the other journals.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct LyricsUndoEntry {
    // The required strings read a JSON null (or nothing) as empty.
    #[serde(default, deserialize_with = "null_as_default")]
    pub path: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub kind: String,
    #[serde(default)]
    pub before: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub run_id: String,
    #[serde(
        with = "octo_core::json::datetime::utc",
        default = "octo_core::json::datetime::min_value"
    )]
    pub at_utc: DateTime<Utc>,
}

impl LyricsUndoEntry {
    pub fn new(
        path: impl Into<String>,
        kind: impl Into<String>,
        before: Option<String>,
        run_id: impl Into<String>,
        at_utc: DateTime<Utc>,
    ) -> Self {
        Self {
            path: path.into(),
            kind: kind.into(),
            before,
            run_id: run_id.into(),
            at_utc,
        }
    }
}

/// What Save wrote over, so Undo can put it back: a lyrics file beside a song (Before None
/// when there was none) or the lyrics in its tags. Kept beside the run state, one line per
/// write, appended and never rewritten.
pub struct LyricsUndoJournal {
    path: Option<PathBuf>,
    _unrooted: Option<UnrootedGuard<'static>>,
    /// The entries when there is no file (tests), and the lock every file access takes.
    memory: Mutex<Vec<LyricsUndoEntry>>,
    /// Set once a compaction met a line it could not read, so that is said once.
    unreadable_warned: AtomicBool,
    #[cfg(test)]
    pause_hook: Mutex<Option<PauseHook>>,
    #[cfg(test)]
    fail_read: AtomicBool,
}

impl LyricsUndoJournal {
    pub const BESIDE: &'static str = "beside";
    pub const INSIDE: &'static str = "inside";

    /// `path` None (or blank) keeps the entries in memory.
    pub fn new(path: Option<PathBuf>) -> Self {
        let path = path.filter(|path| !is_blank(&path.to_string_lossy()));
        let unrooted = path.as_deref().map(allow_parent_dir);
        Self {
            path,
            _unrooted: unrooted,
            memory: Mutex::new(Vec::new()),
            unreadable_warned: AtomicBool::new(false),
            #[cfg(test)]
            pause_hook: Mutex::new(None),
            #[cfg(test)]
            fail_read: AtomicBool::new(false),
        }
    }

    pub fn has_entries(&self) -> bool {
        let memory = self.memory.lock();
        match &self.path {
            None => !memory.is_empty(),
            Some(path) => std::fs::metadata(path).is_ok_and(|file| file.is_file() && file.len() > 0),
        }
    }

    /// Appends one entry, stamped now. An error (the folder cannot be made, the disk is full)
    /// is the caller's: a Save must not go ahead without its undo.
    pub fn record(&self, path: &str, kind: &str, before: Option<&str>, run_id: &str) -> io::Result<()> {
        let entry = LyricsUndoEntry::new(path, kind, before.map(str::to_string), run_id, Utc::now());
        let mut memory = self.memory.lock();
        let Some(file) = &self.path else {
            memory.push(entry);
            return Ok(());
        };
        let line = octo_core::json::to_string(&entry) + "\n";
        gated_fs::unrooted_sync(file, |p| {
            if let Some(dir) = p.parent().filter(|dir| !dir.as_os_str().is_empty()) {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(p)?
                .write_all(line.as_bytes())
        })
        .map_err(|err| err.into_io_error())
    }

    /// Async [`Self::record`]: runs the unrooted append on a Tokio blocking thread.
    pub async fn record_async(
        self: &Arc<Self>,
        path: &str,
        kind: &str,
        before: Option<&str>,
        run_id: &str,
    ) -> io::Result<()> {
        let journal = Arc::clone(self);
        let path = path.to_string();
        let kind = kind.to_string();
        let before = before.map(str::to_string);
        let run_id = run_id.to_string();
        tokio::task::spawn_blocking(move || journal.record(&path, &kind, before.as_deref(), &run_id))
            .await
            .map_err(io::Error::other)?
    }

    /// Every entry, oldest first. Blank lines and lines that do not read are skipped.
    pub fn read_all(&self) -> io::Result<Vec<LyricsUndoEntry>> {
        let memory = self.memory.lock();
        let Some(path) = &self.path else {
            return Ok(memory.clone());
        };
        if !path.exists() {
            return Ok(Vec::new());
        }
        let text = state_file::read_all_text(path)?;
        Ok(state_file::lines(&text)
            .into_iter()
            .filter(|line| !line.is_empty())
            .filter_map(|line| {
                serde_json::from_str::<Option<LyricsUndoEntry>>(line)
                    .ok()
                    .flatten()
            })
            .collect())
    }

    /// Follow a folder the library tidy moved: each entry names where its file is now. Answers
    /// how many entries followed.
    pub fn move_paths(&self, from: &str, to: &str) -> io::Result<usize> {
        self.move_paths_batch(&[(from.to_string(), to.to_string())])
    }

    /// [`Self::move_paths`] for each `(from, to)` in order, so `a` to `b` then `b` to `c` ends at
    /// `c`, with the journal read and written once under one hold of its lock. Answers how many
    /// entries followed, each move counted on its own.
    pub fn move_paths_batch(&self, moves: &[(String, String)]) -> io::Result<usize> {
        if moves.is_empty() {
            return Ok(0);
        }
        let mut memory = self.memory.lock();
        let mut entries = match &self.path {
            None => memory.clone(),
            Some(path) => match self.read_locked(path)? {
                Some(read) => read.entries,
                None => return Ok(0),
            },
        };
        let mut moved = 0;
        for (from, to) in moves {
            for entry in &mut entries {
                if let Some(now) = octo_core::common::PathHelper::moved_path(&entry.path, from, to) {
                    entry.path = now;
                    moved += 1;
                }
            }
        }
        if moved == 0 {
            return Ok(0);
        }
        #[cfg(test)]
        self.paused_at(JournalPause::Move);
        match &self.path {
            None => *memory = entries,
            Some(path) => write_entries(path, &entries)?,
        }
        Ok(moved)
    }

    /// Merges each entry written over Octo's own text into the entry before it for the same file
    /// and kind, which keeps its older text. Undo puts a file back only while it holds Octo's
    /// text, so such an entry changes nothing Undo ends on; an entry written over a person's text
    /// (or over no file) is where Undo stops, and it stays. The lock is held from the read to the
    /// write. A journal that cannot be read, holds a line Octo cannot read, or has nothing to
    /// merge is left exactly as it is.
    pub(crate) fn compact(&self) -> Compacted {
        let mut memory = self.memory.lock();
        let Some(path) = &self.path else {
            let kept = merged(&memory);
            if kept.len() == memory.len() {
                return Compacted::Unchanged;
            }
            let (from, to) = (memory.len(), kept.len());
            *memory = kept;
            return Compacted::Written { from, to };
        };
        let read = match self.read_locked(path) {
            Ok(Some(read)) => read,
            Ok(None) => return Compacted::Unchanged,
            Err(failure) => {
                warn!("lyrics undo journal could not be read to compact it: {failure}");
                return Compacted::Failed;
            }
        };
        #[cfg(test)]
        self.paused_at(JournalPause::Compact);
        if read.unreadable > 0 {
            if !self.unreadable_warned.swap(true, Ordering::SeqCst) {
                warn!(
                    "lyrics undo journal holds {} line(s) Octo cannot read, so it was left as it is",
                    read.unreadable
                );
            }
            return Compacted::Unreadable;
        }
        let kept = merged(&read.entries);
        if kept.len() == read.entries.len() {
            return Compacted::Unchanged;
        }
        match write_entries(path, &kept) {
            Ok(()) => {
                let (from, to) = (read.entries.len(), kept.len());
                debug!("lyrics undo journal compacted from {from} to {to} entries");
                Compacted::Written { from, to }
            }
            Err(failure) => {
                warn!("lyrics undo journal could not be compacted: {failure}");
                Compacted::Failed
            }
        }
    }

    /// The journal's entries, oldest first, for a rewrite; the caller holds the lock.
    fn read_locked(&self, path: &Path) -> io::Result<Option<JournalLines<LyricsUndoEntry>>> {
        #[cfg(test)]
        if self.fail_read.swap(false, Ordering::SeqCst) {
            return Err(io::Error::other("the test failed this read"));
        }
        journal_lines::read(path)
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

    pub fn clear(&self) -> io::Result<()> {
        let mut memory = self.memory.lock();
        memory.clear();
        match &self.path {
            Some(path) if path.exists() => {
                gated_fs::unrooted_remove_file(path).map_err(|err| err.into_io_error())
            }
            _ => Ok(()),
        }
    }
}

fn allow_parent_dir(path: &Path) -> UnrootedGuard<'static> {
    let dir = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(path);
    UNROOTED.allow(dir)
}

/// Oldest first, every line ending in a line break, written to a temporary file and moved
/// into place.
fn write_entries(path: &Path, entries: &[LyricsUndoEntry]) -> io::Result<()> {
    let text: String = entries
        .iter()
        .map(|entry| octo_core::json::to_string(entry) + "\n")
        .collect();
    gated_fs::unrooted_sync(path, |p| state_file::write_atomic(p, text.as_bytes()))
        .map_err(|err| err.into_io_error())
}

/// The entries left once each entry written over Octo's own text is merged into the one before
/// it for the same file and kind: per file and kind in the order first seen, oldest first.
fn merged(oldest_first: &[LyricsUndoEntry]) -> Vec<LyricsUndoEntry> {
    let mut groups: Vec<Vec<LyricsUndoEntry>> = Vec::new();
    let mut at: HashMap<(&str, &str), usize> = HashMap::new();
    for entry in oldest_first {
        let key = (entry.path.as_str(), entry.kind.as_str());
        match at.get(&key) {
            Some(&group) => {
                let over_octos = entry.before.as_deref().is_some_and(SongLyrics::is_octos_text);
                if !over_octos {
                    groups[group].push(entry.clone());
                }
            }
            None => {
                at.insert(key, groups.len());
                groups.push(vec![entry.clone()]);
            }
        }
    }
    groups.into_iter().flatten().collect()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use octo_core::lyrics::song_lyrics::OCTO_MARK;

    use super::*;
    use crate::services::journal_lines::{hold_at, run_beside};

    fn fixture() -> String {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/rust-migration/fixtures/state/lyrics-undo.jsonl"
        );
        std::fs::read_to_string(path).expect("the fixture is in the repo")
    }

    /// Every line of the fixture reads, and is written back byte for byte.
    #[test]
    fn the_fixture_round_trips_byte_for_byte() {
        let text = fixture();
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("lyrics-undo.jsonl");
        std::fs::write(&path, &text).expect("copied");

        let entries = LyricsUndoJournal::new(Some(path)).read_all().expect("read");

        assert_eq!(entries.len(), 2);
        assert_eq!(
            entries[0].path,
            "/music/宇多田ヒカル/First Love/01 - First Love.lrc"
        );
        assert_eq!(entries[0].kind, LyricsUndoJournal::BESIDE);
        assert_eq!(entries[0].before, None);
        assert_eq!(entries[1].kind, LyricsUndoJournal::INSIDE);
        assert_eq!(
            entries[1].before.as_deref(),
            Some("Tonight I'm gonna have myself\nA real good time")
        );
        assert_eq!(entries[1].run_id, "ly-20261003-2005");
        let written: String = entries
            .iter()
            .map(|entry| octo_core::json::to_string(entry) + "\n")
            .collect();
        assert_eq!(written, text);
    }

    #[test]
    fn record_appends_and_read_all_skips_what_does_not_read() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("sub").join("lyrics-undo.jsonl");
        let journal = LyricsUndoJournal::new(Some(path.clone()));
        assert!(!journal.has_entries());
        assert!(journal.read_all().expect("read").is_empty());

        journal
            .record("/m/a.lrc", LyricsUndoJournal::BESIDE, None, "run-1")
            .expect("recorded");
        journal
            .record("/m/b.mp3", LyricsUndoJournal::INSIDE, Some("old"), "run-1")
            .expect("recorded");
        let mut text = std::fs::read_to_string(&path).expect("written");
        text.push_str("\n{\"Path\":\"torn\n{\"Path\":null,\"Kind\":\"beside\"}\r\nnull\n");
        std::fs::write(&path, text).expect("written");

        assert!(journal.has_entries());
        let entries = journal.read_all().expect("read");
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].path, "/m/a.lrc");
        assert_eq!(entries[1].before.as_deref(), Some("old"));
        // A null path reads as empty and the entry is still kept.
        assert_eq!(entries[2].path, "");
        assert_eq!(entries[2].at_utc, octo_core::json::datetime::min_value());

        journal.clear().expect("cleared");
        assert!(!path.exists());
        assert!(!journal.has_entries());
        journal.clear().expect("clearing nothing is fine");
    }

    #[test]
    fn without_a_path_the_entries_stay_in_memory() {
        let journal = LyricsUndoJournal::new(None);
        assert!(!journal.has_entries());
        journal
            .record("/m/a.txt", LyricsUndoJournal::BESIDE, Some("x"), "r")
            .expect("recorded");
        assert!(journal.has_entries());
        assert_eq!(journal.read_all().expect("read")[0].before.as_deref(), Some("x"));
        journal.clear().expect("cleared");
        assert!(!journal.has_entries());
    }

    // ---- Compaction -------------------------------------------------------------------------

    /// Lyrics as Octo writes them: its mark on the first line.
    fn octos(words: &str) -> String {
        format!("{OCTO_MARK}\n[00:01.00]{words}\n")
    }

    /// A journal in a fresh folder holding, for one song's tags, its own words and then Octo's
    /// first lyrics (the second write went over Octo's own text).
    fn journal_over_octos() -> (tempfile::TempDir, PathBuf, Arc<LyricsUndoJournal>) {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("lyrics-undo.jsonl");
        let journal = Arc::new(LyricsUndoJournal::new(Some(path.clone())));
        journal
            .record(
                "/m/old/a.mp3",
                LyricsUndoJournal::INSIDE,
                Some("the song's own words"),
                "r1",
            )
            .expect("recorded");
        journal
            .record(
                "/m/old/a.mp3",
                LyricsUndoJournal::INSIDE,
                Some(&octos("one")),
                "r2",
            )
            .expect("recorded");
        (dir, path, journal)
    }

    fn befores(journal: &LyricsUndoJournal) -> Vec<Option<String>> {
        journal
            .read_all()
            .expect("read")
            .into_iter()
            .map(|entry| entry.before)
            .collect()
    }

    /// An entry written over Octo's own text merges into the one before it, which keeps its
    /// older text; another file and another kind stay apart.
    #[test]
    fn an_entry_over_octos_text_merges_into_the_one_before_it() {
        let (_dir, _path, journal) = journal_over_octos();
        journal
            .record(
                "/m/old/a.mp3",
                LyricsUndoJournal::BESIDE,
                Some(&octos("beside")),
                "r2",
            )
            .expect("recorded");
        journal
            .record("/m/old/b.mp3", LyricsUndoJournal::INSIDE, Some(&octos("b")), "r2")
            .expect("recorded");

        assert_eq!(journal.compact(), Compacted::Written { from: 4, to: 3 });

        let kept = journal.read_all().expect("read");
        let summary: Vec<(&str, &str, Option<&str>, &str)> = kept
            .iter()
            .map(|entry| {
                (
                    entry.path.as_str(),
                    entry.kind.as_str(),
                    entry.before.as_deref(),
                    entry.run_id.as_str(),
                )
            })
            .collect();
        let (beside, b) = (octos("beside"), octos("b"));
        assert_eq!(
            summary,
            [
                (
                    "/m/old/a.mp3",
                    LyricsUndoJournal::INSIDE,
                    Some("the song's own words"),
                    "r1"
                ),
                (
                    "/m/old/a.mp3",
                    LyricsUndoJournal::BESIDE,
                    Some(beside.as_str()),
                    "r2"
                ),
                ("/m/old/b.mp3", LyricsUndoJournal::INSIDE, Some(b.as_str()), "r2"),
            ]
        );
        assert_eq!(journal.compact(), Compacted::Unchanged);
    }

    /// An entry written over a person's text, or over no lyrics at all, is where Undo stops, so
    /// it never merges; an entry over Octo's text after it merges into it instead.
    #[test]
    fn an_entry_over_a_persons_text_or_over_nothing_stays() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let journal = LyricsUndoJournal::new(Some(dir.path().join("lyrics-undo.jsonl")));
        let song = "/m/a.mp3";
        journal
            .record(song, LyricsUndoJournal::INSIDE, Some("U, the song's own"), "r1")
            .expect("recorded");
        journal
            .record(song, LyricsUndoJournal::INSIDE, Some("X, a person's since"), "r2")
            .expect("recorded");
        journal
            .record(song, LyricsUndoJournal::INSIDE, Some(&octos("three")), "r3")
            .expect("recorded");
        journal
            .record(song, LyricsUndoJournal::INSIDE, None, "r4")
            .expect("recorded");

        assert_eq!(journal.compact(), Compacted::Written { from: 4, to: 3 });

        assert_eq!(
            befores(&journal),
            [
                Some("U, the song's own".to_string()),
                Some("X, a person's since".to_string()),
                None
            ]
        );
    }

    /// Without a file the entries in memory are compacted the same way.
    #[test]
    fn the_entries_in_memory_are_compacted_too() {
        let journal = LyricsUndoJournal::new(None);
        journal
            .record("/m/a.mp3", LyricsUndoJournal::INSIDE, Some("own"), "r1")
            .expect("recorded");
        journal
            .record("/m/a.mp3", LyricsUndoJournal::INSIDE, Some(&octos("one")), "r2")
            .expect("recorded");

        assert_eq!(journal.compact(), Compacted::Written { from: 2, to: 1 });
        assert_eq!(befores(&journal), [Some("own".to_string())]);
    }

    /// A tidy that moves the song's folder while a compaction is between its read and its
    /// write (and a compaction while the tidy is between its own) waits for the other: the one
    /// entry left names the new folder.
    #[test]
    fn a_tidy_move_beside_a_compaction_ends_on_the_new_path() {
        for at in [JournalPause::Compact, JournalPause::Move] {
            let (_dir, _path, journal) = journal_over_octos();
            let hold = hold_at(at);
            journal.pause_with(hold.hook.clone());
            let (compacting, moving) = (journal.clone(), journal.clone());
            let compact = move || {
                compacting.compact();
            };
            let tidy = move || {
                moving.move_paths("/m/old", "/m/new").expect("followed");
            };

            let ended_while_held = match at {
                JournalPause::Compact => run_beside(hold, compact, tidy),
                JournalPause::Move => run_beside(hold, tidy, compact),
            };

            assert!(!ended_while_held, "{at:?}: the other call waited");
            let entries = journal.read_all().expect("read");
            assert_eq!(entries.len(), 1, "{at:?}");
            assert_eq!(entries[0].path, "/m/new/a.mp3", "{at:?}");
            assert_eq!(
                entries[0].before.as_deref(),
                Some("the song's own words"),
                "{at:?}"
            );
        }
    }

    /// A read that fails compacts nothing, and the next one, whose read works, compacts.
    #[test]
    fn a_journal_that_cannot_be_read_is_left_as_it_is() {
        let (_dir, path, journal) = journal_over_octos();
        let before = std::fs::read(&path).expect("written");

        journal.fail_the_next_read();
        assert_eq!(journal.compact(), Compacted::Failed);

        assert_eq!(std::fs::read(&path).expect("still there"), before);
        assert_eq!(journal.compact(), Compacted::Written { from: 2, to: 1 });
    }

    /// A journal of blank lines holds no entry, so compaction leaves the file as it is.
    #[test]
    fn an_empty_journal_is_never_rewritten() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("lyrics-undo.jsonl");
        std::fs::write(&path, "\n\r\n\n").expect("written");
        let written_at = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .expect("a time");
        let journal = LyricsUndoJournal::new(Some(path.clone()));

        assert_eq!(journal.compact(), Compacted::Unchanged);

        assert_eq!(std::fs::read(&path).expect("still there"), b"\n\r\n\n");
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
            let (_dir, path, journal) = journal_over_octos();
            let text = std::fs::read_to_string(&path).expect("written");
            let mut lines: Vec<&str> = text.lines().collect();
            let unreadable = "{\"Path\":\"/m/old/a.mp3\",\"Kind\":\"inside\",\"Before\":7}";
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
        let (_dir, path, journal) = journal_over_octos();
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("opens");
        file.write_all(b"{\"Path\":\"/m/torn").expect("appended");
        drop(file);

        assert_eq!(journal.compact(), Compacted::Written { from: 2, to: 1 });

        let text = std::fs::read_to_string(&path).expect("rewritten");
        assert_eq!(text.lines().count(), 1);
        assert!(!text.contains("/m/torn"));
        assert!(text.ends_with('\n'));
        assert!(!journal.warned_unreadable());
    }

    #[tokio::test]
    async fn undo_journal_refuses_writes_under_a_gated_root() {
        use crate::services::gate::{Roots, gated_fs};

        let dir = tempfile::tempdir().expect("temp dir");
        let music = dir.path().join("music");
        let pool = dir.path().join("pool");
        std::fs::create_dir_all(&music).expect("music");
        std::fs::create_dir_all(&pool).expect("pool");

        let _roots_guard = gated_fs::set_live_roots_guard(Roots::new(&music, Some(pool.as_path())));

        let bad_path = music.join("lyrics-undo.jsonl");
        let bad = Arc::new(LyricsUndoJournal::new(Some(bad_path.clone())));
        assert!(
            bad.record("/m/a.lrc", LyricsUndoJournal::BESIDE, None, "r1")
                .is_err()
        );
        assert!(
            bad.record_async("/m/a.lrc", LyricsUndoJournal::BESIDE, None, "r1")
                .await
                .is_err()
        );
        assert!(!bad_path.exists());

        let ok_path = dir.path().join("config").join("lyrics-undo.jsonl");
        let ok = Arc::new(LyricsUndoJournal::new(Some(ok_path.clone())));
        ok.record_async("/m/a.lrc", LyricsUndoJournal::BESIDE, None, "r1")
            .await
            .expect("ok append");
        assert!(ok_path.exists());
    }
}
