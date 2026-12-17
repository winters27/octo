//! Connect places on the real `userdata.db`, on real time: what survives a restart, which write
//! wins, the writer's order and drain, pruning, the deletes that come with an account or a
//! device, and the saved play queue's position in own-library mode.

use std::path::Path;
use std::sync::Arc;

use octo_core::common::Clock;

use super::hub::{ConnectHub, ConnectSession, plan_transfer, wall_clock};
use super::place::{PLACE_MAX_AGE_MS, PlaceOp, PlaceStore, SqlitePlaceStore, StoredPlace};
use super::types::{DeviceCapabilities, NowPlayingTrack, QueueTrackSummary, RepeatMode, TrackKind};
use crate::services::user_data::{PlayQueueRecord, UserDataService};

fn track(id: &str) -> NowPlayingTrack {
    NowPlayingTrack {
        track_id: Some(id.to_string()),
        title: format!("Song {id}"),
        artist: "Artist".into(),
        album: "Album".into(),
        cover_art_id: None,
        duration_ms: 240_000,
        kind: TrackKind::Library,
        playable_remotely: true,
        station_id: None,
        station_uuid: None,
        station_name: None,
    }
}

fn place(base: &str, saved_ms: i64, played_ms: i64, position_ms: u64) -> StoredPlace {
    StoredPlace {
        base_device_id: base.into(),
        name: format!("{base} name"),
        platform: "android".into(),
        session: played_ms,
        played_ms,
        saved_ms,
        position_ms,
        current: track("a"),
        queue_track_ids: vec!["a".into(), "b".into(), "c".into()],
        queue_window_offset: 0,
        local_track_offsets: Vec::new(),
        queue_count: 3,
        queue_tracks: Vec::new(),
        queue_index: Some(0),
        shuffle: false,
        repeat: RepeatMode::Off,
        radio_seed_id: None,
        list_serial: None,
    }
}

fn put(user: &str, place: StoredPlace) -> PlaceOp {
    PlaceOp::Put {
        username: user.into(),
        place,
    }
}

fn everything() -> DeviceCapabilities {
    DeviceCapabilities {
        can_receive_playback: true,
        can_control_volume: true,
        can_play_outside: true,
        can_play_radio: true,
        autoplay_restricted: false,
    }
}

async fn service(dir: &Path) -> Arc<UserDataService> {
    let user_data = UserDataService::new(dir, Clock::system());
    user_data.open_store().await.expect("userdata opens");
    user_data
}

fn writer(user_data: &Arc<UserDataService>, follow_play_queue: bool) -> Arc<SqlitePlaceStore> {
    let store = Arc::new(SqlitePlaceStore::new(Arc::clone(user_data), follow_play_queue));
    store.start();
    store
}

async fn bases(store: &SqlitePlaceStore, user: &str) -> Vec<String> {
    let mut bases: Vec<String> = store
        .read(user)
        .await
        .expect("reads")
        .into_iter()
        .map(|p| p.base_device_id)
        .collect();
    bases.sort();
    bases
}

fn session(device: &str) -> ConnectSession {
    ConnectSession {
        username: "sam".into(),
        device_id: device.into(),
        base_device_id: device.into(),
        api_key_id: None,
    }
}

#[tokio::test]
async fn place_survives_restart_with_long_queue() {
    let dir = tempfile::tempdir().expect("a folder");
    let mut long = place("laptop", 10, 10, 61_000);
    long.queue_track_ids = (100..500).map(|i| format!("tr_{i}")).collect();
    long.queue_window_offset = 100;
    long.queue_index = Some(300);
    long.queue_count = 1_000;
    long.current = track("tr_300");
    long.local_track_offsets = vec![0, 250];
    long.queue_tracks = vec![QueueTrackSummary {
        index: 301,
        track_id: Some("tr_301".into()),
        title: "Next".into(),
        artist: "Artist".into(),
        album: "Album".into(),
        cover_art_id: None,
        duration_ms: 200_000,
        kind: TrackKind::Library,
        playable_remotely: true,
    }];
    long.shuffle = true;
    long.repeat = RepeatMode::All;
    long.radio_seed_id = Some("seed".into());
    long.list_serial = Some(77);
    {
        let user_data = service(dir.path()).await;
        let store = writer(&user_data, false);
        store.apply(put("sam", long.clone()));
        store.close().await;
        user_data.close().await;
    }
    let user_data = service(dir.path()).await;
    let store = writer(&user_data, false);
    let rows = store.read("sam").await.expect("reads");
    assert_eq!(rows, vec![long]);
    let plan = plan_transfer(&rows[0].report(), &everything(), 0, 0, true, "Laptop").expect("plans");
    assert_eq!(plan.skipped_local_count, 2);
    assert_eq!(plan.action["queueTrackIds"].as_array().map(Vec::len), Some(398));
    assert_eq!(plan.action["startIndex"], 199);
    assert_eq!(plan.action["queueTrackIds"][199], "tr_300");
    assert_eq!(plan.action["positionMs"], 61_000);
    store.close().await;
    user_data.close().await;
}

#[tokio::test]
async fn older_place_never_overwrites_newer() {
    let dir = tempfile::tempdir().expect("a folder");
    let user_data = service(dir.path()).await;
    let store = writer(&user_data, false);
    store.apply(put("sam", place("pc", 20, 20, 20_000)));
    store.apply(put("sam", place("pc", 10, 10, 10_000)));
    store.apply(PlaceOp::Position {
        username: "sam".into(),
        base_device_id: "pc".into(),
        track_id: Some("a".into()),
        position_ms: 5_000,
        saved_ms: 5,
        played_ms: 5,
    });
    let rows = store.read("sam").await.expect("reads");
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].saved_ms, rows[0].position_ms), (20, 20_000));
    store.apply(PlaceOp::Position {
        username: "sam".into(),
        base_device_id: "pc".into(),
        track_id: Some("a".into()),
        position_ms: 30_000,
        saved_ms: 30,
        played_ms: 30,
    });
    let rows = store.read("sam").await.expect("reads");
    assert_eq!(
        (rows[0].saved_ms, rows[0].played_ms, rows[0].position_ms),
        (30, 30, 30_000)
    );
    store.close().await;
    user_data.close().await;
}

#[tokio::test]
async fn ops_apply_in_hub_order() {
    let dir = tempfile::tempdir().expect("a folder");
    let user_data = service(dir.path()).await;
    let store = writer(&user_data, false);
    store.apply(put("sam", place("laptop", 10, 10, 1_000)));
    store.apply(PlaceOp::Delete {
        username: "sam".into(),
        base_device_id: "laptop".into(),
    });
    store.apply(put("sam", place("phone", 11, 11, 2_000)));
    store.apply(PlaceOp::Position {
        username: "sam".into(),
        base_device_id: "phone".into(),
        track_id: Some("a".into()),
        position_ms: 12_000,
        saved_ms: 12,
        played_ms: 12,
    });
    let rows = store.read("sam").await.expect("reads");
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].base_device_id, "phone");
    assert_eq!(rows[0].position_ms, 12_000);
    store.apply(put("sam", place("laptop", 5, 5, 500)));
    assert_eq!(bases(&store, "sam").await, ["laptop", "phone"]);
    store.close().await;
    user_data.close().await;
}

#[tokio::test]
async fn read_after_delete_never_returns_it() {
    let dir = tempfile::tempdir().expect("a folder");
    let user_data = service(dir.path()).await;
    let store = writer(&user_data, false);
    let hub = ConnectHub::with_places(512, store.clone(), wall_clock());
    let before = chrono::Utc::now().timestamp_millis() - 1_000;
    store.apply(put("sam", place("laptop", before, before, 9_000)));
    let raced = hub.read_places("sam").await;
    hub.revoke_device("sam", "laptop");
    let _phone = hub.open_with(&session("phone"), "Phone", raced).expect("opens");
    let listed = hub.devices("sam");
    let places = listed["places"].as_array().expect("places");
    assert!(
        places.iter().all(|p| p["baseDeviceId"] != "laptop"),
        "a read that raced the delete never brings it back: {places:?}"
    );
    assert!(store.read("sam").await.expect("reads").is_empty());
    hub.close_places().await;
    user_data.close().await;
}

#[tokio::test]
async fn prune_keeps_8_per_person_and_never_touches_another() {
    let dir = tempfile::tempdir().expect("a folder");
    let user_data = service(dir.path()).await;
    let store = writer(&user_data, false);
    for n in 1..=9i64 {
        store.apply(put("sam", place(&format!("d{n}"), n, n, 0)));
    }
    for n in 1..=2i64 {
        store.apply(put("alex", place(&format!("a{n}"), n, n, 0)));
    }
    let sam = bases(&store, "sam").await;
    assert_eq!(sam.len(), 8);
    assert!(!sam.contains(&"d1".to_string()), "the oldest played goes");
    assert_eq!(bases(&store, "alex").await, ["a1", "a2"]);
    let late = PLACE_MAX_AGE_MS + 10_000;
    store.apply(put("sam", place("fresh", late, late, 0)));
    assert_eq!(
        bases(&store, "sam").await,
        ["fresh"],
        "places not played in 30 days go"
    );
    assert_eq!(bases(&store, "alex").await, ["a1", "a2"]);
    store.close().await;
    user_data.close().await;
}

#[tokio::test]
async fn purge_user_deletes_places() {
    let dir = tempfile::tempdir().expect("a folder");
    let user_data = service(dir.path()).await;
    let store = writer(&user_data, false);
    let hub = ConnectHub::with_places(512, store.clone(), wall_clock());
    {
        let hub = hub.clone();
        user_data.set_on_places_purge(Arc::new(move |user| hub.purge_user(user)));
    }
    let before = chrono::Utc::now().timestamp_millis() - 1_000;
    store.apply(put("sam", place("pc", before, before, 0)));
    store.apply(put("alex", place("pc", before, before, 0)));
    let raced = hub.read_places("sam").await;
    user_data.purge_user("Sam").await.expect("purges");
    assert!(store.read("sam").await.expect("reads").is_empty());
    assert_eq!(bases(&store, "alex").await, ["pc"]);
    let _phone = hub.open_with(&session("phone"), "Phone", raced).expect("opens");
    let listed = hub.devices("sam");
    assert_eq!(
        listed["places"].as_array().map(Vec::len),
        Some(0),
        "a read that raced the purge never brings a place back: {listed}"
    );
    hub.close_places().await;
    user_data.close().await;
}

#[tokio::test]
async fn revoke_device_without_a_stream_deletes_its_place() {
    let dir = tempfile::tempdir().expect("a folder");
    let user_data = service(dir.path()).await;
    let store = writer(&user_data, false);
    let hub = ConnectHub::with_places(512, store.clone(), wall_clock());
    store.apply(put("sam", place("laptop", 10, 10, 0)));
    assert_eq!(bases(&store, "sam").await, ["laptop"]);
    hub.revoke_device("Sam", "laptop");
    assert!(store.read("sam").await.expect("reads").is_empty());
    hub.close_places().await;
    user_data.close().await;
}

fn saved_queue(current: &str) -> PlayQueueRecord {
    PlayQueueRecord {
        username: "sam".into(),
        current_id: Some(current.into()),
        current_index: Some(0),
        position_ms: 0,
        changed_by: "Sam's phone".into(),
        changed_utc: "2026-12-16T10:00:00Z".into(),
        song_ids: vec![current.into(), "b".into()],
    }
}

#[tokio::test]
async fn own_library_queue_position_follows_place() {
    let dir = tempfile::tempdir().expect("a folder");
    let user_data = service(dir.path()).await;
    user_data.save_play_queue(saved_queue("a")).await.expect("saves");
    let store = writer(&user_data, true);
    store.apply(put("sam", place("pc", 10, 10, 50_000)));
    store.read("sam").await.expect("reads");
    let queue = user_data
        .get_play_queue("sam")
        .await
        .expect("reads")
        .expect("a queue");
    assert_eq!(queue.position_ms, 50_000);
    assert_eq!(queue.changed_utc, "2026-12-16T10:00:00Z", "the save time stays");
    assert_eq!(queue.changed_by, "Sam's phone");
    store.apply(PlaceOp::Position {
        username: "sam".into(),
        base_device_id: "pc".into(),
        track_id: Some("a".into()),
        position_ms: 70_000,
        saved_ms: 20,
        played_ms: 20,
    });
    let mut other = place("pc", 30, 30, 90_000);
    other.current = track("z");
    store.apply(put("sam", other));
    store.read("sam").await.expect("reads");
    let queue = user_data
        .get_play_queue("sam")
        .await
        .expect("reads")
        .expect("a queue");
    assert_eq!(
        queue.position_ms, 70_000,
        "a place playing another song leaves it"
    );
    store.close().await;
    user_data.close().await;
}

/// Guard: in Navidrome mode the saved play queue is Navidrome's, never touched here.
#[tokio::test]
async fn navidrome_mode_leaves_play_queue_alone() {
    let dir = tempfile::tempdir().expect("a folder");
    let user_data = service(dir.path()).await;
    user_data.save_play_queue(saved_queue("a")).await.expect("saves");
    let store = writer(&user_data, false);
    store.apply(put("sam", place("pc", 10, 10, 50_000)));
    store.read("sam").await.expect("reads");
    let queue = user_data
        .get_play_queue("sam")
        .await
        .expect("reads")
        .expect("a queue");
    assert_eq!(queue.position_ms, 0);
    store.close().await;
    user_data.close().await;
}

#[tokio::test]
async fn writer_drains_before_store_close() {
    let dir = tempfile::tempdir().expect("a folder");
    let user_data = service(dir.path()).await;
    let store = writer(&user_data, false);
    for n in 1..=50i64 {
        store.apply(put("sam", place("pc", n, n, n as u64 * 1_000)));
    }
    store.close().await;
    let rows = user_data.places("sam").await.expect("reads");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].position_ms, 50_000, "every op before close landed");
    store.apply(put("sam", place("pc", 100, 100, 99)));
    assert!(store.read("sam").await.is_err(), "a closed store reads nothing");
    let rows = user_data.places("sam").await.expect("reads");
    assert_eq!(rows[0].position_ms, 50_000, "ops after close are dropped");
    user_data.close().await;
}
