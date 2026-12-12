//! Proof that a hold folder is the folder its files were filed in.
//!
//! - **The marker.** Each hold root (`<download>/.octo-incoming/held`, `<octo root>/.octo-incoming/lidarr-held`) holds a
//!   file [`MARKER_NAME`] with a random token, minted when the root has none and never copied.
//! - **The token on each file.** A held file is stamped with its root's token the first time it is seen there, between
//!   two reads of the marker that agree (at filing, or at the first sighting of a file an older build filed).
//! - **The judgment.** A held file is present or gone only when its root's marker carries the file's own token. Anything
//!   else (a share not mounted yet, a dead mount, a bare mount point, a slow disk) cannot be told, and nothing is
//!   concluded from it.
//! - **The watchdog.** Every look at the disk runs on a helper thread and is waited on for at most
//!   [`ProofTimes::check_within`]. Asks for one root share one marker read; only a read already out longer than the
//!   limit makes new asks answer at once, so a mount whose `stat` hangs costs one thread.
//! - **The wait.** A judgment that cannot be told parks a wake. One loop looks again every
//!   [`ProofTimes::retry_every`] and wakes each waiter once one of its files can be told.
//! - **The registry.** Each store registers the paths its records stamped, by root and token. A sweep deletes only
//!   under a marker its own records carry, a lost marker is written back with the token whose paths are still there,
//!   and code that holds paths without tokens judges each path by its own registered token.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Weak, mpsc};
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use octo_gate_ticket::root_channel;
use parking_lot::{Condvar, Mutex};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::services::common::soulseek_hold_store::HELD_FOLDER_NAME;
use crate::services::gate::gated_fs::{self, GatedFsError, PassSet};
use crate::services::gate::locks::Unlocked;
use crate::services::soulseek::soulseek_download_service::INCOMING_FOLDER_NAME;

/// The folder under the incoming folder that holds each Lidarr album's held tracks (the Lidarr hold folder
/// takes its name from here).
pub const LIDARR_HOLD_FOLDER_NAME: &str = "lidarr-held";

/// The marker file in a hold root.
pub const MARKER_NAME: &str = ".octo-folder";

/// The marker's first line, for a person who finds the file.
const MARKER_HEAD: &str = "Octo keeps held files in this folder. Leave this file here: it is how Octo knows the folder is really there.";

/// How a marker's token line begins.
pub const TOKEN_PREFIX: &str = "token: ";

/// How a marker written but not yet renamed into place begins its name.
const MARKER_NEW_PREFIX: &str = ".new-";

/// One settle at a time per root in this process, so two writers never race for one marker, and a settle stuck on one
/// hung root never holds up another.
static SETTLING: Mutex<BTreeMap<PathBuf, Arc<Mutex<()>>>> = Mutex::new(BTreeMap::new());

/// `name` with a fresh id in front, so no other folder can hold the same path by chance.
pub fn unique_name(name: &str) -> String {
    format!("{}-{name}", new_token())
}

/// Whether `path`'s file name begins with a fresh id (32 lowercase hex digits and `-`), as [`unique_name`] and the
/// held-file names of `move_to_hold` make it.
pub fn is_unique_path(path: &str) -> bool {
    Path::new(path).file_name().is_some_and(|name| {
        let name = name.as_encoded_bytes();
        name.len() > 33
            && name[32] == b'-'
            && name[..32]
                .iter()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
    })
}

/// How long a look at the disk may take, and how often a waiting judgment looks again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProofTimes {
    /// A look that takes longer cannot be told.
    pub check_within: Duration,
    /// How often the loop looks again for a parked judgment.
    pub retry_every: Duration,
}

impl Default for ProofTimes {
    #[cfg(not(test))]
    fn default() -> Self {
        ProofTimes {
            check_within: Duration::from_secs(10),
            retry_every: Duration::from_secs(30),
        }
    }

    /// In tests every proof a test does not set itself (the shared one included) looks again in milliseconds.
    #[cfg(test)]
    fn default() -> Self {
        ProofTimes {
            check_within: Duration::from_secs(5),
            retry_every: Duration::from_millis(20),
        }
    }
}

/// What a marker file says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkerRead {
    /// The marker carries this token.
    Token(String),
    /// The marker reads but carries no token line (a marker an older Octo wrote).
    OldText,
    /// The root is a folder that holds no marker.
    Absent,
    /// The root or its marker could not be read (a missing root, a dead mount, too slow).
    Unknown,
}

/// What can be told of one held file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileState {
    /// Its root is the folder it was filed in, and the file is there.
    Present,
    /// Its root is the folder it was filed in, and the file is not there.
    Gone,
    /// Nothing can be told now.
    CannotTell,
}

/// One held file's judgment, with the token the file carries from now on when it changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Judged {
    pub state: FileState,
    /// The token to store for the file now: set for a file stamped now (it had none, or its root's marker was lost
    /// and minted again while it was there). None when the file's token stays as it is.
    pub stamped: Option<String>,
}

impl Judged {
    pub const CANNOT_TELL: Judged = Judged {
        state: FileState::CannotTell,
        stamped: None,
    };

    fn told(state: FileState) -> Judged {
        Judged { state, stamped: None }
    }
}

/// The root a held path is judged under: the nearest folder above it named `held` or `lidarr-held` inside an
/// `.octo-incoming` folder, else the folder the path is in.
pub fn hold_root_of(path: &Path) -> Option<PathBuf> {
    let mut at = path.parent();
    while let Some(dir) = at {
        let named = dir
            .file_name()
            .is_some_and(|name| name == HELD_FOLDER_NAME || name == LIDARR_HOLD_FOLDER_NAME);
        let in_incoming = dir
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name == INCOMING_FOLDER_NAME);
        if named && in_incoming {
            return Some(dir.to_path_buf());
        }
        at = dir.parent();
    }
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(Path::to_path_buf)
}

/// The token in a marker's text, when it carries a well formed one.
pub fn token_in(text: &str) -> Option<String> {
    text.lines()
        .find_map(|line| line.trim().strip_prefix(TOKEN_PREFIX))
        .map(str::trim)
        .filter(|token| {
            token.len() == 32
                && token
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
        .map(str::to_string)
}

/// A fresh token.
pub fn new_token() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// Reads the marker file `marker` (in the folder `root`) now, on the calling thread.
pub fn read_marker_file_now(root: &Path, marker: &Path) -> MarkerRead {
    match std::fs::read_to_string(marker) {
        Ok(text) => token_in(&text).map_or(MarkerRead::OldText, MarkerRead::Token),
        Err(e) if e.kind() == ErrorKind::NotFound => match std::fs::metadata(root) {
            Ok(meta) if meta.is_dir() => MarkerRead::Absent,
            _ => MarkerRead::Unknown,
        },
        Err(_) => MarkerRead::Unknown,
    }
}

/// Reads `root`'s hold marker now, on the calling thread.
pub fn read_marker_now(root: &Path) -> MarkerRead {
    read_marker_file_now(root, &root.join(MARKER_NAME))
}

/// Writes `text` as the file `marker` whole: into a new file beside it, synced, then renamed into place. On the calling
/// thread; the caller holds the right to write it.
pub fn place_marker_now(marker: &Path, text: &str) -> std::io::Result<()> {
    let folder = marker.parent().unwrap_or(Path::new("."));
    let name = marker
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let written = folder.join(format!("{name}{MARKER_NEW_PREFIX}{}", new_token()));
    let placed = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&written)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&written, marker)
    })();
    if placed.is_err() {
        let _ = std::fs::remove_file(&written);
    }
    placed
}

/// Removes the marker files a crash left written but not renamed into place, beside `marker`.
pub fn remove_unplaced_markers_now(marker: &Path) {
    let (Some(folder), Some(name)) = (marker.parent(), marker.file_name()) else {
        return;
    };
    let prefix = format!("{}{MARKER_NEW_PREFIX}", name.to_string_lossy());
    let Ok(entries) = std::fs::read_dir(folder) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().starts_with(&prefix) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// A marker's whole text for `token`, under `head`.
pub fn marker_text(head: &str, token: &str) -> String {
    format!("{head}\n{TOKEN_PREFIX}{token}\n")
}

/// Settles `root`'s absent marker, the one place a hold marker is ever written, on the calling thread, one at a time per
/// root (waiting at most `wait` for that root's turn), reading the marker again under that lock first (a marker placed
/// meanwhile is the answer).
///
/// - **Heal.** When the unique paths ([`is_unique_path`]) registered under exactly one token for this root include one
///   that is there, the marker was lost (deleted by hand, or dropped by a write-back cache before upload): it is written
///   back with that token.
/// - **Mint.** When no registered path of this root is there, unique or not: a fresh token (a new root, or a bare mount
///   point, whose token then only ever stamps files filed into it).
///
/// An error, writing nothing, when the root cannot be read or written, when its turn did not come within `wait`, when
/// unique paths of more than one token are there, or when only paths that are not unique are there (a same-named file
/// in a bare folder must never speak for the share).
fn settle_now(root: &Path, wait: Duration) -> std::io::Result<String> {
    let turn = SETTLING.lock().entry(root.to_path_buf()).or_default().clone();
    let Some(_one) = turn.try_lock_for(wait) else {
        return Err(std::io::Error::other(format!(
            "another look at {} is still settling its marker",
            root.display()
        )));
    };
    std::fs::create_dir_all(root)?;
    let marker = root.join(MARKER_NAME);
    match read_marker_now(root) {
        MarkerRead::Token(token) => return Ok(token),
        MarkerRead::Absent => {}
        other => {
            return Err(std::io::Error::other(format!(
                "the marker in {} reads as {other:?}",
                root.display()
            )));
        }
    }
    let is_there = |path: &String| std::fs::metadata(path).is_ok_and(|meta| meta.is_file());
    let mut unique_there: Vec<String> = Vec::new();
    let mut plain_there = false;
    for (token, paths) in registered_in(root) {
        let (unique, plain): (Vec<&String>, Vec<&String>) =
            paths.iter().partition(|path| is_unique_path(path));
        if unique.into_iter().any(is_there) {
            unique_there.push(token);
        } else if plain.into_iter().any(is_there) {
            plain_there = true;
        }
    }
    let (token, healed) = match (unique_there.as_slice(), plain_there) {
        ([], false) => (new_token(), false),
        ([token], _) => (token.clone(), true),
        ([], true) => {
            warn!(
                "The marker of Octo's hold folder {} is gone and only held files with plain names are there; \
                 its held files wait until a uniquely named one shows the folder is the right one",
                root.display()
            );
            return Err(std::io::Error::other(format!(
                "the marker of {} is gone and no uniquely named held file is there",
                root.display()
            )));
        }
        _ => {
            warn!(
                "The marker of Octo's hold folder {} is gone and its held files carry different tokens; they wait",
                root.display()
            );
            return Err(std::io::Error::other(format!(
                "the marker of {} is gone and its held files carry different tokens",
                root.display()
            )));
        }
    };
    remove_unplaced_markers_now(&marker);
    place_marker_now(&marker, &marker_text(MARKER_HEAD, &token))?;
    if healed {
        warn!(
            "The marker of Octo's hold folder {} was lost while its held files are there; written back",
            root.display()
        );
    } else {
        info!("Marked {} as Octo's hold folder", root.display());
    }
    Ok(token)
}

/// Judges the files of one root now, on the calling thread, given the marker read before (`first`): a stamped file by
/// its token, an unstamped one stamped when it is there between two agreeing reads, an absent marker settled when a
/// file is there.
fn judge_root_now(
    root: &Path,
    first: &MarkerRead,
    files: &[(String, Option<String>)],
    wait: Duration,
) -> Vec<Judged> {
    let mut seen: Vec<std::io::Result<std::fs::Metadata>> =
        files.iter().map(|(path, _)| std::fs::metadata(path)).collect();
    let second = read_marker_now(root);
    let mut agreed = (*first == second).then_some(second.clone());
    // Another look in this process (such as `hold()`'s background stamp or a sibling resume on a
    // fresh folder) may settle the absent marker between `first` and `second`. Re-stat the files
    // strictly inside two agreeing `Token` reads so a mount swap still fails while a concurrent
    // mint succeeds cleanly.
    if agreed.is_none() && *first == MarkerRead::Absent && matches!(second, MarkerRead::Token(_)) {
        seen = files.iter().map(|(path, _)| std::fs::metadata(path)).collect();
        let third = read_marker_now(root);
        if third == second {
            agreed = Some(third);
        }
    }
    let is_file = |i: usize| seen[i].as_ref().is_ok_and(std::fs::Metadata::is_file);
    let state_of = |i: usize| match &seen[i] {
        Ok(meta) if meta.is_file() => FileState::Present,
        Err(e) if e.kind() == ErrorKind::NotFound => FileState::Gone,
        _ => FileState::CannotTell,
    };
    if agreed == Some(MarkerRead::Absent) && (0..files.len()).any(is_file) {
        match settle_now(root, wait) {
            Ok(token) => agreed = Some(MarkerRead::Token(token)),
            Err(e) => warn!("Could not mark {} as Octo's hold folder: {e}", root.display()),
        }
    }
    files
        .iter()
        .enumerate()
        .map(|(i, (_, token))| match (token, &agreed) {
            (Some(token), Some(MarkerRead::Token(marker))) if token == marker => Judged::told(state_of(i)),
            (None, Some(MarkerRead::Token(marker))) if is_file(i) => Judged {
                state: FileState::Present,
                stamped: Some(marker.clone()),
            },
            _ => Judged::CANNOT_TELL,
        })
        .collect()
}

/// Runs `work` on a helper thread and waits at most `limit` for it: None when it took longer.
pub fn look_within<T: Send + 'static>(
    limit: Duration,
    work: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let (send, answer) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("octo-folder-look".into())
        .spawn(move || {
            let _ = send.send(work());
        })
        .ok()?;
    answer.recv_timeout(limit).ok()
}

/// One marker read in flight for a root: when it started, and its answer once there.
struct Look {
    started: Instant,
    answer: Arc<(Mutex<Option<MarkerRead>>, Condvar)>,
}

/// Runs before every marker read on its helper thread, in tests (to hold a read up).
#[cfg(test)]
pub(crate) type BeforeRead = Arc<dyn Fn(&Path) + Send + Sync>;

/// A wake: answers whether it woke (false keeps the waiter parked).
pub type Wake = Arc<dyn Fn() -> bool + Send + Sync>;

/// A parked judgment: its files (each with its token) and what runs once none of them is left that cannot be told.
struct Waiter {
    key: String,
    files: Vec<(String, Option<String>)>,
    wake: Wake,
    /// Parked by code that keeps no tokens: each round judges its paths as [`FolderProof::judge_known`] does, by the
    /// token registered for each path then.
    known: bool,
}

/// The judge of held files, with its watchdog and its wait loop. One per store that holds files.
pub struct FolderProof {
    times: Mutex<ProofTimes>,
    /// The marker reads out now, by root.
    looks: Arc<Mutex<HashMap<PathBuf, Look>>>,
    /// In-flight file-judgment helper threads by root, each with a monotonic id and start time.
    judges: Arc<Mutex<HashMap<PathBuf, Vec<(u64, Instant)>>>>,
    next_judge_id: AtomicU64,
    waiters: Mutex<Vec<Waiter>>,
    /// Whether the wait loop runs.
    looping: Mutex<bool>,
    /// Cancelled on drop so a sleeping wait loop exits promptly.
    stop: CancellationToken,
    #[cfg(test)]
    pub(crate) before_read: Mutex<Option<BeforeRead>>,
    #[cfg(test)]
    pub(crate) before_judge: Mutex<Option<BeforeRead>>,
    /// How many asks joined a marker read already out, in tests.
    #[cfg(test)]
    pub(crate) joins: AtomicU64,
    #[cfg(test)]
    pub(crate) loop_done: Arc<tokio::sync::watch::Sender<bool>>,
}

impl Drop for FolderProof {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl FolderProof {
    pub fn new(times: ProofTimes) -> Arc<Self> {
        #[cfg(test)]
        #[allow(
            clippy::disallowed_methods,
            reason = "test-only proof that the wait loop ended, never a root's result"
        )]
        let (loop_done, _) = tokio::sync::watch::channel(false);
        Arc::new(FolderProof {
            times: Mutex::new(times),
            looks: Arc::default(),
            judges: Arc::default(),
            next_judge_id: AtomicU64::new(1),
            waiters: Mutex::new(Vec::new()),
            looping: Mutex::new(false),
            stop: CancellationToken::new(),
            #[cfg(test)]
            before_read: Mutex::new(None),
            #[cfg(test)]
            before_judge: Mutex::new(None),
            #[cfg(test)]
            joins: AtomicU64::new(0),
            #[cfg(test)]
            loop_done: Arc::new(loop_done),
        })
    }

    /// Changes how long a look may take and how often the loop looks again.
    pub fn set_times(&self, times: ProofTimes) {
        *self.times.lock() = times;
    }

    pub fn times(&self) -> ProofTimes {
        *self.times.lock()
    }

    /// `root`'s marker: a read already out for it is joined; one out longer than the limit answers Unknown at once and
    /// starts nothing. Waits at most `check_within`. The second value is true when the root is stuck (a read out past
    /// the limit, or this one timed out).
    fn marker(&self, root: &Path) -> (MarkerRead, bool) {
        let limit = self.times().check_within;
        let answer = {
            let mut looks = self.looks.lock();
            match looks.get(root) {
                Some(look) if look.started.elapsed() >= limit => return (MarkerRead::Unknown, true),
                Some(look) => {
                    #[cfg(test)]
                    self.joins.fetch_add(1, Ordering::SeqCst);
                    look.answer.clone()
                }
                None => {
                    let answer: Arc<(Mutex<Option<MarkerRead>>, Condvar)> = Arc::default();
                    let (slot, looks_left, owned) = (answer.clone(), self.looks.clone(), root.to_path_buf());
                    #[cfg(test)]
                    let before = self.before_read.lock().clone();
                    let started = std::thread::Builder::new()
                        .name("octo-folder-marker".into())
                        .spawn(move || {
                            #[cfg(test)]
                            if let Some(before) = before {
                                before(&owned);
                            }
                            let read = read_marker_now(&owned);
                            looks_left.lock().remove(&owned);
                            *slot.0.lock() = Some(read);
                            slot.1.notify_all();
                        });
                    if started.is_err() {
                        return (MarkerRead::Unknown, false);
                    }
                    looks.insert(
                        root.to_path_buf(),
                        Look {
                            started: Instant::now(),
                            answer: answer.clone(),
                        },
                    );
                    answer
                }
            }
        };
        let deadline = Instant::now() + limit;
        let mut read = answer.0.lock();
        while read.is_none() {
            if answer.1.wait_until(&mut read, deadline).timed_out() {
                break;
            }
        }
        match read.clone() {
            Some(found) => (found, false),
            None => {
                warn!(
                    "Reading the marker of {} took longer than {} ms; its held files cannot be told now",
                    root.display(),
                    limit.as_millis()
                );
                (MarkerRead::Unknown, true)
            }
        }
    }

    /// `root`'s marker through the watchdog: a read out for it joined, at most `check_within` waited, Unknown when it
    /// took longer or a read is already stuck. For sweeps, which delete only under a marker their own store carries.
    pub fn marker_of(&self, root: &Path) -> MarkerRead {
        self.marker(root).0
    }

    /// Judges each of `files` (a path with its token, None for a file not stamped yet), in order. Files of one root
    /// are looked at together. Blocks the calling thread for at most twice `check_within` per root.
    pub fn judge(&self, files: &[(String, Option<String>)]) -> Vec<Judged> {
        struct JudgeGuard {
            judges: Arc<Mutex<HashMap<PathBuf, Vec<(u64, Instant)>>>>,
            root: PathBuf,
            id: u64,
        }
        impl Drop for JudgeGuard {
            fn drop(&mut self) {
                let mut map = self.judges.lock();
                if let Some(list) = map.get_mut(&self.root) {
                    list.retain(|(id, _)| *id != self.id);
                    if list.is_empty() {
                        map.remove(&self.root);
                    }
                }
            }
        }

        let mut out = vec![Judged::CANNOT_TELL; files.len()];
        let mut by_root: BTreeMap<PathBuf, Vec<usize>> = BTreeMap::new();
        for (i, (path, _)) in files.iter().enumerate() {
            if let Some(root) = hold_root_of(Path::new(path)) {
                by_root.entry(root).or_default().push(i);
            }
        }
        for (root, indexes) in by_root {
            let (first, stuck) = self.marker(&root);
            if stuck {
                continue;
            }
            let wait = self.times().check_within;
            let judge_id = {
                let mut judges = self.judges.lock();
                if judges
                    .get(&root)
                    .is_some_and(|list| list.iter().any(|(_, started)| started.elapsed() >= wait))
                {
                    warn!(
                        "A previous look at held files in {} is still stuck past {} ms; they cannot be told now",
                        root.display(),
                        wait.as_millis()
                    );
                    continue;
                }
                let id = self.next_judge_id.fetch_add(1, Ordering::Relaxed);
                judges.entry(root.clone()).or_default().push((id, Instant::now()));
                id
            };
            let guard = JudgeGuard {
                judges: self.judges.clone(),
                root: root.clone(),
                id: judge_id,
            };
            let group: Vec<(String, Option<String>)> = indexes.iter().map(|&i| files[i].clone()).collect();
            let looked = root.clone();
            #[cfg(test)]
            let before_judge = self.before_judge.lock().clone();
            match look_within(wait, move || {
                let _guard = guard;
                #[cfg(test)]
                if let Some(before) = before_judge {
                    before(&looked);
                }
                judge_root_now(&looked, &first, &group, wait)
            }) {
                Some(judged) => {
                    for (i, judged) in indexes.into_iter().zip(judged) {
                        out[i] = judged;
                    }
                }
                None => warn!(
                    "Looking at held files in {} took longer than {} ms; they cannot be told now",
                    root.display(),
                    wait.as_millis()
                ),
            }
        }
        out
    }

    /// Judges `paths`, held by code that keeps no tokens: each path by the token the registry holds for it (any
    /// store's, or the "seen" owner's), an unregistered path by the unstamped rule. A path stamped here is registered
    /// under the "seen" owner, which no sweep reads.
    pub fn judge_known(&self, paths: &[String]) -> Vec<FileState> {
        let files: Vec<(String, Option<String>)> = paths
            .iter()
            .map(|path| (path.clone(), registered_token(path)))
            .collect();
        let judged = self.judge(&files);
        let stamped: Vec<(String, String)> = files
            .iter()
            .zip(&judged)
            .filter_map(|((path, _), judged)| judged.stamped.clone().map(|token| (path.clone(), token)))
            .collect();
        if !stamped.is_empty() {
            add_seen(stamped);
        }
        judged.into_iter().map(|judged| judged.state).collect()
    }

    /// [`Self::judge`] off the async runtime's threads.
    pub async fn judge_async(self: &Arc<Self>, files: Vec<(String, Option<String>)>) -> Vec<Judged> {
        let me = self.clone();
        let count = files.len();
        tokio::task::spawn_blocking(move || me.judge(&files))
            .await
            .unwrap_or_else(|_| vec![Judged::CANNOT_TELL; count])
    }

    /// [`Self::judge_known`] off the async runtime's threads.
    pub async fn judge_known_async(self: &Arc<Self>, paths: Vec<String>) -> Vec<FileState> {
        let me = self.clone();
        let count = paths.len();
        tokio::task::spawn_blocking(move || me.judge_known(&paths))
            .await
            .unwrap_or_else(|_| vec![FileState::CannotTell; count])
    }

    /// Parks `wake` under `key` until every one of `files` can be told: a stamped file present or gone, an unstamped
    /// file seen present. A key parked already keeps its first wake and takes the new files. Starts the wait loop when
    /// it is not running. Call from inside the async runtime.
    pub fn park(self: &Arc<Self>, key: &str, files: Vec<(String, Option<String>)>, wake: Wake) {
        self.park_waiter(key, files, wake, false);
    }

    /// Removes any parked waiter under `key`.
    pub fn unpark(&self, key: &str) {
        self.waiters.lock().retain(|waiter| waiter.key != key);
    }

    fn park_waiter(
        self: &Arc<Self>,
        key: &str,
        files: Vec<(String, Option<String>)>,
        wake: Wake,
        known: bool,
    ) {
        if files.is_empty() {
            self.unpark(key);
            return;
        }
        {
            let mut waiters = self.waiters.lock();
            match waiters.iter_mut().find(|waiter| waiter.key == key) {
                Some(waiter) => waiter.files = files,
                None => waiters.push(Waiter {
                    key: key.to_string(),
                    files,
                    wake,
                    known,
                }),
            }
        }
        let mut looping = self.looping.lock();
        if *looping {
            return;
        }
        *looping = true;
        drop(looping);
        let weak = Arc::downgrade(self);
        let stop = self.stop.clone();
        #[cfg(test)]
        let loop_done = self.loop_done.clone();
        #[cfg(test)]
        let _ = loop_done.send(false);
        tokio::spawn(async move {
            Self::wait_loop(
                weak,
                stop,
                #[cfg(test)]
                loop_done,
            )
            .await;
        });
    }

    /// The keys parked now.
    pub fn parked(&self) -> Vec<String> {
        self.waiters
            .lock()
            .iter()
            .map(|waiter| waiter.key.clone())
            .collect()
    }

    /// Waits holding no gated lock until every one of `paths` (held by code that keeps no tokens)
    /// can be told, judged as [`Self::judge_known`] judges them. Answers at once when they can be
    /// told now.
    pub async fn wait_told_unlocked(self: &Arc<Self>, unlocked: &mut Unlocked, paths: Vec<String>) {
        struct UnparkGuard {
            proof: Arc<FolderProof>,
            key: String,
        }
        impl Drop for UnparkGuard {
            fn drop(&mut self) {
                self.proof.unpark(&self.key);
            }
        }

        if self
            .judge_known_async(paths.clone())
            .await
            .iter()
            .all(|state| *state != FileState::CannotTell)
        {
            return;
        }
        let (tx, rx) = root_channel(false);
        let files: Vec<(String, Option<String>)> = paths.iter().map(|path| (path.clone(), None)).collect();
        // A fresh key per wait, so two waits on the same files never share or steal a wake.
        let key = format!("told:{}", new_token());
        let _unpark = UnparkGuard {
            proof: self.clone(),
            key: key.clone(),
        };
        self.park_waiter(
            &key,
            files,
            Arc::new(move || {
                tx.send_if_modified(|done| {
                    if *done {
                        false
                    } else {
                        *done = true;
                        true
                    }
                });
                true
            }),
            true,
        );
        let _ = rx.wait_for(unlocked, |done| *done).await;
    }

    /// Looks at every parked judgment once now, waking each that can be told. Call from inside the async runtime.
    pub fn poke(self: &Arc<Self>) {
        let me = self.clone();
        tokio::spawn(async move { me.round().await });
    }

    /// One look at every parked judgment: each whose files can be told now is woken, and stays parked when its wake
    /// answers false. Answers how many wait on.
    async fn round(self: &Arc<Self>) -> usize {
        let asked: Vec<(String, Vec<(String, Option<String>)>, bool)> = self
            .waiters
            .lock()
            .iter()
            .map(|waiter| (waiter.key.clone(), waiter.files.clone(), waiter.known))
            .collect();
        let mut told: HashSet<String> = HashSet::new();
        for (key, files, known) in asked {
            let states: Vec<FileState> = if known {
                let paths = files.into_iter().map(|(path, _)| path).collect();
                self.judge_known_async(paths).await
            } else {
                self.judge_async(files)
                    .await
                    .into_iter()
                    .map(|judged| judged.state)
                    .collect()
            };
            // Woken only once nothing of it is left that cannot be told: the run gate's own rule.
            if !states.is_empty() && states.iter().all(|state| *state != FileState::CannotTell) {
                told.insert(key);
            }
        }
        let ready: Vec<(String, Wake)> = self
            .waiters
            .lock()
            .iter()
            .filter(|waiter| told.contains(&waiter.key))
            .map(|waiter| (waiter.key.clone(), waiter.wake.clone()))
            .collect();
        for (key, wake) in ready {
            if wake() {
                self.waiters.lock().retain(|waiter| waiter.key != key);
            }
        }
        self.waiters.lock().len()
    }

    /// Looks again every `retry_every` while any judgment is parked; ends when none is left or the proof is dropped.
    async fn wait_loop(
        weak: Weak<Self>,
        stop: CancellationToken,
        #[cfg(test)] loop_done: Arc<tokio::sync::watch::Sender<bool>>,
    ) {
        #[cfg(test)]
        struct DoneGuard(Arc<tokio::sync::watch::Sender<bool>>);
        #[cfg(test)]
        impl Drop for DoneGuard {
            fn drop(&mut self) {
                let _ = self.0.send(true);
            }
        }
        #[cfg(test)]
        let _done = DoneGuard(loop_done);

        loop {
            let retry_every = match weak.upgrade() {
                Some(me) => me.times().retry_every,
                None => return,
            };
            tokio::select! {
                _ = stop.cancelled() => return,
                _ = tokio::time::sleep(retry_every) => {}
            }
            let Some(me) = weak.upgrade() else {
                return;
            };
            let left = me.round().await;
            if left > 0 {
                warn!("{left} held downloads wait for their download folder to come back");
            }
            let waiters = me.waiters.lock();
            if waiters.is_empty() {
                // Ended under the waiters' lock, so a park after this starts a new loop.
                *me.looping.lock() = false;
                return;
            }
        }
    }
}

// ---- the shared proof -----------------------------------------------------------------------------------------

/// The proof for code that keeps no tokens (the download pipeline, the library-action executor).
pub fn shared() -> &'static Arc<FolderProof> {
    static SHARED: std::sync::OnceLock<Arc<FolderProof>> = std::sync::OnceLock::new();
    SHARED.get_or_init(|| FolderProof::new(ProofTimes::default()))
}

// ---- the path registry ----------------------------------------------------------------------------------------

/// Maximum number of paths retained under [`SEEN_OWNER`].
const MAX_SEEN_PATHS: usize = 2_048;

#[derive(Default)]
struct PathRegistry {
    by_owner: BTreeMap<u64, HashMap<PathBuf, HashMap<String, HashSet<String>>>>,
    seen_order: IndexMap<String, (PathBuf, String)>,
}

impl PathRegistry {
    fn register<'a>(&mut self, owner: u64, files: impl IntoIterator<Item = (&'a str, &'a str)>) {
        let mut by_root: HashMap<PathBuf, HashMap<String, HashSet<String>>> = HashMap::new();
        for (path, token) in files {
            if let Some(root) = hold_root_of(Path::new(path)) {
                by_root
                    .entry(root)
                    .or_default()
                    .entry(token.to_string())
                    .or_default()
                    .insert(path.to_string());
            }
        }
        if by_root.is_empty() {
            self.by_owner.remove(&owner);
        } else {
            self.by_owner.insert(owner, by_root);
        }
    }

    fn remove_seen_entry(&mut self, root: &Path, token: &str, path: &str) {
        let Some(seen) = self.by_owner.get_mut(&SEEN_OWNER) else {
            return;
        };
        if let Some(tokens) = seen.get_mut(root) {
            if let Some(paths) = tokens.get_mut(token) {
                paths.remove(path);
                if paths.is_empty() {
                    tokens.remove(token);
                }
            }
            if tokens.is_empty() {
                seen.remove(root);
            }
        }
        if seen.is_empty() {
            self.by_owner.remove(&SEEN_OWNER);
        }
    }

    fn add_seen(&mut self, stamped: Vec<(String, String)>, cap: usize) {
        for (path, token) in stamped {
            let Some(root) = hold_root_of(Path::new(&path)) else {
                continue;
            };
            if let Some((old_root, old_token)) = self.seen_order.shift_remove(&path) {
                self.remove_seen_entry(&old_root, &old_token, &path);
            }
            self.by_owner
                .entry(SEEN_OWNER)
                .or_default()
                .entry(root.clone())
                .or_default()
                .entry(token.clone())
                .or_default()
                .insert(path.clone());
            self.seen_order.insert(path, (root, token));
            while self.seen_order.len() > cap {
                if let Some((evicted_path, (evicted_root, evicted_token))) =
                    self.seen_order.shift_remove_index(0)
                {
                    self.remove_seen_entry(&evicted_root, &evicted_token, &evicted_path);
                }
            }
        }
    }

    fn registered_token(&self, path: &str) -> Option<String> {
        let root = hold_root_of(Path::new(path))?;
        let mut found: Option<String> = None;
        for (owner, roots) in self.by_owner.iter().rev() {
            let Some(tokens) = roots.get(&root) else {
                continue;
            };
            if let Some((token, _)) = tokens.iter().find(|(_, paths)| paths.contains(path)) {
                found = Some(token.clone());
                if *owner != SEEN_OWNER {
                    break;
                }
            }
        }
        found
    }

    fn registered_in(&self, root: &Path) -> HashMap<String, HashSet<String>> {
        let mut merged: HashMap<String, HashSet<String>> = HashMap::new();
        for roots in self.by_owner.values() {
            if let Some(tokens) = roots.get(root) {
                for (token, paths) in tokens {
                    merged
                        .entry(token.clone())
                        .or_default()
                        .extend(paths.iter().cloned());
                }
            }
        }
        merged
    }

    fn owner_knows(&self, owner: u64, root: &Path, token: &str) -> bool {
        owner != SEEN_OWNER
            && self
                .by_owner
                .get(&owner)
                .and_then(|roots| roots.get(root))
                .is_some_and(|tokens| tokens.contains_key(token))
    }
}

/// Every path each store's records stamped, by store, root and token.
static REGISTRY: LazyLock<Mutex<PathRegistry>> = LazyLock::new(|| Mutex::new(PathRegistry::default()));

/// The owner of the paths [`FolderProof::judge_known`] stamped: it lives as long as the process, and no sweep reads it.
pub const SEEN_OWNER: u64 = 0;

/// The next store id.
static NEXT_OWNER: AtomicU64 = AtomicU64::new(1);

/// A fresh id for a store that registers its paths.
pub fn new_owner() -> u64 {
    NEXT_OWNER.fetch_add(1, Ordering::Relaxed)
}

/// Replaces every path `owner` registered with `files` (each a path with its token).
pub fn register<'a>(owner: u64, files: impl IntoIterator<Item = (&'a str, &'a str)>) {
    REGISTRY.lock().register(owner, files);
}

/// Adds paths stamped by code that keeps no tokens under [`SEEN_OWNER`].
fn add_seen(stamped: Vec<(String, String)>) {
    REGISTRY.lock().add_seen(stamped, MAX_SEEN_PATHS);
}

/// The token any owner registered for `path`, when one did (a store's own first, then the "seen" owner's).
pub fn registered_token(path: &str) -> Option<String> {
    REGISTRY.lock().registered_token(path)
}

/// Every token registered for `root` by any owner, with its paths.
fn registered_in(root: &Path) -> HashMap<String, HashSet<String>> {
    REGISTRY.lock().registered_in(root)
}

/// Whether `owner`'s own records carry `token` for `root`: what a sweep needs before it deletes there.
pub fn owner_knows(owner: u64, root: &Path, token: &str) -> bool {
    REGISTRY.lock().owner_knows(owner, root, token)
}

/// Returns every registered hold folder located under `music_root` together with its registered
/// marker tokens, sorted deterministically by folder path.
pub fn registered_holds_under(music_root: &Path) -> Vec<(PathBuf, HashSet<String>)> {
    let norm_root = crate::services::gate::gated_fs::normalize_lexical(music_root).path;
    let mut by_root: BTreeMap<PathBuf, HashSet<String>> = BTreeMap::new();
    for roots in REGISTRY.lock().by_owner.values() {
        for (root, tokens) in roots {
            let norm_hold = crate::services::gate::gated_fs::normalize_lexical(root).path;
            if norm_hold.starts_with(&norm_root) {
                by_root
                    .entry(norm_hold)
                    .or_default()
                    .extend(tokens.keys().cloned());
            }
        }
    }
    by_root.into_iter().collect()
}

/// Writes `token` as `root`'s marker file through `gated_fs` under `passes`, flushing the temporary
/// file before renaming it into place and cleaning up the temporary file on failure.
pub fn place_marker_with_pass(passes: &PassSet, root: &Path, token: &str) -> Result<(), GatedFsError> {
    let temp = root.join(format!("{MARKER_NAME}{MARKER_NEW_PREFIX}{}", new_token()));
    let (mut file, temp_made) = gated_fs::create_new(passes, &temp)?;
    let write_res = file
        .write_all(marker_text(MARKER_HEAD, token).as_bytes())
        .and_then(|()| file.sync_all());
    drop(file);
    if let Err(io_err) = write_res {
        let _ = gated_fs::undo_create(&temp_made);
        return Err(GatedFsError::UnrootedIo {
            op: "place_marker_write",
            path: temp,
            source: io_err,
        });
    }
    if let Err(err) = gated_fs::rename(passes, &temp, root.join(MARKER_NAME)) {
        if !matches!(err, GatedFsError::Stale(_) | GatedFsError::NeedsGate(_))
            && !err
                .as_root_file()
                .is_some_and(crate::services::gate::gated_fs::RootFileError::is_lost_disk)
        {
            let _ = gated_fs::undo_create(&temp_made);
        }
        return Err(err);
    }
    Ok(())
}

/// Removes any half-written temporary marker files under `root` through `gated_fs` under `passes`.
pub fn remove_unplaced_markers_with_pass(passes: &PassSet, root: &Path) -> Result<(), GatedFsError> {
    let prefix = format!("{MARKER_NAME}{MARKER_NEW_PREFIX}");
    let entries = match gated_fs::read_dir(passes, root) {
        Ok(entries) => entries,
        Err(err) if err.is_not_found() => return Ok(()),
        Err(err) => return Err(err),
    };
    for entry in entries {
        if entry.name.to_string_lossy().starts_with(&prefix) {
            let path = root.join(&entry.name);
            match gated_fs::remove_file(passes, &path) {
                Ok(()) => {}
                Err(err) if err.is_not_found() => {}
                Err(err) => return Err(err),
            }
        }
    }
    Ok(())
}

/// Ensures `root` exists and holds a valid `.octo-folder` marker through `gated_fs` under `passes`,
/// returning its token (restoring a registered token when its files are still present, or minting
/// a new one when `root` is empty).
pub fn settle_marker_with_pass(passes: &PassSet, root: &Path) -> Result<Option<String>, GatedFsError> {
    let _ = gated_fs::create_dir_all(passes, root)?;
    remove_unplaced_markers_with_pass(passes, root)?;
    let marker = root.join(MARKER_NAME);
    match gated_fs::read_to_string(passes, &marker) {
        Ok(text) => {
            if let Some(token) = token_in(&text) {
                return Ok(Some(token));
            }
        }
        Err(err) if err.is_not_found() => {}
        Err(err) => return Err(err),
    }

    let registered = registered_in(root);
    let mut matched: Option<String> = None;
    for (token, paths) in &registered {
        let mut present = false;
        for path in paths {
            match gated_fs::stat(passes, path) {
                Ok(st) if st.is_file() => {
                    present = true;
                    break;
                }
                Ok(_) => {}
                Err(err) if err.is_not_found() => {}
                Err(err) => return Err(err),
            }
        }
        if present {
            if matched.is_some() {
                return Ok(None);
            }
            matched = Some(token.clone());
        }
    }
    if let Some(token) = matched {
        place_marker_with_pass(passes, root, &token)?;
        return Ok(Some(token));
    }
    if !registered.is_empty() {
        return Ok(None);
    }
    let token = new_token();
    place_marker_with_pass(passes, root, &token)?;
    Ok(Some(token))
}

#[cfg(test)]
#[path = "folder_token_tests.rs"]
mod tests;
