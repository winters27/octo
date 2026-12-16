//! The import sentences kept as facts: their round trip on disk, the English older Octos read,
//! a code from a newer Octo, and the Russian every kind reads in.

use super::super::{ImportList, TrickleJob};
use super::*;

fn every_detail() -> Vec<DetailKind> {
    vec![
        DetailKind::Checking,
        DetailKind::ReadingLibrary,
        DetailKind::WaitingForAnswer,
        DetailKind::SearchingByName,
        DetailKind::AlreadyInLibrary,
        DetailKind::Fetched {
            source: Some("Soulseek".to_string()),
        },
        DetailKind::Fetched { source: None },
        DetailKind::NoSource,
        DetailKind::LostTrack,
        DetailKind::CheckingAgain,
        DetailKind::GaveUp,
        DetailKind::Restarted,
        DetailKind::Skipped,
        DetailKind::Held("Your library is full (10.2 of 10 GB)".to_string()),
        DetailKind::WaitingHold("Waiting for Deezer".to_string()),
        DetailKind::Other("Nobody on Soulseek had it.".to_string()),
    ]
}

fn every_partial() -> Vec<PartialKind> {
    let mut partials = vec![
        PartialKind::SpotifyLink {
            read: 1_200,
            shortfall: LinkShortfall::Stopped { total: 1_500 },
            gone: 1,
            unnamed: 2,
        },
        PartialKind::SpotifyLink {
            read: 100,
            shortfall: LinkShortfall::MayHaveMore,
            gone: 0,
            unnamed: 0,
        },
        PartialKind::SpotifyLink {
            read: 15_000,
            shortfall: LinkShortfall::OverLimit { total: 20_000 },
            gone: 5,
            unnamed: 1,
        },
        PartialKind::KeptEarlier {
            shown: 100,
            held: 140,
        },
        PartialKind::YouTube {
            read: 500,
            total: 900,
            capped: true,
            skipped: 3,
        },
        PartialKind::YouTube {
            read: 500,
            total: 500,
            capped: true,
            skipped: 0,
        },
        PartialKind::Other("Read part of it.".to_string()),
    ];
    partials.extend(LinkRefusal::ALL.into_iter().map(PartialKind::LinkRefused));
    partials.push(PartialKind::LinkRefused(LinkRefusal::SpotifyStatus(429)));
    partials
}

fn job_with(detail: Option<DetailFacts>) -> TrickleJob {
    TrickleJob {
        owner: "alice".into(),
        key: "k".into(),
        detail,
        ..Default::default()
    }
}

/// Every kind writes its English, code and values, and reads back as the same kind.
/// Fails without: `import_facts.rs`.
#[test]
fn every_kind_round_trips_through_its_record() {
    for kind in every_detail() {
        let job = job_with(Some(kind.clone().into()));
        let text = serde_json::to_string(&job).expect("json");
        let value: serde_json::Value = serde_json::from_str(&text).expect("json");
        assert_eq!(value["Detail"], kind.english(), "{text}");
        assert_eq!(value["DetailKind"], kind.code(), "{text}");
        let back: TrickleJob = serde_json::from_str(&text).expect("reads");
        assert_eq!(back.detail, Some(DetailFacts::Kind(kind)), "{text}");
    }
    for kind in every_partial() {
        let list = ImportList {
            id: "file-a".into(),
            partial: Some(kind.clone().into()),
            playlist_note: Some(
                NoteKind::NotGiven {
                    admin: None,
                    owner: "alice".into(),
                }
                .into(),
            ),
            ..Default::default()
        };
        let text = serde_json::to_string(&list).expect("json");
        let back: ImportList = serde_json::from_str(&text).expect("reads");
        assert_eq!(back.partial, list.partial, "{text}");
        assert_eq!(back.playlist_note, list.playlist_note, "{text}");
    }
}

/// A record with no words still writes them as null, as Octo always wrote it, and reads back
/// as none.
/// Fails without: `import_facts.rs`.
#[test]
fn no_words_are_written_as_null() {
    let text = serde_json::to_string(&job_with(None)).expect("json");
    let value: serde_json::Value = serde_json::from_str(&text).expect("json");
    assert_eq!(value["Detail"], serde_json::Value::Null, "{text}");
    assert!(value.get("DetailKind").is_none(), "{text}");
    let back: TrickleJob = serde_json::from_str(&text).expect("reads");
    assert_eq!(back.detail, None);
    let list = serde_json::to_value(ImportList::default()).expect("json");
    assert_eq!(list["Partial"], serde_json::Value::Null);
    assert_eq!(list["PlaylistNote"], serde_json::Value::Null);
}

/// A code from a newer Octo reads as its English, and is written back as that English.
/// Fails without: `import_facts.rs`.
#[test]
fn a_code_this_octo_does_not_know_reads_as_its_english_and_survives_a_save() {
    let text = r#"{"Owner":"alice","Key":"k","Detail":"Waiting for a new thing","DetailKind":"zz_future","DetailArgs":{"x":"1"}}"#;
    let job: TrickleJob = serde_json::from_str(text).expect("reads");
    assert_eq!(
        job.detail,
        Some(DetailFacts::Legacy("Waiting for a new thing".to_string()))
    );
    assert_eq!(
        job.detail
            .as_ref()
            .map(|detail| detail.render(Lang::Ru))
            .as_deref(),
        Some("Waiting for a new thing")
    );
    let saved = serde_json::to_value(&job).expect("json");
    assert_eq!(saved["Detail"], "Waiting for a new thing");
    let again: TrickleJob = serde_json::from_value(saved).expect("reads");
    assert_eq!(again.detail, job.detail);

    let list: ImportList =
        serde_json::from_str(r#"{"Id":"file-a","Partial":"Read part of it.","PartialKind":"zz_future"}"#)
            .expect("reads");
    assert_eq!(
        list.partial,
        Some(PartialFacts::Legacy("Read part of it.".to_string()))
    );
    let older: ImportList =
        serde_json::from_str(r#"{"Id":"file-a","PlaylistNote":"Navidrome lists it under admin."}"#)
            .expect("reads");
    assert_eq!(
        older.playlist_note,
        Some(NoteFacts::Legacy("Navidrome lists it under admin.".to_string()))
    );
}

/// Every kind reads in Russian with no Latin outside names, and a kind keeping someone else's
/// English shows it only to an English reader.
/// Fails without: `import_facts.rs`.
#[test]
fn every_kind_reads_in_russian() {
    let mut allowed = octo_core::i18n::brands();
    allowed.push("yt-dlp-shim".to_string());
    for kind in every_detail() {
        let russian = DetailFacts::Kind(kind.clone()).render(Lang::Ru);
        assert_eq!(
            octo_core::i18n::latin_left(&russian, &allowed),
            None,
            "{kind:?}: {russian}"
        );
    }
    for kind in every_partial() {
        let russian = partial_words(&PartialFacts::Kind(kind.clone()), Lang::Ru);
        assert_eq!(
            octo_core::i18n::latin_left(&russian, &allowed),
            None,
            "{kind:?}: {russian}"
        );
    }
    for note in [
        NoteKind::NotGiven {
            admin: Some("Admin".to_string()),
            owner: "alice".to_string(),
        },
        NoteKind::NotGiven {
            admin: None,
            owner: "alice".to_string(),
        },
        NoteKind::Other("Kept by admin.".to_string()),
    ] {
        let russian = NoteFacts::Kind(note.clone()).render(Lang::Ru);
        let names: Vec<String> = allowed
            .iter()
            .cloned()
            .chain(["Admin".to_string(), "alice".to_string()])
            .collect();
        assert_eq!(
            octo_core::i18n::latin_left(&russian, &names),
            None,
            "{note:?}: {russian}"
        );
    }
    let held = DetailKind::Held("Your library is full (10.2 of 10 GB)".to_string());
    assert_eq!(
        DetailFacts::Kind(held.clone()).render(Lang::En),
        "Your library is full (10.2 of 10 GB)"
    );
    assert_ne!(
        DetailFacts::Kind(held).render(Lang::Ru),
        "Your library is full (10.2 of 10 GB)"
    );
}

/// The English of every kind is the sentence Octo wrote before kinds.
/// Fails without: `import_facts.rs`.
#[test]
fn the_english_is_what_octo_wrote_before() {
    let english: Vec<(DetailKind, &str)> = vec![
        (DetailKind::Checking, "Checking against the music database"),
        (DetailKind::ReadingLibrary, "Waiting to read your library"),
        (DetailKind::WaitingForAnswer, "Waiting for MusicBrainz to answer"),
        (DetailKind::SearchingByName, "Searching by track name"),
        (DetailKind::AlreadyInLibrary, "Already in your library"),
        (
            DetailKind::Fetched {
                source: Some("Soulseek".to_string()),
            },
            "Fetched from Soulseek",
        ),
        (DetailKind::Fetched { source: None }, "Fetched"),
        (DetailKind::NoSource, "No download source could get this song."),
        (
            DetailKind::LostTrack,
            "Octo lost track of this download three times.",
        ),
        (DetailKind::CheckingAgain, "Checking again"),
        (DetailKind::GaveUp, "Still not in the library after 12 hours."),
        (
            DetailKind::Restarted,
            "Octo restarted while this was running; it goes again.",
        ),
        (DetailKind::Skipped, "Skipped"),
    ];
    for (kind, said) in english {
        assert_eq!(kind.english(), said, "{kind:?}");
    }
    assert_eq!(
        NoteKind::NotGiven {
            admin: None,
            owner: "alice".to_string()
        }
        .english(),
        "Navidrome lists it under Octo's admin account: it could not be given to alice."
    );
    assert_eq!(
        PartialKind::SpotifyLink {
            read: 80,
            shortfall: LinkShortfall::Stopped { total: 120 },
            gone: 1,
            unnamed: 2,
        }
        .english(),
        "Octo read 80 of 120 songs before Spotify stopped answering. Use Read again later for the rest, or export the list with TuneMyMusic and import the file. 1 song has no details on Spotify any more, so it was left out. 2 files from the list maker's own computer name no artist, so they were left out."
    );
    assert_eq!(
        PartialKind::YouTube {
            read: 500,
            total: 900,
            capped: true,
            skipped: 1,
        }
        .english(),
        "Read the first 500 of 900 songs before reaching the limit. 1 unavailable video could not be read."
    );
    assert_eq!(
        LinkRefusal::SpotifyNoPublicAlbum.to_string(),
        "Spotify has no public album at that link. A private playlist comes in as a file: export it with TuneMyMusic."
    );
}

/// Every refusal is known again by its words, and only the ones that say a link went away or
/// cannot be read here are kept on a list.
/// Fails without: `import_facts.rs`.
#[test]
fn every_refusal_is_known_by_its_words() {
    for refusal in LinkRefusal::ALL {
        assert_eq!(LinkRefusal::of_words(&refusal.words()), Some(refusal));
        assert_eq!(LinkRefusal::from_code(&refusal.code()), Some(refusal));
    }
    assert_eq!(
        LinkRefusal::from_code("spotify_status_429"),
        Some(LinkRefusal::SpotifyStatus(429))
    );
    assert!(LinkRefusal::NoPlayableVideos.notes_on_list());
    assert!(!LinkRefusal::Busy.notes_on_list());
}
