//! The registry's row facts, pin-and-facts writes, merges and stamps.

use chrono::Utc;
use octo_core::fingerprint::heart_gate::{HeardRecord, HeardSource};
use octo_core::soulseek::catalog_length::CatalogSource;
use octo_core::soulseek::stream_facts::{LoudnessState, SecondsFrom};
use octo_core::soulseek::{RoutingKind, SoulseekRouting, StreamFacts};

use crate::services::soulseek::{ExternalIdRegistry, NextFrom, SoulseekMetadataService, StreamChoice};
use crate::services::you_tube::YouTubeHit;

fn song(artist: &str, title: &str) -> SoulseekRouting {
    SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some(artist.into()),
        title: Some(title.into()),
        ..Default::default()
    }
}

fn streamed(seconds: i32, itag: &str) -> StreamFacts {
    StreamFacts {
        seconds: Some(seconds),
        seconds_from: Some(SecondsFrom::Stream),
        seconds_itag: Some(itag.into()),
        itag: Some(itag.into()),
        ..Default::default()
    }
}

fn listed(seconds: i32) -> StreamFacts {
    StreamFacts::default().with_listed_seconds(Some(seconds))
}

#[test]
fn a_stream_ref_row_keeps_its_stream_facts_and_ignores_youtube_choices() {
    let registry = ExternalIdRegistry::in_memory();
    let id = registry.register(SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some("A".into()),
        title: Some("T".into()),
        stream_ref: Some("sc:123".into()),
        duration: Some(151),
        video_pick: SoulseekRouting::VIDEO_NAMED,
        ..Default::default()
    });
    assert!(registry.remember_stream(
        &id,
        "sc:123",
        &StreamFacts {
            size: Some(1234),
            size_confirmed: true,
            seconds: Some(151),
            seconds_from: Some(SecondsFrom::Listed),
            ..Default::default()
        },
    ));
    let facts = registry.row_facts_raw(&id).expect("a song");
    assert_eq!(
        (
            facts.video.as_deref(),
            facts.seconds,
            facts.facts.size,
            facts.facts.seconds
        ),
        (Some("sc:123"), Some(151), Some(1234), Some(151))
    );

    let youtube = registry.register(song("A", "T"));
    registry.set_you_tube_id(&youtube, "vid00000000");
    assert!(
        registry
            .choose_stream_video(
                &youtube,
                StreamChoice {
                    video: "chosen00000".into(),
                    seconds: Some(151),
                    by: "ede".into(),
                    at: Utc::now(),
                    ..Default::default()
                },
            )
            .is_ok()
    );
    let routing = registry.lookup(&id).expect("registered");
    let snapshot = routing.snapshot();
    assert_eq!(registry.song_video(&snapshot).as_deref(), Some("sc:123"));
    assert!(!registry.pin_guarded(&snapshot));
    assert_eq!(registry.song_ids(&id), vec![id.clone()]);
    assert_eq!(registry.apply_choice_at_start(&routing), None);
    assert_eq!(routing.snapshot().you_tube_id, None);
    assert_eq!(registry.song_stream_facts(&id).and_then(|f| f.size), Some(1234));
}

#[test]
fn a_stream_ref_re_registration_keeps_its_learned_facts_and_album_link() {
    let registry = ExternalIdRegistry::in_memory();
    let base = SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some("A".into()),
        title: Some("T".into()),
        stream_ref: Some("bc:t:abc".into()),
        album_stream_ref: Some("bc:a:def".into()),
        discovery_source: Some("Bandcamp".into()),
        duration: Some(193),
        video_pick: SoulseekRouting::VIDEO_NAMED,
        ..Default::default()
    };
    let id = registry.register(base.clone());
    assert!(registry.remember_stream(
        &id,
        "bc:t:abc",
        &StreamFacts {
            size: Some(4321),
            size_confirmed: true,
            ext: Some("mp3".into()),
            bit_rate: Some(128),
            seconds: Some(193),
            seconds_from: Some(SecondsFrom::Stream),
            ..Default::default()
        },
    ));

    let again = SoulseekRouting {
        album_stream_ref: None,
        discovery_source: None,
        ..base
    };
    assert_eq!(registry.register(again), id);
    let routing = registry.lookup(&id).expect("registered").snapshot();
    assert_eq!(routing.album_stream_ref.as_deref(), Some("bc:a:def"));
    assert_eq!(routing.discovery_source.as_deref(), Some("Bandcamp"));
    let facts = routing.stream_facts();
    assert_eq!(facts.size, Some(4321));
    assert!(facts.size_confirmed);
    assert_eq!(facts.ext.as_deref(), Some("mp3"));
    assert_eq!(facts.bit_rate, Some(128));
    assert_eq!(facts.seconds, Some(193));
    assert_eq!(facts.seconds_from, Some(SecondsFrom::Stream));
}

#[test]
fn a_hit_pins_an_unpinned_song_with_its_facts_in_one_write() {
    let registry = ExternalIdRegistry::in_memory();
    let id = registry.register(song("Mr. Oizo", "Positif"));
    assert!(registry.remember_hit(&id, "vid-a", &listed(465)));
    let r = registry.lookup(&id).expect("registered").snapshot();
    assert_eq!(r.you_tube_id.as_deref(), Some("vid-a"));
    assert_eq!(r.stream_seconds, Some(465));
    assert_eq!(r.duration, None, "the mint length is never written");
    assert!(r.facts_changed_at.is_some());
}

#[test]
fn a_hit_never_replaces_a_pin_and_adopts_it() {
    let registry = ExternalIdRegistry::in_memory();
    let id = registry.register(song("Mr. Oizo", "Positif"));
    registry.set_you_tube_id(&id, "played");
    assert!(!registry.remember_hit(&id, "searched", &listed(500)));
    assert_eq!(registry.adopt_pin(&id, "searched").as_deref(), Some("played"));
    let r = registry.lookup(&id).expect("registered").snapshot();
    assert_eq!(r.stream_seconds, None);
}

#[test]
fn a_refused_pin_counts_as_none() {
    let registry = ExternalIdRegistry::in_memory();
    let id = registry.register(song("Mr. Oizo", "Positif"));
    registry.set_you_tube_id(&id, "bad");
    // Refused by the song's key only: the routing still names it.
    assert!(registry.refuse_song_video("Mr. Oizo", "Positif", "bad"));
    assert!(registry.remember_hit(&id, "good", &listed(200)));
    assert_eq!(
        registry
            .lookup(&id)
            .expect("registered")
            .snapshot()
            .you_tube_id
            .as_deref(),
        Some("good")
    );
}

#[test]
fn a_persons_choice_holds_the_song_against_a_hit() {
    let registry = ExternalIdRegistry::in_memory();
    let id = registry.register(song("Drake", "Started"));
    registry
        .choose_stream_video(
            &id,
            StreamChoice {
                video: "chosen".into(),
                seconds: Some(240),
                by: "ede".into(),
                at: Utc::now(),
                ..Default::default()
            },
        )
        .expect("stored");
    assert!(!registry.remember_hit(&id, "ranked", &listed(230)));
    let facts = registry.row_facts_raw(&id).expect("a song");
    assert_eq!(
        (facts.video.as_deref(), facts.seconds),
        (Some("chosen"), Some(240))
    );
    assert_eq!(facts.from, Some(NextFrom::Choice));
}

#[test]
fn a_stream_length_replaces_a_listed_one_and_another_format_fills_only_a_blank() {
    let registry = ExternalIdRegistry::in_memory();
    let id = registry.register(song("Mr. Oizo", "Positif"));
    assert!(registry.remember_hit(&id, "vid-a", &listed(470)));
    registry.remember_stream(&id, "vid-a", &streamed(465, "140"));
    // A play's answer in another format names only the format of its length, not the format
    // the song is served in.
    registry.remember_stream(
        &id,
        "vid-a",
        &StreamFacts {
            itag: None,
            ..streamed(464, "251")
        },
    );
    registry.remember_stream(&id, "vid-a", &listed(480));
    let r = registry.lookup(&id).expect("registered").snapshot();
    assert_eq!(
        (r.stream_seconds, r.stream_seconds_from),
        (Some(465), Some(SecondsFrom::Stream))
    );
}

#[test]
fn row_facts_follow_the_video_the_next_play_starts_on() {
    let registry = ExternalIdRegistry::in_memory();
    // Pinned, with its stream's length.
    let pinned = registry.register(song("A", "Pinned"));
    registry.set_you_tube_id(&pinned, "p");
    registry.remember_stream(&pinned, "p", &streamed(465, "140"));
    let facts = registry.row_facts_raw(&pinned).expect("a song");
    assert_eq!(
        (facts.video.as_deref(), facts.seconds, facts.from),
        (Some("p"), Some(465), Some(NextFrom::Pin))
    );
    // The recheck's waiting video, with its listed length; the pin's facts are not its.
    let pending = registry.register(song("A", "Pending"));
    registry.set_you_tube_id(&pending, "old");
    registry.remember_stream(&pending, "old", &streamed(300, "140"));
    assert!(registry.set_pending_video(&pending, "old", "new", Some(310)));
    let facts = registry.row_facts_raw(&pending).expect("a song");
    assert_eq!((facts.video.as_deref(), facts.seconds), (Some("new"), Some(310)));
    assert!(facts.facts.is_empty());
    // A 25-minute video: its length is what plays, whatever the picking range.
    let long = registry.register(song("A", "Long"));
    registry.set_you_tube_id(&long, "l");
    registry.remember_stream(&long, "l", &streamed(1500, "140"));
    assert_eq!(registry.row_facts_raw(&long).expect("a song").seconds, Some(1500));
    // Unknown, and not a song.
    assert!(registry.row_facts_raw("nothing-registered").is_none());
    let artist = registry.register(SoulseekRouting {
        kind: RoutingKind::Artist,
        artist: Some("A".into()),
        ..Default::default()
    });
    assert!(registry.row_facts_raw(&artist).is_none());
}

#[test]
fn a_refused_pin_is_no_next_video_by_either_refusal_source() {
    let registry = ExternalIdRegistry::in_memory();
    let by_routing = registry.register(song("B", "One"));
    registry.set_you_tube_id(&by_routing, "x");
    registry
        .lookup(&by_routing)
        .expect("registered")
        .lock()
        .refused_videos
        .push("x".into());
    assert_eq!(registry.row_facts_raw(&by_routing).expect("a song").video, None);
    let by_song = registry.register(song("B", "Two"));
    registry.set_you_tube_id(&by_song, "y");
    registry.refuse_song_video("B", "Two", "y");
    assert_eq!(registry.row_facts_raw(&by_song).expect("a song").video, None);
}

#[test]
fn a_decoded_id_reads_its_own_video_without_registering() {
    let registry = ExternalIdRegistry::in_memory();
    let decoded = SoulseekRouting {
        you_tube_id: Some("dec".into()),
        artist: Some("C".into()),
        title: Some("D".into()),
        ..Default::default()
    };
    let id = SoulseekMetadataService::encode_external_id(&decoded);
    let facts = registry.row_facts_raw(&id).expect("a song");
    assert!(!facts.registered);
    assert_eq!(facts.video.as_deref(), Some("dec"));
    assert_eq!(registry.count(), 0, "nothing was registered");
    assert!(
        registry.peek_song("ext-deezer-song-1").is_none(),
        "a legacy id is not ours"
    );
}

#[test]
fn choose_play_and_go_back_carry_each_videos_own_length() {
    let registry = ExternalIdRegistry::in_memory();
    let id = registry.register(song("Drake", "Started"));
    registry.set_you_tube_id(&id, "octo");
    registry.remember_stream(&id, "octo", &streamed(200, "140"));
    registry
        .choose_stream_video(
            &id,
            StreamChoice {
                video: "mine".into(),
                seconds: Some(230),
                by: "ede".into(),
                at: Utc::now(),
                ..Default::default()
            },
        )
        .expect("stored");
    // Waiting for its play: rows already say the chosen video's length.
    assert_eq!(registry.row_facts_raw(&id).expect("a song").seconds, Some(230));
    let routing = registry.lookup(&id).expect("registered");
    registry.apply_choice_at_start(&routing);
    let r = routing.snapshot();
    assert_eq!(
        (r.you_tube_id.as_deref(), r.stream_seconds),
        (Some("mine"), Some(230))
    );
    // Go back: Octo's own pick is the record, taken at the next start, with its length.
    registry
        .undo_stream_choice(
            &id,
            StreamChoice {
                video: "octo".into(),
                seconds: Some(200),
                at: Utc::now(),
                ..Default::default()
            },
        )
        .expect("stored");
    assert_eq!(
        registry.row_facts_raw(&id).expect("a song").video.as_deref(),
        Some("octo")
    );
    registry.apply_choice_at_start(&routing);
    let r = routing.snapshot();
    assert_eq!(
        (r.you_tube_id.as_deref(), r.stream_seconds),
        (Some("octo"), Some(200))
    );
    assert_eq!(r.shown_duration_source, octo_core::soulseek::LengthSource::None);
}

#[test]
fn a_kept_id_learns_its_length_and_a_reload_keeps_it() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("external-ids.json");
    let id = {
        let registry = ExternalIdRegistry::new(Some(&path));
        let id = registry.register(song("Kept", "Song"));
        let seed = registry.lookup(&id).expect("registered").snapshot();
        registry.set_kept("playlist:1", 1, vec![(id.clone(), seed)]);
        registry.flush();
        // Learned after the kept line was written.
        assert!(registry.remember_hit(&id, "vid-k", &streamed(321, "140")));
        registry.flush();
        id
    };
    let reopened = ExternalIdRegistry::new(Some(&path));
    let r = reopened.lookup(&id).expect("kept").snapshot();
    assert_eq!(
        (r.you_tube_id.as_deref(), r.stream_seconds),
        (Some("vid-k"), Some(321))
    );
}

#[test]
fn a_fresh_mint_keeps_the_length_the_catalog_and_the_waiting_video() {
    let registry = ExternalIdRegistry::in_memory();
    let id = registry.register(song("E", "F"));
    registry.set_you_tube_id(&id, "v");
    registry.remember_stream(&id, "v", &streamed(250, "140"));
    registry.remember_catalog(&id, Some(248), CatalogSource::Deezer);
    assert!(registry.set_pending_video(&id, "v", "w", Some(249)));
    // The same song minted again, as every search does.
    let again = registry.register(song("E", "F"));
    assert_eq!(again, id);
    let r = registry.lookup(&id).expect("registered").snapshot();
    assert_eq!(r.stream_seconds, Some(250));
    assert_eq!(r.catalog_seconds, Some(248));
    assert_eq!(r.pending.as_ref().map(|p| p.video.as_str()), Some("w"));
    // A weaker catalog source never replaces a stronger one.
    registry.remember_catalog(&id, Some(260), CatalogSource::LastFm);
    assert_eq!(
        registry
            .lookup(&id)
            .expect("registered")
            .snapshot()
            .catalog_seconds,
        Some(248)
    );
}

#[test]
fn the_recheck_alone_owns_the_waiting_video() {
    let registry = ExternalIdRegistry::in_memory();
    let id = registry.register(song("G", "H"));
    registry.set_you_tube_id(&id, "stale");
    // A background hit that disagrees adopts the pin and sets nothing waiting.
    assert!(!registry.remember_hit(&id, "fresh", &listed(200)));
    assert!(
        registry
            .lookup(&id)
            .expect("registered")
            .snapshot()
            .pending
            .is_none()
    );
    registry.queue_recheck(&id);
    assert_eq!(registry.take_rechecks(), vec![id.clone()]);
    // The recheck sets it; agreeing clears it; a pin change clears it too.
    assert!(registry.set_pending_video(&id, "stale", "fresh", Some(200)));
    assert!(registry.clear_pending(&id, "stale"));
    assert!(registry.set_pending_video(&id, "stale", "fresh", Some(200)));
    registry.set_you_tube_id(&id, "other");
    assert!(
        registry
            .lookup(&id)
            .expect("registered")
            .snapshot()
            .pending
            .is_none()
    );
}

#[test]
fn a_served_value_change_stamps_and_a_repeated_confirmation_does_not() {
    let registry = ExternalIdRegistry::in_memory();
    let id = registry.register(song("I", "J"));
    registry.set_you_tube_id(&id, "v");
    let gain = StreamFacts {
        track_gain: Some(-7.0),
        track_peak: Some(0.9),
        loudness: LoudnessState::Known,
        ..Default::default()
    };
    assert!(registry.remember_stream(&id, "v", &gain));
    let first = registry
        .lookup(&id)
        .expect("registered")
        .snapshot()
        .facts_changed_at;
    assert!(first.is_some());
    assert!(
        !registry.remember_stream(&id, "v", &gain),
        "the same facts again change nothing"
    );
    assert_eq!(
        registry
            .lookup(&id)
            .expect("registered")
            .snapshot()
            .facts_changed_at,
        first
    );
    // A refusal by name of the video it plays stamps it.
    registry.refuse_song_video("I", "J", "v");
    let refused = registry
        .lookup(&id)
        .expect("registered")
        .snapshot()
        .facts_changed_at;
    assert!(refused >= first);
}

#[test]
fn a_heard_record_or_a_binding_names_a_videos_length() {
    let registry = ExternalIdRegistry::in_memory();
    let id = registry.register(song("K", "L"));
    let record = HeardRecord {
        heard_at: Utc::now(),
        source: HeardSource::Video {
            id: "heard".into(),
            size: None,
            content_type: "audio/mp4".into(),
            itag: Some(140),
        },
        sample_id: None,
        seconds: Some(465),
        server_made: false,
    };
    assert!(registry.remember_heard(&id, "ann", record, None));
    assert_eq!(registry.video_seconds_of(&id, "heard"), Some(465));
    assert_eq!(registry.video_seconds_of(&id, "other"), None);
}

#[test]
fn the_catalog_of_a_song_is_never_a_named_videos_mint_length() {
    let named = SoulseekRouting {
        duration: Some(301),
        shown_duration: Some(301),
        shown_duration_source: octo_core::soulseek::LengthSource::LastFm,
        video_pick: SoulseekRouting::VIDEO_NAMED,
        ..song("M", "N")
    };
    assert_eq!(ExternalIdRegistry::catalog_of(&named), None);
    let deezer = SoulseekRouting {
        shown_duration: Some(300),
        shown_duration_source: octo_core::soulseek::LengthSource::Deezer,
        ..song("M", "N")
    };
    assert_eq!(ExternalIdRegistry::catalog_of(&deezer), Some(300));
    let catalog = SoulseekRouting {
        catalog_seconds: Some(299),
        catalog_seconds_from: Some(CatalogSource::MusicBrainz),
        ..deezer
    };
    assert_eq!(ExternalIdRegistry::catalog_of(&catalog), Some(299));
}

#[test]
fn a_hit_from_youtube_musics_song_row_is_marked_for_lyrics() {
    let registry = ExternalIdRegistry::in_memory();
    let id = registry.register(song("O", "P"));
    let hit = YouTubeHit {
        video_id: "row".into(),
        duration: Some(211),
        album: Some("Album".into()),
        song_row: true,
        ..Default::default()
    };
    assert!(registry.remember_hit_from(&id, &hit));
    let r = registry.lookup(&id).expect("registered").snapshot();
    assert!(r.song_row_video);
    assert_eq!(
        crate::services::fingerprint::heard_length::lyrics_seconds(&r),
        Some(211)
    );
}
