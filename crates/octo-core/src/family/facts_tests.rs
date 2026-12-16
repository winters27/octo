//! Stored facts on disk (PLAN §4.14f F3, F4): the English field an older Octo reads, the code
//! beside it, legacy and unknown codes read as English text, and every failure kind read back.

use chrono::{TimeZone, Utc};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::family::abilities::RequestQuality;
use crate::family::failure::{FailureFacts, FailureKind, GateTarget};
use crate::family::request::{FamilyRequest, RequestKind, RequestState, TitleFacts};
use crate::i18n::{Lang, brands, latin_left};

use super::*;

fn request(failure: Option<FailureFacts>) -> FamilyRequest {
    FamilyRequest {
        id: "r1".into(),
        username: "alex".into(),
        kind: RequestKind::Song,
        target: "ext-deezer-song-1".into(),
        title: "Song".into(),
        artist: "Artist".into(),
        album: String::new(),
        cover_art: String::new(),
        quality: RequestQuality::Flac,
        state: RequestState::Failed,
        created: Utc.with_ymd_and_hms(2026, 12, 16, 9, 0, 0).unwrap(),
        decided_by: None,
        decided: None,
        note: String::new(),
        library_song_id: None,
        failure,
        outcome: None,
        fix: None,
        title_facts: None,
    }
}

/// The request as an Octo before kinds kept it.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct OlderRequest {
    id: String,
    #[serde(default)]
    failure: Option<String>,
}

#[test]
fn a_kind_writes_its_english_for_older_octos_and_its_code_beside_it() {
    let stored = serde_json::to_value(request(Some(
        FailureKind::GateClosed {
            target: GateTarget::Pool,
        }
        .into(),
    )))
    .expect("serializes");
    assert_eq!(
        stored["Failure"],
        "The family library folder is not available right now."
    );
    assert_eq!(stored["FailureKind"], "gate_closed");
    assert_eq!(stored["FailureArgs"], json!({ "target": "pool" }));
    let older: OlderRequest = serde_json::from_value(stored.clone()).expect("an older Octo reads it");
    assert_eq!(older.id, "r1");
    assert_eq!(
        older.failure.as_deref(),
        Some("The family library folder is not available right now.")
    );
    let back: FamilyRequest = serde_json::from_value(stored).expect("reads back");
    assert_eq!(
        back.failure,
        Some(FailureFacts::Kind(FailureKind::GateClosed {
            target: GateTarget::Pool
        }))
    );
}

#[test]
fn a_request_with_no_failure_writes_none_of_the_fields() {
    let stored = serde_json::to_value(request(None)).expect("serializes");
    for field in ["Failure", "FailureKind", "FailureArgs", "TitleFacts"] {
        assert!(stored.get(field).is_none(), "{field} in {stored}");
    }
    let older: OlderRequest = serde_json::from_value(stored.clone()).expect("an older Octo reads it");
    assert_eq!(older.failure, None);
    let back: FamilyRequest = serde_json::from_value(stored).expect("reads back");
    assert_eq!(back.failure, None);
}

#[test]
fn a_failure_from_before_kinds_shows_as_it_was_written() {
    let mut stored = serde_json::to_value(request(None)).expect("serializes");
    stored["Failure"] = json!("Soulseek said no.");
    let back: FamilyRequest = serde_json::from_value(stored).expect("reads");
    assert_eq!(
        back.failure,
        Some(FailureFacts::Legacy("Soulseek said no.".into()))
    );
    assert_eq!(back.api_json("Alex", Lang::Ru)["failure"], "Soulseek said no.");
    let mut empty = serde_json::to_value(request(None)).expect("serializes");
    empty["Failure"] = Value::Null;
    let back: FamilyRequest = serde_json::from_value(empty).expect("reads");
    assert_eq!(back.failure, None);
}

#[test]
fn a_code_from_a_newer_octo_reads_as_its_english_and_survives_a_save() {
    let mut stored = serde_json::to_value(request(None)).expect("serializes");
    stored["Failure"] = json!("A future reason.");
    stored["FailureKind"] = json!("zz_future");
    stored["FailureArgs"] = json!({ "thing": "x" });
    let back: FamilyRequest = serde_json::from_value(stored).expect("reads");
    assert_eq!(
        back.failure,
        Some(FailureFacts::Legacy("A future reason.".into()))
    );
    let saved = serde_json::to_value(&back).expect("saves");
    assert_eq!(saved["Failure"], "A future reason.");
    let again: FamilyRequest = serde_json::from_value(saved).expect("reads again");
    assert_eq!(again, back);
}

#[test]
fn other_keeps_its_english_for_english_readers_and_gives_others_the_kind_sentence() {
    let facts: FailureFacts = FailureKind::Other("Soulseek timed out twice.".into()).into();
    assert_eq!(facts.render(Lang::En), "Soulseek timed out twice.");
    let russian = facts.render(Lang::Ru);
    assert_ne!(russian, "Soulseek timed out twice.");
    assert_eq!(latin_left(&russian, &brands()), None, "{russian}");
    let stored = serde_json::to_value(request(Some(facts.clone()))).expect("serializes");
    assert_eq!(stored["Failure"], "Soulseek timed out twice.");
    let back: FamilyRequest = serde_json::from_value(stored).expect("reads back");
    assert_eq!(back.failure, Some(facts));
}

#[test]
fn every_failure_kind_reads_back_from_its_code_and_has_russian_words() {
    let kinds = [
        FailureKind::NotMember,
        FailureKind::NotInPool,
        FailureKind::GateClosed {
            target: GateTarget::Music,
        },
        FailureKind::GateClosed {
            target: GateTarget::Pool,
        },
        FailureKind::GateCancelled,
        FailureKind::PoolIo,
        FailureKind::NoRealFlac,
        FailureKind::NotFound,
        FailureKind::AlbumNotFound,
        FailureKind::AlbumNoneFound,
        FailureKind::RateLimited,
        FailureKind::Blocked,
        FailureKind::Timeout,
        FailureKind::PlaylistEntryGone,
        FailureKind::FixNoSong,
        FailureKind::FixNoSpec,
        FailureKind::FixFailed("The tags could not be written.".into()),
        FailureKind::ImportFailed("That list is gone.".into()),
        FailureKind::ImportsOff,
        FailureKind::UpgradeNotAsked,
        FailureKind::UpgradeFailed("No better copy was found.".into()),
        FailureKind::UpgradeTimeout,
        FailureKind::NotShown,
        FailureKind::MornyeCheck("Mornye could not pass its check.".into()),
        FailureKind::Other("Something else.".into()),
    ];
    for kind in kinds {
        let facts: FailureFacts = kind.clone().into();
        let stored = serde_json::to_value(request(Some(facts.clone()))).expect("serializes");
        let back: FamilyRequest = serde_json::from_value(stored).expect("reads back");
        assert_eq!(back.failure, Some(facts.clone()), "{}", kind.code());
        assert!(!facts.render(Lang::En).trim().is_empty(), "{}", kind.code());
        let russian = facts.render(Lang::Ru);
        assert_eq!(
            latin_left(&russian, &brands()),
            None,
            "{}: {russian}",
            kind.code()
        );
    }
}

#[test]
fn an_ask_for_every_list_adds_its_title_in_words_and_keeps_the_title_as_data() {
    let mut asked = request(None);
    asked.kind = RequestKind::Import;
    asked.title = "12 songs from 3 lists".into();
    asked.title_facts = Some(TitleFacts { songs: 12, lists: 3 });
    let stored = serde_json::to_value(&asked).expect("serializes");
    assert_eq!(stored["TitleFacts"], json!({ "Songs": 12, "Lists": 3 }));
    let back: FamilyRequest = serde_json::from_value(stored).expect("reads back");
    assert_eq!(back, asked);
    let english = asked.api_json("Alex", Lang::En);
    assert_eq!(english["title"], "12 songs from 3 lists");
    assert_eq!(english["titleWords"], "12 songs, lists: 3");
    let russian = asked.api_json("Alex", Lang::Ru);
    assert_eq!(russian["title"], "12 songs from 3 lists");
    assert_eq!(russian["titleWords"], "12 треков, плейлистов: 3");
    assert!(
        request(None)
            .api_json("Alex", Lang::Ru)
            .get("titleWords")
            .is_none()
    );
}
