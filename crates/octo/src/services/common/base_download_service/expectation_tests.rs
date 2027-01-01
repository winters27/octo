//! A download's one expectation is worked out before the download lock: a catalog that cannot
//! answer holds a heart's download on Deezer before anything is fetched, gives a family request
//! the bulk lane's answer, and never holds a keep. A gate that joins later is settled when its
//! file is judged, and a gate worked out before keeps its value when it joins again unsettled.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use octo_core::fingerprint::heart_gate::{
    AcquisitionOrigin, ExpectedSeconds, HeardReading, HeartGate, WaitingFor,
};
use octo_core::models::domain::Song;
use octo_core::settings::AppSettings;
use octo_core::soulseek::catalog_length::CatalogSource;
use octo_core::soulseek::{RoutingKind, SoulseekRouting};
use tokio_util::sync::CancellationToken;

use super::test_support::{build, catalog};
use super::*;
use crate::services::common::SharedGates;
use crate::services::common::expected_length::LengthCatalog;
use crate::services::common::test_fakes::BusyLengths;

fn gate(origin: AcquisitionOrigin) -> HeartGate {
    HeartGate {
        user: "alice".into(),
        origin,
        r: None,
        heard: None,
        heard_seconds: None,
        expected_seconds: ExpectedSeconds::NotComputed,
        legacy_heard_seconds: None,
        keyless_clip: octo_core::fingerprint::keyless::KeylessClip::NotAsked,
        reading: HeardReading::NotHeard,
    }
}

fn positif() -> SoulseekRouting {
    SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some("Mr. Oizo".into()),
        title: Some("Positif".into()),
        isrc: Some("FR0000000001".into()),
        // The mint length a radio named video gave: never the expectation.
        duration: Some(465),
        ..Default::default()
    }
}

async fn download_as(
    service: &BaseDownloadService,
    id: &str,
    place: AcquisitionPlace,
) -> anyhow::Result<String> {
    tokio::time::timeout(
        Duration::from_secs(5),
        super::test_support::run_download_internal(
            service,
            "test",
            id,
            DownloadOptions {
                force_permanent: true,
                place,
                ..Default::default()
            },
            &CancellationToken::new(),
        ),
    )
    .await
    .expect("in time")
}

fn gated_place(origin: AcquisitionOrigin) -> AcquisitionPlace {
    AcquisitionPlace {
        origin: Some(origin),
        gates: vec![gate(origin)],
        ..Default::default()
    }
}

fn held_on_deezer(outcome: &anyhow::Result<String>) -> bool {
    outcome
        .as_ref()
        .err()
        .and_then(|e| e.downcast_ref::<AcquisitionHeld>())
        .is_some_and(|held| held.waiting_for == WaitingFor::Deezer)
}

#[tokio::test]
async fn a_busy_catalog_holds_a_hearts_download_before_anything_is_fetched_and_never_a_requests_or_a_keeps() {
    let registry = Arc::new(crate::services::soulseek::ExternalIdRegistry::in_memory());
    let id = registry.register(positif());
    let song = Song {
        title: "Positif".into(),
        artist: "Mr. Oizo".into(),
        album: "Analog Worms Attack".into(),
        external_provider: Some("test".into()),
        external_id: Some(id.clone()),
        ..Default::default()
    };
    let lengths = Arc::new(BusyLengths::default());
    let root = tempfile::tempdir().expect("the music folder");
    let harness = build(
        root.path(),
        AppSettings::default(),
        None,
        Some(catalog(vec![(id.as_str(), song)])),
        DownloadServices {
            id_registry: Some(registry),
            lengths: Some(lengths.clone() as Arc<dyn LengthCatalog>),
            ..Default::default()
        },
    );

    let heart = download_as(&harness.service, &id, gated_place(AcquisitionOrigin::Heart)).await;
    assert!(held_on_deezer(&heart), "{heart:?}");
    assert_eq!(harness.backend.transfers(), 0, "held before anything was fetched");
    assert!(
        lengths.asked.load(Ordering::SeqCst) > 0,
        "the routing's ISRC was asked"
    );
    assert_eq!(
        lengths.bulk.load(Ordering::SeqCst),
        0,
        "a heart asks the interactive lane"
    );

    let request = download_as(&harness.service, &id, gated_place(AcquisitionOrigin::Request)).await;
    assert!(!held_on_deezer(&request), "{request:?}");
    assert_eq!(
        harness.backend.transfers(),
        1,
        "the request went on to its download"
    );
    assert!(
        lengths.bulk.load(Ordering::SeqCst) >= 1,
        "the request took the bulk lane's answer"
    );

    // A keep lands what its person kept whatever the catalog says: never a wait.
    let staging = root.path().join(".octo-incoming").join("keep");
    harness.backend.land(move |_, track| {
        std::fs::create_dir_all(&staging).expect("staging");
        let path = staging.join(format!("{track}.flac"));
        std::fs::write(&path, crate::services::test_support::flac()).expect("the file");
        path.to_string_lossy().into_owned()
    });
    let keep = download_as(
        &harness.service,
        &id,
        AcquisitionPlace {
            keep_anyway: true,
            keep_for: vec!["alice".into()],
            ..gated_place(AcquisitionOrigin::Heart)
        },
    )
    .await;
    assert!(!held_on_deezer(&keep), "{keep:?}");
    assert_eq!(
        harness.backend.transfers(),
        2,
        "the keep went on to land its file"
    );
}

/// A download with these gates and these joiners (`live`), over `lengths`.
fn download_with(
    gates: Vec<HeartGate>,
    live: Vec<HeartGate>,
    lengths: Arc<dyn LengthCatalog>,
) -> TrackDownload {
    TrackDownload {
        track_id: "positif".into(),
        song: Song::default(),
        suppress_notify: true,
        source_override: None,
        upgrade_search: false,
        replacing_path: None,
        fetched_from: None,
        fetched_video: None,
        pinned_source: false,
        muted: false,
        flac_only: false,
        ahead: false,
        held_files: Vec::new(),
        held_lidarr: Vec::new(),
        held_origins: Vec::new(),
        hold_refusals: 0,
        mornye_refused: false,
        held_progress: Default::default(),
        origin: Some(AcquisitionOrigin::Heart),
        gates,
        live_gates: SharedGates::of(live),
        acquisition_key: String::new(),
        ledger: Default::default(),
        requested_by: Vec::new(),
        deny: None,
        keep_anyway: false,
        keep_for: Vec::new(),
        held_for_others: false,
        artist_free: false,
        import_rule: false,
        names_rerun: false,
        lossless_member: None,
        expected_seconds: ExpectedSeconds::None,
        lengths: Some(lengths),
        judged: None,
        passes: None,
        source_state: None,
        pending_candidate: false,
    }
}

/// A heart that joins the download with no expectation gets the catalog's before its file is
/// judged (`judge_file_labeled` and every other judge read the gates through `refresh_settled`).
#[tokio::test]
async fn a_joiners_gate_is_settled_before_its_file_is_judged() {
    let routing = SoulseekRouting {
        catalog_seconds: Some(526),
        catalog_seconds_from: Some(CatalogSource::Deezer),
        ..positif()
    };
    let joiner = HeartGate {
        user: "bob".into(),
        ..gate(AcquisitionOrigin::Heart)
    };
    let mut download = download_with(Vec::new(), vec![joiner], Arc::new(BusyLengths::default()));
    download.refresh_settled(Some(&routing)).await;
    assert_eq!(download.gates.len(), 1);
    assert_eq!(download.gates[0].expected_seconds, ExpectedSeconds::Some(526));
    let read = download.current_settled(Some(&routing)).await;
    assert_eq!(read[0].expected_seconds, ExpectedSeconds::Some(526));
}

/// A gate worked out before keeps its value when the same person's gate of the same R joins
/// again with none, even while the catalog cannot answer.
#[tokio::test]
async fn a_settled_gate_keeps_its_value_when_it_joins_again_unsettled() {
    let settled = HeartGate {
        expected_seconds: ExpectedSeconds::Some(524),
        ..gate(AcquisitionOrigin::Heart)
    };
    let lengths = Arc::new(BusyLengths::default());
    let mut download = download_with(
        vec![settled],
        vec![gate(AcquisitionOrigin::Heart)],
        lengths.clone(),
    );
    download.refresh_settled(Some(&positif())).await;
    assert_eq!(download.gates.len(), 1);
    assert_eq!(download.gates[0].expected_seconds, ExpectedSeconds::Some(524));
    assert_eq!(
        lengths.asked.load(Ordering::SeqCst),
        0,
        "nothing left to work out"
    );
}

#[test]
fn keyless_merge_a_live_not_asked_gate_keeps_the_known_found_clip() {
    use octo_core::fingerprint::heart_gate::HeardRecording;
    use octo_core::fingerprint::keyless::{ClipFound, KeylessClip, KeylessClipFacts};
    let r = HeardRecording {
        title: "Help!".into(),
        artist: "The Beatles".into(),
        ..Default::default()
    };
    let found = KeylessClip::Found(KeylessClipFacts {
        print: vec![1, 2, 3],
        found: ClipFound::Isrc,
        title: "Help!".into(),
        version_words_match: true,
        versions: Vec::new(),
    });
    let mut gates = vec![HeartGate {
        r: Some(r.clone()),
        keyless_clip: found.clone(),
        ..gate(AcquisitionOrigin::Heart)
    }];
    let live = vec![HeartGate {
        r: Some(r),
        ..gate(AcquisitionOrigin::Heart)
    }];

    merge_gates(&mut gates, live);

    assert_eq!(gates.len(), 1);
    assert_eq!(gates[0].keyless_clip, found);
}

#[test]
fn keyless_merge_another_r_does_not_keep_the_clip() {
    use octo_core::fingerprint::heart_gate::HeardRecording;
    use octo_core::fingerprint::keyless::KeylessClip;
    let a = HeardRecording {
        title: "A".into(),
        ..Default::default()
    };
    let b = HeardRecording {
        title: "B".into(),
        ..Default::default()
    };
    let mut gates = vec![HeartGate {
        r: Some(a),
        keyless_clip: KeylessClip::NoClip,
        ..gate(AcquisitionOrigin::Heart)
    }];
    merge_gates(
        &mut gates,
        vec![HeartGate {
            r: Some(b),
            ..gate(AcquisitionOrigin::Heart)
        }],
    );
    assert!(matches!(gates[0].keyless_clip, KeylessClip::NotAsked));
}
