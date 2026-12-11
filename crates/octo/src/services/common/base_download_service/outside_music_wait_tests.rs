//! The saving path's wait: while this server does not save songs found online, a download waits
//! before it takes the download lock and a walk waits before it looks for the album; both carry
//! on as before once saves are back, a prefetch never waits, and a stop ends the wait with the
//! canceled error and no file.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use octo_core::settings::OutsideMusic;
use tokio_util::sync::CancellationToken;

use super::family_tests::{family_of_one_album, in_music, walk_shared};
use super::*;
use crate::services::common::test_fakes::until;
use crate::services::outside_music::{counted, set_outside_music};

#[tokio::test]
async fn a_download_waits_without_the_lock_while_saves_are_off_and_lands_once_they_return() {
    let family = Arc::new(family_of_one_album(false));
    family.lands("mp3", false);
    set_outside_music(family.service.settings(), OutsideMusic::StreamOnly);
    let running = Arc::clone(&family);
    let got = tokio::spawn(async move { running.get("1", AcquisitionPlace::default()).await });

    until(|| counted::waited() == 1).await;
    assert_eq!(family.backend.transfers(), 0);
    assert_eq!(
        family.service.download_lock.available_permits(),
        1,
        "no lock is held while it waits"
    );
    assert!(!in_music(&family, "mp3"));

    set_outside_music(family.service.settings(), OutsideMusic::StreamAndSave);
    let path = got.await.expect("no panic").expect("landed");
    assert!(Path::new(&path).is_file());
    assert_eq!(family.backend.transfers(), 1);
}

#[tokio::test]
async fn a_prefetch_never_waits_for_saves() {
    let family = family_of_one_album(false);
    family.lands("mp3", false);
    set_outside_music(family.service.settings(), OutsideMusic::StreamOnly);
    let ahead = family.world.dir.path().join("ahead");
    std::fs::create_dir_all(&ahead).expect("made");
    let options = DownloadOptions {
        prefetch: true,
        ahead_folder: Some(ahead),
        ..Default::default()
    };

    let _ = tokio::time::timeout(
        Duration::from_secs(10),
        family
            .service
            .download_song_internal("test", "1", options, &CancellationToken::new()),
    )
    .await
    .expect("a prefetch never waits");
    assert_eq!(counted::waited(), 0);
}

#[tokio::test]
async fn a_stop_ends_the_wait_with_the_canceled_error_and_no_file() {
    let family = Arc::new(family_of_one_album(false));
    family.lands("mp3", false);
    set_outside_music(family.service.settings(), OutsideMusic::StreamOnly);

    let stop = CancellationToken::new();
    let (service, token) = (Arc::clone(&family.service), stop.clone());
    let waiting = tokio::spawn(async move {
        service
            .download_song_internal("test", "1", DownloadOptions::default(), &token)
            .await
    });
    until(|| counted::waited() == 1).await;
    stop.cancel();
    let error = waiting.await.expect("no panic").expect_err("canceled");
    assert!(error.downcast_ref::<OperationCanceled>().is_some(), "{error:#}");

    let walk_stop = CancellationToken::new();
    let service = Arc::clone(&family.service);
    let options = DownloadOptions {
        wait_stop: Some(walk_stop.clone()),
        ..Default::default()
    };
    let waiting = tokio::spawn(async move {
        service
            .download_song_internal("test", "1", options, &CancellationToken::new())
            .await
    });
    until(|| counted::waited() == 2).await;
    walk_stop.cancel();
    let error = waiting.await.expect("no panic").expect_err("canceled");
    assert!(error.downcast_ref::<OperationCanceled>().is_some(), "{error:#}");

    assert_eq!(family.backend.transfers(), 0);
    assert!(!in_music(&family, "mp3"));
}

#[tokio::test]
async fn a_walk_waits_before_it_looks_for_the_album_and_a_stopped_walk_ends_at_once() {
    let family = Arc::new(family_of_one_album(false));
    family.lands("mp3", false);
    set_outside_music(family.service.settings(), OutsideMusic::StreamOnly);

    let stop = CancellationToken::new();
    let (service, token) = (Arc::clone(&family.service), stop.clone());
    let walk = tokio::spawn(async move { walk_shared(&service, &token).await });
    until(|| counted::waited() == 1).await;
    assert_eq!(family.backend.transfers(), 0);
    stop.cancel();
    assert!(
        !walk.await.expect("no panic"),
        "a stopped walk ends with nothing walked"
    );

    let (service, token) = (Arc::clone(&family.service), CancellationToken::new());
    let walk = tokio::spawn(async move { walk_shared(&service, &token).await });
    until(|| counted::waited() == 2).await;
    assert_eq!(family.backend.transfers(), 0);
    set_outside_music(family.service.settings(), OutsideMusic::StreamAndSave);
    assert!(walk.await.expect("no panic"));
    assert!(in_music(&family, "mp3"));
}
