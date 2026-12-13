//! The generated playlist service end to end against a stand-in Navidrome: counting, listing, the
//! draw a playlist read returns, and the Discovery blend.

use std::collections::HashMap;
use std::sync::Arc;

use octo_core::library::generated_playlist_service::SongNames;
use octo_core::settings::{AppSettings, SubsonicSettings};
use parking_lot::Mutex;
use tempfile::TempDir;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use super::*;
use crate::services::radio::library_radio::{Builder, LibraryRadio};

/// A stand-in Navidrome that records the calls it gets, and answers the paths a test names with
/// a failure.
#[derive(Clone, Default)]
struct LibraryNavidrome {
    calls: Arc<Mutex<Vec<String>>>,
    failing: Arc<Mutex<Vec<String>>>,
}

impl LibraryNavidrome {
    fn genre_calls(&self) -> usize {
        self.calls
            .lock()
            .iter()
            .filter(|call| call.starts_with("rest/getGenres"))
            .count()
    }
}

fn ok(inner: &str) -> String {
    format!(
        r#"{{"subsonic-response":{{"status":"ok","version":"1.16.1"{}}}}}"#,
        if inner.is_empty() {
            String::new()
        } else {
            format!(",{inner}")
        }
    )
}

fn songs(count: usize, first: usize, play_count: i32) -> String {
    (first..first + count)
        .map(|i| {
            format!(
                r#"{{"id":"lib{i}","title":"Track {i}","artist":"Artist {}","artistId":"ar{}","duration":200,"playCount":{play_count},"suffix":"flac","bitRate":900}}"#,
                i % 20,
                i % 20
            )
        })
        .collect::<Vec<_>>()
        .join(",")
}

impl Respond for LibraryNavidrome {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let path = request.url.path().trim_matches('/').to_string();
        let query: HashMap<String, String> = request.url.query_pairs().into_owned().collect();
        self.calls
            .lock()
            .push(format!("{path}?{}", request.url.query().unwrap_or_default()));
        if self.failing.lock().contains(&path) {
            return ResponseTemplate::new(200)
                .insert_header("Content-Type", "application/json")
                .set_body_string(r#"{"subsonic-response":{"status":"failed","version":"1.16.1","error":{"code":0,"message":"down"}}}"#);
        }
        let body = match path.as_str() {
            "rest/getGenres" => {
                ok(r#""genres":{"genre":[{"value":"Rock","songCount":40},{"value":"Polka","songCount":3}]}"#)
            }
            "rest/getSongsByGenre" => {
                let first = if query.get("offset").map(String::as_str) == Some("0") {
                    0
                } else {
                    1000
                };
                ok(&format!(r#""songsByGenre":{{"song":[{}]}}"#, songs(40, first, 5)))
            }
            "rest/getRandomSongs" => match query.get("fromYear").map(String::as_str) {
                Some("1990") => ok(&format!(r#""randomSongs":{{"song":[{}]}}"#, songs(25, 2000, 5))),
                Some("2019") if query.get("toYear").map(String::as_str) == Some("2019") => {
                    ok(&format!(r#""randomSongs":{{"song":[{}]}}"#, songs(20, 4000, 1)))
                }
                Some("2001") if query.get("toYear").map(String::as_str) == Some("2001") => {
                    ok(&format!(r#""randomSongs":{{"song":[{}]}}"#, songs(20, 5000, 1)))
                }
                None => ok(&format!(r#""randomSongs":{{"song":[{}]}}"#, songs(30, 3000, 0))),
                Some(_) => ok(r#""randomSongs":{"song":[]}"#),
            },
            // The whole library, only to the admin: 30 songs by an artist Navidrome has a
            // MusicBrainz id for, 25 by one it has none for, 5 by one nobody knows.
            "rest/search3" if query.get("u").map(String::as_str) == Some("admin") => {
                let rows: Vec<String> = (0..60)
                    .map(|i| {
                        let (artist, id) = match i {
                            0..30 => ("Rosalía", "arES"),
                            30..55 => ("Bad Bunny", "arPR"),
                            _ => ("Nobody Knows", "arXX"),
                        };
                        format!(
                            r#"{{"id":"c{i}","title":"Song {i}","artist":"{artist}","artistId":"{id}","playCount":9,"starred":"2026-01-01T00:00:00Z"}}"#
                        )
                    })
                    .collect();
                ok(&format!(r#""searchResult3":{{"song":[{}]}}"#, rows.join(",")))
            }
            // carol plays Bad Bunny most (10 songs) and holds 4 songs each by 4 artists Octo's
            // smart radio links to him.
            "rest/search3"
                if query.get("u").map(String::as_str) == Some("carol")
                    && query.get("songOffset").map(String::as_str) == Some("0") =>
            {
                let mut rows: Vec<String> = (0..10)
                    .map(|i| {
                        format!(
                            r#"{{"id":"cb{i}","title":"Bunny {i}","artist":"Bad Bunny","artistId":"arPR","album":"Bunny Album {}","playCount":9}}"#,
                            i % 5
                        )
                    })
                    .collect();
                for artist in 0..4 {
                    for i in 0..4 {
                        rows.push(format!(
                            r#"{{"id":"cl{artist}-{i}","title":"Linked Song {artist} {i}","artist":"Linked {artist}","artistId":"arL{artist}","album":"Linked Album {artist} {i}","playCount":2}}"#
                        ));
                    }
                }
                ok(&format!(r#""searchResult3":{{"song":[{}]}}"#, rows.join(",")))
            }
            // dana plays Bad Bunny most (12 songs, 5 of them rated one star) and holds one song by
            // one artist Octo's smart radio links to him.
            "rest/search3"
                if query.get("u").map(String::as_str) == Some("dana")
                    && query.get("songOffset").map(String::as_str) == Some("0") =>
            {
                let mut rows: Vec<String> = (0..12)
                    .map(|i| {
                        let (id, rating) = if i < 5 { ("banned", 1) } else { ("fine", 0) };
                        format!(
                            r#"{{"id":"{id}{i}","title":"Bunny {i}","artist":"Bad Bunny","artistId":"arPR","album":"Bunny Album {i}","playCount":9,"userRating":{rating}}}"#
                        )
                    })
                    .collect();
                rows.push(
                    r#"{"id":"linked","title":"Linked Song","artist":"Linked 0","artistId":"arL0","album":"Linked Album","playCount":2}"#
                        .to_string(),
                );
                ok(&format!(r#""searchResult3":{{"song":[{}]}}"#, rows.join(",")))
            }
            // erin holds every one of carol's songs twice, the second copy a remaster, and twelve
            // more by an artist the smart radio does not link, rated one star.
            "rest/search3"
                if query.get("u").map(String::as_str) == Some("erin")
                    && query.get("songOffset").map(String::as_str) == Some("0") =>
            {
                let mut rows: Vec<String> = Vec::new();
                for (copy, mark) in [("", ""), ("-again", " (2011 Remaster)")] {
                    for i in 0..10 {
                        rows.push(format!(
                            r#"{{"id":"cb{i}{copy}","title":"Bunny {i}{mark}","artist":"Bad Bunny","artistId":"arPR","album":"Bunny Album {}{mark}","playCount":9}}"#,
                            i % 5
                        ));
                    }
                    for artist in 0..4 {
                        for i in 0..4 {
                            let rating = if i == 3 { 1 } else { 0 };
                            rows.push(format!(
                                r#"{{"id":"cl{artist}-{i}{copy}","title":"Linked Song {artist} {i}{mark}","artist":"Linked {artist}","artistId":"arL{artist}","album":"Linked Album {artist} {i}{mark}","playCount":2,"userRating":{rating}}}"#
                            ));
                        }
                    }
                }
                ok(&format!(r#""searchResult3":{{"song":[{}]}}"#, rows.join(",")))
            }
            // A listener's library as they see it, with their own plays and ratings: alice holds
            // 20 of the Rosalía songs and 20 of the Bad Bunny ones, bob only Bad Bunny's 25.
            "rest/search3" if query.get("songOffset").map(String::as_str) == Some("0") => {
                let alice = query.get("u").map(String::as_str) == Some("alice");
                let rows: Vec<String> = (0..60)
                    .filter(|i| if alice { (0..20).contains(i) || (30..50).contains(i) } else { (30..55).contains(i) })
                    .map(|i| {
                        let (artist, id, year) = if i < 30 {
                            ("Rosalía", "arES", 2001)
                        } else {
                            ("Bad Bunny", "arPR", 2019)
                        };
                        format!(
                            r#"{{"id":"c{i}","title":"Song {i}","artist":"{artist}","artistId":"{id}","year":{year},"playCount":2,"played":"2026-09-01T00:00:00Z","userRating":4}}"#
                        )
                    })
                    .collect();
                ok(&format!(r#""searchResult3":{{"song":[{}]}}"#, rows.join(",")))
            }
            // Last.fm: Bad Bunny is like Rosalía, and like an artist the library does not hold.
            "2.0" if query.get("method").map(String::as_str) == Some("artist.getsimilar") => {
                let artist = query.get("artist").cloned().unwrap_or_default();
                self.calls.lock().push(format!("similar {artist}"));
                if artist == "Bad Bunny" {
                    r#"{"similarartists":{"artist":[{"name":"Rosalía","match":"1"},{"name":"Not In The Library","match":"0.5"}]}}"#
                        .to_string()
                } else {
                    r#"{"similarartists":{"artist":[]}}"#.to_string()
                }
            }
            "rest/getArtists" => ok(
                r#""artists":{"index":[{"name":"B","artist":[{"id":"arPR","name":"Bad Bunny","musicBrainzId":""}]},{"name":"R","artist":[{"id":"arES","name":"Rosalía","musicBrainzId":"mb-es"}]}]}"#,
            ),
            _ => ok(""),
        };
        ResponseTemplate::new(200)
            .insert_header("Content-Type", "application/json")
            .set_body_string(body)
    }
}

struct Fixture {
    dir: TempDir,
    server: MockServer,
    navidrome: LibraryNavidrome,
}

async fn fixture() -> Fixture {
    let navidrome = LibraryNavidrome::default();
    let server = MockServer::builder().start().await;
    Mock::given(any())
        .respond_with(navidrome.clone())
        .mount(&server)
        .await;
    Fixture {
        dir: TempDir::new().unwrap(),
        server,
        navidrome,
    }
}

fn service(fixture: &Fixture, settings: GeneratedPlaylistSettings) -> Arc<GeneratedPlaylistService> {
    let store = Arc::new(SettingsStore::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            url: Some(fixture.server.uri()),
            ..Default::default()
        },
        generated_playlists: settings,
        ..Default::default()
    }));
    Arc::new(GeneratedPlaylistService::new(
        Some(fixture.dir.path().join("generated-playlists.json")),
        SubsonicProxyService::new(store.clone()),
        store,
    ))
}

fn auth() -> IndexMap<String, String> {
    [
        ("u", "alice"),
        ("t", "token"),
        ("s", "salt"),
        ("v", "1.16.1"),
        ("c", "test"),
        ("id", "not-for-navidrome"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect()
}

fn enabled() -> GeneratedPlaylistSettings {
    GeneratedPlaylistSettings {
        enabled: true,
        ..Default::default()
    }
}

#[tokio::test]
async fn list_counts_the_library_and_offers_what_clears_the_threshold() {
    let fixture = fixture().await;
    let service = service(&fixture, enabled());

    let mixes = service.list("alice", &auth()).await;

    let names: Vec<&str> = mixes.iter().map(|mix| mix.name.as_str()).collect();
    assert_eq!(names, ["Rock Mix", "1990s Mix"]);
    assert!(mixes.iter().all(|mix| mix.owner == "alice"));
    assert!(
        !fixture
            .navidrome
            .calls
            .lock()
            .iter()
            .any(|call| call.contains("id=not-for-navidrome"))
    );
    assert_eq!(service.find("alice", &mixes[0].id), Some(mixes[0].clone()));
    assert!(service.find("bob", &mixes[0].id).is_none());
}

#[tokio::test]
async fn list_while_fresh_does_not_count_again_and_survives_a_restart() {
    let fixture = fixture().await;
    service(&fixture, enabled()).list("alice", &auth()).await;
    service(&fixture, enabled()).list("alice", &auth()).await;

    let restarted = service(&fixture, enabled());
    let mixes = restarted.list("alice", &auth()).await;

    assert_eq!(fixture.navidrome.genre_calls(), 1);
    assert_eq!(mixes.len(), 2);
}

#[tokio::test]
async fn list_off_is_nothing() {
    let fixture = fixture().await;
    assert!(
        service(&fixture, GeneratedPlaylistSettings::default())
            .list("alice", &auth())
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn materialize_draws_from_the_genre_and_holds_still_for_the_period() {
    let fixture = fixture().await;
    let service = service(
        &fixture,
        GeneratedPlaylistSettings {
            enabled: true,
            track_count: 10,
            max_per_artist: 1,
            ..Default::default()
        },
    );
    let rock = service
        .list("alice", &auth())
        .await
        .into_iter()
        .find(|mix| mix.kind == "genre")
        .expect("the rock mix");

    let none = CancellationToken::new();
    let first = service.materialize("alice", &rock, &auth(), &none).await.unwrap();
    let second = service.materialize("alice", &rock, &auth(), &none).await.unwrap();

    assert_eq!(first.len(), 10);
    let mut artists: Vec<&str> = first
        .iter()
        .map(|song| song.get("artist").and_then(Node::as_str).unwrap())
        .collect();
    artists.sort();
    artists.dedup();
    assert_eq!(artists.len(), 10);
    let text = |songs: &[Node]| {
        songs
            .iter()
            .map(|song| song.to_json_string(false))
            .collect::<Vec<_>>()
    };
    assert_eq!(text(&first), text(&second));
    assert_eq!(
        fixture
            .navidrome
            .calls
            .lock()
            .iter()
            .filter(|call| call.starts_with("rest/getSongsByGenre"))
            .count(),
        1
    );
    assert_eq!(service.drawn("alice", &rock).map(|songs| songs.len()), Some(10));
}

fn ids(songs: &[Song]) -> Vec<String> {
    songs.iter().map(|song| song.id.clone()).collect()
}

#[tokio::test]
async fn blend_only_discovery_and_only_with_a_share() {
    let fixture = fixture().await;
    let songs: Vec<Song> = (0..10)
        .map(|i| Song {
            id: format!("st{i}"),
            artist: format!("A{i}"),
            title: format!("T{i}"),
            ..Default::default()
        })
        .collect();
    let discovery = LastFmRadioStation {
        id: "orStation".into(),
        kind: LastFmRadioStationKind::Discovery,
        changed_utc: Utc::now(),
        valid_until_utc: Utc::now() + TimeDelta::hours(6),
        ..Default::default()
    };
    let your_mix = LastFmRadioStation {
        id: "orMix".into(),
        kind: LastFmRadioStationKind::YourMix,
        changed_utc: Utc::now(),
        ..Default::default()
    };

    let none = service(&fixture, GeneratedPlaylistSettings::default());
    assert_eq!(
        ids(&none
            .blend_into_discovery("alice", &discovery, songs.clone(), &auth())
            .await),
        ids(&songs)
    );

    let shared = service(
        &fixture,
        GeneratedPlaylistSettings {
            new_share: 20,
            ..Default::default()
        },
    );
    assert_eq!(
        ids(&shared
            .blend_into_discovery("alice", &your_mix, songs.clone(), &auth())
            .await),
        ids(&songs)
    );
    let blended = shared
        .blend_into_discovery("alice", &discovery, songs.clone(), &auth())
        .await;
    assert_eq!(blended.iter().filter(|song| song.is_local).count(), 2);
}

/// The file written is the compact state document, a bad file is set aside as `.corrupt-<ticks>`,
/// and the query keeps the caller's credentials in their order.
#[tokio::test]
async fn the_state_file_is_written_and_a_bad_one_is_set_aside() {
    let fixture = fixture().await;
    let path = fixture.dir.path().join("generated-playlists.json");
    service(&fixture, enabled()).list("Alice", &auth()).await;
    let written = std::fs::read_to_string(&path).unwrap();
    assert!(written.starts_with(r#"{"Users":{"alice":{"Active":["genre:Rock","decade:1990"],"Counts":{"genre:Rock":40,"genre:Polka":3,"decade:1950":0"#), "{written}");

    let first = fixture.navidrome.calls.lock()[0].clone();
    assert_eq!(
        first,
        "rest/getGenres?u=alice&t=token&s=salt&v=1.16.1&c=test&f=json"
    );

    std::fs::write(&path, "not json").unwrap();
    let reloaded = service(&fixture, enabled());
    assert!(reloaded.find("alice", "og").is_none());
    let names: Vec<String> = std::fs::read_dir(fixture.dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        names
            .iter()
            .any(|name| name.starts_with("generated-playlists.json.corrupt-")),
        "{names:?}"
    );
}

/// What a client is told about a mix and its songs, and that a library MP3 is an MP3.
mod response {
    use chrono::TimeZone;
    use octo_core::settings::SubsonicSettings;
    use octo_subsonic::subsonic_response_builder::{ReplyKind, SubsonicResponseBuilder};
    use serde_json::Value;

    use super::*;
    use crate::services::soulseek::ExternalIdRegistry;
    use crate::services::subsonic::subsonic_response_builder::{
        SubsonicResponseBuilderExt, new_subsonic_response_builder,
    };

    fn builder() -> SubsonicResponseBuilder {
        new_subsonic_response_builder(
            Arc::new(ExternalIdRegistry::in_memory()),
            &SubsonicSettings::default(),
        )
    }

    fn mix() -> GeneratedPlaylist {
        GeneratedPlaylist {
            id: format!("og{}", "a".repeat(20)),
            key: "genre:Rock".into(),
            kind: "genre".into(),
            label: "Rock".into(),
            name: "Rock Mix".into(),
            owner: "alice".into(),
            pool_size: 40,
            period_start_utc: Utc.with_ymd_and_hms(2026, 9, 25, 0, 0, 0).unwrap(),
            period_end_utc: Utc.with_ymd_and_hms(2026, 9, 26, 0, 0, 0).unwrap(),
        }
    }

    fn entry() -> Node {
        Node::parse(
            r#"{"id":"lib1","title":"Track","artist":"Artist","duration":200,"playCount":3,"genres":[{"name":"Rock"}],"replayGain":{"trackGain":-6.1}}"#,
        )
        .unwrap()
    }

    #[test]
    fn row_is_read_only_and_owned_by_the_listener() {
        let fields = builder().generated_playlist_fields(
            &mix(),
            &GeneratedPlaylistSettings {
                track_count: 100,
                ..Default::default()
            },
        );

        assert_eq!(fields["name"], "Rock Mix");
        assert_eq!(fields["owner"], "alice");
        assert_eq!(fields["readonly"], true);
        assert_eq!(fields["songCount"], 40);
        let version = octo_media::cover::CoverBook::shipped().version;
        assert_eq!(
            fields["coverArt"],
            Value::String(format!("{}_{version}c40", mix().id))
        );
    }

    #[test]
    fn every_kind_of_row_says_its_group_and_only_made_for_you_and_liked_say_their_list() {
        let settings = GeneratedPlaylistSettings::default();
        let cases = [
            ("genre:Rock", "genre", "genre", None),
            ("decade:1990", "decade", "decade", None),
            ("year:1994", "year", "year", None),
            ("country:ES", "country", "country", None),
            ("artist:ar1", "artist", "artist", None),
            ("for:newReleases", "newReleases", "forYou", Some("newReleases")),
            ("for:rediscover", "rediscover", "forYou", Some("rediscover")),
            ("for:deepCuts", "deepCuts", "forYou", Some("deepCuts")),
            ("chart:popular", "chart", "chart", None),
        ];
        for (key, kind, group, list) in cases {
            let row = GeneratedPlaylist {
                key: key.into(),
                kind: kind.into(),
                ..mix()
            };
            let fields = builder().generated_playlist_fields(&row, &settings);
            assert_eq!(fields["octoGroup"], group, "{key}");
            assert_eq!(fields.get("octoList").and_then(Value::as_str), list, "{key}");

            let reply = builder().create_generated_playlist_response("xml", &row, &settings, &[entry()]);
            let xml = reply.text();
            assert!(xml.contains(&format!(r#"octoGroup="{group}""#)), "{key}: {xml}");
        }
        // An artist mix's row counts the songs stored for it, as a Made for you list does.
        let artist = GeneratedPlaylist {
            key: "artist:ar1".into(),
            kind: "artist".into(),
            pool_size: 150,
            ..mix()
        };
        assert_eq!(
            builder().generated_playlist_fields(&artist, &settings)["songCount"],
            150
        );
        assert_eq!(
            builder().generated_playlist_fields(
                &mix(),
                &GeneratedPlaylistSettings {
                    track_count: 10,
                    ..Default::default()
                }
            )["songCount"],
            10
        );
    }

    #[test]
    fn playlist_json_passes_navidromes_songs_through() {
        let reply = builder().create_generated_playlist_response(
            "json",
            &mix(),
            &GeneratedPlaylistSettings::default(),
            &[entry()],
        );
        assert_eq!(reply.kind, ReplyKind::Json);
        let document: Value = serde_json::from_str(&reply.text()).unwrap();
        let playlist = &document["subsonic-response"]["playlist"];

        assert_eq!(playlist["songCount"], 1);
        assert_eq!(playlist["duration"], 200);
        let song = &playlist["entry"][0];
        assert_eq!(song["id"], "lib1");
        assert_eq!(song["replayGain"]["trackGain"], -6.1);
    }

    #[test]
    fn playlist_xml_carries_every_scalar_as_an_attribute() {
        let reply = builder().create_generated_playlist_response(
            "xml",
            &mix(),
            &GeneratedPlaylistSettings::default(),
            &[entry()],
        );
        assert_eq!(reply.kind, ReplyKind::Content);
        let text = reply.text();
        let playlist = text.lines().nth(1).unwrap();
        let entry = text.lines().nth(2).unwrap();

        assert!(playlist.contains(r#"readonly="true""#), "{playlist}");
        assert!(entry.contains(r#"id="lib1""#), "{entry}");
        assert!(entry.contains(r#"duration="200""#), "{entry}");
        assert!(!entry.contains("genres="), "{entry}");
    }

    /// A strict client prepares its decoder from these; an MP3 declared as FLAC fails.
    #[test]
    fn convert_song_local_mp3_is_declared_as_mp3() {
        let mp3 = builder().convert_song_to_json(&Song {
            id: "l1".into(),
            artist: "A".into(),
            title: "T".into(),
            is_local: true,
            suffix: Some("MP3".into()),
            bit_rate: Some(320),
            duration: Some(100),
            ..Default::default()
        });
        let unknown = builder().convert_song_to_json(&Song {
            id: "l2".into(),
            artist: "A".into(),
            title: "T".into(),
            is_local: true,
            duration: Some(100),
            ..Default::default()
        });

        assert_eq!(mp3["suffix"], "mp3");
        assert_eq!(mp3["contentType"], "audio/mpeg");
        assert_eq!(mp3["bitRate"], 320);
        assert_eq!(unknown["suffix"], "flac");
        assert_eq!(unknown["bitRate"], 1411);
    }
}

// ---- Marks put on drawn lists ----------------------------------------------------------------

fn song_node(text: &str) -> Node {
    Node::parse(text).expect("JSON")
}

#[tokio::test]
async fn the_overlay_puts_hearts_on_library_songs_and_leaves_outside_songs_alone() {
    let fixture = fixture().await;
    let lists = service(&fixture, GeneratedPlaylistSettings::default());
    let mut songs = vec![
        song_node(r#"{"id":"a","title":"A","starred":"2026-01-01T00:00:00Z","userRating":2}"#),
        song_node(r#"{"id":"b","title":"B"}"#),
        song_node(r#"{"id":"x","title":"X","isExternal":true,"starred":"2026-02-02T00:00:00Z"}"#),
    ];
    let marks: MarksById = [(
        "b".to_string(),
        Marks {
            starred: Some("2026-10-09T10:00:00Z".into()),
            rating: Some(5),
        },
    )]
    .into_iter()
    .collect();

    lists.overlay("alice", &mut songs, &marks);

    // Unhearted since: the heart goes, and a rating nobody knows is left as drawn.
    assert!(songs[0].get("starred").is_none());
    assert_eq!(songs[0].get("userRating").and_then(node_i64), Some(2));
    assert_eq!(
        songs[1].get("starred").and_then(Node::as_str),
        Some("2026-10-09T10:00:00Z")
    );
    assert_eq!(songs[1].get("userRating").and_then(node_i64), Some(5));
    // Navidrome does not hold Octo's own hearts on outside songs.
    assert_eq!(
        songs[2].get("starred").and_then(Node::as_str),
        Some("2026-02-02T00:00:00Z")
    );
}

#[tokio::test]
async fn a_rating_set_through_octo_reaches_unhearted_songs_and_zero_clears_it() {
    let fixture = fixture().await;
    let lists = service(&fixture, GeneratedPlaylistSettings::default());
    let mut songs = vec![
        song_node(r#"{"id":"a","userRating":2}"#),
        song_node(r#"{"id":"b"}"#),
    ];

    lists.rated("alice", "a", 0);
    lists.rated("alice", "b", 3);
    lists.overlay("alice", &mut songs, &MarksById::new());

    assert!(songs[0].get("userRating").is_none());
    assert_eq!(songs[1].get("userRating").and_then(node_i64), Some(3));
    // Someone else's ratings are theirs.
    let mut bobs = vec![song_node(r#"{"id":"b"}"#)];
    lists.overlay("bob", &mut bobs, &MarksById::new());
    assert!(bobs[0].get("userRating").is_none());
}

#[tokio::test]
async fn a_rating_set_through_octo_lapses_after_a_minute() {
    let fixture = fixture().await;
    let lists = service(&fixture, GeneratedPlaylistSettings::default());
    lists.rated("alice", "b", 3);

    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(61)).await;
    let mut songs = vec![song_node(r#"{"id":"b"}"#)];
    lists.overlay("alice", &mut songs, &MarksById::new());

    assert!(songs[0].get("userRating").is_none());
}

#[tokio::test]
async fn a_fresh_read_that_disagrees_wins_over_a_rating_set_through_octo() {
    let fixture = fixture().await;
    let lists = service(&fixture, GeneratedPlaylistSettings::default());
    lists.rated("alice", "a", 4);
    // Read since: hearted, and unrated on Navidrome (which leaves a rating of 0 out).
    let marks: MarksById = [(
        "a".to_string(),
        Marks {
            starred: Some("2026-10-09T10:00:00Z".into()),
            rating: None,
        },
    )]
    .into_iter()
    .collect();
    let mut songs = vec![song_node(r#"{"id":"a"}"#)];

    lists.overlay("alice", &mut songs, &marks);

    assert!(songs[0].get("userRating").is_none());
}

// ---- Country mixes ---------------------------------------------------------------------------

/// MusicBrainz as a table, counting what it is asked.
#[derive(Default)]
struct Countries {
    asked: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl super::super::artist_country::CountrySource for Countries {
    async fn by_mbid(&self, mbid: &str) -> Option<String> {
        self.asked.lock().push(format!("id {mbid}"));
        Some(if mbid == "mb-es" { "ES" } else { "" }.to_string())
    }

    async fn by_name(&self, name: &str) -> Option<String> {
        self.asked.lock().push(format!("name {name}"));
        Some(if name == "Bad Bunny" { "PR" } else { "" }.to_string())
    }
}

fn country_service(
    fixture: &Fixture,
    settings: GeneratedPlaylistSettings,
    source: &Arc<Countries>,
) -> Arc<GeneratedPlaylistService> {
    use super::super::artist_country::{ArtistCountryLookup, CountryLibrary, CountrySource, STORE_FILE};
    let store = Arc::new(SettingsStore::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            url: Some(fixture.server.uri()),
            ..Default::default()
        },
        generated_playlists: settings,
        ..Default::default()
    }));
    let library = Arc::new(CountryLibrary::new(
        Arc::new(ArtistCountryLookup::new(
            Arc::clone(source) as Arc<dyn CountrySource>,
            Some(fixture.dir.path().join(STORE_FILE)),
        )),
        SubsonicProxyService::new(store.clone()),
        Arc::new(|| {
            Some(
                [
                    ("u", "admin"),
                    ("t", "t"),
                    ("s", "s"),
                    ("v", "1.16.1"),
                    ("c", "octo"),
                ]
                .into_iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
            )
        }),
    ));
    Arc::new(
        GeneratedPlaylistService::new(
            Some(fixture.dir.path().join("generated-playlists.json")),
            SubsonicProxyService::new(store.clone()),
            store,
        )
        .with_countries(library),
    )
}

fn countries_only() -> GeneratedPlaylistSettings {
    GeneratedPlaylistSettings {
        enabled: true,
        genres: false,
        decades: false,
        country_mixes: true,
        new_releases: false,
        rediscover: false,
        deep_cuts: false,
        track_count: 10,
        max_per_artist: 3,
        ..Default::default()
    }
}

/// The listener's mix names, once a background pass has made them (or after five seconds): the
/// listing that first shows some may have started the draws of others the pass added, so it
/// waits for those draws to end (at most five seconds) and lists once more.
async fn names_once_counted(service: &Arc<GeneratedPlaylistService>) -> Vec<String> {
    let names =
        |mixes: Vec<GeneratedPlaylist>| -> Vec<String> { mixes.into_iter().map(|mix| mix.name).collect() };
    for _ in 0..100 {
        if !names(service.list("alice", &auth()).await).is_empty() {
            let _ = tokio::time::timeout(Duration::from_secs(5), async {
                while service.draws.in_flight_count() > 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await;
            return names(service.list("alice", &auth()).await);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Vec::new()
}

#[tokio::test]
async fn country_mixes_come_from_where_the_artists_are_from_and_keep_the_artist_cap() {
    let fixture = fixture().await;
    let source = Arc::new(Countries::default());
    let service = country_service(&fixture, countries_only(), &source);

    let names = names_once_counted(&service).await;

    assert_eq!(names, ["Spain Mix", "Puerto Rico Mix"]);
    // Rosalía by her id, Bad Bunny and the unknown artist by name; each once.
    let mut asked = source.asked.lock().clone();
    asked.sort();
    assert_eq!(asked, ["id mb-es", "name Bad Bunny", "name Nobody Knows"]);
    // One walk as the admin, whoever asked.
    let calls = fixture.navidrome.calls.lock().clone();
    let walked = calls
        .iter()
        .filter(|call| call.starts_with("rest/search3") && call.contains("u=admin"))
        .count();
    assert_eq!(walked, 1);

    let spain = service
        .find("alice", &playlist_id("alice", "country:ES"))
        .expect("Spain Mix");
    assert_eq!(
        (spain.kind.as_str(), spain.label.as_str(), spain.pool_size),
        ("country", "Spain", 20)
    );
    let songs = service
        .materialize("alice", &spain, &auth(), &CancellationToken::new())
        .await
        .expect("drawn");
    // Every song is Rosalía's, so the artist cap of 3 is the mix.
    assert_eq!(songs.len(), 3);
    assert!(songs.iter().all(|song| str_of(song, "artist") == Some("Rosalía")));
    // The admin's own plays and hearts never reach a listener; the listener's own do.
    assert!(songs.iter().all(|song| {
        song.get("starred").is_none() && song.get("playCount").and_then(node_i64) == Some(2)
    }));
}

#[tokio::test]
async fn country_mixes_are_counted_and_drawn_from_the_listeners_own_songs_and_plays() {
    let fixture = fixture().await;
    let source = Arc::new(Countries::default());
    let service = country_service(&fixture, countries_only(), &source);
    names_once_counted(&service).await;

    // bob holds no Rosalía song, so he has no Spain Mix, and his Puerto Rico Mix counts his own.
    let mut bobs = Vec::new();
    for _ in 0..100 {
        bobs = service.list("bob", &bob()).await;
        if !bobs.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let bobs: Vec<(&str, i32)> = bobs
        .iter()
        .map(|mix| (mix.name.as_str(), mix.pool_size))
        .collect();
    assert_eq!(bobs, [("Puerto Rico Mix", 25)]);

    let spain = service
        .find("alice", &playlist_id("alice", "country:ES"))
        .expect("Spain Mix");
    let songs = service
        .materialize("alice", &spain, &auth(), &CancellationToken::new())
        .await
        .expect("drawn");
    assert!(!songs.is_empty());
    for song in &songs {
        let at: usize = str_of(song, "id").unwrap()[1..].parse().unwrap();
        assert!(at < 20, "not one of alice's songs: {song:?}");
        assert_eq!(song.get("playCount").and_then(node_i64), Some(2));
        assert_eq!(song.get("userRating").and_then(node_i64), Some(4));
        assert_eq!(str_of(song, "played"), Some("2026-09-01T00:00:00Z"));
    }
}

fn bob() -> IndexMap<String, String> {
    let mut auth = auth();
    auth.insert("u".into(), "bob".into());
    auth
}

#[tokio::test]
async fn only_the_countries_asked_for_get_a_mix() {
    let fixture = fixture().await;
    let source = Arc::new(Countries::default());
    let service = country_service(
        &fixture,
        GeneratedPlaylistSettings {
            countries: "pr".into(),
            ..countries_only()
        },
        &source,
    );

    assert_eq!(names_once_counted(&service).await, ["Puerto Rico Mix"]);
}

#[tokio::test]
async fn with_country_mixes_off_the_library_is_never_walked_and_musicbrainz_never_asked() {
    let fixture = fixture().await;
    let source = Arc::new(Countries::default());
    let service = country_service(&fixture, enabled(), &source);

    let names: Vec<String> = service
        .list("alice", &auth())
        .await
        .into_iter()
        .map(|mix| mix.name)
        .collect();
    tokio::time::sleep(Duration::from_millis(200)).await;

    assert_eq!(names, ["Rock Mix", "1990s Mix"]);
    assert!(source.asked.lock().is_empty());
    assert!(
        !fixture
            .navidrome
            .calls
            .lock()
            .iter()
            .any(|call| call.contains("u=admin") || call.starts_with("rest/getArtists"))
    );
    assert!(!fixture.dir.path().join("artist-countries.json").exists());
}

// ---- Year and artist mixes ------------------------------------------------------------------

fn years_only() -> GeneratedPlaylistSettings {
    GeneratedPlaylistSettings {
        enabled: true,
        genres: false,
        decades: false,
        years: true,
        new_releases: false,
        rediscover: false,
        deep_cuts: false,
        track_count: 10,
        ..Default::default()
    }
}

fn artists_only(count: i32) -> GeneratedPlaylistSettings {
    GeneratedPlaylistSettings {
        years: false,
        artists: true,
        artist_count: count,
        ..years_only()
    }
}

/// [`service`] with Last.fm at the stand-in, under a key.
fn service_with_last_fm(
    fixture: &Fixture,
    settings: GeneratedPlaylistSettings,
) -> Arc<GeneratedPlaylistService> {
    let store = Arc::new(SettingsStore::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            url: Some(fixture.server.uri()),
            ..Default::default()
        },
        last_fm: octo_core::settings::LastFmSettings {
            api_key: "lastfm-key".into(),
            ..Default::default()
        },
        generated_playlists: settings,
        ..Default::default()
    }));
    let last_fm = Arc::new(LastFmService::with_base_url(
        store.clone(),
        &format!("{}/2.0/", fixture.server.uri()),
    ));
    Arc::new(
        GeneratedPlaylistService::new(
            Some(fixture.dir.path().join("generated-playlists.json")),
            SubsonicProxyService::new(store.clone()),
            store,
        )
        .with_last_fm(last_fm),
    )
}

/// How many times the listener's library was walked.
fn walks(fixture: &Fixture) -> usize {
    fixture
        .navidrome
        .calls
        .lock()
        .iter()
        .filter(|call| call.starts_with("rest/search3") && call.contains("songOffset=0"))
        .count()
}

#[tokio::test]
async fn year_mixes_are_counted_from_one_walk_and_drawn_from_their_year() {
    let fixture = fixture().await;
    let service = service(&fixture, years_only());

    let mixes = service.list("alice", &auth()).await;

    // 20 songs each: the newer year first.
    let shown: Vec<(&str, &str, &str, i32)> = mixes
        .iter()
        .map(|mix| {
            (
                mix.name.as_str(),
                mix.kind.as_str(),
                mix.label.as_str(),
                mix.pool_size,
            )
        })
        .collect();
    assert_eq!(
        shown,
        [("2019 Mix", "year", "2019", 20), ("2001 Mix", "year", "2001", 20)]
    );
    assert_eq!(walks(&fixture), 1);
    assert_eq!(fixture.navidrome.genre_calls(), 0);
    // Each year mix was drawn once, from its own year, when the pools were rebuilt.
    let asked = |fixture: &Fixture| -> Vec<String> {
        fixture
            .navidrome
            .calls
            .lock()
            .iter()
            .filter(|call| call.starts_with("rest/getRandomSongs"))
            .cloned()
            .collect()
    };
    let drawn = asked(&fixture);
    assert_eq!(drawn.len(), 2, "{drawn:?}");
    for year in ["2019", "2001"] {
        assert!(
            drawn
                .iter()
                .any(|call| call.contains(&format!("fromYear={year}"))
                    && call.contains(&format!("toYear={year}"))),
            "{drawn:?}"
        );
    }

    let songs = service
        .materialize("alice", &mixes[0], &auth(), &CancellationToken::new())
        .await
        .expect("drawn");
    assert_eq!(songs.len(), 10);
    assert_eq!(asked(&fixture), drawn, "the read is the kept draw");
}

#[tokio::test]
async fn year_mixes_off_never_walk_the_library() {
    let fixture = fixture().await;
    let service = service(
        &fixture,
        GeneratedPlaylistSettings {
            years: false,
            genres: true,
            ..years_only()
        },
    );

    let names: Vec<String> = service
        .list("alice", &auth())
        .await
        .into_iter()
        .map(|mix| mix.name)
        .collect();

    assert_eq!(names, ["Rock Mix"]);
    assert_eq!(walks(&fixture), 0);
}

#[tokio::test]
async fn an_artist_mix_without_last_fm_is_the_artists_own_songs_past_the_artist_cap() {
    let fixture = fixture().await;
    let service = service(&fixture, artists_only(1));

    let mixes = service.list("alice", &auth()).await;

    // Rosalía and Bad Bunny tie on plays; Bad Bunny is first by name.
    assert_eq!(mixes.len(), 1, "{mixes:?}");
    let mix = &mixes[0];
    assert_eq!(
        (
            mix.name.as_str(),
            mix.kind.as_str(),
            mix.key.as_str(),
            mix.pool_size
        ),
        ("Bad Bunny Mix", "artist", "artist:arPR", 10)
    );
    assert_eq!(mix.id, playlist_id("alice", "artist:arPR"));
    let songs = service
        .materialize("alice", mix, &auth(), &CancellationToken::new())
        .await
        .expect("drawn");
    // Ten of his songs, though the artist cap is 3.
    assert_eq!(songs.len(), 10);
    assert!(
        songs
            .iter()
            .all(|song| str_of(song, "artist") == Some("Bad Bunny"))
    );
    // Stored with the mix, so a read asks Navidrome for nothing and the cover sees the same.
    assert_eq!(service.drawn("alice", mix).map(|songs| songs.len()), Some(10));
    assert_eq!(walks(&fixture), 1);
    assert!(
        !fixture
            .navidrome
            .calls
            .lock()
            .iter()
            .any(|call| call.starts_with("similar"))
    );
}

#[tokio::test]
async fn an_artist_mix_is_half_the_artist_and_half_the_artists_last_fm_calls_like_them() {
    let fixture = fixture().await;
    let service = service_with_last_fm(&fixture, artists_only(1));

    let mixes = service.list("alice", &auth()).await;
    let mix = mixes.first().expect("Bad Bunny Mix");
    let songs = service
        .materialize("alice", mix, &auth(), &CancellationToken::new())
        .await
        .expect("drawn");

    let count = |artist: &str| {
        songs
            .iter()
            .filter(|song| str_of(song, "artist") == Some(artist))
            .count()
    };
    // Half of 10 would be 5 of Rosalía's, but the artist cap of 3 holds her to 3; Bad Bunny
    // fills the rest.
    assert_eq!((count("Bad Bunny"), count("Rosalía")), (7, 3));
    // Rosalía's songs are alice's own, with her plays.
    assert!(
        songs
            .iter()
            .all(|song| song.get("playCount").and_then(node_i64) == Some(2))
    );
    assert_eq!(
        fixture
            .navidrome
            .calls
            .lock()
            .iter()
            .filter(|call| call.starts_with("similar"))
            .cloned()
            .collect::<Vec<_>>(),
        ["similar Bad Bunny"]
    );
}

/// [`service`] with Octo's own radio over a graph where Bad Bunny and Rosalía are linked.
fn service_with_smart_radio(
    fixture: &Fixture,
    settings: GeneratedPlaylistSettings,
) -> (Arc<GeneratedPlaylistService>, Arc<LibraryRadio>) {
    use crate::services::radio::open_music_graph_store::OpenMusicGraphStore;
    use crate::services::radio::open_music_graph_store::test_support::{
        TestArtistSpec, build_test_octograph_v1,
    };
    let linked = |name| TestArtistSpec {
        name,
        mbid: None,
        era_year: 2018,
        users: 100,
        similar: &[],
    };
    let artists = [
        TestArtistSpec {
            name: "Bad Bunny",
            mbid: None,
            era_year: 2018,
            users: 100,
            similar: &[
                ("Rosalía", 60000),
                ("Linked 0", 58000),
                ("Linked 1", 56000),
                ("Linked 2", 54000),
                ("Linked 3", 52000),
            ],
        },
        TestArtistSpec {
            name: "Rosalía",
            mbid: None,
            era_year: 2018,
            users: 100,
            similar: &[("Bad Bunny", 60000)],
        },
        linked("Linked 0"),
        linked("Linked 1"),
        linked("Linked 2"),
        linked("Linked 3"),
    ];
    let graph = Arc::new(OpenMusicGraphStore::new(fixture.dir.path().join("graph")));
    graph
        .install_snapshot_bytes(&build_test_octograph_v1(1_796_000_000, &artists, &[], &[]))
        .expect("the test graph mounts");
    let store = Arc::new(SettingsStore::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            url: Some(fixture.server.uri()),
            ..Default::default()
        },
        generated_playlists: settings,
        ..Default::default()
    }));
    let radio = Arc::new(LibraryRadio::new(graph, store.clone()));
    let service = GeneratedPlaylistService::new(
        Some(fixture.dir.path().join("generated-playlists.json")),
        SubsonicProxyService::new(store.clone()),
        store,
    )
    .with_library_radio(Arc::clone(&radio));
    (Arc::new(service), radio)
}

#[tokio::test]
async fn an_artist_mix_without_last_fm_takes_the_artists_like_it_from_octos_smart_radio() {
    let fixture = fixture().await;
    let (service, radio) = service_with_smart_radio(&fixture, artists_only(1));

    let mixes = service.list("alice", &auth()).await;
    let mix = mixes.first().expect("Bad Bunny Mix");
    let songs = service
        .materialize("alice", mix, &auth(), &CancellationToken::new())
        .await
        .expect("drawn");

    let count = |artist: &str| {
        songs
            .iter()
            .filter(|song| str_of(song, "artist") == Some(artist))
            .count()
    };
    // alice holds one artist the smart radio links to Bad Bunny: Rosalía, 3 at most (the artist
    // cap). Too few to stand alone, so his own songs fill the mix to ten, hers spread through.
    assert_eq!((count("Bad Bunny"), count("Rosalía")), (7, 3));
    let rosalia: Vec<usize> = songs
        .iter()
        .enumerate()
        .filter(|(_, song)| str_of(song, "artist") == Some("Rosalía"))
        .map(|(at, _)| at + 1)
        .collect();
    assert_eq!(rosalia, [4, 7, 10]);
    assert!(
        !fixture
            .navidrome
            .calls
            .lock()
            .iter()
            .any(|call| call.starts_with("similar"))
    );
    assert!(
        radio.index("alice", chrono::Utc::now()).is_some(),
        "the walk is kept for alice's radio"
    );
}

// The artist's own songs that fill a short mix leave out the ones the listener rated one star.
#[tokio::test]
async fn an_artist_mix_filled_with_the_artists_own_songs_leaves_out_the_one_star_ones() {
    let fixture = fixture().await;
    let (service, _radio) = service_with_smart_radio(&fixture, artists_only(1));

    let songs = mix_of(&service, "dana").await;

    let mut ids: Vec<&str> = songs.iter().filter_map(|song| str_of(song, "id")).collect();
    ids.sort_unstable();
    assert_eq!(
        ids,
        [
            "fine10", "fine11", "fine5", "fine6", "fine7", "fine8", "fine9", "linked"
        ]
    );
}

fn carol_auth() -> IndexMap<String, String> {
    auth_of("carol")
}

fn auth_of(listener: &str) -> IndexMap<String, String> {
    let mut auth = auth();
    auth.insert("u".into(), listener.into());
    auth
}

/// carol's Bad Bunny Mix, drawn for this period.
async fn carols_mix(service: &Arc<GeneratedPlaylistService>) -> Vec<Node> {
    mix_of(service, "carol").await
}

async fn mix_of(service: &Arc<GeneratedPlaylistService>, listener: &str) -> Vec<Node> {
    let auth = auth_of(listener);
    let mixes = service.list(listener, &auth).await;
    let mix = mixes.first().expect("Bad Bunny Mix");
    assert_eq!(mix.name, "Bad Bunny Mix");
    service
        .materialize(listener, mix, &auth, &CancellationToken::new())
        .await
        .expect("drawn")
}

#[tokio::test]
async fn an_artist_mix_octos_smart_radio_draws_peppers_the_artist_among_the_ones_linked_to_them() {
    let fixture = fixture().await;
    let (service, _radio) = service_with_smart_radio(&fixture, artists_only(1));

    let songs = carols_mix(&service).await;

    let artists: Vec<&str> = songs
        .iter()
        .map(|song| str_of(song, "artist").unwrap_or(""))
        .collect();
    assert_eq!(songs.len(), 10, "{artists:?}");
    let bunny: Vec<usize> = artists
        .iter()
        .enumerate()
        .filter(|(_, artist)| **artist == "Bad Bunny")
        .map(|(slot, _)| slot + 1)
        .collect();
    assert_eq!(bunny, [5, 10], "{artists:?}");
    assert!(artists.windows(2).all(|pair| pair[0] != pair[1]), "{artists:?}");
    for linked in 0..4 {
        let name = format!("Linked {linked}");
        assert!(
            artists.iter().filter(|artist| **artist == name).count() <= 3,
            "{artists:?}"
        );
    }
    assert!(
        songs
            .iter()
            .all(|song| str_of(song, "id").is_some_and(|id| id.starts_with('c')))
    );
}

// Twenty songs asked of carol's library, which holds four linked artists at three songs each: the
// smart radio's short draw is topped up with Bad Bunny to a third of the mix, never back to back.
#[tokio::test]
async fn an_artist_mix_the_smart_radio_draws_short_is_topped_up_with_the_artist_to_a_third() {
    let fixture = fixture().await;
    let settings = GeneratedPlaylistSettings {
        track_count: 20,
        ..artists_only(1)
    };
    let (service, _radio) = service_with_smart_radio(&fixture, settings);

    let songs = carols_mix(&service).await;

    let bunny: Vec<bool> = songs
        .iter()
        .map(|song| str_of(song, "artist") == Some("Bad Bunny"))
        .collect();
    assert_eq!(songs.len(), 18);
    assert_eq!(bunny.iter().filter(|his| **his).count(), 6);
    assert!(bunny.windows(2).all(|pair| !(pair[0] && pair[1])), "{bunny:?}");
}

// erin's library holds each song twice: whichever way her mix is filled, each plays once, and
// none she rated one star plays.
#[tokio::test]
async fn an_artist_mix_holds_one_copy_of_a_song_and_none_rated_one_star() {
    for track_count in [10, 20, 50] {
        let fixture = fixture().await;
        let settings = GeneratedPlaylistSettings {
            track_count,
            max_per_artist: 8,
            ..artists_only(1)
        };
        let (service, _radio) = service_with_smart_radio(&fixture, settings);

        let songs = mix_of(&service, "erin").await;

        assert!(songs.len() >= 10, "{track_count}: {}", songs.len());
        assert_eq!(
            SongNames::of(&songs).len(),
            songs.len(),
            "one copy of each: {songs:?}"
        );
        assert!(
            !songs
                .iter()
                .any(|song| song.get("userRating").and_then(node_i64) == Some(1)),
            "{songs:?}"
        );
    }
}

// erin rated four songs one star after her index was built: the mix reads the rating her library
// gives now.
#[tokio::test]
async fn a_song_rated_one_star_since_the_index_was_built_is_out_of_the_mix() {
    let fixture = fixture().await;
    let (service, radio) = service_with_smart_radio(&fixture, artists_only(1));
    let view = radio.graph().expect("mounted");
    let rows: Vec<IndexRow> = (0..4)
        .flat_map(|artist| [2, 3].map(|i| (artist, i)))
        .map(|(artist, i)| IndexRow {
            id: format!("cl{artist}-{i}"),
            title: format!("Linked Song {artist} {i}"),
            artist: format!("Linked {artist}"),
            album: format!("Linked Album {artist} {i}"),
            duration: Some(200),
            ..Default::default()
        })
        .collect();
    let now = chrono::Utc::now();
    let links = Arc::new(view.links().expect("the links load"));
    radio.install(
        "erin",
        Arc::new(LibraryIndex::build(rows, false, &[], &view, links, 0, now)),
        now,
        Builder::Radio,
    );

    let songs = mix_of(&service, "erin").await;

    let ids: Vec<&str> = songs.iter().filter_map(|song| str_of(song, "id")).collect();
    assert!(
        ids.iter().any(|id| id.starts_with("cl") && id.ends_with("-2")),
        "{ids:?}"
    );
    assert!(!ids.iter().any(|id| id.ends_with("-3")), "{ids:?}");
}

// A mix reads carol's index as it finds it: the last time her radio used it stands.
#[tokio::test]
async fn an_artist_mix_is_no_use_of_the_listeners_radio_index() {
    let fixture = fixture().await;
    let (service, radio) = service_with_smart_radio(&fixture, artists_only(1));
    let view = radio.graph().expect("mounted");
    let used = chrono::Utc::now() - chrono::TimeDelta::hours(2);
    let rows = vec![IndexRow {
        id: "cl0-0".into(),
        title: "Linked Song 0 0".into(),
        artist: "Linked 0".into(),
        ..Default::default()
    }];
    let links = Arc::new(view.links().expect("the links load"));
    radio.install(
        "carol",
        Arc::new(LibraryIndex::build(rows, false, &[], &view, links, 0, used)),
        used,
        Builder::Radio,
    );

    carols_mix(&service).await;

    assert_eq!(radio.last_used("carol"), Some(used));
}

// A newer graph is mounted while carol's mix waits for the build slot: her index is built over
// it, and the mix reads that graph too.
#[tokio::test]
async fn an_artist_mix_reads_the_graph_its_index_was_built_over() {
    use crate::services::radio::open_music_graph_store::test_support::{
        TestArtistSpec, build_test_octograph_v1,
    };
    let fixture = fixture().await;
    let (service, radio) = service_with_smart_radio(&fixture, artists_only(1));
    let library = [Node::parse(
        r#"{"id":"cl0-0","title":"Linked Song 0 0","artist":"Linked 0","album":"A","duration":200}"#,
    )
    .unwrap()];
    let slot = radio.begin_build().expect("the slot is free");
    let auth = carol_auth();
    let cancel = CancellationToken::new();
    let asked = service.own_radio_index("carol", &library, &auth, 0, &cancel);
    tokio::pin!(asked);
    assert!(futures::poll!(&mut asked).is_pending());
    let newer = [TestArtistSpec {
        name: "Linked 0",
        mbid: None,
        era_year: 2018,
        users: 100,
        similar: &[],
    }];
    radio
        .graph_store()
        .install_snapshot_bytes(&build_test_octograph_v1(1_796_000_001, &newer, &[], &[]))
        .expect("the newer graph mounts");
    drop(slot);

    let (graph, index) = asked.await.expect("an index");
    assert_eq!(graph.sha256(), index.graph_sha256());
}

#[tokio::test]
async fn an_artist_mix_whose_radio_picks_left_the_library_is_drawn_from_the_library() {
    let fixture = fixture().await;
    let (service, radio) = service_with_smart_radio(&fixture, artists_only(1));
    let view = radio.graph().expect("mounted");
    let gone: Vec<IndexRow> = (0..4)
        .flat_map(|artist| {
            (0..4).map(move |i| IndexRow {
                id: format!("gone{artist}-{i}"),
                title: format!("Gone {artist} {i}"),
                artist: format!("Linked {artist}"),
                album: format!("Gone Album {artist} {i}"),
                duration: Some(200),
                ..Default::default()
            })
        })
        .collect();
    let now = chrono::Utc::now();
    radio.install(
        "carol",
        Arc::new(LibraryIndex::build(
            gone,
            false,
            &[],
            &view,
            Arc::new(view.links().expect("the links load")),
            0,
            now,
        )),
        now,
        Builder::Radio,
    );

    let songs = carols_mix(&service).await;

    assert!(!songs.is_empty(), "the mix is drawn from what the library holds");
    assert!(
        songs
            .iter()
            .all(|song| str_of(song, "id").is_some_and(|id| id.starts_with('c')))
    );
}

#[tokio::test]
async fn a_library_too_big_for_the_mix_walk_starts_its_radios_own_walk() {
    let fixture = fixture().await;
    let (service, radio) = service_with_smart_radio(&fixture, artists_only(1));
    let song = Node::parse(r#"{"id":"x"}"#).unwrap();
    let pages = usize::try_from(MAX_WALK_PAGES).unwrap() * usize::try_from(POOL_PAGE).unwrap();
    let big = vec![song; pages];

    let index = service
        .own_radio_index("carol", &big, &carol_auth(), 0, &CancellationToken::new())
        .await;

    assert!(index.is_none(), "nothing to draw from this time");
    tokio::time::timeout(Duration::from_secs(30), async {
        while radio.index("carol", chrono::Utc::now()).is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("carol's radio walk builds her index for the next refresh");
    assert_eq!(radio.walks_started(), 1);
}

#[test]
fn only_a_walk_that_ended_before_its_last_page_read_the_whole_library() {
    let song = Node::parse(r#"{"id":"x"}"#).unwrap();
    let pages = usize::try_from(MAX_WALK_PAGES).unwrap() * usize::try_from(POOL_PAGE).unwrap();
    assert!(walk_finished(&vec![song.clone(); pages - 1]));
    assert!(!walk_finished(&vec![song; pages]), "it stopped at its page cap");
}

#[tokio::test]
async fn artist_mixes_survive_a_restart_and_keep_when_they_began() {
    let fixture = fixture().await;
    let first = service(&fixture, artists_only(2));
    let names: Vec<String> = first
        .list("alice", &auth())
        .await
        .into_iter()
        .map(|mix| mix.name)
        .collect();
    assert_eq!(names, ["Bad Bunny Mix", "Rosalía Mix"]);
    let saved = std::fs::read_to_string(fixture.dir.path().join("generated-playlists.json")).expect("saved");
    assert!(
        saved.contains(r#""ArtistMixes":{"artist:arPR":{"Name":"Bad Bunny","Since":"#),
        "{saved}"
    );

    let restarted = service(&fixture, artists_only(2));
    let names: Vec<String> = restarted
        .list("alice", &auth())
        .await
        .into_iter()
        .map(|mix| mix.name)
        .collect();
    assert_eq!(names, ["Bad Bunny Mix", "Rosalía Mix"]);
    assert_eq!(walks(&fixture), 1);
}

// ---- Draws (kept per listener, mix and period) ----------------------------------------------

/// The Rock Mix under its own id, for this period: each id is a draw of its own.
fn rock_under(number: usize) -> GeneratedPlaylist {
    let hours = enabled().effective_refresh_hours();
    let start = DateTime::UNIX_EPOCH + TimeDelta::hours(period_index(Utc::now(), hours) * i64::from(hours));
    GeneratedPlaylist {
        id: format!("ogRock{number}"),
        key: "genre:Rock".into(),
        kind: "genre".into(),
        label: "Rock".into(),
        name: "Rock Mix".into(),
        owner: "alice".into(),
        pool_size: 40,
        period_start_utc: start,
        period_end_utc: start + TimeDelta::hours(i64::from(hours)),
    }
}

fn texts(songs: &[Node]) -> Vec<String> {
    songs.iter().map(|song| song.to_json_string(false)).collect()
}

fn genre_reads(fixture: &Fixture) -> usize {
    fixture
        .navidrome
        .calls
        .lock()
        .iter()
        .filter(|call| call.starts_with("rest/getSongsByGenre"))
        .count()
}

/// A draw Navidrome does not answer keeps nothing: the mix stays off the list (never a count
/// beside nothing), a read of it has no songs, and once Navidrome answers its draw is kept and
/// listed.
#[tokio::test]
async fn a_failed_draw_keeps_nothing_and_the_mix_stays_off_the_list() {
    let fixture = fixture().await;
    fixture
        .navidrome
        .failing
        .lock()
        .push("rest/getSongsByGenre".into());
    let service = service(&fixture, enabled());

    let names: Vec<String> = service
        .list("alice", &auth())
        .await
        .into_iter()
        .map(|mix| mix.name)
        .collect();
    assert_eq!(names, ["1990s Mix"]);
    let rock = service
        .find("alice", &playlist_id("alice", "genre:Rock"))
        .expect("alice has a Rock Mix, not drawn yet");
    assert!(service.drawn("alice", &rock).is_none());
    let none = CancellationToken::new();
    assert!(
        service
            .materialize("alice", &rock, &auth(), &none)
            .await
            .expect("an answer")
            .is_empty()
    );
    assert!(service.drawn("alice", &rock).is_none(), "nothing kept");

    fixture.navidrome.failing.lock().clear();
    assert!(
        !service
            .materialize("alice", &rock, &auth(), &none)
            .await
            .expect("drawn")
            .is_empty()
    );
    let names: Vec<String> = service
        .list("alice", &auth())
        .await
        .into_iter()
        .map(|mix| mix.name)
        .collect();
    assert_eq!(names, ["Rock Mix", "1990s Mix"]);
}

/// After a restart the kept draws list at once, with the same songs, and nothing is asked of
/// Navidrome.
#[tokio::test]
async fn a_restart_lists_the_kept_draws_and_asks_navidrome_nothing() {
    let fixture = fixture().await;
    let first = service(&fixture, enabled());
    let mixes = first.list("alice", &auth()).await;
    let rock = mixes
        .iter()
        .find(|mix| mix.kind == "genre")
        .expect("the Rock Mix")
        .clone();
    let drawn = first.drawn("alice", &rock).expect("drawn at the refresh");
    let asked = fixture.navidrome.calls.lock().len();
    assert!(fixture.dir.path().join("mix-draws.json").is_file());

    let restarted = service(&fixture, enabled());
    assert_eq!(restarted.current_lists("alice"), mixes);
    assert_eq!(
        texts(&restarted.drawn("alice", &rock).expect("kept on disk")),
        texts(&drawn)
    );
    let none = CancellationToken::new();
    let read = restarted
        .materialize("alice", &rock, &auth(), &none)
        .await
        .expect("read");
    assert_eq!(texts(&read), texts(&drawn));
    assert_eq!(
        fixture.navidrome.calls.lock().len(),
        asked,
        "nothing asked of Navidrome"
    );
}

/// Five draws at once: three hold their permits at the test gate, two wait for one; no more
/// than three ever read Navidrome together.
#[tokio::test]
async fn at_most_three_draws_read_navidrome_at_once() {
    let fixture = fixture().await;
    let service = service(&fixture, enabled());
    let gate = service.hold_draws();
    let draws: Vec<_> = (0..5)
        .map(|number| {
            let service = Arc::clone(&service);
            tokio::spawn(async move {
                service
                    .materialize("alice", &rock_under(number), &auth(), &CancellationToken::new())
                    .await
            })
        })
        .collect();
    tokio::time::timeout(Duration::from_secs(5), gate.until_running(3))
        .await
        .expect("three draws hold their permits");
    gate.open();
    for draw in draws {
        assert!(!draw.await.expect("joined").expect("drawn").is_empty());
    }
    assert_eq!(gate.most(), 3);
}

/// getPlaylist and the mix's cover both read through `materialize`: a reader that comes while
/// the draw runs joins it, and Navidrome is asked once.
#[tokio::test]
async fn two_readers_of_an_undrawn_mix_share_one_draw() {
    let fixture = fixture().await;
    let service = service(&fixture, enabled());
    let gate = service.hold_draws();
    let mix = rock_under(0);
    let key = format!("draw|{}", draw_key("alice", &mix));
    let read = |service: &Arc<GeneratedPlaylistService>| {
        let (service, mix) = (Arc::clone(service), mix.clone());
        tokio::spawn(async move {
            service
                .materialize("alice", &mix, &auth(), &CancellationToken::new())
                .await
        })
    };
    let playlist = read(&service);
    tokio::time::timeout(Duration::from_secs(5), gate.until_running(1))
        .await
        .expect("the draw holds its permit");
    let cover = read(&service);
    tokio::time::timeout(Duration::from_secs(5), async {
        while service.draws.join_count(&key) < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the cover joins the draw");
    gate.open();
    let playlist = playlist.await.expect("joined").expect("drawn");
    let cover = cover.await.expect("joined").expect("drawn");
    assert_eq!(texts(&playlist), texts(&cover));
    assert_eq!(genre_reads(&fixture), 1);
}

/// Each draw kept tells the hook once; a draw that keeps nothing tells it nothing. The test waits
/// on the draw's end, never on a timer.
#[tokio::test]
async fn each_kept_draw_tells_the_hook_and_one_that_keeps_nothing_does_not() {
    let fixture = fixture().await;
    let service = service(&fixture, enabled());
    let told = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&told);
    service.on_late_draw(Arc::new(move |user: &str, list: &str| {
        seen.lock().push(format!("{user} {list}"))
    }));
    let none = CancellationToken::new();

    fixture
        .navidrome
        .failing
        .lock()
        .push("rest/getSongsByGenre".into());
    assert!(
        service
            .materialize("alice", &rock_under(0), &auth(), &none)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(told.lock().is_empty());

    fixture.navidrome.failing.lock().clear();
    let gate = service.hold_draws();
    gate.open();
    let drawing = {
        let service = Arc::clone(&service);
        tokio::spawn(async move {
            service
                .materialize("alice", &rock_under(0), &auth(), &CancellationToken::new())
                .await
        })
    };
    tokio::time::timeout(Duration::from_secs(5), gate.until(|| !told.lock().is_empty()))
        .await
        .expect("the draw ends and is kept");
    drawing.await.expect("joined").expect("drawn");
    service
        .materialize("alice", &rock_under(0), &auth(), &none)
        .await
        .unwrap();
    assert_eq!(
        *told.lock(),
        ["alice ogRock0"],
        "told once: the second read is the kept draw"
    );
}

/// A mix whose draw failed is not drawn again by listings, however many, even once Navidrome
/// answers; the next refresh (the pool rebuild) clears the mark and draws it.
#[tokio::test]
async fn a_failed_draw_waits_for_the_next_refresh_never_a_listing() {
    let fixture = fixture().await;
    fixture
        .navidrome
        .failing
        .lock()
        .push("rest/getSongsByGenre".into());
    let service = service(&fixture, enabled());
    let names =
        |mixes: Vec<GeneratedPlaylist>| -> Vec<String> { mixes.into_iter().map(|mix| mix.name).collect() };

    assert_eq!(names(service.list("alice", &auth()).await), ["1990s Mix"]);
    assert_eq!(service.draws.in_flight_count(), 0, "the listing started no draw");
    assert_eq!(genre_reads(&fixture), 1, "the refresh drew the Rock Mix once");
    fixture.navidrome.failing.lock().clear();
    for _ in 0..10 {
        assert_eq!(names(service.list("alice", &auth()).await), ["1990s Mix"]);
        assert_eq!(
            service.draws.in_flight_count(),
            0,
            "no listing starts a draw of it"
        );
    }
    assert_eq!(genre_reads(&fixture), 1, "no listing drew it again");

    assert!(
        service
            .refresh("alice", &auth(), &CancellationToken::new())
            .await
            .expect("refreshed")
    );
    assert_eq!(genre_reads(&fixture), 2, "the refresh drew it again");
    assert_eq!(
        names(service.list("alice", &auth()).await),
        ["Rock Mix", "1990s Mix"]
    );
}

/// A draw's deadline runs from its permit: three draws held at the gate past the deadline are
/// stopped (and not marked failed), and the two that waited for a permit meanwhile start their
/// own deadline and are kept. The clock is paused only while the three are held, so the stand-in
/// Navidrome's answers never move it.
#[tokio::test]
async fn a_draws_deadline_starts_when_it_holds_its_permit() {
    let fixture = fixture().await;
    let service = service(&fixture, enabled());
    let gate = service.hold_draws();
    let draws: Vec<_> = (0..5)
        .map(|number| {
            let service = Arc::clone(&service);
            tokio::spawn(async move {
                service
                    .materialize("alice", &rock_under(number), &auth(), &CancellationToken::new())
                    .await
            })
        })
        .collect();
    tokio::time::timeout(Duration::from_secs(5), gate.until_running(3))
        .await
        .expect("three draws hold their permits");
    tokio::time::pause();
    tokio::time::advance(REFRESH_DEADLINE + Duration::from_secs(1)).await;
    // The three deadlines that came due run (they were woken before the gate opens, and the
    // test runtime runs woken tasks in order) before any held draw goes on.
    tokio::task::yield_now().await;
    tokio::time::resume();
    gate.open();
    let mut kept = 0;
    for draw in draws {
        if draw.await.expect("joined").is_ok_and(|songs| !songs.is_empty()) {
            kept += 1;
        }
    }
    assert_eq!(kept, 2, "the two that waited for a permit are kept");
    let held = (0..5)
        .filter(|number| service.drawn("alice", &rock_under(*number)).is_some())
        .count();
    assert_eq!(held, 2);
    assert!(
        service.draws_failed.lock().is_empty(),
        "a draw stopped by its deadline is not failed"
    );
}

/// A listener whose mixes are counted but none drawn (the first listing after the upgrade, with
/// `generated-playlists.json` and no `mix-draws.json`) waits for those draws, as a first listing
/// waits for its refresh, and lists the mixes.
#[tokio::test]
async fn a_first_listing_with_no_draws_kept_waits_for_them() {
    let fixture = fixture().await;
    service(&fixture, enabled()).list("alice", &auth()).await;
    std::fs::remove_file(fixture.dir.path().join("mix-draws.json")).expect("the draws were written");
    assert!(fixture.dir.path().join("generated-playlists.json").is_file());

    let upgraded = service(&fixture, enabled());
    assert!(upgraded.current_lists("alice").is_empty(), "nothing drawn yet");
    let names: Vec<String> = upgraded
        .list("alice", &auth())
        .await
        .into_iter()
        .map(|mix| mix.name)
        .collect();
    assert_eq!(names, ["Rock Mix", "1990s Mix"]);
}

/// The previous period's draw stands, listed with its own period, until the refresh's draws for
/// the period now land.
#[tokio::test]
async fn the_previous_periods_draw_stands_until_the_refreshs_draws_land() {
    let fixture = fixture().await;
    let service = service(&fixture, enabled());
    let first = service.list("alice", &auth()).await;
    service.age_draws("alice", 1);
    let before = service.current_lists("alice");
    assert_eq!(before.len(), first.len());
    assert!(
        before
            .iter()
            .zip(&first)
            .all(|(old, new)| old.period_start_utc < new.period_start_utc)
    );

    let gate = service.hold_draws();
    let refresh = {
        let service = Arc::clone(&service);
        tokio::spawn(async move { service.refresh("alice", &auth(), &CancellationToken::new()).await })
    };
    tokio::time::timeout(Duration::from_secs(5), gate.until_running(2))
        .await
        .expect("both draws of the period now hold their permits");
    assert_eq!(
        service.current_lists("alice"),
        before,
        "the previous draws stand while the new ones run"
    );
    for mix in &before {
        assert!(
            service.drawn("alice", mix).is_some(),
            "{} keeps its draw",
            mix.name
        );
    }
    gate.open();
    assert!(refresh.await.expect("joined").expect("refreshed"));
    assert_eq!(
        service.current_lists("alice"),
        first,
        "the period now's draws, once they land"
    );
}

/// A refresh draws the country mixes from its own walk of the listener's library: one walk as
/// the listener, however many country mixes.
#[tokio::test]
async fn country_draws_take_the_refreshs_one_walk() {
    let fixture = fixture().await;
    let source = Arc::new(Countries::default());
    let service = country_service(&fixture, countries_only(), &source);
    service.country_pass().await;
    let names: Vec<String> = service
        .list("alice", &auth())
        .await
        .into_iter()
        .map(|mix| mix.name)
        .collect();
    assert_eq!(names, ["Spain Mix", "Puerto Rico Mix"]);
    let alices_walks = fixture
        .navidrome
        .calls
        .lock()
        .iter()
        .filter(|call| {
            call.starts_with("rest/search3") && call.contains("songOffset=0") && call.contains("u=alice")
        })
        .count();
    assert_eq!(alices_walks, 1);
}

#[tokio::test]
async fn last_liked_truncates_before_storing_and_caps_users_and_offline_fallback() {
    let fixture = fixture().await;
    let mut cfg = enabled();
    cfg.liked_songs_max = 60;
    let store = Arc::new(SettingsStore::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            url: Some(fixture.server.uri()),
            ..Default::default()
        },
        generated_playlists: cfg.clone(),
        ..Default::default()
    }));
    let service = Arc::new(GeneratedPlaylistService::new(
        Some(fixture.dir.path().join("generated-playlists.json")),
        SubsonicProxyService::new(store.clone()),
        store.clone(),
    ));

    // Seed 80 starred songs directly in starred_songs cache so liked() sorts & truncates to 60.
    let starred: Vec<Node> = (0..80)
        .map(|i| {
            Node::parse(&format!(
                r#"{{"id":"s{i:02}","title":"Song {i}","starred":"2026-10-{:02}T00:00:00Z"}}"#,
                (i % 28) + 1
            ))
            .expect("node")
        })
        .collect();
    let max_expected = cfg.effective_liked_songs_max() as usize;
    assert_eq!(max_expected, 60);
    service
        .starred_songs
        .set(marks_key("alice"), Arc::new(starred.clone()), 1, MARKS_FOR);

    let liked = service.liked("alice", &auth()).await.expect("liked");
    assert_eq!(liked.songs.len(), max_expected);
    assert_eq!(
        service.last_liked.lock().get("alice").map(|v| v.len()),
        Some(max_expected),
        "last_liked stores truncated list"
    );

    // Lower liked_songs_max while offline: fallback still truncates to the new lower max (50).
    service.forget_marks("alice");
    fixture.navidrome.failing.lock().push("rest/getStarred2".into());
    service
        .last_liked
        .lock()
        .insert("alice".into(), Arc::new(starred.clone()));
    let mut lowered = (*store.current()).clone();
    lowered.generated_playlists.liked_songs_max = 50;
    store.set(lowered);
    let offline = service.liked("alice", &auth()).await.expect("offline fallback");
    assert_eq!(offline.songs.len(), 50);

    // Cap last_liked at MAX_LAST_LIKED_USERS = 256.
    for i in 0..(MAX_LAST_LIKED_USERS + 15) {
        let user = format!("user-{i}");
        // Clear starred_songs (MemoryCache(256)) so compaction does not drop the seeded entry before liked() reads it.
        service.starred_songs.clear();
        service
            .starred_songs
            .set(marks_key(&user), Arc::new(starred.clone()), 1, MARKS_FOR);
        assert!(service.liked(&user, &auth()).await.is_some());
    }
    let last = service.last_liked.lock();
    assert_eq!(last.len(), MAX_LAST_LIKED_USERS);
    assert!(!last.contains_key("alice"));
    assert!(last.contains_key(&format!("user-{}", MAX_LAST_LIKED_USERS + 14)));
}

#[tokio::test]
async fn forget_person_clears_all_per_user_state_without_touching_other_users() {
    let fixture = fixture().await;
    let service = service(&fixture, enabled());
    let _ = service.list("alice", &auth()).await;
    let _ = service.list("bob", &auth()).await;

    // Populate all per-user caches for both alice and bob.
    let node_a = Arc::new(vec![Node::parse(r#"{"id":"s1"}"#).expect("node")]);
    for user in ["alice", "bob"] {
        service
            .marks
            .set(marks_key(user), Arc::new(HashMap::new()), 1, MARKS_FOR);
        service
            .starred_songs
            .set(marks_key(user), Arc::clone(&node_a), 1, MARKS_FOR);
        service.last_liked.lock().insert(user.into(), Arc::clone(&node_a));
        service.rated(user, "s1", 5);
        service
            .listener_songs
            .lock()
            .insert(user.into(), Arc::new(HashSet::from(["s1".into()])));
        service.draws_failed.lock().insert(format!("{user}|genre:Rock"));
        service.state.lock().last_attempt.insert(user.into(), Utc::now());
    }

    // Blank username is a safe no-op.
    service.forget_person("   ");
    assert!(service.state.lock().users.contains_key("alice"));

    service.forget_person("Alice");

    assert!(service.marks.get(&marks_key("alice")).is_none());
    assert!(service.starred_songs.get(&marks_key("alice")).is_none());
    assert!(!service.last_liked.lock().contains_key("alice"));
    assert!(!service.rated.lock().contains_key("alice"));
    assert!(!service.listener_songs.lock().contains_key("alice"));
    assert!(!service.draws_failed.lock().contains("alice|genre:Rock"));
    assert!(!service.state.lock().users.contains_key("alice"));
    assert!(!service.state.lock().last_attempt.contains_key("alice"));
    assert!(!service.draws_kept.lock().contains_key("alice"));

    // Bob's state is completely untouched.
    assert!(service.marks.get(&marks_key("bob")).is_some());
    assert!(service.starred_songs.get(&marks_key("bob")).is_some());
    assert!(service.last_liked.lock().contains_key("bob"));
    assert!(service.rated.lock().contains_key("bob"));
    assert!(service.listener_songs.lock().contains_key("bob"));
    assert!(service.draws_failed.lock().contains("bob|genre:Rock"));
    assert!(service.state.lock().users.contains_key("bob"));
    assert!(service.state.lock().last_attempt.contains_key("bob"));
    assert!(service.draws_kept.lock().contains_key("bob"));
}
