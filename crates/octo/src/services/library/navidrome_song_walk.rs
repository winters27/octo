//! The one walk of Navidrome's native song list (`GET /api/song`, 1000 rows a page): every caller
//! that reads the whole library goes through it, and it proves what it read.
//!
//! Navidrome up to 0.64.2 answers 500 to `_sort=id` once the offset passes 50,000
//! (`DevOffsetOptimize`): the song query joins `library`, which has an `id` column too. So a walk
//! sorts by `id` (a total order that tag writes never move) while that works, and by
//! `recently_added` once a Navidrome has refused `id`, remembered per address in [`WalkMemory`].
//!
//! Every page after the first is asked one row early, and its first row must be the row the page
//! before ended on. A row added before the cursor shifts the list right: the page then holds rows
//! already read (skipped) and perhaps new ones (read), and the walk goes on after the row it
//! knows. A row removed or moved before the cursor shifts the list left and the pass fails. Every
//! row with an id is checked against the ids already seen, and the rows read must add up to the
//! total Navidrome reports. A pass that fails any proof is read again, up to three passes, and the
//! visitor is told to start over ([`WalkStep::Restart`]) before each.

use std::collections::HashSet;
use std::future::Future;
use std::hash::{BuildHasher, RandomState};
use std::sync::Arc;

use chrono::TimeDelta;
use futures::future::BoxFuture;
use serde_json::Value;
use tracing::{debug, info, warn};

use super::quality_upgrade_worker::LibrarySongRow;
use crate::services::framework::http::parse_json;
use crate::services::library::library_api::LibraryApi;
use crate::services::subsonic::WalkMemory;

/// What the dashboard says when Navidrome answered an error.
pub const NAVIDROME_HAD_AN_ERROR: &str = "Navidrome had an error. Check Navidrome's own log, then try again.";

/// Rows a page asks for (every page after the first asks for one more: the row before it).
pub const PAGE: usize = 1000;

/// Passes a walk makes before it gives up.
const PASSES: u32 = 3;

/// The offset past which Navidrome refuses `_sort=id` (its `DevOffsetOptimize`).
const DEPTH_LIMIT: usize = 50_000;

/// How long a worker that reads the whole list leaves Navidrome alone after a walk that read
/// pages and then failed.
pub const WORKER_RETRY_AFTER_DEEP: TimeDelta = TimeDelta::hours(1);

/// The same for a reader others wait on (the library snapshot, the Family index).
pub const READER_RETRY_AFTER_DEEP: TimeDelta = TimeDelta::minutes(15);

/// How every failure's words begin.
const UNREAD: &str = "Octo could not read your library from Navidrome.";

/// What the walk needs of a row to prove it: its id, when it has one.
pub trait WalkItem {
    fn walk_id(&self) -> Option<&str>;
}

impl WalkItem for Value {
    fn walk_id(&self) -> Option<&str> {
        self.get("id").and_then(Value::as_str).filter(|id| !id.is_empty())
    }
}

impl WalkItem for LibrarySongRow {
    fn walk_id(&self) -> Option<&str> {
        Some(self.id.as_str()).filter(|id| !id.is_empty())
    }
}

/// How the list is ordered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SongSort {
    Id,
    RecentlyAdded,
}

impl SongSort {
    /// The sort and order parameters of the request.
    pub fn query(self) -> &'static str {
        match self {
            SongSort::Id => "_sort=id&_order=ASC",
            SongSort::RecentlyAdded => "_sort=recently_added&_order=ASC",
        }
    }

    fn name(self) -> &'static str {
        match self {
            SongSort::Id => "id",
            SongSort::RecentlyAdded => "recently_added",
        }
    }
}

/// Navidrome's native lists Octo walks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeList {
    /// `/api/song`.
    Songs,
    /// `/api/missing`: the songs Navidrome keeps as missing.
    Missing,
    /// `/api/album`.
    Albums,
}

impl NativeList {
    pub fn path(self) -> &'static str {
        match self {
            NativeList::Songs => "/api/song",
            NativeList::Missing => "/api/missing",
            NativeList::Albums => "/api/album",
        }
    }

    /// The key a walk of this list remembers its sort under; the song list keeps the key it
    /// always had.
    pub fn memory_key(self, base: &str) -> String {
        match self {
            NativeList::Songs => base.to_string(),
            NativeList::Missing => format!("{base}#missing"),
            NativeList::Albums => format!("{base}#albums"),
        }
    }
}

/// One page as Navidrome sent it: its rows (the ones the caller keeps), how many rows it held
/// before any were left out, and the total Navidrome reported.
#[derive(Debug)]
pub struct RawPage<T> {
    pub items: Vec<T>,
    pub raw: usize,
    pub total: Option<usize>,
}

/// Why one page could not be had.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageFailure {
    /// No Navidrome address, no admin sign-in, or a sign-in Navidrome refused twice.
    NoSignIn,
    /// Navidrome answered with an error: the `_start` asked, the status and the first non-empty
    /// line of its body (at most 200 characters).
    Refused { start: usize, status: u16, line: String },
    /// The answer was not a list.
    NotAList { start: usize },
    /// No answer.
    Network(String),
}

/// Why a walk failed: a page failure, or a proof that failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailureKind {
    NoSignIn,
    Refused {
        start: usize,
        status: u16,
        line: String,
    },
    NotAList {
        start: usize,
    },
    Network(String),
    /// A song came twice.
    Repeated {
        start: usize,
    },
    /// The list moved under the cursor: a song before it was removed or moved.
    Moved {
        start: usize,
    },
    /// The songs read do not add up to the total.
    Miscounted {
        read: usize,
        total: usize,
    },
    /// A page could not be turned into songs.
    Unreadable(String),
}

impl From<PageFailure> for FailureKind {
    fn from(failure: PageFailure) -> Self {
        match failure {
            PageFailure::NoSignIn => FailureKind::NoSignIn,
            PageFailure::Refused { start, status, line } => FailureKind::Refused { start, status, line },
            PageFailure::NotAList { start } => FailureKind::NotAList { start },
            PageFailure::Network(message) => FailureKind::Network(message),
        }
    }
}

impl FailureKind {
    /// Navidrome's depth bug: the refusal names the ambiguous column, or it is a server error
    /// at an offset past `DevOffsetOptimize` (one the walk asked again first, under `id`).
    pub fn is_depth_bug(&self) -> bool {
        match self {
            FailureKind::Refused { start, status, line } => {
                line.to_ascii_lowercase().contains("ambiguous column")
                    || (*status >= 500 && *start >= DEPTH_LIMIT)
            }
            _ => false,
        }
    }

    /// A failure a new pass may fix: the list changed while it was read.
    fn is_changing(&self) -> bool {
        matches!(
            self,
            FailureKind::Repeated { .. } | FailureKind::Moved { .. } | FailureKind::Miscounted { .. }
        )
    }
}

/// Why a walk ended, with the sort it ended under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalkFailure {
    pub kind: FailureKind,
    pub sort: SongSort,
}

impl WalkFailure {
    /// A missing admin sign-in.
    pub fn is_sign_in(&self) -> bool {
        matches!(self.kind, FailureKind::NoSignIn)
    }

    /// What Octo can say beyond that it could not read the library, or None when it has nothing
    /// to add.
    pub fn detail(&self) -> Option<String> {
        match &self.kind {
            FailureKind::NoSignIn => Some("It needs a Navidrome admin sign-in under Music server.".to_string()),
            FailureKind::Refused { .. } if self.kind.is_depth_bug() => Some(
                "Navidrome cannot list more than 50,000 songs for Octo. Set ND_DEVOFFSETOPTIMIZE=1073741824 on it."
                    .to_string(),
            ),
            FailureKind::Refused { .. } => Some(NAVIDROME_HAD_AN_ERROR.to_string()),
            FailureKind::Repeated { .. } | FailureKind::Moved { .. } | FailureKind::Miscounted { .. } => {
                Some(match self.sort {
                    SongSort::RecentlyAdded => "Navidrome's list kept changing while Octo read it. Octo tries again later; setting ND_DEVOFFSETOPTIMIZE=1073741824 on Navidrome lets Octo read it in an order that changes less."
                        .to_string(),
                    SongSort::Id => "Navidrome's list kept changing while Octo read it. Octo tries again later."
                        .to_string(),
                })
            }
            FailureKind::NotAList { .. } | FailureKind::Network(_) | FailureKind::Unreadable(_) => None,
        }
    }

    /// The sentence people read: that Octo could not read the library, and what it knows of why.
    pub fn words(&self) -> String {
        match self.detail() {
            Some(detail) => format!("{UNREAD} {detail}"),
            None => UNREAD.to_string(),
        }
    }
}

impl std::fmt::Display for WalkFailure {
    /// The technical line for logs.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let sort = self.sort.name();
        match &self.kind {
            FailureKind::NoSignIn => write!(f, "there is no Navidrome admin sign-in"),
            FailureKind::Refused { start, status, line } => {
                write!(f, "HTTP {status} at start {start}, sorted by {sort}: {line}")
            }
            FailureKind::NotAList { start } => write!(f, "the answer at start {start} is not a list"),
            FailureKind::Network(message) | FailureKind::Unreadable(message) => write!(f, "{message}"),
            FailureKind::Repeated { start } => {
                write!(f, "a song came twice at start {start}, sorted by {sort}")
            }
            FailureKind::Moved { start } => {
                write!(
                    f,
                    "the list moved under the page at start {start}, sorted by {sort}"
                )
            }
            FailureKind::Miscounted { read, total } => {
                write!(f, "read {read} songs of {total}, sorted by {sort}")
            }
        }
    }
}

/// What a walk hands its visitor.
#[derive(Debug)]
pub enum WalkStep<T> {
    /// A pass failed and another begins: forget everything handed over so far.
    Restart,
    /// The songs of one page, none of them handed over before in this pass.
    Page(Vec<T>),
}

/// How a walk that proved itself ended: the raw rows it read, and whether it read any page
/// (always, for a success).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalkEnd {
    pub rows: usize,
    pub deep: bool,
}

/// The first non-empty line of an error body, at most 200 characters.
fn first_line(body: &[u8]) -> String {
    String::from_utf8_lossy(body)
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .chars()
        .take(200)
        .collect()
}

/// Reads one answer of `/api/song`: its rows and the `X-Total-Count` Navidrome sends. A refusal is
/// logged at warn with its status, the `_start` asked and the first line of its body.
pub async fn read_page(response: reqwest::Response, start: usize) -> Result<RawPage<Value>, PageFailure> {
    let status = response.status();
    let total = response
        .headers()
        .get("x-total-count")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<usize>().ok());
    let body = response
        .bytes()
        .await
        .map_err(|e| PageFailure::Network(e.to_string()))?;
    if !status.is_success() {
        let line = first_line(&body);
        warn!(
            "Navidrome refused its song list at start {start}: HTTP {} {line}",
            status.as_u16()
        );
        return Err(PageFailure::Refused {
            start,
            status: status.as_u16(),
            line,
        });
    }
    match parse_json(&body) {
        Ok(Value::Array(items)) => {
            let raw = items.len();
            Ok(RawPage { items, raw, total })
        }
        _ => Err(PageFailure::NotAList { start }),
    }
}

/// Whether a refused page may be a server error that passes rather than Navidrome's depth bug:
/// a server error past `DevOffsetOptimize` whose words do not name the ambiguous column.
fn may_pass(failure: &PageFailure) -> bool {
    match failure {
        PageFailure::Refused { start, status, line } => {
            *status >= 500 && *start >= DEPTH_LIMIT && !line.to_ascii_lowercase().contains("ambiguous column")
        }
        _ => false,
    }
}

/// Whether `item` is the first of its id in this pass (an item with no id always is).
fn first_time<T: WalkItem>(hasher: &RandomState, seen: &mut HashSet<u64>, item: &T) -> bool {
    item.walk_id().is_none_or(|id| seen.insert(hasher.hash_one(id)))
}

/// One pass over the list, from the start, under `sort`. The rows read, or why the pass failed.
async fn pass<T, F, Fut, V>(
    sort: SongSort,
    fetch: &mut F,
    visit: &mut V,
    deep: &mut bool,
) -> Result<usize, FailureKind>
where
    T: WalkItem,
    F: FnMut(usize, usize, SongSort) -> Fut,
    Fut: Future<Output = Result<RawPage<T>, PageFailure>>,
    V: FnMut(WalkStep<T>) -> Result<(), String>,
{
    // A new hasher each pass: a collision that fails one pass does not fail the next.
    let hasher = RandomState::new();
    let mut seen: HashSet<u64> = HashSet::new();
    // Raw rows visited so far, and rows skipped because a page held them again after a shift.
    let mut read = 0usize;
    let mut behind = 0usize;
    let mut total: Option<usize> = None;
    // What the page before ended on: None before the first page, Some(None) for a last row with
    // no id.
    let mut previous: Option<Option<String>> = None;
    let mut start = 0usize;
    loop {
        let (from, asked) = if previous.is_none() {
            (0, PAGE)
        } else {
            (start - 1, PAGE + 1)
        };
        let page = match fetch(from, start + PAGE, sort).await {
            // A server error past the offset that does not name the column may be one that
            // passes: the page is asked once more before it is taken as the depth bug.
            Err(failure) if sort == SongSort::Id && may_pass(&failure) => {
                info!("Navidrome refused its song list sorted by id at start {from}; asking that page again");
                fetch(from, start + PAGE, sort).await
            }
            page => page,
        }
        .map_err(FailureKind::from)?;
        *deep = true;
        let RawPage {
            items,
            raw,
            total: page_total,
        } = page;
        if page_total.is_some() {
            total = page_total;
        }
        let ends_on = items.last().and_then(|item| item.walk_id()).map(str::to_string);
        let mut fresh: Vec<T> = Vec::with_capacity(items.len());
        match &previous {
            None => {
                for item in items {
                    if !first_time(&hasher, &mut seen, &item) {
                        return Err(FailureKind::Repeated { start: from });
                    }
                    fresh.push(item);
                }
                read += raw;
            }
            Some(last) => {
                // An empty answer where the overlap row should be: the list ended (or shrank).
                if raw == 0 {
                    break;
                }
                let found = match last {
                    Some(id) => items.iter().position(|item| item.walk_id() == Some(id.as_str())),
                    // The row before had no id: the first row is taken to be it.
                    None => (!items.is_empty()).then_some(0),
                };
                let Some(at) = found else {
                    return Err(FailureKind::Moved { start: from });
                };
                // Under recently_added a row added later sorts after the cursor, so a shift to
                // the right means a row moved earlier.
                if at > 0 && sort == SongSort::RecentlyAdded {
                    return Err(FailureKind::Moved { start: from });
                }
                let mut before = items;
                let after = before.split_off(at + 1);
                before.truncate(at);
                let mut shifted = 0usize;
                for item in before {
                    if first_time(&hasher, &mut seen, &item) {
                        fresh.push(item);
                    } else {
                        shifted += 1;
                    }
                }
                for item in after {
                    if !first_time(&hasher, &mut seen, &item) {
                        return Err(FailureKind::Repeated { start: from });
                    }
                    fresh.push(item);
                }
                // A full page that shifted and held nothing new is a server answering the same
                // rows whatever it is asked.
                if at > 0 && fresh.is_empty() && raw >= asked {
                    return Err(FailureKind::Repeated { start: from });
                }
                behind += shifted;
                read += raw.saturating_sub(1 + shifted);
            }
        }
        if !fresh.is_empty() {
            visit(WalkStep::Page(fresh)).map_err(FailureKind::Unreadable)?;
        }
        if raw < asked {
            break;
        }
        previous = Some(ends_on);
        start += PAGE;
    }
    if let Some(total) = total
        && read + behind != total
    {
        return Err(FailureKind::Miscounted { read, total });
    }
    Ok(read)
}

/// Walks the whole list. `fetch(start, end, sort)` answers one page; `visit` is handed each
/// page's new songs and a `Restart` before every pass after a failed one. Ends with the rows
/// read, or with why it could not prove them, and whether any page was read on the way.
pub async fn walk<T, F, Fut, V>(
    memory: &WalkMemory,
    base: &str,
    mut fetch: F,
    mut visit: V,
) -> Result<WalkEnd, (WalkFailure, bool)>
where
    T: WalkItem,
    F: FnMut(usize, usize, SongSort) -> Fut,
    Fut: Future<Output = Result<RawPage<T>, PageFailure>>,
    V: FnMut(WalkStep<T>) -> Result<(), String>,
{
    let mut deep = false;
    let mut failures = 0u32;
    loop {
        let sort = if memory.has(base) {
            SongSort::RecentlyAdded
        } else {
            SongSort::Id
        };
        let failure = match pass(sort, &mut fetch, &mut visit, &mut deep).await {
            Ok(rows) => {
                let end = WalkEnd { rows, deep };
                debug!(
                    "Read {} songs of Navidrome's list sorted by {} in {} pass(es), pages read: {}",
                    end.rows,
                    sort.name(),
                    failures + 1,
                    end.deep
                );
                return Ok(end);
            }
            Err(kind) => WalkFailure { kind, sort },
        };
        failures += 1;
        let depth_bug = sort == SongSort::Id && failure.kind.is_depth_bug();
        if depth_bug {
            memory.note(base);
        }
        if failures >= PASSES || !(depth_bug || failure.kind.is_changing()) {
            // A recently_added walk that could not prove itself lets the next walk try id again
            // (a Navidrome set up with ND_DEVOFFSETOPTIMIZE works with it).
            if sort == SongSort::RecentlyAdded && failure.kind.is_changing() {
                memory.forget(base);
            }
            return Err((failure, deep));
        }
        info!("Navidrome's song list did not read cleanly ({failure}); reading it again");
        if let Err(message) = visit(WalkStep::Restart) {
            return Err((
                WalkFailure {
                    kind: FailureKind::Unreadable(message),
                    sort,
                },
                deep,
            ));
        }
    }
}

/// The walk over a source of pages that answers `(rows, how many rows the page held)` from a
/// start and a count, or None (the test seams; the sort is not asked for). A page's rows are
/// answered by `start` and `count` from a list, so one asked a row early holds the row before.
pub async fn walk_pages<F, Fut>(
    mut read_page: F,
    visit: impl FnMut(WalkStep<LibrarySongRow>) -> Result<(), String>,
) -> Result<WalkEnd, (WalkFailure, bool)>
where
    F: FnMut(i32, i32) -> Fut,
    Fut: Future<Output = Option<(Vec<LibrarySongRow>, usize)>>,
{
    walk(
        &WalkMemory::default(),
        "",
        |start, end, _| {
            let page = read_page(start as i32, (end - start) as i32);
            async move {
                match page.await {
                    Some((items, raw)) => Ok(RawPage {
                        items,
                        raw,
                        total: None,
                    }),
                    None => Err(PageFailure::Network("no page".to_string())),
                }
            }
        },
        visit,
    )
    .await
}

/// [`walk_pages`] into a list, forgetting what a failed pass handed over.
#[cfg(test)]
pub async fn collect_pages<F, Fut>(read_page: F) -> Result<Vec<LibrarySongRow>, (WalkFailure, bool)>
where
    F: FnMut(i32, i32) -> Fut,
    Fut: Future<Output = Option<(Vec<LibrarySongRow>, usize)>>,
{
    let mut rows: Vec<LibrarySongRow> = Vec::new();
    walk_pages(read_page, |step| {
        match step {
            WalkStep::Restart => rows.clear(),
            WalkStep::Page(page) => rows.extend(page),
        }
        Ok(())
    })
    .await?;
    Ok(rows)
}

/// Where a reader of the whole library sends each page's songs.
pub type PageSink = Box<dyn FnMut(WalkStep<LibrarySongRow>) -> Result<(), String> + Send>;

/// One walk of the whole library into a sink: Navidrome's list, or (tests) a list of pages.
pub type ReadAll =
    Arc<dyn Fn(PageSink) -> BoxFuture<'static, Result<WalkEnd, (WalkFailure, bool)>> + Send + Sync>;

/// The walk of Navidrome's own song list, as the admin.
pub fn read_all_over(navidrome: Arc<dyn LibraryApi>) -> ReadAll {
    Arc::new(move |sink| {
        let navidrome = Arc::clone(&navidrome);
        Box::pin(async move { navidrome.walk_songs(sink).await })
    })
}

/// The walk over pages answered from a start and a count (the test seams).
pub fn read_all_over_pages(
    read_page: Arc<
        dyn Fn(i32, i32) -> BoxFuture<'static, Option<(Vec<LibrarySongRow>, usize)>> + Send + Sync,
    >,
) -> ReadAll {
    Arc::new(move |sink| {
        let read_page = Arc::clone(&read_page);
        Box::pin(async move { walk_pages(|start, count| read_page(start, count), sink).await })
    })
}

#[cfg(test)]
#[path = "navidrome_song_walk_tests.rs"]
mod tests;
