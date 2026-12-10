//! Keyset pages: complete and unique under ties, steady while songs are played, the rated and
//! unrated meeting once, big tie groups, empty capped pages, caps, random order, cursor checks,
//! the index each sort walks, and counts.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use rusqlite::params_from_iter;
use serde_json::json;

use super::counts::{self, COUNT_CHUNK, CountCache, Counted};
use super::paging::{
    self, AnnIndex, LARGEST_CHUNK, ListError, Position, ROUND_ROWS, SortVal, read_page, read_page_with,
    seed_of,
};
use super::rules::Rules;
use super::rules_sql::{Compiled, ListKind, PlaylistBindings, SqlScope};
use super::test_lib::{
    CREATED_MS, DAY_MS, NOW_MS, OWNER, TestLib, TestSong, ann, compile_for, compile_sorted, rules,
};
use crate::services::user_data::ItemType;
use crate::services::user_data::rule_fns::{AnnCache, AnnScope, SetScope, shuffle_key};

/// Every page of `compiled`, `size` rows at a time.
async fn pages(lib: &TestLib, compiled: &Arc<Compiled>, size: usize, cap: usize) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let page = read_page(lib.ctx(), OWNER, compiled, cursor.as_deref(), size, cap)
            .await
            .expect("the page reads");
        out.push(page.items.into_iter().map(|hit| hit.id).collect());
        match page.next {
            Some(next) => cursor = Some(next),
            None => return out,
        }
    }
}

fn flat(pages: Vec<Vec<String>>) -> Vec<String> {
    pages.into_iter().flatten().collect()
}

fn assert_unique(ids: &[String]) {
    let seen: HashSet<&String> = ids.iter().collect();
    assert_eq!(seen.len(), ids.len(), "no row is served twice");
}

fn none() -> Rules {
    Rules::default()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pages_are_unique_and_complete_under_ties() {
    let lib = TestLib::new().await;
    let songs: Vec<TestSong> = (0..1234)
        .map(|i| {
            let title = if i % 2 == 0 {
                format!("T{:02}", i % 50)
            } else {
                format!("t{:02}", i % 50)
            };
            TestSong {
                year: 2000 + i64::from(i % 7),
                ..TestSong::new(&format!("p{i:04}"), &title)
            }
        })
        .collect();
    let facts: Vec<(String, String, i64)> = songs
        .iter()
        .map(|song| (song.id.clone(), song.title.to_ascii_lowercase(), song.year))
        .collect();
    lib.add_songs(songs).await;

    let mut by_title = facts.clone();
    by_title.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(&b.0)));
    let title_asc: Vec<String> = by_title.iter().map(|fact| fact.0.clone()).collect();
    let mut by_title_desc = facts.clone();
    by_title_desc.sort_by(|a, b| b.1.cmp(&a.1).then(b.0.cmp(&a.0)));
    let title_desc: Vec<String> = by_title_desc.iter().map(|fact| fact.0.clone()).collect();
    let mut by_year = facts;
    by_year.sort_by(|a, b| b.2.cmp(&a.2).then(a.1.cmp(&b.1)).then(b.0.cmp(&a.0)));
    let year_title: Vec<String> = by_year.iter().map(|fact| fact.0.clone()).collect();

    for (sort, expected) in [
        ("title", title_asc),
        ("-title", title_desc),
        ("-year,title", year_title),
    ] {
        let read = pages(
            &lib,
            &compile_sorted(ListKind::Song, &none(), sort, 1),
            100,
            usize::MAX,
        )
        .await;
        assert_eq!(read.len(), 13, "{sort}: 12 full pages and one of 34");
        assert!(read[..12].iter().all(|page| page.len() == 100), "{sort}");
        assert_eq!(flat(read), expected, "{sort}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn playing_songs_between_pages_serves_none_twice() {
    let lib = TestLib::new().await;
    lib.add_songs(
        (0..300)
            .map(|i| TestSong::new(&format!("q{i:03}"), "Same"))
            .collect(),
    )
    .await;
    let plays = |i: i64, extra: i64| ann(&format!("q{i:03}"), 0, i % 10 + extra, false, None);
    lib.annotate(OWNER, ItemType::Song, (0..300).map(|i| plays(i, 0)).collect())
        .await;
    let compiled = compile_sorted(ListKind::Song, &none(), "-playcount", 1);
    let first = read_page(lib.ctx(), OWNER, &compiled, None, 40, usize::MAX)
        .await
        .expect("page one");
    assert_eq!(first.items.len(), 40);
    lib.annotate(OWNER, ItemType::Song, (0..300).map(|i| plays(i, i % 3)).collect())
        .await;
    let mut served: Vec<String> = first.items.into_iter().map(|hit| hit.id).collect();
    let mut cursor = first.next;
    while let Some(at) = cursor {
        let page = read_page(lib.ctx(), OWNER, &compiled, Some(&at), 40, usize::MAX)
            .await
            .expect("the next page");
        served.extend(page.items.into_iter().map(|hit| hit.id));
        cursor = page.next;
    }
    assert_unique(&served);
    for i in (0..300).filter(|i| i % 3 == 0) {
        let id = format!("q{i:03}");
        assert!(
            served.contains(&id),
            "{id} kept its play count and is served once"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rated_and_unrated_songs_meet_once() {
    let lib = TestLib::new().await;
    lib.add_songs(
        (0..30)
            .map(|i| TestSong::new(&format!("r{i:02}"), "Same"))
            .collect(),
    )
    .await;
    let rating = |i: usize| i32::try_from(i % 5 + 1).unwrap_or(1);
    lib.annotate(
        OWNER,
        ItemType::Song,
        (0..10)
            .map(|i| ann(&format!("r{i:02}"), rating(i), 0, false, None))
            .collect(),
    )
    .await;
    let mut rated: Vec<(i32, String)> = (0..10).map(|i| (rating(i), format!("r{i:02}"))).collect();
    let unrated: Vec<String> = (10..30).map(|i| format!("r{i:02}")).collect();

    rated.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
    let mut desc: Vec<String> = rated.iter().map(|row| row.1.clone()).collect();
    desc.extend(unrated.iter().rev().cloned());
    let read = flat(
        pages(
            &lib,
            &compile_sorted(ListKind::Song, &none(), "-rating", 1),
            7,
            usize::MAX,
        )
        .await,
    );
    assert_eq!(read, desc);

    rated.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    let mut asc = unrated.clone();
    asc.extend(rated.iter().map(|row| row.1.clone()));
    let read = flat(
        pages(
            &lib,
            &compile_sorted(ListKind::Song, &none(), "rating", 1),
            7,
            usize::MAX,
        )
        .await,
    );
    assert_eq!(read, asc);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_snapshot_serves_the_page_and_the_count_when_a_rating_moves_mid_request() {
    let lib = TestLib::new().await;
    lib.add_songs(
        (0..20)
            .map(|i| TestSong::new(&format!("m{i:02}"), "Same"))
            .collect(),
    )
    .await;
    lib.annotate(
        OWNER,
        ItemType::Song,
        (0..5)
            .map(|i| ann(&format!("m{i:02}"), if i == 0 { 4 } else { 3 }, 0, false, None))
            .collect(),
    )
    .await;
    let compiled = compile_sorted(
        ListKind::Song,
        &rules(json!({"rules": [{"field": "rating", "op": "gt", "value": 0}]})),
        "-rating",
        1,
    );
    let (version, snapshot) = lib.user_data.ann_snapshot(OWNER).await.expect("snapshot");
    // The rating changes after the request took its snapshot.
    lib.annotate(OWNER, ItemType::Song, vec![ann("m00", 0, 0, false, None)])
        .await;
    let mut served = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let page = read_page_with(
            lib.ctx(),
            &compiled,
            Arc::clone(&snapshot),
            cursor.as_deref(),
            2,
            usize::MAX,
        )
        .await
        .expect("the page reads");
        served.extend(page.items.into_iter().map(|hit| hit.id));
        match page.next {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    assert_unique(&served);
    let cache = CountCache::new();
    let counted = cache
        .count_with(
            lib.ctx(),
            &compiled,
            Some(version),
            Arc::clone(&snapshot),
            1,
            NOW_MS,
        )
        .await
        .expect("counts");
    assert_eq!(counted, Counted::Exact(5));
    assert_eq!(
        served.len(),
        5,
        "the pages and the count read the same snapshot: {served:?}"
    );
    assert_eq!(
        served.first().map(String::as_str),
        Some("m00"),
        "the rating group only the snapshot holds leads the list"
    );
    // The next request reads the moved rating: the count over the older snapshot was kept
    // under that snapshot's version, so it does not answer for the new one.
    let follow_up = cache
        .count(lib.ctx(), OWNER, &compiled, 1, NOW_MS)
        .await
        .expect("counts again");
    assert_eq!(
        follow_up,
        Counted::Exact(4),
        "a count kept over an older snapshot is not served for a newer one"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_snapshot_carries_the_version_it_was_read_at() {
    let lib = TestLib::new().await;
    lib.add_songs(vec![TestSong::new("v0", "Same")]).await;
    lib.annotate(OWNER, ItemType::Song, vec![ann("v0", 2, 0, false, None)])
        .await;
    let (first, cache) = lib.user_data.ann_snapshot(OWNER).await.expect("snapshot");
    assert_eq!(first, lib.user_data.annotation_version(OWNER));
    assert_eq!(cache.songs.get("v0").map(|row| row.rating), Some(2));
    let (again, kept) = lib.user_data.ann_snapshot(OWNER).await.expect("snapshot");
    assert_eq!(again, first, "an unchanged person reads the same version");
    assert!(Arc::ptr_eq(&cache, &kept), "and the same kept snapshot");
    lib.annotate(OWNER, ItemType::Song, vec![ann("v0", 5, 0, false, None)])
        .await;
    let (moved, fresh) = lib.user_data.ann_snapshot(OWNER).await.expect("snapshot");
    assert_ne!(moved, first, "a rating moves the version");
    assert_eq!(
        fresh.songs.get("v0").map(|row| row.rating),
        Some(5),
        "the new version holds the new rating"
    );
}

#[test]
fn the_snapshot_index_orders_groups_and_ids_like_the_annotation_index() {
    let mut cache = AnnCache::default();
    for (id, rating) in [("b", 2), ("a", 2), ("c", 5), ("d", 0)] {
        cache.songs.insert(
            id.to_string(),
            crate::services::user_data::rule_fns::AnnRow {
                rating,
                ..Default::default()
            },
        );
    }
    let index = AnnIndex::of(
        &cache,
        ItemType::Song,
        crate::services::user_data::AnnColumn::Rating,
    );
    let two = crate::services::user_data::AnnValue::Int(2);
    let five = crate::services::user_data::AnnValue::Int(5);
    let desc: Vec<(_, u64)> = index
        .groups(true, None, false, 10)
        .into_iter()
        .map(|g| (g.value, g.count))
        .collect();
    assert_eq!(
        desc,
        vec![(five.clone(), 1), (two.clone(), 2)],
        "unrated rows are not a group"
    );
    assert_eq!(
        index.groups(true, Some(&five), false, 10).len(),
        1,
        "past a value"
    );
    assert_eq!(index.groups(true, Some(&five), true, 10).len(), 2, "at a value");
    assert_eq!(
        index.ids(&five, &two),
        vec![
            (two.clone(), "a".to_string()),
            (two.clone(), "b".to_string()),
            (five, "c".to_string())
        ]
    );
    assert_eq!(index.group_ids(&two, Some("b"), true, 10), vec!["a".to_string()]);
    assert_eq!(index.group_ids(&two, None, false, 1), vec!["a".to_string()]);
}

#[test]
fn the_snapshot_index_sorts_annotations_whatever_order_the_snapshot_holds() {
    let rating_of = |i: i64| 10 - i / 3;
    let mut cache = AnnCache::default();
    for i in 0..30 {
        cache.songs.insert(
            format!("s{i:02}"),
            crate::services::user_data::rule_fns::AnnRow {
                rating: rating_of(i),
                ..Default::default()
            },
        );
    }
    let index = AnnIndex::of(
        &cache,
        ItemType::Song,
        crate::services::user_data::AnnColumn::Rating,
    );
    let value = crate::services::user_data::AnnValue::Int;
    let expected: Vec<(crate::services::user_data::AnnValue, String)> = (1..=10)
        .flat_map(|rating: i64| {
            (0..3).map(move |k| (value(rating), format!("s{:02}", 3 * (10 - rating) + k)))
        })
        .collect();
    assert_eq!(
        index.ids(&value(1), &value(10)),
        expected,
        "every item by value then id, whatever order the snapshot holds them in"
    );
    let asc: Vec<(_, u64)> = index
        .groups(false, None, false, 20)
        .into_iter()
        .map(|g| (g.value, g.count))
        .collect();
    assert_eq!(
        asc,
        (1..=10).map(|rating| (value(rating), 3)).collect::<Vec<_>>(),
        "one group per value, each whole"
    );
    assert_eq!(
        index.group_ids(&value(10), None, false, 10),
        vec!["s00".to_string(), "s01".to_string(), "s02".to_string()]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn big_tie_groups_walk_by_id_in_bounded_chunks() {
    let lib = TestLib::new().await;
    let title = |i: usize| format!("t{:03}", i % 37);
    let fives: Vec<String> = (0..2001).map(|i| format!("b{i:04}")).collect();
    let fours: Vec<String> = (0..2000).map(|i| format!("c{i:04}")).collect();
    let bare: Vec<String> = (0..5).map(|i| format!("u{i}")).collect();
    let mut songs = Vec::new();
    for (group, ids) in [&fives, &fours, &bare].into_iter().enumerate() {
        for (i, id) in ids.iter().enumerate() {
            songs.push(TestSong::new(id, &title(i + group)));
        }
    }
    let titles: std::collections::HashMap<String, String> = songs
        .iter()
        .map(|song| (song.id.clone(), song.title.clone()))
        .collect();
    lib.add_songs(songs).await;
    let mut rows: Vec<_> = fives.iter().map(|id| ann(id, 5, 0, false, None)).collect();
    rows.extend(fours.iter().map(|id| ann(id, 4, 0, false, None)));
    lib.annotate(OWNER, ItemType::Song, rows).await;

    let reversed = |ids: &[String]| ids.iter().rev().cloned().collect::<Vec<_>>();
    let mut desc = reversed(&fives);
    desc.extend(reversed(&fours));
    desc.extend(reversed(&bare));
    let read = flat(
        pages(
            &lib,
            &compile_sorted(ListKind::Song, &none(), "-rating", 1),
            500,
            usize::MAX,
        )
        .await,
    );
    assert_eq!(read, desc);

    let mut asc = bare.clone();
    asc.extend(fours.iter().cloned());
    asc.extend(fives.iter().cloned());
    let read = flat(
        pages(
            &lib,
            &compile_sorted(ListKind::Song, &none(), "rating", 1),
            500,
            usize::MAX,
        )
        .await,
    );
    assert_eq!(read, asc);

    let by_title = |ids: &[String]| {
        let mut sorted = ids.to_vec();
        sorted.sort_by(|a, b| titles[a].cmp(&titles[b]).then(b.cmp(a)));
        sorted
    };
    let mut keyed = by_title(&fives);
    keyed.extend(by_title(&fours));
    keyed.extend(by_title(&bare));
    let read = flat(
        pages(
            &lib,
            &compile_sorted(ListKind::Song, &none(), "-rating,title", 1),
            500,
            usize::MAX,
        )
        .await,
    );
    assert_eq!(read, keyed);

    let largest = LARGEST_CHUNK.load(Ordering::Relaxed);
    assert!(
        largest > 0 && largest <= ROUND_ROWS,
        "largest id list bound: {largest}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_page_can_come_back_empty_with_a_cursor() {
    let lib = TestLib::new().await;
    let mut songs: Vec<TestSong> = (0..21_000)
        .map(|i| TestSong::new(&format!("e{i:05}"), &format!("a{i:05}")))
        .collect();
    songs.push(TestSong::new("z", "zzz"));
    lib.add_songs(songs).await;
    let compiled = compile_sorted(
        ListKind::Song,
        &rules(json!({"rules": [{"field": "title", "op": "is", "value": "zzz"}]})),
        "title",
        1,
    );
    let first = read_page(lib.ctx(), OWNER, &compiled, None, 10, usize::MAX)
        .await
        .expect("page one");
    assert!(first.items.is_empty(), "20 rounds read no match");
    let next = first.next.expect("the walk is not done");
    let second = read_page(lib.ctx(), OWNER, &compiled, Some(&next), 10, usize::MAX)
        .await
        .expect("page two");
    assert_eq!(
        second.items.iter().map(|hit| hit.id.as_str()).collect::<Vec<_>>(),
        ["z"]
    );
    assert_eq!(second.next, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_cap_ends_the_list() {
    let lib = TestLib::new().await;
    lib.add_songs(
        (0..40)
            .map(|i| TestSong::new(&format!("k{i:02}"), &format!("k{i:02}")))
            .collect(),
    )
    .await;
    let compiled = compile_sorted(ListKind::Song, &none(), "title", 1);
    let read = pages(&lib, &compiled, 10, 25).await;
    assert_eq!(read.iter().map(Vec::len).collect::<Vec<_>>(), [10, 10, 5]);
    let expected: Vec<String> = (0..25).map(|i| format!("k{i:02}")).collect();
    assert_eq!(flat(read), expected);
    assert_eq!(lib.ids(&compiled, 25).await.len(), 25);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn random_order_holds_across_pages() {
    let lib = TestLib::new().await;
    lib.add_songs(
        (0..200)
            .map(|i| TestSong::new(&format!("x{i:03}"), "Same"))
            .collect(),
    )
    .await;
    let order = |seed: u32| {
        let mut keyed: Vec<(i64, String)> = (0..200i64)
            .map(|i| (shuffle_key(i + 1, seed), format!("x{i:03}")))
            .collect();
        keyed.sort();
        keyed.into_iter().map(|(_, id)| id).collect::<Vec<_>>()
    };
    let seven = compile_sorted(ListKind::Song, &none(), "random", 7);
    let first = read_page(lib.ctx(), OWNER, &seven, None, 30, usize::MAX)
        .await
        .expect("page one");
    let next = first.next.clone().expect("more pages");
    assert_eq!(seed_of(Some(&next)).expect("the cursor reads"), 7);
    assert_eq!(flat(pages(&lib, &seven, 30, usize::MAX).await), order(7));
    let eight = compile_sorted(ListKind::Song, &none(), "random", 8);
    assert_eq!(flat(pages(&lib, &eight, 30, usize::MAX).await), order(8));
    assert_ne!(order(7), order(8));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn octo_shuffle_answers_the_shuffle_key_and_refuses_seeds_outside_u32() {
    let lib = TestLib::new().await;
    let (seven, top) = lib
        .library
        .read(|conn| {
            let seven: i64 = conn.query_row("SELECT octo_shuffle(42, 7)", [], |row| row.get(0))?;
            let top: i64 = conn.query_row("SELECT octo_shuffle(42, 4294967295)", [], |row| row.get(0))?;
            Ok((seven, top))
        })
        .await
        .expect("in-range seeds read");
    assert_eq!(seven, shuffle_key(42, 7));
    assert_eq!(top, shuffle_key(42, u32::MAX));
    assert!(seven >= 0 && top >= 0);
    for seed in ["-1", "4294967296"] {
        let refused = lib
            .library
            .read(move |conn| {
                conn.query_row(&format!("SELECT octo_shuffle(42, {seed})"), [], |row| {
                    row.get::<_, i64>(0)
                })
            })
            .await
            .expect_err("a seed outside u32 is refused");
        assert!(
            refused
                .to_string()
                .contains(&format!("octo_shuffle has no seed {seed}")),
            "{refused}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn neighboring_seeds_shuffle_the_songs_independently() {
    let lib = TestLib::new().await;
    lib.add_songs(
        (0..200)
            .map(|i| TestSong::new(&format!("y{i:03}"), "Same"))
            .collect(),
    )
    .await;
    let seven = flat(
        pages(
            &lib,
            &compile_sorted(ListKind::Song, &none(), "random", 7),
            50,
            usize::MAX,
        )
        .await,
    );
    let eight = flat(
        pages(
            &lib,
            &compile_sorted(ListKind::Song, &none(), "random", 8),
            50,
            usize::MAX,
        )
        .await,
    );
    assert_eq!(seven.len(), 200);
    assert_eq!(eight.len(), 200);
    let place: std::collections::HashMap<&String, usize> =
        eight.iter().enumerate().map(|(at, id)| (id, at)).collect();
    // A seed that only shifts or rotates the order keeps most neighbors together.
    let kept = seven
        .windows(2)
        .filter(|pair| place[&pair[1]] == place[&pair[0]] + 1)
        .count();
    assert!(
        kept < 20,
        "{kept} of 199 neighbors kept their order from seed 7 to seed 8"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cursors_from_another_list_are_refused() {
    let lib = TestLib::new().await;
    lib.add_songs(
        (0..20)
            .map(|i| TestSong::new(&format!("v{i:02}"), &format!("v{i:02}")))
            .collect(),
    )
    .await;
    let titled = compile_sorted(ListKind::Song, &none(), "title", 1);
    let from_titles = read_page(lib.ctx(), OWNER, &titled, None, 5, usize::MAX)
        .await
        .expect("page one")
        .next
        .expect("more pages");
    let rated = compile_sorted(ListKind::Song, &none(), "-rating", 1);
    let reseeded = compile_sorted(ListKind::Song, &none(), "title", 2);
    for (compiled, cursor) in [
        (&rated, from_titles.as_str()),
        (&reseeded, from_titles.as_str()),
        (&titled, "not a cursor!"),
    ] {
        let refused = read_page(lib.ctx(), OWNER, compiled, Some(cursor), 5, usize::MAX).await;
        assert!(matches!(refused, Err(ListError::BadCursor)), "{cursor}");
    }
    assert!(matches!(
        seed_of(Some("not a cursor!")),
        Err(ListError::BadCursor)
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_indexed_sort_walks_its_index() {
    let lib = TestLib::new().await;
    let text = || vec![SortVal::Text("m".to_string())];
    let int = |value: i64| vec![SortVal::Int(value)];
    let real = || vec![SortVal::Real(10.0)];
    let cases: Vec<(ListKind, &str, &str, Vec<SortVal>)> = vec![
        (ListKind::Song, "title", "song_title_lower", text()),
        (ListKind::Song, "-title", "song_title_lower", text()),
        (ListKind::Song, "artist", "song_artist_lower", text()),
        (ListKind::Song, "albumartist", "song_albumartist_lower", text()),
        (ListKind::Song, "album", "song_album_lower", text()),
        (ListKind::Song, "year", "song_year", int(2000)),
        (ListKind::Song, "-added", "song_created", int(CREATED_MS)),
        (ListKind::Song, "duration", "song_duration", real()),
        (ListKind::Album, "album", "album_name_lower", text()),
        (ListKind::Album, "albumartist", "album_artist_lower", text()),
        (ListKind::Album, "-year", "album_year", int(2000)),
        (ListKind::Album, "added", "album_created", int(CREATED_MS)),
        (ListKind::Album, "duration", "album_duration", real()),
        (ListKind::Artist, "artist", "artist_name_lower", text()),
        (ListKind::Artist, "-added", "artist_created", int(CREATED_MS)),
    ];
    for (kind, sort, index, values) in cases {
        let compiled = compile_sorted(kind, &none(), sort, 1);
        let after: Position = (values, "m".to_string());
        let sql = paging::inner_sql(&compiled, &compiled.keys, None, Some(&after));
        let plan = lib
            .library
            .read(move |conn| {
                let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {}", sql.text))?;
                let rows = stmt
                    .query_map(params_from_iter(sql.params.iter()), |row| row.get::<_, String>(3))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows.join("\n"))
            })
            .await
            .expect("the plan reads");
        assert!(plan.contains(index), "{sort}: {plan}");
        assert!(!plan.contains("TEMP B-TREE"), "{sort}: {plan}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn counts_stop_at_their_budget() {
    let lib = TestLib::new().await;
    lib.add_songs(
        (0..95)
            .map(|i| TestSong {
                year: (i % 2) * 2000,
                ..TestSong::new(&format!("n{i:02}"), "Same")
            })
            .collect(),
    )
    .await;
    let every = compile_sorted(ListKind::Song, &none(), "title", 1);
    let odd = compile_sorted(
        ListKind::Song,
        &rules(json!({"rules": [{"field": "year", "op": "gt", "value": 0}]})),
        "title",
        1,
    );
    assert_eq!(
        lib_count(&lib, Arc::clone(&every), usize::MAX).await,
        Counted::Exact(95)
    );
    assert_eq!(lib_count(&lib, Arc::clone(&every), 0).await, Counted::AtLeast(10));
    assert_eq!(lib_count(&lib, Arc::clone(&every), 3).await, Counted::AtLeast(40));
    assert_eq!(
        lib_count(&lib, Arc::clone(&odd), usize::MAX).await,
        Counted::Exact(47)
    );
    assert_eq!(
        counts::count_exact(lib.ctx(), OWNER, &every)
            .await
            .expect("counts"),
        95
    );
    assert_eq!(COUNT_CHUNK, 5000);
}

/// Counts in chunks of 10, letting `allowed` more chunks run after the first.
async fn lib_count(lib: &TestLib, compiled: Arc<Compiled>, allowed: usize) -> Counted {
    lib.library
        .read(move |conn| {
            let _ann = AnnScope::set(Arc::new(AnnCache::default()));
            let _sets = SetScope::set(Arc::clone(&compiled.sets));
            let mut left = allowed;
            counts::count_in_chunks(conn, &compiled, 10, &mut || {
                let more = left > 0;
                left = left.saturating_sub(1);
                more
            })
        })
        .await
        .expect("counts")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_count_cache_moves_with_what_the_count_reads() {
    let lib = TestLib::new().await;
    lib.add_songs((0..10).map(|i| TestSong::new(&format!("w{i}"), "Same")).collect())
        .await;
    let cache = CountCache::new();
    let plain = compile_sorted(ListKind::Song, &none(), "title", 1);
    let ctx = lib.ctx();
    assert_eq!(
        cache.count(ctx, OWNER, &plain, 1, NOW_MS).await.expect("counts"),
        Counted::Exact(10)
    );
    lib.add_songs(
        (10..15)
            .map(|i| TestSong::new(&format!("w{i}"), "Same"))
            .collect(),
    )
    .await;
    assert_eq!(
        cache.count(ctx, OWNER, &plain, 1, NOW_MS).await.expect("counts"),
        Counted::Exact(10),
        "the kept count stands while the library commits do"
    );
    assert_eq!(
        cache.count(ctx, OWNER, &plain, 2, NOW_MS).await.expect("counts"),
        Counted::Exact(15)
    );
    assert_eq!(cache.len(), 2);

    let listed_rules =
        |id: &str| rules(json!({"rules": [{"field": "playlist", "op": "inplaylist", "value": id}]}));
    let playlist = lib
        .user_data
        .create_manual_playlist(OWNER, "P", "", false, vec!["w1".to_string(), "w2".to_string()])
        .await
        .expect("playlist");
    let listed_rules = listed_rules(&playlist.id);
    let bindings = paging::bind_playlists(ctx, OWNER, &listed_rules, None, None, NOW_MS)
        .await
        .expect("binds");
    let listed =
        compile_for(ListKind::Song, &listed_rules, &SqlScope::saved(), &bindings, 1).expect("compiles");
    let rated = compile_for(
        ListKind::Song,
        &rules(json!({"rules": [{"field": "rating", "op": "gt", "value": 0}]})),
        &SqlScope::saved(),
        &PlaylistBindings::default(),
        1,
    )
    .expect("compiles");
    assert_eq!(
        cache.count(ctx, OWNER, &listed, 2, NOW_MS).await.expect("counts"),
        Counted::Exact(2)
    );

    let keys = |cache: &CountCache| {
        let version = Some(ctx.user_data.annotation_version(OWNER));
        (
            cache.key(ctx, &plain, version, 2, NOW_MS),
            cache.key(ctx, &listed, version, 2, NOW_MS),
            cache.key(ctx, &rated, version, 2, NOW_MS),
        )
    };
    let before = keys(&cache);
    lib.user_data
        .create_manual_playlist(OWNER, "Q", "", false, Vec::new())
        .await
        .expect("another playlist");
    let after_playlist = keys(&cache);
    assert_eq!(
        before.0, after_playlist.0,
        "a list with no playlist rule keeps its key"
    );
    assert_ne!(
        before.1, after_playlist.1,
        "a playlist change moves a playlist rule's key"
    );
    assert_eq!(before.2, after_playlist.2);
    lib.annotate(OWNER, ItemType::Song, vec![ann("w3", 4, 0, false, None)])
        .await;
    let after_rating = keys(&cache);
    assert_eq!(
        after_playlist.0, after_rating.0,
        "a list that reads no annotations keeps its key"
    );
    assert_ne!(
        after_playlist.2, after_rating.2,
        "a rating moves a rating rule's key"
    );
    assert_ne!(
        cache.key(ctx, &plain, None, 2, NOW_MS),
        cache.key(ctx, &plain, None, 2, NOW_MS + DAY_MS),
        "the day is part of the key"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "scale run: cargo test --release services::manage -- --ignored"]
async fn two_hundred_thousand_songs_page_through_their_indexes() {
    let lib = TestLib::new().await;
    for block in 0..20 {
        let songs = (block * 10_000..(block + 1) * 10_000)
            .map(|i| TestSong::new(&format!("g{i:06}"), &format!("t{:06}", (i * 7919) % 200_000)))
            .collect();
        lib.add_songs(songs).await;
    }
    let rows: Vec<_> = (0..100_000)
        .map(|i| ann(&format!("g{:06}", i * 2), i % 5 + 1, 0, false, None))
        .collect();
    lib.annotate(OWNER, ItemType::Song, rows).await;
    for sort in ["title", "-rating", "-rating,title", "rating"] {
        let compiled = compile_sorted(ListKind::Song, &none(), sort, 1);
        let mut served = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..3 {
            let page = read_page(lib.ctx(), OWNER, &compiled, cursor.as_deref(), 500, usize::MAX)
                .await
                .expect("the page reads");
            assert_eq!(page.items.len(), 500, "{sort}");
            served.extend(page.items.into_iter().map(|hit| hit.id));
            cursor = page.next;
        }
        assert_unique(&served);
    }
    let every = compile_sorted(ListKind::Song, &none(), "title", 1);
    assert_eq!(
        counts::count_exact(lib.ctx(), OWNER, &every)
            .await
            .expect("counts"),
        200_000
    );
}
