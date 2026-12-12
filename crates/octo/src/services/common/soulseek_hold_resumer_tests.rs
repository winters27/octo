//! The hold resumer's start pass: while keyless, the holds waiting for AcoustID run once each, oldest first.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use chrono::{TimeDelta, Utc};
use octo_core::common::Clock;
use octo_core::fingerprint::heart_gate::{
    AcquisitionOrigin, ExpectedSeconds, HeardReading, HeartGate, WaitingFor,
};
use octo_core::fingerprint::keyless::KeylessClip;
use octo_core::settings::{
    AppSettings, HeartDownloadSource, HeartDownloadStep, SettingsStore, SubsonicSettings,
};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::services::common::test_fakes::{FakeDownloads, FakeLidarr, until};
use crate::services::common::{
    AcquisitionTracker, GateOutcome, GateStart, HeartCoordinatorExtras, HeartGates, HeldAcquisition, Holder,
    TrackAcquisitionQueue,
};

fn youtube_only() -> Arc<SettingsStore> {
    Arc::new(SettingsStore::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            heart_download_sources: vec![HeartDownloadStep {
                source: HeartDownloadSource::YouTube,
                song_enabled: Some(true),
                album_enabled: Some(true),
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    }))
}

fn gate(holder: &Holder, origin: AcquisitionOrigin) -> HeartGate {
    HeartGate {
        user: holder.user.clone(),
        origin,
        r: None,
        heard: holder.heard.clone(),
        heard_seconds: None,
        expected_seconds: ExpectedSeconds::NotComputed,
        legacy_heard_seconds: None,
        reading: HeardReading::NotHeard,
        keyless_clip: KeylessClip::NotAsked,
    }
}

fn holder(user: &str) -> Holder {
    Holder {
        user: user.into(),
        ..Default::default()
    }
}

/// A heart of `user`'s waiting for `waiting` since `age` ago.
fn held(id: &str, waiting: WaitingFor, user: &str, age: TimeDelta) -> HeldAcquisition {
    HeldAcquisition {
        provider: "soulseek".into(),
        external_id: id.into(),
        requested_by: Some(user.into()),
        held_since_utc: Utc::now() - age,
        origin: Some(AcquisitionOrigin::Heart),
        waiting_for: Some(waiting),
        holders: vec![holder(user)],
        line: Some(format!("Waiting for {}", waiting.name())),
        ..Default::default()
    }
}

fn memory_holds() -> Arc<SoulseekHoldStore> {
    Arc::new(SoulseekHoldStore::new(None::<PathBuf>))
}

/// Every gate is ready. Each gate built is sent, by the person it was built for, so a test waits on the
/// build itself.
struct CountingGates {
    built: UnboundedSender<String>,
}

#[async_trait::async_trait]
impl HeartGates for CountingGates {
    async fn build(&self, _: &str, _: &str, holder: &Holder, origin: AcquisitionOrigin) -> GateStart {
        let _ = self.built.send(holder.user.clone());
        GateStart::Ready(gate(holder, origin))
    }
}

/// Lands every request the queue hands out until the token is canceled, each gate on it accepting the
/// file, as the download's check point writes it; a hold then ends.
fn land_everything(queue: &Arc<TrackAcquisitionQueue>) -> CancellationToken {
    let stop = CancellationToken::new();
    let (queue, token) = (queue.clone(), stop.clone());
    tokio::spawn(async move {
        while let Some(request) = queue.dequeue(&token).await {
            for gate in request.gates() {
                request
                    .completion
                    .ledger()
                    .record(&gate.user, gate.origin, GateOutcome::Accepted);
            }
            queue.release(&request);
            request
                .completion
                .try_set_result(format!("/music/{}.flac", request.external_id));
        }
    });
    stop
}

struct Rig {
    hearts: Arc<HeartAcquisitionCoordinator>,
    holds: Arc<SoulseekHoldStore>,
    built: UnboundedReceiver<String>,
    stop: CancellationToken,
}

/// Three holds: the oldest waits for AcoustID being off (anna), the next for a person's proof
/// (ben), the newest for AcoustID (carol).
fn rig() -> Rig {
    let holds = memory_holds();
    holds.hold(held(
        "newest",
        WaitingFor::AcoustId,
        "carol",
        TimeDelta::minutes(1),
    ));
    holds.hold(held(
        "middle",
        WaitingFor::NotYetProven,
        "ben",
        TimeDelta::minutes(2),
    ));
    holds.hold(held(
        "oldest",
        WaitingFor::AcoustIdOff,
        "anna",
        TimeDelta::minutes(3),
    ));
    let (built, receiver) = unbounded_channel();
    let queue = Arc::new(TrackAcquisitionQueue::new());
    let hearts = HeartAcquisitionCoordinator::new(
        youtube_only(),
        queue.clone(),
        Arc::new(FakeDownloads::default()),
        Arc::new(FakeLidarr::default()),
        HeartCoordinatorExtras {
            tracker: Some(Arc::new(AcquisitionTracker::new(None, Clock::system()))),
            holds: Some(holds.clone()),
            gates: Some(Arc::new(CountingGates { built })),
            ..Default::default()
        },
    );
    Rig {
        stop: land_everything(&queue),
        hearts,
        holds,
        built: receiver,
    }
}

/// The next gate built, waited for with a safety timeout only.
async fn next_built(built: &mut UnboundedReceiver<String>) -> String {
    tokio::time::timeout(Duration::from_secs(5), built.recv())
        .await
        .expect("a gate was built in time")
        .expect("the gates are alive")
}

#[tokio::test]
async fn a_keyless_start_runs_each_hold_waiting_for_acoust_id_exactly_once_oldest_first() {
    let mut rig = rig();
    let resumer = Arc::new(
        SoulseekHoldResumer::new(rig.holds.clone(), rig.hearts.clone()).with_keyless_start(Arc::new(|| true)),
    );

    resumer.run(CancellationToken::new()).await.expect("ran");

    let mut order = Vec::new();
    for _ in 0..3 {
        order.push(next_built(&mut rig.built).await);
    }
    assert_eq!(order, ["anna", "ben", "carol"], "one chain, oldest first");
    // Every hold has ended its run: a fourth build would be one of them run twice.
    until(|| rig.holds.snapshot().is_empty()).await;
    assert!(rig.built.try_recv().is_err(), "each hold ran exactly once");
    rig.stop.cancel();
}

/// A keyed start is today's: the holds that wait for AcoustID or for it being off run at once, each on
/// its own task, and the hold a person waits on runs in the chain after the loop. Each runs exactly once.
/// The order between those tasks is the scheduler's, so it is not asserted.
#[tokio::test]
async fn a_keyed_start_runs_the_holds_as_it_always_did() {
    let mut rig = rig();
    let resumer = Arc::new(
        SoulseekHoldResumer::new(rig.holds.clone(), rig.hearts.clone())
            .with_keyless_start(Arc::new(|| false)),
    );

    resumer.run(CancellationToken::new()).await.expect("ran");

    let mut order = Vec::new();
    for _ in 0..3 {
        order.push(next_built(&mut rig.built).await);
    }
    order.sort();
    assert_eq!(order, ["anna", "ben", "carol"], "each of the three ran once");
    until(|| rig.holds.snapshot().is_empty()).await;
    assert!(rig.built.try_recv().is_err(), "each hold ran exactly once");
    rig.stop.cancel();
}
