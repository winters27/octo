//! Reading an append-only undo journal (one JSON entry per line) so it can be rewritten
//! shorter: the entries it holds, and how many of its lines did not read, since a rewrite from
//! what read would lose them.

use std::io;
use std::path::Path;
#[cfg(test)]
use std::sync::Arc;

use octo_core::common::dotnet::is_blank;
use serde::de::DeserializeOwned;

use crate::services::state_file;

/// What a journal file holds, oldest first.
pub(crate) struct JournalLines<T> {
    pub entries: Vec<T>,
    /// Lines that did not read, other than a last line an append left without its line break.
    pub unreadable: usize,
}

/// How a compaction of a journal ended. Only `Written` changed the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Compacted {
    /// Nothing to merge, no entries or no journal: nothing was written.
    Unchanged,
    /// The journal was rewritten from `from` entries to `to`.
    Written { from: usize, to: usize },
    /// A line Octo could not read is in the journal, so it was left as it is.
    Unreadable,
    /// The journal could not be read or written, so it was left as it is.
    Failed,
}

/// Reads the journal at `path` for a rewrite. `None` when there is no file; any other error
/// reading it is an error, never an empty journal.
pub(crate) fn read<T: DeserializeOwned>(path: &Path) -> io::Result<Option<JournalLines<T>>> {
    match state_file::read_all_text(path) {
        Ok(text) => Ok(Some(parse(&text))),
        Err(failure) if failure.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(failure) => Err(failure),
    }
}

/// The entries of a journal's text. Blank lines and `null` lines hold nothing. A last line that
/// does not read and has no line break after it is an append a stop cut short, which a rewrite
/// may leave out; every other line that does not read is counted.
pub(crate) fn parse<T: DeserializeOwned>(text: &str) -> JournalLines<T> {
    let cut_short = !(text.ends_with('\n') || text.ends_with('\r'));
    let lines = state_file::lines(text);
    let last = lines.len().saturating_sub(1);
    let mut read = JournalLines {
        entries: Vec::new(),
        unreadable: 0,
    };
    for (at, line) in lines.into_iter().enumerate() {
        if is_blank(line) {
            continue;
        }
        match serde_json::from_str::<Option<T>>(line) {
            Ok(Some(entry)) => read.entries.push(entry),
            Ok(None) => {}
            Err(_) if at == last && cut_short => {}
            Err(_) => read.unreadable += 1,
        }
    }
    read
}

/// Where a journal stops for a test between its read and its write.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JournalPause {
    Compact,
    Move,
}

/// Called with the journal's lock held, between the read and the write.
#[cfg(test)]
pub(crate) type PauseHook = Arc<dyn Fn(JournalPause) + Send + Sync>;

/// A hook that stops the first time a journal reaches `at`: `reached` hears of it, and the
/// journal goes on once `go` is dropped.
#[cfg(test)]
pub(crate) struct Hold {
    pub hook: PauseHook,
    pub reached: std::sync::mpsc::Receiver<()>,
    pub go: std::sync::mpsc::Sender<()>,
}

#[cfg(test)]
pub(crate) fn hold_at(at: JournalPause) -> Hold {
    let (reached_tx, reached) = std::sync::mpsc::channel();
    let (go, go_rx) = std::sync::mpsc::channel::<()>();
    let first = parking_lot::Mutex::new(Some((reached_tx, go_rx)));
    let hook: PauseHook = Arc::new(move |here| {
        if here != at {
            return;
        }
        let Some((reached_tx, go_rx)) = first.lock().take() else {
            return;
        };
        let _ = reached_tx.send(());
        let _ = go_rx.recv_timeout(std::time::Duration::from_secs(10));
    });
    Hold { hook, reached, go }
}

/// Runs `held` on its own thread until its journal stops at `hold` (whose hook the journal
/// already has), then `other` on its own thread; gives `other` up to a second to end on its
/// own, lets `held` go on, and waits for both. Answers whether `other` ended while `held` was
/// stopped, which it cannot while `held` holds the journal's lock.
#[cfg(test)]
pub(crate) fn run_beside(
    hold: Hold,
    held: impl FnOnce() + Send + 'static,
    other: impl FnOnce() + Send + 'static,
) -> bool {
    let Hold { reached, go, .. } = hold;
    let held = std::thread::spawn(held);
    reached
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the journal reached its hold");
    let other = std::thread::spawn(other);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    while !other.is_finished() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let ended_while_held = other.is_finished();
    drop(go);
    held.join().expect("the held call ends");
    other.join().expect("the other call ends");
    ended_while_held
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    use super::*;

    #[derive(Debug, Deserialize, PartialEq, Eq)]
    struct Line {
        n: i32,
    }

    #[test]
    fn blank_and_null_lines_hold_nothing_and_every_line_is_read_in_order() {
        let read: JournalLines<Line> = parse("{\"n\":1}\n\n  \r\nnull\n{\"n\":2}\r\n");
        assert_eq!(read.entries, [Line { n: 1 }, Line { n: 2 }]);
        assert_eq!(read.unreadable, 0);
    }

    #[test]
    fn only_a_last_line_without_its_line_break_is_cut_short() {
        let torn: JournalLines<Line> = parse("{\"n\":1}\n{\"n\":");
        assert_eq!(torn.entries, [Line { n: 1 }]);
        assert_eq!(torn.unreadable, 0);

        let whole: JournalLines<Line> = parse("{\"n\":1}\n{\"z\":\"from a newer build\"}\n");
        assert_eq!(whole.entries, [Line { n: 1 }]);
        assert_eq!(whole.unreadable, 1);

        let middle: JournalLines<Line> = parse("{\"n\":1}\n5\n{\"n\":2}");
        assert_eq!(middle.entries, [Line { n: 1 }, Line { n: 2 }]);
        assert_eq!(middle.unreadable, 1);
    }

    #[test]
    fn no_file_is_none_and_an_empty_file_holds_nothing() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("journal.jsonl");
        assert!(read::<Line>(&path).expect("no file is no error").is_none());
        std::fs::write(&path, "").expect("written");
        let read = read::<Line>(&path).expect("read").expect("a file");
        assert!(read.entries.is_empty());
        assert_eq!(read.unreadable, 0);
    }

    #[test]
    fn a_folder_in_its_place_is_an_error() {
        let dir = tempfile::tempdir().expect("a temp dir");
        assert!(read::<Line>(dir.path()).is_err());
    }
}
