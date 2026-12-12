//! The compiler and the first evaluator, over the same songs and annotations, give the same
//! songs in the same order for every first-form field, comparison and sort.

use std::collections::HashMap;

use serde_json::{Value, json};

use super::paging;
use super::rules_sql::PlaylistBindings;
use super::test_lib::{CREATED_MS, DAY_MS, NOW_MS, OWNER, TestLib, TestSong, ann, rules};
use crate::services::library_server::query::{ReplayGainItem, SongItem, format_ms_utc};
use crate::services::user_data::{ItemType, SmartPlaylistRules, UserAnnotation, evaluate_smart_playlist};

struct Fixture {
    lib: TestLib,
    songs: Vec<SongItem>,
    anns: HashMap<String, UserAnnotation>,
}

fn song_item(song: &TestSong) -> SongItem {
    SongItem {
        id: song.id.clone(),
        parent: String::new(),
        title: song.title.clone(),
        album: song.album.clone(),
        artist: song.artist.clone(),
        album_artist: song.album_artist.clone(),
        track: song.track,
        disc_number: song.disc,
        year: song.year,
        genre: song.genre.clone(),
        genres: song.genres.clone(),
        cover_art: String::new(),
        size: 0,
        content_type: String::new(),
        suffix: song.suffix.clone(),
        duration: song.duration as i64,
        bit_rate: song.bit_rate,
        bit_depth: song.bit_depth,
        sampling_rate: song.sample_rate,
        channel_count: song.channels,
        path: song.path.clone(),
        created: format_ms_utc(song.created_ms),
        album_id: song.album_id.clone(),
        artist_id: song.artist_id.clone(),
        explicit_status: song.explicit.clone(),
        mbz_recording_id: song.mbid.clone(),
        replay_gain: ReplayGainItem::default(),
        bpm: song.bpm,
        comment: song.comment.clone(),
        sort_name: String::new(),
        compilation: song.compilation,
        starred: None,
        user_rating: 0,
        play_count: 0,
        played: None,
        os: Default::default(),
    }
}

/// 40 songs with repeated titles, artists, years, dates added and annotations, so every
/// comparison and sort meets ties, case, accents and empty values.
async fn fixture() -> Fixture {
    let titles = [
        "Same",
        "same",
        "Alpha",
        "beta",
        "Ärger",
        "Song 1",
        "  Padded ",
        "rock it",
        "Zed's",
    ];
    let artists = ["Zed", "zed", "Ann", "", "Rock Band"];
    let album_artists = ["", "Zed", "Various", "ANN"];
    let albums = ["A", "b", "Rocky"];
    let genres = ["Rock", "", "jazz", ""];
    let years = [0, 1999, 2005, 2010, 2005];
    let rates = [128, 320, 0, 256];
    let suffixes = ["mp3", "flac", "MP3"];
    let mut songs = Vec::new();
    let mut anns = HashMap::new();
    let mut rows = Vec::new();
    for i in 0..40usize {
        let id = format!("p{i:02}");
        songs.push(TestSong {
            artist: artists[i % 5].into(),
            album_artist: album_artists[i % 4].into(),
            album: albums[i % 3].into(),
            genre: genres[i % 4].into(),
            genres: match i % 3 {
                0 => vec!["Blues".into()],
                1 => Vec::new(),
                _ => vec!["Rock".into(), "Pop".into()],
            },
            year: years[i % 5],
            bit_rate: rates[i % 4],
            suffix: suffixes[i % 3].into(),
            compilation: i % 6 == 0,
            created_ms: CREATED_MS + i64::try_from(i % 7).unwrap_or(0) * DAY_MS,
            ..TestSong::new(&id, titles[i % 9])
        });
        if i % 3 != 0 {
            let played = (i % 5 != 0).then(|| format!("2025-0{}-1{}T00:00:00Z", 1 + i % 4, i % 2));
            let row = ann(
                &id,
                i32::try_from(i % 6).unwrap_or(0),
                i64::try_from(i % 4).unwrap_or(0),
                i % 2 == 0,
                played.as_deref(),
            );
            anns.insert(id.clone(), row.clone());
            rows.push(row);
        }
    }
    let lib = TestLib::new().await;
    let items = songs.iter().map(song_item).collect();
    lib.add_songs(songs).await;
    lib.annotate(OWNER, ItemType::Song, rows).await;
    Fixture {
        lib,
        songs: items,
        anns,
    }
}

impl Fixture {
    fn first_form(&self, value: &Value) -> Vec<String> {
        let rules: SmartPlaylistRules = serde_json::from_value(value.clone()).expect("first form");
        evaluate_smart_playlist(&rules, &self.songs, &self.anns)
            .into_iter()
            .map(|song| song.id)
            .collect()
    }

    async fn compiled(&self, value: &Value) -> Vec<String> {
        paging::evaluate(
            self.lib.ctx(),
            OWNER,
            &rules(value.clone()),
            &PlaylistBindings::default(),
            NOW_MS,
        )
        .await
        .expect("the rules evaluate")
    }

    /// A song's value for a first-form sort, after its annotation.
    fn sort_value(&self, id: &str, sort: &str) -> String {
        let song = self
            .songs
            .iter()
            .find(|song| song.id == id)
            .expect("a known song");
        let row = self.anns.get(id);
        match sort {
            "title" => song.title.to_ascii_lowercase(),
            "artist" => song.artist.to_ascii_lowercase(),
            "album" => song.album.to_ascii_lowercase(),
            "year" => song.year.to_string(),
            "created" => song.created.clone(),
            "rating" => row.map_or(0, |row| row.rating).to_string(),
            "playcount" => row.map_or(0, |row| row.play_count).to_string(),
            "lastplayed" => row
                .and_then(|row| row.last_played_utc.clone())
                .unwrap_or_default(),
            _ => String::new(),
        }
    }

    /// The first evaluator breaks ties by id ascending in both directions; the compiler
    /// breaks them in the direction of the leading key. Reverses each run of equal values
    /// of a descending sort.
    fn ties_follow_the_key(&self, ids: Vec<String>, sort: &str, desc: bool) -> Vec<String> {
        if !desc {
            return ids;
        }
        let mut out = Vec::new();
        let mut run: Vec<String> = Vec::new();
        for id in ids {
            let breaks = run
                .last()
                .is_some_and(|last| self.sort_value(last, sort) != self.sort_value(&id, sort));
            if breaks {
                run.reverse();
                out.append(&mut run);
            }
            run.push(id);
        }
        run.reverse();
        out.append(&mut run);
        out
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_first_form_comparison_matches_the_same_songs() {
    let fx = fixture().await;
    let mut cases = Vec::new();
    let needles = [
        json!(""),
        json!("a"),
        json!("ROCK"),
        json!("zed"),
        json!("mp3"),
        json!("  same "),
        json!(1),
        json!("ä"),
        json!("various"),
    ];
    for field in ["title", "artist", "album", "genre", "suffix"] {
        for op in ["is", "isnot", "contains", "notcontains", "startswith"] {
            for needle in &needles {
                cases.push(json!({"rules": [{"field": field, "op": op, "value": needle}]}));
            }
        }
    }
    let numbers = [
        json!(0),
        json!(3),
        json!(2005),
        json!(256),
        json!("5"),
        json!(2.6),
        json!("abc"),
    ];
    for field in ["year", "rating", "playcount", "bitrate"] {
        for op in ["is", "isnot", "gt", "gte", "lt", "lte"] {
            for value in &numbers {
                cases.push(json!({"rules": [{"field": field, "op": op, "value": value}]}));
            }
        }
    }
    for field in ["loved", "compilation"] {
        for op in ["is", "isnot"] {
            for value in [json!(true), json!(false), json!("1"), json!(0), json!("maybe")] {
                cases.push(json!({"rules": [{"field": field, "op": op, "value": value}]}));
            }
        }
    }
    for mode in ["all", "any"] {
        cases.push(json!({"matchMode": mode, "rules": [
            {"field": "title", "op": "contains", "value": "a"},
            {"field": "year", "op": "gte", "value": 2005}
        ]}));
        cases.push(json!({"matchMode": mode, "rules": [
            {"field": "artist", "op": "isnot", "value": "zed"},
            {"field": "loved", "op": "is", "value": true}
        ]}));
    }
    cases.push(json!({"rules": []}));
    let mut nonempty = 0;
    for case in &cases {
        let expected = fx.first_form(case);
        if !expected.is_empty() {
            nonempty += 1;
        }
        assert_eq!(fx.compiled(case).await, expected, "{case}");
    }
    assert!(
        nonempty * 3 > cases.len(),
        "a third of the cases match songs: {nonempty} of {}",
        cases.len()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_first_form_sort_gives_the_same_order() {
    let fx = fixture().await;
    for sort in [
        "title",
        "artist",
        "album",
        "year",
        "created",
        "rating",
        "playcount",
        "lastplayed",
    ] {
        for order in ["asc", "desc"] {
            let case = json!({"rules": [], "sort": sort, "order": order, "limit": 2000});
            let expected = fx.ties_follow_the_key(fx.first_form(&case), sort, order == "desc");
            assert_eq!(expected.len(), 40);
            assert_eq!(fx.compiled(&case).await, expected, "{sort} {order}");
        }
    }
    let full = json!({"rules": [{"field": "year", "op": "gte", "value": 1999}], "sort": "rating", "order": "desc", "limit": 2000});
    let mut expected = fx.ties_follow_the_key(fx.first_form(&full), "rating", true);
    expected.truncate(5);
    let limited = json!({"rules": [{"field": "year", "op": "gte", "value": 1999}], "sort": "rating", "order": "desc", "limit": 5});
    assert_eq!(fx.compiled(&limited).await, expected);

    let random = json!({"rules": [], "sort": "random"});
    let mut first = fx.first_form(&random);
    let mut compiled = fx.compiled(&random).await;
    first.sort();
    compiled.sort();
    assert_eq!(compiled, first);
}
