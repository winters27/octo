//! Whether there is memory to save tags onto a full copy of a file. The tag library reads the
//! whole file into memory for MP4, Ogg, Opus, WAV and FLAC saves, so such a save waits for room
//! for 1.5 times the file. The room is read from `/proc/meminfo` and the cgroup v2 files under
//! a root folder (`/` in production, a test folder in tests).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use octo_media::tags::Format;
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;

use crate::services::gate::tag_commit::SaveGuard;
use crate::services::manage::service::ManageClock;

/// The words for an item that waited for memory and did not get it.
pub const NOT_ENOUGH_MEMORY: &str = "Not enough free memory to edit this file right now. Try again shortly.";
/// How long an item waits for room.
pub const MEM_WAIT_MS: u64 = 60_000;
/// How often a waiting item looks again.
pub const MEM_CHECK_MS: u64 = 1_000;

/// Why a save did not get its room.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum MemShort {
    #[error("{}", NOT_ENOUGH_MEMORY)]
    NoRoom,
    #[error("the change was stopped while it waited for memory")]
    Stopped,
}

/// Whether a full-copy save of this format holds the whole file in memory. MP3 and AIFF writers
/// shift in chunks or write only their tag chunk.
pub fn needs_room(format: Format) -> bool {
    matches!(format, Format::Mp4 | Format::Ogg | Format::Wav | Format::Flac)
}

/// The memory a save of a `size`-byte file needs: 1.5 times the file, rounded up.
pub fn needed(size: u64) -> u64 {
    size.saturating_add(size.div_ceil(2))
}

/// Reads the room under `root`.
#[derive(Clone, Debug)]
pub struct MemRoom {
    root: PathBuf,
}

impl MemRoom {
    pub fn new(root: impl Into<PathBuf>) -> MemRoom {
        MemRoom { root: root.into() }
    }

    /// The memory a save may use now: the smaller of the cgroup's room and `MemAvailable`; one
    /// of them when the other cannot be read; unlimited when neither can.
    pub fn room(&self) -> u64 {
        match (self.cgroup_room(), self.mem_available()) {
            (Some(cgroup), Some(available)) => cgroup.min(available),
            (Some(cgroup), None) => cgroup,
            (None, Some(available)) => available,
            (None, None) => u64::MAX,
        }
    }

    /// `MemAvailable` in bytes, which already counts reclaimable cache.
    fn mem_available(&self) -> Option<u64> {
        let text = fs::read_to_string(self.root.join("proc/meminfo")).ok()?;
        let line = text.lines().find(|line| line.starts_with("MemAvailable:"))?;
        let mut parts = line["MemAvailable:".len()..].split_whitespace();
        let number: u64 = parts.next()?.parse().ok()?;
        match parts.next() {
            Some("kB") | None => Some(number.saturating_mul(1024)),
            Some(_) => None,
        }
    }

    /// `memory.max - (memory.current - inactive_file)`, each step held at 0, when the cgroup has
    /// a limit. No limit (`max`), no files, or an unreadable `memory.current`: none. An unreadable
    /// `inactive_file` counts as 0.
    fn cgroup_room(&self) -> Option<u64> {
        let dir = self.root.join("sys/fs/cgroup");
        let max = fs::read_to_string(dir.join("memory.max")).ok()?;
        let max = max.trim();
        if max == "max" {
            return None;
        }
        let limit: u64 = max.parse().ok()?;
        let current: u64 = fs::read_to_string(dir.join("memory.current"))
            .ok()?
            .trim()
            .parse()
            .ok()?;
        let inactive = inactive_file(&dir.join("memory.stat")).unwrap_or(0);
        Some(limit.saturating_sub(current.saturating_sub(inactive)))
    }

    /// Waits until there is room to save a `size`-byte file, looking again every second on
    /// `clock` for up to 60 seconds. `stop` ends the wait at once.
    pub fn wait_for(
        &self,
        size: u64,
        clock: &dyn ManageClock,
        stop: &CancellationToken,
    ) -> Result<(), MemShort> {
        let need = needed(size);
        let mut waited = 0u64;
        loop {
            if stop.is_cancelled() {
                return Err(MemShort::Stopped);
            }
            if self.room() >= need {
                return Ok(());
            }
            if waited >= MEM_WAIT_MS {
                return Err(MemShort::NoRoom);
            }
            if !clock.wait(MEM_CHECK_MS, stop) {
                return Err(MemShort::Stopped);
            }
            waited += MEM_CHECK_MS;
        }
    }
}

fn inactive_file(path: &Path) -> Option<u64> {
    let text = fs::read_to_string(path).ok()?;
    text.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        (parts.next()? == "inactive_file")
            .then(|| parts.next()?.parse().ok())
            .flatten()
    })
}

/// The save guard a Manage run sets around each file's commit: a full-copy save of a format
/// that buffers the whole file waits for its room. It keeps why it refused, so the run can say
/// so in its own words.
pub struct MemGuard {
    room: MemRoom,
    clock: Arc<dyn ManageClock>,
    stop: CancellationToken,
    short: Mutex<Option<MemShort>>,
}

impl MemGuard {
    pub fn new(room: MemRoom, clock: Arc<dyn ManageClock>, stop: CancellationToken) -> Arc<MemGuard> {
        Arc::new(MemGuard {
            room,
            clock,
            stop,
            short: Mutex::new(None),
        })
    }

    /// Why the last refused save did not get its room; `None` when none was refused.
    pub fn short(&self) -> Option<MemShort> {
        *self.short.lock()
    }
}

impl SaveGuard for MemGuard {
    fn before_full_save(&self, format: Format, size: u64) -> Result<(), String> {
        if !needs_room(format) {
            return Ok(());
        }
        match self.room.wait_for(size, &*self.clock, &self.stop) {
            Ok(()) => Ok(()),
            Err(short) => {
                *self.short.lock() = Some(short);
                Err(short.to_string())
            }
        }
    }
}
