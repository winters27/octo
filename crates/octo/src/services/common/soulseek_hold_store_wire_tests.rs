//! The holds and saved Lidarr gates a 2026.11.15 build wrote load here and are written back
//! unchanged, and a record Octo made itself reaches an older build only as a holder or a gate that
//! heard nothing.

use chrono::{TimeZone, Utc};
use octo_core::fingerprint::heart_gate::{HeardReading, HeardRecord, HeardSource};

use super::{HeldAcquisition, Holder};
use crate::services::lidarr::SongGate;
use crate::services::v2026_11_15 as old;

/// The listen both files below carry, as the 2026.11.15 build wrote it.
const HEARD: &str = concat!(
    r#"{"HeardAt":"2026-11-15T08:59:00Z","Source":{"Video":{"Id":"vid-1","Size":4000000,"#,
    r#""ContentType":"audio/mp4","Itag":140}},"SampleId":"sample-1"}"#
);

/// A heart held for MusicBrainz, its holder with the video they heard and one busy shim round.
const HOLD: &str = concat!(
    r#"{"Kind":0,"Provider":"soulseek","ExternalId":"teardrop","RequestedBy":"brandon","#,
    r#""HeldSinceUtc":"2026-11-15T09:00:00Z","Origin":"Heart","WaitingFor":"MusicBrainz","#,
    r#""Holders":[{"User":"brandon","Heard":{"HeardAt":"2026-11-15T08:59:00Z","#,
    r#""Source":{"Video":{"Id":"vid-1","Size":4000000,"ContentType":"audio/mp4","Itag":140}},"#,
    r#""SampleId":"sample-1"},"ShimTries":{"BusyRounds":1,"GoneOnce":false}}],"#,
    r#""Key":"Track:soulseek:teardrop:MusicBrainz"}"#
);

/// A saved Lidarr gate of a heart that heard the song, R as the catalog gave it.
const GATE: &str = concat!(
    r#"{"Song":"soulseek:teardrop","Title":"Teardrop","Artist":"Massive Attack","Gate":{"#,
    r#""User":"brandon","Origin":"Heart","R":{"Ids":["rec-1"],"Duplicates":["rec-1"],"#,
    r#""Isrcs":["GBAAA9800001"],"Title":"Teardrop","Artist":"Massive Attack","#,
    r#""ArtistIds":["art-1"],"FromUnclear":false},"Heard":{"HeardAt":"2026-11-15T08:59:00Z","#,
    r#""Source":{"Video":{"Id":"vid-1","Size":4000000,"ContentType":"audio/mp4","Itag":140}},"#,
    r#""SampleId":"sample-1"},"HeardSeconds":330,"Reading":{"RStays":{"Tag":"rec-1"}}}}"#
);

/// A record Octo made itself, streaming the song as a play would.
fn made(video: &str) -> HeardRecord {
    HeardRecord {
        heard_at: Utc.with_ymd_and_hms(2026, 11, 15, 9, 30, 0).unwrap(),
        source: HeardSource::Video {
            id: video.into(),
            size: Some(5_000_000),
            content_type: "audio/webm".into(),
            itag: Some(251),
        },
        sample_id: Some("sample-made".into()),
        seconds: None,
        server_made: true,
    }
}

/// A 2026.11.15 hold and Lidarr gate read in that release's shapes and in this build's, which
/// writes them back byte for byte. A holder's and a gate's record Octo made itself is written
/// under `Imitation` (a gate's reading under `ImitationReading`, beside `Reading: NotHeard`), so
/// the older shapes read a holder and a gate that heard nothing, also after that build writes the
/// gate back; this build reads its own file back whole; and where a listen and Octo's own record
/// are both written, the listen wins.
#[test]
fn old_files_load_and_new_records_hide_from_old_builds() {
    let old_hold: old::HeldAcquisition = serde_json::from_str(HOLD).expect("the 2026.11.15 shapes read it");
    assert_eq!(
        old_hold.holders[0]
            .heard
            .as_ref()
            .and_then(|heard| heard.sample_id.as_deref()),
        Some("sample-1")
    );
    let hold: HeldAcquisition = serde_json::from_str(HOLD).expect("this build reads it");
    let heard = hold.holders[0].heard.as_ref().expect("the holder's listen");
    assert!(!heard.server_made);
    assert_eq!(heard.source.video_id(), Some("vid-1"));
    assert_eq!(octo_core::json::to_string(&hold), HOLD);

    let old_gate: old::SongGate = serde_json::from_str(GATE).expect("the 2026.11.15 shapes read it");
    assert!(old_gate.gate.heard.is_some());
    let gate: SongGate = serde_json::from_str(GATE).expect("this build reads it");
    assert!(gate.gate.heard.as_ref().is_some_and(|heard| !heard.server_made));
    assert_eq!(
        gate.gate.reading,
        HeardReading::RStays {
            tag: Some("rec-1".into())
        }
    );
    assert_eq!(octo_core::json::to_string(&gate), GATE);

    // A holder Octo imitated a play for.
    let mut imitated = hold.clone();
    imitated.holders = vec![Holder {
        user: "brandon".into(),
        heard: Some(made("vid-2")),
        imitation_tries: vec!["vid-0".into()],
        imitation_busy: true,
        imitation_video: Some("vid-3".into()),
        ..Default::default()
    }];
    let text = octo_core::json::to_string(&imitated);
    assert!(!text.contains(r#""Heard""#), "{text}");
    assert!(
        text.contains(r#""Imitation":{"HeardAt":"2026-11-15T09:30:00Z""#),
        "{text}"
    );
    assert!(
        text.contains(r#""ImitationTries":["vid-0"],"ImitationBusy":true,"ImitationVideo":"vid-3""#),
        "{text}"
    );
    let older: old::HeldAcquisition = serde_json::from_str(&text).expect("an older build reads it");
    assert_eq!(older.holders[0].user, "brandon");
    assert_eq!(older.holders[0].heard, None);
    let back: HeldAcquisition = serde_json::from_str(&text).expect("this build reads it back");
    assert_eq!(back, imitated);
    let both = text.replacen(r#""Imitation":"#, &format!(r#""Heard":{HEARD},"Imitation":"#), 1);
    let both: HeldAcquisition = serde_json::from_str(&both).expect("reads");
    let kept = both.holders[0].heard.as_ref().expect("a record");
    assert!(!kept.server_made, "the listen wins");
    assert_eq!(kept.source.video_id(), Some("vid-1"));

    // A saved gate whose record Octo made.
    let mut gate_made = gate.clone();
    gate_made.gate.heard = Some(made("vid-2"));
    gate_made.imitation_tries = vec!["vid-0".into()];
    let text = octo_core::json::to_string(&gate_made);
    assert!(!text.contains(r#""Heard""#), "{text}");
    assert!(text.contains(r#""Reading":"NotHeard""#), "{text}");
    assert!(
        text.contains(r#""ImitationReading":{"RStays":{"Tag":"rec-1"}}"#),
        "{text}"
    );
    assert!(text.contains(r#""ImitationTries":["vid-0"]"#), "{text}");
    let older: old::SongGate = serde_json::from_str(&text).expect("an older build reads it");
    assert_eq!(older.gate.heard, None);
    assert_eq!(older.gate.reading, old::HeardReading::NotHeard);
    let rewritten = serde_json::to_string(&older).expect("an older build writes it back");
    let after_older: SongGate = serde_json::from_str(&rewritten).expect("this build reads that");
    assert_eq!(after_older.gate.heard, None);
    assert_eq!(after_older.gate.reading, HeardReading::NotHeard);
    let back: SongGate = serde_json::from_str(&text).expect("this build reads it back");
    assert_eq!(back, gate_made);
    let both = text.replacen(
        r#""HeardSeconds""#,
        &format!(r#""Heard":{HEARD},"HeardSeconds""#),
        1,
    );
    let both: SongGate = serde_json::from_str(&both).expect("reads");
    let kept = both.gate.heard.as_ref().expect("a record");
    assert!(!kept.server_made, "the listen wins");
    assert_eq!(kept.source.video_id(), Some("vid-1"));
}

/// A holds file the 2026.11.15 build wrote loads here whole, and the file this build writes back
/// reads whole in that build's shapes. A file that also holds a record neither build can read (a
/// wait from a newer build): this build keeps that record and writes it back as it was, beside
/// the ones it reads, also after a restart; the 2026.11.15 build's reading of such a file answers
/// an error (its store then starts without it), never a crash, and reads each record this build
/// wrote.
#[test]
fn old_and_new_builds_read_each_others_holds_file() {
    const NEWER: &str = concat!(
        r#"{"Kind":0,"Provider":"soulseek","ExternalId":"later","RequestedBy":"anna","#,
        r#""HeldSinceUtc":"2026-11-30T09:00:00Z","WaitingFor":"SomethingLater","#,
        r#""Key":"Track:soulseek:later:SomethingLater"}"#
    );
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("soulseek-holds.json");
    let read_old = |text: &str| {
        std::panic::catch_unwind(|| serde_json::from_str::<Option<Vec<old::HeldAcquisition>>>(text))
            .expect("the 2026.11.15 shapes never crash on a holds file")
    };

    // The 2026.11.15 build's file, and this build's write of it.
    std::fs::write(&path, format!("[{HOLD}]")).expect("writes");
    let store = super::SoulseekHoldStore::new(Some(&path));
    assert_eq!(store.snapshot().len(), 1);
    store.update("Track:soulseek:teardrop:MusicBrainz", |held| {
        held.line = Some("Waiting for MusicBrainz".into());
    });
    let text = std::fs::read_to_string(&path).expect("reads");
    let older = read_old(&text)
        .expect("the 2026.11.15 build reads it")
        .unwrap_or_default();
    assert_eq!(older.len(), 1);
    assert_eq!(older[0].line.as_deref(), Some("Waiting for MusicBrainz"));

    // A newer build's record beside it.
    std::fs::write(&path, format!("[{HOLD},{NEWER}]")).expect("writes");
    let store = super::SoulseekHoldStore::new(Some(&path));
    assert!(store.unreadable().is_none());
    assert_eq!(store.snapshot().len(), 1);
    store.update("Track:soulseek:teardrop:MusicBrainz", |held| {
        held.line = Some("Waiting for MusicBrainz".into());
    });
    let text = std::fs::read_to_string(&path).expect("reads");
    assert!(text.ends_with(&format!(",{NEWER}]")), "{text}");
    assert!(
        read_old(&text).is_err(),
        "the 2026.11.15 build cannot read the newer record"
    );
    let records: Vec<Box<serde_json::value::RawValue>> = serde_json::from_str(&text).expect("a list");
    assert_eq!(records.len(), 2);
    let ours: old::HeldAcquisition =
        serde_json::from_str(records[0].get()).expect("the 2026.11.15 shapes read this build's record");
    assert_eq!(ours.external_id, "teardrop");

    let reopened = super::SoulseekHoldStore::new(Some(&path));
    assert_eq!(reopened.snapshot().len(), 1);
    reopened.release("Track:soulseek:teardrop:MusicBrainz");
    assert_eq!(
        std::fs::read_to_string(&path).expect("reads"),
        format!("[{NEWER}]")
    );
}

/// A holder's video for the shim's rounds and the stamp of the round last counted against it are
/// written only when set and read back whole; an older build ignores them.
#[test]
fn a_holders_shim_video_and_count_stamp_round_trip() {
    let mut hold: HeldAcquisition = serde_json::from_str(HOLD).expect("this build reads it");
    hold.holders[0].shim_video = Some("vid-9".into());
    hold.holders[0].shim_tries.last_counted_at = Some(1_700_000_000);
    let text = octo_core::json::to_string(&hold);
    assert!(text.contains(r#""ShimVideo":"vid-9""#), "{text}");
    assert!(
        text.contains(r#""ShimTries":{"BusyRounds":1,"GoneOnce":false,"LastCountedAt":1700000000}"#),
        "{text}"
    );
    let older: old::HeldAcquisition = serde_json::from_str(&text).expect("an older build reads it");
    assert_eq!(older.holders[0].user, "brandon");
    let back: HeldAcquisition = serde_json::from_str(&text).expect("this build reads it back");
    assert_eq!(back, hold);

    let plain: HeldAcquisition = serde_json::from_str(HOLD).expect("reads");
    let text = octo_core::json::to_string(&plain);
    assert!(
        !text.contains("ShimVideo") && !text.contains("LastCountedAt"),
        "{text}"
    );
}
