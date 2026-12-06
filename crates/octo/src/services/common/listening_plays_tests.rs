use std::time::Duration;

use super::*;

const PHONE: &str = "alice|10.0.0.5|octo";
const DESK: &str = "alice|10.0.0.9|octo";

fn plays() -> (Arc<ListeningPlays>, HandClock) {
    let plays = Arc::new(ListeningPlays::default());
    let clock = plays.hand_clock();
    (plays, clock)
}

/// Lets the waiting tasks run, with no time passing on the hand clock.
async fn settle() {
    for _ in 0..5 {
        tokio::task::yield_now().await;
    }
}

#[test]
fn a_player_is_the_listener_the_address_and_the_app() {
    let address: IpAddr = "10.0.0.5".parse().unwrap();
    assert_eq!(
        ListeningPlays::player_key(" Alice ", Some(address), "Octo"),
        PHONE
    );
    assert_eq!(ListeningPlays::player_key("alice", None, "DSub"), "alice||dsub");
}

#[tokio::test]
async fn the_download_starts_once_the_song_has_played_long_enough() {
    let (plays, clock) = plays();
    let ticket = plays.hold(PHONE, "ext-1", Duration::from_secs(30)).unwrap();
    let waited = tokio::spawn(ticket.listened());
    clock.advance(29);
    settle().await;
    assert!(!waited.is_finished(), "29 seconds is not 30");
    clock.advance(1);
    assert!(waited.await.unwrap());
    assert!(plays.is_empty());
}

#[tokio::test]
async fn another_song_on_the_same_player_drops_the_wait_but_not_one_on_another_player() {
    let (plays, clock) = plays();
    let phone = tokio::spawn(
        plays
            .hold(PHONE, "ext-1", Duration::from_secs(30))
            .unwrap()
            .listened(),
    );
    let desk = tokio::spawn(
        plays
            .hold(DESK, "ext-1", Duration::from_secs(30))
            .unwrap()
            .listened(),
    );
    clock.advance(10);
    // The same song again (a seek back to the start, or its now-playing) keeps the wait.
    plays.started(PHONE, "ext-1");
    plays.scrobbled(PHONE, "ext-1", false);
    assert_eq!(plays.waiting_song(PHONE).as_deref(), Some("ext-1"));
    plays.started(PHONE, "nd-42");
    assert!(
        !phone.await.unwrap(),
        "dropped at once, without waiting out the time"
    );
    clock.advance(20);
    assert!(desk.await.unwrap());
}

#[tokio::test]
async fn a_now_playing_scrobble_of_another_song_drops_the_wait() {
    let (plays, _clock) = plays();
    let waited = tokio::spawn(
        plays
            .hold(PHONE, "ext-1", Duration::from_secs(30))
            .unwrap()
            .listened(),
    );
    plays.scrobbled(PHONE, "ext-2", false);
    assert!(!waited.await.unwrap());
}

#[tokio::test]
async fn a_finish_soon_after_the_start_is_a_skip_and_a_later_one_starts_the_download() {
    let (plays, clock) = plays();
    let skipped = tokio::spawn(
        plays
            .hold(PHONE, "ext-1", Duration::from_secs(120))
            .unwrap()
            .listened(),
    );
    clock.advance(12);
    plays.scrobbled(PHONE, "ext-1", true);
    assert!(!skipped.await.unwrap());

    let played = tokio::spawn(
        plays
            .hold(PHONE, "ext-2", Duration::from_secs(120))
            .unwrap()
            .listened(),
    );
    clock.advance(45);
    // A finish of another song changes nothing.
    plays.scrobbled(PHONE, "ext-9", true);
    settle().await;
    assert!(!played.is_finished());
    plays.scrobbled(PHONE, "ext-2", true);
    assert!(
        played.await.unwrap(),
        "finished past the skip window: no more waiting"
    );
}

#[tokio::test]
async fn a_song_started_again_keeps_its_first_plays_time() {
    let (plays, clock) = plays();
    let waited = tokio::spawn(
        plays
            .hold(PHONE, "ext-1", Duration::from_secs(30))
            .unwrap()
            .listened(),
    );
    clock.advance(20);
    assert!(plays.hold(PHONE, "ext-1", Duration::from_secs(30)).is_none());
    clock.advance(10);
    assert!(waited.await.unwrap());
}

fn heard(video_id: &str) -> HeardRecord {
    HeardRecord {
        heard_at: chrono::Utc::now(),
        source: octo_core::fingerprint::heart_gate::HeardSource::Video {
            id: video_id.to_string(),
            size: None,
            content_type: "audio/mp4".to_string(),
            itag: None,
        },
        sample_id: None,
        seconds: Some(200),
        server_made: false,
    }
}

#[tokio::test]
async fn marked_play_paused_at_two_seconds_never_downloads() {
    let (plays, clock) = plays();
    let ticket = plays
        .hold_play(
            PHONE,
            "alice",
            "ext-1",
            Some("e1.0"),
            None,
            Duration::from_secs(40),
            true,
        )
        .unwrap();
    let waited = tokio::spawn(ticket.listened());

    let s1 = plays.next_seq();
    assert!(plays.reported(
        PHONE,
        "alice",
        "ext-1",
        ReportState::Playing,
        0,
        1.0,
        Some("e1.0"),
        true,
        plays.now(),
        s1
    ));
    clock.advance(2);
    let s2 = plays.next_seq();
    assert!(plays.reported(
        PHONE,
        "alice",
        "ext-1",
        ReportState::Paused,
        2_000,
        1.0,
        Some("e1.0"),
        true,
        plays.now(),
        s2
    ));

    clock.advance(3600);
    settle().await;
    assert!(!waited.is_finished(), "paused play must never download");
}

#[tokio::test]
async fn twenty_seconds_then_long_pause_then_twenty_seconds_downloads() {
    let (plays, clock) = plays();
    let ticket = plays
        .hold_play(
            PHONE,
            "alice",
            "ext-1",
            Some("e1.0"),
            None,
            Duration::from_secs(40),
            true,
        )
        .unwrap();
    let waited = tokio::spawn(ticket.listened());

    for (adv, state, pos) in [
        (0, ReportState::Playing, 0),
        (10, ReportState::Playing, 10_000),
        (10, ReportState::Paused, 20_000),
        (4200, ReportState::Playing, 20_000),
        (10, ReportState::Playing, 30_000),
    ] {
        clock.advance(adv);
        let seq = plays.next_seq();
        assert!(plays.reported(
            PHONE,
            "alice",
            "ext-1",
            state,
            pos,
            1.0,
            Some("e1.0"),
            true,
            plays.now(),
            seq
        ));
    }
    settle().await;
    assert!(!waited.is_finished(), "30 s heard is not 40 s");

    clock.advance(10);
    let seq = plays.next_seq();
    assert!(
        !plays.reported(
            PHONE,
            "alice",
            "ext-1",
            ReportState::Playing,
            40_000,
            1.0,
            Some("e1.0"),
            true,
            plays.now(),
            seq
        ),
        "once ready, octoListening turns false"
    );
    assert!(waited.await.unwrap());
}

#[tokio::test]
async fn forward_seek_and_backward_seek_cannot_bypass_real_playing_time() {
    let (plays, clock) = plays();
    let ticket = plays
        .hold_play(
            PHONE,
            "alice",
            "ext-1",
            Some("e1.0"),
            None,
            Duration::from_secs(40),
            true,
        )
        .unwrap();
    let waited = tokio::spawn(ticket.listened());

    let s1 = plays.next_seq();
    plays.reported(
        PHONE,
        "alice",
        "ext-1",
        ReportState::Playing,
        5_000,
        1.0,
        Some("e1.0"),
        true,
        plays.now(),
        s1,
    );
    clock.advance(12);
    let s2 = plays.next_seq();
    assert!(plays.reported(
        PHONE,
        "alice",
        "ext-1",
        ReportState::Playing,
        200_000,
        1.0,
        Some("e1.0"),
        true,
        plays.now(),
        s2
    ));
    settle().await;
    assert!(!waited.is_finished(), "seek 5s->200s adds at most 12s wall time");

    // Backward seek after a 60 s silent gap while beating caps dwall to 15 s * rate (total 27 s < 40 s).
    clock.advance(60);
    let s3 = plays.next_seq();
    assert!(plays.reported(
        PHONE,
        "alice",
        "ext-1",
        ReportState::Playing,
        10_000,
        1.0,
        Some("e1.0"),
        true,
        plays.now(),
        s3
    ));
    settle().await;
    assert!(
        !waited.is_finished(),
        "backward seek while beating caps dwall to 15 s"
    );
}

#[tokio::test]
async fn marked_silence_never_downloads_and_nine_waits_evict_oldest() {
    let (plays, clock) = plays();
    let first = tokio::spawn(
        plays
            .hold_play(
                PHONE,
                "alice",
                "ext-0",
                Some("e0.0"),
                None,
                Duration::from_secs(40),
                true,
            )
            .unwrap()
            .listened(),
    );
    let s1 = plays.next_seq();
    plays.reported(
        PHONE,
        "alice",
        "ext-0",
        ReportState::Playing,
        0,
        1.0,
        Some("e0.0"),
        true,
        plays.now(),
        s1,
    );
    clock.advance(600);
    settle().await;
    assert!(!first.is_finished(), "dead marked app never downloads on timer");

    let mut rest = Vec::new();
    for i in 1..=MAX_WAITS_PER_LISTENER {
        let song = format!("ext-{i}");
        let tok = format!("e{i}.0");
        rest.push(tokio::spawn(
            plays
                .hold_play(
                    PHONE,
                    "alice",
                    &song,
                    Some(&tok),
                    None,
                    Duration::from_secs(40),
                    true,
                )
                .unwrap()
                .listened(),
        ));
    }
    assert!(!first.await.unwrap(), "9th wait evicts the oldest not-ready wait");
    for task in &rest {
        assert!(!task.is_finished());
    }
}

#[tokio::test]
async fn timer_early_wake_does_not_download_early_and_ready_wait_survives_early_scrobble() {
    let (plays, clock) = plays();
    let ticket = plays.hold(PHONE, "ext-1", Duration::from_secs(40)).unwrap();
    let waited = tokio::spawn(ticket.listened());
    clock.advance(10);
    // Same-song hold refreshes without waking into early completion.
    assert!(plays.hold(PHONE, "ext-1", Duration::from_secs(40)).is_none());
    settle().await;
    assert!(!waited.is_finished(), "10 s is not 40 s");
    clock.advance(30);
    assert!(waited.await.unwrap());

    // A short interlude whose wait (20 s) became ready before SKIP_WINDOW (30 s) survives a
    // finished scrobble at 25 s before the spawned task removes it.
    let short_ticket = plays
        .hold_play(
            PHONE,
            "alice",
            "ext-short",
            Some("s1.0"),
            None,
            Duration::from_secs(20),
            true,
        )
        .unwrap();
    let s1 = plays.next_seq();
    plays.reported(
        PHONE,
        "alice",
        "ext-short",
        ReportState::Playing,
        0,
        1.0,
        Some("s1.0"),
        true,
        plays.now(),
        s1,
    );
    clock.advance(20);
    let s2 = plays.next_seq();
    assert!(!plays.reported(
        PHONE,
        "alice",
        "ext-short",
        ReportState::Playing,
        20_000,
        1.0,
        Some("s1.0"),
        true,
        plays.now(),
        s2
    ));
    clock.advance(5);
    plays.scrobbled(PHONE, "ext-short", true);
    assert!(
        short_ticket.listened().await,
        "already-ready wait must not be dropped by <30 s scrobble"
    );
}

#[tokio::test]
async fn token_isolation_cross_ip_cast_handoff_and_defensive_uniqueness() {
    let (plays, clock) = plays();
    let cast1 = ListeningPlays::player_key("alice", Some("10.0.0.50".parse().unwrap()), "octo");
    let cast2 = ListeningPlays::player_key("alice", Some("10.0.0.51".parse().unwrap()), "octo");
    // Older token-less wait on PHONE must not steal tokenized reports for the cast wait.
    let _old_phone = plays.hold(PHONE, "ext-1", Duration::from_secs(40)).unwrap();
    let cast_ticket = plays
        .hold_play(
            &cast1,
            "alice",
            "ext-1",
            Some("e7.0"),
            None,
            Duration::from_secs(40),
            true,
        )
        .unwrap();
    let waited = tokio::spawn(cast_ticket.listened());

    // Wrong listener or wrong song never touches the wait.
    let s_bob = plays.next_seq();
    assert!(!plays.reported(
        DESK,
        "bob",
        "ext-1",
        ReportState::Playing,
        0,
        1.0,
        Some("e7.0"),
        true,
        plays.now(),
        s_bob
    ));
    let s_song = plays.next_seq();
    assert!(!plays.reported(
        PHONE,
        "alice",
        "ext-2",
        ReportState::Playing,
        0,
        1.0,
        Some("e7.0"),
        true,
        plays.now(),
        s_song
    ));
    let s_empty = plays.next_seq();
    assert!(!plays.reported(
        PHONE,
        "",
        "ext-1",
        ReportState::Playing,
        0,
        1.0,
        Some("e7.0"),
        true,
        plays.now(),
        s_empty
    ));

    // Phone reports for Cast #1 for 20 s.
    let s1 = plays.next_seq();
    assert!(plays.reported(
        PHONE,
        "alice",
        "ext-1",
        ReportState::Playing,
        0,
        1.0,
        Some("e7.0"),
        true,
        plays.now(),
        s1
    ));
    clock.advance(20);
    let s2 = plays.next_seq();
    assert!(plays.reported(
        PHONE,
        "alice",
        "ext-1",
        ReportState::Paused,
        20_000,
        1.0,
        Some("e7.0"),
        true,
        plays.now(),
        s2
    ));

    // Cast #1 -> Cast #2 handoff keeps same token across IP: hold deduplicates and preserves 20 s heard.
    assert!(
        plays
            .hold_play(
                &cast2,
                "alice",
                "ext-1",
                Some("e7.0"),
                None,
                Duration::from_secs(40),
                true
            )
            .is_none(),
        "cross-IP handoff with same token must reuse wait"
    );
    clock.advance(5);
    let s3 = plays.next_seq();
    assert!(plays.reported(
        PHONE,
        "alice",
        "ext-1",
        ReportState::Playing,
        20_000,
        1.0,
        Some("e7.0"),
        true,
        plays.now(),
        s3
    ));
    clock.advance(20);
    let s4 = plays.next_seq();
    assert!(!plays.reported(
        PHONE,
        "alice",
        "ext-1",
        ReportState::Playing,
        40_000,
        1.0,
        Some("e7.0"),
        true,
        plays.now(),
        s4
    ));
    assert!(waited.await.unwrap());

    // Step 2 defensive uniqueness guard: two raw waits with same (who, song, token) at two keys.
    let (plays2, _) = self::plays();
    let _a = plays2.push_raw_wait_for_test(&cast1, "alice", "ext-9", Some("dup.0"), Duration::from_secs(40));
    let _b = plays2.push_raw_wait_for_test(&cast2, "alice", "ext-9", Some("dup.0"), Duration::from_secs(40));
    let s_dup = plays2.next_seq();
    assert!(!plays2.reported(
        PHONE,
        "alice",
        "ext-9",
        ReportState::Playing,
        0,
        1.0,
        Some("dup.0"),
        true,
        plays2.now(),
        s_dup
    ));
}

#[tokio::test]
async fn unmarked_reporter_counts_while_playing_and_handles_fractional_rate() {
    let (plays, clock) = plays();
    let feishin = ListeningPlays::player_key("alice", Some("10.0.0.8".parse().unwrap()), "feishin");
    plays.note_reporter(&feishin);

    // Paused third-party song never downloads.
    let paused_ticket = plays
        .hold_play(
            &feishin,
            "alice",
            "ext-p",
            None,
            None,
            Duration::from_secs(40),
            false,
        )
        .unwrap();
    let paused_task = tokio::spawn(paused_ticket.listened());
    let s1 = plays.next_seq();
    plays.reported(
        &feishin,
        "alice",
        "ext-p",
        ReportState::Playing,
        0,
        1.0,
        None,
        false,
        plays.now(),
        s1,
    );
    clock.advance(10);
    let s2 = plays.next_seq();
    plays.reported(
        &feishin,
        "alice",
        "ext-p",
        ReportState::Paused,
        10_000,
        1.0,
        None,
        false,
        plays.now(),
        s2,
    );
    clock.advance(300);
    settle().await;
    assert!(
        !paused_task.is_finished(),
        "paused unmarked reporter never downloads"
    );

    // Fractional rate 3.0 on HandClock wakes on Playing and finishes cleanly without busy-spin.
    let fast_ticket = plays
        .hold_play(
            &feishin,
            "alice",
            "ext-fast",
            None,
            None,
            Duration::from_secs(40),
            false,
        )
        .unwrap();
    let fast_task = tokio::spawn(fast_ticket.listened());
    settle().await;
    let s3 = plays.next_seq();
    plays.reported(
        &feishin,
        "alice",
        "ext-fast",
        ReportState::Playing,
        0,
        3.0,
        None,
        false,
        plays.now(),
        s3,
    );
    settle().await;
    clock.advance_ms(13_333);
    settle().await;
    assert!(!fast_task.is_finished(), "ceil(40000 / 3.0) = 13334 ms");
    clock.advance_ms(1);
    assert!(fast_task.await.unwrap());
}

#[tokio::test]
async fn restart_keeps_heard_time_updates_heard_record_and_same_token_preserves_last() {
    let (plays, clock) = plays();
    let ticket = plays
        .hold_play(
            PHONE,
            "alice",
            "ext-1",
            Some("e1.0"),
            Some(heard("vid-old")),
            Duration::from_secs(40),
            true,
        )
        .unwrap();
    let waited = tokio::spawn(ticket.listened_heard());

    let s1 = plays.next_seq();
    plays.reported(
        PHONE,
        "alice",
        "ext-1",
        ReportState::Playing,
        0,
        1.0,
        Some("e1.0"),
        true,
        plays.now(),
        s1,
    );
    clock.advance(20);
    let s2 = plays.next_seq();
    plays.reported(
        PHONE,
        "alice",
        "ext-1",
        ReportState::Playing,
        20_000,
        1.0,
        Some("e1.0"),
        true,
        plays.now(),
        s2,
    );

    // Restart with new token replaces heard record and clears last, keeping 20 s heard.
    assert!(
        plays
            .hold_play(
                PHONE,
                "alice",
                "ext-1",
                Some("e1.1"),
                Some(heard("vid-new")),
                Duration::from_secs(40),
                true
            )
            .is_none()
    );
    // Same-token byte-0 reconnect preserves last once established.
    let s3 = plays.next_seq();
    plays.reported(
        PHONE,
        "alice",
        "ext-1",
        ReportState::Playing,
        0,
        1.0,
        Some("e1.1"),
        true,
        plays.now(),
        s3,
    );
    clock.advance(10);
    assert!(
        plays
            .hold_play(
                PHONE,
                "alice",
                "ext-1",
                Some("e1.1"),
                None,
                Duration::from_secs(40),
                true
            )
            .is_none()
    );
    clock.advance(10);
    let s4 = plays.next_seq();
    assert!(!plays.reported(
        PHONE,
        "alice",
        "ext-1",
        ReportState::Playing,
        20_000,
        1.0,
        Some("e1.1"),
        true,
        plays.now(),
        s4
    ));
    let returned = waited
        .await
        .unwrap()
        .expect("should complete")
        .expect("heard record");
    assert_eq!(returned.source.video_id(), Some("vid-new"));
}

#[tokio::test]
async fn tokenless_starting_of_other_song_drops_timer_and_tokenless_wait_but_paused_or_playing_does_not() {
    let (plays, clock) = plays();
    // 1. Timer wait is NOT dropped by paused or playing of another song, IS dropped by tokenless starting.
    let timer = tokio::spawn(
        plays
            .hold_play(
                PHONE,
                "alice",
                "ext-1",
                None,
                None,
                Duration::from_secs(40),
                false,
            )
            .unwrap()
            .listened(),
    );
    let s1 = plays.next_seq();
    plays.reported(
        PHONE,
        "alice",
        "other",
        ReportState::Paused,
        1_000,
        1.0,
        None,
        false,
        plays.now(),
        s1,
    );
    let s2 = plays.next_seq();
    plays.reported(
        PHONE,
        "alice",
        "other",
        ReportState::Playing,
        2_000,
        1.0,
        None,
        false,
        plays.now(),
        s2,
    );
    assert!(plays.could_match("ext-1", ReportState::Playing, None, false));

    let s3 = plays.next_seq();
    plays.reported(
        PHONE,
        "alice",
        "other",
        ReportState::Starting,
        0,
        1.0,
        None,
        false,
        plays.now(),
        s3,
    );
    assert!(!timer.await.unwrap());

    // 2. Tokenless Reports wait (marked=false, reporter key) IS dropped by tokenless starting of another song.
    plays.note_reporter(PHONE);
    let rep = tokio::spawn(
        plays
            .hold_play(
                PHONE,
                "alice",
                "ext-2",
                None,
                None,
                Duration::from_secs(40),
                false,
            )
            .unwrap()
            .listened(),
    );
    let s4 = plays.next_seq();
    plays.reported(
        PHONE,
        "alice",
        "ext-2",
        ReportState::Playing,
        0,
        1.0,
        None,
        false,
        plays.now(),
        s4,
    );
    clock.advance(5);
    let s5 = plays.next_seq();
    plays.reported(
        PHONE,
        "alice",
        "other-2",
        ReportState::Starting,
        0,
        1.0,
        None,
        false,
        plays.now(),
        s5,
    );
    assert!(!rep.await.unwrap());
}

#[tokio::test]
async fn marked_reports_never_poison_reporting_keys_for_unmarked_timer_clients() {
    let (plays, clock) = plays();
    let marked = tokio::spawn(
        plays
            .hold_play(
                PHONE,
                "alice",
                "ext-new",
                Some("e1.0"),
                None,
                Duration::from_secs(40),
                true,
            )
            .unwrap()
            .listened(),
    );
    let s1 = plays.next_seq();
    assert!(plays.reported(
        PHONE,
        "alice",
        "ext-new",
        ReportState::Playing,
        0,
        1.0,
        Some("e1.0"),
        true,
        plays.now(),
        s1,
    ));
    // Older app sharing PHONE key starts unmarked stream: must get Timer (not pending Reports).
    let legacy = tokio::spawn(
        plays
            .hold_play(
                PHONE,
                "alice",
                "ext-old",
                None,
                None,
                Duration::from_secs(40),
                false,
            )
            .unwrap()
            .listened(),
    );
    clock.advance(40);
    assert!(
        legacy.await.unwrap(),
        "unmarked client on same key must still get Timer"
    );

    let s2 = plays.next_seq();
    plays.reported(
        PHONE,
        "alice",
        "ext-new",
        ReportState::Stopped,
        1_000,
        1.0,
        Some("e1.0"),
        true,
        plays.now(),
        s2,
    );
    assert!(!marked.await.unwrap());
}

#[tokio::test]
async fn preloaded_next_song_does_not_drop_current_and_waits_for_its_own_playing_time() {
    let (plays, clock) = plays();
    let a = tokio::spawn(
        plays
            .hold_play(
                PHONE,
                "alice",
                "ext-a",
                Some("e1.0"),
                None,
                Duration::from_secs(40),
                true,
            )
            .unwrap()
            .listened(),
    );
    let s1 = plays.next_seq();
    plays.reported(
        PHONE,
        "alice",
        "ext-a",
        ReportState::Playing,
        0,
        1.0,
        Some("e1.0"),
        true,
        plays.now(),
        s1,
    );
    clock.advance(20);
    let s2 = plays.next_seq();
    plays.reported(
        PHONE,
        "alice",
        "ext-a",
        ReportState::Playing,
        20_000,
        1.0,
        Some("e1.0"),
        true,
        plays.now(),
        s2,
    );

    // Song B preloads early while A is playing.
    let b = tokio::spawn(
        plays
            .hold_play(
                PHONE,
                "alice",
                "ext-b",
                Some("e2.0"),
                None,
                Duration::from_secs(40),
                true,
            )
            .unwrap()
            .listened(),
    );
    clock.advance(20);
    let s3 = plays.next_seq();
    assert!(!plays.reported(
        PHONE,
        "alice",
        "ext-a",
        ReportState::Playing,
        40_000,
        1.0,
        Some("e1.0"),
        true,
        plays.now(),
        s3
    ));
    assert!(a.await.unwrap(), "A finishes cleanly");
    assert!(!b.is_finished(), "B must not be ready or dropped");

    // B plays 10 s and is stopped -> dropped.
    let s4 = plays.next_seq();
    plays.reported(
        PHONE,
        "alice",
        "ext-b",
        ReportState::Starting,
        0,
        1.0,
        Some("e2.0"),
        true,
        plays.now(),
        s4,
    );
    let s5 = plays.next_seq();
    plays.reported(
        PHONE,
        "alice",
        "ext-b",
        ReportState::Playing,
        0,
        1.0,
        Some("e2.0"),
        true,
        plays.now(),
        s5,
    );
    clock.advance(10);
    let s6 = plays.next_seq();
    assert!(!plays.reported(
        PHONE,
        "alice",
        "ext-b",
        ReportState::Stopped,
        10_000,
        1.0,
        Some("e2.0"),
        true,
        plays.now(),
        s6
    ));
    assert!(!b.await.unwrap(), "stopped at 10 s never downloads");
}

#[tokio::test]
async fn rate_two_reaches_forty_seconds_in_twenty_wall_seconds() {
    let (plays, clock) = plays();
    let waited = tokio::spawn(
        plays
            .hold_play(
                PHONE,
                "alice",
                "ext-1",
                Some("e1.0"),
                None,
                Duration::from_secs(40),
                true,
            )
            .unwrap()
            .listened(),
    );
    let s1 = plays.next_seq();
    plays.reported(
        PHONE,
        "alice",
        "ext-1",
        ReportState::Playing,
        0,
        2.0,
        Some("e1.0"),
        true,
        plays.now(),
        s1,
    );
    clock.advance(20);
    let s2 = plays.next_seq();
    assert!(!plays.reported(
        PHONE,
        "alice",
        "ext-1",
        ReportState::Playing,
        40_000,
        2.0,
        Some("e1.0"),
        true,
        plays.now(),
        s2
    ));
    assert!(waited.await.unwrap());
}

#[tokio::test]
async fn restore_at_two_minutes_credits_zero_on_first_report_and_stale_arrival_is_ignored() {
    let (plays, clock) = plays();
    let waited = tokio::spawn(
        plays
            .hold_play(
                PHONE,
                "alice",
                "ext-1",
                Some("e1.0"),
                None,
                Duration::from_secs(40),
                true,
            )
            .unwrap()
            .listened(),
    );
    clock.advance(45);
    let s1 = plays.next_seq();
    assert!(plays.reported(
        PHONE,
        "alice",
        "ext-1",
        ReportState::Playing,
        120_000,
        1.0,
        Some("e1.0"),
        true,
        plays.now(),
        s1
    ));
    settle().await;
    assert!(
        !waited.is_finished(),
        "first report at 120 s after 45 s idle gains 0 ms"
    );

    // Out-of-order arrival: newer Paused (seq 3, t=55.2s) applied before older Playing (seq 2, t=55.0s).
    clock.advance(10);
    let stale_now = plays.now();
    let stale_seq = plays.next_seq();
    clock.advance_ms(200);
    let newer_now = plays.now();
    let newer_seq = plays.next_seq();

    assert!(plays.reported(
        PHONE,
        "alice",
        "ext-1",
        ReportState::Paused,
        130_200,
        1.0,
        Some("e1.0"),
        true,
        newer_now,
        newer_seq
    ));
    // Stale older Playing must be ignored and leave last in Paused.
    assert!(plays.reported(
        PHONE,
        "alice",
        "ext-1",
        ReportState::Playing,
        130_000,
        1.0,
        Some("e1.0"),
        true,
        stale_now,
        stale_seq
    ));
    clock.advance(3600);
    let s4 = plays.next_seq();
    assert!(plays.reported(
        PHONE,
        "alice",
        "ext-1",
        ReportState::Playing,
        130_200,
        1.0,
        Some("e1.0"),
        true,
        plays.now(),
        s4
    ));
    settle().await;
    assert!(
        !waited.is_finished(),
        "stale Playing must not have restarted counting across the pause"
    );
}

#[tokio::test]
async fn marked_starting_and_blank_who_protect_older_clients_and_never_leak() {
    let (plays, clock) = plays();
    // Older Octo 1.15 app starts a Timer wait on PHONE.
    let old_wait = tokio::spawn(
        plays
            .hold_play(
                PHONE,
                "alice",
                "ext-old",
                None,
                None,
                Duration::from_secs(40),
                false,
            )
            .unwrap()
            .listened(),
    );
    // New Octo app on same PHONE sends a marked `starting` report for another song.
    let s1 = plays.next_seq();
    assert!(!plays.reported(
        PHONE,
        "alice",
        "ext-new",
        ReportState::Starting,
        0,
        1.0,
        Some("e2.0"),
        true,
        plays.now(),
        s1
    ));
    clock.advance(40);
    assert!(
        old_wait.await.unwrap(),
        "marked starting must not drop older app's Timer wait"
    );

    // Blank listener with octoBeats=1 falls back to Timer (never leaks unreachable wait).
    let unnamed = ListeningPlays::player_key("", Some("10.0.0.5".parse().unwrap()), "octo");
    let anon = tokio::spawn(
        plays
            .hold_play(
                &unnamed,
                "",
                "ext-anon",
                Some("a1.0"),
                None,
                Duration::from_secs(30),
                true,
            )
            .unwrap()
            .listened(),
    );
    clock.advance(30);
    assert!(anon.await.unwrap(), "blank listener uses Timer fallback");
}

#[tokio::test]
async fn dropped_ready_and_pending_tickets_never_leak_or_wedge_wait_cap() {
    let (plays, clock) = plays();
    // Create MAX_WAITS_PER_LISTENER waits, mark them ready via reported(), and drop the tickets
    // without ever awaiting listened_heard(). Previously these left zombie `ready: true` entries
    // that could never be evicted and wedged the listener's wait cap.
    for i in 0..MAX_WAITS_PER_LISTENER {
        let song = format!("ext-zombie-{i}");
        let tok = format!("z{i}.0");
        let ticket = plays
            .hold_play(
                PHONE,
                "alice",
                &song,
                Some(&tok),
                None,
                Duration::from_secs(10),
                true,
            )
            .expect("ticket");
        let s1 = plays.next_seq();
        assert!(plays.reported(
            PHONE,
            "alice",
            &song,
            ReportState::Playing,
            0,
            1.0,
            Some(&tok),
            true,
            plays.now(),
            s1,
        ));
        clock.advance(10);
        let s2 = plays.next_seq();
        assert!(!plays.reported(
            PHONE,
            "alice",
            &song,
            ReportState::Playing,
            10_000,
            1.0,
            Some(&tok),
            true,
            plays.now(),
            s2,
        ));
        drop(ticket);
    }
    assert!(
        plays.is_empty(),
        "dropped ready tickets must clean up their waits"
    );

    // Also drop a pending (not-ready) ticket and verify reported() no longer matches it.
    let pending = plays
        .hold_play(
            PHONE,
            "alice",
            "ext-dropped-pending",
            Some("p1.0"),
            None,
            Duration::from_secs(30),
            true,
        )
        .expect("pending ticket");
    drop(pending);
    assert!(plays.is_empty());
    let s3 = plays.next_seq();
    assert!(!plays.reported(
        PHONE,
        "alice",
        "ext-dropped-pending",
        ReportState::Playing,
        0,
        1.0,
        Some("p1.0"),
        true,
        plays.now(),
        s3,
    ));

    // A fresh wait for alice must not be immediately evicted.
    let fresh = plays
        .hold_play(
            PHONE,
            "alice",
            "ext-fresh",
            Some("f1.0"),
            None,
            Duration::from_secs(10),
            true,
        )
        .expect("fresh ticket");
    let waited = tokio::spawn(fresh.listened());
    let s4 = plays.next_seq();
    assert!(plays.reported(
        PHONE,
        "alice",
        "ext-fresh",
        ReportState::Playing,
        0,
        1.0,
        Some("f1.0"),
        true,
        plays.now(),
        s4,
    ));
    clock.advance(10);
    let s5 = plays.next_seq();
    assert!(!plays.reported(
        PHONE,
        "alice",
        "ext-fresh",
        ReportState::Playing,
        10_000,
        1.0,
        Some("f1.0"),
        true,
        plays.now(),
        s5,
    ));
    assert!(waited.await.unwrap());
}
