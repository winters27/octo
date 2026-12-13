//! The SQL functions a rules read uses on a library reader: `octo_fold`, the text fold rule
//! matching compares with, and `octo_ann`, one person's annotations from a snapshot the read
//! sets up on its own thread.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::marker::PhantomData;
use std::sync::Arc;

use octo_store::OpenOptions;
use rusqlite::Connection;
use rusqlite::functions::{Context, FunctionFlags};
use rusqlite::types::{Value, ValueRef};

/// What `octo_ann` fails with when no rules read set up a snapshot on this thread.
pub const OUTSIDE_A_RULES_READ: &str = "octo_ann used outside a rules read";

/// One item's annotation for one person.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AnnRow {
    pub starred: bool,
    pub starred_utc: Option<String>,
    pub rating: i64,
    pub play_count: i64,
    pub last_played_utc: Option<String>,
}

/// One person's annotations by item type and item id.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AnnCache {
    pub songs: HashMap<String, AnnRow>,
    pub albums: HashMap<String, AnnRow>,
    pub artists: HashMap<String, AnnRow>,
    /// When each rating was given, by item type and item id.
    pub rated_songs: HashMap<String, String>,
    pub rated_albums: HashMap<String, String>,
    pub rated_artists: HashMap<String, String>,
}

impl AnnCache {
    fn of_kind(&self, kind: &str) -> Option<&HashMap<String, AnnRow>> {
        match kind {
            "song" => Some(&self.songs),
            "album" => Some(&self.albums),
            "artist" => Some(&self.artists),
            _ => None,
        }
    }

    fn rated_of_kind(&self, kind: &str) -> Option<&HashMap<String, String>> {
        match kind {
            "song" => Some(&self.rated_songs),
            "album" => Some(&self.rated_albums),
            "artist" => Some(&self.rated_artists),
            _ => None,
        }
    }
}

thread_local! {
    static CURRENT: RefCell<Option<Arc<AnnCache>>> = const { RefCell::new(None) };
}

/// The snapshot `octo_ann` reads on this thread, from [`AnnScope::set`] until the scope drops.
/// Create it inside the read closure, on the thread that runs the statement.
#[must_use = "the snapshot is cleared when the scope drops"]
pub struct AnnScope {
    previous: Option<Arc<AnnCache>>,
    /// Keeps the scope on the thread whose slot it set.
    _thread: PhantomData<*const ()>,
}

impl AnnScope {
    pub fn set(cache: Arc<AnnCache>) -> AnnScope {
        let previous = CURRENT.with(|slot| slot.borrow_mut().replace(cache));
        AnnScope {
            previous,
            _thread: PhantomData,
        }
    }
}

impl Drop for AnnScope {
    fn drop(&mut self) {
        let previous = self.previous.take();
        CURRENT.with(|slot| *slot.borrow_mut() = previous);
    }
}

/// What `octo_in_set` fails with when no rules read set up its id sets on this thread.
pub const OUTSIDE_A_SETS_READ: &str = "octo_in_set used outside a rules read";

/// The song id sets a rules read binds its playlist rules to, by position.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IdSets {
    pub sets: Vec<HashSet<String>>,
}

thread_local! {
    static SETS: RefCell<Option<Arc<IdSets>>> = const { RefCell::new(None) };
}

/// The id sets `octo_in_set` reads on this thread, from [`SetScope::set`] until the scope
/// drops. Create it inside the read closure, on the thread that runs the statement.
#[must_use = "the sets are cleared when the scope drops"]
pub struct SetScope {
    previous: Option<Arc<IdSets>>,
    /// Keeps the scope on the thread whose slot it set.
    _thread: PhantomData<*const ()>,
}

impl SetScope {
    pub fn set(sets: Arc<IdSets>) -> SetScope {
        let previous = SETS.with(|slot| slot.borrow_mut().replace(sets));
        SetScope {
            previous,
            _thread: PhantomData,
        }
    }
}

impl Drop for SetScope {
    fn drop(&mut self) {
        let previous = self.previous.take();
        SETS.with(|slot| *slot.borrow_mut() = previous);
    }
}

/// Registers `octo_fold`, `octo_ann`, `octo_in_set` and `octo_shuffle` on a library connection:
/// top-level SQL only, never in a view, trigger or index.
pub fn reader_init(conn: &Connection) -> rusqlite::Result<()> {
    let flags =
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC | FunctionFlags::SQLITE_DIRECTONLY;
    conn.create_scalar_function("octo_fold", 1, flags, fold)?;
    conn.create_scalar_function("octo_ann", 3, flags, ann)?;
    conn.create_scalar_function("octo_in_set", 2, flags, in_set)?;
    conn.create_scalar_function("octo_shuffle", 2, flags, shuffle)
}

/// The options the library database opens with: the rule functions on every reader.
pub fn library_open_options() -> OpenOptions {
    OpenOptions {
        reader_init: Some(reader_init),
        ..OpenOptions::default()
    }
}

/// The fold rule matching uses: trimmed, then lower case by Unicode's rules. NULL stays NULL.
fn fold(ctx: &mut Context<'_>) -> rusqlite::Result<Option<String>> {
    Ok(match ctx.get_raw(0) {
        ValueRef::Null => None,
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
            if let Ok(text) = std::str::from_utf8(bytes)
                && text.is_ascii()
            {
                Some(text.trim().to_ascii_lowercase())
            } else {
                Some(String::from_utf8_lossy(bytes).trim().to_lowercase())
            }
        }
        ValueRef::Integer(n) => Some(n.to_string()),
        ValueRef::Real(x) => Some(x.to_string()),
    })
}

fn ann(ctx: &mut Context<'_>) -> rusqlite::Result<Value> {
    let kind: String = ctx.get(0)?;
    let id: Option<String> = ctx.get(1)?;
    let field: String = ctx.get(2)?;
    CURRENT.with(|slot| {
        let slot = slot.borrow();
        let Some(cache) = slot.as_ref() else {
            return Err(rusqlite::Error::UserFunctionError(OUTSIDE_A_RULES_READ.into()));
        };
        if field == "rated_utc" {
            let Some(times) = cache.rated_of_kind(&kind) else {
                return Err(rusqlite::Error::UserFunctionError(
                    format!("octo_ann has no item type {kind}").into(),
                ));
            };
            return Ok(id
                .as_deref()
                .and_then(|id| times.get(id))
                .map_or(Value::Null, |time| Value::Text(time.clone())));
        }
        let Some(items) = cache.of_kind(&kind) else {
            return Err(rusqlite::Error::UserFunctionError(
                format!("octo_ann has no item type {kind}").into(),
            ));
        };
        field_value(id.as_deref().and_then(|id| items.get(id)), &field)
    })
}

/// A field of an item's annotation; a missing item is 0, or NULL for a time.
fn field_value(row: Option<&AnnRow>, field: &str) -> rusqlite::Result<Value> {
    let text = |value: Option<&String>| value.map_or(Value::Null, |t| Value::Text(t.clone()));
    Ok(match field {
        "starred" => Value::Integer(i64::from(row.is_some_and(|r| r.starred))),
        "starred_utc" => text(row.and_then(|r| r.starred_utc.as_ref())),
        "rating" => Value::Integer(row.map_or(0, |r| r.rating)),
        "play_count" => Value::Integer(row.map_or(0, |r| r.play_count)),
        "last_played_utc" => text(row.and_then(|r| r.last_played_utc.as_ref())),
        other => {
            return Err(rusqlite::Error::UserFunctionError(
                format!("octo_ann has no field {other}").into(),
            ));
        }
    })
}

/// `octo_in_set(n, id)`: 1 when `id` is in set `n` of this thread's [`SetScope`], else 0.
fn in_set(ctx: &mut Context<'_>) -> rusqlite::Result<i64> {
    let index: i64 = ctx.get(0)?;
    let id: Option<String> = ctx.get(1)?;
    SETS.with(|slot| {
        let slot = slot.borrow();
        let Some(sets) = slot.as_ref() else {
            return Err(rusqlite::Error::UserFunctionError(OUTSIDE_A_SETS_READ.into()));
        };
        let Some(set) = usize::try_from(index).ok().and_then(|index| sets.sets.get(index)) else {
            return Err(rusqlite::Error::UserFunctionError(
                format!("octo_in_set has no set {index}").into(),
            ));
        };
        Ok(i64::from(id.is_some_and(|id| set.contains(&id))))
    })
}

/// A row's place in the random order of `seed`: the row and the seed mixed through the
/// SplitMix64 finalizer, so each seed orders the rows independently of every other seed.
/// The key is never negative.
pub fn shuffle_key(row: i64, seed: u32) -> i64 {
    let mut x = (row as u64) ^ (u64::from(seed) << 32);
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^= x >> 31;
    (x >> 1) as i64
}

/// `octo_shuffle(row, seed)`: [`shuffle_key`] of the row for the seed.
fn shuffle(ctx: &mut Context<'_>) -> rusqlite::Result<i64> {
    let row: i64 = ctx.get(0)?;
    let seed: i64 = ctx.get(1)?;
    let seed = u32::try_from(seed)
        .map_err(|_| rusqlite::Error::UserFunctionError(format!("octo_shuffle has no seed {seed}").into()))?;
    Ok(shuffle_key(row, seed))
}
