//! The pinned video's facts on a routing: what a pin change forgets and keeps, the plays it fills,
//! the catalog's length and its sources, the change stamps, and every new field's saved form
//! beside the bytes a routing was written in before them.

use chrono::TimeZone;

use super::*;
use crate::fingerprint::heart_gate::HeardSource;
use crate::soulseek::song_length::SongLength;

const VIDEO: &str = "WM8bTdBs-cw";

fn at(minute: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, 15, 12, minute, 0).unwrap()
}

/// What a play of the video learns: format 140, its stream running 465 s, its size and its gain.
fn played() -> StreamFacts {
    StreamFacts {
        size: Some(7_520_013),
        size_confirmed: true,
        itag: Some("140".into()),
        ext: Some("m4a".into()),
        track_gain: Some(-6.5),
        track_peak: Some(0.98),
        seconds: Some(465),
        seconds_from: Some(SecondsFrom::Stream),
        seconds_itag: Some("140".into()),
        ..Default::default()
    }
}

fn binding(key: &str, video: &str, seconds: Option<i32>) -> PlayBinding {
    PlayBinding {
        key: key.into(),
        video: video.into(),
        seconds,
        ..Default::default()
    }
}

fn plays_seconds(routing: &SoulseekRouting) -> Vec<Option<i32>> {
    routing.plays.iter().map(|play| play.seconds).collect()
}

#[test]
fn pinning_another_video_forgets_its_facts_and_its_plays_keep_its_length() {
    let mut routing = SoulseekRouting {
        duration: Some(417),
        catalog_seconds: Some(526),
        catalog_seconds_from: Some(CatalogSource::Deezer),
        not_provable: true,
        ..Default::default()
    };
    assert!(routing.pin_video(VIDEO));
    routing.merge_stream_facts(&played());
    routing.plays = vec![
        binding("a", VIDEO, None),
        binding("b", VIDEO, Some(464)),
        binding("c", "older", None),
    ];
    routing.shown_duration = Some(465);
    routing.shown_duration_source = LengthSource::Video;
    routing.pending = Some(PendingVideo {
        artists: Vec::new(),
        video: "better".into(),
        seconds: Some(470),
    });

    assert!(!routing.pin_video(VIDEO), "the same video changes nothing");
    assert_eq!(routing.stream_seconds, Some(465));
    assert_eq!(routing.pending_video_id(), Some("better"));

    assert!(routing.pin_video("other"));
    assert_eq!(routing.you_tube_id.as_deref(), Some("other"));
    assert_eq!(routing.stream_facts(), StreamFacts::default());
    assert_eq!(
        (
            routing.stream_seconds,
            routing.stream_seconds_from,
            routing.stream_seconds_itag.as_deref()
        ),
        (None, None, None)
    );
    assert_eq!(routing.pending, None);
    assert_eq!(SongLength::shown(&routing), (None, LengthSource::None));
    // The plays bound to the video it left take its length; a length they had stays theirs.
    assert_eq!(plays_seconds(&routing), [Some(465), Some(464), None]);
    // The song's own values stay.
    assert_eq!(routing.duration, Some(417));
    assert_eq!(
        (routing.catalog_seconds, routing.catalog_seconds_from),
        (Some(526), Some(CatalogSource::Deezer))
    );
    assert!(routing.not_provable);
}

#[test]
fn a_refused_video_changes_nothing_and_a_catalog_shown_length_stays_through_a_pin() {
    let mut routing = SoulseekRouting {
        shown_duration: Some(526),
        shown_duration_source: LengthSource::Deezer,
        refused_videos: vec!["refused".into()],
        ..Default::default()
    };
    assert!(routing.pin_video("a"));
    routing.merge_stream_facts(&played());
    assert!(!routing.pin_video("refused"));
    assert_eq!(routing.stream_seconds, Some(465));
    assert!(routing.pin_video("b"));
    assert_eq!(SongLength::shown(&routing), (Some(526), LengthSource::Deezer));
}

#[test]
fn unpinning_forgets_the_videos_facts_and_never_the_mint_length() {
    let mut routing = SoulseekRouting {
        duration: Some(171),
        ..Default::default()
    };
    assert!(routing.pin_video("v"));
    routing.merge_stream_facts(&played());
    routing.plays.push(binding("a", "v", None));
    routing.pending = Some(PendingVideo {
        artists: Vec::new(),
        video: "w".into(),
        seconds: None,
    });
    routing.shown_duration = Some(465);
    routing.shown_duration_source = LengthSource::Video;

    assert!(!routing.unpin_video("other"));
    assert!(routing.unpin_video("v"));
    assert_eq!(routing.you_tube_id, None);
    assert_eq!(routing.stream_facts(), StreamFacts::default());
    assert_eq!(routing.pending, None);
    assert_eq!(SongLength::shown(&routing), (None, LengthSource::None));
    assert_eq!(plays_seconds(&routing), [Some(465)]);
    assert_eq!(routing.duration, Some(171));
}

#[test]
fn refusing_the_pinned_video_forgets_its_length_and_keeps_the_mint_length() {
    let mut routing = SoulseekRouting {
        duration: Some(526),
        ..Default::default()
    };
    assert!(routing.pin_video("v"));
    routing.merge_stream_facts(&played());
    assert!(routing.refuse_video("v"));
    assert_eq!(routing.stream_seconds, None);
    assert_eq!(routing.duration, Some(526));
}

#[test]
fn a_learned_length_fills_the_plays_of_the_pinned_video_only() {
    let mut routing = SoulseekRouting::default();
    assert!(routing.pin_video("v"));
    routing.plays = vec![binding("a", "v", None), binding("b", "w", None)];
    routing.merge_stream_facts(&played());
    assert_eq!(plays_seconds(&routing), [Some(465), None]);
}

#[test]
fn the_pinned_streams_length_beats_a_listed_one_and_another_formats_fills_only_a_blank() {
    let mut routing = SoulseekRouting::default();
    assert!(routing.pin_video("v"));
    routing.merge_stream_facts(&StreamFacts::default().with_listed_seconds(Some(466)));
    assert_eq!(
        (routing.stream_seconds, routing.stream_seconds_from),
        (Some(466), Some(SecondsFrom::Listed))
    );
    routing.merge_stream_facts(&played());
    assert_eq!(
        (routing.stream_seconds, routing.stream_seconds_from),
        (Some(465), Some(SecondsFrom::Stream))
    );
    routing.merge_stream_facts(&StreamFacts {
        seconds: Some(464),
        seconds_from: Some(SecondsFrom::Stream),
        seconds_itag: Some("251".into()),
        ..Default::default()
    });
    assert_eq!(
        (routing.stream_seconds, routing.stream_seconds_itag.as_deref()),
        (Some(465), Some("140"))
    );
    routing.merge_stream_facts(&StreamFacts::default().with_listed_seconds(Some(470)));
    assert_eq!(routing.stream_seconds, Some(465));
}

#[test]
fn filling_from_another_copy_takes_only_what_is_missing() {
    let mut routing = SoulseekRouting::default();
    assert!(routing.pin_video("v"));
    routing.merge_stream_facts(
        &StreamFacts {
            size: Some(10),
            ..Default::default()
        }
        .with_listed_seconds(Some(466)),
    );
    assert!(routing.fill_stream_facts(&played()));
    assert_eq!(routing.stream_size, Some(10), "a known size stays");
    assert_eq!(
        (routing.stream_seconds, routing.stream_seconds_from),
        (Some(465), Some(SecondsFrom::Stream))
    );
    assert_eq!(routing.track_gain, Some(-6.5));
    assert!(!routing.fill_stream_facts(&played()));
}

#[test]
fn the_served_values_move_on_what_rows_serve_and_never_on_a_size_or_a_repeat() {
    let mut routing = SoulseekRouting::default();
    assert!(routing.pin_video("v"));
    let empty = routing.served_snapshot();
    routing.merge_stream_facts(&StreamFacts {
        size: Some(10),
        ..Default::default()
    });
    assert_eq!(routing.served_snapshot(), empty, "a size is not a served value");
    routing.merge_stream_facts(&played());
    let learned = routing.served_snapshot();
    assert_ne!(learned, empty);
    assert_eq!(
        (learned.video.as_deref(), learned.seconds),
        (Some("v"), Some(465))
    );
    assert_eq!(
        learned.declared.as_ref().map(|declared| declared.suffix.as_str()),
        Some("m4a")
    );
    assert_eq!(learned.gain, Some((-6.5, Some(0.98))));
    routing.merge_stream_facts(&played());
    assert_eq!(routing.served_snapshot(), learned, "the same confirmation again");
    routing.pending = Some(PendingVideo {
        artists: Vec::new(),
        video: "w".into(),
        seconds: Some(470),
    });
    let waiting = routing.served_snapshot();
    assert_eq!(
        (waiting.video.as_deref(), waiting.seconds, waiting.gain),
        (Some("w"), Some(470), None)
    );
    routing.pending = None;
    routing.not_provable = true;
    assert_ne!(routing.served_snapshot(), learned);
    routing.not_provable = false;
    assert!(routing.remember_catalog(Some(526), CatalogSource::Deezer));
    assert_ne!(routing.served_snapshot(), learned);
    // A pin change moves it.
    let before = routing.served_snapshot();
    assert!(routing.pin_video("w"));
    assert_ne!(routing.served_snapshot(), before);
}

#[test]
fn a_change_stamp_never_goes_back() {
    let mut routing = SoulseekRouting::default();
    routing.stamp_facts_changed(at(5));
    routing.stamp_facts_changed(at(3));
    assert_eq!(routing.facts_changed_at, Some(at(5)));
    routing.stamp_facts_changed(at(7));
    assert_eq!(routing.facts_changed_at, Some(at(7)));
}

#[test]
fn the_catalogs_length_is_replaced_only_by_a_higher_rank() {
    let mut routing = SoulseekRouting::default();
    assert!(!routing.remember_catalog(None, CatalogSource::Deezer));
    assert!(!routing.remember_catalog(Some(0), CatalogSource::Deezer));
    assert!(routing.remember_catalog(Some(530), CatalogSource::LastFm));
    assert!(
        routing.remember_catalog(Some(526), CatalogSource::Deezer),
        "a catalog's track row replaces Last.fm's"
    );
    assert!(!routing.remember_catalog(Some(531), CatalogSource::LastFm));
    assert!(
        !routing.remember_catalog(Some(527), CatalogSource::MusicBrainz),
        "an equal rank keeps the first"
    );
    assert_eq!(
        (routing.catalog_seconds, routing.catalog_seconds_from),
        (Some(526), Some(CatalogSource::Deezer))
    );
}

#[test]
fn another_copys_learned_marks_merge_by_rank_by_or_and_by_the_later_stamp() {
    let mut kept = SoulseekRouting {
        catalog_seconds: Some(530),
        catalog_seconds_from: Some(CatalogSource::LastFm),
        facts_changed_at: Some(at(9)),
        ..Default::default()
    };
    let other = SoulseekRouting {
        catalog_seconds: Some(526),
        catalog_seconds_from: Some(CatalogSource::Lidarr),
        not_provable: true,
        facts_changed_at: Some(at(4)),
        ..Default::default()
    };
    assert!(kept.take_learned(&other));
    assert_eq!(
        (kept.catalog_seconds, kept.catalog_seconds_from),
        (Some(526), Some(CatalogSource::Lidarr))
    );
    assert!(kept.not_provable);
    assert_eq!(kept.facts_changed_at, Some(at(9)));
    assert!(!kept.take_learned(&other), "nothing new the second time");
    assert!(!kept.take_learned(&SoulseekRouting::default()));
    assert!(kept.not_provable, "only a proven copy clears it");
    let later = SoulseekRouting {
        facts_changed_at: Some(at(11)),
        ..Default::default()
    };
    assert!(kept.take_learned(&later));
    assert_eq!(kept.facts_changed_at, Some(at(11)));
}

#[test]
fn a_heard_records_length_is_kept_like_its_sample() {
    let record = |minute: u32, seconds: Option<i32>| HeardRecord {
        heard_at: at(minute),
        source: HeardSource::Video {
            id: "v".into(),
            size: Some(1000),
            content_type: "audio/mp4".into(),
            itag: Some(140),
        },
        sample_id: Some("s1".into()),
        seconds,
        server_made: false,
    };
    let mut routing = SoulseekRouting::default();
    assert!(routing.remember_heard("brandon", record(5, Some(465))));
    assert!(
        !routing.remember_heard("brandon", record(5, None)),
        "the same play without its length keeps it"
    );
    assert_eq!(
        routing.heard_by("brandon").and_then(|known| known.seconds),
        Some(465)
    );
    let json = crate::json::to_string(&routing);
    assert!(json.contains(r#""SampleId":"s1","Seconds":465}"#), "{json}");
    let back: SoulseekRouting = serde_json::from_str(&json).expect("reads back");
    assert_eq!(back, routing);
    assert!(routing.remember_heard("brandon", record(6, None)));
    assert_eq!(
        routing.heard_by("brandon").and_then(|known| known.seconds),
        None,
        "another play's record brings its own"
    );
}

/// A song routing with every field the 2026.11.15 release writes set.
fn written_before() -> SoulseekRouting {
    SoulseekRouting {
        kind: RoutingKind::Song,
        you_tube_id: Some(VIDEO.into()),
        artist: Some("Daft Punk".into()),
        title: Some("Emotion".into()),
        album: Some("Human After All".into()),
        duration: Some(417),
        external_album_id: Some("302127".into()),
        external_artist_id: Some("27".into()),
        track: Some(5),
        disc_number: Some(1),
        total_tracks: Some(10),
        isrc: Some("GBDUW0500025".into()),
        shown_duration: Some(417),
        shown_duration_source: LengthSource::Deezer,
        explicit_content: Some(0),
        version: None,
        stream_size: Some(6_755_585),
        stream_size_confirmed: true,
        replaces_library_file: true,
        stream_itag: Some("140".into()),
        stream_ext: Some("m4a".into()),
        stream_bit_rate: Some(129),
        track_gain: Some(-7.25),
        track_peak: Some(0.5),
        refused_videos: vec!["old-video".into()],
        video_pick: SoulseekRouting::VIDEO_PICK,
        contexts: vec![AlbumContext {
            user: "brandon".into(),
            client: Some("Feishin".into()),
            catalog_album_id: "302127".into(),
            album: Some("Human After All".into()),
            disc: Some(1),
            track: Some(5),
            total: Some(10),
            isrc: None,
            explicit: Some(0),
            listed_at: at(1),
            played_at: Some(at(5)),
        }],
        heard: vec![HeardBy {
            user: "brandon".into(),
            record: HeardRecord {
                heard_at: at(5),
                source: HeardSource::Video {
                    id: VIDEO.into(),
                    size: Some(6_755_585),
                    content_type: "audio/mp4".into(),
                    itag: Some(140),
                },
                sample_id: Some("s1".into()),
                seconds: None,
                server_made: false,
            },
        }],
        plays: vec![PlayBinding {
            key: "x_device".into(),
            token: None,
            address: Some("10.0.0.2".into()),
            video: VIDEO.into(),
            size: Some(6_755_585),
            finished: true,
            seconds: None,
        }],
        ..Default::default()
    }
}

/// [`written_before`] as the 2026.11.15 release writes it.
const WRITTEN_BEFORE: &str = concat!(
    r#"{"Kind":0,"YouTubeId":"WM8bTdBs-cw","Artist":"Daft Punk","#,
    r#""Title":"Emotion","Album":"Human After All","#,
    r#""Duration":417,"ExternalAlbumId":"302127","ExternalArtistId":"27","Track":5,"DiscNumber":1,"#,
    r#""TotalTracks":10,"Isrc":"GBDUW0500025","ShownDuration":417,"ShownDurationSource":3,"#,
    r#""ExplicitContent":0,"Version":null,"StreamSize":6755585,"StreamSizeConfirmed":true,"#,
    r#""ReplacesLibraryFile":true,"StreamItag":"140","StreamExt":"m4a","StreamBitRate":129,"#,
    r#""TrackGain":-7.25,"TrackPeak":0.5,"RefusedVideos":["old-video"],"VideoPick":3,"#,
    r#""Contexts":[{"User":"brandon","Client":"Feishin","CatalogAlbumId":"302127","#,
    r#""Album":"Human After All","Disc":1,"Track":5,"Total":10,"Isrc":null,"Explicit":0,"#,
    r#""ListedAt":"2026-11-15T12:01:00Z","PlayedAt":"2026-11-15T12:05:00Z"}],"#,
    r#""Heard":[{"User":"brandon","Record":{"HeardAt":"2026-11-15T12:05:00Z","#,
    r#""Source":{"Video":{"Id":"WM8bTdBs-cw","Size":6755585,"ContentType":"audio/mp4","Itag":140}},"#,
    r#""SampleId":"s1"}}],"#,
    r#""Plays":[{"Key":"x_device","Token":null,"Address":"10.0.0.2","Video":"WM8bTdBs-cw","#,
    r#""Size":6755585,"Finished":true}],"HasYouTube":true,"HasArtistTitle":true}"#,
);

#[test]
fn the_bytes_written_before_are_written_again() {
    assert_eq!(crate::json::to_string(&written_before()), WRITTEN_BEFORE);
    let back: SoulseekRouting = serde_json::from_str(WRITTEN_BEFORE).expect("reads");
    assert_eq!(back, written_before());
}

#[test]
fn the_new_fields_are_written_only_when_set_and_read_back() {
    let routing = SoulseekRouting {
        you_tube_id: Some("v".into()),
        stream_seconds: Some(465),
        stream_seconds_from: Some(SecondsFrom::Stream),
        stream_seconds_itag: Some("140".into()),
        catalog_seconds: Some(526),
        catalog_seconds_from: Some(CatalogSource::Deezer),
        facts_changed_at: Some(at(0)),
        not_provable: true,
        plays: vec![binding("a", "v", Some(465))],
        ..Default::default()
    };
    let json = crate::json::to_string(&routing);
    assert!(
        json.contains(concat!(
            r#""Plays":[{"Key":"a","Token":null,"Address":null,"Video":"v","Size":null,"#,
            r#""Finished":false,"Seconds":465}],"StreamSeconds":465,"StreamSecondsFrom":"stream","#,
            r#""StreamSecondsItag":"140","CatalogSeconds":526,"CatalogSecondsFrom":"Deezer","#,
            r#""FactsChangedAt":"2026-11-15T12:00:00Z","NotProvable":true,"HasYouTube":true"#,
        )),
        "{json}"
    );
    let back: SoulseekRouting = serde_json::from_str(&json).expect("reads back");
    assert_eq!(back, routing);
    // What waits in memory is never written.
    let waiting = SoulseekRouting {
        pending: Some(PendingVideo {
            artists: Vec::new(),
            video: "w".into(),
            seconds: Some(470),
        }),
        stream_loudness: LoudnessState::Queued,
        ..Default::default()
    };
    assert_eq!(
        crate::json::to_string(&waiting),
        crate::json::to_string(&SoulseekRouting::default())
    );
}

#[test]
fn a_song_row_video_is_written_only_when_marked_and_goes_with_the_video() {
    let unmarked = crate::json::to_string(&SoulseekRouting::default());
    assert!(!unmarked.contains("SongRowVideo"), "{unmarked}");
    let mut routing = SoulseekRouting {
        you_tube_id: Some("v".into()),
        song_row_video: true,
        ..Default::default()
    };
    let json = crate::json::to_string(&routing);
    assert!(
        json.contains(r#""SongRowVideo":true,"HasYouTube":true"#),
        "{json}"
    );
    let back: SoulseekRouting = serde_json::from_str(&json).expect("reads back");
    assert_eq!(back, routing);
    let old: Routing20261115 = serde_json::from_str(&json).expect("an older build reads it");
    assert_eq!(old.you_tube_id.as_deref(), Some("v"));

    assert!(!routing.pin_video("v"), "the same video keeps the mark");
    assert!(routing.song_row_video);
    assert!(routing.pin_video("w"));
    assert!(!routing.song_row_video);
    routing.song_row_video = true;
    assert!(routing.unpin_video("w"));
    assert!(!routing.song_row_video);
}

/// The routing as the 2026.11.15 release reads it, field for field.
#[allow(dead_code)]
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct Routing20261115 {
    kind: RoutingKind,
    you_tube_id: Option<String>,
    artist: Option<String>,
    title: Option<String>,
    album: Option<String>,
    duration: Option<i32>,
    external_album_id: Option<String>,
    external_artist_id: Option<String>,
    track: Option<i32>,
    disc_number: Option<i32>,
    total_tracks: Option<i32>,
    isrc: Option<String>,
    shown_duration: Option<i32>,
    shown_duration_source: LengthSource,
    explicit_content: Option<i32>,
    version: Option<String>,
    stream_size: Option<u64>,
    stream_size_confirmed: bool,
    replaces_library_file: bool,
    stream_itag: Option<String>,
    stream_ext: Option<String>,
    stream_bit_rate: Option<i32>,
    track_gain: Option<f64>,
    track_peak: Option<f64>,
    refused_videos: Vec<String>,
    video_pick: u8,
    contexts: Vec<AlbumContext>,
    heard: Vec<HeardBy20261115>,
    plays: Vec<PlayBinding20261115>,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct HeardBy20261115 {
    user: String,
    record: HeardRecord20261115,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct HeardRecord20261115 {
    #[serde(with = "crate::json::datetime::utc")]
    heard_at: DateTime<Utc>,
    source: HeardSource,
    #[serde(default)]
    sample_id: Option<String>,
}

#[allow(dead_code)]
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct PlayBinding20261115 {
    key: String,
    token: Option<String>,
    address: Option<String>,
    video: String,
    size: Option<u64>,
    finished: bool,
}

#[test]
fn the_2026_11_15_reader_reads_a_routing_with_every_new_field() {
    let mut routing = written_before();
    routing.stream_seconds = Some(465);
    routing.stream_seconds_from = Some(SecondsFrom::Stream);
    routing.stream_seconds_itag = Some("140".into());
    routing.catalog_seconds = Some(526);
    routing.catalog_seconds_from = Some(CatalogSource::Deezer);
    routing.facts_changed_at = Some(at(0));
    routing.not_provable = true;
    routing.plays[0].seconds = Some(465);
    routing.heard[0].record.seconds = Some(465);
    let json = crate::json::to_string(&routing);
    let old: Routing20261115 = serde_json::from_str(&json).expect("an older build reads it");
    assert_eq!(
        (old.duration, old.stream_size, old.track_gain),
        (Some(417), Some(6_755_585), Some(-7.25))
    );
    assert_eq!(old.plays[0].video, VIDEO);
    assert_eq!(old.heard[0].record.sample_id.as_deref(), Some("s1"));
}
