//! The take store as the registry applies it: a mark reaching every routing of the track, the one
//! writer over a marked pin, pendings, background writers, Octo's record and a person's choice
//! left alone, ahead copies, the change feed, rows, and the bindings a trim keeps.

use chrono::Utc;
use octo_core::soulseek::PlayBinding;
use octo_core::soulseek::soulseek_metadata_service::PendingVideo;

use super::*;
use crate::services::i_download_service::StreamPlay;
use crate::services::soulseek::stream_choices::{ChoiceCaps, StreamChoice};

const ISRC: &str = "GBUM71029604";
const MARKED: &str = "markedtake1";
const ROW: &str = "songrow0001";

fn recordings() -> Vec<String> {
    vec!["rec-hello".to_string()]
}

/// "Hello" by Adele as one listing minted it: its ISRC, its catalog length, and `mint` as its mint
/// length (each mint length another id).
fn track(mint: i32) -> SoulseekRouting {
    SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some("Adele".into()),
        title: Some("Hello".into()),
        duration: Some(mint),
        isrc: Some(ISRC.into()),
        shown_duration: Some(295),
        shown_duration_source: LengthSource::Deezer,
        ..Default::default()
    }
}

/// A routing of the track registered and pinned to `video` by Octo's current pick.
fn pinned(registry: &ExternalIdRegistry, mint: i32, video: &str) -> String {
    let id = registry.register(track(mint));
    assert!(registry.set_you_tube_id(&id, video));
    registry.remember_pick(&id, video, SoulseekRouting::VIDEO_PICK);
    id
}

/// YouTube Music's row of the song.
fn row(video: &str) -> YouTubeHit {
    YouTubeHit {
        video_id: video.into(),
        duration: Some(295),
        pick: SoulseekRouting::VIDEO_PICK,
        song_row: true,
        ..Default::default()
    }
}

fn search_hit(video: &str) -> YouTubeHit {
    YouTubeHit {
        video_id: video.into(),
        ..Default::default()
    }
}

fn pin_of(registry: &ExternalIdRegistry, id: &str) -> Option<String> {
    registry
        .peek(id)
        .and_then(|routing| routing.snapshot().you_tube_id)
}

fn snapshot(registry: &ExternalIdRegistry, id: &str) -> SoulseekRouting {
    registry.peek(id).expect("registered").snapshot()
}

fn person(video: &str) -> StreamChoice {
    StreamChoice {
        video: video.into(),
        seconds: Some(295),
        by: "ede".into(),
        at: Utc::now(),
        ..Default::default()
    }
}

fn octo(video: &str) -> StreamChoice {
    StreamChoice {
        video: video.into(),
        seconds: Some(295),
        at: Utc::now(),
        ..Default::default()
    }
}

fn play(key: &str) -> StreamPlay {
    StreamPlay {
        key: key.into(),
        token: Some("t1".into()),
        address: Some("10.0.0.2".into()),
        method: "GET".into(),
        ..Default::default()
    }
}

/// A mark reaches a new mint, a seed (looked at again when it lands on the marked video), a
/// decoded id, an evicted then re-registered routing and a routing known by its names and length,
/// and outlives a restart and the routing it was made on.
#[test]
fn a_mark_reaches_every_routing_of_the_track_and_outlives_a_restart() {
    let dir = tempfile::tempdir().expect("a folder");
    let file = dir.path().join("external-ids.json");
    let registry = ExternalIdRegistry::new(Some(&file));
    let first = pinned(&registry, 295, MARKED);
    assert!(registry.mark_take(&first, MARKED, &recordings()));
    registry.take_rechecks();

    let minted = registry.register(track(296));
    assert_ne!(minted, first);
    assert!(registry.takes_for(&snapshot(&registry, &minted)).marks(MARKED));
    let seeded = registry.restore_as(
        "seededid00000000000000",
        SoulseekRouting {
            you_tube_id: Some(MARKED.into()),
            ..track(297)
        },
    );
    assert!(registry.takes_for(&seeded.snapshot()).marks(MARKED));
    assert_eq!(
        registry.take_rechecks(),
        vec!["seededid00000000000000".to_string()],
        "a seed left on a marked video is looked at again; a mint with no pin is not"
    );

    // A client's decoded id of the routing the mark was made on reads the same take.
    let raw = SoulseekMetadataService::encode_external_id(&track(295));
    let decoded = registry.peek_song(&raw).expect("decodes");
    assert!(registry.takes_for(&decoded.snapshot()).marks(MARKED));
    assert!(registry.recheck_if_marked(&raw));
    assert_eq!(registry.take_rechecks(), vec![first.clone()]);

    // That routing put out of the cache, as the trim puts out the oldest, then registered again.
    {
        let mut lru = registry.lru.lock();
        if let Some((_, stamp)) = lru.by_id.remove(&first) {
            lru.order.remove(&stamp);
        }
    }
    assert!(registry.peek(&first).is_none());
    assert_eq!(registry.register(track(295)), first);
    assert!(registry.takes_for(&snapshot(&registry, &first)).marks(MARKED));

    let named = SoulseekRouting {
        isrc: None,
        ..track(298)
    };
    assert!(registry.takes_for(&named).marks(MARKED));
    assert_eq!(registry.takes_for(&named).recordings, recordings());

    registry.flush();
    drop(registry);
    let again = ExternalIdRegistry::new(Some(&file));
    assert!(
        again.takes_for(&track(295)).marks(MARKED),
        "the mark outlives the restart"
    );
    let other = SoulseekRouting {
        isrc: Some("GBUM71500001".into()),
        ..track(295)
    };
    assert!(
        again.takes_for(&other).is_empty(),
        "another track of the same names"
    );
}

/// A mark unpins nothing and leaves Octo's record; the marked pin is queued; a routing still
/// marked chosen takes the marked video at its start and is queued then; waiting videos over the
/// marked pin or naming it go.
#[test]
fn a_mark_unpins_nothing_leaves_octos_record_and_rechecks_the_marked_pins() {
    let registry = ExternalIdRegistry::in_memory();
    let marked = pinned(&registry, 295, MARKED);
    let chosen = pinned(&registry, 296, "earlier01");
    registry
        .choose_stream_video(&chosen, person("earlier01"))
        .expect("stored");
    registry.apply_choice_at_start(&registry.peek(&chosen).expect("known"));
    registry
        .undo_stream_choice(&chosen, octo(MARKED))
        .expect("stored");
    let waiting = pinned(&registry, 297, "other0001");
    assert!(registry.set_pending_video(&waiting, "other0001", MARKED, Some(295)));
    assert!(registry.set_pending_video(&marked, MARKED, "other0002", Some(295)));
    registry.take_rechecks();

    assert!(registry.mark_take(&marked, MARKED, &recordings()));

    assert_eq!(
        pin_of(&registry, &marked).as_deref(),
        Some(MARKED),
        "nothing is unpinned"
    );
    assert_eq!(snapshot(&registry, &marked).pending, None);
    assert_eq!(snapshot(&registry, &waiting).pending, None);
    let key = StreamChoices::key_of(&track(295)).expect("a key");
    let record = registry
        .choices()
        .record_for_key(&key)
        .expect("Octo's record stays");
    assert!(record.auto && record.video == MARKED);
    assert_eq!(registry.take_rechecks(), vec![marked.clone()]);

    let routing = registry.peek(&chosen).expect("known");
    registry.apply_choice_at_start(&routing);
    let now = routing.snapshot();
    assert_eq!(now.you_tube_id.as_deref(), Some(MARKED));
    assert_eq!(now.video_pick, SoulseekRouting::VIDEO_PICK);
    assert_eq!(registry.take_rechecks(), vec![chosen.clone()]);
}

/// A person's choice of a marked video plays; nothing replaces it; ahead copies and the
/// preview's reference keep today's rules for it; it is never queued.
#[test]
fn a_persons_choice_of_a_marked_video_plays_and_keeps_todays_rules() {
    let registry = ExternalIdRegistry::in_memory();
    let id = pinned(&registry, 295, MARKED);
    registry
        .choose_stream_video(&id, person(MARKED))
        .expect("a mark never refuses a choice");
    let routing = registry.peek(&id).expect("known");
    registry.apply_choice_at_start(&routing);
    registry.take_rechecks();

    assert!(registry.mark_take(&id, MARKED, &recordings()));

    let key = StreamChoices::key_of(&track(295)).expect("a key");
    let record = registry
        .choices()
        .record_for_key(&key)
        .expect("the person's record stays");
    assert!(!record.auto && record.video == MARKED);
    assert!(
        registry.take_rechecks().is_empty(),
        "a guarded routing is never queued"
    );
    assert!(!registry.replace_marked(&id, &row(ROW)));
    assert!(!registry.pin_video(&id, ROW, true));
    assert_eq!(pin_of(&registry, &id).as_deref(), Some(MARKED));
    assert_eq!(
        registry
            .next_video(&routing.snapshot())
            .map(|next| next.video)
            .as_deref(),
        Some(MARKED)
    );
    assert!(registry.ahead_copy_serves(&id, Some(MARKED)));
    assert!(!registry.ahead_copy_serves(&id, Some(ROW)));
    assert!(registry.unguarded_marks(&routing.snapshot()).is_empty());
}

/// A marked video never waits, a waiting video never replaces a marked pin, and neither is
/// what a next play starts on (before the mark or after it).
#[test]
fn a_marked_video_never_waits_and_a_waiting_video_never_replaces_a_marked_pin() {
    let registry = ExternalIdRegistry::in_memory();
    let marked = pinned(&registry, 295, MARKED);
    let other = pinned(&registry, 296, "other0001");
    assert!(registry.mark_take(&marked, MARKED, &recordings()));
    assert!(
        !registry.set_pending_video(&marked, MARKED, "other0002", None),
        "over a marked pin"
    );
    assert!(
        !registry.set_pending_video(&other, "other0001", MARKED, None),
        "naming a marked video"
    );

    let routing = registry.peek(&other).expect("known");
    routing.lock().pending = Some(PendingVideo {
        artists: Vec::new(),
        video: MARKED.into(),
        seconds: None,
    });
    assert_eq!(
        registry
            .next_video(&routing.snapshot())
            .map(|next| next.video)
            .as_deref(),
        Some("other0001")
    );
    assert_eq!(registry.apply_pending_video(&routing), None);
    assert_eq!(pin_of(&registry, &other).as_deref(), Some("other0001"));
    assert_eq!(routing.snapshot().pending, None);

    let held = registry.peek(&marked).expect("known");
    held.lock().pending = Some(PendingVideo {
        artists: Vec::new(),
        video: "other0002".into(),
        seconds: None,
    });
    assert_eq!(
        registry
            .next_video(&held.snapshot())
            .map(|next| next.video)
            .as_deref(),
        Some(MARKED)
    );
    assert_eq!(registry.apply_pending_video(&held), None);
    assert_eq!(pin_of(&registry, &marked).as_deref(), Some(MARKED));
}

/// A forced pin, a hit, a warmer's search hit, a re-registration and a playlist seed never
/// replace a marked pin with a video that is not the song's row; each marked landing is queued;
/// the row lands through the one writer; an empty pin is filled with the proven video, the row,
/// or as today; a song no take marks keeps today's rules.
#[test]
fn background_writers_keep_a_marked_pin_and_queue_the_recheck() {
    let registry = ExternalIdRegistry::in_memory();
    let id = pinned(&registry, 295, MARKED);
    assert!(registry.mark_take(&id, MARKED, &recordings()));
    registry.take_rechecks();

    assert!(!registry.pin_video(&id, "search0001", true));
    assert!(!registry.remember_hit(&id, "search0001", &StreamFacts::default()));
    assert_eq!(
        registry.offer_background_hit(&id, &search_hit("search0001")),
        TakeOffer::Kept
    );
    assert_eq!(pin_of(&registry, &id).as_deref(), Some(MARKED));
    assert_eq!(registry.take_rechecks(), vec![id.clone()]);

    assert_eq!(registry.register(track(295)), id);
    assert_eq!(pin_of(&registry, &id).as_deref(), Some(MARKED));
    assert_eq!(
        registry.take_rechecks(),
        vec![id.clone()],
        "a merge that keeps it is queued"
    );

    let bare = registry.register(track(296));
    registry.take_rechecks();
    let seed = SoulseekRouting {
        you_tube_id: Some(MARKED.into()),
        ..track(296)
    };
    registry.set_kept("playlist-1", 1, vec![(bare.clone(), seed)]);
    assert_eq!(pin_of(&registry, &bare).as_deref(), Some(MARKED));
    assert_eq!(registry.take_rechecks(), vec![bare.clone()]);

    assert_eq!(
        registry.offer_background_hit(&id, &row(ROW)),
        TakeOffer::Offered(true)
    );
    assert_eq!(pin_of(&registry, &id).as_deref(), Some(ROW));

    // An empty pin is filled as on a song with no marks: a search hit or a marked row goes back to
    // the caller, whose landing of a marked video is queued for the recheck; the row lands here.
    let empty = registry.register(track(297));
    registry.take_rechecks();
    assert_eq!(
        registry.offer_background_hit(&empty, &search_hit("search0001")),
        TakeOffer::AsBefore
    );
    assert_eq!(
        registry.offer_background_hit(&empty, &row(MARKED)),
        TakeOffer::AsBefore
    );
    assert_eq!(pin_of(&registry, &empty), None, "the caller lands it");
    assert!(registry.remember_hit_from(&empty, &row(MARKED)));
    assert_eq!(registry.take_rechecks(), vec![empty.clone()]);
    let unpinned = registry.register(track(298));
    assert_eq!(
        registry.offer_background_hit(&unpinned, &row("songrow0002")),
        TakeOffer::Offered(true)
    );
    assert_eq!(pin_of(&registry, &unpinned).as_deref(), Some("songrow0002"));

    // With a proven video, an empty pin takes it whatever the hit.
    let proven = registry.register(track(300));
    assert!(registry.other_takes().set_proven_video(ISRC, "proven001"));
    assert_eq!(
        registry.offer_background_hit(&proven, &search_hit("search0001")),
        TakeOffer::Offered(true)
    );
    assert_eq!(pin_of(&registry, &proven).as_deref(), Some("proven001"));

    let free = registry.register(SoulseekRouting {
        isrc: Some("GBUM71500001".into()),
        ..track(299)
    });
    assert_eq!(
        registry.offer_background_hit(&free, &search_hit("search0001")),
        TakeOffer::AsBefore
    );
}

/// An Octo record put out to make room pins its video even when the takes mark it, so the undone
/// choice never plays on; the chosen mark goes and the pin is queued for the recheck.
#[test]
fn an_evicted_octo_record_of_a_marked_video_is_pinned_and_queued_for_the_recheck() {
    let registry = ExternalIdRegistry::in_memory();
    registry.choices().set_caps(ChoiceCaps {
        records: 1,
        ..ChoiceCaps::default()
    });
    let id = pinned(&registry, 295, "earlier01");
    registry
        .choose_stream_video(&id, person("earlier01"))
        .expect("stored");
    let routing = registry.peek(&id).expect("known");
    registry.apply_choice_at_start(&routing);
    registry.undo_stream_choice(&id, octo(MARKED)).expect("stored");
    assert!(registry.mark_take(&id, MARKED, &recordings()));
    registry.take_rechecks();

    let other = registry.register(SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some("Drake".into()),
        title: Some("Started".into()),
        ..Default::default()
    });
    registry
        .choose_stream_video(&other, person("started01"))
        .expect("stored");

    let now = routing.snapshot();
    assert_eq!(
        now.you_tube_id.as_deref(),
        Some(MARKED),
        "the undone choice gives way to Octo's record"
    );
    assert_eq!(
        now.video_pick,
        SoulseekRouting::VIDEO_PICK,
        "the chosen mark is cleared"
    );
    assert_eq!(
        registry.take_rechecks(),
        vec![id.clone()],
        "the marked pin is queued for the recheck"
    );
}

/// The song's row replaces a marked pin (never a search hit or a marked row); a bound
/// play keeps its video; the next start takes the new pin; an empty pin of the take is filled the
/// same way; an unmarked pin is left alone.
#[test]
fn the_songs_row_replaces_a_marked_pin_and_a_bound_play_keeps_its_video() {
    let registry = ExternalIdRegistry::in_memory();
    let id = pinned(&registry, 295, MARKED);
    let listening = play("x_phone");
    registry.bind_play(&id, &listening, MARKED);
    assert!(registry.mark_take(&id, MARKED, &recordings()));

    assert!(
        !registry.replace_marked(&id, &search_hit("search0001")),
        "never a search hit"
    );
    assert!(!registry.replace_marked(&id, &row(MARKED)), "never a marked row");
    assert!(registry.replace_marked(&id, &row(ROW)));
    let now = snapshot(&registry, &id);
    assert_eq!(now.you_tube_id.as_deref(), Some(ROW));
    assert!(now.song_row_video);
    assert_eq!(now.video_pick, SoulseekRouting::VIDEO_PICK);
    assert_eq!(
        registry
            .bound_play(&id, &listening)
            .map(|binding| binding.video)
            .as_deref(),
        Some(MARKED),
        "the play goes on with its video"
    );
    assert_eq!(
        registry.next_video(&now).map(|next| next.video).as_deref(),
        Some(ROW)
    );

    let bare = registry.register(track(296));
    assert!(
        !registry.replace_marked(&bare, &row(ROW)),
        "nothing marked was replaced"
    );
    assert_eq!(pin_of(&registry, &bare).as_deref(), Some(ROW));

    let free = pinned(&registry, 297, "unmarked1");
    assert!(!registry.replace_marked(&free, &row("songrow0002")));
    assert_eq!(pin_of(&registry, &free).as_deref(), Some("unmarked1"));
}

/// Replacing a marked pin and a refusal that unpins Octo's pin each write a change naming
/// every id. The notes are written with no lock held: a note written under a routing's lock would
/// hang this test (the locks are not re-entrant).
#[test]
fn the_change_feed_names_every_id_when_a_marked_pin_is_replaced_or_a_refusal_unpins() {
    let registry = ExternalIdRegistry::in_memory();
    let first = pinned(&registry, 295, MARKED);
    let second = pinned(&registry, 296, MARKED);
    assert!(registry.mark_take(&first, MARKED, &recordings()));
    let before = registry.changes_since(None, None, 100).changes.len();

    assert!(registry.replace_marked(&first, &row(ROW)));
    let feed = registry.changes_since(None, None, 100);
    assert_eq!(feed.changes.len(), before + 1);
    let (_, ids) = feed.changes.last().expect("a change");
    assert!(ids.contains(&first) && ids.contains(&second), "{ids:?}");

    let other = registry.register(SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some("Drake".into()),
        title: Some("Started".into()),
        ..Default::default()
    });
    assert!(registry.set_you_tube_id(&other, "started01"));
    assert!(registry.refuse_video(&other, "started01"));
    let feed = registry.changes_since(None, None, 100);
    assert_eq!(
        feed.changes.len(),
        before + 2,
        "today a refusal with no record writes none"
    );
    assert!(feed.changes.last().is_some_and(|(_, ids)| ids.contains(&other)));
}

/// An ahead copy judged against a marked video serves only while that video is the song's
/// next video; the marks are the preview's reference marks for an unguarded routing.
#[test]
fn an_ahead_copy_judged_against_a_marked_video_serves_only_while_it_is_the_next_video() {
    let registry = ExternalIdRegistry::in_memory();
    let id = pinned(&registry, 295, MARKED);
    assert!(registry.mark_take(&id, MARKED, &recordings()));
    assert_eq!(
        registry.unguarded_marks(&snapshot(&registry, &id)),
        vec![MARKED.to_string()]
    );
    assert!(
        registry.ahead_copy_serves(&id, Some(MARKED)),
        "the marked video still plays"
    );

    assert!(registry.replace_marked(&id, &row(ROW)));
    assert!(!registry.ahead_copy_serves(&id, Some(MARKED)));
    assert!(registry.ahead_copy_serves(&id, Some(ROW)));
    assert!(
        registry.ahead_copy_serves(&id, None),
        "a copy judged against nothing keeps today's rule"
    );
}

/// Rows follow the new pin; the proven ids of the old video clear; the stamp moves.
#[test]
fn rows_follow_the_new_pin_and_proven_ids_clear() {
    let registry = ExternalIdRegistry::in_memory();
    let id = pinned(&registry, 295, MARKED);
    assert!(registry.set_proven(
        &id,
        ProvenIds {
            video: MARKED.into(),
            recording: Some("rec-x".into()),
            ..Default::default()
        }
    ));
    assert!(registry.mark_take(&id, MARKED, &recordings()));
    // The served-value stamp set an hour back, so its move is seen whatever the clock's grain.
    registry.peek(&id).expect("registered").lock().facts_changed_at =
        Some(Utc::now() - chrono::TimeDelta::hours(1));
    let before = registry.row_facts_raw(&id).expect("a song");
    assert!(before.proven.is_some());

    assert!(registry.replace_marked(&id, &row(ROW)));
    let after = registry.row_facts_raw(&id).expect("a song");
    assert_eq!(after.video.as_deref(), Some(ROW));
    assert!(after.song_row);
    assert_eq!(after.proven, None);
    assert!(after.changed_at > before.changed_at, "the stamp moves");
}

/// A binding with a body streaming now outlasts `bind_play`'s trim and a re-registration's.
#[test]
fn a_binding_with_a_body_streaming_outlasts_the_trims() {
    let registry = ExternalIdRegistry::in_memory();
    let id = registry.register(track(295));
    let first = play("device-00");
    registry.bind_play(&id, &first, "video0001");
    let _streaming = registry.live_play(&id, &first);
    for n in 1..SoulseekRouting::MAX_PLAYS {
        registry.bind_play(&id, &play(&format!("device-{n:02}")), "video0001");
    }
    registry.bind_play(&id, &play("device-new"), "video0001");
    assert!(
        registry.bound_play(&id, &first).is_some(),
        "the play streaming now keeps its binding"
    );
    assert!(registry.bound_play(&id, &play("device-01")).is_none());

    let newcomer = SoulseekRouting {
        plays: vec![PlayBinding {
            key: "device-mint".into(),
            token: Some("t1".into()),
            video: "video0001".into(),
            ..Default::default()
        }],
        ..track(295)
    };
    assert_eq!(registry.register(newcomer), id);
    assert!(registry.bound_play(&id, &first).is_some());
    assert!(registry.bound_play(&id, &play("device-02")).is_none());
}

/// A proven video lands on every unguarded routing of the take whose pin is
/// marked or none, never on an unmarked pin; a marked video is never proven.
#[test]
fn a_proven_video_lands_on_every_routing_of_the_take_whose_pin_is_marked_or_none() {
    let registry = ExternalIdRegistry::in_memory();
    let marked = pinned(&registry, 295, MARKED);
    let bare = registry.register(track(296));
    let free = pinned(&registry, 297, "unmarked1");
    assert!(registry.mark_take(&marked, MARKED, &recordings()));
    assert_eq!(
        registry.pin_proven(&marked, MARKED),
        0,
        "a marked video is never proven"
    );

    assert_eq!(registry.pin_proven(&marked, "proven001"), 2);
    assert_eq!(pin_of(&registry, &marked).as_deref(), Some("proven001"));
    assert_eq!(pin_of(&registry, &bare).as_deref(), Some("proven001"));
    assert_eq!(pin_of(&registry, &free).as_deref(), Some("unmarked1"));
    assert_eq!(
        registry.takes_for(&track(295)).proven.as_deref(),
        Some("proven001")
    );
}

/// Unmarking raises the take's Seq and queues its routings again.
#[test]
fn unmarking_a_video_queues_the_takes_routings_again() {
    let registry = ExternalIdRegistry::in_memory();
    let id = pinned(&registry, 295, MARKED);
    assert!(registry.mark_take(&id, MARKED, &recordings()));
    let seq = registry.takes_for(&track(295)).seq;
    registry.take_rechecks();
    assert!(!registry.unmark_take(&id, "never0001"));
    assert!(registry.unmark_take(&id, MARKED));
    let takes = registry.takes_for(&track(295));
    assert!(!takes.marks(MARKED) && takes.seq > seq);
    assert_eq!(registry.take_rechecks(), vec![id.clone()]);
}

/// A refusal of the take's proven video for the song clears it as proven.
#[test]
fn a_song_refusal_of_the_proven_video_clears_it_as_proven() {
    let registry = ExternalIdRegistry::in_memory();
    let id = pinned(&registry, 295, MARKED);
    assert!(registry.mark_take(&id, MARKED, &recordings()));
    assert!(registry.other_takes().set_proven_video(ISRC, "proven001"));
    assert_eq!(
        registry.takes_for(&track(295)).proven.as_deref(),
        Some("proven001")
    );

    assert!(registry.refuse_song_video("Adele", "Hello", "proven001"));

    assert_eq!(registry.takes_for(&track(295)).proven, None);
}

/// A background offer passes over the take's proven video once YouTube confirmed it gone, though
/// the take store still names it: over a marked pin it lands nothing, and on an empty pin the hit
/// goes back to the caller.
#[test]
fn a_background_offer_skips_a_proven_video_youtube_confirmed_gone() {
    let registry = ExternalIdRegistry::in_memory();
    let id = pinned(&registry, 295, MARKED);
    assert!(registry.mark_take(&id, MARKED, &recordings()));
    assert!(registry.other_takes().set_proven_video(ISRC, "gonevideo1"));
    registry.set_gone_check(std::sync::Arc::new(|video: &str| video == "gonevideo1"));

    assert_eq!(
        registry.offer_background_hit(&id, &search_hit("gonevideo1")),
        TakeOffer::Kept
    );
    assert_eq!(pin_of(&registry, &id).as_deref(), Some(MARKED));

    let empty = registry.register(track(296));
    assert_eq!(
        registry.offer_background_hit(&empty, &search_hit("search0001")),
        TakeOffer::AsBefore
    );
    assert_eq!(pin_of(&registry, &empty), None);
    assert_eq!(
        registry.takes_for(&track(295)).proven.as_deref(),
        Some("gonevideo1"),
        "the take store still names it"
    );
}
