//! The download records (each download in progress, and each finished one for a while after)
//! and the album listings held while an album's songs are fetched one by one.

use std::sync::Arc;
use std::time::Duration;

use octo_core::models::domain::{Album, Song};
use octo_core::models::download::{DownloadInfo, DownloadStatus};
use octo_core::settings::AppSettings;
use tokio::time::Instant;

use super::test_support::build;
use super::{BaseDownloadService, DownloadRecords, DownloadServices};
use crate::services::common::SharedWanted;

/// How long a finished record is kept by default, written out.
const TEN_MINUTES: Duration = Duration::from_secs(10 * 60);

fn started(id: &str) -> DownloadInfo {
    DownloadInfo {
        song_id: id.to_string(),
        status: DownloadStatus::InProgress,
        ..Default::default()
    }
}

/// Starts and finishes a record of `id` at `when`.
fn finished(records: &DownloadRecords, id: &str, when: Instant) {
    records
        .start(id.into(), started(id), SharedWanted::default(), when, TEN_MINUTES)
        .complete(id, when);
}

#[test]
fn a_finished_record_is_kept_ten_minutes_and_goes_with_the_next_start_after() {
    let at = Instant::now();
    let records = DownloadRecords::default();
    finished(&records, "a", at);

    let _b = records.start(
        "b".into(),
        started("b"),
        SharedWanted::default(),
        at + Duration::from_secs(9 * 60),
        TEN_MINUTES,
    );
    assert!(
        matches!(
            records.get("a").map(|info| info.status),
            Some(DownloadStatus::Completed)
        ),
        "read for ten minutes"
    );

    let _c = records.start(
        "c".into(),
        started("c"),
        SharedWanted::default(),
        at + TEN_MINUTES,
        TEN_MINUTES,
    );
    assert!(
        records.get("a").is_none(),
        "gone with the next start after ten minutes"
    );
    assert!(records.get("b").is_some(), "in progress");
    assert!(records.get("c").is_some());
}

#[test]
fn at_most_a_thousand_finished_records_are_kept_and_the_oldest_go_first() {
    let at = Instant::now();
    let records = DownloadRecords::default();
    for i in 0..1_001u64 {
        finished(&records, &format!("s{i}"), at + Duration::from_millis(i));
    }

    let _next = records.start(
        "next".into(),
        started("next"),
        SharedWanted::default(),
        at + Duration::from_secs(2),
        TEN_MINUTES,
    );

    assert!(records.get("s0").is_none(), "the oldest finished record goes");
    assert!(records.get("s1").is_some());
    assert!(records.get("s1000").is_some(), "the newest stays");
    assert_eq!(
        records.len(),
        1_001,
        "a thousand finished and the one in progress"
    );
}

#[test]
fn a_download_in_progress_is_never_let_go() {
    let at = Instant::now();
    let records = DownloadRecords::default();
    let _long = records.start(
        "long".into(),
        started("long"),
        SharedWanted::default(),
        at,
        TEN_MINUTES,
    );
    for i in 0..1_001u64 {
        finished(&records, &format!("s{i}"), at + Duration::from_millis(i));
    }

    let _next = records.start(
        "next".into(),
        started("next"),
        SharedWanted::default(),
        at + Duration::from_secs(11 * 60),
        TEN_MINUTES,
    );

    assert!(
        matches!(
            records.get("long").map(|info| info.status),
            Some(DownloadStatus::InProgress)
        ),
        "a download in progress for eleven minutes stays"
    );
    assert!(
        records.get("s1000").is_none(),
        "every finished record is past its time"
    );
    assert_eq!(records.len(), 2);
}

#[test]
fn a_download_ends_only_its_own_record() {
    let at = Instant::now();
    let records = DownloadRecords::default();
    let first = records.start("a".into(), started("a"), SharedWanted::default(), at, TEN_MINUTES);
    first.complete("first.mp3", at);
    let second = records.start("a".into(), started("a"), SharedWanted::default(), at, TEN_MINUTES);

    first.fail("late".into(), at);
    assert!(
        matches!(
            records.get("a").map(|info| info.status),
            Some(DownloadStatus::InProgress)
        ),
        "the first one's late error leaves the second one's record"
    );

    drop(second);
    let ended = records.get("a").expect("kept");
    assert_eq!(ended.status, DownloadStatus::Failed, "dropped, it ended");
    assert_eq!(ended.error_message.as_deref(), Some(super::DOWNLOAD_STOPPED));
}

#[test]
fn finished_records_are_kept_ten_minutes_by_default() {
    assert_eq!(BaseDownloadService::FINISHED_FOR, TEN_MINUTES);
}

fn listed_album() -> Album {
    Album {
        id: "alb".into(),
        title: "Album".into(),
        artist: "Artist".into(),
        songs: vec![Song {
            title: "One".into(),
            artist: "Artist".into(),
            external_provider: Some("test".into()),
            external_id: Some("t1".into()),
            ..Default::default()
        }],
        ..Default::default()
    }
}

#[tokio::test]
async fn two_holds_of_one_album_end_by_their_own_number() {
    let root = tempfile::tempdir().expect("the music folder");
    let harness = build(
        root.path(),
        AppSettings::default(),
        None,
        None,
        DownloadServices::default(),
    );
    let service = &harness.service;
    let album = listed_album();
    let first = service.hold_album(&album);
    let second = service.hold_album(&album);
    assert_ne!(first, second);
    let second_context = service.held_album("t1").expect("held");

    service.finish_held_album(&album, first).await;

    let still = service.held_album("t1").expect("the second hold stays");
    assert!(
        Arc::ptr_eq(&still, &second_context),
        "the first hold's end takes only its own listing"
    );
    service.let_go_held_album(second);
    assert!(
        service.held_album("t1").is_none(),
        "let go, the next download of a listed song is its own again"
    );
}
