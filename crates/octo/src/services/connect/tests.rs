//! Octo Connect's hub as devices live it: who sees whom, commands and their answers, pressing
//! play on a second device, moving playback, signing off, revoked sign-ins, and the limits.

use std::time::Duration;

use serde_json::{Value, json};

use super::hub::{
    ANSWER_WAIT, AckOutcome, COALESCE, ConnectError, ConnectHub, ConnectSession, GRACE, OpenRefusal,
    STREAMS_PER_USER, Subscription, TRANSFER_WAIT, plan_transfer,
};
use super::types::{
    AckRequest, ClientConnectAction, CommandRequest, DeviceCapabilities, NowPlayingTrack, PlaybackReport,
    QueueTrackSummary, ReportRequest, TrackKind, TransferRequest,
};

fn session(user: &str, device: &str) -> ConnectSession {
    ConnectSession {
        username: user.to_string(),
        device_id: device.to_string(),
        base_device_id: device.to_string(),
        api_key_id: None,
    }
}

fn track(id: &str, kind: TrackKind) -> NowPlayingTrack {
    NowPlayingTrack {
        track_id: Some(id.to_string()),
        title: format!("Song {id}"),
        artist: "Artist".into(),
        album: "Album".into(),
        cover_art_id: None,
        duration_ms: 240_000,
        kind,
        playable_remotely: kind != TrackKind::Local,
        station_id: None,
        station_uuid: None,
        station_name: None,
    }
}

fn receiver() -> PlaybackReport {
    PlaybackReport {
        capabilities: DeviceCapabilities {
            can_receive_playback: true,
            can_control_volume: true,
            can_play_outside: true,
            can_play_radio: true,
            autoplay_restricted: false,
        },
        ..Default::default()
    }
}

fn playing(ids: &[&str], index: usize) -> PlaybackReport {
    PlaybackReport {
        playing: true,
        position_ms: 30_000,
        current: Some(track(ids[index], TrackKind::Library)),
        queue_index: Some(index),
        queue_count: ids.len(),
        queue_revision: 1,
        queue_track_ids: Some(ids.iter().map(|s| s.to_string()).collect()),
        ..receiver()
    }
}

/// The next event named `name`, skipping keepalives and other events; `None` when the stream
/// ends or nothing comes within `within`.
async fn next_named(sub: &mut Subscription, name: &str, within: Duration) -> Option<Value> {
    let deadline = tokio::time::Instant::now() + within;
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let (bytes, _) = tokio::time::timeout(left, sub.next_bytes()).await.ok()??;
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let Some(event) = text.lines().find_map(|l| l.strip_prefix("event: ")) else {
            continue;
        };
        if event != name {
            continue;
        }
        let data = text.lines().find_map(|l| l.strip_prefix("data: "))?;
        return serde_json::from_str(data).ok();
    }
}

const SOON: Duration = Duration::from_secs(1);

fn command(target: &str, id: &str, action: ClientConnectAction) -> CommandRequest {
    CommandRequest {
        target_device_id: target.to_string(),
        command_id: id.to_string(),
        action,
    }
}

fn ack(id: &str, ok: bool) -> AckRequest {
    AckRequest {
        command_id: id.to_string(),
        from_device_id: None,
        ok,
        error_code: None,
        message: None,
    }
}

fn move_to(to: &str) -> TransferRequest {
    TransferRequest {
        from_device_id: None,
        to_device_id: to.into(),
        play: true,
    }
}

#[tokio::test(start_paused = true)]
async fn a_late_answer_stops_the_late_starter_and_the_music_stays_put() {
    let hub = ConnectHub::new(512);
    let mut pc = hub.open(&session("sam", "pc"), "PC").expect("opens");
    let mut phone = hub.open(&session("sam", "phone"), "Phone").expect("opens");
    hub.publish(&session("sam", "pc"), playing(&["a"], 0).into())
        .expect("reports");
    hub.publish(&session("sam", "phone"), receiver().into())
        .expect("reports");
    let result = hub
        .transfer(&session("sam", "pc"), &move_to("phone"))
        .await
        .expect("answered");
    assert_eq!(result.error_code.as_deref(), Some("target_unresponsive"));
    let load = next_named(&mut phone, "command", SOON)
        .await
        .expect("the queue came");
    assert!(load["action"]["expiresAtServerMs"].as_i64().is_some());
    let id = load["commandId"].as_str().expect("an id").to_string();
    assert_eq!(
        hub.ack(&session("sam", "phone"), &ack(&id, true)),
        AckOutcome::Expired
    );
    let stop = next_named(&mut phone, "command", SOON)
        .await
        .expect("told to stop");
    assert_eq!(stop["action"]["reason"], "transfer_expired");
    assert!(next_named(&mut pc, "command", SOON).await.is_none());
    assert_eq!(hub.devices("sam")["activeDeviceId"], "pc");
}

#[tokio::test(start_paused = true)]
async fn a_move_finishes_even_when_the_asking_device_went_away() {
    let hub = ConnectHub::new(512);
    let mut pc = hub.open(&session("sam", "pc"), "PC").expect("opens");
    let mut phone = hub.open(&session("sam", "phone"), "Phone").expect("opens");
    hub.publish(&session("sam", "pc"), playing(&["a"], 0).into())
        .expect("reports");
    hub.publish(&session("sam", "phone"), receiver().into())
        .expect("reports");
    let asking = {
        let hub = hub.clone();
        tokio::spawn(async move { hub.transfer(&session("sam", "phone"), &move_to("phone")).await })
    };
    let load = next_named(&mut phone, "command", SOON)
        .await
        .expect("the queue came");
    asking.abort();
    let _ = asking.await;
    let id = load["commandId"].as_str().expect("an id").to_string();
    assert_eq!(
        hub.ack(&session("sam", "phone"), &ack(&id, true)),
        AckOutcome::Relayed
    );
    let pause = next_named(&mut pc, "command", SOON).await.expect("the pc pauses");
    assert_eq!(pause["action"]["reason"], "transferred");
    assert_eq!(hub.devices("sam")["activeDeviceId"], "phone");
}

#[tokio::test(start_paused = true)]
async fn a_third_device_playing_its_own_music_is_told_another_plays_not_that_its_music_moved() {
    let hub = ConnectHub::new(512);
    let mut pc = hub.open(&session("sam", "pc"), "PC").expect("opens");
    let mut phone = hub.open(&session("sam", "phone"), "Phone").expect("opens");
    let mut tablet = hub.open(&session("sam", "tablet"), "Tablet").expect("opens");
    hub.publish(&session("sam", "pc"), playing(&["a", "b"], 0).into())
        .expect("reports");
    let mut pressed = playing(&["c"], 0);
    pressed.explicit_play = true;
    hub.publish(&session("sam", "tablet"), pressed.into())
        .expect("reports");
    let _ = next_named(&mut pc, "command", SOON)
        .await
        .expect("the pc hears of the tablet");
    hub.publish(&session("sam", "pc"), playing(&["a", "b"], 0).into())
        .expect("reports");
    hub.publish(&session("sam", "phone"), receiver().into())
        .expect("reports");
    let request = TransferRequest {
        from_device_id: Some("pc".into()),
        ..move_to("phone")
    };
    let asking = {
        let hub = hub.clone();
        tokio::spawn(async move { hub.transfer(&session("sam", "phone"), &request).await })
    };
    let load = next_named(&mut phone, "command", SOON)
        .await
        .expect("the queue came");
    let id = load["commandId"].as_str().expect("an id").to_string();
    assert_eq!(
        hub.ack(&session("sam", "phone"), &ack(&id, true)),
        AckOutcome::Relayed
    );
    let moved = next_named(&mut pc, "command", SOON).await.expect("the pc pauses");
    assert_eq!(moved["action"]["reason"], "transferred");
    let elsewhere = next_named(&mut tablet, "command", SOON)
        .await
        .expect("the tablet pauses");
    assert_eq!(elsewhere["action"]["reason"], "playing_elsewhere");
    assert_eq!(elsewhere["action"]["byDeviceName"], "Phone");
    assert_eq!(hub.devices("sam")["activeDeviceId"], "phone");
    let _ = asking.await;
}

#[tokio::test(start_paused = true)]
async fn a_move_finishes_when_the_controller_signs_off_before_the_answer() {
    let hub = ConnectHub::new(512);
    let mut pc = hub.open(&session("sam", "pc"), "PC").expect("opens");
    let mut phone = hub.open(&session("sam", "phone"), "Phone").expect("opens");
    let _tablet = hub.open(&session("sam", "tablet"), "Tablet").expect("opens");
    hub.publish(&session("sam", "pc"), playing(&["a"], 0).into())
        .expect("reports");
    hub.publish(&session("sam", "phone"), receiver().into())
        .expect("reports");
    let asking = {
        let hub = hub.clone();
        tokio::spawn(async move { hub.transfer(&session("sam", "tablet"), &move_to("phone")).await })
    };
    let load = next_named(&mut phone, "command", SOON)
        .await
        .expect("the queue came");
    hub.leave(&session("sam", "tablet"));
    let id = load["commandId"].as_str().expect("an id").to_string();
    assert_eq!(
        hub.ack(&session("sam", "phone"), &ack(&id, true)),
        AckOutcome::Relayed
    );
    let pause = next_named(&mut pc, "command", SOON).await.expect("the pc pauses");
    assert_eq!(pause["action"]["reason"], "transferred");
    assert_eq!(hub.devices("sam")["activeDeviceId"], "phone");
    let _ = asking.await;
}

#[tokio::test(start_paused = true)]
async fn a_late_answer_never_stops_the_device_that_now_plays() {
    let hub = ConnectHub::new(512);
    let _pc = hub.open(&session("sam", "pc"), "PC").expect("opens");
    let mut phone = hub.open(&session("sam", "phone"), "Phone").expect("opens");
    hub.publish(&session("sam", "pc"), playing(&["a"], 0).into())
        .expect("reports");
    hub.publish(&session("sam", "phone"), receiver().into())
        .expect("reports");
    let first = hub
        .transfer(&session("sam", "pc"), &move_to("phone"))
        .await
        .expect("answered");
    assert_eq!(first.error_code.as_deref(), Some("target_unresponsive"));
    let late = next_named(&mut phone, "command", SOON).await.expect("first load");
    let retry = {
        let hub = hub.clone();
        tokio::spawn(async move { hub.transfer(&session("sam", "pc"), &move_to("phone")).await })
    };
    let again = next_named(&mut phone, "command", SOON)
        .await
        .expect("second load");
    let again_id = again["commandId"].as_str().expect("an id").to_string();
    assert_eq!(
        hub.ack(&session("sam", "phone"), &ack(&again_id, true)),
        AckOutcome::Relayed
    );
    assert!(retry.await.expect("ran").expect("answered").ok);
    let late_id = late["commandId"].as_str().expect("an id").to_string();
    assert_eq!(
        hub.ack(&session("sam", "phone"), &ack(&late_id, true)),
        AckOutcome::Expired
    );
    assert!(next_named(&mut phone, "command", SOON).await.is_none());
    assert_eq!(hub.devices("sam")["activeDeviceId"], "phone");
}

#[tokio::test(start_paused = true)]
async fn two_quick_moves_leave_only_the_last_device_playing() {
    let hub = ConnectHub::new(512);
    let _pc = hub.open(&session("sam", "pc"), "PC").expect("opens");
    let mut phone = hub.open(&session("sam", "phone"), "Phone").expect("opens");
    let mut speaker = hub.open(&session("sam", "speaker"), "Speaker").expect("opens");
    let _tablet = hub.open(&session("sam", "tablet"), "Tablet").expect("opens");
    hub.publish(&session("sam", "pc"), playing(&["a"], 0).into())
        .expect("reports");
    for receiving in ["phone", "speaker"] {
        hub.publish(&session("sam", receiving), receiver().into())
            .expect("reports");
    }
    let from_pc = |to: &str| TransferRequest {
        from_device_id: Some("pc".into()),
        ..move_to(to)
    };
    let moves: Vec<_> = ["phone", "speaker"]
        .into_iter()
        .map(|to| {
            let hub = hub.clone();
            let request = from_pc(to);
            tokio::spawn(async move { hub.transfer(&session("sam", "tablet"), &request).await })
        })
        .collect();
    for (device, sub) in [("phone", &mut phone), ("speaker", &mut speaker)] {
        let load = next_named(sub, "command", SOON).await.expect("a load");
        let id = load["commandId"].as_str().expect("an id").to_string();
        assert_eq!(
            hub.ack(&session("sam", device), &ack(&id, true)),
            AckOutcome::Relayed
        );
    }
    let pause = next_named(&mut phone, "command", SOON)
        .await
        .expect("the phone is paused");
    assert_eq!(pause["action"]["reason"], "transferred");
    assert_eq!(hub.devices("sam")["activeDeviceId"], "speaker");
    for one in moves {
        assert!(one.await.expect("ran").expect("answered").ok);
    }
}

#[tokio::test(start_paused = true)]
async fn a_new_queue_without_its_place_keeps_the_last_place() {
    let hub = ConnectHub::new(512);
    let _phone = hub.open(&session("sam", "phone"), "Phone").expect("opens");
    let mut first = playing(&["a", "b", "c"], 2);
    first.queue_window_offset = 10;
    first.queue_index = Some(12);
    hub.publish(&session("sam", "phone"), first.into())
        .expect("reports");
    let edited = ReportRequest {
        report: playing(&["a", "b", "c", "d"], 2),
        queue_revision: Some(2),
        ..Default::default()
    };
    hub.publish(&session("sam", "phone"), edited).expect("reports");
    let row = hub.devices("sam")["devices"][0].clone();
    assert_eq!(row["queueWindowOffset"], 10);
    assert_eq!(row["queueRevision"], 2);
    assert_eq!(row["queueTrackIds"], json!(["a", "b", "c", "d"]));
}

#[test]
fn a_report_reads_the_fields_it_keeps_and_leaves_out_what_is_missing() {
    let full: ReportRequest = serde_json::from_value(json!({
        "playing": true,
        "positionMs": 5000,
        "queueRevision": 3,
        "queueWindowOffset": 300,
        "queueCount": 600,
        "capabilities": {
            "canReceivePlayback": true,
            "canControlVolume": false,
            "canPlayOutside": true,
            "canPlayRadio": false,
            "autoplayRestricted": true
        }
    }))
    .expect("reads");
    assert!(full.report.playing);
    assert_eq!(full.report.position_ms, 5000);
    assert_eq!(full.queue_revision, Some(3));
    assert_eq!(full.queue_window_offset, Some(300));
    assert_eq!(full.queue_count, Some(600));
    let caps = full.capabilities.expect("capabilities");
    assert!(caps.can_receive_playback && caps.autoplay_restricted && !caps.can_play_radio);

    let short: ReportRequest =
        serde_json::from_value(json!({ "playing": false, "positionMs": 7 })).expect("reads");
    assert_eq!(short.report.position_ms, 7);
    assert_eq!(short.queue_revision, None);
    assert_eq!(short.queue_window_offset, None);
    assert_eq!(short.queue_count, None);
    assert!(short.capabilities.is_none());
}

#[tokio::test(start_paused = true)]
async fn a_command_that_never_arrived_can_be_sent_again() {
    let hub = ConnectHub::new(512);
    let _phone = hub.open(&session("sam", "phone"), "Phone").expect("opens");
    let request = command("pc", "same", ClientConnectAction::Play);
    let first = hub.command(&session("sam", "phone"), &request).expect("answered");
    assert_eq!(first.error_code.as_deref(), Some("target_offline"));
    let mut pc = hub.open(&session("sam", "pc"), "PC").expect("opens");
    let again = hub.command(&session("sam", "phone"), &request).expect("answered");
    assert!(again.accepted);
    assert!(next_named(&mut pc, "command", SOON).await.is_some());
}

#[tokio::test(start_paused = true)]
async fn two_controllers_with_the_same_id_each_get_their_own_answer() {
    let hub = ConnectHub::new(512);
    let mut phone = hub.open(&session("sam", "phone"), "Phone").expect("opens");
    let mut tablet = hub.open(&session("sam", "tablet"), "Tablet").expect("opens");
    let _pc = hub.open(&session("sam", "pc"), "PC").expect("opens");
    for from in ["phone", "tablet"] {
        let reply = hub
            .command(
                &session("sam", from),
                &command("pc", "1", ClientConnectAction::Next),
            )
            .expect("answered");
        assert!(reply.accepted);
    }
    let to_tablet = AckRequest {
        from_device_id: Some("tablet".into()),
        ..ack("1", true)
    };
    assert_eq!(hub.ack(&session("sam", "pc"), &to_tablet), AckOutcome::Relayed);
    assert!(next_named(&mut tablet, "commandAck", SOON).await.is_some());
    assert!(next_named(&mut phone, "commandAck", SOON).await.is_none());
}

#[tokio::test(start_paused = true)]
async fn a_report_that_leaves_things_out_keeps_them() {
    let hub = ConnectHub::new(512);
    let _phone = hub.open(&session("sam", "phone"), "Phone").expect("opens");
    let mut first = playing(&["a", "b", "c"], 2);
    first.queue_window_offset = 10;
    first.queue_index = Some(12);
    hub.publish(&session("sam", "phone"), first.into())
        .expect("reports");
    let short = ReportRequest {
        report: PlaybackReport {
            playing: false,
            position_ms: 5,
            ..Default::default()
        },
        ..Default::default()
    };
    hub.publish(&session("sam", "phone"), short).expect("reports");
    let row = hub.devices("sam")["devices"][0].clone();
    assert_eq!(row["playing"], false);
    assert_eq!(row["capabilities"]["canReceivePlayback"], true);
    assert_eq!(row["queueWindowOffset"], 10);
    assert_eq!(row["queueRevision"], 1);
    assert_eq!(row["queueTrackIds"], json!(["a", "b", "c"]));
}

#[tokio::test(start_paused = true)]
async fn a_device_reconnecting_shows_as_offline_until_it_is_back() {
    let hub = ConnectHub::new(512);
    let _pc = hub.open(&session("sam", "pc"), "PC").expect("opens");
    let phone = hub.open(&session("sam", "phone"), "Phone").expect("opens");
    drop(phone);
    let devices = hub.devices("sam");
    let phone_row = devices["devices"]
        .as_array()
        .and_then(|d| d.iter().find(|row| row["deviceId"] == "phone").cloned())
        .expect("still listed");
    assert_eq!(phone_row["online"], false);
}

#[tokio::test(start_paused = true)]
async fn a_backed_up_stream_still_takes_commands() {
    let hub = ConnectHub::new(512);
    let _pc = hub.open(&session("sam", "pc"), "PC").expect("opens");
    let _phone = hub.open(&session("sam", "phone"), "Phone").expect("opens");
    for i in 0..70 {
        let mut report = playing(&["a"], 0);
        report.position_ms = i;
        hub.publish(&session("sam", "phone"), report.into())
            .expect("reports");
        tokio::time::sleep(COALESCE * 2).await;
    }
    let reply = hub
        .command(
            &session("sam", "phone"),
            &command("pc", "late", ClientConnectAction::Pause),
        )
        .expect("answered");
    assert!(reply.accepted, "{reply:?}");
}

#[tokio::test(start_paused = true)]
async fn a_new_stream_starts_with_a_snapshot_that_names_itself() {
    let hub = ConnectHub::new(512);
    let mut phone = hub.open(&session("sam", "phone"), "Sam's phone").expect("opens");
    let snapshot = next_named(&mut phone, "snapshot", SOON)
        .await
        .expect("a snapshot");
    assert_eq!(snapshot["selfDeviceId"], "phone");
    assert_eq!(snapshot["devices"][0]["name"], "Sam's phone");
    assert_eq!(snapshot["devices"][0]["online"], true);
}

#[tokio::test(start_paused = true)]
async fn nobody_sees_or_reaches_another_persons_devices() {
    let hub = ConnectHub::new(512);
    let _sam = hub.open(&session("sam", "sam-pc"), "PC").expect("opens");
    let mut alex = hub.open(&session("alex", "alex-phone"), "Phone").expect("opens");
    let devices = hub.devices("alex");
    let ids: Vec<&str> = devices["devices"]
        .as_array()
        .expect("a list")
        .iter()
        .filter_map(|d| d["deviceId"].as_str())
        .collect();
    assert_eq!(ids, ["alex-phone"]);
    let reply = hub
        .command(
            &session("alex", "alex-phone"),
            &command("sam-pc", "c1", ClientConnectAction::Pause),
        )
        .expect("answered");
    assert!(!reply.accepted);
    assert_eq!(reply.error_code.as_deref(), Some("target_offline"));
    assert!(next_named(&mut alex, "command", SOON).await.is_none());
}

#[tokio::test(start_paused = true)]
async fn a_command_reaches_only_its_target_and_its_answer_only_the_sender() {
    let hub = ConnectHub::new(512);
    let mut phone = hub.open(&session("sam", "phone"), "Phone").expect("opens");
    let mut pc = hub.open(&session("sam", "pc"), "PC").expect("opens");
    let mut tablet = hub.open(&session("sam", "tablet"), "Tablet").expect("opens");
    let reply = hub
        .command(
            &session("sam", "phone"),
            &command("pc", "c1", ClientConnectAction::Seek { position_ms: 61_000 }),
        )
        .expect("answered");
    assert!(reply.accepted);
    let got = next_named(&mut pc, "command", SOON)
        .await
        .expect("the pc gets it");
    assert_eq!(got["action"], json!({ "type": "seek", "positionMs": 61_000 }));
    assert_eq!(got["fromDeviceName"], "Phone");
    assert!(next_named(&mut tablet, "command", SOON).await.is_none());

    assert_eq!(
        hub.ack(&session("sam", "tablet"), &ack("c1", true)),
        AckOutcome::Unknown,
        "only the target answers"
    );
    assert_eq!(
        hub.ack(&session("sam", "pc"), &ack("c1", true)),
        AckOutcome::Relayed
    );
    let answer = next_named(&mut phone, "commandAck", SOON)
        .await
        .expect("the phone hears back");
    assert_eq!(answer["commandId"], "c1");
    assert_eq!(answer["ok"], true);
    assert_eq!(
        hub.ack(&session("sam", "pc"), &ack("c1", true)),
        AckOutcome::Unknown,
        "an answer counts once"
    );
}

#[tokio::test(start_paused = true)]
async fn a_retried_command_is_answered_again_but_sent_once() {
    let hub = ConnectHub::new(512);
    let _phone = hub.open(&session("sam", "phone"), "Phone").expect("opens");
    let mut pc = hub.open(&session("sam", "pc"), "PC").expect("opens");
    let request = command("pc", "same", ClientConnectAction::Next);
    let first = hub.command(&session("sam", "phone"), &request).expect("answered");
    let again = hub.command(&session("sam", "phone"), &request).expect("answered");
    assert_eq!(first, again);
    assert!(next_named(&mut pc, "command", SOON).await.is_some());
    assert!(next_named(&mut pc, "command", SOON).await.is_none());
}

#[tokio::test(start_paused = true)]
async fn a_retry_after_the_answer_hears_the_same_answer_again() {
    let hub = ConnectHub::new(512);
    let mut phone = hub.open(&session("sam", "phone"), "Phone").expect("opens");
    let mut pc = hub.open(&session("sam", "pc"), "PC").expect("opens");
    let request = command("pc", "once", ClientConnectAction::Next);
    let first = hub.command(&session("sam", "phone"), &request).expect("answered");
    assert!(next_named(&mut pc, "command", SOON).await.is_some());
    let refusal = AckRequest {
        error_code: Some("nothing_next".into()),
        message: Some("End of the queue".into()),
        ..ack("once", false)
    };
    assert_eq!(hub.ack(&session("sam", "pc"), &refusal), AckOutcome::Relayed);
    let heard = next_named(&mut phone, "commandAck", SOON)
        .await
        .expect("an answer");
    let again = hub.command(&session("sam", "phone"), &request).expect("answered");
    assert_eq!(first, again);
    let replayed = next_named(&mut phone, "commandAck", SOON)
        .await
        .expect("the answer again");
    for field in ["commandId", "targetDeviceId", "ok", "errorCode", "message"] {
        assert_eq!(replayed[field], heard[field], "{field}");
    }
    assert_eq!(replayed["errorCode"], "nothing_next");
    assert!(
        next_named(&mut pc, "command", SOON).await.is_none(),
        "not sent twice"
    );
}

#[tokio::test(start_paused = true)]
async fn a_retry_while_the_first_try_waits_is_answered_by_the_first() {
    let hub = ConnectHub::new(512);
    let mut phone = hub.open(&session("sam", "phone"), "Phone").expect("opens");
    let mut pc = hub.open(&session("sam", "pc"), "PC").expect("opens");
    let request = command("pc", "slow", ClientConnectAction::Pause);
    let first = hub.command(&session("sam", "phone"), &request).expect("answered");
    assert!(next_named(&mut pc, "command", SOON).await.is_some());
    let again = hub.command(&session("sam", "phone"), &request).expect("answered");
    assert_eq!(first, again);
    assert!(
        next_named(&mut pc, "command", SOON).await.is_none(),
        "not sent twice"
    );
    assert!(next_named(&mut phone, "commandAck", SOON).await.is_none());
    assert_eq!(
        hub.ack(&session("sam", "pc"), &ack("slow", true)),
        AckOutcome::Relayed
    );
    let answer = next_named(&mut phone, "commandAck", SOON)
        .await
        .expect("the answer");
    assert_eq!(answer["ok"], true);
    assert!(
        next_named(&mut phone, "commandAck", SOON).await.is_none(),
        "answered once"
    );
}

#[tokio::test(start_paused = true)]
async fn a_retry_after_the_first_try_went_unanswered_is_sent_again() {
    let hub = ConnectHub::new(512);
    let mut phone = hub.open(&session("sam", "phone"), "Phone").expect("opens");
    let mut pc = hub.open(&session("sam", "pc"), "PC").expect("opens");
    let request = command("pc", "lost", ClientConnectAction::Play);
    let first = hub.command(&session("sam", "phone"), &request).expect("answered");
    assert!(next_named(&mut pc, "command", SOON).await.is_some());
    tokio::time::advance(ANSWER_WAIT).await;
    let again = hub.command(&session("sam", "phone"), &request).expect("answered");
    assert_eq!(first, again);
    let resent = next_named(&mut pc, "command", SOON).await.expect("sent again");
    assert_eq!(resent["commandId"], "lost");
    assert_eq!(
        hub.ack(&session("sam", "pc"), &ack("lost", true)),
        AckOutcome::Relayed
    );
    assert_eq!(
        next_named(&mut phone, "commandAck", SOON)
            .await
            .expect("the answer")["ok"],
        true
    );
    let after = hub.command(&session("sam", "phone"), &request).expect("answered");
    assert!(after.accepted);
    assert!(
        next_named(&mut phone, "commandAck", SOON).await.is_some(),
        "kept for later retries"
    );
    assert!(next_named(&mut pc, "command", SOON).await.is_none());
}

#[tokio::test(start_paused = true)]
async fn a_device_without_a_stream_cannot_report() {
    let hub = ConnectHub::new(512);
    assert_eq!(
        hub.publish(&session("sam", "ghost"), receiver().into()),
        Err(ConnectError::NotConnected)
    );
    let _pc = hub.open(&session("sam", "pc"), "PC").expect("opens");
    assert_eq!(
        hub.publish(&session("sam", "ghost"), receiver().into()),
        Err(ConnectError::NotConnected)
    );
}

#[tokio::test(start_paused = true)]
async fn pressing_play_on_a_second_device_pauses_the_first() {
    let hub = ConnectHub::new(512);
    let mut pc = hub.open(&session("sam", "pc"), "PC").expect("opens");
    let _phone = hub.open(&session("sam", "phone"), "Phone").expect("opens");
    hub.publish(&session("sam", "pc"), playing(&["a", "b"], 0).into())
        .expect("reports");
    let mut pressed = playing(&["c"], 0);
    pressed.explicit_play = true;
    hub.publish(&session("sam", "phone"), pressed.into())
        .expect("reports");
    let pause = next_named(&mut pc, "command", SOON)
        .await
        .expect("the pc is told");
    assert_eq!(pause["action"]["type"], "pauseSystem");
    assert_eq!(pause["action"]["reason"], "playing_elsewhere");
    assert_eq!(pause["action"]["byDeviceName"], "Phone");
    assert_eq!(hub.devices("sam")["activeDeviceId"], "phone");
}

#[tokio::test(start_paused = true)]
async fn earbuds_resuming_never_take_over() {
    let hub = ConnectHub::new(512);
    let mut pc = hub.open(&session("sam", "pc"), "PC").expect("opens");
    let _phone = hub.open(&session("sam", "phone"), "Phone").expect("opens");
    hub.publish(&session("sam", "pc"), playing(&["a"], 0).into())
        .expect("reports");
    hub.publish(&session("sam", "phone"), playing(&["c"], 0).into())
        .expect("reports");
    assert!(next_named(&mut pc, "command", SOON).await.is_none());
    assert_eq!(hub.devices("sam")["activeDeviceId"], "pc");
}

#[test]
fn a_shuffled_queue_moves_in_play_order_without_this_devices_own_files() {
    let ids: Vec<String> = (300..600).map(|i| format!("tr_{i}")).collect();
    let from = PlaybackReport {
        playing: false,
        position_ms: 12_000,
        current: Some(track("tr_350", TrackKind::Library)),
        queue_index: Some(350),
        queue_count: 600,
        queue_window_offset: 300,
        queue_track_ids: Some(ids),
        local_track_offsets: Some(vec![0, 75]),
        queue_tracks: Some(vec![QueueTrackSummary {
            index: 351,
            track_id: Some("tr_351".into()),
            title: "Next".into(),
            artist: String::new(),
            album: String::new(),
            cover_art_id: None,
            duration_ms: 1,
            kind: TrackKind::Library,
            playable_remotely: true,
        }]),
        ..receiver()
    };
    let plan = plan_transfer(&from, &receiver().capabilities, 0, 0, true, "PC").expect("moves");
    assert_eq!(plan.skipped_local_count, 2);
    assert_eq!(plan.action["queueTrackIds"].as_array().map(Vec::len), Some(298));
    assert_eq!(plan.action["startIndex"], 49);
    assert_eq!(plan.action["queueTrackIds"][49], "tr_350");
    assert_eq!(plan.action["positionMs"], 12_000);
    assert_eq!(plan.action["queueTracks"][0]["index"], 50);
}

#[test]
fn a_queue_only_this_device_can_play_is_refused_before_anything_pauses() {
    let mut from = playing(&["a", "b"], 0);
    from.local_track_offsets = Some(vec![0, 1]);
    assert_eq!(
        plan_transfer(&from, &receiver().capabilities, 0, 0, true, "PC"),
        Err("all_tracks_local")
    );
}

#[test]
fn outside_songs_do_not_move_to_a_device_that_cannot_play_them() {
    let mut from = playing(&["a"], 0);
    from.current = Some(track("a", TrackKind::Outside));
    let mut caps = receiver().capabilities;
    caps.can_play_outside = false;
    assert_eq!(
        plan_transfer(&from, &caps, 0, 0, true, "PC"),
        Err("outside_music_disabled")
    );
}

#[test]
fn a_station_moves_by_its_id_and_never_by_a_web_address() {
    let mut from = playing(&["a"], 0);
    let mut station = track("a", TrackKind::Radio);
    station.station_id = Some("http://evil.example/stream".into());
    from.current = Some(station.clone());
    assert_eq!(
        plan_transfer(&from, &receiver().capabilities, 0, 0, true, "PC"),
        Err("radio_not_transferable")
    );
    station.station_id = Some("ir-7".into());
    from.current = Some(station);
    let plan = plan_transfer(&from, &receiver().capabilities, 0, 0, true, "PC").expect("moves");
    assert_eq!(plan.action["radioStationId"], "ir-7");
}

#[tokio::test(start_paused = true)]
async fn moving_playback_pauses_the_old_device_only_once_the_new_one_started() {
    let hub = ConnectHub::new(512);
    let mut pc = hub.open(&session("sam", "pc"), "PC").expect("opens");
    let mut phone = hub.open(&session("sam", "phone"), "Phone").expect("opens");
    hub.publish(&session("sam", "pc"), playing(&["a", "b", "c"], 1).into())
        .expect("reports");
    hub.publish(&session("sam", "phone"), receiver().into())
        .expect("reports");

    let moving = {
        let hub = hub.clone();
        tokio::spawn(async move {
            hub.transfer(
                &session("sam", "phone"),
                &TransferRequest {
                    from_device_id: None,
                    to_device_id: "phone".into(),
                    play: true,
                },
            )
            .await
        })
    };
    let load = next_named(&mut phone, "command", SOON)
        .await
        .expect("the phone gets the queue");
    assert_eq!(load["action"]["type"], "loadTransfer");
    assert_eq!(load["action"]["queueTrackIds"], json!(["a", "b", "c"]));
    assert_eq!(load["action"]["startIndex"], 1);
    assert!(
        next_named(&mut pc, "command", Duration::from_millis(50))
            .await
            .is_none()
    );
    let id = load["commandId"].as_str().expect("an id").to_string();
    assert_eq!(
        hub.ack(&session("sam", "phone"), &ack(&id, true)),
        AckOutcome::Relayed
    );
    let result = moving.await.expect("ran").expect("answered");
    assert!(result.ok);
    assert!(result.from_device_paused);
    let pause = next_named(&mut pc, "command", SOON)
        .await
        .expect("the pc is paused");
    assert_eq!(pause["action"]["reason"], "transferred");
    assert_eq!(hub.devices("sam")["activeDeviceId"], "phone");
}

#[tokio::test(start_paused = true)]
async fn a_device_that_never_answers_leaves_the_music_playing_where_it_was() {
    let hub = ConnectHub::new(512);
    let mut pc = hub.open(&session("sam", "pc"), "PC").expect("opens");
    let _phone = hub.open(&session("sam", "phone"), "Phone").expect("opens");
    hub.publish(&session("sam", "pc"), playing(&["a"], 0).into())
        .expect("reports");
    hub.publish(&session("sam", "phone"), receiver().into())
        .expect("reports");
    let result = hub
        .transfer(
            &session("sam", "pc"),
            &TransferRequest {
                from_device_id: Some("pc".into()),
                to_device_id: "phone".into(),
                play: true,
            },
        )
        .await
        .expect("answered");
    assert_eq!(result.error_code.as_deref(), Some("target_unresponsive"));
    assert!(!result.from_device_paused);
    assert!(next_named(&mut pc, "command", TRANSFER_WAIT).await.is_none());
    assert_eq!(hub.devices("sam")["activeDeviceId"], "pc");
}

#[tokio::test(start_paused = true)]
async fn a_revoked_sign_in_closes_every_stream_of_that_person() {
    let hub = ConnectHub::new(512);
    let mut phone = hub.open(&session("sam", "phone"), "Phone").expect("opens");
    let _other = hub.open(&session("alex", "pc"), "PC").expect("opens");
    hub.revoke_user("Sam");
    assert!(next_named(&mut phone, "revoked", SOON).await.is_some());
    assert!(phone.next_bytes().await.is_none(), "the stream ends");
    assert_eq!(hub.open_streams(), 1);
    assert!(
        hub.devices("sam")["devices"]
            .as_array()
            .expect("a list")
            .is_empty()
    );
}

#[tokio::test(start_paused = true)]
async fn removing_a_device_closes_each_of_its_tabs() {
    let hub = ConnectHub::new(512);
    let tab = |id: &str| ConnectSession {
        base_device_id: "browser".into(),
        ..session("sam", id)
    };
    let mut one = hub.open(&tab("tab-1"), "Browser").expect("opens");
    let mut two = hub.open(&tab("tab-2"), "Browser").expect("opens");
    let _phone = hub.open(&session("sam", "phone"), "Phone").expect("opens");
    hub.revoke_device("sam", "browser");
    assert!(next_named(&mut one, "revoked", SOON).await.is_some());
    assert!(next_named(&mut two, "revoked", SOON).await.is_some());
    assert_eq!(hub.open_streams(), 1);
}

#[tokio::test(start_paused = true)]
async fn revoking_an_api_key_closes_only_its_streams() {
    let hub = ConnectHub::new(512);
    let keyed = ConnectSession {
        api_key_id: Some("key-1".into()),
        ..session("sam", "car")
    };
    let mut car = hub.open(&keyed, "Car").expect("opens");
    let _phone = hub.open(&session("sam", "phone"), "Phone").expect("opens");
    hub.revoke_api_key("key-1");
    assert!(next_named(&mut car, "revoked", SOON).await.is_some());
    assert_eq!(hub.open_streams(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_dropped_connection_stays_listed_for_the_grace_then_leaves() {
    let hub = ConnectHub::new(512);
    let _pc = hub.open(&session("sam", "pc"), "PC").expect("opens");
    let phone = hub.open(&session("sam", "phone"), "Phone").expect("opens");
    drop(phone);
    assert_eq!(hub.open_streams(), 1);
    assert_eq!(hub.devices("sam")["devices"].as_array().map(Vec::len), Some(2));
    tokio::time::sleep(GRACE + COALESCE).await;
    assert_eq!(hub.devices("sam")["devices"].as_array().map(Vec::len), Some(1));
}

#[tokio::test(start_paused = true)]
async fn reconnecting_within_the_grace_keeps_the_device() {
    let hub = ConnectHub::new(512);
    let phone = hub.open(&session("sam", "phone"), "Phone").expect("opens");
    hub.publish(&session("sam", "phone"), playing(&["a"], 0).into())
        .expect("reports");
    drop(phone);
    tokio::time::sleep(GRACE / 2).await;
    let _again = hub.open(&session("sam", "phone"), "Phone").expect("opens");
    tokio::time::sleep(GRACE).await;
    let devices = hub.devices("sam");
    assert_eq!(devices["devices"][0]["playing"], true);
    assert_eq!(devices["activeDeviceId"], "phone");
}

#[tokio::test(start_paused = true)]
async fn a_second_stream_of_one_device_replaces_the_first() {
    let hub = ConnectHub::new(512);
    let mut first = hub.open(&session("sam", "phone"), "Phone").expect("opens");
    let _second = hub.open(&session("sam", "phone"), "Phone").expect("opens");
    assert_eq!(hub.open_streams(), 1);
    let _ = next_named(&mut first, "snapshot", SOON).await;
    assert!(first.next_bytes().await.is_none(), "the first stream ends");
    drop(first);
    assert_eq!(hub.open_streams(), 1);
}

#[tokio::test(start_paused = true)]
async fn one_person_opens_at_most_twelve_streams_and_the_server_its_cap() {
    let hub = ConnectHub::new(512);
    let mut kept = Vec::new();
    for i in 0..STREAMS_PER_USER {
        kept.push(hub.open(&session("sam", &format!("d{i}")), "D").expect("opens"));
    }
    assert!(matches!(
        hub.open(&session("sam", "one-more"), "D"),
        Err(OpenRefusal::TooManyStreams)
    ));
    let small = ConnectHub::new(1);
    let _only = small.open(&session("sam", "a"), "A").expect("opens");
    assert!(matches!(
        small.open(&session("alex", "b"), "B"),
        Err(OpenRefusal::ServerBusy)
    ));
}

#[tokio::test(start_paused = true)]
async fn a_flood_of_commands_is_slowed() {
    let hub = ConnectHub::new(512);
    let _phone = hub.open(&session("sam", "phone"), "Phone").expect("opens");
    let _pc = hub.open(&session("sam", "pc"), "PC").expect("opens");
    let mut limited = false;
    for i in 0..40 {
        if hub.command(
            &session("sam", "phone"),
            &command("pc", &format!("c{i}"), ClientConnectAction::TogglePlay),
        ) == Err(ConnectError::RateLimited)
        {
            limited = true;
            break;
        }
    }
    assert!(limited);
}

#[tokio::test(start_paused = true)]
async fn signing_off_leaves_at_once() {
    let hub = ConnectHub::new(512);
    let _pc = hub.open(&session("sam", "pc"), "PC").expect("opens");
    let _phone = hub.open(&session("sam", "phone"), "Phone").expect("opens");
    hub.leave(&session("sam", "phone"));
    assert_eq!(hub.devices("sam")["devices"].as_array().map(Vec::len), Some(1));
    assert_eq!(hub.open_streams(), 1);
}

#[tokio::test(start_paused = true)]
async fn the_queue_goes_out_again_only_when_it_changed() {
    let hub = ConnectHub::new(512);
    let mut pc = hub.open(&session("sam", "pc"), "PC").expect("opens");
    let _phone = hub.open(&session("sam", "phone"), "Phone").expect("opens");
    hub.publish(&session("sam", "phone"), playing(&["a", "b"], 0).into())
        .expect("reports");
    let with_queue = next_named(&mut pc, "devices", SOON).await.expect("an update");
    let phone_row = |v: &Value| {
        v["devices"]
            .as_array()
            .and_then(|d| d.iter().find(|row| row["deviceId"] == "phone").cloned())
            .expect("the phone")
    };
    assert_eq!(phone_row(&with_queue)["queueTrackIds"], json!(["a", "b"]));
    for position_ms in [90_000, 91_000] {
        let mut seek = playing(&["a", "b"], 0);
        seek.queue_track_ids = None;
        seek.position_ms = position_ms;
        let seek = ReportRequest {
            report: seek,
            ..Default::default()
        };
        hub.publish(&session("sam", "phone"), seek).expect("reports");
        let without = next_named(&mut pc, "devices", SOON).await.expect("an update");
        assert_eq!(phone_row(&without)["positionMs"], position_ms);
        assert!(phone_row(&without).get("queueTrackIds").is_none());
        assert!(phone_row(&without).get("queueTracks").is_none());
    }
    assert_eq!(
        hub.devices("sam")["devices"][1]["queueTrackIds"],
        json!(["a", "b"])
    );
}

#[tokio::test(start_paused = true)]
async fn new_rows_under_the_same_queue_revision_reach_the_other_devices() {
    let hub = ConnectHub::new(512);
    let mut pc = hub.open(&session("sam", "pc"), "PC").expect("opens");
    let _phone = hub.open(&session("sam", "phone"), "Phone").expect("opens");
    let row = |index: usize, id: &str| QueueTrackSummary {
        index,
        track_id: Some(id.to_string()),
        title: format!("Song {id}"),
        artist: "Artist".into(),
        album: "Album".into(),
        cover_art_id: None,
        duration_ms: 240_000,
        kind: TrackKind::Library,
        playable_remotely: true,
    };
    let phone_row = |v: &Value| {
        v["devices"]
            .as_array()
            .and_then(|d| d.iter().find(|row| row["deviceId"] == "phone").cloned())
            .expect("the phone")
    };
    let ids = ["a", "b", "c"];
    for (index, rows) in [
        (0, vec![row(0, "a"), row(1, "b")]),
        (1, vec![row(1, "b"), row(2, "c")]),
    ] {
        let mut report = playing(&ids, index);
        report.queue_tracks = Some(rows);
        hub.publish(&session("sam", "phone"), report.into())
            .expect("reports");
        let update = next_named(&mut pc, "devices", SOON).await.expect("an update");
        let phone = phone_row(&update);
        assert_eq!(phone["queueRevision"], 1);
        assert_eq!(phone["queueTrackIds"], json!(ids));
        assert_eq!(phone["queueTracks"][0]["index"], index);
        assert_eq!(phone["queueTracks"][1]["trackId"], ids[index + 1]);
    }
}

#[test]
fn clients_cannot_send_the_servers_own_actions_or_web_addresses() {
    assert!(serde_json::from_value::<ClientConnectAction>(json!({ "type": "loadTransfer" })).is_err());
    assert!(serde_json::from_value::<ClientConnectAction>(json!({ "type": "pauseSystem" })).is_err());
    let radio: ClientConnectAction =
        serde_json::from_value(json!({ "type": "playRadio", "stationId": "https://x.example/a.mp3" }))
            .expect("reads");
    assert!(radio.check().is_err());
    let radio: ClientConnectAction = serde_json::from_value(
        json!({ "type": "playRadio", "stationUuid": "96062a7b-0601-11e8-ae97-52543be04c81" }),
    )
    .expect("reads");
    assert!(radio.check().is_ok());
    let loud: ClientConnectAction =
        serde_json::from_value(json!({ "type": "setVolume", "volume": 4.0 })).expect("reads");
    assert!(loud.check().is_err());
}
