//! The proven walk of Navidrome's song list: its sorts, its shift proof and its words, over an
//! in-memory server that can change under it and over a wiremock Navidrome like 0.64.2; and the
//! list the other callers get from it.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use octo_core::settings::{AppSettings, SettingsStore, SubsonicSettings};
use parking_lot::Mutex;
use serde_json::json;
use tracing::Level;
use wiremock::matchers::{any, method, path, query_param};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use super::*;
use crate::services::library::library_api::{LibraryApi, NavidromeLibraryApi};
use crate::services::library::navidrome_playlist_api::NavidromePlaylistApi;
use crate::services::library::navidrome_song_list;
use crate::services::subsonic::NavidromeIdentityService;
use crate::services::test_support::LogCapture;

const BASE: &str = "http://navidrome:4533";

/// A song of the in-memory list: an id, or none.
#[derive(Debug, Clone, PartialEq)]
struct Item(Option<String>);

impl WalkItem for Item {
    fn walk_id(&self) -> Option<&str> {
        self.0.as_deref()
    }
}

fn named(count: usize) -> Vec<Item> {
    (0..count).map(|at| Item(Some(format!("s{at:06}")))).collect()
}

fn ids_of(items: &[Item]) -> Vec<Option<String>> {
    items.iter().map(|item| item.0.clone()).collect()
}

fn distinct(ids: &[Option<String>]) -> usize {
    ids.iter().collect::<HashSet<_>>().len()
}

/// What an edit may do to the list after a page was answered: the list in id order and the list in
/// recently added order, as a scan or a tag write would while the walk is between pages.
type Edit = Box<dyn FnMut(usize, &mut Vec<Item>, &mut Vec<Item>) + Send>;

/// A song list the fetcher answers from.
struct Listing {
    by_id: Mutex<Vec<Item>>,
    by_added: Mutex<Vec<Item>>,
    /// Pages answered so far, over every pass.
    served: AtomicUsize,
    edit: Mutex<Option<Edit>>,
    /// Every request: `_start`, `_end` and the sort.
    asked: Mutex<Vec<(usize, usize, SongSort)>>,
    /// Sends the list's size as the total, as Navidrome does on every page.
    sends_total: bool,
    /// The total to send instead of the list's size.
    says_total: Mutex<Option<usize>>,
    /// Answers every request with the first rows, as a server that ignores `_start` does.
    ignores_start: bool,
    /// The page (by its `_start`) that is refused, and with which status.
    refuses: Mutex<Option<(usize, u16)>>,
    /// The page (by its `_start`) that is refused the first time it is asked, and with which
    /// status.
    refuses_once: Mutex<Option<(usize, u16)>>,
    /// Refuses `_sort=id` from this `_start` on, as Navidrome's depth bug does.
    refuses_id_from: Option<usize>,
}

impl Listing {
    fn of(rows: Vec<Item>) -> Listing {
        Listing {
            by_id: Mutex::new(rows.clone()),
            by_added: Mutex::new(rows),
            served: AtomicUsize::new(0),
            edit: Mutex::new(None),
            asked: Mutex::new(Vec::new()),
            sends_total: true,
            says_total: Mutex::new(None),
            ignores_start: false,
            refuses: Mutex::new(None),
            refuses_once: Mutex::new(None),
            refuses_id_from: None,
        }
    }

    fn editing(&self, edit: impl FnMut(usize, &mut Vec<Item>, &mut Vec<Item>) + Send + 'static) {
        *self.edit.lock() = Some(Box::new(edit));
    }

    fn page(&self, start: usize, end: usize, sort: SongSort) -> Result<RawPage<Item>, PageFailure> {
        self.asked.lock().push((start, end, sort));
        let refused = *self.refuses.lock();
        if let Some((at, status)) = refused
            && start == at
        {
            return Err(PageFailure::Refused {
                start,
                status,
                line: "Bad Gateway".to_string(),
            });
        }
        let mut once = self.refuses_once.lock();
        if let Some((at, status)) = *once
            && start == at
        {
            *once = None;
            return Err(PageFailure::Refused {
                start,
                status,
                line: "Internal Server Error".to_string(),
            });
        }
        drop(once);
        if let Some(from) = self.refuses_id_from
            && sort == SongSort::Id
            && start >= from
        {
            return Err(PageFailure::Refused {
                start,
                status: 500,
                line: "ambiguous column name: id".to_string(),
            });
        }
        let (items, total) = {
            let rows = match sort {
                SongSort::Id => self.by_id.lock(),
                SongSort::RecentlyAdded => self.by_added.lock(),
            };
            let (from, upto) = if self.ignores_start {
                (0, end - start)
            } else {
                (start, end)
            };
            let len = rows.len();
            let page: Vec<Item> = rows[from.min(len)..upto.min(len)].to_vec();
            let total = (*self.says_total.lock()).unwrap_or(len);
            (page, total)
        };
        let raw = items.len();
        let served = self.served.fetch_add(1, Ordering::SeqCst) + 1;
        if let Some(edit) = self.edit.lock().as_mut() {
            edit(served, &mut self.by_id.lock(), &mut self.by_added.lock());
        }
        Ok(RawPage {
            items,
            raw,
            total: self.sends_total.then_some(total),
        })
    }
}

/// What a walk handed over, and how it ended.
struct Walked {
    result: Result<WalkEnd, (WalkFailure, bool)>,
    /// The ids handed over, a restart forgetting those before it.
    ids: Vec<Option<String>>,
    restarts: usize,
}

async fn run(listing: &Listing, memory: &WalkMemory) -> Walked {
    let mut ids: Vec<Option<String>> = Vec::new();
    let mut restarts = 0usize;
    let result = walk(
        memory,
        BASE,
        |start, end, sort| {
            let page = listing.page(start, end, sort);
            async move { page }
        },
        |step: WalkStep<Item>| {
            match step {
                WalkStep::Restart => {
                    ids.clear();
                    restarts += 1;
                }
                WalkStep::Page(page) => ids.extend(page.into_iter().map(|item| item.0)),
            }
            Ok(())
        },
    )
    .await;
    Walked {
        result,
        ids,
        restarts,
    }
}

fn sorts_of(listing: &Listing) -> Vec<SongSort> {
    listing.asked.lock().iter().map(|(_, _, sort)| *sort).collect()
}

/// A small library reads by id in one pass, a page asked from the row before it.
/// Fails without: `navidrome_song_walk.rs`.
#[tokio::test]
async fn a_small_library_is_read_by_id_in_one_pass_with_pages_that_overlap_by_one_row() {
    let listing = Listing::of(named(2_500));

    let walked = run(&listing, &WalkMemory::default()).await;

    let end = walked.result.expect("read");
    assert_eq!((end.rows, end.deep), (2_500, true));
    assert_eq!(walked.restarts, 0);
    assert_eq!(walked.ids, ids_of(&named(2_500)));
    assert_eq!(
        *listing.asked.lock(),
        [
            (0, 1000, SongSort::Id),
            (999, 2000, SongSort::Id),
            (1999, 3000, SongSort::Id)
        ]
    );
}

/// A list of exactly a page, an empty one and a one-song one all end cleanly.
/// Fails without: `navidrome_song_walk.rs`.
#[tokio::test]
async fn lists_of_a_page_none_and_one_end_cleanly() {
    for count in [0usize, 1, 999, 1000, 1001, 2000] {
        let listing = Listing::of(named(count));

        let walked = run(&listing, &WalkMemory::default()).await;

        let end = walked.result.expect("read");
        assert_eq!(end.rows, count, "{count} songs");
        assert_eq!(walked.ids, ids_of(&named(count)), "{count} songs");
        assert_eq!(walked.restarts, 0);
    }
}

/// A song added far behind the cursor shifts the list: the page holds a row already read, which
/// is skipped, and the walk goes on in the same pass.
/// Fails without: `navidrome_song_walk.rs` (the re-sync).
#[tokio::test]
async fn an_insert_far_behind_the_cursor_is_read_around_in_the_same_pass() {
    let listing = Listing::of(named(10_000));
    let mut fired = false;
    listing.editing(move |served, by_id, _| {
        if served == 5 && !fired {
            fired = true;
            by_id.insert(10, Item(Some("new".to_string())));
        }
    });

    let walked = run(&listing, &WalkMemory::default()).await;

    let end = walked.result.expect("read in one pass");
    assert_eq!(walked.restarts, 0);
    assert_eq!(end.rows, 10_000);
    assert_eq!(walked.ids.len(), 10_000);
    assert_eq!(distinct(&walked.ids), 10_000);
    let read: HashSet<&Option<String>> = walked.ids.iter().collect();
    for id in ids_of(&named(10_000)) {
        assert!(read.contains(&id), "{id:?} read");
    }
}

/// Under recently added a song added later sorts after the cursor, so a shift to the right means a
/// row moved earlier: the pass fails and the next one reads everything once.
/// Fails without: `navidrome_song_walk.rs`.
#[tokio::test]
async fn under_recently_added_an_insert_before_the_cursor_fails_the_pass_and_the_retry_reads_all() {
    let listing = Listing::of(named(10_000));
    let mut fired = false;
    listing.editing(move |served, _, by_added| {
        if served == 5 && !fired {
            fired = true;
            by_added.insert(10, Item(Some("new".to_string())));
        }
    });
    let memory = WalkMemory::default();
    memory.note(BASE);

    let walked = run(&listing, &memory).await;

    walked.result.expect("read by the second pass");
    assert_eq!(walked.restarts, 1);
    assert_eq!(walked.ids.len(), 10_001);
    assert_eq!(distinct(&walked.ids), 10_001);
    assert!(
        sorts_of(&listing)
            .iter()
            .all(|sort| *sort == SongSort::RecentlyAdded)
    );
    assert!(memory.has(BASE), "a good walk keeps what the memory knows");
}

/// A song removed before the cursor shifts the list left: the row the page ended on is gone from
/// the next page, the pass fails and the retry reads every song that is left once.
/// Fails without: `navidrome_song_walk.rs`.
#[tokio::test]
async fn a_delete_before_the_cursor_fails_the_pass_and_the_retry_reads_all() {
    let listing = Listing::of(named(10_000));
    let mut fired = false;
    listing.editing(move |served, by_id, _| {
        if served == 5 && !fired {
            fired = true;
            by_id.remove(10);
        }
    });

    let walked = run(&listing, &WalkMemory::default()).await;

    walked.result.expect("read by the second pass");
    assert_eq!(walked.restarts, 1);
    assert_eq!(walked.ids.len(), 9_999);
    assert_eq!(distinct(&walked.ids), 9_999);
}

/// A tag write that moves an already read song to the end of the recently added order fails the
/// pass; the retry reads every song once.
/// Fails without: `navidrome_song_walk.rs`.
#[tokio::test]
async fn a_tag_write_that_moves_a_read_song_to_the_end_fails_a_recently_added_pass() {
    let listing = Listing::of(named(10_000));
    let mut fired = false;
    listing.editing(move |served, _, by_added| {
        if served == 5 && !fired {
            fired = true;
            let moved = by_added.remove(10);
            by_added.push(moved);
        }
    });
    let memory = WalkMemory::default();
    memory.note(BASE);

    let walked = run(&listing, &memory).await;

    walked.result.expect("read by the second pass");
    assert_eq!(walked.restarts, 1);
    assert_eq!(walked.ids.len(), 10_000);
    assert_eq!(distinct(&walked.ids), 10_000);
}

/// Songs added while a recently added pass runs sort after the cursor: read in the same pass,
/// the total rising is no failure.
/// Fails without: `navidrome_song_walk.rs`.
#[tokio::test]
async fn songs_appended_during_a_recently_added_pass_are_read_in_the_same_pass() {
    let listing = Listing::of(named(2_500));
    let mut fired = false;
    listing.editing(move |served, _, by_added| {
        if served == 2 && !fired {
            fired = true;
            by_added.extend((0..3).map(|at| Item(Some(format!("x{at}")))));
        }
    });
    let memory = WalkMemory::default();
    memory.note(BASE);

    let walked = run(&listing, &memory).await;

    let end = walked.result.expect("read in one pass");
    assert_eq!(walked.restarts, 0);
    assert_eq!(end.rows, 2_503);
    assert_eq!(walked.ids.len(), 2_503);
}

/// An already read song moved in the recently added order changes nothing for a walk by id: ids
/// never move.
/// Fails without: `navidrome_song_walk.rs`.
#[tokio::test]
async fn a_move_of_a_read_song_at_a_total_of_30000_does_not_trouble_a_walk_by_id() {
    let listing = Listing::of(named(30_000));
    let mut fired = false;
    listing.editing(move |served, _, by_added| {
        if served == 10 && !fired {
            fired = true;
            let moved = by_added.remove(10);
            by_added.push(moved);
        }
    });

    let walked = run(&listing, &WalkMemory::default()).await;

    let end = walked.result.expect("read in one pass");
    assert_eq!(end.rows, 30_000);
    assert_eq!(walked.restarts, 0);
    assert!(sorts_of(&listing).iter().all(|sort| *sort == SongSort::Id));
}

/// A total that does not add up fails every pass, three of them, and says the list kept changing.
/// Fails without: `navidrome_song_walk.rs`.
#[tokio::test]
async fn a_short_count_fails_three_passes_and_says_the_list_kept_changing() {
    let listing = Listing::of(named(2_500));
    *listing.says_total.lock() = Some(2_600);
    let memory = WalkMemory::default();

    let walked = run(&listing, &memory).await;

    let (failure, deep) = walked.result.expect_err("never proved");
    assert_eq!(
        failure.kind,
        FailureKind::Miscounted {
            read: 2_500,
            total: 2_600
        }
    );
    assert_eq!(failure.sort, SongSort::Id);
    assert!(deep);
    assert_eq!(walked.restarts, 2);
    assert_eq!(
        failure.words(),
        "Octo could not read your library from Navidrome. Navidrome's list kept changing while Octo read it. Octo tries again later."
    );
    assert!(!memory.has(BASE), "an id walk leaves the memory alone");
}

/// A server that ignores `_start` answers the same rows whatever it is asked; the walk ends with
/// a failure instead of looping.
/// Fails without: `navidrome_song_walk.rs`.
#[tokio::test]
async fn a_server_that_ignores_start_ends_the_walk_with_a_failure() {
    let mut listing = Listing::of(named(5_000));
    listing.ignores_start = true;

    let walked = tokio::time::timeout(Duration::from_secs(10), run(&listing, &WalkMemory::default()))
        .await
        .expect("it ends");

    let (failure, _) = walked.result.expect_err("not proved");
    assert!(
        matches!(failure.kind, FailureKind::Repeated { .. }),
        "{failure:?}"
    );
}

/// A row with no id is counted and never checked, even at a page's end.
/// Fails without: `navidrome_song_walk.rs`.
#[tokio::test]
async fn rows_without_ids_are_counted_and_not_checked() {
    let listing = Listing::of(vec![Item(None); 2_500]);

    let walked = run(&listing, &WalkMemory::default()).await;

    let end = walked.result.expect("read");
    assert_eq!(end.rows, 2_500);
    assert_eq!(walked.ids.len(), 2_500);
    assert_eq!(walked.restarts, 0);
}

/// There is no cap: 201,000 songs are read to the end.
/// Fails without: `navidrome_song_walk.rs`, `navidrome_song_list.rs` (the 200,000 cap).
#[tokio::test]
async fn there_is_no_cap_on_the_songs_read() {
    let listing = Listing::of(named(201_000));

    let walked = run(&listing, &WalkMemory::default()).await;

    let end = walked.result.expect("read");
    assert_eq!(end.rows, 201_000);
    assert_eq!(walked.ids.len(), 201_000);
    assert_eq!(walked.restarts, 0);
}

/// A refusal that is not the depth bug (a 502 at page 30) ends the walk as itself, restarts
/// nothing and leaves the memory alone.
/// Fails without: `navidrome_song_walk.rs`.
#[tokio::test]
async fn a_transient_502_at_page_30_is_refused_and_never_the_depth_bug() {
    let listing = Listing::of(named(40_000));
    *listing.refuses.lock() = Some((28_999, 502));
    let memory = WalkMemory::default();

    let walked = run(&listing, &memory).await;

    let (failure, deep) = walked.result.expect_err("refused");
    assert_eq!(
        failure.kind,
        FailureKind::Refused {
            start: 28_999,
            status: 502,
            line: "Bad Gateway".to_string()
        }
    );
    assert!(deep);
    assert_eq!(walked.restarts, 0);
    assert!(!memory.has(BASE));
    assert!(sorts_of(&listing).iter().all(|sort| *sort == SongSort::Id));
    assert_eq!(
        failure.words(),
        "Octo could not read your library from Navidrome. Navidrome had an error. Check Navidrome's own log, then try again."
    );
}

/// The depth bug restarts the walk with recently added, remembers the address, and the next walk
/// starts with recently added.
/// Fails without: `navidrome_song_walk.rs`, `navidrome_identity_service.rs`.
#[tokio::test]
async fn a_depth_bug_refusal_restarts_with_recently_added_and_is_remembered() {
    let mut listing = Listing::of(named(4_000));
    listing.refuses_id_from = Some(1_999);
    let memory = WalkMemory::default();

    let walked = run(&listing, &memory).await;

    let end = walked.result.expect("read after the switch");
    assert_eq!(end.rows, 4_000);
    assert_eq!(walked.restarts, 1);
    assert_eq!(walked.ids.len(), 4_000);
    assert_eq!(distinct(&walked.ids), 4_000);
    assert!(memory.has(BASE));
    let sorts = sorts_of(&listing);
    assert!(sorts[..3].iter().all(|sort| *sort == SongSort::Id));
    assert!(sorts[3..].iter().all(|sort| *sort == SongSort::RecentlyAdded));

    let before = sorts.len();
    run(&listing, &memory).await.result.expect("again");
    assert!(
        sorts_of(&listing)[before..]
            .iter()
            .all(|sort| *sort == SongSort::RecentlyAdded)
    );
}

/// A server error past 50,000 that names no column and passes when the page is asked again
/// does not switch the sort: the walk reads on by id, restarts nothing and remembers nothing.
/// Fails without: `navidrome_song_walk.rs`.
#[tokio::test]
async fn one_passing_500_past_50000_does_not_switch_the_sort() {
    let listing = Listing::of(named(60_000));
    *listing.refuses_once.lock() = Some((50_999, 500));
    let memory = WalkMemory::default();

    let walked = run(&listing, &memory).await;

    let end = walked.result.expect("read by id");
    assert_eq!(end.rows, 60_000);
    assert_eq!(walked.ids.len(), 60_000);
    assert_eq!(distinct(&walked.ids), 60_000);
    assert_eq!(walked.restarts, 0);
    assert!(!memory.has(BASE));
    assert!(sorts_of(&listing).iter().all(|sort| *sort == SongSort::Id));
    let asked_at_50999 = listing
        .asked
        .lock()
        .iter()
        .filter(|(start, _, _)| *start == 50_999)
        .count();
    assert_eq!(asked_at_50999, 2, "the refused page is asked once more");
}

/// A refusal that names the ambiguous column is the depth bug at once: the page is not asked
/// again by id.
/// Fails without: `navidrome_song_walk.rs`.
#[tokio::test]
async fn a_refusal_naming_the_ambiguous_column_switches_the_sort_without_asking_again() {
    let mut listing = Listing::of(named(60_000));
    listing.refuses_id_from = Some(50_999);
    let memory = WalkMemory::default();

    let walked = run(&listing, &memory).await;

    walked.result.expect("read after the switch");
    assert!(memory.has(BASE));
    let by_id_at_50999 = listing
        .asked
        .lock()
        .iter()
        .filter(|(start, _, sort)| *start == 50_999 && *sort == SongSort::Id)
        .count();
    assert_eq!(by_id_at_50999, 1);
}

/// What counts as the depth bug, and every sentence the failures say.
/// Fails without: `navidrome_song_walk.rs`.
#[test]
fn the_words_say_what_happened_and_nothing_more() {
    let base = "Octo could not read your library from Navidrome.";
    let failure = |kind: FailureKind, sort: SongSort| WalkFailure { kind, sort };
    let refused = |status: u16, start: usize, line: &str| FailureKind::Refused {
        start,
        status,
        line: line.to_string(),
    };
    let depth = format!(
        "{base} Navidrome cannot list more than 50,000 songs for Octo. Set ND_DEVOFFSETOPTIMIZE=1073741824 on it."
    );
    // Past the offset, or naming the column, but only as a server error past the offset.
    assert_eq!(
        failure(refused(500, 51_000, "x"), SongSort::RecentlyAdded).words(),
        depth
    );
    assert_eq!(
        failure(refused(500, 10, "ambiguous column name: id"), SongSort::Id).words(),
        depth
    );
    assert_eq!(
        failure(refused(502, 10, "Bad Gateway"), SongSort::Id).words(),
        format!("{base} {NAVIDROME_HAD_AN_ERROR}")
    );
    assert_eq!(
        failure(refused(404, 60_000, "Not Found"), SongSort::Id).words(),
        format!("{base} {NAVIDROME_HAD_AN_ERROR}")
    );
    let changing_id =
        format!("{base} Navidrome's list kept changing while Octo read it. Octo tries again later.");
    let changing_added = format!(
        "{base} Navidrome's list kept changing while Octo read it. Octo tries again later; setting ND_DEVOFFSETOPTIMIZE=1073741824 on Navidrome lets Octo read it in an order that changes less."
    );
    for kind in [
        FailureKind::Repeated { start: 5 },
        FailureKind::Moved { start: 5 },
        FailureKind::Miscounted { read: 1, total: 2 },
    ] {
        assert_eq!(failure(kind.clone(), SongSort::Id).words(), changing_id);
        assert_eq!(failure(kind, SongSort::RecentlyAdded).words(), changing_added);
    }
    assert_eq!(
        failure(FailureKind::NoSignIn, SongSort::Id).words(),
        format!("{base} It needs a Navidrome admin sign-in under Music server.")
    );
    for kind in [
        FailureKind::Network("down".to_string()),
        FailureKind::NotAList { start: 0 },
        FailureKind::Unreadable("bad".to_string()),
    ] {
        assert_eq!(failure(kind, SongSort::Id).words(), base);
    }
}

// ---- A Navidrome like 0.64.2, over HTTP ----------------------------------------------------

const DEPTH_REFUSAL: &str = r#"{"error":"ambiguous column name: id"}null"#;

/// A Navidrome that lists `total` songs, answers 500 to `_sort=id` past offset 50,000 and sends
/// `X-Total-Count`. `recently_added` is the order the songs were added in, `id` their ids sorted:
/// another order. With `ties`, every page of the recently added list after the first comes back
/// with its first two rows swapped, as tied dates make a real one do.
struct Navidrome {
    by_added: Vec<(String, String)>,
    by_id: Vec<(String, String)>,
    refusal: &'static str,
    ties: bool,
}

impl Navidrome {
    fn new(total: usize, refusal: &'static str, ties: bool) -> Navidrome {
        let by_added: Vec<(String, String)> = (0..total)
            .map(|at| {
                let id = format!("id{:06}", (at * 7) % total);
                let text = format!(r#"{{"id":"{id}","path":"Artist/Album/{at}.flac","size":1}}"#);
                (id, text)
            })
            .collect();
        let mut by_id = by_added.clone();
        by_id.sort_by(|a, b| a.0.cmp(&b.0));
        Navidrome {
            by_added,
            by_id,
            refusal,
            ties,
        }
    }
}

impl Respond for Navidrome {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let route = request.url.path();
        if route == "/auth/login" {
            return ResponseTemplate::new(200)
                .set_body_json(json!({ "token": "jwt", "isAdmin": true, "username": "admin" }));
        }
        if route != "/api/song" {
            return ResponseTemplate::new(200).set_body_json(json!([]));
        }
        let asked = |name: &str| {
            request
                .url
                .query_pairs()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.into_owned())
        };
        let start: usize = asked("_start").and_then(|value| value.parse().ok()).unwrap_or(0);
        let end: usize = asked("_end")
            .and_then(|value| value.parse().ok())
            .unwrap_or(usize::MAX);
        let by_id = asked("_sort").as_deref() == Some("id");
        if by_id && start > 50_000 {
            return ResponseTemplate::new(500).set_body_string(self.refusal);
        }
        let rows = if by_id { &self.by_id } else { &self.by_added };
        let from = start.min(rows.len());
        let upto = end.min(rows.len());
        let mut page: Vec<&str> = rows[from..upto].iter().map(|(_, text)| text.as_str()).collect();
        if self.ties && !by_id && start > 0 && page.len() > 1 {
            page.swap(0, 1);
        }
        ResponseTemplate::new(200)
            .insert_header("X-Total-Count", rows.len().to_string())
            .set_body_raw(format!("[{}]", page.join(",")), "application/json")
    }
}

fn api_at(url: &str) -> Arc<dyn LibraryApi> {
    let settings = Arc::new(SettingsStore::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            url: Some(url.to_string()),
            admin_username: Some("admin".into()),
            admin_password: Some("pw".into()),
            auto_detect_download_path: false,
            ..Default::default()
        },
        ..Default::default()
    }));
    let http = crate::services::http_client_factory::default_client();
    let identity = NavidromeIdentityService::new(Arc::clone(&settings), http.clone());
    NavidromeLibraryApi::playlists_only(Arc::new(NavidromePlaylistApi::new(http, identity, settings)))
}

async fn navidrome_api(fake: Navidrome) -> (MockServer, Arc<dyn LibraryApi>) {
    let server = MockServer::builder().start().await;
    Mock::given(any()).respond_with(fake).mount(&server).await;
    let api = api_at(&server.uri());
    (server, api)
}

/// The `_sort` of every song list request the server got, in order.
async fn sorts(server: &MockServer) -> Vec<String> {
    server
        .received_requests()
        .await
        .expect("recorded")
        .iter()
        .filter(|request| request.url.path() == "/api/song")
        .map(|request| {
            request
                .url
                .query_pairs()
                .find(|(key, _)| key == "_sort")
                .map(|(_, value)| value.into_owned())
                .unwrap_or_default()
        })
        .collect()
}

fn distinct_ids(rows: &[LibrarySongRow]) -> usize {
    rows.iter()
        .map(|row| row.id.as_str())
        .collect::<HashSet<_>>()
        .len()
}

/// A Navidrome that refuses `_sort=id` past 50,000: the walk restarts with `recently_added`, reads
/// 52,000 songs once each, and the next walk sends no `_sort=id` at all.
/// Fails without: `navidrome_song_walk.rs`, `navidrome_playlist_api.rs`, `navidrome_identity_service.rs`.
#[tokio::test]
async fn a_navidrome_refusing_id_past_50000_is_read_whole_in_recently_added_order_and_remembered() {
    let (server, api) = navidrome_api(Navidrome::new(52_000, DEPTH_REFUSAL, false)).await;

    let rows = api.list_all_songs().await.expect("the whole library");

    assert_eq!(rows.len(), 52_000);
    assert_eq!(distinct_ids(&rows), 52_000);
    let first = sorts(&server).await;
    // Fifty-two pages by id (the last one refused), then fifty-three by recently added.
    assert_eq!(first.len(), 105);
    assert!(first[..52].iter().all(|sort| sort == "id"));
    assert!(first[52..].iter().all(|sort| sort == "recently_added"));

    let again = api.list_all_songs().await.expect("the whole library again");
    assert_eq!(again.len(), 52_000);
    let all = sorts(&server).await;
    assert_eq!(all.len(), 105 + 53);
    assert!(all[105..].iter().all(|sort| sort == "recently_added"));
}

/// An older Navidrome that names no column in its refusal and a library of exactly 51,000: the
/// refusal is asked once more, then taken as the depth bug by its status and its offset.
/// Fails without: `navidrome_song_walk.rs`.
#[tokio::test]
async fn an_older_navidrome_with_distinct_dates_reads_past_50000_the_same_way() {
    let (server, api) = navidrome_api(Navidrome::new(51_000, "Internal Server Error", false)).await;

    let rows = api.list_all_songs().await.expect("the whole library");

    assert_eq!(rows.len(), 51_000);
    assert_eq!(distinct_ids(&rows), 51_000);
    let all = sorts(&server).await;
    // Fifty-one pages by id, the refused one twice.
    assert_eq!(all.iter().filter(|sort| sort.as_str() == "id").count(), 53);
    assert_eq!(
        all.iter()
            .filter(|sort| sort.as_str() == "recently_added")
            .count(),
        52
    );
}

/// A recently added order that does not hold (tied dates) fails the proof three times: the walk
/// ends with its words, and the next walk tries `id` again.
/// Fails without: `navidrome_song_walk.rs`, `navidrome_identity_service.rs`.
#[tokio::test]
async fn a_recently_added_walk_that_fails_its_proof_three_times_ends_with_its_words_and_lets_id_be_tried_again()
 {
    let (server, api) = navidrome_api(Navidrome::new(52_000, DEPTH_REFUSAL, true)).await;

    let (failure, deep) = api.list_all_songs().await.expect_err("the proof fails");

    assert_eq!(failure.kind, FailureKind::Moved { start: 999 });
    assert_eq!(failure.sort, SongSort::RecentlyAdded);
    assert!(deep);
    assert_eq!(
        failure.words(),
        "Octo could not read your library from Navidrome. Navidrome's list kept changing while Octo read it. Octo tries again later; setting ND_DEVOFFSETOPTIMIZE=1073741824 on Navidrome lets Octo read it in an order that changes less."
    );
    let before = sorts(&server).await.len();
    let _ = api.list_all_songs().await;
    let next = sorts(&server).await;
    assert_eq!(next[before], "id", "the next walk tries id again");
}

/// A refused page logs a warning with its status and the first line of Navidrome's answer.
/// Fails without: `navidrome_song_walk.rs` (the logging in `read_page`).
#[tokio::test]
async fn a_refused_page_logs_a_warning_with_its_status_and_line_and_ends_the_walk() {
    let (logs, _guard) = LogCapture::start();
    let server = MockServer::builder().start().await;
    Mock::given(method("POST"))
        .and(path("/auth/login"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "token": "jwt", "isAdmin": true, "username": "admin" })),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/song"))
        .respond_with(ResponseTemplate::new(500).set_body_string("boom\nsecond line"))
        .mount(&server)
        .await;

    let (failure, deep) = api_at(&server.uri()).list_all_songs().await.expect_err("refused");

    assert_eq!(
        failure.kind,
        FailureKind::Refused {
            start: 0,
            status: 500,
            line: "boom".to_string()
        }
    );
    assert!(!deep, "no page was read");
    assert_eq!(
        failure.words(),
        "Octo could not read your library from Navidrome. Navidrome had an error. Check Navidrome's own log, then try again."
    );
    let warned = logs.at(Level::WARN);
    assert_eq!(warned.len(), 1, "{warned:?}");
    assert!(
        warned[0].contains("500") && warned[0].contains("boom"),
        "{warned:?}"
    );
}

// ---- The list the other callers get --------------------------------------------------------

fn identity_for(server: &MockServer, signed_in: bool) -> NavidromeIdentityService {
    let settings = Arc::new(SettingsStore::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            url: Some(server.uri()),
            auto_detect_download_path: false,
            ..Default::default()
        },
        ..Default::default()
    }));
    let identity = NavidromeIdentityService::new(settings, reqwest::Client::new());
    if signed_in {
        identity.capture_login(
            br#"{"token":"jwt-1","isAdmin":true,"username":"admin","subsonicToken":"tok","subsonicSalt":"salt"}"#,
        );
    }
    identity
}

/// A list the walk proved is whole.
/// Fails without: `navidrome_song_list.rs`.
#[tokio::test]
async fn a_list_read_whole_says_so() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/song"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("X-Total-Count", "2")
                .set_body_json(json!([{ "id": "a", "path": "A.flac" }, { "id": "b", "path": "B.flac" }])),
        )
        .mount(&server)
        .await;
    let identity = identity_for(&server, true);

    let listed = navidrome_song_list::list(
        Some(&identity),
        Some(&reqwest::Client::new()),
        Some(&server.uri()),
        "/music",
    )
    .await;

    assert!(listed.whole && listed.asked);
    assert_eq!(listed.songs.len(), 2);
    assert!(listed.songs.contains_key("/music/A.flac"));
}

/// A sign-in Navidrome no longer takes (its session ran out) is refused with 401: the walk signs
/// in again once, asks that page again and reads every later page with the fresh token.
/// Fails without: `navidrome_song_list.rs`.
#[tokio::test]
async fn a_walk_whose_sign_in_ran_out_signs_in_again_and_reads_the_whole_list() {
    use wiremock::matchers::header;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/auth/login"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "token": "jwt-2", "isAdmin": true, "username": "admin" })),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/song"))
        .and(header("X-Nd-Authorization", "Bearer jwt-1"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;
    let first: Vec<serde_json::Value> = (0..1000)
        .map(|at| json!({ "id": format!("s{at:04}"), "path": format!("{at}.flac") }))
        .collect();
    Mock::given(method("GET"))
        .and(path("/api/song"))
        .and(header("X-Nd-Authorization", "Bearer jwt-2"))
        .and(query_param("_start", "0"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("X-Total-Count", "1001")
                .set_body_json(first),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/song"))
        .and(header("X-Nd-Authorization", "Bearer jwt-2"))
        .and(query_param("_start", "999"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("X-Total-Count", "1001")
                .set_body_json(json!([
                    { "id": "s0999", "path": "999.flac" },
                    { "id": "s1000", "path": "1000.flac" }
                ])),
        )
        .mount(&server)
        .await;
    let settings = Arc::new(SettingsStore::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            url: Some(server.uri()),
            admin_username: Some("admin".into()),
            admin_password: Some("pw".into()),
            auto_detect_download_path: false,
            ..Default::default()
        },
        ..Default::default()
    }));
    let identity = NavidromeIdentityService::new(settings, reqwest::Client::new());
    identity.capture_login(br#"{"token":"jwt-1","isAdmin":true,"username":"admin"}"#);

    let listed = navidrome_song_list::list(
        Some(&identity),
        Some(&reqwest::Client::new()),
        Some(&server.uri()),
        "/music",
    )
    .await;

    assert!(listed.whole && listed.asked);
    assert_eq!(listed.songs.len(), 1001);
    let requests = server.received_requests().await.expect("recorded");
    let with = |token: &str| {
        requests
            .iter()
            .filter(|request| {
                request.url.path() == "/api/song"
                    && request
                        .headers
                        .get("X-Nd-Authorization")
                        .and_then(|value| value.to_str().ok())
                        == Some(token)
            })
            .count()
    };
    assert_eq!(with("Bearer jwt-1"), 1, "the stale token is used once");
    assert_eq!(with("Bearer jwt-2"), 2);
    let sign_ins = requests
        .iter()
        .filter(|request| request.url.path() == "/auth/login")
        .count();
    assert_eq!(sign_ins, 1);
}

/// A list whose second page is refused is not whole, keeps what the first page held, and still
/// says Navidrome was asked.
/// Fails without: `navidrome_song_list.rs`.
#[tokio::test]
async fn a_list_that_stopped_part_way_keeps_what_was_read_and_is_not_whole() {
    let server = MockServer::start().await;
    let page: Vec<serde_json::Value> = (0..1000)
        .map(|at| json!({ "id": format!("s{at}"), "path": format!("{at}.flac") }))
        .collect();
    Mock::given(method("GET"))
        .and(path("/api/song"))
        .and(query_param("_start", "0"))
        .respond_with(ResponseTemplate::new(200).set_body_json(page))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/song"))
        .and(query_param("_start", "999"))
        .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
        .mount(&server)
        .await;
    let identity = identity_for(&server, true);

    let listed = navidrome_song_list::list(
        Some(&identity),
        Some(&reqwest::Client::new()),
        Some(&server.uri()),
        "/music",
    )
    .await;

    assert!(!listed.whole);
    assert!(listed.asked);
    assert_eq!(listed.songs.len(), 1000);
}

/// With no sign-in, no client or no address Navidrome is not asked at all.
/// Fails without: `navidrome_song_list.rs`.
#[tokio::test]
async fn a_list_nobody_could_ask_for_says_it_was_not_asked() {
    let server = MockServer::start().await;
    let signed_out = identity_for(&server, false);

    let listed = navidrome_song_list::list(
        Some(&signed_out),
        Some(&reqwest::Client::new()),
        Some(&server.uri()),
        "/music",
    )
    .await;
    assert!(!listed.asked && !listed.whole && listed.songs.is_empty());

    let nothing = navidrome_song_list::list(None, None, None, "/music").await;
    assert!(!nothing.asked && !nothing.whole && nothing.songs.is_empty());
}
