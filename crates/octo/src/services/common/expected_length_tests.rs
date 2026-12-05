use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use octo_core::metadata::deezer_metadata_service::{CatalogTrackAnswer, CatalogTrackFacts, TrackMeta};
use octo_core::soulseek::catalog_length::CatalogSource;
use octo_core::soulseek::{RoutingKind, SoulseekRouting};
use parking_lot::Mutex;

use super::*;

#[derive(Default)]
struct Catalog {
    isrc: Mutex<Option<CatalogTrackAnswer>>,
    track: Mutex<Vec<TrackAnswer>>,
    asked: AtomicUsize,
    bulk: AtomicUsize,
}

#[async_trait]
impl LengthCatalog for Catalog {
    async fn isrc_track(&self, _isrc: &str, bulk: bool) -> CatalogTrackAnswer {
        self.asked.fetch_add(1, Ordering::SeqCst);
        if bulk {
            self.bulk.fetch_add(1, Ordering::SeqCst);
        }
        self.isrc.lock().clone().unwrap_or_default()
    }

    async fn track(&self, _artist: &str, _title: &str, bulk: bool) -> TrackAnswer {
        self.asked.fetch_add(1, Ordering::SeqCst);
        if bulk {
            self.bulk.fetch_add(1, Ordering::SeqCst);
        }
        let mut answers = self.track.lock();
        if answers.is_empty() {
            TrackAnswer::Missing
        } else {
            answers.remove(0)
        }
    }
}

fn routing() -> SoulseekRouting {
    SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some("Mr. Oizo".into()),
        title: Some("Positif".into()),
        album: Some("Analog Worms Attack".into()),
        isrc: Some("FR0000000001".into()),
        // The mint length a radio named video gave: never the expectation.
        duration: Some(465),
        ..Default::default()
    }
}

fn found(title: &str, seconds: i32, album: &str) -> TrackAnswer {
    TrackAnswer::Found(TrackMeta {
        title: Some(title.into()),
        duration: Some(seconds),
        album_title: Some(album.into()),
        ..Default::default()
    })
}

fn ctx<'a>(routing: &'a SoulseekRouting, catalog: &'a Catalog, gated: bool) -> ExpectedContext<'a> {
    ExpectedContext {
        routing,
        isrc: Some("FR0000000001"),
        heard_catalog: None,
        catalog: Some(catalog),
        gated,
        bulk_first: false,
    }
}

#[tokio::test]
async fn the_catalogs_own_length_comes_first_and_asks_nothing() {
    let catalog = Catalog::default();
    let r = SoulseekRouting {
        catalog_seconds: Some(526),
        catalog_seconds_from: Some(CatalogSource::Deezer),
        ..routing()
    };
    assert_eq!(
        expected_seconds(&ctx(&r, &catalog, true)).await,
        ExpectedOutcome::Value(526)
    );
    assert_eq!(catalog.asked.load(Ordering::SeqCst), 0);
    assert_eq!(stored_expected(&r), Some(526));
}

#[tokio::test]
async fn rs_track_then_the_isrc_then_last_fm_then_a_guarded_lookup() {
    let catalog = Catalog::default();
    let r = routing();
    // R's catalog track.
    let with_r = ExpectedContext {
        heard_catalog: Some(524),
        ..ctx(&r, &catalog, true)
    };
    assert_eq!(expected_seconds(&with_r).await, ExpectedOutcome::Value(524));
    // The ISRC's track, title guarded.
    *catalog.isrc.lock() = Some(CatalogTrackAnswer::found(vec![
        CatalogTrackFacts {
            title: "Positif (Live)".into(),
            duration: Some(600),
            ..Default::default()
        },
        CatalogTrackFacts {
            title: "Positif".into(),
            duration: Some(523),
            ..Default::default()
        },
    ]));
    assert_eq!(
        expected_seconds(&ctx(&r, &catalog, true)).await,
        ExpectedOutcome::Value(523)
    );
    // Last.fm's catalog length after the ISRC.
    *catalog.isrc.lock() = Some(CatalogTrackAnswer::found(Vec::new()));
    let last_fm = SoulseekRouting {
        catalog_seconds: Some(522),
        catalog_seconds_from: Some(CatalogSource::LastFm),
        ..routing()
    };
    assert_eq!(
        expected_seconds(&ctx(&last_fm, &catalog, true)).await,
        ExpectedOutcome::Value(522)
    );
    // The live lookup: another version or another album's version is refused.
    catalog
        .track
        .lock()
        .push(found("Positif (Remix)", 400, "Analog Worms Attack"));
    assert_eq!(
        expected_seconds(&ctx(&r, &catalog, true)).await,
        ExpectedOutcome::None
    );
    catalog
        .track
        .lock()
        .push(found("Positif", 521, "Analog Worms Attack"));
    assert_eq!(
        expected_seconds(&ctx(&r, &catalog, true)).await,
        ExpectedOutcome::Value(521)
    );
}

#[tokio::test]
async fn a_catalog_that_cannot_answer_holds_a_gated_download_and_an_ungated_one_asks_the_bulk_lane() {
    let catalog = Catalog::default();
    let r = routing();
    *catalog.isrc.lock() = Some(CatalogTrackAnswer::busy());
    assert_eq!(
        expected_seconds(&ctx(&r, &catalog, true)).await,
        ExpectedOutcome::Wait
    );
    // Ungated: the bulk lane's own answer (busy again: none once the lookup misses too).
    assert_eq!(
        expected_seconds(&ctx(&r, &catalog, false)).await,
        ExpectedOutcome::None
    );
    assert!(catalog.bulk.load(Ordering::SeqCst) >= 1);
    *catalog.isrc.lock() = Some(CatalogTrackAnswer::found(Vec::new()));
    catalog.track.lock().push(TrackAnswer::NoAnswer);
    let before = catalog.asked.load(Ordering::SeqCst);
    assert_eq!(
        expected_seconds(&ctx(&r, &catalog, true)).await,
        ExpectedOutcome::Wait
    );
    assert!(
        catalog.asked.load(Ordering::SeqCst) > before,
        "the catalog was asked"
    );
}

#[test]
fn after_r_reads_rs_track_without_asking_again() {
    let r = routing();
    assert_eq!(
        after_r(&r, ExpectedOutcome::None, Some(524)),
        ExpectedOutcome::Value(524)
    );
    assert_eq!(
        after_r(&r, ExpectedOutcome::Value(523), None),
        ExpectedOutcome::Value(523)
    );
    let stored = ExpectedOutcome::Value(523).stored();
    assert_eq!(as_i32(&stored), Some(523));
    assert_eq!(as_i32(&ExpectedOutcome::None.stored()), None);
}

#[tokio::test]
async fn a_gate_saved_by_2026_11_15_gets_its_expectation_before_it_judges() {
    use octo_core::fingerprint::heart_gate::{AcquisitionOrigin, HeardReading, HeartGate};
    let built = HeartGate {
        user: "ann".into(),
        origin: AcquisitionOrigin::Heart,
        r: None,
        heard: None,
        heard_seconds: Some(465),
        expected_seconds: ExpectedSeconds::Some(526),
        legacy_heard_seconds: None,
        keyless_clip: octo_core::fingerprint::keyless::KeylessClip::NotAsked,
        reading: HeardReading::NotHeard,
    };
    let mut json = serde_json::to_value(&built).expect("json");
    let object = json.as_object_mut().expect("an object");
    // As 2026.11.15 wrote it: one length under `HeardSeconds`, no expectation, no heard length.
    object.remove("ExpectedSeconds");
    object.remove("HeardAudioSeconds");
    object.insert("HeardSeconds".into(), serde_json::json!(465));
    let mut gates = vec![serde_json::from_value::<HeartGate>(json).expect("an old gate reads")];
    assert_eq!(gates[0].expected_seconds, ExpectedSeconds::NotComputed);
    let catalog = Catalog::default();
    let r = SoulseekRouting {
        catalog_seconds: Some(526),
        catalog_seconds_from: Some(CatalogSource::Deezer),
        ..routing()
    };
    assert!(
        settle_gates(&mut gates, Some(&r), Some(&catalog), true)
            .await
            .is_some()
    );
    assert_eq!(gates[0].expected_seconds, ExpectedSeconds::Some(526));
    // A catalog that cannot answer holds the download instead of judging with none.
    let mut again = vec![HeartGate {
        expected_seconds: ExpectedSeconds::NotComputed,
        ..gates[0].clone()
    }];
    *catalog.isrc.lock() = Some(CatalogTrackAnswer::busy());
    assert_eq!(
        settle_gates(&mut again, Some(&routing()), Some(&catalog), true).await,
        None
    );
    assert!(
        catalog.asked.load(Ordering::SeqCst) > 0,
        "the routing's ISRC was asked"
    );
    assert_eq!(again[0].expected_seconds, ExpectedSeconds::NotComputed);
    // A family request's gate never holds: it takes the bulk lane's answer.
    let mut request = vec![HeartGate {
        origin: AcquisitionOrigin::Request,
        expected_seconds: ExpectedSeconds::NotComputed,
        ..gates[0].clone()
    }];
    assert_eq!(
        settle_gates(&mut request, Some(&routing()), Some(&catalog), true).await,
        Some(vec![0])
    );
    assert_eq!(request[0].expected_seconds, ExpectedSeconds::None);
    // Nor does any gate of a file already here (`may_wait` false).
    assert!(
        settle_gates(&mut again, Some(&routing()), Some(&catalog), false)
            .await
            .is_some()
    );
    assert_eq!(again[0].expected_seconds, ExpectedSeconds::None);
}

fn gate_of(
    origin: octo_core::fingerprint::heart_gate::AcquisitionOrigin,
    expected: ExpectedSeconds,
) -> HeartGate {
    HeartGate {
        user: "ann".into(),
        origin,
        r: None,
        heard: None,
        heard_seconds: None,
        expected_seconds: expected,
        legacy_heard_seconds: None,
        keyless_clip: octo_core::fingerprint::keyless::KeylessClip::NotAsked,
        reading: octo_core::fingerprint::heart_gate::HeardReading::NotHeard,
    }
}

#[test]
fn who_holds_on_a_catalog_and_who_asks_the_bulk_lane_first() {
    use octo_core::fingerprint::heart_gate::AcquisitionOrigin as O;
    for origin in [O::Heart, O::AlbumHeart, O::SongFinderPick] {
        assert!(waits_for_catalog(origin), "{origin:?}");
    }
    for origin in [O::Play, O::Request, O::Import, O::Replacement] {
        assert!(!waits_for_catalog(origin), "{origin:?}");
    }
    assert!(asks_bulk_first(O::Import) && asks_bulk_first(O::Replacement));
    assert!(!asks_bulk_first(O::Heart) && !asks_bulk_first(O::Request));
}

#[tokio::test]
async fn work_nobody_waits_on_asks_the_bulk_lane_alone() {
    let catalog = Catalog::default();
    let r = routing();
    *catalog.isrc.lock() = Some(CatalogTrackAnswer::busy());
    let bulk = ExpectedContext {
        bulk_first: true,
        ..ctx(&r, &catalog, false)
    };
    assert_eq!(
        expected_seconds(&bulk).await,
        ExpectedOutcome::None,
        "no answer is none, never a wait"
    );
    assert_eq!(
        (
            catalog.asked.load(Ordering::SeqCst),
            catalog.bulk.load(Ordering::SeqCst)
        ),
        (2, 2),
        "the ISRC and the lookup, each once, both on the bulk lane"
    );
}

#[tokio::test]
async fn a_downloads_expectation_is_the_carried_length_then_the_first_gates_then_the_chain() {
    use octo_core::fingerprint::heart_gate::AcquisitionOrigin as O;
    let catalog = Catalog::default();
    let r = SoulseekRouting {
        catalog_seconds: Some(526),
        catalog_seconds_from: Some(CatalogSource::Deezer),
        ..routing()
    };
    let waits = DownloadAsk {
        may_wait: true,
        ..Default::default()
    };
    let heart = vec![gate_of(O::Heart, ExpectedSeconds::Some(524))];
    // A replacement's stated length over its gate's.
    let replacement = DownloadAsk {
        carried: Some(301),
        bulk_first: true,
        ..waits
    };
    assert_eq!(
        expected_for(replacement, &heart, Some(&r), Some(&catalog)).await,
        ExpectedOutcome::Value(301)
    );
    // The first gate's worked-out length over the chain.
    assert_eq!(
        expected_for(waits, &heart, Some(&r), Some(&catalog)).await,
        ExpectedOutcome::Value(524)
    );
    // A keep-anyway gate's worked-out none leaves it to the chain: the catalog's 526.
    let kept = vec![gate_of(O::Heart, ExpectedSeconds::None)];
    assert_eq!(
        expected_for(waits, &kept, Some(&r), Some(&catalog)).await,
        ExpectedOutcome::Value(526)
    );
    // A none worked out just now over this routing stands: the chain is not asked twice.
    let asked = catalog.asked.load(Ordering::SeqCst);
    let just_now = DownloadAsk {
        first_settled: true,
        ..waits
    };
    assert_eq!(
        expected_for(just_now, &kept, Some(&routing()), Some(&catalog)).await,
        ExpectedOutcome::None
    );
    assert_eq!(catalog.asked.load(Ordering::SeqCst), asked);
    // An id the registry does not hold: none.
    assert_eq!(
        expected_for(waits, &[], None, Some(&catalog)).await,
        ExpectedOutcome::None
    );
}

#[tokio::test]
async fn a_busy_catalog_holds_a_heart_and_gives_a_family_request_the_bulk_lanes_answer() {
    use octo_core::fingerprint::heart_gate::AcquisitionOrigin as O;
    let catalog = Catalog::default();
    *catalog.isrc.lock() = Some(CatalogTrackAnswer::busy());
    let r = routing();
    let waits = DownloadAsk {
        may_wait: true,
        ..Default::default()
    };
    let heart = vec![gate_of(O::Heart, ExpectedSeconds::None)];
    assert_eq!(
        expected_for(waits, &heart, Some(&r), Some(&catalog)).await,
        ExpectedOutcome::Wait
    );
    assert!(
        catalog.asked.load(Ordering::SeqCst) > 0,
        "the routing's ISRC was asked"
    );
    let request = vec![gate_of(O::Request, ExpectedSeconds::None)];
    assert_eq!(
        expected_for(waits, &request, Some(&r), Some(&catalog)).await,
        ExpectedOutcome::None
    );
    assert!(
        catalog.bulk.load(Ordering::SeqCst) >= 1,
        "the request asked the bulk lane"
    );
    // A keep never waits: the same heart's gate, with the download not allowed to wait.
    assert_eq!(
        expected_for(DownloadAsk::default(), &heart, Some(&r), Some(&catalog)).await,
        ExpectedOutcome::None
    );
}

#[tokio::test]
async fn a_gate_that_joins_with_no_expectation_is_settled_when_its_file_is_judged() {
    use octo_core::fingerprint::heart_gate::AcquisitionOrigin as O;
    let catalog = Catalog::default();
    let r = SoulseekRouting {
        catalog_seconds: Some(526),
        catalog_seconds_from: Some(CatalogSource::Deezer),
        ..routing()
    };
    // A heart's gate: judged now, it never waits, even for a catalog that cannot answer.
    let mut gates = vec![gate_of(O::AlbumHeart, ExpectedSeconds::NotComputed)];
    assert!(
        settle_gates(&mut gates, Some(&r), Some(&catalog), false)
            .await
            .is_some()
    );
    assert_eq!(gates[0].expected_seconds, ExpectedSeconds::Some(526));
    *catalog.isrc.lock() = Some(CatalogTrackAnswer::busy());
    let mut busy = vec![gate_of(O::AlbumHeart, ExpectedSeconds::NotComputed)];
    assert!(
        settle_gates(&mut busy, Some(&routing()), Some(&catalog), false)
            .await
            .is_some()
    );
    assert!(
        catalog.asked.load(Ordering::SeqCst) > 0,
        "the routing's ISRC was asked"
    );
    assert_eq!(busy[0].expected_seconds, ExpectedSeconds::None);
}
