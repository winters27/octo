//! Pages through a compiled list by keyset: the sort values and id of the last row served,
//! never an offset. A list led by an annotation key walks the request's annotation snapshot
//! group by group, the same snapshot its filter reads; every other order walks `library.db`'s
//! own indexes.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use octo_store::{Store, StoreError};
use rusqlite::types::{Value as SqlValue, ValueRef};
use rusqlite::{Connection, Row, params_from_iter};
use serde::{Deserialize, Serialize};

use crate::services::accounts::AccountService;
use crate::services::user_data::rule_fns::{AnnCache, AnnRow, AnnScope, SetScope};
use crate::services::user_data::{
    AnnColumn, AnnGroup, AnnValue, AnnotationVersion, ItemType, PlaylistRecord, UserDataError,
    UserDataService,
};

use super::counts;
use super::rules::{Field, RuleError, Rules, words};
use super::rules_sql::{self, CompileInput, Compiled, KeyExpr, ListKind, PlaylistBindings, Sql, SqlScope};

/// Most rows one page holds.
pub const MAX_PAGE: usize = 500;
/// Rows one round of a library walk reads, and the most ids one lookup binds.
pub const ROUND_ROWS: usize = 1000;
/// Rounds one page reads before it answers with what it found and a cursor.
pub const MAX_ROUNDS: usize = 20;
/// Annotation groups at most this big are read whole and sorted in memory.
pub const WHOLE_GROUP: u64 = 2000;
/// Annotation groups read from the index at once.
pub const GROUPS_AT_ONCE: usize = 64;
/// What a cursor that no longer fits its list is refused with.
pub const BAD_CURSOR: &str = "That list position is no longer valid. Load the list again.";

/// The two databases a list reads.
#[derive(Clone, Copy)]
pub struct ListCtx<'a> {
    pub library: &'a Store,
    pub user_data: &'a UserDataService,
    /// Whose libraries each smart playlist a rule names holds songs from.
    pub accounts: &'a AccountService,
}

/// One row of a list: its row key in the walked table and its public id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub row: i64,
    pub id: String,
}

/// One page and the cursor of the next, if there is more.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub next: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum ListError {
    #[error("{0}")]
    Rule(#[from] RuleError),
    #[error("{0}")]
    Store(#[from] StoreError),
    #[error("{0}")]
    UserData(#[from] UserDataError),
    #[error("That list position is no longer valid. Load the list again.")]
    BadCursor,
}

/// A sort value as SQLite gave it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SortVal {
    Int(i64),
    Real(f64),
    Text(String),
}

impl SortVal {
    fn read(row: &Row<'_>, index: usize) -> rusqlite::Result<SortVal> {
        match row.get_ref(index)? {
            ValueRef::Integer(number) => Ok(SortVal::Int(number)),
            ValueRef::Real(number) => Ok(SortVal::Real(number)),
            ValueRef::Text(text) => Ok(SortVal::Text(String::from_utf8_lossy(text).into_owned())),
            other => Err(rusqlite::Error::InvalidColumnType(
                index,
                String::new(),
                other.data_type(),
            )),
        }
    }

    fn sql_value(&self) -> SqlValue {
        match self {
            SortVal::Int(number) => SqlValue::Integer(*number),
            SortVal::Real(number) => SqlValue::Real(*number),
            SortVal::Text(text) => SqlValue::Text(text.clone()),
        }
    }

    /// The order SQLite gives: numbers by value and before text, text by its bytes.
    pub fn cmp_sql(&self, other: &SortVal) -> Ordering {
        match (self, other) {
            (SortVal::Int(a), SortVal::Int(b)) => a.cmp(b),
            (SortVal::Int(a), SortVal::Real(b)) => (*a as f64).total_cmp(b),
            (SortVal::Real(a), SortVal::Int(b)) => a.total_cmp(&(*b as f64)),
            (SortVal::Real(a), SortVal::Real(b)) => a.total_cmp(b),
            (SortVal::Text(a), SortVal::Text(b)) => a.as_bytes().cmp(b.as_bytes()),
            (SortVal::Text(_), _) => Ordering::Greater,
            (_, SortVal::Text(_)) => Ordering::Less,
        }
    }

    fn holds(&self, value: &AnnValue) -> bool {
        match (self, value) {
            (SortVal::Int(a), AnnValue::Int(b)) => a == b,
            (SortVal::Text(a), AnnValue::Text(b)) => a == b,
            _ => false,
        }
    }
}

/// The sort values and id of a row.
pub(crate) type Position = (Vec<SortVal>, String);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Phase {
    #[serde(rename = "l")]
    Library,
    #[serde(rename = "a")]
    Annotated,
    #[serde(rename = "u")]
    Unannotated,
}

/// Where a list stopped: the phase, the annotation group, the last position, whether the
/// group is done, the rows served and the random seed. Sent as base64url JSON.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Cursor {
    p: Phase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    g: Option<AnnValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    l: Option<Vec<SortVal>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    i: Option<String>,
    #[serde(default)]
    x: bool,
    #[serde(default)]
    n: u64,
    #[serde(default)]
    s: u32,
}

impl Cursor {
    fn start(compiled: &Compiled) -> Cursor {
        let p = match compiled.keys.first() {
            Some(key) if key.ann.is_some() => {
                if key.desc {
                    Phase::Annotated
                } else {
                    Phase::Unannotated
                }
            }
            _ => Phase::Library,
        };
        Cursor {
            p,
            g: None,
            l: None,
            i: None,
            x: false,
            n: 0,
            s: compiled.seed,
        }
    }

    pub fn decode(text: &str) -> Result<Cursor, ListError> {
        let bytes = URL_SAFE_NO_PAD
            .decode(text.trim())
            .map_err(|_| ListError::BadCursor)?;
        serde_json::from_slice(&bytes).map_err(|_| ListError::BadCursor)
    }

    pub fn encode(&self) -> String {
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(self).unwrap_or_default())
    }

    pub fn seed(&self) -> u32 {
        self.s
    }

    /// Rows served before this cursor.
    pub fn served(&self) -> u64 {
        self.n
    }

    fn position(&self) -> Option<Position> {
        self.i.clone().map(|id| (self.l.clone().unwrap_or_default(), id))
    }

    fn set_position(&mut self, last: Option<Position>) {
        if let Some((keys, id)) = last {
            self.l = Some(keys);
            self.i = Some(id);
        }
    }

    fn enter(&mut self, phase: Phase) {
        self.p = phase;
        self.g = None;
        self.l = None;
        self.i = None;
        self.x = false;
    }

    /// Whether the cursor was made for this list: its seed, its kind of walk, its keys.
    fn fits(&self, compiled: &Compiled) -> bool {
        let leading_ann = compiled.keys.first().is_some_and(|key| key.ann.is_some());
        let walked = if leading_ann {
            compiled.keys.len().saturating_sub(1)
        } else {
            compiled.keys.len()
        };
        let phase = match self.p {
            Phase::Library => !leading_ann,
            Phase::Annotated | Phase::Unannotated => leading_ann,
        };
        let keys = self.i.is_none() || self.l.as_ref().map_or(0, Vec::len) == walked;
        self.s == compiled.seed && phase && keys
    }
}

/// The seed a list compiles with: the cursor's, or a new one for a first page.
pub fn seed_of(cursor: Option<&str>) -> Result<u32, ListError> {
    match cursor {
        Some(text) => Ok(Cursor::decode(text)?.s),
        None => Ok(rand::random()),
    }
}

/// `owner`'s annotation snapshot and the version it was read at when the list reads
/// annotations; no version and an empty snapshot otherwise.
pub(crate) async fn annotations_for(
    ctx: ListCtx<'_>,
    owner: &str,
    compiled: &Compiled,
) -> Result<(Option<AnnotationVersion>, Arc<AnnCache>), ListError> {
    if compiled.uses_annotations {
        let (version, ann) = ctx.user_data.ann_snapshot(owner).await?;
        Ok((Some(version), ann))
    } else {
        Ok((None, Arc::new(AnnCache::default())))
    }
}

/// One annotation column of one item type in a snapshot, as `(value, item id)` sorted by
/// value then id, annotated items only: the order the column's index gives, read from the
/// snapshot so the walk and the filter agree on every value.
pub(crate) struct AnnIndex {
    entries: Vec<(AnnValue, String)>,
}

/// An item's value in `column` when the item counts as annotated for it.
fn annotated_value(row: &AnnRow, column: AnnColumn) -> Option<AnnValue> {
    match column {
        AnnColumn::Rating => (row.rating > 0).then_some(AnnValue::Int(row.rating)),
        AnnColumn::PlayCount => (row.play_count > 0).then_some(AnnValue::Int(row.play_count)),
        AnnColumn::LastPlayed => row
            .last_played_utc
            .as_ref()
            .filter(|text| !text.is_empty())
            .map(|text| AnnValue::Text(text.clone())),
        AnnColumn::Starred => row.starred.then_some(AnnValue::Int(1)),
    }
}

impl AnnIndex {
    pub(crate) fn of(ann: &AnnCache, item: ItemType, column: AnnColumn) -> AnnIndex {
        let rows = match item {
            ItemType::Song => &ann.songs,
            ItemType::Album => &ann.albums,
            ItemType::Artist => &ann.artists,
        };
        let mut entries: Vec<(AnnValue, String)> = rows
            .iter()
            .filter_map(|(id, row)| annotated_value(row, column).map(|value| (value, id.clone())))
            .collect();
        entries.sort_unstable();
        AnnIndex { entries }
    }

    /// The values in sort order with how many items hold each; `after` starts past a value,
    /// or at it when `inclusive`.
    pub(crate) fn groups(
        &self,
        desc: bool,
        after: Option<&AnnValue>,
        inclusive: bool,
        limit: usize,
    ) -> Vec<AnnGroup> {
        let mut groups: Vec<AnnGroup> = Vec::new();
        for (value, _) in &self.entries {
            match groups.last_mut() {
                Some(group) if &group.value == value => group.count += 1,
                _ => groups.push(AnnGroup {
                    value: value.clone(),
                    count: 1,
                }),
            }
        }
        if desc {
            groups.reverse();
        }
        groups
            .into_iter()
            .filter(|group| match after {
                None => true,
                Some(after) => match (desc, inclusive) {
                    (true, false) => &group.value < after,
                    (true, true) => &group.value <= after,
                    (false, false) => &group.value > after,
                    (false, true) => &group.value >= after,
                },
            })
            .take(limit)
            .collect()
    }

    /// Every item with a value from `first` to `last` (either order), by value then id.
    pub(crate) fn ids(&self, first: &AnnValue, last: &AnnValue) -> Vec<(AnnValue, String)> {
        let (low, high) = if first <= last {
            (first, last)
        } else {
            (last, first)
        };
        self.entries
            .iter()
            .filter(|(value, _)| value >= low && value <= high)
            .cloned()
            .collect()
    }

    /// The ids holding `value`, by id (descending when `desc`), past `after_id`, at most `limit`.
    pub(crate) fn group_ids(
        &self,
        value: &AnnValue,
        after_id: Option<&str>,
        desc: bool,
        limit: usize,
    ) -> Vec<String> {
        let mut ids: Vec<&String> = self
            .entries
            .iter()
            .filter(|(held, _)| held == value)
            .map(|(_, id)| id)
            .collect();
        if desc {
            ids.reverse();
        }
        ids.into_iter()
            .filter(|id| match after_id {
                None => true,
                Some(after) if desc => id.as_str() < after,
                Some(after) => id.as_str() > after,
            })
            .take(limit)
            .cloned()
            .collect()
    }
}

/// One page of `compiled` for `owner`, at most `size` rows (1 to 500), never past `cap` rows
/// in all. A page can come back short, even empty, with a cursor when it read its 20 rounds;
/// `next` is `None` only when the list is done.
pub async fn read_page(
    ctx: ListCtx<'_>,
    owner: &str,
    compiled: &Arc<Compiled>,
    cursor: Option<&str>,
    size: usize,
    cap: usize,
) -> Result<Page<Hit>, ListError> {
    let (_, ann) = annotations_for(ctx, owner, compiled).await?;
    read_page_with(ctx, compiled, ann, cursor, size, cap).await
}

/// [`read_page`] over the owner's annotation snapshot `ann`, which the filter and the
/// annotation walk both read, so a request that also counts or describes the rows can share
/// one snapshot.
pub async fn read_page_with(
    ctx: ListCtx<'_>,
    compiled: &Arc<Compiled>,
    ann: Arc<AnnCache>,
    cursor: Option<&str>,
    size: usize,
    cap: usize,
) -> Result<Page<Hit>, ListError> {
    let mut state = match cursor {
        Some(text) => Cursor::decode(text)?,
        None => Cursor::start(compiled),
    };
    if !state.fits(compiled) {
        return Err(ListError::BadCursor);
    }
    let served = usize::try_from(state.n).unwrap_or(usize::MAX);
    let want = size.clamp(1, MAX_PAGE).min(cap.saturating_sub(served));
    if want == 0 {
        return Ok(Page {
            items: Vec::new(),
            next: None,
        });
    }
    let mut walk = Walk {
        ctx,
        compiled: Arc::clone(compiled),
        ann,
        index: None,
        items: Vec::with_capacity(want),
        want,
        rounds: 0,
    };
    let more = match compiled.keys.first().and_then(|key| key.ann) {
        None => {
            let walked = walk.library(0, None, state.position()).await?;
            state.set_position(walked.last);
            !walked.done
        }
        Some(column) => walk.annotations(&mut state, column).await?,
    };
    let items = walk.items;
    state.n = state
        .n
        .saturating_add(u64::try_from(items.len()).unwrap_or(u64::MAX));
    let reached = usize::try_from(state.n).unwrap_or(usize::MAX) >= cap;
    let next = (more && !reached).then(|| state.encode());
    Ok(Page { items, next })
}

/// Every row of `compiled` up to `cap`, in order.
pub async fn read_all(
    ctx: ListCtx<'_>,
    owner: &str,
    compiled: &Arc<Compiled>,
    cap: usize,
) -> Result<Vec<Hit>, ListError> {
    if cap == 0 {
        return Ok(Vec::new());
    }
    let (_, ann) = annotations_for(ctx, owner, compiled).await?;
    let compiled = Arc::clone(compiled);
    let hits = ctx
        .library
        .read(move |conn| {
            let _ann = AnnScope::set(ann);
            let _sets = SetScope::set(Arc::clone(&compiled.sets));
            let sql = read_all_sql(&compiled, cap);
            let mut stmt = conn.prepare_cached(&sql.text)?;
            stmt.query_map(params_from_iter(sql.params.iter()), |row| {
                Ok(Hit {
                    row: row.get(0)?,
                    id: row.get(1)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
        })
        .await?;
    Ok(hits)
}

fn read_all_sql(compiled: &Compiled, cap: usize) -> Sql {
    let kind = compiled.kind;
    let id_expr = kind.id_expr();
    let mut sql = Sql::default();
    sql.push("SELECT ");
    sql.push(kind.row_expr());
    sql.push(", ");
    sql.push(id_expr);
    sql.push(" FROM ");
    sql.push(kind.from_sql());
    sql.push(" WHERE (");
    sql.append(&compiled.filter);
    sql.push(") ORDER BY ");
    for key in &compiled.keys {
        sql.push(&key.sql);
        sql.push(if key.desc { " DESC, " } else { " ASC, " });
    }
    sql.push(id_expr);
    sql.push(if compiled.id_desc { " DESC" } else { " ASC" });
    if cap != usize::MAX {
        sql.push(" LIMIT ");
        sql.bind(i64::try_from(cap).unwrap_or(i64::MAX));
    }
    sql
}

/// What one library walk is asked to do.
struct LibraryWalk {
    /// The first key walked; 1 when an annotation key leads and only the keys after it walk.
    from: usize,
    /// A condition every walked row meets.
    extra: Option<Sql>,
    after: Option<Position>,
    want: usize,
    rounds: usize,
}

/// What one library walk did.
struct Walked {
    hits: Vec<Hit>,
    last: Option<Position>,
    done: bool,
    rounds: usize,
}

struct InnerRow {
    row: i64,
    id: String,
    keys: Vec<SortVal>,
}

/// A row looked up by id: its row key and every sort key.
struct Found {
    row: i64,
    keys: Vec<SortVal>,
}

impl Found {
    fn leads_with(&self, value: &AnnValue) -> bool {
        self.keys.first().is_some_and(|key| key.holds(value))
    }
}

/// A row of a small annotation group, ready to sort in memory.
struct Ranked {
    value: AnnValue,
    trailing: Vec<SortVal>,
    id: String,
    row: i64,
}

struct Walk<'a> {
    ctx: ListCtx<'a>,
    compiled: Arc<Compiled>,
    ann: Arc<AnnCache>,
    /// The leading annotation column of the snapshot, built at its first use.
    index: Option<Arc<AnnIndex>>,
    items: Vec<Hit>,
    want: usize,
    rounds: usize,
}

impl Walk<'_> {
    fn full(&self) -> bool {
        self.items.len() >= self.want || self.rounds >= MAX_ROUNDS
    }

    fn index(&mut self, column: AnnColumn) -> Arc<AnnIndex> {
        let item = self.compiled.kind.item_type();
        let ann = &self.ann;
        Arc::clone(
            self.index
                .get_or_insert_with(|| Arc::new(AnnIndex::of(ann, item, column))),
        )
    }

    async fn library(
        &mut self,
        from: usize,
        extra: Option<Sql>,
        after: Option<Position>,
    ) -> Result<Walked, ListError> {
        let job = LibraryWalk {
            from,
            extra,
            after,
            want: self.want.saturating_sub(self.items.len()),
            rounds: MAX_ROUNDS.saturating_sub(self.rounds),
        };
        let compiled = Arc::clone(&self.compiled);
        let ann = Arc::clone(&self.ann);
        let mut walked = self
            .ctx
            .library
            .read(move |conn| {
                let _ann = AnnScope::set(ann);
                let _sets = SetScope::set(Arc::clone(&compiled.sets));
                walk_rounds(conn, &compiled, &job)
            })
            .await?;
        self.rounds += walked.rounds;
        self.items.append(&mut walked.hits);
        Ok(walked)
    }

    /// The rows with these ids that the filter keeps, looked up 1,000 ids at a time.
    async fn lookup(&mut self, ids: Vec<String>) -> Result<HashMap<String, Found>, ListError> {
        let compiled = Arc::clone(&self.compiled);
        let ann = Arc::clone(&self.ann);
        let (found, chunks) = self
            .ctx
            .library
            .read(move |conn| {
                let _ann = AnnScope::set(ann);
                let _sets = SetScope::set(Arc::clone(&compiled.sets));
                lookup_ids(conn, &compiled, &ids)
            })
            .await?;
        self.rounds += chunks.max(1);
        Ok(found)
    }

    /// A list led by an annotation key. Descending: annotated rows by value, then the rest;
    /// ascending: the rest, then annotated rows by value. Returns whether rows may remain.
    async fn annotations(&mut self, state: &mut Cursor, column: AnnColumn) -> Result<bool, ListError> {
        let desc = self.compiled.keys.first().is_some_and(|key| key.desc);
        loop {
            if self.full() {
                return Ok(true);
            }
            match state.p {
                Phase::Annotated => {
                    if !self.annotated_step(state, column, desc).await? {
                        if !desc {
                            return Ok(false);
                        }
                        state.enter(Phase::Unannotated);
                    }
                }
                Phase::Unannotated => {
                    let extra = ann_matches(&self.compiled, None, column);
                    let walked = self.library(1, Some(extra), state.position()).await?;
                    state.set_position(walked.last);
                    if walked.done {
                        if desc {
                            return Ok(false);
                        }
                        state.enter(Phase::Annotated);
                    }
                }
                Phase::Library => return Err(ListError::BadCursor),
            }
        }
    }

    /// Serves the next annotation groups. Returns `false` when no group is left.
    async fn annotated_step(
        &mut self,
        state: &mut Cursor,
        column: AnnColumn,
        desc: bool,
    ) -> Result<bool, ListError> {
        let partial = state.g.is_some() && !state.x;
        let groups = self
            .index(column)
            .groups(desc, state.g.as_ref(), partial, GROUPS_AT_ONCE);
        let Some(first) = groups.first() else {
            return Ok(false);
        };
        let resuming = partial && state.g.as_ref() == Some(&first.value);
        if !resuming {
            state.l = None;
            state.i = None;
        }
        if resuming || first.count > WHOLE_GROUP {
            self.large_group(state, column, first.value.clone()).await?;
            return Ok(true);
        }
        let mut total = 0u64;
        let mut last = &first.value;
        for group in &groups {
            if group.count > WHOLE_GROUP || total + group.count > WHOLE_GROUP {
                break;
            }
            total += group.count;
            last = &group.value;
        }
        let (first, last) = (first.value.clone(), last.clone());
        self.small_groups(state, desc, first, last, column).await?;
        Ok(true)
    }

    /// One group served from where the cursor stands: by id from the index when no key
    /// follows the annotation key, else by a library walk over the rows holding the value.
    async fn large_group(
        &mut self,
        state: &mut Cursor,
        column: AnnColumn,
        value: AnnValue,
    ) -> Result<(), ListError> {
        state.g = Some(value.clone());
        state.x = false;
        if self.compiled.keys.len() > 1 {
            let extra = ann_matches(&self.compiled, Some(&value), column);
            let walked = self.library(1, Some(extra), state.position()).await?;
            state.set_position(walked.last);
            state.x = walked.done;
            return Ok(());
        }
        let ids = self
            .index(column)
            .group_ids(&value, state.i.as_deref(), self.compiled.id_desc, ROUND_ROWS);
        let full = ids.len() == ROUND_ROWS;
        let found = self.lookup(ids.clone()).await?;
        let total = ids.len();
        for (index, id) in ids.into_iter().enumerate() {
            let kept = found
                .get(&id)
                .filter(|row| row.leads_with(&value))
                .map(|row| row.row);
            if let Some(row) = kept {
                self.items.push(Hit { row, id: id.clone() });
            }
            state.l = None;
            state.i = Some(id);
            if kept.is_some() && self.items.len() >= self.want {
                state.x = index + 1 == total && !full;
                return Ok(());
            }
        }
        state.x = !full;
        Ok(())
    }

    /// Consecutive small groups, 2,000 rows or fewer in all, read whole and sorted in memory
    /// by value, the keys after it, then id. The values come from the same snapshot the filter
    /// reads, so a row's value here and in the filter always agree.
    async fn small_groups(
        &mut self,
        state: &mut Cursor,
        desc: bool,
        first: AnnValue,
        last: AnnValue,
        column: AnnColumn,
    ) -> Result<(), ListError> {
        let entries = self.index(column).ids(&first, &last);
        let found = self
            .lookup(entries.iter().map(|(_, id)| id.clone()).collect())
            .await?;
        let mut rows: Vec<Ranked> = entries
            .into_iter()
            .filter_map(|(value, id)| {
                let hit = found.get(&id).filter(|hit| hit.leads_with(&value))?;
                Some(Ranked {
                    value,
                    trailing: hit.keys.get(1..).map(<[SortVal]>::to_vec).unwrap_or_default(),
                    id,
                    row: hit.row,
                })
            })
            .collect();
        let compiled = Arc::clone(&self.compiled);
        let trailing_keys = compiled.keys.get(1..).unwrap_or_default();
        rows.sort_by(|a, b| rank(a, b, desc, trailing_keys, compiled.id_desc));
        let total = rows.len();
        for (index, ranked) in rows.into_iter().enumerate() {
            self.items.push(Hit {
                row: ranked.row,
                id: ranked.id.clone(),
            });
            if self.items.len() >= self.want && index + 1 < total {
                state.g = Some(ranked.value);
                state.x = false;
                state.l = Some(ranked.trailing);
                state.i = Some(ranked.id);
                return Ok(());
            }
        }
        state.g = Some(last);
        state.x = true;
        state.l = None;
        state.i = None;
        Ok(())
    }
}

fn directed(order: Ordering, desc: bool) -> Ordering {
    if desc { order.reverse() } else { order }
}

fn compare_keys(a: &[SortVal], b: &[SortVal], keys: &[KeyExpr]) -> Ordering {
    for ((x, y), key) in a.iter().zip(b).zip(keys) {
        let order = directed(x.cmp_sql(y), key.desc);
        if order != Ordering::Equal {
            return order;
        }
    }
    Ordering::Equal
}

fn rank(a: &Ranked, b: &Ranked, desc: bool, keys: &[KeyExpr], id_desc: bool) -> Ordering {
    directed(a.value.cmp(&b.value), desc)
        .then_with(|| compare_keys(&a.trailing, &b.trailing, keys))
        .then_with(|| directed(a.id.as_bytes().cmp(b.id.as_bytes()), id_desc))
}

/// The leading annotation key equal to `value`, or to "not annotated" (0, or `''` for a time)
/// when `value` is `None`.
fn ann_matches(compiled: &Compiled, value: Option<&AnnValue>, column: AnnColumn) -> Sql {
    let mut sql = Sql::default();
    sql.push(compiled.keys.first().map_or("0", |key| key.sql.as_str()));
    sql.push(" = ");
    match value {
        Some(AnnValue::Int(number)) => sql.bind(*number),
        Some(AnnValue::Text(text)) => sql.bind(text.clone()),
        None if column == AnnColumn::LastPlayed => sql.push("''"),
        None => sql.push("0"),
    }
    sql
}

fn json_ids(ids: &[String]) -> String {
    serde_json::to_string(ids).unwrap_or_else(|_| "[]".to_string())
}

fn json_rows(rows: &[i64]) -> String {
    serde_json::to_string(rows).unwrap_or_else(|_| "[]".to_string())
}

/// The largest id list one lookup bound, for the tests that hold lookups to 1,000 ids.
#[cfg(test)]
pub(crate) static LARGEST_CHUNK: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
fn note_chunk(len: usize) {
    LARGEST_CHUNK.fetch_max(len, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(not(test))]
fn note_chunk(_len: usize) {}

/// The keyset walk of the walked table alone: `keys` in order, then id, past `after`, rows
/// meeting `extra`, 1,000 at most. The first key's bound comes first so its index serves the
/// range.
pub(crate) fn inner_sql(
    compiled: &Compiled,
    keys: &[KeyExpr],
    extra: Option<&Sql>,
    after: Option<&Position>,
) -> Sql {
    let kind = compiled.kind;
    let id_expr = kind.id_expr();
    let mut sql = Sql::default();
    sql.push("SELECT ");
    sql.push(kind.row_expr());
    sql.push(", ");
    sql.push(id_expr);
    for key in keys {
        sql.push(", ");
        sql.push(&key.sql);
    }
    sql.push(" FROM ");
    sql.push(kind.walk_table());
    sql.push(" WHERE 1");
    if let Some(extra) = extra {
        sql.push(" AND (");
        sql.append(extra);
        sql.push(")");
    }
    if let Some((values, id)) = after {
        sql.push(" AND ");
        keyset(&mut sql, keys, id_expr, compiled.id_desc, values, id);
    }
    sql.push(" ORDER BY ");
    for key in keys {
        sql.push(&key.sql);
        sql.push(if key.desc { " DESC, " } else { " ASC, " });
    }
    sql.push(id_expr);
    sql.push(if compiled.id_desc { " DESC" } else { " ASC" });
    sql.push(" LIMIT ");
    sql.bind(i64::try_from(ROUND_ROWS).unwrap_or(i64::MAX));
    sql
}

/// Rows after `(values, id)` in the walk's order: a bound on the first key, then each key
/// equal up to one that moves past, then the id.
fn keyset(sql: &mut Sql, keys: &[KeyExpr], id_expr: &str, id_desc: bool, values: &[SortVal], id: &str) {
    if let (Some(first), Some(value)) = (keys.first(), values.first()) {
        sql.push(&first.sql);
        sql.push(if first.desc { " <= " } else { " >= " });
        sql.bind(value.sql_value());
        sql.push(" AND ");
    }
    sql.push("(");
    for depth in 0..=keys.len() {
        if depth > 0 {
            sql.push(" OR ");
        }
        sql.push("(");
        for (key, value) in keys.iter().zip(values).take(depth) {
            sql.push(&key.sql);
            sql.push(" = ");
            sql.bind(value.sql_value());
            sql.push(" AND ");
        }
        match (keys.get(depth), values.get(depth)) {
            (Some(key), Some(value)) => {
                sql.push(&key.sql);
                sql.push(if key.desc { " < " } else { " > " });
                sql.bind(value.sql_value());
            }
            _ => {
                sql.push(id_expr);
                sql.push(if id_desc { " < " } else { " > " });
                sql.bind(id.to_string());
            }
        }
        sql.push(")");
    }
    sql.push(")");
}

fn inner_rows(conn: &Connection, sql: &Sql, key_count: usize) -> rusqlite::Result<Vec<InnerRow>> {
    let mut stmt = conn.prepare_cached(&sql.text)?;
    let rows = stmt
        .query_map(params_from_iter(sql.params.iter()), |row| {
            let mut keys = Vec::with_capacity(key_count);
            for index in 0..key_count {
                keys.push(SortVal::read(row, index + 2)?);
            }
            Ok(InnerRow {
                row: row.get(0)?,
                id: row.get(1)?,
                keys,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// The row keys among `rows` the filter keeps.
fn filter_rows(conn: &Connection, compiled: &Compiled, rows: &[i64]) -> rusqlite::Result<HashSet<i64>> {
    note_chunk(rows.len());
    let kind = compiled.kind;
    let text = format!(
        "SELECT {row} FROM {} WHERE {row} IN (SELECT value FROM json_each(?)) AND ({})",
        kind.from_sql(),
        compiled.filter.text,
        row = kind.row_expr()
    );
    let mut params = vec![SqlValue::Text(json_rows(rows))];
    params.extend(compiled.filter.params.iter().cloned());
    let mut stmt = conn.prepare_cached(&text)?;
    let kept = stmt
        .query_map(params_from_iter(params.iter()), |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<HashSet<_>>>()?;
    Ok(kept)
}

/// Rounds of the library walk: read 1,000 rows in key order, keep those the filter keeps,
/// stop at the page size, the round budget or the end.
fn walk_rounds(conn: &Connection, compiled: &Compiled, job: &LibraryWalk) -> rusqlite::Result<Walked> {
    let keys = compiled.keys.get(job.from..).unwrap_or_default();
    let mut after = job.after.clone();
    let mut hits = Vec::new();
    let mut rounds = 0;
    while rounds < job.rounds {
        rounds += 1;
        let sql = inner_sql(compiled, keys, job.extra.as_ref(), after.as_ref());
        let chunk = inner_rows(conn, &sql, keys.len())?;
        if chunk.is_empty() {
            return Ok(Walked {
                hits,
                last: after,
                done: true,
                rounds,
            });
        }
        let full = chunk.len() == ROUND_ROWS;
        let rows: Vec<i64> = chunk.iter().map(|inner| inner.row).collect();
        let kept = filter_rows(conn, compiled, &rows)?;
        let total = chunk.len();
        for (index, inner) in chunk.into_iter().enumerate() {
            let InnerRow {
                row,
                id,
                keys: values,
            } = inner;
            let keep = kept.contains(&row);
            if keep {
                hits.push(Hit { row, id: id.clone() });
            }
            after = Some((values, id));
            if keep && hits.len() >= job.want {
                return Ok(Walked {
                    hits,
                    last: after,
                    done: index + 1 == total && !full,
                    rounds,
                });
            }
        }
        if !full {
            return Ok(Walked {
                hits,
                last: after,
                done: true,
                rounds,
            });
        }
    }
    Ok(Walked {
        hits,
        last: after,
        done: false,
        rounds,
    })
}

/// The rows with these ids the filter keeps, with every sort key, 1,000 ids per statement.
/// Returns the rows by id and the number of statements run.
fn lookup_ids(
    conn: &Connection,
    compiled: &Compiled,
    ids: &[String],
) -> rusqlite::Result<(HashMap<String, Found>, usize)> {
    let kind = compiled.kind;
    let keys: String = compiled.keys.iter().map(|key| format!(", {}", key.sql)).collect();
    let text = format!(
        "SELECT {}, {}{keys} FROM {} WHERE {} IN (SELECT value FROM json_each(?)) AND ({})",
        kind.row_expr(),
        kind.id_expr(),
        kind.from_sql(),
        kind.id_expr(),
        compiled.filter.text
    );
    let mut stmt = conn.prepare_cached(&text)?;
    let mut found = HashMap::new();
    let mut chunks = 0;
    for chunk in ids.chunks(ROUND_ROWS) {
        chunks += 1;
        note_chunk(chunk.len());
        let mut params = vec![SqlValue::Text(json_ids(chunk))];
        params.extend(compiled.filter.params.iter().cloned());
        let rows = stmt.query_map(params_from_iter(params.iter()), |row| {
            let mut keys = Vec::with_capacity(compiled.keys.len());
            for index in 0..compiled.keys.len() {
                keys.push(SortVal::read(row, index + 2)?);
            }
            Ok((
                row.get::<_, String>(1)?,
                Found {
                    row: row.get(0)?,
                    keys,
                },
            ))
        })?;
        for entry in rows {
            let (id, hit) = entry?;
            found.insert(id, hit);
        }
    }
    Ok((found, chunks))
}

/// The songs of each playlist `rules` names, for `owner`. A playlist must be the owner's or
/// public. A manual one binds its entries (outside entries as their bound songs, old ids as
/// the songs they moved to); a smart one binds its own songs as its owner sees them, in the
/// libraries the viewer sees too (`viewer_libs`, None for every library), so it holds what it
/// shows the viewer, and may itself name only manual playlists. A playlist naming itself is
/// refused.
pub async fn bind_playlists(
    ctx: ListCtx<'_>,
    owner: &str,
    rules: &Rules,
    self_id: Option<&str>,
    viewer_libs: Option<&[i64]>,
    now_ms: i64,
) -> Result<PlaylistBindings, ListError> {
    let mut bindings = PlaylistBindings {
        average_ratings: average_ratings_for(ctx, rules).await?,
        ..PlaylistBindings::default()
    };
    for id in rules.uses_playlists() {
        let playlist = usable_playlist(ctx, owner, &id, self_id).await?;
        match playlist.rules() {
            None => {
                let songs = manual_ids(ctx, &id).await?;
                bindings.manual.insert(id, songs);
            }
            Some(parsed) => {
                let inner = parsed.map_err(|_| RuleError::new(words::PLAYLIST_REFUSED))?;
                let mut inner_bindings = PlaylistBindings {
                    average_ratings: average_ratings_for(ctx, &inner).await?,
                    ..PlaylistBindings::default()
                };
                for inner_id in inner.uses_playlists() {
                    let named = usable_playlist(ctx, &playlist.owner, &inner_id, Some(&playlist.id)).await?;
                    if named.is_smart() {
                        return Err(RuleError::new(words::PLAYLIST_LOOP).into());
                    }
                    let songs = manual_ids(ctx, &inner_id).await?;
                    inner_bindings.manual.insert(inner_id, songs);
                }
                let songs =
                    evaluate_in(ctx, &playlist.owner, &inner, &inner_bindings, viewer_libs, now_ms).await?;
                bindings.smart.insert(id, songs);
            }
        }
    }
    Ok(bindings)
}

/// Every rated song's average rating when `rules` compare `averagerating`.
async fn average_ratings_for(
    ctx: ListCtx<'_>,
    rules: &Rules,
) -> Result<Option<Arc<HashMap<String, i64>>>, ListError> {
    if !rules.uses_field(&|field| *field == Field::AverageRating) {
        return Ok(None);
    }
    Ok(Some(Arc::new(
        ctx.user_data.store().average_song_ratings().await?,
    )))
}

async fn usable_playlist(
    ctx: ListCtx<'_>,
    owner: &str,
    id: &str,
    self_id: Option<&str>,
) -> Result<PlaylistRecord, ListError> {
    if self_id == Some(id) {
        return Err(RuleError::new(words::PLAYLIST_LOOP).into());
    }
    let Some(found) = ctx.user_data.store().get_playlist(id).await? else {
        return Err(RuleError::new(words::PLAYLIST_REFUSED).into());
    };
    if !found.public && !found.owner.trim().eq_ignore_ascii_case(owner.trim()) {
        return Err(RuleError::new(words::PLAYLIST_REFUSED).into());
    }
    Ok(found)
}

async fn manual_ids(ctx: ListCtx<'_>, id: &str) -> Result<Vec<String>, ListError> {
    let entries = ctx
        .user_data
        .store()
        .playlist_song_ids_bound(id)
        .await?
        .unwrap_or_default();
    let current = ctx.library.read(move |conn| current_ids(conn, entries)).await?;
    Ok(current)
}

/// Song ids as they are now: an old id a song moved from reads as the song's id.
fn current_ids(conn: &Connection, ids: Vec<String>) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare_cached(
        "SELECT al.id, s.id FROM song_alias al JOIN song s ON s.sk = al.sk
         WHERE al.id IN (SELECT value FROM json_each(?1))",
    )?;
    let mut moved = HashMap::new();
    for chunk in ids.chunks(ROUND_ROWS) {
        let rows = stmt.query_map([json_ids(chunk)], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for pair in rows {
            let (old, new) = pair?;
            moved.insert(old, new);
        }
    }
    Ok(ids
        .into_iter()
        .map(|id| moved.get(&id).cloned().unwrap_or(id))
        .collect())
}

/// A smart playlist's songs as `owner` sees them, in `owner`'s libraries, with its playlists
/// already bound: its own sort, then its limit or its percentage of the songs that match. No
/// songs when `owner` has no account or sees no library.
pub async fn evaluate(
    ctx: ListCtx<'_>,
    owner: &str,
    rules: &Rules,
    bindings: &PlaylistBindings,
    now_ms: i64,
) -> Result<Vec<String>, ListError> {
    evaluate_in(ctx, owner, rules, bindings, None, now_ms).await
}

async fn evaluate_in(
    ctx: ListCtx<'_>,
    owner: &str,
    rules: &Rules,
    bindings: &PlaylistBindings,
    viewer_libs: Option<&[i64]>,
    now_ms: i64,
) -> Result<Vec<String>, ListError> {
    let owner_admin =
        matches!(ctx.accounts.get_user_by_username(owner).await, Ok(Some(user)) if user.is_admin);
    let libs: Vec<i64> = owner_libs(ctx, owner)
        .await?
        .into_iter()
        .filter(|lib| viewer_libs.is_none_or(|seen| seen.contains(lib)))
        .collect();
    if libs.is_empty() {
        return Ok(Vec::new());
    }
    let scope = SqlScope {
        libs: Some(libs),
        admin: owner_admin,
        ..SqlScope::saved()
    };
    let compiled = Arc::new(rules_sql::compile(&CompileInput {
        kind: ListKind::Song,
        rules,
        sort: &[],
        scope: &scope,
        owner,
        now_ms,
        playlists: bindings,
        seed: rand::random(),
    })?);
    let total = match rules.limit_percent {
        Some(_) => {
            Some(usize::try_from(counts::count_exact(ctx, owner, &compiled).await?).unwrap_or(usize::MAX))
        }
        None => None,
    };
    let skipped = rules.skipped();
    let cap = rules.smart_cap(total).saturating_add(skipped);
    Ok(read_all(ctx, owner, &compiled, cap)
        .await?
        .into_iter()
        .skip(skipped)
        .map(|hit| hit.id)
        .collect())
}

async fn owner_libs(ctx: ListCtx<'_>, owner: &str) -> Result<Vec<i64>, ListError> {
    match ctx.accounts.get_user_by_username(owner).await {
        Ok(found) => Ok(found.map(|user| user.library_ids).unwrap_or_default()),
        Err(error) => Err(ListError::Store(StoreError::Refused(format!(
            "the account {owner} could not be read: {error}"
        )))),
    }
}

/// A smart playlist's songs, its playlist rules bound first. `self_id` is the playlist's own
/// id, which its rules may not name.
pub async fn smart_playlist_songs(
    ctx: ListCtx<'_>,
    owner: &str,
    rules: &Rules,
    self_id: Option<&str>,
    now_ms: i64,
) -> Result<Vec<String>, ListError> {
    let bindings = bind_playlists(ctx, owner, rules, self_id, None, now_ms).await?;
    evaluate(ctx, owner, rules, &bindings, now_ms).await
}
