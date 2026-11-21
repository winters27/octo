//! The take store: entries by ISRC with their recordings and change numbers, the cap, the proven
//! video, the names key for a routing with no ISRC, and a file that cannot be read.

use octo_core::soulseek::LengthSource;

use super::*;

const ISRC: &str = "GBUM71029604";

fn recordings() -> Vec<String> {
    vec!["rec-hello".to_string(), "rec-hello-2".to_string()]
}

/// "Hello" by Adele, with `isrc` and a Deezer catalog length of `seconds`.
fn track(isrc: Option<&str>, seconds: Option<i32>) -> SoulseekRouting {
    SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some("Adele".into()),
        title: Some("Hello".into()),
        isrc: isrc.map(str::to_string),
        shown_duration: seconds,
        shown_duration_source: if seconds.is_some() {
            LengthSource::Deezer
        } else {
            LengthSource::None
        },
        ..Default::default()
    }
}

/// Entries by ISRC (one spelling), S from the first mark, the change numbers, the file.
#[test]
fn takes_are_kept_by_isrc_with_their_recordings_and_change_numbers() {
    let dir = tempfile::tempdir().expect("a folder");
    let registry_file = dir.path().join("external-ids.json");
    let takes = OtherTakes::open(Some(registry_file.as_path()));
    let spelled = track(Some("gb-um7-10-29604"), Some(295));
    assert!(takes.mark(&spelled, "take-one", &recordings()));
    assert!(takes.mark(&spelled, "take-two", &["rec-other".to_string()]));

    let first = takes.for_routing(&track(Some(ISRC), None));
    assert_eq!(first.isrc.as_deref(), Some(ISRC));
    assert_eq!(first.videos, vec!["take-one".to_string(), "take-two".to_string()]);
    assert_eq!(first.recordings, recordings(), "S is the first mark's");
    assert_eq!(first.seq, 2);
    assert!(first.marks("take-two") && !first.marks("") && !first.marks("other"));

    let again = OtherTakes::open(Some(registry_file.as_path()));
    assert_eq!(again.for_routing(&track(Some(ISRC), None)), first);
    let text = std::fs::read_to_string(dir.path().join("other-takes.json")).expect("written");
    let file: serde_json::Value = serde_json::from_str(&text).expect("JSON");
    assert_eq!(file["Seq"], 2);
    assert_eq!(file["Takes"][0]["Isrc"], ISRC);
    assert_eq!(file["Takes"][0]["Seconds"], 295);
    assert_eq!(file["Takes"][0]["Videos"][1], "take-two");
}

/// The oldest video goes past the cap; a mark of a video already marked raises no Seq.
#[test]
fn the_oldest_video_goes_past_the_cap_and_a_mark_again_changes_nothing() {
    let takes = OtherTakes::open(None);
    let routing = track(Some(ISRC), Some(295));
    for n in 0..=MAX_TAKES_PER_SONG {
        assert!(takes.mark(&routing, &format!("take-{n}"), &recordings()));
    }
    let now = takes.for_routing(&routing);
    assert_eq!(now.videos.len(), MAX_TAKES_PER_SONG);
    assert_eq!(now.videos.first().map(String::as_str), Some("take-1"));
    assert!(!takes.mark(&routing, "take-5", &recordings()));
    assert_eq!(takes.for_routing(&routing).seq, now.seq);
}

/// The proven video is never a marked one, raises the entry's Seq, and goes with a mark
/// of it or once it is confirmed gone.
#[test]
fn the_proven_video_is_never_a_marked_one_and_goes_with_a_mark_or_gone() {
    let takes = OtherTakes::open(None);
    let routing = track(Some(ISRC), Some(295));
    assert!(!takes.set_proven_video(ISRC, "proof"), "no take of the track yet");
    assert!(takes.mark(&routing, "take-one", &recordings()));
    assert!(
        !takes.set_proven_video(ISRC, "take-one"),
        "a marked video is never proven"
    );
    let before = takes.for_routing(&routing).seq;
    assert!(takes.set_proven_video("gb-um7-10-29604", "proof"));
    let proven = takes.for_routing(&routing);
    assert_eq!(proven.proven.as_deref(), Some("proof"));
    assert!(
        proven.seq > before,
        "a look recorded at the old Seq is asked again"
    );
    assert!(!takes.set_proven_video(ISRC, "proof"), "nothing changed");

    assert!(takes.clear_proven_video("proof"));
    assert_eq!(takes.for_routing(&routing).proven, None);
    assert!(!takes.clear_proven_video("proof"));

    assert!(takes.set_proven_video(ISRC, "proof"));
    assert!(takes.mark(&routing, "proof", &recordings()));
    let marked = takes.for_routing(&routing);
    assert_eq!(marked.proven, None);
    assert!(marked.marks("proof"));
}

/// A routing with no ISRC reads a take only when exactly one track of its names fits its
/// catalog length; a routing with an ISRC reads its own track only.
#[test]
fn a_routing_without_an_isrc_finds_a_take_only_when_one_track_of_its_names_fits() {
    let takes = OtherTakes::open(None);
    assert!(takes.mark(&track(Some(ISRC), Some(295)), "take-one", &recordings()));
    assert!(takes.mark(
        &track(Some("GBUM71500001"), Some(330)),
        "live-take",
        &recordings()
    ));
    assert!(
        takes.for_routing(&track(None, Some(300))).marks("take-one"),
        "within 8 s of one track"
    );
    assert!(
        takes.for_routing(&track(None, Some(312))).is_empty(),
        "near neither"
    );
    assert!(
        takes.for_routing(&track(None, None)).is_empty(),
        "no catalog length"
    );
    assert!(takes.mark(
        &track(Some("GBUM71500002"), Some(297)),
        "edit-take",
        &recordings()
    ));
    assert!(
        takes.for_routing(&track(None, Some(296))).is_empty(),
        "two tracks fit"
    );
    let own = takes.for_routing(&track(Some("GBUM71500002"), Some(295)));
    assert!(own.marks("edit-take") && !own.marks("take-one"));
    assert!(
        !takes.mark(&track(None, Some(295)), "no-code", &recordings()),
        "a mark needs an ISRC"
    );
}

/// Unmarking takes the video off and raises the entry's Seq.
#[test]
fn unmarking_takes_the_video_off_and_raises_the_seq() {
    let takes = OtherTakes::open(None);
    let routing = track(Some(ISRC), Some(295));
    assert!(takes.mark(&routing, "take-one", &recordings()));
    let before = takes.for_routing(&routing).seq;
    assert!(!takes.unmark(ISRC, "never-marked"));
    assert!(takes.unmark("gb-um7-10-29604", "take-one"));
    let now = takes.for_routing(&routing);
    assert!(now.is_empty() && now.seq > before);
    assert_eq!(now.recordings, recordings(), "S stays on the entry");
}

/// A file that cannot be read is kept aside and the store starts empty.
#[test]
fn a_file_that_cannot_be_read_is_kept_aside() {
    let dir = tempfile::tempdir().expect("a folder");
    std::fs::write(dir.path().join("other-takes.json"), "{ not json").expect("written");
    let takes = OtherTakes::open(Some(dir.path().join("external-ids.json").as_path()));
    assert!(takes.for_routing(&track(Some(ISRC), None)).is_empty());
    let kept = std::fs::read_dir(dir.path())
        .expect("listed")
        .filter_map(Result::ok)
        .any(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("other-takes.json.broken-")
        });
    assert!(kept, "the unreadable file is kept aside");
}
