//! Counts the rows a compiled list holds, one range of row keys at a time, so a count stops
//! at its time budget with what it has found. Exact counts are kept per list and per state of
//! what the list reads.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, params_from_iter};
use serde::Serialize;

use crate::services::user_data::rule_fns::{AnnCache, AnnScope, SetScope};
use crate::services::user_data::{AnnotationVersion, PlaylistVersion};

use super::paging::{ListCtx, ListError, annotations_for};
use super::rules_sql::Compiled;

/// How long one count reads before it answers "at least".
pub const COUNT_BUDGET: Duration = Duration::from_millis(50);
/// Row keys one count statement covers.
pub const COUNT_CHUNK: i64 = 5000;
/// Counts kept before the cache starts over.
pub const COUNTS_KEPT: usize = 256;

const DAY_MS: i64 = 86_400_000;

/// A count, exact or a floor when the budget ran out first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Counted {
    Exact(u64),
    AtLeast(u64),
}

impl Counted {
    pub fn value(self) -> u64 {
        match self {
            Counted::Exact(count) | Counted::AtLeast(count) => count,
        }
    }

    pub fn is_exact(self) -> bool {
        matches!(self, Counted::Exact(_))
    }
}

/// Counts the rows `compiled` shows, `chunk` row keys per statement. `budget` is asked between
/// statements; when it answers `false` the count so far comes back as a floor. The first
/// statement always runs. The caller sets the annotation and id set scopes.
pub fn count_in_chunks(
    conn: &Connection,
    compiled: &Compiled,
    chunk: i64,
    budget: &mut dyn FnMut() -> bool,
) -> rusqlite::Result<Counted> {
    let kind = compiled.kind;
    let row = kind.row_expr();
    let (low, high): (Option<i64>, Option<i64>) = conn.query_row(
        &format!("SELECT min({row}), max({row}) FROM {}", kind.walk_table()),
        [],
        |found| Ok((found.get(0)?, found.get(1)?)),
    )?;
    let (Some(low), Some(high)) = (low, high) else {
        return Ok(Counted::Exact(0));
    };
    let text = format!(
        "SELECT count(*) FROM {} WHERE {row} > ? AND {row} <= ? AND ({})",
        kind.from_sql(),
        compiled.filter.text
    );
    let mut stmt = conn.prepare_cached(&text)?;
    let chunk = chunk.max(1);
    let mut total = 0u64;
    let mut from = low.saturating_sub(1);
    loop {
        let to = from.saturating_add(chunk).min(high);
        let mut params = vec![SqlValue::Integer(from), SqlValue::Integer(to)];
        params.extend(compiled.filter.params.iter().cloned());
        let found: i64 = stmt.query_row(params_from_iter(params.iter()), |found| found.get(0))?;
        total += u64::try_from(found).unwrap_or(0);
        if to >= high {
            return Ok(Counted::Exact(total));
        }
        from = to;
        if !budget() {
            return Ok(Counted::AtLeast(total));
        }
    }
}

/// Every row `compiled` shows to `owner`, counted to the end.
pub async fn count_exact(ctx: ListCtx<'_>, owner: &str, compiled: &Arc<Compiled>) -> Result<u64, ListError> {
    let (_, ann) = annotations_for(ctx, owner, compiled).await?;
    let compiled = Arc::clone(compiled);
    let counted = ctx
        .library
        .read(move |conn| {
            let _ann = AnnScope::set(ann);
            let _sets = SetScope::set(Arc::clone(&compiled.sets));
            count_in_chunks(conn, &compiled, COUNT_CHUNK, &mut || true)
        })
        .await?;
    Ok(counted.value())
}

/// What a kept count depends on: the list, the library's commits, this run of Octo, the
/// owner's annotations when the list reads them, the playlists when it names any, the day.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CountKey {
    pub fingerprint: String,
    pub library_commits: u64,
    pub boot: u64,
    pub annotation: Option<AnnotationVersion>,
    pub playlists: Option<PlaylistVersion>,
    pub day: i64,
}

/// A number chosen once per run of Octo.
pub fn boot_id() -> u64 {
    static BOOT: OnceLock<u64> = OnceLock::new();
    *BOOT.get_or_init(rand::random)
}

/// Exact counts by [`CountKey`].
#[derive(Debug, Default)]
pub struct CountCache {
    kept: Mutex<HashMap<CountKey, u64>>,
}

impl CountCache {
    pub fn new() -> CountCache {
        CountCache::default()
    }

    pub fn len(&self) -> usize {
        self.kept.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.kept.lock().is_empty()
    }

    /// The key of `compiled`'s count. `ann_version` is the version the counted annotation
    /// snapshot was read at (see `UserDataService::ann_snapshot`), never the live version, so a
    /// count over an older snapshot is never kept under a newer version.
    pub fn key(
        &self,
        ctx: ListCtx<'_>,
        compiled: &Compiled,
        ann_version: Option<AnnotationVersion>,
        library_commits: u64,
        now_ms: i64,
    ) -> CountKey {
        CountKey {
            fingerprint: compiled.fingerprint.clone(),
            library_commits,
            boot: boot_id(),
            annotation: if compiled.uses_annotations {
                ann_version
            } else {
                None
            },
            playlists: compiled.uses_playlists.then(|| ctx.user_data.playlist_version()),
            day: now_ms.div_euclid(DAY_MS),
        }
    }

    /// The rows `compiled` shows to `owner`: a kept exact count when nothing it reads moved,
    /// else a count under [`COUNT_BUDGET`]. Only exact counts are kept.
    pub async fn count(
        &self,
        ctx: ListCtx<'_>,
        owner: &str,
        compiled: &Arc<Compiled>,
        library_commits: u64,
        now_ms: i64,
    ) -> Result<Counted, ListError> {
        let (ann_version, ann) = annotations_for(ctx, owner, compiled).await?;
        self.count_with(ctx, compiled, ann_version, ann, library_commits, now_ms)
            .await
    }

    /// [`CountCache::count`] over the annotation snapshot `ann`, the one the request's page
    /// read, kept under `ann_version`, the version that snapshot was read at. A list that reads
    /// annotations with no version is counted but never kept.
    pub async fn count_with(
        &self,
        ctx: ListCtx<'_>,
        compiled: &Arc<Compiled>,
        ann_version: Option<AnnotationVersion>,
        ann: Arc<AnnCache>,
        library_commits: u64,
        now_ms: i64,
    ) -> Result<Counted, ListError> {
        let key = self.key(ctx, compiled, ann_version, library_commits, now_ms);
        let keep = !compiled.uses_annotations || ann_version.is_some();
        let kept = if keep {
            self.kept.lock().get(&key).copied()
        } else {
            None
        };
        if let Some(count) = kept {
            return Ok(Counted::Exact(count));
        }
        let walked = Arc::clone(compiled);
        let counted = ctx
            .library
            .read(move |conn| {
                let _ann = AnnScope::set(ann);
                let _sets = SetScope::set(Arc::clone(&walked.sets));
                let deadline = Instant::now() + COUNT_BUDGET;
                count_in_chunks(conn, &walked, COUNT_CHUNK, &mut || Instant::now() < deadline)
            })
            .await?;
        if keep && let Counted::Exact(count) = counted {
            let mut kept = self.kept.lock();
            if kept.len() >= COUNTS_KEPT && !kept.contains_key(&key) {
                kept.clear();
            }
            kept.insert(key, count);
        }
        Ok(counted)
    }
}
