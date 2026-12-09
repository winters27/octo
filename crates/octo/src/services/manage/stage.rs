//! Staged selections: a selection too large for one request, sent in parts before the action
//! that uses it. Held in memory only, keyed by selection id with its owner, and dropped 10
//! minutes after its last part. Nothing is written until the action takes a complete stage.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use parking_lot::Mutex;

use super::errors::{ManageError, octo_code, words};
use super::selection::valid_run_id;
use super::service::ManageClock;

pub const STAGE_TTL_MS: i64 = 600_000;
pub const MAX_PART_ENTRIES: usize = 5_000;
pub const MAX_PARTS: u32 = 40;
pub const MAX_OPEN_PER_USER: usize = 2;
pub const MAX_TOTAL_BYTES: usize = 32 << 20;
/// What one held string costs beyond its bytes, counted against the total.
const ENTRY_OVERHEAD: usize = 32;

/// Who staged a selection, and its id.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct StageKey {
    pub user: String,
    pub run_id: String,
}

/// One part as it arrives.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StagePart {
    pub run_id: String,
    pub part: u32,
    pub parts: u32,
    pub ids: Vec<String>,
    pub exclude: Vec<String>,
    /// Song id to change stamp, for the part's `ids`.
    pub stamps: BTreeMap<String, String>,
    /// The select-all rules (JSON text), on part 1 of a stage of `exclude` parts.
    pub rules: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageAck {
    pub run_id: String,
    pub have: u32,
    pub parts: u32,
}

/// A whole stage, its parts joined in part order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Staged {
    pub ids: Vec<String>,
    pub exclude: Vec<String>,
    pub rules: Option<String>,
    pub stamps: BTreeMap<String, String>,
}

struct Chunk {
    ids: Vec<String>,
    exclude: Vec<String>,
    stamps: BTreeMap<String, String>,
    rules: Option<String>,
    bytes: usize,
}

struct Held {
    key: StageKey,
    parts: u32,
    /// The stage holds `exclude` parts (a select-all) rather than `ids` parts.
    excludes: bool,
    chunks: BTreeMap<u32, Chunk>,
    bytes: usize,
    touched_ms: i64,
}

pub struct StageStore {
    clock: Arc<dyn ManageClock>,
    limit_bytes: usize,
    held: Mutex<HashMap<String, Held>>,
}

fn user_key(user: &str) -> String {
    user.trim().to_lowercase()
}

fn chunk_bytes(part: &StagePart, stamps: &BTreeMap<String, String>) -> usize {
    let strings = part
        .ids
        .iter()
        .chain(part.exclude.iter())
        .map(|id| id.len() + ENTRY_OVERHEAD)
        .sum::<usize>();
    let marks = stamps
        .iter()
        .map(|(id, stamp)| id.len() + stamp.len() + ENTRY_OVERHEAD)
        .sum::<usize>();
    strings + marks + part.rules.as_ref().map_or(0, String::len)
}

fn bad_part() -> ManageError {
    ManageError::bad_param(words::BAD_PART)
}

fn stage_twice() -> ManageError {
    ManageError::new(10, octo_code::STAGE_TWICE, words::STAGE_TWICE)
}

fn stage_owner() -> ManageError {
    ManageError::new(50, octo_code::STAGE_OWNER, words::STAGE_OWNER)
}

fn stage_expired() -> ManageError {
    ManageError::new(10, octo_code::STAGE_EXPIRED, words::STAGE_EXPIRED)
}

fn check_complete(stage: &Held, owner: &str) -> Result<(), ManageError> {
    if stage.key.user != owner {
        return Err(stage_owner());
    }
    if let Some(missing) = (1..=stage.parts).find(|part| !stage.chunks.contains_key(part)) {
        return Err(ManageError::part_missing(missing, stage.parts));
    }
    if stage.excludes && stage.chunks.get(&1).is_none_or(|chunk| chunk.rules.is_none()) {
        return Err(ManageError::missing());
    }
    Ok(())
}

impl StageStore {
    pub fn new(clock: Arc<dyn ManageClock>) -> StageStore {
        StageStore::with_limit(clock, MAX_TOTAL_BYTES)
    }

    /// A store whose total cap is `limit_bytes` (tests use a small one).
    pub fn with_limit(clock: Arc<dyn ManageClock>, limit_bytes: usize) -> StageStore {
        StageStore {
            clock,
            limit_bytes,
            held: Mutex::new(HashMap::new()),
        }
    }

    /// The total cap across everyone's stages.
    pub fn limit(&self) -> usize {
        self.limit_bytes
    }

    /// Adds one part. A part sent again replaces the earlier copy.
    pub fn put(&self, user: &str, part: StagePart) -> Result<StageAck, ManageError> {
        if !valid_run_id(&part.run_id) {
            return Err(ManageError::bad_param(words::BAD_RUN_ID));
        }
        if part.parts == 0 || part.parts > MAX_PARTS || part.part == 0 || part.part > part.parts {
            return Err(bad_part());
        }
        if part.ids.len() > MAX_PART_ENTRIES
            || part.exclude.len() > MAX_PART_ENTRIES
            || part.stamps.len() > MAX_PART_ENTRIES
        {
            return Err(ManageError::new(10, octo_code::TOO_LARGE, words::TOO_LARGE));
        }
        if !part.ids.is_empty() && !part.exclude.is_empty() {
            return Err(stage_twice());
        }
        if part.rules.is_some() && (part.part != 1 || !part.ids.is_empty()) {
            return Err(stage_twice());
        }
        if part.ids.is_empty() && part.exclude.is_empty() {
            return Err(ManageError::missing());
        }
        let excludes = !part.exclude.is_empty();
        let stamps = if excludes {
            BTreeMap::new()
        } else {
            part.stamps.clone()
        };
        let bytes = chunk_bytes(&part, &stamps);
        let owner = user_key(user);
        let now = self.clock.now_ms();
        let mut held = self.held.lock();
        held.retain(|_, stage| now - stage.touched_ms < STAGE_TTL_MS);
        match held.get(&part.run_id) {
            Some(stage) => {
                if stage.key.user != owner {
                    return Err(stage_owner());
                }
                if stage.parts != part.parts {
                    return Err(bad_part());
                }
                if stage.excludes != excludes {
                    return Err(stage_twice());
                }
            }
            None => {
                let open = held.values().filter(|stage| stage.key.user == owner).count();
                if open >= MAX_OPEN_PER_USER {
                    return Err(ManageError::new(
                        10,
                        octo_code::STAGE_OPEN_LIMIT,
                        words::STAGE_OPEN_LIMIT,
                    ));
                }
            }
        }
        let replaced = held
            .get(&part.run_id)
            .and_then(|stage| stage.chunks.get(&part.part))
            .map_or(0, |chunk| chunk.bytes);
        let total: usize = held.values().map(|stage| stage.bytes).sum();
        if total - replaced + bytes > self.limit_bytes {
            return Err(ManageError::new(10, octo_code::STAGE_BUSY, words::STAGE_BUSY));
        }
        let stage = held.entry(part.run_id.clone()).or_insert_with(|| Held {
            key: StageKey {
                user: owner,
                run_id: part.run_id.clone(),
            },
            parts: part.parts,
            excludes,
            chunks: BTreeMap::new(),
            bytes: 0,
            touched_ms: now,
        });
        let chunk = Chunk {
            ids: part.ids,
            exclude: part.exclude,
            stamps,
            rules: part.rules,
            bytes,
        };
        if let Some(old) = stage.chunks.insert(part.part, chunk) {
            stage.bytes -= old.bytes;
        }
        stage.bytes += bytes;
        stage.touched_ms = now;
        Ok(StageAck {
            run_id: part.run_id,
            have: u32::try_from(stage.chunks.len()).unwrap_or(u32::MAX),
            parts: stage.parts,
        })
    }

    /// Takes a complete stage. A missing part is named and the stage stays, so the client can
    /// send it again.
    pub fn take(&self, user: &str, run_id: &str) -> Result<Staged, ManageError> {
        let owner = user_key(user);
        let now = self.clock.now_ms();
        let mut held = self.held.lock();
        held.retain(|_, stage| now - stage.touched_ms < STAGE_TTL_MS);
        let Some(stage) = held.get(run_id) else {
            return Err(stage_expired());
        };
        check_complete(stage, &owner)?;
        let Some(stage) = held.remove(run_id) else {
            return Err(stage_expired());
        };
        let mut staged = Staged::default();
        for (_, chunk) in stage.chunks {
            staged.ids.extend(chunk.ids);
            staged.exclude.extend(chunk.exclude);
            staged.stamps.extend(chunk.stamps);
            if chunk.rules.is_some() {
                staged.rules = chunk.rules;
            }
        }
        Ok(staged)
    }

    /// A complete stage, joined, left in place: [`StageStore::remove`] drops it once the change
    /// that uses it is written. A missing part is named, so the client can send it again.
    pub fn peek(&self, user: &str, run_id: &str) -> Result<Staged, ManageError> {
        let owner = user_key(user);
        let now = self.clock.now_ms();
        let mut held = self.held.lock();
        held.retain(|_, stage| now - stage.touched_ms < STAGE_TTL_MS);
        let Some(stage) = held.get(run_id) else {
            return Err(stage_expired());
        };
        check_complete(stage, &owner)?;
        let mut staged = Staged::default();
        for chunk in stage.chunks.values() {
            staged.ids.extend(chunk.ids.iter().cloned());
            staged.exclude.extend(chunk.exclude.iter().cloned());
            staged
                .stamps
                .extend(chunk.stamps.iter().map(|(id, stamp)| (id.clone(), stamp.clone())));
            if chunk.rules.is_some() {
                staged.rules.clone_from(&chunk.rules);
            }
        }
        Ok(staged)
    }

    /// Drops `user`'s stage `run_id`. Another person's stage of that id is left alone.
    pub fn remove(&self, user: &str, run_id: &str) {
        let owner = user_key(user);
        let mut held = self.held.lock();
        if held.get(run_id).is_some_and(|stage| stage.key.user == owner) {
            held.remove(run_id);
        }
    }

    /// Bytes held across everyone's live stages.
    pub fn held_bytes(&self) -> usize {
        let now = self.clock.now_ms();
        let mut held = self.held.lock();
        held.retain(|_, stage| now - stage.touched_ms < STAGE_TTL_MS);
        held.values().map(|stage| stage.bytes).sum()
    }

    /// `user`'s live stages.
    pub fn open_count(&self, user: &str) -> usize {
        let owner = user_key(user);
        let now = self.clock.now_ms();
        let mut held = self.held.lock();
        held.retain(|_, stage| now - stage.touched_ms < STAGE_TTL_MS);
        held.values().filter(|stage| stage.key.user == owner).count()
    }
}
