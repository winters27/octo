//! Octo Connect's hub as devices live it: who sees whom, commands and their answers, pressing
//! play on a second device, moving playback, signing off, revoked sign-ins, the limits, and
//! each install's place: who writes it, how places rank, listening sessions, staleness, and
//! taking the music here.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use super::hub::{
    ANSWER_WAIT, AckOutcome, COALESCE, ConnectError, ConnectHub, ConnectSession, GRACE, HEADROOM,
    OpenRefusal, ResumeOutcome, STREAM_BUFFER, STREAMS_PER_USER, Subscription, TRANSFER_CAP, TRANSFER_WAIT,
    plan_transfer,
};
use super::place::{MemoryPlaceStore, PlaceOp, PlaceStore, StoredPlace};
use super::types::{
    AckRequest, ClientConnectAction, CommandRequest, DeviceCapabilities, NowPlayingTrack, PlaybackReport,
    QueueTrackSummary, ReportRequest, ResumeRequest, TrackKind, TransferRequest, TransferResult,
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
        ok: Some(ok),
        progress: false,
        error_code: None,
        message: None,
    }
}

fn progress(id: &str) -> AckRequest {
    AckRequest {
        ok: None,
        progress: true,
        ..ack(id, false)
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
    let pc = hub.open(&session("sam", "pc"), "PC").expect("opens");
    let _phone = hub.open(&session("sam", "phone"), "Phone").expect("opens");
    for i in 0..70 {
        let mut report = playing(&["a"], 0);
        report.position_ms = i * 10_000;
        hub.publish(&session("sam", "phone"), report.into())
            .expect("reports");
        tokio::time::sleep(COALESCE * 2).await;
    }
    assert!(
        pc.queued() >= STREAM_BUFFER - HEADROOM,
        "the pc's stream backed up: {} queued",
        pc.queued()
    );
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
    for position_ms in [90_000, 150_000] {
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

const EPOCH: i64 = 1_800_000_000_000;

/// Places kept in memory, and a clock that follows paused time from one start, so a second hub
/// over the same store is the server after a restart.
struct Rig {
    store: Arc<MemoryPlaceStore>,
    start: tokio::time::Instant,
}

impl Rig {
    fn new() -> Self {
        Rig {
            store: MemoryPlaceStore::new(),
            start: tokio::time::Instant::now(),
        }
    }

    fn hub(&self) -> ConnectHub {
        let start = self.start;
        ConnectHub::with_places(
            512,
            self.store.clone(),
            Arc::new(move || EPOCH + start.elapsed().as_millis() as i64),
        )
    }

    fn now(&self) -> i64 {
        EPOCH + self.start.elapsed().as_millis() as i64
    }

    fn put(&self, place: StoredPlace) {
        self.store.apply(PlaceOp::Put {
            username: "sam".into(),
            place,
        });
    }
}

async fn join(hub: &ConnectHub, device: &str) -> Subscription {
    hub.open_read(&session("sam", device), device)
        .await
        .expect("opens")
}

fn report(hub: &ConnectHub, device: &str, request: impl Into<ReportRequest>) {
    hub.publish(&session("sam", device), request.into())
        .expect("reports");
}

fn beat(report: PlaybackReport, heartbeat_ms: u32) -> ReportRequest {
    ReportRequest {
        heartbeat_ms: Some(heartbeat_ms),
        ..report.into()
    }
}

fn listed(report: PlaybackReport, list_serial: i64) -> ReportRequest {
    ReportRequest {
        list_serial: Some(list_serial),
        ..report.into()
    }
}

fn offline(report: PlaybackReport, at: i64) -> ReportRequest {
    ReportRequest {
        played_offline: true,
        played_offline_at_server_ms: Some(at),
        ..report.into()
    }
}

fn paused(ids: &[&str], index: usize, position_ms: u64) -> PlaybackReport {
    PlaybackReport {
        playing: false,
        position_ms,
        ..playing(ids, index)
    }
}

fn pressed(ids: &[&str], index: usize) -> PlaybackReport {
    PlaybackReport {
        explicit_play: true,
        ..playing(ids, index)
    }
}

fn saved_place(base: &str, ids: &[&str], index: usize, played_ms: i64) -> StoredPlace {
    StoredPlace {
        base_device_id: base.into(),
        name: format!("{base} name"),
        platform: "windows".into(),
        session: played_ms,
        played_ms,
        saved_ms: played_ms,
        position_ms: 70_000,
        current: track(ids[index], TrackKind::Library),
        queue_track_ids: ids.iter().map(|s| s.to_string()).collect(),
        queue_window_offset: 0,
        local_track_offsets: Vec::new(),
        queue_count: ids.len(),
        queue_tracks: Vec::new(),
        queue_index: Some(index),
        shuffle: false,
        repeat: super::types::RepeatMode::Off,
        radio_seed_id: None,
        list_serial: None,
    }
}

fn places_in(event: &Value) -> Vec<Value> {
    event["places"].as_array().cloned().expect("places")
}

async fn places_of(hub: &ConnectHub) -> Vec<Value> {
    places_in(&hub.devices_read("sam").await)
}

fn bases(places: &[Value]) -> Vec<String> {
    places
        .iter()
        .filter_map(|p| p["baseDeviceId"].as_str().map(str::to_string))
        .collect()
}

fn place_of<'a>(places: &'a [Value], base: &str) -> &'a Value {
    places
        .iter()
        .find(|p| p["baseDeviceId"] == base)
        .unwrap_or_else(|| panic!("{base} has a place: {places:?}"))
}

async fn session_of(hub: &ConnectHub, base: &str) -> i64 {
    place_of(&places_of(hub).await, base)["session"]
        .as_i64()
        .expect("a session")
}

fn device_ids(hub: &ConnectHub) -> Vec<String> {
    hub.devices("sam")["devices"]
        .as_array()
        .expect("a list")
        .iter()
        .filter_map(|d| d["deviceId"].as_str().map(str::to_string))
        .collect()
}

fn stored(rig: &Rig, base: &str) -> Option<StoredPlace> {
    rig.store
        .rows("sam")
        .into_iter()
        .find(|p| p.base_device_id == base)
}

fn writes(ops: &[PlaceOp], base: &str) -> Vec<&'static str> {
    ops.iter()
        .filter_map(|op| match op {
            PlaceOp::Put { place, .. } if place.base_device_id == base => Some("put"),
            PlaceOp::Position { base_device_id, .. } if base_device_id == base => Some("position"),
            PlaceOp::Delete { base_device_id, .. } if base_device_id == base => Some("delete"),
            _ => None,
        })
        .collect()
}

async fn move_music(hub: &ConnectHub, from: &str, to: &str, target: &mut Subscription) -> TransferResult {
    let request = TransferRequest {
        from_device_id: Some(from.into()),
        ..move_to(to)
    };
    let asking = {
        let hub = hub.clone();
        let asker = session("sam", to);
        tokio::spawn(async move { hub.transfer(&asker, &request).await })
    };
    let load = next_named(target, "command", SOON).await.expect("the queue came");
    assert_eq!(load["action"]["type"], "loadTransfer");
    let id = load["commandId"].as_str().expect("an id").to_string();
    assert_eq!(hub.ack(&session("sam", to), &ack(&id, true)), AckOutcome::Relayed);
    asking.await.expect("ran").expect("answered")
}

async fn drain(sub: &mut Subscription) {
    while tokio::time::timeout(Duration::from_millis(300), sub.next_bytes())
        .await
        .is_ok_and(|frame| frame.is_some())
    {}
}

/// How long the stream waits before its next keepalive, counted from the last frame before it.
async fn keepalive_gap(sub: &mut Subscription) -> Duration {
    loop {
        let start = tokio::time::Instant::now();
        let (bytes, _) = sub.next_bytes().await.expect("the stream is open");
        if bytes.starts_with(b": keepalive") {
            return start.elapsed();
        }
    }
}

fn resume_from(base: &str, expect: Option<&str>) -> ResumeRequest {
    ResumeRequest {
        from_base_device_id: base.into(),
        expect_track_id: expect.map(str::to_string),
        capabilities: receiver().capabilities,
    }
}

fn local_action(outcome: ResumeOutcome) -> Value {
    match outcome {
        ResumeOutcome::Local(action) => action,
        other => panic!("not a local resume: {other:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn drop_writes_place_interpolated_and_capped() {
    let rig = Rig::new();
    let hub = rig.hub();
    let pc = join(&hub, "pc").await;
    let phone = join(&hub, "phone").await;
    let at = rig.now();
    report(&hub, "pc", beat(playing(&["a", "b"], 0), 10_000));
    report(&hub, "phone", beat(playing(&["a", "b"], 0), 10_000));
    tokio::time::advance(Duration::from_secs(5)).await;
    drop(phone);
    tokio::time::advance(Duration::from_secs(15)).await;
    drop(pc);
    let phone = stored(&rig, "phone").expect("the phone's place");
    assert_eq!(phone.position_ms, 35_000, "interpolated to the close");
    assert_eq!(phone.played_ms, at + 5_000);
    let pc = stored(&rig, "pc").expect("the pc's place");
    assert_eq!(
        pc.position_ms, 42_000,
        "capped at the heartbeat and 2 s past the report"
    );
    assert_eq!(pc.played_ms, at + 12_000);
}

#[tokio::test(start_paused = true)]
async fn writes_come_from_playing() {
    let rig = Rig::new();
    let hub = rig.hub();
    let mut pc = join(&hub, "pc").await;
    let mut phone = join(&hub, "phone").await;
    report(&hub, "phone", paused(&["x"], 0, 50_000));
    assert!(
        rig.store.take_ops().is_empty(),
        "opening with a restored paused queue writes nothing"
    );
    report(&hub, "pc", playing(&["a", "b"], 0));
    assert_eq!(writes(&rig.store.take_ops(), "pc"), ["put"]);
    assert!(move_music(&hub, "pc", "phone", &mut phone).await.ok);
    assert_eq!(writes(&rig.store.take_ops(), "pc"), ["delete"]);
    let told = next_named(&mut pc, "command", SOON)
        .await
        .expect("the pc is told");
    assert_eq!(told["action"]["reason"], "transferred");
    report(&hub, "pc", paused(&["a", "b"], 0, 31_000));
    assert!(
        writes(&rig.store.take_ops(), "pc").is_empty(),
        "the move's source pausing writes nothing"
    );
}

#[tokio::test(start_paused = true)]
async fn move_back_writes_places_on_the_returned_device() {
    let rig = Rig::new();
    let hub = rig.hub();
    let mut pc = join(&hub, "pc").await;
    let mut phone = join(&hub, "phone").await;
    report(&hub, "pc", playing(&["a", "b"], 0));
    report(&hub, "phone", receiver());
    assert!(move_music(&hub, "pc", "phone", &mut phone).await.ok);
    let _ = next_named(&mut pc, "command", SOON).await;
    report(&hub, "phone", playing(&["a", "b"], 0));
    report(&hub, "pc", paused(&["a", "b"], 0, 30_000));
    assert!(move_music(&hub, "phone", "pc", &mut pc).await.ok);
    let _ = next_named(&mut phone, "command", SOON).await;
    report(&hub, "pc", playing(&["a", "b"], 0));
    tokio::time::advance(Duration::from_secs(3)).await;
    drop(pc);
    let place = stored(&rig, "pc").expect("the returned device's place");
    assert_eq!(place.position_ms, 33_000);
    assert!(
        stored(&rig, "phone").is_none(),
        "the device the music left has no place"
    );
}

#[tokio::test(start_paused = true)]
async fn non_active_playing_device_writes_its_place() {
    let rig = Rig::new();
    let hub = rig.hub();
    let _pc = join(&hub, "pc").await;
    let _phone = join(&hub, "phone").await;
    report(&hub, "pc", playing(&["a"], 0));
    report(&hub, "phone", playing(&["c"], 0));
    assert_eq!(hub.devices("sam")["activeDeviceId"], "pc");
    assert_eq!(writes(&rig.store.ops(), "phone"), ["put"]);
    assert_eq!(
        stored(&rig, "phone")
            .expect("the phone's place")
            .current
            .track_id
            .as_deref(),
        Some("c")
    );
}

#[tokio::test(start_paused = true)]
async fn takeover_by_play_writes_the_old_active_place() {
    let rig = Rig::new();
    let hub = rig.hub();
    let _pc = join(&hub, "pc").await;
    let _phone = join(&hub, "phone").await;
    let at = rig.now();
    report(&hub, "pc", playing(&["a"], 0));
    tokio::time::advance(Duration::from_secs(4)).await;
    report(&hub, "phone", pressed(&["c"], 0));
    assert_eq!(hub.devices("sam")["activeDeviceId"], "phone");
    let place = stored(&rig, "pc").expect("the pc's place");
    assert_eq!(place.position_ms, 34_000, "interpolated to the takeover");
    assert_eq!(place.played_ms, at + 4_000);
}

#[tokio::test(start_paused = true)]
async fn seek_while_paused_then_quit_keeps_the_new_place() {
    let rig = Rig::new();
    let hub = rig.hub();
    let _pc = join(&hub, "pc").await;
    let _phone = join(&hub, "phone").await;
    report(&hub, "pc", playing(&["a"], 0));
    report(&hub, "pc", paused(&["a"], 0, 40_000));
    report(&hub, "pc", paused(&["a"], 0, 100_000));
    hub.leave(&session("sam", "pc"));
    assert_eq!(writes(&rig.store.ops(), "pc"), ["put", "put", "position"]);
    assert_eq!(stored(&rig, "pc").expect("the pc's place").position_ms, 100_000);
}

#[tokio::test(start_paused = true)]
async fn seek_while_paused_on_another_song_leaves_the_stored_place() {
    let rig = Rig::new();
    let hub = rig.hub();
    let _pc = join(&hub, "pc").await;
    report(&hub, "pc", playing(&["a", "c"], 0));
    report(&hub, "pc", paused(&["a", "c"], 0, 40_000));
    report(&hub, "pc", paused(&["a", "c"], 1, 0));
    report(&hub, "pc", paused(&["a", "c"], 1, 60_000));
    assert_eq!(writes(&rig.store.ops(), "pc"), ["put", "put"]);
    let place = stored(&rig, "pc").expect("the pc's place");
    assert_eq!(place.current.track_id.as_deref(), Some("a"));
    assert_eq!(place.position_ms, 40_000);
}

#[tokio::test(start_paused = true)]
async fn first_write_after_delete_is_a_put() {
    let rig = Rig::new();
    let hub = rig.hub();
    let _pc = join(&hub, "pc").await;
    let mut phone = join(&hub, "phone").await;
    report(&hub, "pc", playing(&["a", "b"], 0));
    report(&hub, "phone", receiver());
    assert!(move_music(&hub, "pc", "phone", &mut phone).await.ok);
    assert!(stored(&rig, "pc").is_none());
    rig.store.take_ops();
    report(&hub, "pc", pressed(&["a", "b"], 0));
    assert_eq!(writes(&rig.store.take_ops(), "pc"), ["put"]);
    assert!(stored(&rig, "pc").is_some(), "the place is back");
}

#[tokio::test(start_paused = true)]
async fn restored_paused_queue_is_not_a_place() {
    let rig = Rig::new();
    let hub = rig.hub();
    let _phone = join(&hub, "phone").await;
    let _pc = join(&hub, "pc").await;
    report(&hub, "pc", paused(&["a", "b"], 1, 90_000));
    assert!(places_of(&hub).await.is_empty());
    report(&hub, "pc", playing(&["a", "b"], 1));
    assert_eq!(bases(&places_of(&hub).await), ["pc"]);
}

#[tokio::test(start_paused = true)]
async fn moved_away_source_reporting_paused_never_outranks_the_target() {
    let rig = Rig::new();
    let hub = rig.hub();
    let _pc = join(&hub, "pc").await;
    let mut phone = join(&hub, "phone").await;
    report(&hub, "pc", playing(&["a", "b"], 0));
    report(&hub, "phone", paused(&["x"], 0, 5_000));
    assert!(move_music(&hub, "pc", "phone", &mut phone).await.ok);
    assert_eq!(
        bases(&places_of(&hub).await),
        ["phone"],
        "the target ranks first from the commit"
    );
    report(&hub, "pc", paused(&["a", "b"], 0, 31_000));
    tokio::time::advance(Duration::from_secs(1)).await;
    report(&hub, "phone", playing(&["a", "b"], 0));
    tokio::time::advance(Duration::from_secs(1)).await;
    report(&hub, "pc", paused(&["a", "b"], 0, 31_000));
    assert_eq!(bases(&places_of(&hub).await), ["phone"]);
}

#[tokio::test(start_paused = true)]
async fn remote_start_while_active_is_paused_takes_over_without_pausing_it() {
    let rig = Rig::new();
    let hub = rig.hub();
    let mut pc = join(&hub, "pc").await;
    let _phone = join(&hub, "phone").await;
    report(&hub, "pc", playing(&["a"], 0));
    report(&hub, "pc", paused(&["a"], 0, 31_000));
    assert_eq!(hub.devices("sam")["activeDeviceId"], "pc");
    report(&hub, "phone", playing(&["c"], 0));
    assert_eq!(hub.devices("sam")["activeDeviceId"], "phone");
    assert!(next_named(&mut pc, "command", SOON).await.is_none());
}

#[tokio::test(start_paused = true)]
async fn played_offline_report_writes_its_place_at_its_time() {
    let rig = Rig::new();
    let hub = rig.hub();
    let _phone = join(&hub, "phone").await;
    let at = rig.now() - 60_000;
    report(&hub, "phone", offline(paused(&["a"], 0, 90_000), at));
    let place = stored(&rig, "phone").expect("the phone's place");
    assert_eq!(place.played_ms, at);
    assert_eq!(place.position_ms, 90_000);
    tokio::time::advance(Duration::from_secs(1)).await;
    report(
        &hub,
        "phone",
        offline(paused(&["a"], 0, 95_000), rig.now() + 3_600_000),
    );
    assert_eq!(
        stored(&rig, "phone").expect("the phone's place").played_ms,
        rig.now(),
        "a time ahead of the server counts as now"
    );
}

#[tokio::test(start_paused = true)]
async fn cadence_and_pause_writes() {
    let rig = Rig::new();
    let hub = rig.hub();
    let _phone = join(&hub, "phone").await;
    report(&hub, "phone", playing(&["a"], 0));
    for position_ms in [40_000, 50_000] {
        tokio::time::advance(Duration::from_secs(10)).await;
        report(
            &hub,
            "phone",
            PlaybackReport {
                position_ms,
                ..playing(&["a"], 0)
            },
        );
    }
    tokio::time::advance(Duration::from_secs(5)).await;
    report(&hub, "phone", paused(&["a"], 0, 55_000));
    assert_eq!(writes(&rig.store.ops(), "phone"), ["put", "position", "put"]);
    assert_eq!(
        stored(&rig, "phone").expect("the phone's place").position_ms,
        55_000
    );
}

fn window(offset: usize, index: usize, revision: u64) -> PlaybackReport {
    PlaybackReport {
        playing: true,
        position_ms: 1_000,
        current: Some(track(&format!("tr_{index}"), TrackKind::Library)),
        queue_index: Some(index),
        queue_count: 1000,
        queue_window_offset: offset,
        queue_revision: revision,
        queue_track_ids: Some((offset..offset + 400).map(|i| format!("tr_{i}")).collect()),
        ..receiver()
    }
}

#[tokio::test(start_paused = true)]
async fn session_keeps_through_window_slides_in_a_1000_song_queue() {
    let rig = Rig::new();
    let hub = rig.hub();
    let _phone = join(&hub, "phone").await;
    report(&hub, "phone", window(0, 0, 1));
    let first = session_of(&hub, "phone").await;
    for (step, index) in [150usize, 300, 450, 600, 750, 900].into_iter().enumerate() {
        tokio::time::advance(Duration::from_secs(60)).await;
        report(
            &hub,
            "phone",
            window(index.saturating_sub(100).min(600), index, step as u64 + 2),
        );
        let places = places_of(&hub).await;
        assert_eq!(place_of(&places, "phone")["session"], first, "slide {step}");
        assert_eq!(
            place_of(&places, "phone")["current"]["trackId"],
            format!("tr_{index}")
        );
    }
}

#[tokio::test(start_paused = true)]
async fn session_bumps_on_list_serial_and_long_pause() {
    let rig = Rig::new();
    let hub = rig.hub();
    let _phone = join(&hub, "phone").await;
    report(&hub, "phone", listed(playing(&["a"], 0), EPOCH));
    let first = session_of(&hub, "phone").await;
    tokio::time::advance(Duration::from_secs(1)).await;
    report(&hub, "phone", listed(playing(&["a"], 0), EPOCH));
    assert_eq!(session_of(&hub, "phone").await, first, "the same list");
    tokio::time::advance(Duration::from_secs(1)).await;
    report(&hub, "phone", listed(playing(&["b"], 0), EPOCH + 2_000));
    let second = session_of(&hub, "phone").await;
    assert!(second > first, "a new list: {second} after {first}");
    tokio::time::advance(Duration::from_secs(1)).await;
    report(&hub, "phone", paused(&["b"], 0, 40_000));
    assert_eq!(session_of(&hub, "phone").await, second, "a pause keeps it");
    tokio::time::advance(Duration::from_secs(11 * 60)).await;
    report(&hub, "phone", playing(&["b"], 0));
    let third = session_of(&hub, "phone").await;
    assert!(third > second, "a play after 10 minutes: {third} after {second}");
}

#[tokio::test(start_paused = true)]
async fn session_never_repeats_after_move_delete_and_restart() {
    let rig = Rig::new();
    let second = {
        let hub = rig.hub();
        let _pc = join(&hub, "pc").await;
        let mut phone = join(&hub, "phone").await;
        report(&hub, "pc", playing(&["a"], 0));
        let first = session_of(&hub, "pc").await;
        report(&hub, "phone", receiver());
        assert!(move_music(&hub, "pc", "phone", &mut phone).await.ok);
        tokio::time::advance(Duration::from_secs(1)).await;
        report(&hub, "pc", pressed(&["a"], 0));
        let second = session_of(&hub, "pc").await;
        assert!(second > first, "after a delete: {second} after {first}");
        let _ = next_named(&mut phone, "command", SOON).await;
        assert!(move_music(&hub, "pc", "phone", &mut phone).await.ok);
        second
    };
    tokio::time::advance(Duration::from_secs(1)).await;
    let hub = rig.hub();
    let _pc = join(&hub, "pc").await;
    report(&hub, "pc", playing(&["a"], 0));
    let third = session_of(&hub, "pc").await;
    assert!(third > second, "after a restart: {third} after {second}");
}

#[tokio::test(start_paused = true)]
async fn same_install_reclaiming_active_after_forget_keeps_session() {
    let rig = Rig::new();
    let hub = rig.hub();
    let mut pc = join(&hub, "pc").await;
    report(&hub, "pc", beat(playing(&["a"], 0), 10_000));
    let first = session_of(&hub, "pc").await;
    tokio::time::advance(Duration::from_secs(31)).await;
    assert!(next_named(&mut pc, "stale", SOON).await.is_some());
    drop(pc);
    let _pc = join(&hub, "pc").await;
    report(&hub, "pc", beat(playing(&["a"], 0), 10_000));
    assert_eq!(session_of(&hub, "pc").await, first);
    assert_eq!(hub.devices("sam")["activeDeviceId"], "pc");
}

#[tokio::test(start_paused = true)]
async fn killed_device_turns_not_live_in_an_event_5s_after_close() {
    let rig = Rig::new();
    let hub = rig.hub();
    let mut phone = join(&hub, "phone").await;
    let pc = join(&hub, "pc").await;
    report(&hub, "pc", beat(playing(&["a"], 0), 10_000));
    drain(&mut phone).await;
    let closed_at = tokio::time::Instant::now();
    drop(pc);
    let first = next_named(&mut phone, "devices", SOON).await.expect("an update");
    assert_eq!(
        place_of(&places_in(&first), "pc")["live"],
        true,
        "live through the blip"
    );
    let later = next_named(&mut phone, "devices", Duration::from_secs(10))
        .await
        .expect("the blip ended");
    let waited = closed_at.elapsed();
    assert!(
        waited >= super::hub::BLIP && waited < super::hub::BLIP + Duration::from_millis(500),
        "{waited:?}"
    );
    let row = place_of(&places_in(&later), "pc").clone();
    assert_eq!(row["live"], false);
    assert_eq!(row["deviceId"], Value::Null);
}

#[tokio::test(start_paused = true)]
async fn paused_device_silent_for_3_minutes_is_staled_without_a_write() {
    let rig = Rig::new();
    let hub = rig.hub();
    let mut pc = join(&hub, "pc").await;
    let _phone = join(&hub, "phone").await;
    report(&hub, "pc", playing(&["a"], 0));
    report(&hub, "pc", beat(paused(&["a"], 0, 40_000), 60_000));
    rig.store.take_ops();
    tokio::time::advance(Duration::from_secs(170)).await;
    assert!(device_ids(&hub).contains(&"pc".to_string()));
    tokio::time::advance(Duration::from_secs(11)).await;
    assert!(next_named(&mut pc, "stale", SOON).await.is_some());
    assert!(!device_ids(&hub).contains(&"pc".to_string()));
    assert!(
        rig.store.take_ops().is_empty(),
        "staling a paused device writes nothing"
    );
}

#[tokio::test(start_paused = true)]
async fn heartbeat_ms_is_clamped() {
    let rig = Rig::new();
    let hub = rig.hub();
    let mut pc = join(&hub, "pc").await;
    let mut phone = join(&hub, "phone").await;
    report(&hub, "pc", beat(playing(&["a"], 0), 1_000_000));
    report(&hub, "phone", beat(playing(&["b"], 0), 1));
    let gap = keepalive_gap(&mut phone).await;
    assert!(
        gap <= Duration::from_secs(5),
        "a 1 ms heartbeat keeps alive every 5 s: {gap:?}"
    );
    tokio::time::advance(Duration::from_secs(19)).await;
    assert!(
        device_ids(&hub).contains(&"phone".to_string()),
        "never staled before 30 s"
    );
    tokio::time::advance(Duration::from_secs(150)).await;
    assert!(device_ids(&hub).contains(&"pc".to_string()));
    tokio::time::advance(Duration::from_secs(11)).await;
    assert!(
        next_named(&mut pc, "stale", SOON).await.is_some(),
        "a heartbeat over 60 s counts as 60 s"
    );
}

#[tokio::test(start_paused = true)]
async fn tier_2_order_is_stable_between_two_playing_devices() {
    let rig = Rig::new();
    let hub = rig.hub();
    let _pc = join(&hub, "pc").await;
    let _phone = join(&hub, "phone").await;
    let _tablet = join(&hub, "tablet").await;
    report(&hub, "pc", pressed(&["a"], 0));
    tokio::time::advance(Duration::from_secs(1)).await;
    report(&hub, "phone", playing(&["b"], 0));
    tokio::time::advance(Duration::from_secs(1)).await;
    report(&hub, "tablet", playing(&["c"], 0));
    assert_eq!(bases(&places_of(&hub).await), ["pc", "tablet", "phone"]);
    for _ in 0..3 {
        for (device, song) in [("phone", "b"), ("tablet", "c")] {
            tokio::time::advance(Duration::from_secs(2)).await;
            report(&hub, device, playing(&[song], 0));
            assert_eq!(bases(&places_of(&hub).await), ["pc", "tablet", "phone"]);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn silent_playing_device_goes_stale_after_3_heartbeats() {
    let rig = Rig::new();
    let hub = rig.hub();
    let mut pc = join(&hub, "pc").await;
    let _phone = join(&hub, "phone").await;
    report(&hub, "pc", beat(playing(&["a"], 0), 10_000));
    tokio::time::advance(Duration::from_secs(29)).await;
    assert!(device_ids(&hub).contains(&"pc".to_string()));
    tokio::time::advance(Duration::from_secs(1)).await;
    let notice = next_named(&mut pc, "stale", SOON)
        .await
        .expect("told it is stale");
    assert_eq!(notice, json!({ "reason": "stale" }));
    assert!(pc.next_bytes().await.is_none(), "the stream ends");
    assert!(!device_ids(&hub).contains(&"pc".to_string()), "forgotten at once");
    assert_eq!(
        stored(&rig, "pc").expect("the pc's place").position_ms,
        30_000,
        "the last report's place, not extrapolated"
    );
}

/// Guard: older builds report without a heartbeat about every 30 s.
#[tokio::test(start_paused = true)]
async fn report_without_heartbeat_ms_every_31s_is_never_staled() {
    let rig = Rig::new();
    let hub = rig.hub();
    let mut pc = join(&hub, "pc").await;
    let _phone = join(&hub, "phone").await;
    report(&hub, "pc", playing(&["a"], 0));
    for round in 1..=5u64 {
        tokio::time::advance(Duration::from_secs(31)).await;
        assert!(device_ids(&hub).contains(&"pc".to_string()), "round {round}");
        report(
            &hub,
            "pc",
            PlaybackReport {
                position_ms: 30_000 + 31_000 * round,
                ..playing(&["a"], 0)
            },
        );
    }
    assert!(next_named(&mut pc, "stale", SOON).await.is_none());
}

/// Guard: a device that never reports is never staled.
#[tokio::test(start_paused = true)]
async fn idle_device_is_not_staled() {
    let rig = Rig::new();
    let hub = rig.hub();
    let mut pc = join(&hub, "pc").await;
    let _phone = join(&hub, "phone").await;
    tokio::time::advance(Duration::from_secs(600)).await;
    assert!(device_ids(&hub).contains(&"pc".to_string()));
    assert!(next_named(&mut pc, "stale", SOON).await.is_none());
}

#[tokio::test(start_paused = true)]
async fn heartbeat_only_reports_send_no_devices_event() {
    let rig = Rig::new();
    let hub = rig.hub();
    let mut pc = join(&hub, "pc").await;
    let _phone = join(&hub, "phone").await;
    let start = tokio::time::Instant::now();
    report(&hub, "phone", beat(playing(&["a"], 0), 10_000));
    drain(&mut pc).await;
    let heartbeat = |position_ms: u64| ReportRequest {
        report: PlaybackReport {
            position_ms,
            queue_track_ids: None,
            ..playing(&["a"], 0)
        },
        heartbeat_ms: Some(10_000),
        ..Default::default()
    };
    for k in 1..=4u64 {
        tokio::time::sleep_until(start + Duration::from_secs(10 * k)).await;
        report(&hub, "phone", heartbeat(30_000 + 10_000 * k));
    }
    assert!(
        next_named(&mut pc, "devices", SOON).await.is_none(),
        "40 s of heartbeats sent no devices event"
    );
    report(&hub, "phone", heartbeat(150_000));
    assert!(
        next_named(&mut pc, "devices", SOON).await.is_some(),
        "a seek still goes out"
    );
}

#[tokio::test(start_paused = true)]
async fn live_positions_are_sent_raw() {
    let rig = Rig::new();
    let hub = rig.hub();
    let _pc = join(&hub, "pc").await;
    let at = rig.now();
    report(&hub, "pc", playing(&["a"], 0));
    tokio::time::advance(Duration::from_secs(50)).await;
    let places = places_of(&hub).await;
    let row = place_of(&places, "pc");
    assert_eq!(row["live"], true);
    assert_eq!(row["positionMs"], 30_000);
    assert_eq!(row["positionAtServerMs"], at);
}

#[tokio::test(start_paused = true)]
async fn places_order_and_fields() {
    let rig = Rig::new();
    let old = saved_place("laptop", &["z"], 0, EPOCH - 3_600_000);
    rig.put(old.clone());
    let hub = rig.hub();
    let _pc = join(&hub, "pc").await;
    let tablet = join(&hub, "tablet").await;
    let _phone = join(&hub, "phone").await;
    let pc_at = rig.now();
    report(
        &hub,
        "pc",
        PlaybackReport {
            platform: Some("windows".into()),
            ..pressed(&["a", "b"], 0)
        },
    );
    tokio::time::advance(Duration::from_secs(1)).await;
    report(&hub, "tablet", playing(&["c"], 0));
    let places = places_of(&hub).await;
    assert_eq!(bases(&places), ["pc", "tablet", "laptop"]);
    let pc = place_of(&places, "pc");
    assert_eq!(pc["deviceId"], "pc");
    assert_eq!(pc["name"], "pc");
    assert_eq!(pc["platform"], "windows");
    assert_eq!(pc["live"], true);
    assert_eq!(pc["playing"], true);
    assert!(pc["session"].as_i64().is_some_and(|s| s >= pc_at));
    assert_eq!(pc["playedAtServerMs"], rig.now());
    assert_eq!(pc["positionMs"], 30_000);
    assert_eq!(pc["positionAtServerMs"], pc_at);
    assert_eq!(pc["current"]["trackId"], "a");
    assert_eq!(pc["queueCount"], 2);
    let laptop = place_of(&places, "laptop");
    assert_eq!(laptop["deviceId"], Value::Null);
    assert_eq!(laptop["name"], "laptop name");
    assert_eq!(laptop["platform"], "windows");
    assert_eq!(laptop["live"], false);
    assert_eq!(laptop["playing"], false);
    assert_eq!(laptop["session"], old.session);
    assert_eq!(laptop["playedAtServerMs"], old.played_ms);
    assert_eq!(laptop["positionMs"], 70_000);
    assert_eq!(laptop["positionAtServerMs"], old.saved_ms);
    assert_eq!(laptop["current"]["trackId"], "z");
    assert_eq!(laptop["queueCount"], 1);

    tokio::time::advance(Duration::from_secs(1)).await;
    report(&hub, "pc", paused(&["a", "b"], 0, 32_000));
    report(&hub, "phone", offline(paused(&["d"], 0, 10_000), rig.now() - 500));
    assert_eq!(
        bases(&places_of(&hub).await),
        ["tablet", "phone", "pc", "laptop"],
        "no tier for a paused active device"
    );

    let mut again = join(&hub, "pc").await;
    let snapshot = next_named(&mut again, "snapshot", SOON)
        .await
        .expect("a snapshot");
    assert_eq!(snapshot["selfBaseDeviceId"], "pc");
    assert!(
        bases(&places_in(&snapshot)).contains(&"pc".to_string()),
        "the recipient's own place is listed"
    );

    drop(tablet);
    assert_eq!(
        place_of(&places_of(&hub).await, "tablet")["live"],
        true,
        "live through the blip window"
    );
    tokio::time::advance(Duration::from_secs(5)).await;
    let places = places_of(&hub).await;
    let tablet = place_of(&places, "tablet");
    assert_eq!(tablet["live"], false);
    assert_eq!(tablet["deviceId"], Value::Null);
}

#[tokio::test(start_paused = true)]
async fn active_revision_never_repeats_after_the_bucket_empties() {
    let rig = Rig::new();
    let hub = rig.hub();
    let pc = join(&hub, "pc").await;
    report(&hub, "pc", playing(&["a"], 0));
    let first = hub.devices("sam")["activeRevision"].as_u64().expect("a revision");
    hub.leave(&session("sam", "pc"));
    drop(pc);
    tokio::time::advance(Duration::from_secs(1)).await;
    let mut again = join(&hub, "pc").await;
    let snapshot = next_named(&mut again, "snapshot", SOON)
        .await
        .expect("a snapshot");
    let second = snapshot["activeRevision"].as_u64().expect("a revision");
    assert!(second > first, "{second} after {first}");
}

/// Guard: a car, a headset resuming, or a phone back online mid-song beside the playing device
/// is never told to pause by the server.
#[tokio::test(start_paused = true)]
async fn system_started_device_beside_the_active_player_is_not_told_to_pause() {
    let rig = Rig::new();
    let hub = rig.hub();
    let mut pc = join(&hub, "pc").await;
    let mut car = join(&hub, "car").await;
    let mut earbuds = join(&hub, "earbuds").await;
    let mut phone = join(&hub, "phone").await;
    report(&hub, "pc", pressed(&["a"], 0));
    report(&hub, "car", playing(&["b"], 0));
    report(&hub, "earbuds", playing(&["c"], 0));
    report(&hub, "phone", offline(playing(&["d"], 0), rig.now() - 1_000));
    for sub in [&mut pc, &mut car, &mut earbuds, &mut phone] {
        assert!(next_named(sub, "command", SOON).await.is_none());
    }
    assert_eq!(hub.devices("sam")["activeDeviceId"], "pc");
}

#[tokio::test(start_paused = true)]
async fn session_keeps_across_restart_with_same_list_serial() {
    let rig = Rig::new();
    let serial = EPOCH - 5_000;
    let first = {
        let hub = rig.hub();
        let _pc = join(&hub, "pc").await;
        report(&hub, "pc", listed(playing(&["a"], 0), serial));
        let first = session_of(&hub, "pc").await;
        report(&hub, "pc", paused(&["a"], 0, 40_000));
        first
    };
    tokio::time::advance(Duration::from_secs(60)).await;
    let hub = rig.hub();
    let _pc = join(&hub, "pc").await;
    report(&hub, "pc", listed(playing(&["a"], 0), serial));
    assert_eq!(session_of(&hub, "pc").await, first);
}

#[tokio::test(start_paused = true)]
async fn list_serial_from_a_clock_far_ahead_counts_as_now() {
    let rig = Rig::new();
    let hub = rig.hub();
    let _pc = join(&hub, "pc").await;
    let started = rig.now();
    report(&hub, "pc", listed(playing(&["a"], 0), started + 86_400_000));
    let first = session_of(&hub, "pc").await;
    tokio::time::advance(Duration::from_secs(30)).await;
    report(&hub, "pc", listed(playing(&["b"], 0), started + 20_000));
    let second = session_of(&hub, "pc").await;
    assert!(second > first, "{second} after {first}");
}

#[tokio::test(start_paused = true)]
async fn the_same_list_serial_from_a_clock_far_ahead_keeps_one_session() {
    let rig = Rig::new();
    let hub = rig.hub();
    let _pc = join(&hub, "pc").await;
    let ahead = rig.now() + 86_400_000;
    report(&hub, "pc", listed(playing(&["a"], 0), ahead));
    let first = session_of(&hub, "pc").await;
    for _ in 0..3 {
        tokio::time::advance(Duration::from_secs(10)).await;
        report(&hub, "pc", listed(playing(&["a"], 0), ahead));
        assert_eq!(session_of(&hub, "pc").await, first);
    }
}

#[tokio::test(start_paused = true)]
async fn paused_stream_gets_a_keepalive_within_20s() {
    let rig = Rig::new();
    let hub = rig.hub();
    let mut pc = join(&hub, "pc").await;
    report(&hub, "pc", beat(playing(&["a"], 0), 10_000));
    let playing_gap = keepalive_gap(&mut pc).await;
    assert!(
        playing_gap <= Duration::from_secs(10),
        "the playing heartbeat: {playing_gap:?}"
    );
    report(&hub, "pc", beat(paused(&["a"], 0, 40_000), 60_000));
    let paused_gap = keepalive_gap(&mut pc).await;
    assert!(
        paused_gap <= Duration::from_secs(10),
        "never the paused 60 s: {paused_gap:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn read_failure_sends_places_unavailable_never_empty() {
    let rig = Rig::new();
    rig.put(saved_place("laptop", &["z"], 0, EPOCH - 60_000));
    rig.store.fail_reads(true);
    let hub = rig.hub();
    let mut pc = join(&hub, "pc").await;
    let snapshot = next_named(&mut pc, "snapshot", SOON).await.expect("a snapshot");
    assert_eq!(snapshot["placesUnavailable"], true);
    assert!(snapshot.get("places").is_none());
    let devices = hub.devices_read("sam").await;
    assert_eq!(devices["placesUnavailable"], true);
    assert!(devices.get("places").is_none());
    rig.store.fail_reads(false);
    let devices = hub.devices_read("sam").await;
    assert!(devices.get("placesUnavailable").is_none());
    assert_eq!(bases(&places_in(&devices)), ["laptop"]);
}

#[tokio::test(start_paused = true)]
async fn newer_row_after_delete_is_not_hidden_by_its_tombstone() {
    let rig = Rig::new();
    let hub = rig.hub();
    let _phone = join(&hub, "phone").await;
    let pc = join(&hub, "pc").await;
    report(&hub, "pc", playing(&["a"], 0));
    hub.revoke_device("sam", "pc");
    drop(pc);
    assert!(stored(&rig, "pc").is_none());
    tokio::time::advance(Duration::from_secs(1)).await;
    let _pc = join(&hub, "pc").await;
    report(&hub, "pc", playing(&["b"], 0));
    hub.leave(&session("sam", "pc"));
    hub.leave(&session("sam", "phone"));
    let _tablet = join(&hub, "tablet").await;
    let places = places_of(&hub).await;
    let pc = place_of(&places, "pc");
    assert_eq!(pc["current"]["trackId"], "b");
    assert_eq!(pc["live"], false);
}

#[tokio::test(start_paused = true)]
async fn local_resume_restores_without_device_only_songs() {
    let rig = Rig::new();
    let mut laptop = saved_place("laptop", &["a", "b", "c"], 0, EPOCH - 60_000);
    laptop.local_track_offsets = vec![1];
    rig.put(laptop);
    let hub = rig.hub();
    let _phone = join(&hub, "phone").await;
    report(&hub, "phone", receiver());
    let action = local_action(
        hub.resume(&session("sam", "phone"), &resume_from("laptop", Some("a")))
            .await
            .expect("answered"),
    );
    assert_eq!(action["type"], "loadTransfer");
    assert_eq!(action["queueTrackIds"], json!(["a", "c"]));
    assert_eq!(action["skippedLocalCount"], 1);
    assert_eq!(action["positionMs"], 70_000);
    assert_eq!(action["positionAtServerMs"], Value::Null);
    assert_eq!(action["sleepTimer"], Value::Null);
    assert!(action.get("expiresAtServerMs").is_none());
}

#[tokio::test(start_paused = true)]
async fn resume_moves_from_live_source() {
    let rig = Rig::new();
    let hub = rig.hub();
    let mut pc = join(&hub, "pc").await;
    let mut phone = join(&hub, "phone").await;
    report(&hub, "pc", playing(&["a", "b"], 0));
    let asking = {
        let hub = hub.clone();
        tokio::spawn(async move {
            hub.resume(&session("sam", "phone"), &resume_from("pc", Some("a")))
                .await
        })
    };
    let load = next_named(&mut phone, "command", SOON)
        .await
        .expect("the queue came");
    assert_eq!(load["action"]["type"], "loadTransfer");
    assert!(load["action"]["positionAtServerMs"].as_i64().is_some());
    let id = load["commandId"].as_str().expect("an id").to_string();
    assert_eq!(
        hub.ack(&session("sam", "phone"), &ack(&id, true)),
        AckOutcome::Relayed
    );
    match asking.await.expect("ran").expect("answered") {
        ResumeOutcome::Moved(result) => assert!(result.ok && result.from_device_paused, "{result:?}"),
        other => panic!("not a move: {other:?}"),
    }
    let pause = next_named(&mut pc, "command", SOON).await.expect("the pc pauses");
    assert_eq!(pause["action"]["reason"], "transferred");
    assert_eq!(hub.devices("sam")["activeDeviceId"], "phone");
}

#[tokio::test(start_paused = true)]
async fn resume_plans_locally() {
    let rig = Rig::new();
    rig.put(saved_place("laptop", &["a", "b", "c"], 1, EPOCH - 60_000));
    let hub = rig.hub();
    let _phone = join(&hub, "phone").await;
    let action = local_action(
        hub.resume(&session("sam", "phone"), &resume_from("laptop", Some("b")))
            .await
            .expect("answered"),
    );
    assert_eq!(action["startIndex"], 1);
    assert_eq!(action["positionMs"], 70_000);
    assert_eq!(action["current"]["trackId"], "b");
    assert_eq!(action["play"], true);
    assert_eq!(action["fromDeviceName"], "laptop name");
}

#[tokio::test(start_paused = true)]
async fn local_resume_deletes_source_on_first_playing_report() {
    let rig = Rig::new();
    rig.put(saved_place("laptop", &["a", "b"], 0, EPOCH - 60_000));
    let hub = rig.hub();
    let _phone = join(&hub, "phone").await;
    local_action(
        hub.resume(&session("sam", "phone"), &resume_from("laptop", Some("a")))
            .await
            .expect("answered"),
    );
    rig.store.take_ops();
    report(&hub, "phone", paused(&["a", "b"], 0, 70_000));
    assert!(writes(&rig.store.take_ops(), "laptop").is_empty());
    report(&hub, "phone", playing(&["a", "b"], 0));
    assert_eq!(writes(&rig.store.take_ops(), "laptop"), ["delete"]);
    assert!(!bases(&places_of(&hub).await).contains(&"laptop".to_string()));
}

#[tokio::test(start_paused = true)]
async fn resume_refuses_changed_track() {
    let rig = Rig::new();
    rig.put(saved_place("laptop", &["x"], 0, EPOCH - 60_000));
    let hub = rig.hub();
    let _pc = join(&hub, "pc").await;
    let _phone = join(&hub, "phone").await;
    report(&hub, "pc", playing(&["a"], 0));
    for (from, expect, code) in [
        ("pc", "b", "changed"),
        ("laptop", "y", "changed"),
        ("nobody", "a", "no_place"),
    ] {
        let outcome = hub
            .resume(&session("sam", "phone"), &resume_from(from, Some(expect)))
            .await
            .expect("answered");
        assert_eq!(outcome, ResumeOutcome::Refused(code.into()), "{from}");
    }
}

#[tokio::test(start_paused = true)]
async fn resume_before_first_report_uses_body_capabilities() {
    let rig = Rig::new();
    let hub = rig.hub();
    let _pc = join(&hub, "pc").await;
    let mut phone = join(&hub, "phone").await;
    report(&hub, "pc", playing(&["a"], 0));
    let asking = {
        let hub = hub.clone();
        tokio::spawn(async move {
            hub.resume(&session("sam", "phone"), &resume_from("pc", Some("a")))
                .await
        })
    };
    let load = next_named(&mut phone, "command", SOON)
        .await
        .expect("the queue came, though the phone never reported");
    let id = load["commandId"].as_str().expect("an id").to_string();
    assert_eq!(
        hub.ack(&session("sam", "phone"), &ack(&id, true)),
        AckOutcome::Relayed
    );
    assert!(matches!(
        asking.await.expect("ran").expect("answered"),
        ResumeOutcome::Moved(TransferResult { ok: true, .. })
    ));
}

#[tokio::test(start_paused = true)]
async fn resume_by_base_id_of_a_forgotten_tab() {
    let rig = Rig::new();
    let hub = rig.hub();
    let tab = ConnectSession {
        base_device_id: "browser".into(),
        ..session("sam", "tab-1")
    };
    let _tab = hub.open_read(&tab, "Browser").await.expect("opens");
    hub.publish(&tab, playing(&["a", "b"], 0).into())
        .expect("reports");
    hub.leave(&tab);
    let _phone = join(&hub, "phone").await;
    let action = local_action(
        hub.resume(&session("sam", "phone"), &resume_from("browser", Some("a")))
            .await
            .expect("answered"),
    );
    assert_eq!(action["queueTrackIds"], json!(["a", "b"]));
}

#[tokio::test(start_paused = true)]
async fn slow_target_answer_stops_the_target() {
    let rig = Rig::new();
    let hub = rig.hub();
    let mut pc = join(&hub, "pc").await;
    let mut phone = join(&hub, "phone").await;
    report(&hub, "pc", playing(&["a"], 0));
    report(&hub, "phone", receiver());
    let asking = {
        let hub = hub.clone();
        tokio::spawn(async move { hub.transfer(&session("sam", "pc"), &move_to("phone")).await })
    };
    let load = next_named(&mut phone, "command", SOON)
        .await
        .expect("the queue came");
    let id = load["commandId"].as_str().expect("an id").to_string();
    let slow = AckRequest {
        error_code: Some("target_slow".into()),
        ..ack(&id, false)
    };
    assert_eq!(hub.ack(&session("sam", "phone"), &slow), AckOutcome::Relayed);
    let result = asking.await.expect("ran").expect("answered");
    assert_eq!(result.error_code.as_deref(), Some("target_slow"));
    let stop = next_named(&mut phone, "command", SOON)
        .await
        .expect("the phone is told to stop");
    assert_eq!(stop["action"]["type"], "pauseSystem");
    assert_eq!(stop["action"]["reason"], "transfer_expired");
    assert_eq!(stop["action"]["commandId"], id.as_str());
    assert!(next_named(&mut pc, "command", SOON).await.is_none());
    assert_eq!(hub.devices("sam")["activeDeviceId"], "pc");
}

#[tokio::test(start_paused = true)]
async fn transfer_waits_7_5s() {
    let rig = Rig::new();
    let hub = rig.hub();
    let _pc = join(&hub, "pc").await;
    let mut phone = join(&hub, "phone").await;
    report(&hub, "pc", playing(&["a"], 0));
    report(&hub, "phone", receiver());
    let asking = {
        let hub = hub.clone();
        tokio::spawn(async move { hub.transfer(&session("sam", "pc"), &move_to("phone")).await })
    };
    let load = next_named(&mut phone, "command", SOON)
        .await
        .expect("the queue came");
    tokio::time::advance(Duration::from_secs(7)).await;
    let id = load["commandId"].as_str().expect("an id").to_string();
    assert_eq!(
        hub.ack(&session("sam", "phone"), &ack(&id, true)),
        AckOutcome::Relayed
    );
    assert!(asking.await.expect("ran").expect("answered").ok);
    assert_eq!(TRANSFER_WAIT, Duration::from_millis(7_500));
}

#[tokio::test(start_paused = true)]
async fn load_transfer_position_at_server_ms_matches_its_position() {
    let rig = Rig::new();
    let hub = rig.hub();
    let _pc = join(&hub, "pc").await;
    let mut phone = join(&hub, "phone").await;
    let at = rig.now();
    report(&hub, "pc", beat(playing(&["a"], 0), 10_000));
    report(&hub, "phone", receiver());
    tokio::time::advance(Duration::from_secs(20)).await;
    for (expected_position, expected_at) in [(42_000, Some(at + 12_000)), (50_000, None)] {
        let asking = {
            let hub = hub.clone();
            tokio::spawn(async move { hub.transfer(&session("sam", "pc"), &move_to("phone")).await })
        };
        let load = next_named(&mut phone, "command", SOON)
            .await
            .expect("the queue came");
        assert_eq!(load["action"]["positionMs"], expected_position);
        assert_eq!(load["action"]["positionAtServerMs"].as_i64(), expected_at);
        let id = load["commandId"].as_str().expect("an id").to_string();
        assert_eq!(
            hub.ack(&session("sam", "phone"), &ack(&id, false)),
            AckOutcome::Relayed
        );
        let _ = asking.await;
        report(&hub, "pc", beat(paused(&["a"], 0, 50_000), 10_000));
    }
}

#[tokio::test(start_paused = true)]
async fn a_move_target_has_a_session_from_the_commit() {
    let rig = Rig::new();
    let hub = rig.hub();
    let _pc = join(&hub, "pc").await;
    let mut phone = join(&hub, "phone").await;
    report(&hub, "pc", playing(&["a", "b"], 0));
    report(&hub, "phone", paused(&["z"], 0, 0));
    assert!(move_music(&hub, "pc", "phone", &mut phone).await.ok);
    assert!(session_of(&hub, "phone").await > 0);
}

#[tokio::test(start_paused = true)]
async fn load_transfer_at_the_song_end_carries_no_running_clock() {
    let rig = Rig::new();
    let hub = rig.hub();
    let _pc = join(&hub, "pc").await;
    let mut phone = join(&hub, "phone").await;
    let near_end = PlaybackReport {
        position_ms: 235_000,
        ..playing(&["a", "b"], 0)
    };
    report(&hub, "pc", beat(near_end, 10_000));
    report(&hub, "phone", receiver());
    tokio::time::advance(Duration::from_secs(10)).await;
    let asking = {
        let hub = hub.clone();
        tokio::spawn(async move { hub.transfer(&session("sam", "pc"), &move_to("phone")).await })
    };
    let load = next_named(&mut phone, "command", SOON)
        .await
        .expect("the queue came");
    assert_eq!(load["action"]["positionMs"], 240_000);
    assert_eq!(load["action"]["positionAtServerMs"], Value::Null);
    asking.abort();
}

type Asking = tokio::task::JoinHandle<Result<TransferResult, ConnectError>>;

/// The pc reports `source`, then asks the phone to take it: the request, and the phone's
/// `loadTransfer` command.
async fn slow_move(hub: &ConnectHub, source: ReportRequest, phone: &mut Subscription) -> (Asking, Value) {
    report(hub, "pc", source);
    report(hub, "phone", receiver());
    let asking = {
        let hub = hub.clone();
        tokio::spawn(async move { hub.transfer(&session("sam", "pc"), &move_to("phone")).await })
    };
    let load = next_named(phone, "command", SOON).await.expect("the queue came");
    assert_eq!(load["action"]["type"], "loadTransfer");
    (asking, load)
}

fn id_of(command: &Value) -> String {
    command["commandId"].as_str().expect("an id").to_string()
}

async fn still_waiting(asking: &mut Asking, within: Duration) -> bool {
    tokio::time::timeout(within, asking).await.is_err()
}

async fn answer_within(asking: &mut Asking, within: Duration) -> TransferResult {
    tokio::time::timeout(within, asking)
        .await
        .expect("answered in time")
        .expect("ran")
        .expect("answered")
}

/// Whether no command and no command answer reach `sub` within `within`.
async fn hears_nothing(sub: &mut Subscription, within: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + within;
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let Ok(Some((bytes, _))) = tokio::time::timeout(left, sub.next_bytes()).await else {
            return true;
        };
        if bytes.starts_with(b"event: command") {
            return false;
        }
    }
}

async fn told_to_stop(phone: &mut Subscription, id: &str) {
    let stop = next_named(phone, "command", SOON)
        .await
        .expect("the phone is told to stop");
    assert_eq!(stop["action"]["type"], "pauseSystem");
    assert_eq!(stop["action"]["reason"], "transfer_expired");
    assert_eq!(stop["action"]["commandId"], id);
}

/// Progress answers every 2 s from the move's start until 30 s in, the pc reporting the same
/// song as it goes.
async fn ping_until_30s(hub: &ConnectHub, asking: &mut Asking, id: &str) {
    for _ in 0..15 {
        assert_eq!(
            hub.ack(&session("sam", "phone"), &progress(id)),
            AckOutcome::Progressed
        );
        report(hub, "pc", playing(&["a", "b"], 0));
        assert!(still_waiting(asking, Duration::from_secs(2)).await);
    }
}

fn station(id: &str) -> PlaybackReport {
    let mut current = track("r", TrackKind::Radio);
    current.station_id = Some(id.into());
    PlaybackReport {
        current: Some(current),
        ..playing(&["r"], 0)
    }
}

#[tokio::test(start_paused = true)]
async fn progress_ack_extends_the_move_up_to_the_cap() {
    let rig = Rig::new();
    let hub = rig.hub();
    let mut pc = join(&hub, "pc").await;
    let mut phone = join(&hub, "phone").await;
    let (mut asking, load) = slow_move(&hub, playing(&["a", "b"], 0).into(), &mut phone).await;
    let began = rig.now();
    assert_eq!(
        load["action"]["giveUpAtServerMs"].as_i64(),
        Some(began + TRANSFER_CAP.as_millis() as i64)
    );
    assert_eq!(
        load["action"]["expiresAtServerMs"].as_i64(),
        Some(began + TRANSFER_WAIT.as_millis() as i64)
    );
    let id = id_of(&load);
    ping_until_30s(&hub, &mut asking, &id).await;
    assert_eq!(
        hub.ack(&session("sam", "phone"), &progress(&id)),
        AckOutcome::Progressed
    );
    assert!(still_waiting(&mut asking, Duration::from_secs(1)).await);
    assert_eq!(
        hub.ack(&session("sam", "phone"), &ack(&id, true)),
        AckOutcome::Relayed
    );
    assert!(answer_within(&mut asking, SOON).await.ok);
    let pause = next_named(&mut pc, "command", SOON).await.expect("the pc pauses");
    assert_eq!(pause["action"]["reason"], "transferred");
    assert_eq!(hub.devices("sam")["activeDeviceId"], "phone");
}

#[tokio::test(start_paused = true)]
async fn progress_ack_from_another_device_is_refused() {
    let rig = Rig::new();
    let hub = rig.hub();
    let _pc = join(&hub, "pc").await;
    let mut phone = join(&hub, "phone").await;
    let _tablet = join(&hub, "tablet").await;
    let (mut asking, load) = slow_move(&hub, playing(&["a", "b"], 0).into(), &mut phone).await;
    let id = id_of(&load);
    let outcome = hub.ack(&session("sam", "tablet"), &progress(&id));
    assert_eq!(outcome, AckOutcome::NotTarget);
    assert_eq!(outcome.code(), Some("not_target"));
    assert!(still_waiting(&mut asking, Duration::from_millis(7_400)).await);
    let result = answer_within(&mut asking, Duration::from_millis(200)).await;
    assert_eq!(result.error_code.as_deref(), Some("target_unresponsive"));
}

#[tokio::test(start_paused = true)]
async fn progress_ack_for_a_plain_command_keeps_it_pending() {
    let rig = Rig::new();
    let hub = rig.hub();
    let mut pc = join(&hub, "pc").await;
    let _phone = join(&hub, "phone").await;
    let sent = hub
        .command(
            &session("sam", "pc"),
            &command("phone", "c1", ClientConnectAction::Play),
        )
        .expect("sent");
    assert!(sent.accepted);
    assert_eq!(
        hub.ack(&session("sam", "phone"), &progress("c1")),
        AckOutcome::Unknown
    );
    assert!(hears_nothing(&mut pc, SOON).await);
    assert_eq!(
        hub.ack(&session("sam", "phone"), &ack("c1", true)),
        AckOutcome::Relayed
    );
    let answer = next_named(&mut pc, "commandAck", SOON)
        .await
        .expect("the answer came");
    assert_eq!(answer["commandId"], "c1");
    assert_eq!(answer["ok"], true);
}

#[tokio::test(start_paused = true)]
async fn late_progress_ack_after_expiry_answers_transfer_expired() {
    let rig = Rig::new();
    let hub = rig.hub();
    let mut pc = join(&hub, "pc").await;
    let mut phone = join(&hub, "phone").await;
    let (mut asking, load) = slow_move(&hub, playing(&["a", "b"], 0).into(), &mut phone).await;
    let id = id_of(&load);
    let result = answer_within(&mut asking, Duration::from_secs(8)).await;
    assert_eq!(result.error_code.as_deref(), Some("target_unresponsive"));
    assert_eq!(
        hub.ack(&session("sam", "phone"), &progress(&id)),
        AckOutcome::Expired
    );
    assert!(hears_nothing(&mut phone, SOON).await);
    assert!(hears_nothing(&mut pc, SOON).await);
    assert_eq!(hub.devices("sam")["activeDeviceId"], "pc");
}

#[tokio::test(start_paused = true)]
async fn progress_ack_after_commit_answers_unknown_command() {
    let rig = Rig::new();
    let hub = rig.hub();
    let _pc = join(&hub, "pc").await;
    let mut phone = join(&hub, "phone").await;
    let (mut asking, load) = slow_move(&hub, playing(&["a", "b"], 0).into(), &mut phone).await;
    let id = id_of(&load);
    assert_eq!(
        hub.ack(&session("sam", "phone"), &ack(&id, true)),
        AckOutcome::Relayed
    );
    assert!(answer_within(&mut asking, SOON).await.ok);
    let outcome = hub.ack(&session("sam", "phone"), &progress(&id));
    assert_eq!(outcome, AckOutcome::Unknown);
    assert_eq!(outcome.code(), Some("unknown_command"));
}

#[tokio::test(start_paused = true)]
async fn a_progress_ack_never_completes_the_move() {
    let rig = Rig::new();
    let hub = rig.hub();
    let mut pc = join(&hub, "pc").await;
    let mut phone = join(&hub, "phone").await;
    let (mut asking, load) = slow_move(&hub, playing(&["a", "b"], 0).into(), &mut phone).await;
    let id = id_of(&load);
    assert_eq!(
        hub.ack(&session("sam", "phone"), &progress(&id)),
        AckOutcome::Progressed
    );
    assert!(hears_nothing(&mut pc, SOON).await);
    assert!(still_waiting(&mut asking, SOON).await);
    assert_eq!(hub.devices("sam")["activeDeviceId"], "pc");
    assert_eq!(
        hub.ack(&session("sam", "phone"), &ack(&id, true)),
        AckOutcome::Relayed
    );
    assert!(answer_within(&mut asking, SOON).await.ok);
}

#[tokio::test(start_paused = true)]
async fn no_progress_ack_still_gives_up_at_7_5s() {
    let rig = Rig::new();
    let hub = rig.hub();
    let mut pc = join(&hub, "pc").await;
    let mut phone = join(&hub, "phone").await;
    let (mut asking, _load) = slow_move(&hub, playing(&["a", "b"], 0).into(), &mut phone).await;
    assert!(still_waiting(&mut asking, Duration::from_millis(7_400)).await);
    let result = answer_within(&mut asking, Duration::from_millis(200)).await;
    assert_eq!(result.error_code.as_deref(), Some("target_unresponsive"));
    assert!(hears_nothing(&mut phone, SOON).await);
    assert!(hears_nothing(&mut pc, SOON).await);
    assert_eq!(hub.devices("sam")["activeDeviceId"], "pc");
}

#[tokio::test(start_paused = true)]
async fn capped_move_after_progress_acks_answers_target_slow() {
    let rig = Rig::new();
    let hub = rig.hub();
    let mut pc = join(&hub, "pc").await;
    let mut phone = join(&hub, "phone").await;
    let (mut asking, load) = slow_move(&hub, playing(&["a", "b"], 0).into(), &mut phone).await;
    let id = id_of(&load);
    ping_until_30s(&hub, &mut asking, &id).await;
    assert_eq!(
        hub.ack(&session("sam", "phone"), &progress(&id)),
        AckOutcome::Progressed
    );
    assert!(still_waiting(&mut asking, Duration::from_millis(1_900)).await);
    let result = answer_within(&mut asking, Duration::from_millis(200)).await;
    assert_eq!(result.error_code.as_deref(), Some("target_slow"));
    assert!(!result.from_device_paused);
    told_to_stop(&mut phone, &id).await;
    assert!(hears_nothing(&mut pc, SOON).await);
    assert_eq!(hub.devices("sam")["activeDeviceId"], "pc");
    assert_eq!(
        hub.ack(&session("sam", "phone"), &progress(&id)),
        AckOutcome::Expired
    );
}

#[tokio::test(start_paused = true)]
async fn an_early_progress_ack_never_shortens_the_first_wait() {
    let rig = Rig::new();
    let hub = rig.hub();
    let _pc = join(&hub, "pc").await;
    let mut phone = join(&hub, "phone").await;
    let (mut asking, load) = slow_move(&hub, playing(&["a", "b"], 0).into(), &mut phone).await;
    let id = id_of(&load);
    assert_eq!(
        hub.ack(&session("sam", "phone"), &progress(&id)),
        AckOutcome::Progressed
    );
    assert!(still_waiting(&mut asking, Duration::from_millis(7_400)).await);
    let result = answer_within(&mut asking, Duration::from_millis(200)).await;
    assert_eq!(result.error_code.as_deref(), Some("target_unresponsive"));
}

#[tokio::test(start_paused = true)]
async fn a_progress_lapse_expires_the_move_and_stops_the_target() {
    let rig = Rig::new();
    let hub = rig.hub();
    let mut pc = join(&hub, "pc").await;
    let mut phone = join(&hub, "phone").await;
    let (mut asking, load) = slow_move(&hub, playing(&["a", "b"], 0).into(), &mut phone).await;
    let id = id_of(&load);
    assert_eq!(
        hub.ack(&session("sam", "phone"), &progress(&id)),
        AckOutcome::Progressed
    );
    assert!(still_waiting(&mut asking, Duration::from_secs(2)).await);
    assert_eq!(
        hub.ack(&session("sam", "phone"), &progress(&id)),
        AckOutcome::Progressed
    );
    assert!(still_waiting(&mut asking, Duration::from_millis(5_900)).await);
    let result = answer_within(&mut asking, Duration::from_millis(200)).await;
    assert_eq!(result.error_code.as_deref(), Some("target_unresponsive"));
    told_to_stop(&mut phone, &id).await;
    assert!(hears_nothing(&mut pc, SOON).await);
    assert_eq!(
        hub.ack(&session("sam", "phone"), &ack(&id, true)),
        AckOutcome::Expired
    );
    assert_eq!(hub.devices("sam")["activeDeviceId"], "pc");
}

#[tokio::test(start_paused = true)]
async fn a_dropped_waiter_ends_at_once() {
    let rig = Rig::new();
    let hub = rig.hub();
    let _pc = join(&hub, "pc").await;
    let mut phone = join(&hub, "phone").await;
    let (mut asking, load) = slow_move(&hub, playing(&["a", "b"], 0).into(), &mut phone).await;
    let id = id_of(&load);
    assert_eq!(
        hub.ack(&session("sam", "phone"), &progress(&id)),
        AckOutcome::Progressed
    );
    hub.leave(&session("sam", "phone"));
    let result = answer_within(&mut asking, Duration::from_millis(10)).await;
    assert_eq!(result.error_code.as_deref(), Some("target_unresponsive"));
}

#[tokio::test(start_paused = true)]
async fn a_source_change_while_waiting_ends_the_move_as_changed() {
    let cases: [(&str, ReportRequest, ReportRequest); 3] = [
        (
            "a newer list",
            listed(playing(&["a", "b"], 0), 100),
            listed(playing(&["a", "b"], 0), 200),
        ),
        (
            "a song outside the queue",
            playing(&["a", "b"], 0).into(),
            playing(&["z"], 0).into(),
        ),
        ("another station", station("ir-7").into(), station("ir-8").into()),
    ];
    for (case, before, during) in cases {
        let rig = Rig::new();
        let hub = rig.hub();
        let mut pc = join(&hub, "pc").await;
        let mut phone = join(&hub, "phone").await;
        let (mut asking, load) = slow_move(&hub, before, &mut phone).await;
        let id = id_of(&load);
        assert_eq!(
            hub.ack(&session("sam", "phone"), &progress(&id)),
            AckOutcome::Progressed,
            "{case}"
        );
        report(&hub, "pc", during);
        let result = answer_within(&mut asking, SOON).await;
        assert_eq!(result.error_code.as_deref(), Some("changed"), "{case}");
        told_to_stop(&mut phone, &id).await;
        assert!(hears_nothing(&mut pc, SOON).await, "{case}");
        assert_eq!(hub.devices("sam")["activeDeviceId"], "pc", "{case}");
        assert_eq!(
            hub.ack(&session("sam", "phone"), &ack(&id, true)),
            AckOutcome::Expired,
            "{case}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_natural_advance_while_waiting_never_ends_the_move() {
    let rig = Rig::new();
    let hub = rig.hub();
    let mut pc = join(&hub, "pc").await;
    let mut phone = join(&hub, "phone").await;
    let (mut asking, load) = slow_move(&hub, listed(window(0, 10, 1), 100), &mut phone).await;
    let id = id_of(&load);
    let ticked = PlaybackReport {
        position_ms: 4_000,
        ..window(0, 10, 1)
    };
    let paused_there = PlaybackReport {
        playing: false,
        ..window(5, 12, 2)
    };
    let settings = PlaybackReport {
        shuffle: true,
        repeat: super::types::RepeatMode::All,
        volume: Some(0.4),
        ..window(5, 12, 2)
    };
    let reports: [ReportRequest; 6] = [
        listed(ticked, 100),
        listed(window(0, 11, 1), 100),
        listed(window(5, 12, 2), 100),
        listed(paused_there, 100),
        listed(settings, 100),
        window(5, 13, 2).into(),
    ];
    for during in reports {
        report(&hub, "pc", during);
        assert!(still_waiting(&mut asking, Duration::from_millis(500)).await);
    }
    assert!(hears_nothing(&mut phone, SOON).await);
    assert_eq!(
        hub.ack(&session("sam", "phone"), &ack(&id, true)),
        AckOutcome::Relayed
    );
    assert!(answer_within(&mut asking, SOON).await.ok);
    let pause = next_named(&mut pc, "command", SOON).await.expect("the pc pauses");
    assert_eq!(pause["action"]["reason"], "transferred");
}

/// The pc reports `before`, `during` comes from the pc while the phone is still starting the
/// move, and the move still lands once the phone sounds.
async fn move_survives(before: ReportRequest, during: ReportRequest) {
    let rig = Rig::new();
    let hub = rig.hub();
    let mut pc = join(&hub, "pc").await;
    let mut phone = join(&hub, "phone").await;
    let (mut asking, load) = slow_move(&hub, before, &mut phone).await;
    let id = id_of(&load);
    assert_eq!(
        hub.ack(&session("sam", "phone"), &progress(&id)),
        AckOutcome::Progressed
    );
    report(&hub, "pc", during);
    assert!(still_waiting(&mut asking, SOON).await);
    assert!(hears_nothing(&mut phone, SOON).await);
    assert_eq!(
        hub.ack(&session("sam", "phone"), &ack(&id, true)),
        AckOutcome::Relayed
    );
    assert!(answer_within(&mut asking, SOON).await.ok);
    let pause = next_named(&mut pc, "command", SOON).await.expect("the pc pauses");
    assert_eq!(pause["action"]["reason"], "transferred");
    assert_eq!(hub.devices("sam")["activeDeviceId"], "phone");
}

#[tokio::test(start_paused = true)]
async fn a_station_report_with_nothing_current_never_ends_the_move() {
    let nothing = PlaybackReport {
        current: None,
        ..station("ir-7")
    };
    move_survives(station("ir-7").into(), nothing.into()).await;
}

#[tokio::test(start_paused = true)]
async fn a_source_advancing_onto_a_local_song_never_ends_the_move() {
    let on_local = PlaybackReport {
        current: Some(track("mine", TrackKind::Local)),
        ..playing(&["a", "mine", "b"], 1)
    };
    move_survives(playing(&["a", "mine", "b"], 0).into(), on_local.into()).await;
}

#[tokio::test(start_paused = true)]
async fn a_same_serial_advance_off_the_planned_set_never_ends_the_move() {
    let unlisted = PlaybackReport {
        queue_track_ids: None,
        ..playing(&["z"], 0)
    };
    move_survives(listed(playing(&["a", "b"], 0), 100), listed(unlisted, 100)).await;
    move_survives(
        listed(playing(&["a", "b"], 0), 100),
        listed(playing(&["a", "b", "radio"], 2), 100),
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_resume_move_is_extended_by_progress_acks() {
    let rig = Rig::new();
    let hub = rig.hub();
    let mut pc = join(&hub, "pc").await;
    let mut phone = join(&hub, "phone").await;
    report(&hub, "pc", playing(&["a", "b"], 0));
    let mut asking = {
        let hub = hub.clone();
        tokio::spawn(async move {
            hub.resume(&session("sam", "phone"), &resume_from("pc", Some("a")))
                .await
        })
    };
    let load = next_named(&mut phone, "command", SOON)
        .await
        .expect("the queue came");
    assert_eq!(load["action"]["type"], "loadTransfer");
    let id = id_of(&load);
    for _ in 0..15 {
        assert_eq!(
            hub.ack(&session("sam", "phone"), &progress(&id)),
            AckOutcome::Progressed
        );
        report(&hub, "pc", playing(&["a", "b"], 0));
        assert!(
            tokio::time::timeout(Duration::from_secs(2), &mut asking)
                .await
                .is_err()
        );
    }
    assert_eq!(
        hub.ack(&session("sam", "phone"), &ack(&id, true)),
        AckOutcome::Relayed
    );
    match tokio::time::timeout(SOON, asking)
        .await
        .expect("answered in time")
        .expect("ran")
        .expect("answered")
    {
        ResumeOutcome::Moved(result) => assert!(result.ok && result.from_device_paused, "{result:?}"),
        other => panic!("not a move: {other:?}"),
    }
    let pause = next_named(&mut pc, "command", SOON).await.expect("the pc pauses");
    assert_eq!(pause["action"]["reason"], "transferred");
    assert_eq!(hub.devices("sam")["activeDeviceId"], "phone");
}

#[tokio::test(start_paused = true)]
async fn two_devices_playing_separately_keep_active_unchanged_and_separate_places() {
    let rig = Rig::new();
    let hub = rig.hub();
    let mut pc = join(&hub, "pc").await;
    let mut web = join(&hub, "web").await;
    let mut phone = join(&hub, "phone").await;

    // Device A (pc) starts playing explicitly and becomes active.
    report(&hub, "pc", pressed(&["a"], 0));
    let before = hub.devices("sam");
    assert_eq!(before["activeDeviceId"], "pc");
    let rev0 = before["activeRevision"].as_u64().expect("a revision");

    // Device B (web) plays separately (playing: true, explicit_play: false):
    // active stays pc, activeRevision does NOT advance, ZERO pauseSystem sent to pc,
    // both appear live & playing in devices and places with separate stored places.
    report(&hub, "web", playing(&["b"], 0));
    let web_reported_at = rig.now();
    assert!(
        next_named(&mut pc, "command", SOON).await.is_none(),
        "playing separately must never pause active device"
    );
    let view = hub.devices("sam");
    assert_eq!(view["activeDeviceId"], "pc");
    assert_eq!(view["activeRevision"].as_u64(), Some(rev0));
    let devs = view["devices"].as_array().expect("devices");
    assert!(
        devs.iter()
            .any(|d| d["deviceId"] == "pc" && d["playing"] == true && d["isActive"] == true)
    );
    assert!(
        devs.iter()
            .any(|d| d["deviceId"] == "web" && d["playing"] == true && d["isActive"] == false)
    );
    let places = view["places"].as_array().expect("places");
    assert_eq!(places.len(), 2);
    assert_eq!(places[0]["deviceId"], "pc");
    assert_eq!(places[0]["playing"], true);
    assert_eq!(places[1]["deviceId"], "web");
    assert_eq!(places[1]["playing"], true);
    assert_eq!(
        stored(&rig, "pc").expect("pc place").current.track_id.as_deref(),
        Some("a")
    );
    assert_eq!(
        stored(&rig, "web")
            .expect("web place")
            .current
            .track_id
            .as_deref(),
        Some("b")
    );

    // If A pauses and immediately plays again (explicit_play: true) before B's heartbeat,
    // B receives playing_elsewhere (which B ignores when Play separately is ON) while both keep
    // separate connect_place entries.
    tokio::time::advance(Duration::from_secs(5)).await;
    report(&hub, "pc", paused(&["a"], 0, 35_000));
    report(&hub, "pc", pressed(&["a"], 0));
    let elsewhere = next_named(&mut web, "command", SOON)
        .await
        .expect("web receives playing_elsewhere when active device explicitly plays again");
    assert_eq!(elsewhere["action"]["type"], "pauseSystem");
    assert_eq!(elsewhere["action"]["reason"], "playing_elsewhere");
    assert_eq!(
        stored(&rig, "pc").expect("pc place").current.track_id.as_deref(),
        Some("a")
    );
    assert_eq!(
        stored(&rig, "web").expect("web place").position_ms,
        30_000 + (rig.now() - web_reported_at) as u64,
        "web's separate place is interpolated and kept"
    );

    // A 3rd device C (phone) playing explicitly notifies BOTH playing devices (pc and web).
    report(&hub, "phone", pressed(&["c"], 0));
    let pc_pause = next_named(&mut pc, "command", SOON).await.expect("pc pauses");
    let web_pause = next_named(&mut web, "command", SOON)
        .await
        .expect("web receives playing_elsewhere");
    assert_eq!(pc_pause["action"]["reason"], "playing_elsewhere");
    assert_eq!(web_pause["action"]["reason"], "playing_elsewhere");
    assert_eq!(hub.devices("sam")["activeDeviceId"], "phone");

    // Explicit Move here from live phone to web pauses phone with reason: transferred.
    let moving = {
        let hub = hub.clone();
        tokio::spawn(async move {
            hub.transfer(
                &session("sam", "web"),
                &TransferRequest {
                    from_device_id: Some("phone".into()),
                    to_device_id: "web".into(),
                    play: true,
                },
            )
            .await
        })
    };
    let load = next_named(&mut web, "command", SOON).await.expect("loadTransfer");
    assert_eq!(load["action"]["type"], "loadTransfer");
    let cmd_id = id_of(&load);
    assert_eq!(
        hub.ack(&session("sam", "web"), &ack(&cmd_id, true)),
        AckOutcome::Relayed
    );
    let result = moving.await.expect("joined").expect("transferred");
    assert!(result.ok && result.from_device_paused, "{result:?}");
    let phone_pause = next_named(&mut phone, "command", SOON)
        .await
        .expect("phone paused by explicit transfer");
    assert_eq!(phone_pause["action"]["reason"], "transferred");
    assert_eq!(hub.devices("sam")["activeDeviceId"], "web");
    assert!(stored(&rig, "phone").is_none());
}

#[tokio::test(start_paused = true)]
async fn transfer_from_separate_device_to_third_saves_active_place_before_pausing_it() {
    let rig = Rig::new();
    let hub = rig.hub();
    let mut pc = join(&hub, "pc").await;
    let mut web = join(&hub, "web").await;
    let mut tv = join(&hub, "tv").await;
    report(&hub, "tv", receiver());

    report(&hub, "pc", pressed(&["a"], 0));
    let pc_reported_at = rig.now();
    report(&hub, "web", playing(&["b"], 0));
    tokio::time::advance(Duration::from_secs(6)).await;

    let moving = {
        let hub = hub.clone();
        tokio::spawn(async move {
            hub.transfer(
                &session("sam", "web"),
                &TransferRequest {
                    from_device_id: Some("web".into()),
                    to_device_id: "tv".into(),
                    play: true,
                },
            )
            .await
        })
    };
    let load = next_named(&mut tv, "command", SOON).await.expect("loadTransfer");
    let cmd_id = id_of(&load);
    assert_eq!(
        hub.ack(&session("sam", "tv"), &ack(&cmd_id, true)),
        AckOutcome::Relayed
    );
    let result = moving.await.expect("joined").expect("transferred");
    assert!(result.ok, "{result:?}");

    let web_pause = next_named(&mut web, "command", SOON)
        .await
        .expect("web transferred");
    assert_eq!(web_pause["action"]["reason"], "transferred");
    let pc_pause = next_named(&mut pc, "command", SOON)
        .await
        .expect("pc receives playing_elsewhere");
    assert_eq!(pc_pause["action"]["reason"], "playing_elsewhere");
    assert_eq!(
        stored(&rig, "pc").expect("pc place saved").position_ms,
        30_000 + (rig.now() - pc_reported_at) as u64,
        "pc's place is interpolated to the transfer moment before pausing"
    );
}
