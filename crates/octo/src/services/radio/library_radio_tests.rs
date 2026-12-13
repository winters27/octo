use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use chrono::{TimeDelta, TimeZone, Utc};
use octo_core::last_fm::last_fm_radio_recommendation_service::RadioRandom;
use octo_core::settings::{AppSettings, RadioSourceSettings, SubsonicSettings};
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use super::*;
use crate::services::radio::open_music_graph_store::OpenMusicGraphStore;
use crate::services::radio::open_music_graph_store::test_support::{
    TestArtistSpec, TestRecordingSpec, TestTagSpec, build_test_octograph_v1,
};

struct Steps(u64);

impl RadioRandom for Steps {
    fn next_double(&mut self) -> f64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
}

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 1, 12, 0, 0).unwrap()
}

fn artist<'a>(name: &'a str, similar: &'a [(&'a str, u16)]) -> TestArtistSpec<'a> {
    TestArtistSpec {
        name,
        mbid: None,
        era_year: 2018,
        users: 100,
        similar,
    }
}

fn recording<'a>(
    artist: &'a str,
    title: &'a str,
    similar: &'a [(&'a str, &'a str, u16)],
) -> TestRecordingSpec<'a> {
    TestRecordingSpec {
        artist,
        title,
        release: "Album",
        mbid: None,
        users: 50,
        similar,
    }
}

/// Seed links to Near (song and artist links) and, weakly, to Far; Near links to Far; nothing
/// links Elsewhere.
fn store(dir: &std::path::Path) -> Arc<OpenMusicGraphStore> {
    let artists = [
        artist("Seed", &[("Near", 60000), ("Far", 9000)]),
        artist("Near", &[("Seed", 60000), ("Far", 50000)]),
        artist("Far", &[("Near", 50000)]),
        artist("Elsewhere", &[]),
    ];
    let recordings = [
        recording("Seed", "Seed Song", &[("Near", "Near Song", 62000)]),
        recording(
            "Near",
            "Near Song",
            &[("Seed", "Seed Song", 62000), ("Far", "Far Song", 40000)],
        ),
        recording("Far", "Far Song", &[("Near", "Near Song", 40000)]),
        recording("Elsewhere", "Elsewhere Song", &[]),
    ];
    let tags = [
        TestTagSpec {
            name: "Emo Rap",
            artists: &["Seed", "Near", "Far"],
            total_masters: 30,
        },
        TestTagSpec {
            name: "Polka",
            artists: &["Elsewhere"],
            total_masters: 30,
        },
    ];
    let bytes = build_test_octograph_v1(1_796_000_000, &artists, &recordings, &tags);
    let store = Arc::new(OpenMusicGraphStore::new(dir));
    store
        .install_snapshot_bytes(&bytes)
        .expect("the test graph mounts");
    store
}

fn settings() -> Arc<SettingsStore> {
    Arc::new(SettingsStore::for_tests(AppSettings::default()))
}

fn radio_over(store: Arc<OpenMusicGraphStore>) -> LibraryRadio {
    LibraryRadio::new(store, settings())
}

fn row(id: &str, artist: &str, title: &str, album: &str) -> IndexRow {
    IndexRow {
        id: id.to_string(),
        title: title.to_string(),
        artist: artist.to_string(),
        album: album.to_string(),
        duration: Some(200),
        ..Default::default()
    }
}

fn library(seed_songs: usize, per_artist: usize) -> Vec<IndexRow> {
    let mut rows = vec![row("seed", "Seed", "Seed Song", "Seed Album")];
    for i in 0..seed_songs {
        rows.push(row(
            &format!("seed-{i}"),
            "Seed",
            &format!("Seed Other {i}"),
            &format!("Seed Album {}", i % 4),
        ));
    }
    rows.push(row("near", "Near", "Near Song", "Near Album"));
    rows.push(row("far", "Far", "Far Song", "Far Album"));
    rows.push(row("elsewhere", "Elsewhere", "Elsewhere Song", "Elsewhere Album"));
    for (name, prefix) in [("Near", "near"), ("Far", "far"), ("Elsewhere", "elsewhere")] {
        for i in 0..per_artist {
            rows.push(row(
                &format!("{prefix}-{i}"),
                name,
                &format!("{name} Other {i}"),
                &format!("{name} Album {}", i % 5),
            ));
        }
    }
    rows
}

fn unknown_rows(count: usize) -> Vec<IndexRow> {
    (0..count)
        .map(|i| row(&format!("s{i}"), "Unknown", &format!("Song {i}"), "Album"))
        .collect()
}

fn index_with(rows: Vec<IndexRow>, plays: &[Play], graph: &GraphView, version: u64) -> LibraryIndex {
    let links = Arc::new(graph.links().expect("the links load"));
    LibraryIndex::build(rows, false, plays, graph, links, version, now())
}

fn index_of(rows: Vec<IndexRow>, graph: &GraphView) -> LibraryIndex {
    index_with(rows, &[], graph, 0)
}

fn ask<'a>(
    seed_song: Option<&'a str>,
    seed_artist: &'a str,
    count: usize,
    exclude: &'a HashSet<String>,
) -> LibraryAsk<'a> {
    LibraryAsk {
        seed_song,
        seed_title: "",
        seed_recording_mbid: None,
        seed_artist,
        count,
        most_per_artist: 0,
        explicit: ExplicitFilter::All,
        exclude,
        now: now(),
    }
}

fn radio_of(
    index: &LibraryIndex,
    graph: &GraphView,
    seed_song: Option<&str>,
    seed_artist: &str,
    count: usize,
) -> Vec<LibraryPick> {
    let exclude = HashSet::new();
    index.radio(
        Some(graph),
        &ask(seed_song, seed_artist, count, &exclude),
        &mut Steps(7),
    )
}

fn sitting(ids: &[&str], start: DateTime<Utc>) -> Vec<Play> {
    ids.iter()
        .enumerate()
        .map(|(at, id)| (id.to_string(), start + TimeDelta::minutes(4 * at as i64)))
        .collect()
}

#[test]
fn song_radio_keeps_to_the_library_songs_the_graph_links_to_the_seed() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let graph = store.view().unwrap();
    let index = index_of(library(3, 3), &graph);
    let picks = radio_of(&index, &graph, Some("seed"), "Seed", 25);
    let ids: Vec<&str> = picks.iter().map(|pick| pick.id.as_str()).collect();
    assert!(ids.contains(&"near"), "{ids:?}");
    assert_eq!(
        picks.iter().find(|pick| pick.id == "near").unwrap().why,
        PickWhy::SongLink
    );
    assert!(ids.iter().any(|id| id.starts_with("far")), "{ids:?}");
    assert!(
        !ids.iter().any(|id| id.starts_with("elsewhere")),
        "nothing links Elsewhere: {ids:?}"
    );
    assert!(!ids.contains(&"seed"));
}

/// The artist and title of every pick, as the rows name them.
fn named(picks: &[LibraryPick], rows: &[IndexRow]) -> Vec<(String, String)> {
    picks
        .iter()
        .map(|pick| {
            let row = rows.iter().find(|row| row.id == pick.id).expect("a library song");
            (row.artist.clone(), row.title.clone())
        })
        .collect()
}

// A library often holds a song twice, on its album and on a collection: the radio plays one copy
// of each song, and never the seed's other copy.
#[test]
fn a_song_held_twice_plays_once_and_the_seeds_other_copy_never() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let graph = store.view().unwrap();
    let marks = [" - 2011 Remaster", " (feat. Guest)", " (Album Version)"];
    let rows: Vec<IndexRow> = library(6, 6)
        .into_iter()
        .zip(marks.iter().cycle())
        .flat_map(|(song, mark)| {
            let copy = row(
                &format!("{}-again", song.id),
                &song.artist,
                &format!("{}{mark}", song.title),
                "The Hits",
            );
            [song, copy]
        })
        .collect();
    let index = index_of(rows.clone(), &graph);
    let exclude = HashSet::new();
    for (seed_song, seed_title) in [
        (Some("seed"), "Seed Song"),
        (Some("seed-again"), "Seed Song"),
        (None, "Seed Song"),
    ] {
        for turn in 0..30 {
            let ask = LibraryAsk {
                seed_title,
                ..ask(seed_song, "Seed", 25, &exclude)
            };
            let picks = index.radio(Some(&graph), &ask, &mut Steps(turn));
            assert!(picks.len() >= 5, "{picks:?}");
            let names: Vec<(String, String)> = named(&picks, &rows)
                .into_iter()
                .map(|(artist, title)| {
                    (
                        artist,
                        marks.iter().fold(title, |title, mark| title.replace(mark, "")),
                    )
                })
                .collect();
            let once: HashSet<&(String, String)> = names.iter().collect();
            assert_eq!(once.len(), names.len(), "{seed_song:?} {turn}: {names:?}");
            assert!(
                !names.iter().any(|(_, title)| title == "Seed Song"),
                "{seed_song:?} {turn}: {names:?}"
            );
        }
    }
}

// A live take is its own song, and rows with no title are no copies of one another.
#[test]
fn another_take_or_a_song_with_no_title_is_no_copy() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let graph = store.view().unwrap();
    let rows = vec![
        row("seed", "Seed", "Seed Song", "Seed Album"),
        row("near", "Near", "Near Song", "Near Album"),
        row("near-live", "Near", "Near Song (Live)", "Near Live"),
        row(
            "near-live-2",
            "Near",
            "Near Song (Live) [2011 Remaster]",
            "Near Live 2",
        ),
        row("far", "Far", "", "Far Album"),
        row("far-2", "Far", "", "Far Album"),
    ];
    let index = index_of(rows, &graph);
    let picks = radio_of(&index, &graph, Some("seed"), "Seed", 25);
    let mut ids: Vec<&str> = picks.iter().map(|pick| pick.id.trim_end_matches("-2")).collect();
    ids.sort_unstable();
    assert_eq!(ids, ["far", "far", "near", "near-live"]);
}

#[test]
fn a_songs_name_is_its_title_key_with_the_signs_of_one_recording_left_out() {
    for title in [
        "Near Song",
        "Don't Stop Me Now!",
        "R&B",
        "Me + You",
        "1+1",
        "under_score  and   spaces",
        "A-Punk",
        "S.O.B.",
        "Trip-Hop / Electronic",
        "!!!",
        "& + &",
        "Déjà Vu",
        "It\u{2019}s Over",
        "夜に駆ける",
        "Song (Live)",
        "",
    ] {
        assert_eq!(song_name(title), SongIdentity::key(title), "{title}");
    }
    for copy in [
        "Near Song (feat. Guest)",
        "Near Song - 2011 Remaster",
        "Near Song (Album Version)",
        "Near Song (feat. Guest) [Remastered]",
    ] {
        assert_eq!(song_name(copy), "nearsong", "{copy}");
    }
    assert_eq!(
        song_name("Near Song (Live) [2011 Remaster]"),
        song_name("Near Song (Live)")
    );
}

// With a marker in a title it is read into its parts, which tell apart what the plain title would.
#[test]
fn a_songs_name_keeps_remixes_takes_and_movements_apart() {
    for (one, other) in [
        ("Bad Romance (Chew Fu Remix)", "Bad Romance (Skrillex Remix)"),
        ("Sonata No. 14 (Adagio)", "Sonata No. 14 (Presto)"),
        ("1. Allegro", "3. Allegro"),
        ("I. Allegro", "III. Allegro"),
        ("Interlude (Alpha)", "Interlude (Beta)"),
        ("Song (Alternate Take)", "Song"),
        ("Song (Live)", "Song"),
        ("Song (Acoustic)", "Song"),
    ] {
        let remastered = |title: &str| format!("{title} [2011 Remaster]");
        assert_ne!(song_name(one), song_name(other));
        assert_ne!(
            song_name(&remastered(one)),
            song_name(&remastered(other)),
            "{one} / {other}"
        );
        for title in [one, other] {
            assert_eq!(song_name(title), song_name(&remastered(title)), "{title}");
        }
    }
}

#[test]
fn a_radio_reads_no_file_when_its_seed_is_in_the_index() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let graph = store.view().unwrap();
    let index = index_of(library(5, 5), &graph);
    let exclude = HashSet::new();
    for seed_song in [Some("seed"), None] {
        let reads = graph.reads();
        let with_graph = index.radio(Some(&graph), &ask(seed_song, "Seed", 25, &exclude), &mut Steps(3));
        assert_eq!(graph.reads(), reads, "no read of the graph file: {seed_song:?}");
        let without = index.radio(None, &ask(seed_song, "Seed", 25, &exclude), &mut Steps(3));
        assert!(!with_graph.is_empty());
        assert_eq!(with_graph, without, "{seed_song:?}");
    }
}

#[test]
fn a_seed_newer_than_the_index_is_found_by_its_name() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let graph = store.view().unwrap();
    let mut rows = library(0, 3);
    rows.retain(|row| row.id != "seed");
    let index = index_of(rows, &graph);
    let exclude = HashSet::new();
    let asked = LibraryAsk {
        seed_title: "Seed Song",
        ..ask(Some("seed"), "Seed", 25, &exclude)
    };
    let picks = index.radio(Some(&graph), &asked, &mut Steps(7));
    assert_eq!(
        picks.iter().find(|pick| pick.id == "near").map(|pick| pick.why),
        Some(PickWhy::SongLink),
        "{picks:?}"
    );
}

#[test]
fn an_outside_song_seed_is_found_by_its_name_and_keeps_the_song_radios_rhythm() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let graph = store.view().unwrap();
    let mut rows = library(10, 6);
    rows.retain(|row| row.id != "seed");
    let index = index_of(rows, &graph);
    let exclude = HashSet::new();
    let asked = LibraryAsk {
        seed_title: "Seed Song",
        most_per_artist: 10,
        ..ask(None, "Seed", 14, &exclude)
    };
    let picks = index.radio(Some(&graph), &asked, &mut Steps(7));
    assert!(
        picks.iter().any(|pick| pick.why == PickWhy::SongLink),
        "the seed's own song links: {picks:?}"
    );
    let seed_slots: Vec<usize> = picks
        .iter()
        .enumerate()
        .filter(|(_, pick)| pick.why == PickWhy::SeedArtist)
        .map(|(slot, _)| slot + 1)
        .collect();
    assert_eq!(
        seed_slots,
        [SONG_RADIO_SEED_EVERY, 2 * SONG_RADIO_SEED_EVERY],
        "{picks:?}"
    );
}

#[test]
fn the_seed_artist_is_peppered_in_and_never_back_to_back() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let graph = store.view().unwrap();
    let index = index_of(library(40, 40), &graph);
    for (seed_song, every) in [
        (Some("seed"), SONG_RADIO_SEED_EVERY),
        (None, ARTIST_RADIO_SEED_EVERY),
    ] {
        let picks = radio_of(&index, &graph, seed_song, "Seed", 25);
        let seed_slots: Vec<usize> = picks
            .iter()
            .enumerate()
            .filter(|(_, pick)| pick.why == PickWhy::SeedArtist)
            .map(|(slot, _)| slot + 1)
            .collect();
        assert!(!seed_slots.is_empty(), "{seed_song:?}");
        assert!(
            seed_slots.iter().all(|slot| slot % every == 0),
            "{seed_song:?}: {seed_slots:?}"
        );
        let artists: Vec<&str> = picks
            .iter()
            .map(|pick| pick.id.split('-').next().unwrap_or(""))
            .collect();
        assert!(
            artists.windows(2).all(|pair| pair[0] != pair[1]),
            "{seed_song:?}: {artists:?}"
        );
    }
}

#[test]
fn the_seed_artists_song_is_drawn_from_their_best_few_not_always_the_top_one() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let graph = store.view().unwrap();
    let index = index_of(library(40, 40), &graph);
    let exclude = HashSet::new();
    let firsts: HashSet<String> = (0..20)
        .filter_map(|draw| {
            index
                .radio(Some(&graph), &ask(None, "Seed", 10, &exclude), &mut Steps(draw))
                .into_iter()
                .find(|pick| pick.why == PickWhy::SeedArtist)
                .map(|pick| pick.id)
        })
        .collect();
    assert!(firsts.len() > 1, "{firsts:?}");
    assert!(firsts.len() <= SEED_ARTIST_CHOICES, "{firsts:?}");
}

#[test]
fn no_other_artist_takes_more_than_its_share() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let graph = store.view().unwrap();
    let index = index_of(library(0, 40), &graph);
    let picks = radio_of(&index, &graph, Some("seed"), "Seed", 25);
    for prefix in ["near", "far"] {
        let count = picks.iter().filter(|pick| pick.id.starts_with(prefix)).count();
        assert!(count <= 3, "{prefix}: {count} of 25");
    }
}

#[test]
fn a_library_without_the_scene_gets_a_short_radio_not_filler() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let graph = store.view().unwrap();
    let rows = vec![
        row("seed", "Seed", "Seed Song", "Seed Album"),
        row("elsewhere", "Elsewhere", "Elsewhere Song", "Elsewhere Album"),
        row("elsewhere-1", "Elsewhere", "Elsewhere Other", "Elsewhere Album"),
    ];
    let index = index_of(rows, &graph);
    assert!(radio_of(&index, &graph, Some("seed"), "Seed", 25).is_empty());
}

#[test]
fn songs_heard_lately_still_play_when_nothing_else_links() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let graph = store.view().unwrap();
    let rows: Vec<IndexRow> = library(0, 3)
        .into_iter()
        .map(|row| IndexRow {
            last_played: Some(now() - TimeDelta::days(1)),
            ..row
        })
        .collect();
    let index = index_of(rows, &graph);
    let picks = radio_of(&index, &graph, Some("seed"), "Seed", 25);
    assert!(picks.iter().any(|pick| pick.id == "near"), "{picks:?}");
}

#[test]
fn one_star_songs_never_play_and_only_a_disliked_artist_waits() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let graph = store.view().unwrap();
    let disliked = |ones: usize| {
        let mut rows = library(0, 20);
        for i in 0..ones {
            rows.push(IndexRow {
                rating: 1,
                ..row(
                    &format!("near-banned-{i}"),
                    "Near",
                    &format!("Near Banned {i}"),
                    "Near Album",
                )
            });
        }
        let index = index_of(rows, &graph);
        let picks = radio_of(&index, &graph, Some("seed"), "Seed", 25);
        assert!(!picks.is_empty());
        assert!(picks.iter().all(|pick| !pick.id.starts_with("near-banned")));
        let near = index.artist_keys["near"];
        index.disliked.contains(&near)
    };
    assert!(!disliked(1), "one one-star of 22 songs is a song, not the artist");
    assert!(disliked(DISLIKED_AT as usize));
}

#[test]
fn a_clean_only_listener_never_gets_an_explicit_song() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let graph = store.view().unwrap();
    let mut rows = library(0, 3);
    for row in rows.iter_mut().filter(|row| row.id == "near") {
        row.explicit = Some(EXPLICIT);
    }
    let index = index_of(rows, &graph);
    let exclude = HashSet::new();
    let picks = |explicit| {
        let asked = LibraryAsk {
            explicit,
            ..ask(Some("seed"), "Seed", 25, &exclude)
        };
        index.radio(Some(&graph), &asked, &mut Steps(7))
    };
    assert!(picks(ExplicitFilter::All).iter().any(|pick| pick.id == "near"));
    let clean = picks(ExplicitFilter::CleanOnly);
    assert!(!clean.is_empty());
    assert!(clean.iter().all(|pick| pick.id != "near"), "{clean:?}");
}

#[test]
fn songs_played_together_join_the_radio() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let graph = store.view().unwrap();
    let mut plays = sitting(&["seed", "elsewhere"], now() - TimeDelta::days(20));
    plays.extend(sitting(&["seed", "elsewhere"], now() - TimeDelta::days(30)));
    plays.reverse();
    let index = index_with(library(0, 2), &plays, &graph, 0);
    let picks = radio_of(&index, &graph, Some("seed"), "Seed", 25);
    let together = picks
        .iter()
        .find(|pick| pick.id == "elsewhere")
        .expect("played with the seed twice");
    assert_eq!(together.why, PickWhy::PlayedTogether);
    assert!(!together.why.is_graph_link());

    let once = sitting(&["seed", "elsewhere"], now() - TimeDelta::days(20));
    let index = index_with(library(0, 2), &once, &graph, 0);
    let picks = radio_of(&index, &graph, Some("seed"), "Seed", 25);
    assert!(picks.iter().all(|pick| pick.id != "elsewhere"), "once is chance");
}

#[test]
fn played_together_reads_the_newest_plays_and_keeps_at_most_its_cap_per_song() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let graph = store.view().unwrap();
    let rows: Vec<IndexRow> = (0..60)
        .map(|i| row(&format!("s{i}"), "Elsewhere", &format!("Song {i}"), "Album"))
        .collect();
    let ids: Vec<String> = (0..60).map(|i| format!("s{i}")).collect();
    let mut plays: Vec<Play> = Vec::new();
    let mut shuffle = Steps(11);
    for round in 0..MAX_PLAYS_READ {
        let song = (shuffle.next_double() * 50.0) as usize;
        plays.push((ids[song].clone(), now() - TimeDelta::minutes(round as i64)));
    }
    let old = now() - TimeDelta::days(60);
    for round in 0..500 {
        plays.push(("s0".to_string(), old - TimeDelta::minutes(2 * round)));
        plays.push(("s59".to_string(), old - TimeDelta::minutes(2 * round + 1)));
    }
    let index = index_with(rows, &plays, &graph, 0);
    let (songs, links) = index.together_size();
    assert!(songs <= 60);
    assert!(links <= songs * TOGETHER_PER_SONG);
    let s0 = index.together.get(&0).expect("s0 has neighbors");
    assert_eq!(s0.len(), TOGETHER_PER_SONG, "s0 sat beside more than the cap");
    assert!(
        s0.iter().all(|(other, _)| *other != 59),
        "plays past the newest {MAX_PLAYS_READ} are not read"
    );
}

/// 200,010 songs by 50,003 artists on 16,668 albums, each with a 22-character id.
fn capped_library() -> Vec<IndexRow> {
    (0..MAX_INDEXED_SONGS + 10)
        .map(|i| IndexRow {
            plays: (i % 7) as u32,
            ..row(
                &format!("{i:022}"),
                &format!("Artist {}", i / 4),
                &format!("Song {i}"),
                &format!("Album {}", i / 12),
            )
        })
        .collect()
}

#[test]
fn an_index_at_its_song_cap_stays_under_its_byte_ceiling() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let graph = store.view().unwrap();
    let index = index_of(capped_library(), &graph);
    assert_eq!(index.len(), MAX_INDEXED_SONGS);
    assert!(index.truncated(), "the rows past the cap are a bigger library");
    let bytes = index.heap_bytes();
    assert!(bytes <= MAX_INDEX_BYTES, "{bytes}");
    assert!(
        bytes >= MAX_INDEXED_SONGS * (size_of::<IndexedSong>() + 32 + 12),
        "every song, its id and its place by id count: {bytes}"
    );
    println!("CAPPED|bytes={bytes}|mb={:.1}", mb(bytes));
}

// A library of songs left out (one star) and artists with five songs each: the song list was made
// for every row, and each artist's list grew past what it holds.
#[test]
fn an_index_keeps_no_room_past_what_it_holds() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let graph = store.view().unwrap();
    let rows: Vec<IndexRow> = (0..700)
        .map(|i| IndexRow {
            rating: u8::from(i >= 500),
            ..row(
                &format!("s{i}"),
                &format!("Artist {}", i / 5),
                &format!("Song {i}"),
                "Album",
            )
        })
        .collect();
    let index = index_of(rows, &graph);
    assert_eq!(index.len(), 500);
    assert_eq!(index.songs.capacity(), 500, "the song list");
    assert_eq!(index.by_artist.len(), 100);
    assert!(
        index.by_artist.values().all(|list| list.capacity() == 5),
        "each artist's list"
    );
    let held = index.heap_bytes();
    let mut roomy = index;
    roomy
        .by_artist
        .values_mut()
        .for_each(|list| list.reserve_exact(3));
    roomy.trim();
    assert_eq!(roomy.heap_bytes(), held, "trimming gives the room back");
}

#[test]
fn an_index_holds_at_most_its_cap_and_the_kept_ones_their_byte_budget() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let graph = store.view().unwrap();
    let big = Arc::new(index_of(unknown_rows(2_000), &graph));
    let small = Arc::new(index_of(library(1, 1), &graph));
    let budget = 2 * big.heap_bytes() + small.heap_bytes() / 2;

    let radio = radio_over(store.clone()).with_byte_budget(budget);
    for (minute, who) in ["a", "b", "c"].iter().enumerate() {
        assert!(radio.install(
            who,
            big.clone(),
            now() + TimeDelta::minutes(minute as i64),
            Builder::Radio
        ));
    }
    assert_eq!(radio.len(), 2);
    assert!(radio.bytes_held() <= budget);
    assert!(
        radio.index("a", now()).is_none(),
        "the least recently used goes first"
    );

    let later = now() + TimeDelta::minutes(10);
    assert!(
        !radio.install("f", big.clone(), later, Builder::Mix),
        "a mix refresh drops no one's index"
    );
    assert!(radio.index("f", later).is_none());
    assert!(
        radio.install("c", small.clone(), later, Builder::Mix),
        "but replaces its own"
    );
    assert_eq!(radio.index("c", later).unwrap().len(), 8);
    assert!(
        radio.install("f", small.clone(), later, Builder::Mix),
        "and fills free room"
    );
    assert!(
        !radio.install("c", big, later, Builder::Mix),
        "a mix refresh that grows its own past the budget keeps the old one"
    );
    assert_eq!(radio.index("c", later).unwrap().len(), 8);
    assert!(radio.index("b", later).is_some() && radio.index("f", later).is_some());
    assert!(radio.bytes_held() <= budget);
}

#[test]
fn every_small_library_is_kept_up_to_the_count_cap() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let graph = store.view().unwrap();
    let small = Arc::new(index_of(unknown_rows(1_000), &graph));
    let radio = radio_over(store.clone());
    for listener in 0..10 {
        radio.install(&format!("l{listener}"), small.clone(), now(), Builder::Radio);
    }
    assert_eq!(radio.len(), 10, "ten listeners with 1,000 songs each all stay");
    for listener in 10..MAX_INDEXES + 8 {
        radio.install(&format!("l{listener}"), small.clone(), now(), Builder::Radio);
    }
    assert_eq!(radio.len(), MAX_INDEXES);
}

#[test]
fn an_index_unused_for_a_day_goes_on_any_read() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let graph = store.view().unwrap();
    let radio = radio_over(store.clone());
    let later = now() + INDEX_IDLE + TimeDelta::hours(1);
    radio.install(
        "a",
        Arc::new(index_of(library(1, 1), &graph)),
        now(),
        Builder::Radio,
    );
    assert!(radio.index("b", later).is_none());
    assert_eq!(radio.len(), 0, "a read drops it");
    radio.install(
        "a",
        Arc::new(index_of(library(1, 1), &graph)),
        now(),
        Builder::Radio,
    );
    assert!(radio.stale("b", later));
    assert_eq!(radio.len(), 0, "a stale check drops it");
}

#[test]
fn the_graphs_links_are_held_once_for_every_listener_and_let_go_with_the_last_index() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let graph = store.view().unwrap();
    let links = graph.links().expect("the links load");
    assert!(links.recording_links(0).count() > 0);
    assert_eq!(links.recording_links(u32::MAX).count(), 0);
    assert_eq!(links.artist_links(u32::MAX).count(), 0);
    assert!(links.bytes() > 0);

    let radio = radio_over(store.clone());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (ann, bob) = rt.block_on(async {
        (
            mix_index(&radio, "ann", library(1, 1)).await.expect("built"),
            mix_index(&radio, "bob", library(2, 2)).await.expect("built"),
        )
    });
    assert!(Arc::ptr_eq(&ann.links, &bob.links), "one copy for both");
    drop((ann, bob));
    assert!(radio.links.lock().upgrade().is_some());
    radio.index("nobody", Utc::now() + INDEX_IDLE + TimeDelta::hours(1));
    assert!(radio.is_empty());
    assert!(
        radio.links.lock().upgrade().is_none(),
        "freed with the last index"
    );
}

async fn mix_index(radio: &LibraryRadio, listener: &str, rows: Vec<IndexRow>) -> Option<Arc<LibraryIndex>> {
    radio
        .index_rows(listener, rows, 0, &CancellationToken::new(), MIX_SLOT_WAIT)
        .await
}

#[tokio::test]
async fn a_mix_refresh_waits_for_a_running_build_instead_of_giving_up() {
    let dir = tempfile::tempdir().unwrap();
    let radio = radio_over(store(dir.path()));
    let slot = radio.begin_build().expect("the slot is free");
    assert!(radio.begin_build().is_none(), "one build at a time for everyone");
    let waiting = mix_index(&radio, "ann", library(1, 1));
    tokio::pin!(waiting);
    assert!(futures::poll!(&mut waiting).is_pending());
    drop(slot);
    let index = waiting.await.expect("built once the slot is free");
    assert_eq!(index.len(), 8);
    assert!(radio.index("ann", Utc::now()).is_some());
    assert!(radio.begin_build().is_some(), "the slot is freed after the build");
}

#[tokio::test(start_paused = true)]
async fn a_first_radio_waits_for_the_index_being_built_and_no_longer_than_its_wait() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let graph = store.view().unwrap();
    let radio = Arc::new(radio_over(store.clone()).with_first_build_wait(Duration::from_secs(60)));
    let index = Arc::new(index_of(library(1, 1), &graph));
    let slot = radio.begin_build().expect("the slot is free");
    let building = {
        let radio = radio.clone();
        tokio::spawn(async move {
            tokio::task::yield_now().await;
            radio.install("ann", index, Utc::now(), Builder::Radio);
            drop(slot);
        })
    };
    let found = radio.index_soon("ann").await.expect("built while it waited");
    assert_eq!(found.len(), 8);
    building.await.unwrap();

    let _never_done = radio.begin_build().expect("the wait took no slot");
    let none = tokio::time::timeout(Duration::from_secs(3600), radio.index_soon("bob"))
        .await
        .expect("bob's radio stops waiting on its own");
    assert!(none.is_none(), "the blend answers bob");
}

#[tokio::test]
async fn a_mix_index_keeps_the_library_version_read_before_its_walk() {
    let dir = tempfile::tempdir().unwrap();
    let radio = radio_over(store(dir.path()));
    radio.follow_library(Arc::new(|| 9));
    let index = radio
        .index_rows("ann", library(1, 1), 5, &CancellationToken::new(), MIX_SLOT_WAIT)
        .await
        .expect("built");
    assert_eq!(index.library_version, 5);
    assert!(
        radio.stale("ann", Utc::now() + INDEX_MIN_AGE + TimeDelta::minutes(1)),
        "a scan during the walk marks it stale"
    );
}

#[tokio::test]
async fn a_mix_refresh_stops_waiting_for_the_slot_when_cancelled_or_out_of_time() {
    let dir = tempfile::tempdir().unwrap();
    let radio = radio_over(store(dir.path()));
    let _slot = radio.begin_build().expect("the slot is free");
    let cancel = CancellationToken::new();
    let waiting = radio.index_rows("ann", library(1, 1), 0, &cancel, MIX_SLOT_WAIT);
    tokio::pin!(waiting);
    assert!(futures::poll!(&mut waiting).is_pending());
    cancel.cancel();
    assert!(
        matches!(futures::poll!(&mut waiting), std::task::Poll::Ready(None)),
        "the refresh was cancelled"
    );
    let out_of_time = radio
        .index_rows("ann", library(1, 1), 0, &CancellationToken::new(), Duration::ZERO)
        .await;
    assert!(out_of_time.is_none(), "no wait left");
    assert!(radio.is_empty());
}

#[test]
fn an_index_goes_stale_with_age_another_graph_or_a_changed_library() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let graph = store.view().unwrap();
    let radio = radio_over(store.clone());
    let version = Arc::new(AtomicU64::new(3));
    let read = version.clone();
    radio.follow_library(Arc::new(move || read.load(Ordering::SeqCst)));
    radio.install(
        "ann",
        Arc::new(index_with(library(1, 1), &[], &graph, 3)),
        now(),
        Builder::Radio,
    );
    assert!(!radio.stale("ann", now()));
    assert!(radio.stale("ann", now() + INDEX_MAX_AGE + TimeDelta::minutes(1)));

    version.store(4, Ordering::SeqCst);
    assert!(
        !radio.stale("ann", now() + TimeDelta::minutes(5)),
        "a scan in progress waits"
    );
    assert!(radio.stale("ann", now() + INDEX_MIN_AGE + TimeDelta::minutes(1)));

    let other = build_test_octograph_v1(
        1_797_000_000,
        &[artist("Other", &[])],
        &[recording("Other", "Other Song", &[])],
        &[],
    );
    store
        .install_snapshot_bytes(&other)
        .expect("another graph mounts");
    assert!(radio.index("ann", now()).is_none());
    assert!(radio.stale("ann", now()));
}

#[test]
fn a_seed_song_the_index_lacks_rebuilds_it_once_it_is_old_enough() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let graph = store.view().unwrap();
    let radio = radio_over(store.clone());
    let mut rows = library(1, 1);
    rows.push(IndexRow {
        rating: 1,
        ..row("banned", "Near", "Near Banned", "Near Album")
    });
    radio.install("ann", Arc::new(index_of(rows, &graph)), now(), Builder::Radio);
    let soon = now() + TimeDelta::minutes(5);
    let later = now() + INDEX_MIN_AGE + TimeDelta::minutes(1);
    assert!(
        !radio.needs_rebuild("ann", Some("seed"), later),
        "a song it holds"
    );
    assert!(!radio.needs_rebuild("ann", None, later));
    assert!(
        !radio.needs_rebuild("ann", Some("just-added"), soon),
        "too soon after a build"
    );
    assert!(radio.needs_rebuild("ann", Some("just-added"), later));
    assert!(
        !radio.needs_rebuild("ann", Some("banned"), later),
        "a one-star seed it leaves out on purpose"
    );

    let links = Arc::new(graph.links().expect("the links load"));
    let capped = LibraryIndex::build(library(1, 1), true, &[], &graph, links, 0, now());
    radio.install("bob", Arc::new(capped), now(), Builder::Radio);
    assert!(
        !radio.needs_rebuild("bob", Some("past-the-cap"), later),
        "a song past the songs a capped walk read"
    );
}

#[test]
fn switched_off_an_idle_index_still_goes_and_a_sweep_lets_every_index_go() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let graph = store.view().unwrap();
    let settings = settings();
    let radio = LibraryRadio::new(store.clone(), settings.clone());
    let fresh = || Arc::new(index_of(library(1, 1), &graph));
    radio.install("ann", fresh(), now(), Builder::Radio);
    radio.sweep(now());
    assert_eq!(radio.len(), 1, "on, a fresh index stays");
    settings.set(AppSettings {
        radio_sources: RadioSourceSettings {
            open_music_graph: false,
            ..Default::default()
        },
        ..Default::default()
    });
    assert!(
        radio
            .index("bob", now() + INDEX_IDLE + TimeDelta::hours(1))
            .is_none()
    );
    assert_eq!(radio.len(), 0, "a read drops an idle index while off");
    radio.install("ann", fresh(), now(), Builder::Radio);
    radio.sweep(now());
    assert!(radio.is_empty(), "off, a sweep lets go of every index");
}

#[test]
fn another_graph_mounted_lets_the_old_graphs_indexes_and_links_go() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let graph = store.view().unwrap();
    let radio = radio_over(store.clone());
    let links = Arc::new(graph.links().expect("the links load"));
    let held = Arc::downgrade(&links);
    let index = LibraryIndex::build(library(1, 1), false, &[], &graph, links, 0, now());
    radio.install("ann", Arc::new(index), now(), Builder::Radio);
    let other = build_test_octograph_v1(
        1_797_000_000,
        &[artist("Other", &[])],
        &[recording("Other", "Other Song", &[])],
        &[],
    );
    store
        .install_snapshot_bytes(&other)
        .expect("another graph mounts");
    radio.sweep(now());
    assert!(radio.is_empty());
    assert!(held.upgrade().is_none(), "the old graph's links are freed");
}

// An index a read, a stale check, an install or a sweep lets go is freed with the lock let go, so
// no other radio waits for it.
#[test]
fn an_index_let_go_is_freed_after_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let graph = store.view().unwrap();
    let settings = settings();
    let fresh = || Arc::new(index_of(library(1, 1), &graph));
    let two = 2 * fresh().heap_bytes();
    let radio = Arc::new(LibraryRadio::new(store.clone(), settings.clone()).with_byte_budget(two));
    let freed = Arc::new(parking_lot::Mutex::new(Vec::new()));
    INDEX_FREED.set(Some(Box::new({
        let (radio, freed) = (Arc::downgrade(&radio), freed.clone());
        move || {
            if let Some(radio) = radio.upgrade() {
                freed.lock().push(radio.indexes.try_lock().is_some());
            }
        }
    })));
    let freed_after = |what: &str, count: usize| {
        assert_eq!(std::mem::take(&mut *freed.lock()), vec![true; count], "{what}");
    };
    let idle = now() + INDEX_IDLE + TimeDelta::hours(1);

    radio.install("ann", fresh(), now(), Builder::Radio);
    radio.index("bob", idle);
    freed_after("a read drops an idle one", 1);

    radio.install("ann", fresh(), now(), Builder::Radio);
    radio.stale("bob", idle);
    freed_after("a stale check drops an idle one", 1);

    radio.install("ann", fresh(), now(), Builder::Radio);
    radio.install("ann", fresh(), now(), Builder::Radio);
    freed_after("an install replaces ann's", 1);
    radio.install("bob", fresh(), now() + TimeDelta::minutes(1), Builder::Radio);
    radio.install("cat", fresh(), now() + TimeDelta::minutes(2), Builder::Radio);
    freed_after("an install makes room", 1);
    assert!(!radio.install("dan", fresh(), idle - TimeDelta::minutes(90), Builder::Mix));
    freed_after("a mix that did not fit lets its own go", 1);

    settings.set(AppSettings {
        radio_sources: RadioSourceSettings {
            open_music_graph: false,
            ..Default::default()
        },
        ..Default::default()
    });
    radio.sweep(now() + TimeDelta::minutes(3));
    freed_after("a sweep while off drops every one", 2);
    INDEX_FREED.set(None);
}

#[test]
fn the_smart_radio_switched_off_or_weighed_at_nothing_reads_no_index_and_no_links() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let graph = store.view().unwrap();
    let settings = settings();
    let radio = LibraryRadio::new(store.clone(), settings.clone());
    radio.install(
        "ann",
        Arc::new(index_of(library(1, 1), &graph)),
        now(),
        Builder::Radio,
    );
    assert!(radio.graph().is_some());
    assert!(!radio.similar_artist_names("Seed", 5).is_empty());
    for sources in [
        RadioSourceSettings {
            open_music_graph: false,
            ..Default::default()
        },
        RadioSourceSettings {
            open_music_graph_weight: 0.0,
            ..Default::default()
        },
    ] {
        settings.set(AppSettings {
            radio_sources: sources,
            ..Default::default()
        });
        assert!(!graph_enabled(&settings));
        assert!(radio.graph().is_none());
        assert!(radio.index("ann", now()).is_none());
        assert!(!radio.stale("ann", now()), "no build starts");
        assert!(radio.similar_artist_names("Seed", 5).is_empty());
    }
}

#[test]
fn the_index_finds_a_library_song_by_artist_and_title_from_memory() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let graph = store.view().unwrap();
    let mut rows = library(0, 2);
    rows.push(IndexRow {
        rating: 1,
        ..row("near-banned", "Near", "Near Banned", "Near Album")
    });
    let index = index_of(rows, &graph);
    assert_eq!(index.find("Near", "Near Song"), Some("near"));
    assert_eq!(
        index.find("NEAR feat. Someone", "Near Song (feat. Someone)"),
        Some("near")
    );
    assert_eq!(index.find("Near", "Near Other 1"), Some("near-1"));
    assert_eq!(index.find("Near", "No Such Song"), None);
    assert_eq!(index.find("Nobody", "Near Song"), None);
    assert_eq!(
        index.find("Near", "Near Banned"),
        None,
        "one-star songs are not held"
    );
}

#[test]
fn a_search_page_reads_into_index_rows() {
    let body = br#"{"subsonic-response":{"status":"ok","searchResult3":{"song":[
        {"id":"s1","title":"Lucid Dreams","artist":"Juice WRLD","albumId":"al1","duration":239,
         "musicBrainzId":"9a6e6a3e-0000-0000-0000-000000000001","playCount":7,"starred":"2026-01-01T00:00:00Z",
         "userRating":5,"played":"2026-11-30T10:00:00Z","explicitStatus":"explicit"},
        {"id":"s2","title":"Clean","artist":"A","explicitStatus":"clean"},
        {"id":"","title":"No id"}]}}}"#;
    let rows = read_page(body).expect("a readable page");
    assert_eq!(rows.len(), 2);
    let song = &rows[0];
    assert_eq!(
        (song.id.as_str(), song.album.as_str(), song.plays, song.rating),
        ("s1", "al1", 7, 5)
    );
    assert!(song.starred);
    assert_eq!(
        song.recording_mbid.as_deref(),
        Some("9a6e6a3e-0000-0000-0000-000000000001")
    );
    assert_eq!(
        song.last_played,
        Some(Utc.with_ymd_and_hms(2026, 11, 30, 10, 0, 0).unwrap())
    );
    assert_eq!((song.explicit, rows[1].explicit), (Some(EXPLICIT), Some(CLEAN)));
    assert!(read_page(br#"{"subsonic-response":{"status":"failed"}}"#).is_none());
    assert_eq!(
        read_page(br#"{"subsonic-response":{"status":"ok","searchResult3":{}}}"#),
        Some(Vec::new())
    );
}

/// A library of `total` songs a page at a time; answers 500 at `fail_at`, the first page again
/// for any offset from `repeat_from`, and 500 to anything past its 60th call. A `stutter` page
/// starts with the song at its offset, then repeats the library's first songs. `moved`: once a
/// page from that offset on is asked for, every song sits that many places further back (1: an
/// earlier song came back; -1: an earlier song went).
#[derive(Clone)]
struct PagedLibrary {
    total: usize,
    fail_at: Option<usize>,
    repeat_from: Option<usize>,
    stutter: bool,
    moved: Option<(usize, isize)>,
    calls: Arc<parking_lot::Mutex<Vec<HashMap<String, String>>>>,
    count: Arc<AtomicUsize>,
}

impl PagedLibrary {
    fn new(total: usize) -> Self {
        PagedLibrary {
            total,
            fail_at: None,
            repeat_from: None,
            stutter: false,
            moved: None,
            calls: Arc::default(),
            count: Arc::default(),
        }
    }
}

impl Respond for PagedLibrary {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let query: HashMap<String, String> = request.url.query_pairs().into_owned().collect();
        self.calls.lock().push(query.clone());
        let number = |name: &str| {
            query
                .get(name)
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(0)
        };
        let mut offset = number("songOffset");
        if self.count.fetch_add(1, Ordering::SeqCst) >= 60 || Some(offset) == self.fail_at {
            return ResponseTemplate::new(500);
        }
        if self.repeat_from.is_some_and(|from| offset >= from) {
            offset = 0;
        }
        if let Some((_, by)) = self.moved.filter(|(from, _)| offset >= *from) {
            offset = offset.checked_add_signed(-by).expect("past the first song");
        }
        let page = number("songCount");
        let ids: Vec<usize> = if self.stutter {
            std::iter::once(offset).chain(0..page - 1).collect()
        } else {
            (offset..(offset + page).min(self.total)).collect()
        };
        let songs: Vec<serde_json::Value> = ids
            .into_iter()
            .map(|i| serde_json::json!({"id": format!("s{i}"), "title": format!("Song {i}"), "artist": "Near"}))
            .collect();
        let body = serde_json::json!({
            "subsonic-response": {"status": "ok", "version": "1.16.1", "searchResult3": {"song": songs}}
        });
        ResponseTemplate::new(200).set_body_raw(body.to_string(), "application/json")
    }
}

/// ann's library served by `library`, and Octo's radio over the test graph, before any walk.
struct WalkSetup {
    _server: MockServer,
    radio: Arc<LibraryRadio>,
    proxy: SubsonicProxyService,
    auth: IndexMap<String, String>,
}

impl WalkSetup {
    async fn walk(&self) {
        if let Some(walk) = self.radio.rebuild("ann", &self.proxy, &self.auth) {
            walk.await.expect("the walk ends");
        }
    }
}

async fn walk_setup(dir: &tempfile::TempDir, library: &PagedLibrary) -> WalkSetup {
    let server = MockServer::builder().start().await;
    Mock::given(any())
        .respond_with(library.clone())
        .mount(&server)
        .await;
    let settings = Arc::new(SettingsStore::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            url: Some(server.uri()),
            ..Default::default()
        },
        ..Default::default()
    }));
    let auth: IndexMap<String, String> = [
        ("u", "ann"),
        ("t", "token"),
        ("s", "salt"),
        ("id", "x"),
        ("musicFolderId", "3"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    WalkSetup {
        _server: server,
        radio: Arc::new(LibraryRadio::new(store(dir.path()), settings.clone())),
        proxy: SubsonicProxyService::new(settings),
        auth,
    }
}

async fn walked(
    dir: &tempfile::TempDir,
    library: PagedLibrary,
    before: Option<LibraryIndex>,
) -> (Arc<LibraryRadio>, Vec<HashMap<String, String>>) {
    let setup = walk_setup(dir, &library).await;
    if let Some(index) = before {
        setup
            .radio
            .install("ann", Arc::new(index), Utc::now(), Builder::Radio);
    }
    setup.walk().await;
    let calls = library.calls.lock().clone();
    (setup.radio, calls)
}

#[tokio::test]
async fn a_rebuild_while_another_build_runs_walks_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let library = PagedLibrary::new(1_012);
    let setup = walk_setup(&dir, &library).await;
    let slot = setup.radio.begin_build().expect("the slot is free");
    setup.walk().await;
    assert!(library.calls.lock().is_empty(), "no page is read");
    assert_eq!(setup.radio.walks_started(), 0);
    assert!(setup.radio.is_empty());
    drop(slot);
    setup.walk().await;
    assert_eq!(setup.radio.walks_started(), 1, "once the slot is free it walks");
}

#[tokio::test]
async fn a_walk_stops_at_its_song_cap_and_says_the_library_is_bigger() {
    let dir = tempfile::tempdir().unwrap();
    let library = PagedLibrary::new(5_000);
    let setup = walk_setup(&dir, &library).await;
    let walked = walk_capped(&setup.proxy, &setup.auth, 1_000).await.expect("read");
    assert_eq!(library.calls.lock().len(), 2);
    assert_eq!(walked.rows.len(), 1_000);
    assert!(walked.truncated);

    let whole = PagedLibrary::new(1_012);
    let setup = walk_setup(&dir, &whole).await;
    let walked = walk_capped(&setup.proxy, &setup.auth, 1_100).await.expect("read");
    assert_eq!((walked.rows.len(), walked.truncated), (1_012, false));
}

#[tokio::test]
async fn a_walk_of_pages_that_mostly_repeat_reads_at_most_twice_its_cap() {
    let dir = tempfile::tempdir().unwrap();
    let library = PagedLibrary {
        stutter: true,
        ..PagedLibrary::new(50_000)
    };
    let setup = walk_setup(&dir, &library).await;
    let walked = walk_capped(&setup.proxy, &setup.auth, 1_000).await.expect("read");
    assert_eq!(library.calls.lock().len(), 4, "pages up to 2,000 songs in");
    assert!(walked.rows.len() < 1_000);
    assert!(walked.truncated);
}

// The library changed while it was walked: a song that came back pushes the last one read onto
// the next page again, and the walk reads on; a song that went leaves one out, never the rest.
#[tokio::test]
async fn a_library_that_changes_under_the_walk_is_still_read_to_its_end() {
    for (by, read) in [(1, 2_300), (-1, 2_299)] {
        let dir = tempfile::tempdir().unwrap();
        let library = PagedLibrary {
            moved: Some((1_000, by)),
            ..PagedLibrary::new(2_300)
        };
        let setup = walk_setup(&dir, &library).await;
        let walked = walk_capped(&setup.proxy, &setup.auth, 10_000)
            .await
            .expect("read");
        assert_eq!((walked.rows.len(), walked.truncated), (read, false), "moved {by}");
        let ids: HashSet<&str> = walked.rows.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(ids.len(), read, "each once");
        assert!(ids.contains("s2299"), "to the last song");
    }
}

// A walk that failed, or whose graph's links could not be read, starts no other for that listener
// for a minute, whatever their radios ask; another listener's walk is not held up.
#[tokio::test]
async fn a_failed_walk_holds_the_listeners_next_one_off_for_a_minute() {
    let dir = tempfile::tempdir().unwrap();
    let broken = PagedLibrary {
        fail_at: Some(0),
        ..PagedLibrary::new(1_012)
    };
    let setup = walk_setup(&dir, &broken).await;
    setup.walk().await;
    setup.walk().await;
    assert_eq!(setup.radio.walks_started(), 1);
    assert!(setup.radio.may_walk("bob", Utc::now()));
    assert!(setup.radio.may_walk("ann", Utc::now() + FAILED_WALK_PAUSE));
    assert_eq!(setup.radio.pauses.lock().len(), 1);
    setup.radio.sweep(Utc::now() + FAILED_WALK_PAUSE);
    assert_eq!(
        setup.radio.pauses.lock().len(),
        0,
        "a pause that is over is let go"
    );

    let dir = tempfile::tempdir().unwrap();
    let library = PagedLibrary::new(12);
    let setup = walk_setup(&dir, &library).await;
    let view = setup.radio.graph().expect("mounted");
    cut_the_graph_file_short(dir.path());
    assert!(view.links().is_none(), "the links can't be read");
    setup.walk().await;
    setup.walk().await;
    assert_eq!(setup.radio.walks_started(), 1);
    assert!(setup.radio.is_empty());
}

/// Every file under `dir` cut to its first bytes, as a disk losing the mounted graph would.
fn cut_the_graph_file_short(dir: &std::path::Path) {
    for entry in std::fs::read_dir(dir).expect("the folder").flatten() {
        let path = entry.path();
        if path.is_dir() {
            cut_the_graph_file_short(&path);
        } else {
            std::fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .and_then(|file| file.set_len(64))
                .expect("cut short");
        }
    }
}

// A library with no songs is not walked again by every radio, yet one that has just gained some
// is walked at once.
#[tokio::test]
async fn an_empty_library_is_walked_again_once_it_changes() {
    let dir = tempfile::tempdir().unwrap();
    let setup = walk_setup(&dir, &PagedLibrary::new(0)).await;
    let version = Arc::new(AtomicU64::new(1));
    let seen = version.clone();
    setup
        .radio
        .follow_library(Arc::new(move || seen.load(Ordering::SeqCst)));
    setup.walk().await;
    setup.walk().await;
    assert_eq!(setup.radio.walks_started(), 1, "nothing changed");
    version.store(2, Ordering::SeqCst);
    setup.walk().await;
    assert_eq!(setup.radio.walks_started(), 2, "the library changed");
    assert!(setup.radio.may_walk("ann", Utc::now() + FAILED_WALK_PAUSE));
}

#[test]
fn the_pauses_after_failed_walks_are_capped() {
    let dir = tempfile::tempdir().unwrap();
    let radio = radio_over(store(dir.path()));
    for listener in 0..MAX_PAUSES + 20 {
        radio.pause(&format!("listener{listener}"), WalkEnd::Failed, now());
        radio.pause(&format!("listener{listener}"), WalkEnd::Failed, now());
    }
    assert_eq!(radio.pauses.lock().len(), MAX_PAUSES);
    assert!(radio.may_walk("listener0", now()), "the oldest ended early");
    assert!(!radio.may_walk(&format!("listener{}", MAX_PAUSES + 19), now()));
    radio.pause("late", WalkEnd::Failed, now() + FAILED_WALK_PAUSE);
    assert_eq!(radio.pauses.lock().len(), 1, "the ones that are over went");
}

// A mix reads an index without counting as use: only radio keeps one from going idle. One made
// for a mix and never used by radio goes once it is too old to draw from anyway.
#[test]
fn a_mix_keeps_no_index_from_going_idle() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let graph = store.view().unwrap();
    let radio = radio_over(store);
    let index = || Arc::new(index_of(library(1, 1), &graph));
    radio.install("ann", index(), now(), Builder::Radio);
    let later = now() + TimeDelta::hours(20);
    assert!(radio.index_unused("ann", later).is_some());
    radio.install("ann", index(), later, Builder::Mix);
    assert_eq!(radio.last_used("ann"), Some(now()));
    let idle = now() + INDEX_IDLE + TimeDelta::minutes(1);
    assert!(radio.index_unused("ann", idle).is_none());

    radio.install("ann", index(), now(), Builder::Radio);
    assert!(radio.index("ann", later).is_some());
    assert!(
        radio.index_unused("ann", idle).is_some(),
        "radio used it meanwhile"
    );

    radio.install("bob", index(), now(), Builder::Mix);
    let stale = now() + INDEX_MAX_AGE;
    assert!(radio.index_unused("bob", stale - TimeDelta::minutes(1)).is_some());
    assert!(radio.index_unused("bob", stale + TimeDelta::minutes(1)).is_none());
}

#[test]
fn an_index_is_read_only_with_the_graph_it_names_its_songs_by() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(dir.path());
    let index = index_of(library(1, 1), &store.view().unwrap());
    let radio = radio_over(store.clone());
    assert!(radio.graph_of(&index).is_some());
    let other = build_test_octograph_v1(1_796_000_001, &[artist("Near", &[])], &[], &[]);
    store
        .install_snapshot_bytes(&other)
        .expect("the other graph mounts");
    assert!(radio.graph().is_some());
    assert!(radio.graph_of(&index).is_none());
}

#[tokio::test]
async fn a_walk_reads_every_page_as_the_listener_and_indexes_the_whole_library() {
    let dir = tempfile::tempdir().unwrap();
    let (radio, calls) = walked(&dir, PagedLibrary::new(1_012), None).await;
    let offsets: Vec<&str> = calls.iter().map(|call| call["songOffset"].as_str()).collect();
    assert_eq!(offsets, ["0", "500", "1000"]);
    assert!(
        calls
            .iter()
            .all(|call| call.get("u").map(String::as_str) == Some("ann"))
    );
    assert!(
        calls
            .iter()
            .all(|call| !call.contains_key("musicFolderId") && !call.contains_key("id")),
        "the whole library, not one folder"
    );
    assert_eq!(radio.index("ann", Utc::now()).expect("installed").len(), 1_012);
    assert_eq!(radio.walks_started(), 1);
}

#[tokio::test]
async fn a_walk_that_fails_part_way_keeps_the_index_they_have() {
    let dir = tempfile::tempdir().unwrap();
    let old_dir = tempfile::tempdir().unwrap();
    let old = index_of(library(1, 1), &store(old_dir.path()).view().unwrap());
    let library = PagedLibrary {
        fail_at: Some(500),
        ..PagedLibrary::new(1_250)
    };
    let (radio, calls) = walked(&dir, library, Some(old)).await;
    assert_eq!(calls.len(), 2);
    assert_eq!(radio.index("ann", Utc::now()).expect("kept").len(), 8);
}

#[tokio::test]
async fn a_library_that_repeats_a_page_ends_the_walk_there() {
    let library = PagedLibrary {
        repeat_from: Some(1_000),
        ..PagedLibrary::new(5_000)
    };
    let dir = tempfile::tempdir().unwrap();
    let (radio, calls) = walked(&dir, library, None).await;
    assert_eq!(calls.len(), 3);
    assert_eq!(radio.index("ann", Utc::now()).expect("installed").len(), 1_000);
}

// Octo's own library answers a search with no songs while it has no database, so a walk that read
// none is no library to keep.
#[tokio::test]
async fn a_walk_or_a_mix_that_read_no_songs_keeps_no_index() {
    let dir = tempfile::tempdir().unwrap();
    let setup = walk_setup(&dir, &PagedLibrary::new(0)).await;
    setup.walk().await;
    assert_eq!(setup.radio.walks_started(), 1);
    assert!(setup.radio.is_empty(), "no empty index holds the next walk back");
    assert!(setup.radio.needs_rebuild("ann", None, Utc::now()));

    assert!(mix_index(&setup.radio, "ann", Vec::new()).await.is_none());
    assert!(setup.radio.is_empty());
}

fn read_calls() -> u64 {
    std::fs::read_to_string("/proc/self/io")
        .ok()
        .and_then(|io| {
            io.lines()
                .find_map(|line| line.strip_prefix("syscr:"))
                .and_then(|count| count.trim().parse().ok())
        })
        .unwrap_or(0)
}

/// A field of `/proc/self/status` in MB.
fn status_mb(field: &str) -> f64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status.lines().find_map(|line| {
                line.strip_prefix(field)?
                    .trim()
                    .trim_end_matches("kB")
                    .trim()
                    .parse::<f64>()
                    .ok()
            })
        })
        .map_or(0.0, |kb| kb / 1024.0)
}

/// The rows' heap bytes as the allocator counts them, for rows collected to their exact length.
fn rows_bytes(rows: &[IndexRow]) -> usize {
    chunk(size_of_val(rows))
        + rows
            .iter()
            .map(|row| {
                [&row.id, &row.title, &row.artist, &row.album]
                    .into_iter()
                    .chain(row.recording_mbid.as_ref())
                    .map(|text| chunk(text.capacity()))
                    .sum::<usize>()
            })
            .sum::<usize>()
}

fn mb(bytes: usize) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

/// p50 and p99 of a radio's time in microseconds over `seeds`.
fn timed(index: &LibraryIndex, seeds: &[(Option<String>, String)], count: usize) -> (u128, u128, usize) {
    let exclude = HashSet::new();
    let mut times = Vec::new();
    let mut filled = 0;
    for (turn, (seed_song, artist)) in seeds.iter().enumerate() {
        let started = std::time::Instant::now();
        let picks = index.radio(
            None,
            &ask(seed_song.as_deref(), artist, count, &exclude),
            &mut Steps(turn as u64),
        );
        times.push(started.elapsed().as_micros());
        filled += usize::from(picks.len() == count);
    }
    times.sort_unstable();
    let at = |share: f64| times[((times.len() - 1) as f64 * share) as usize];
    (at(0.5), at(0.99), filled)
}

#[test]
#[ignore = "reads the real graph named by OCTO_PROOF_GRAPH"]
fn proof_a_full_library_on_the_real_graph() {
    let Ok(path) = std::env::var("OCTO_PROOF_GRAPH") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(OpenMusicGraphStore::new(dir.path()));
    store
        .install_snapshot_bytes(&std::fs::read(path).expect("the graph reads"))
        .expect("the graph mounts");
    let graph = store.view().expect("mounted");
    let names = graph.recording_names(MAX_INDEXED_SONGS as u32);
    let rows: Vec<IndexRow> = names
        .iter()
        .enumerate()
        .map(|(i, (artist, title))| IndexRow {
            plays: (i % 7) as u32,
            ..row(
                &format!("{i:022}"),
                artist,
                title,
                &format!("{artist} Album {}", i % 3),
            )
        })
        .collect();
    let started = std::time::Instant::now();
    let titles: Vec<String> = rows
        .iter()
        .map(|row| {
            radio_filler::is_filler(Some(&row.title), row.duration);
            norm_text(&SongIdentity::strip_features(&row.title))
        })
        .collect();
    let text_ms = started.elapsed().as_millis();
    let started = std::time::Instant::now();
    for (row, title) in rows.iter().zip(&titles) {
        let artist = norm_text(&row.artist);
        graph.recording_by_norm(&artist, &artist, title, None);
    }
    let lookup_ms = started.elapsed().as_millis();
    drop(titles);
    let reads = read_calls();
    let started = std::time::Instant::now();
    let links = Arc::new(graph.links().expect("the links load"));
    let links_ms = started.elapsed().as_millis();
    let links_reads = read_calls() - reads;
    let walk_bytes = rows_bytes(&rows);
    let again = rows.clone();
    let reads = read_calls();
    let started = std::time::Instant::now();
    let index = LibraryIndex::build(rows, false, &[], &graph, links.clone(), 0, now());
    let build_ms = started.elapsed().as_millis();
    let build_reads = read_calls() - reads;
    let index_bytes = index.heap_bytes();
    assert!(index_bytes <= MAX_INDEX_BYTES, "{index_bytes}");

    let before_rss = status_mb("VmRSS:");
    std::fs::write("/proc/self/clear_refs", "5").expect("the peak resets");
    let rebuilt = LibraryIndex::build(again, false, &[], &graph, links.clone(), 0, now());
    let peak_rss = status_mb("VmHWM:");
    assert_eq!(rebuilt.heap_bytes(), index_bytes);
    drop(rebuilt);

    let seeds = |song: bool| -> Vec<(Option<String>, String)> {
        (0..100)
            .map(|i| i * (index.len() / 100))
            .map(|seed| (song.then(|| format!("{seed:022}")), names[seed].0.clone()))
            .collect()
    };
    let reads = read_calls();
    let graph_reads = graph.reads();
    let song25 = timed(&index, &seeds(true), 25);
    let artist25 = timed(&index, &seeds(false), 25);
    let song100 = timed(&index, &seeds(true), 100);
    let artist100 = timed(&index, &seeds(false), 100);
    let radio_reads = read_calls() - reads;
    assert_eq!(graph.reads(), graph_reads, "no radio reads the graph file");

    for songs in [2_000, 10_000, 20_000, 50_000] {
        let part: Vec<IndexRow> = names
            .iter()
            .step_by(names.len() / songs)
            .take(songs)
            .enumerate()
            .map(|(i, (artist, title))| row(&format!("{i:022}"), artist, title, &format!("{artist} Album")))
            .collect();
        let started = std::time::Instant::now();
        let part = LibraryIndex::build(part, false, &[], &graph, links.clone(), 0, now());
        println!(
            "PROOF size songs={} index_mb={:.1} build_ms={}",
            part.len(),
            mb(part.heap_bytes()),
            started.elapsed().as_millis()
        );
    }

    let seed_artist = names
        .iter()
        .map(|(artist, _)| artist)
        .find(|artist| store.similar_artists(artist, None, 8).len() == 8)
        .expect("an artist with eight linked artists")
        .clone();
    let linked: Vec<String> = store
        .similar_artists(&seed_artist, None, 8)
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    let mut concentrated: Vec<IndexRow> = (0..30)
        .map(|i| {
            row(
                &format!("own{i:019}"),
                &seed_artist,
                &format!("Own {i}"),
                "Own Album",
            )
        })
        .collect();
    for (at, artist) in linked.iter().enumerate() {
        concentrated.extend((0..2_000).map(|i| {
            row(
                &format!("c{at}-{i:018}"),
                artist,
                &format!("Deep Cut {i}"),
                &format!("{artist} Album {}", i / 12),
            )
        }));
    }
    let concentrated = LibraryIndex::build(concentrated, false, &[], &graph, links.clone(), 0, now());
    let own_seeds = |song: bool| -> Vec<(Option<String>, String)> {
        (0..30)
            .map(|i| (song.then(|| format!("own{i:019}")), seed_artist.clone()))
            .collect()
    };
    let narrow100 = timed(&concentrated, &own_seeds(false), 100);
    let narrow_song100 = timed(&concentrated, &own_seeds(true), 100);
    let narrow500 = timed(&concentrated, &own_seeds(false), 500);

    println!(
        "PROOF songs={} known={:?} links_bytes={} links_ms={links_ms} build_ms={build_ms} index_bytes={index_bytes} index_mb={:.1} walk_rows_mb={:.1} rebuild_sum_mb={:.1} rss_before_rebuild_mb={before_rss:.1} rss_peak_in_rebuild_mb={peak_rss:.1}",
        index.len(),
        index.known(),
        links.bytes(),
        mb(index_bytes),
        mb(walk_bytes),
        mb(links.bytes() + 2 * index_bytes + walk_bytes),
    );
    println!(
        "PROOF radios us (p50, p99, full): song25={song25:?} artist25={artist25:?} song100={song100:?} artist100={artist100:?} narrow_artist100={narrow100:?} narrow_song100={narrow_song100:?} narrow_artist500={narrow500:?} narrow_songs={} narrow_artists={}",
        concentrated.len(),
        linked.len() + 1,
    );
    println!(
        "PROOF reads links={links_reads} build={build_reads} radios={radio_reads} graph_file_reads_in_radios=0; stage_ms text={text_ms} lookups={lookup_ms}"
    );
}
