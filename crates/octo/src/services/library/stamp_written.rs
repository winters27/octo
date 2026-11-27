//! The time Octo gives a file it just wrote: a whole second, later than any time the file had.
//!
//! The library sits on a mount (rclone over pCloud) that keeps times at whole seconds, so a time
//! with a fraction reads back cut down once the file is uploaded, and Navidrome then reports a
//! time Octo never recorded. Octo sets the time itself, to the second, right after the write: on
//! the writing handle before it closes when Octo holds it, or by path straight after a library
//! closed the file, through a handle opened only to set the time (never a write open, which the
//! mount would take as another change to upload). The `+1 s` makes the time strictly later than
//! the one the file had, so Navidrome, which re-reads a file only when its time moved on, reads it.

use std::fs::{File, OpenOptions};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use octo_core::common::Clock;
use octo_core::library::generated_playlist_service::dotnet_ticks;
use tracing::warn;

use super::navidrome_song_path_resolver::get_full_path;

/// .NET ticks in one second.
pub const SECOND_TICKS: i64 = 10_000_000;

/// Whether two times, as .NET ticks, fall in the same whole second.
pub fn same_second(a: i64, b: i64) -> bool {
    a.div_euclid(SECOND_TICKS) == b.div_euclid(SECOND_TICKS)
}

/// Whether two file times fall in the same whole second; two absent times are the same.
pub fn same_second_time(a: Option<SystemTime>, b: Option<SystemTime>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => floor_second(a) == floor_second(b),
        (None, None) => true,
        _ => false,
    }
}

/// Where the time is set.
pub enum StampTarget<'a> {
    /// The handle Octo wrote the file through, still open.
    Handle(&'a File),
    /// The path of a file a library wrote and closed.
    Path,
}

/// A file's size and time (.NET ticks) as Octo stamped it, for the file it was made for. Only
/// [`Stamper::stamp`] makes one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stamp {
    path: String,
    size: i64,
    ticks: i64,
}

impl Stamp {
    /// The file's full path.
    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn size(&self) -> i64 {
        self.size
    }

    pub fn ticks(&self) -> i64 {
        self.ticks
    }

    /// A stamp of the file as it stands, its time left as it is (tests).
    #[cfg(test)]
    pub(crate) fn of_file(path: &str) -> Stamp {
        let metadata = std::fs::metadata(path).expect("a file");
        Stamp {
            path: get_full_path(path),
            size: metadata.len() as i64,
            ticks: ticks_of(metadata.modified().expect("a time")),
        }
    }

    /// Whether this stamp was made for the file at `path`.
    pub fn is_for(&self, path: &str) -> bool {
        get_full_path(path) == self.path
    }
}

/// How a stamp went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stamped {
    At(Stamp),
    /// The time could not be set, or reads back as another: the file as the write left it.
    Unstamped {
        size: i64,
        ticks: i64,
    },
}

impl Stamped {
    /// The file's size and time (.NET ticks) after the write, whichever way it went.
    pub fn file_state(&self) -> (i64, i64) {
        match self {
            Stamped::At(stamp) => (stamp.size, stamp.ticks),
            Stamped::Unstamped { size, ticks } => (*size, *ticks),
        }
    }

    /// [`Self::file_state`] as a size in bytes and a time, as the tidy journal keeps them.
    pub fn file_time(&self) -> (u64, chrono::DateTime<chrono::Utc>) {
        let (size, ticks) = self.file_state();
        (u64::try_from(size).unwrap_or(0), time_of_ticks(ticks))
    }

    pub fn stamp(&self) -> Option<&Stamp> {
        match self {
            Stamped::At(stamp) => Some(stamp),
            Stamped::Unstamped { .. } => None,
        }
    }
}

/// The time a file at `path` shows now, or None when there is no file.
pub fn time_of(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path)
        .ok()
        .filter(|metadata| metadata.is_file())?
        .modified()
        .ok()
}

/// A time cut down to its whole second.
fn floor_second(time: SystemTime) -> SystemTime {
    match time.duration_since(UNIX_EPOCH) {
        Ok(since) => UNIX_EPOCH + Duration::from_secs(since.as_secs()),
        Err(before) => {
            let back = before.duration();
            let whole = back.as_secs() + u64::from(back.subsec_nanos() > 0);
            UNIX_EPOCH - Duration::from_secs(whole)
        }
    }
}

fn ticks_of(time: SystemTime) -> i64 {
    dotnet_ticks(chrono::DateTime::<chrono::Utc>::from(time))
}

/// .NET ticks at 1970-01-01.
const UNIX_TICKS: i64 = 621_355_968_000_000_000;

/// A time given as .NET ticks.
pub fn time_of_ticks(ticks: i64) -> chrono::DateTime<chrono::Utc> {
    let since = ticks - UNIX_TICKS;
    let seconds = since.div_euclid(SECOND_TICKS);
    let nanos = (since.rem_euclid(SECOND_TICKS) * 100) as u32;
    chrono::DateTime::from_timestamp(seconds, nanos).unwrap_or_default()
}

/// A permission refusal is said once a run.
static REFUSAL_SAID: AtomicBool = AtomicBool::new(false);

/// Sets a time on an open file (tests replace it).
pub type SetTime = Arc<dyn Fn(&File, SystemTime) -> std::io::Result<()> + Send + Sync>;

/// Gives files Octo wrote their time. Cheap to clone.
#[derive(Clone)]
pub struct Stamper {
    clock: Clock,
    set: Option<SetTime>,
    bump: Option<Bump>,
}

impl Default for Stamper {
    fn default() -> Self {
        Stamper::new(Clock::system())
    }
}

impl Stamper {
    pub fn new(clock: Clock) -> Self {
        Stamper {
            clock,
            set: None,
            bump: None,
        }
    }

    /// This stamper with the time set by `set` instead of the file system (tests).
    pub fn setting_with(mut self, set: SetTime) -> Self {
        self.set = Some(set);
        self
    }

    /// Sets the file's time to `max(now, before + 1 s)` in whole seconds, then reads it back.
    /// `before` is the time the file at this path had before the write, None when there was none.
    pub fn stamp(&self, target: StampTarget<'_>, path: &Path, before: Option<SystemTime>) -> Stamped {
        let now = floor_second(SystemTime::from(self.clock.now()));
        let after_before = before.map(|before| floor_second(before) + Duration::from_secs(1));
        let time = after_before.map_or(now, |after| after.max(now));
        let set = match target {
            StampTarget::Handle(file) => self.set_on(file, time),
            StampTarget::Path => open_for_time(path).and_then(|file| self.set_on(&file, time)),
        };
        let Some((size, shown)) = std::fs::metadata(path)
            .ok()
            .filter(|metadata| metadata.is_file())
            .and_then(|metadata| Some((metadata.len() as i64, metadata.modified().ok()?)))
        else {
            return Stamped::Unstamped { size: 0, ticks: 0 };
        };
        let stamp = |shown: SystemTime| {
            Stamped::At(Stamp {
                path: get_full_path(&path.to_string_lossy()),
                size,
                ticks: ticks_of(shown),
            })
        };
        let unstamped = Stamped::Unstamped {
            size,
            ticks: ticks_of(shown),
        };
        match set {
            Ok(()) if shown == time => stamp(shown),
            Ok(()) => unstamped,
            // Setting an exact time needs the file's owner, writing it only write access. The time
            // the write left serves when it is a later second than the one before.
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                if !REFUSAL_SAID.swap(true, Ordering::SeqCst) {
                    warn!(
                        "Octo may write {} but not set its time: {e}. Files it writes keep the time the write gave them",
                        path.display()
                    );
                }
                let later = |shown: SystemTime| {
                    before.is_none_or(|before| floor_second(shown) > floor_second(before))
                };
                if later(shown) {
                    return stamp(shown);
                }
                // Navidrome reads a file again only when its time moved past the row's, so the
                // time is moved on the way writing allows: once the clock is past the second
                // before, the file is written to its own length.
                let Some(before) = before else {
                    return unstamped;
                };
                self.wait_past(floor_second(before) + Duration::from_secs(1));
                let bumped = self
                    .bump_on(path)
                    .ok()
                    .and_then(|()| std::fs::metadata(path).ok())
                    .and_then(|metadata| Some((metadata.len() as i64, metadata.modified().ok()?)));
                match bumped {
                    Some((bumped_size, bumped_time)) if bumped_size == size && later(bumped_time) => {
                        stamp(bumped_time)
                    }
                    _ => unstamped,
                }
            }
            Err(_) => unstamped,
        }
    }

    fn set_on(&self, file: &File, time: SystemTime) -> std::io::Result<()> {
        match &self.set {
            Some(set) => set(file, time),
            None => file.set_modified(time),
        }
    }

    /// Waits until the clock is past `time`, a little over a second at most.
    fn wait_past(&self, time: SystemTime) {
        for _ in 0..25 {
            if SystemTime::from(self.clock.now()) >= time {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Moves a file's time on with write access alone: opened to write, never truncated, and set
    /// to the length it has.
    fn bump_on(&self, path: &Path) -> std::io::Result<()> {
        if let Some(bump) = &self.bump {
            return bump(path);
        }
        let file = OpenOptions::new().write(true).truncate(false).open(path)?;
        let length = file.metadata()?.len();
        file.set_len(length)
    }

    /// This stamper with the time moved on by `bump` instead of the file system (tests).
    pub fn bumping_with(mut self, bump: Bump) -> Self {
        self.bump = Some(bump);
        self
    }
}

/// Moves a file's time on with write access alone (tests replace it).
pub type Bump = Arc<dyn Fn(&Path) -> std::io::Result<()> + Send + Sync>;

/// A handle on the file that can set its time and never writes it.
fn open_for_time(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_WRITE_ATTRIBUTES: enough to set the time, no right to the file's data.
        options.access_mode(0x0100);
    }
    #[cfg(not(windows))]
    options.read(true);
    options.open(path)
}

#[cfg(test)]
#[path = "stamp_written_tests.rs"]
mod tests;
