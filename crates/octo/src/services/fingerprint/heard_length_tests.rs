use chrono::Utc;
use octo_core::fingerprint::heart_gate::{HeardRecord, HeardSource};
use octo_core::soulseek::catalog_length::CatalogSource;
use octo_core::soulseek::stream_facts::SecondsFrom;
use octo_core::soulseek::{RoutingKind, SoulseekRouting, StreamFacts};

use super::*;

fn video(id: &str) -> HeardSource {
    HeardSource::Video {
        id: id.into(),
        size: None,
        content_type: "audio/mp4".into(),
        itag: Some(140),
    }
}

#[tokio::test]
async fn the_heard_radio_edit_is_465_whatever_the_catalog_says() {
    let registry = ExternalIdRegistry::in_memory();
    let id = registry.register(SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some("Mr. Oizo".into()),
        title: Some("Positif".into()),
        duration: Some(526),
        ..Default::default()
    });
    registry.remember_catalog(&id, Some(526), CatalogSource::Deezer);
    registry.set_you_tube_id(&id, "WM8bTdBs-cw");
    registry.remember_stream(
        &id,
        "WM8bTdBs-cw",
        &StreamFacts {
            seconds: Some(465),
            seconds_from: Some(SecondsFrom::Stream),
            seconds_itag: Some("140".into()),
            ..Default::default()
        },
    );
    let ctx = HeardLengthContext {
        registry: &registry,
        facts: None,
        samples: None,
    };
    // From the routing's length of the heard video.
    assert_eq!(
        heard_seconds(&ctx, &id, &video("WM8bTdBs-cw"), None).await,
        Some(465)
    );
    // From the record itself first.
    let record = HeardRecord {
        heard_at: Utc::now(),
        source: video("other"),
        sample_id: None,
        seconds: Some(464),
        server_made: false,
    };
    assert_eq!(
        heard_seconds(&ctx, &id, &record.source, Some(&record)).await,
        Some(464)
    );
    // Never the catalog: a video nothing names has no length here.
    assert_eq!(heard_seconds(&ctx, &id, &video("unknown"), None).await, None);
    // A gate's heard length from its record alone: the record's, else the heard video's.
    assert_eq!(recorded_seconds(Some(&registry), &id, Some(&record)), Some(464));
    let unmeasured = HeardRecord {
        source: video("WM8bTdBs-cw"),
        seconds: None,
        ..record.clone()
    };
    assert_eq!(
        recorded_seconds(Some(&registry), &id, Some(&unmeasured)),
        Some(465)
    );
    assert_eq!(recorded_seconds(None, &id, Some(&unmeasured)), None);
    // The next play runs the video's 465; with no video, the catalog's 526.
    assert_eq!(playing_seconds(&registry, &id), Some(465));
    let bare = registry.register(SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some("Mr. Oizo".into()),
        title: Some("Flat Beat".into()),
        ..Default::default()
    });
    registry.remember_catalog(&bare, Some(230), CatalogSource::Deezer);
    assert_eq!(playing_seconds(&registry, &bare), Some(230));
}

/// A FLAC file of `seconds`: its stream info, and some audio after it (the tag reader reads no
/// length from a FLAC without any).
fn flac_of(path: &std::path::Path, seconds: u64) -> String {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"fLaC");
    bytes.extend_from_slice(&[0x80, 0x00, 0x00, 0x22]);
    bytes.extend_from_slice(&[0x10, 0x00, 0x10, 0x00]);
    bytes.extend_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
    let (sample_rate, channels_minus_one, bits_minus_one): (u64, u64, u64) = (44100, 1, 15);
    let packed =
        (sample_rate << 44) | (channels_minus_one << 41) | (bits_minus_one << 36) | (44100 * seconds);
    bytes.extend_from_slice(&packed.to_be_bytes());
    bytes.extend_from_slice(&[0u8; 16]);
    // At least 8 kbps of audio: the tag reader gives no length to a FLAC whose audio rounds to
    // 0 kbps.
    bytes.extend(std::iter::repeat_n(0u8, (seconds * 1_024) as usize));
    std::fs::write(path, bytes).expect("written");
    path.to_string_lossy().into_owned()
}

/// A song whose video runs 465 s and whose catalog track runs 526 s.
fn served_song(registry: &ExternalIdRegistry) -> String {
    let id = registry.register(SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some("Mr. Oizo".into()),
        title: Some("Positif".into()),
        ..Default::default()
    });
    registry.remember_catalog(&id, Some(526), CatalogSource::Deezer);
    registry.set_you_tube_id(&id, "WM8bTdBs-cw");
    registry.remember_stream(
        &id,
        "WM8bTdBs-cw",
        &StreamFacts {
            seconds: Some(465),
            seconds_from: Some(SecondsFrom::Stream),
            ..Default::default()
        },
    );
    id
}

#[test]
fn a_kept_copy_serves_its_own_length() {
    let registry = ExternalIdRegistry::in_memory();
    let id = served_song(&registry);
    let dir = tempfile::tempdir().expect("a folder");
    let kept = flac_of(&dir.path().join("kept.flac"), 301);
    assert_eq!(served_seconds(&registry, &id, Some(&kept), None), Some(301));
}

#[test]
fn a_copy_fetched_ahead_serves_its_own_length() {
    let registry = ExternalIdRegistry::in_memory();
    let id = served_song(&registry);
    let dir = tempfile::tempdir().expect("a folder");
    let ahead = flac_of(&dir.path().join("ahead.flac"), 464);
    assert_eq!(served_seconds(&registry, &id, Some(&ahead), None), Some(464));
}

#[test]
fn the_lossless_flac_serves_its_own_length() {
    let registry = ExternalIdRegistry::in_memory();
    let id = served_song(&registry);
    let dir = tempfile::tempdir().expect("a folder");
    let lossless = flac_of(&dir.path().join("lossless.flac"), 527);
    assert_eq!(served_seconds(&registry, &id, Some(&lossless), None), Some(527));
}

#[test]
fn the_video_serves_its_own_length_never_the_catalogs() {
    let registry = ExternalIdRegistry::in_memory();
    let id = served_song(&registry);
    // The video the next play starts on.
    assert_eq!(served_seconds(&registry, &id, None, None), Some(465));
}

#[test]
fn the_flac_stand_in_serves_its_videos_length() {
    let registry = ExternalIdRegistry::in_memory();
    let id = served_song(&registry);
    // The stand-in is the bound video's FLAC.
    assert_eq!(
        served_seconds(&registry, &id, None, Some("WM8bTdBs-cw")),
        Some(465)
    );
}

#[test]
fn the_catalogs_length_only_when_the_source_has_none() {
    let registry = ExternalIdRegistry::in_memory();
    let id = registry.register(SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some("Mr. Oizo".into()),
        title: Some("Flat Beat".into()),
        ..Default::default()
    });
    registry.remember_catalog(&id, Some(230), CatalogSource::Deezer);
    // No video yet, and a file that cannot be read.
    assert_eq!(served_seconds(&registry, &id, None, None), Some(230));
    assert_eq!(
        served_seconds(&registry, &id, Some("/nowhere/gone.flac"), None),
        Some(230)
    );
    let id = served_song(&registry);
    assert_eq!(
        served_seconds(&registry, &id, None, Some("unknown-vid")),
        Some(526)
    );
}

#[test]
fn lyrics_bind_to_the_catalog_else_a_song_rows_video_else_nothing() {
    let pinned = SoulseekRouting {
        kind: RoutingKind::Song,
        you_tube_id: Some("v".into()),
        stream_seconds: Some(300),
        ..Default::default()
    };
    assert_eq!(
        lyrics_seconds(&pinned),
        None,
        "a searched video's length is no recording's"
    );
    let row = SoulseekRouting {
        song_row_video: true,
        ..pinned.clone()
    };
    assert_eq!(lyrics_seconds(&row), Some(300));
    let catalog = SoulseekRouting {
        catalog_seconds: Some(290),
        catalog_seconds_from: Some(CatalogSource::Deezer),
        ..row
    };
    assert_eq!(lyrics_seconds(&catalog), Some(290));
}
