//! Library actions while AcoustID cannot be asked: the Admission compares a copy's whole sound
//! with the original's, and a picked copy is not compared.

use std::path::PathBuf;

use octo_core::settings::{AppSettings, LibraryActionSettings, SoulseekSettings};
use url::Url;

use super::*;
use crate::services::fingerprint::{AcoustIdClient, AcoustIdRateLimitHandler, AcoustIdRateLimiter};
use crate::services::library::PathSource;
use crate::services::library::library_action_test_support::{
    Extras, RecordingLibrary, executor, slash_root, store,
};
use crate::services::library::notice_queue::NoticeOrigin;

/// `n` items that change at every step, every bit of them as likely set as not (xorshift).
fn varied(seed: u32, n: usize) -> Vec<u32> {
    let mut x = seed;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x
        })
        .collect()
}

/// `print` with the lowest `bits` bits of every item flipped: a steady `bits / 32` error.
fn noisy(print: &[u32], bits: u32) -> Vec<u32> {
    let mask = (1u32 << bits) - 1;
    print.iter().map(|item| item ^ mask).collect()
}

/// The bytes a test printer reads back as `print`.
fn bytes_of(print: &[u32]) -> Vec<u8> {
    print.iter().flat_map(|item| item.to_le_bytes()).collect()
}

fn sound(print: Option<Vec<u32>>, title: &str, advisory: Option<i32>) -> SoundFile {
    SoundFile {
        print,
        names: FileNames {
            title: Some(title.into()),
            album: Some("Mezzanine".into()),
            file: None,
        },
        advisory,
    }
}

const BETTER: LibraryAction = LibraryAction::BetterQuality;
const SONG: LibraryAction = LibraryAction::WrongSong;
const VERSION: LibraryAction = LibraryAction::WrongVersion;

// ---- The comparison itself ----------------------------------------------------------------

/// Better quality admits the same recording under the same names.
#[test]
fn better_quality_admits_the_same_recording() {
    let a = varied(1, 1200);
    let original = sound(Some(a.clone()), "Teardrop", None);
    let copy = sound(Some(noisy(&a, 3)), "Teardrop", None);
    assert_eq!(keyless_refusal(BETTER, &original, &copy), None);
}

/// A different recording (a tribute) is refused as another recording.
#[test]
fn better_quality_refuses_another_recording() {
    let original = sound(Some(varied(1, 1200)), "Teardrop", None);
    let copy = sound(Some(varied(3, 1200)), "Teardrop", None);
    assert_eq!(
        keyless_refusal(BETTER, &original, &copy),
        Some(LibraryActionExecutor::OTHER_RECORDING)
    );
}

/// A copy the sound cannot settle (a remaster, a re-encode with another mix) is not proven.
#[test]
fn better_quality_does_not_admit_what_the_sound_cannot_settle() {
    let a = varied(1, 1200);
    let original = sound(Some(a.clone()), "Teardrop", None);
    let copy = sound(Some(noisy(&a, 10)), "Teardrop", None);
    assert_eq!(
        keyless_refusal(BETTER, &original, &copy),
        Some(LibraryActionExecutor::NOT_PROVEN_SAME)
    );
}

/// The same sound for a shorter stretch (6 s short of 148 s) fails the length rule.
#[test]
fn better_quality_refuses_a_copy_of_another_length() {
    let a = varied(1, 1200);
    let original = sound(Some(a.clone()), "Teardrop", None);
    let copy = sound(Some(a[..1150].to_vec()), "Teardrop", None);
    assert_eq!(
        keyless_refusal(BETTER, &original, &copy),
        Some(LibraryActionExecutor::NOT_PROVEN_SAME)
    );
}

/// A print that could not be made on either side is not a proof.
#[test]
fn better_quality_does_not_admit_an_unreadable_print() {
    let a = varied(1, 1200);
    assert_eq!(
        keyless_refusal(
            BETTER,
            &sound(Some(a.clone()), "Teardrop", None),
            &sound(None, "Teardrop", None)
        ),
        Some(LibraryActionExecutor::NOT_PROVEN_SAME)
    );
    assert_eq!(
        keyless_refusal(
            BETTER,
            &sound(None, "Teardrop", None),
            &sound(Some(a), "Teardrop", None)
        ),
        Some(LibraryActionExecutor::NOT_PROVEN_SAME)
    );
}

/// A clean file for an explicit original, and an explicit one for a clean original, are refused
/// by their advisory tags whatever the sound; the same advisory or none is not.
#[test]
fn better_quality_refuses_the_other_advisory() {
    let a = varied(1, 1200);
    let explicit = sound(Some(a.clone()), "Teardrop", Some(1));
    let clean = sound(Some(noisy(&a, 3)), "Teardrop", Some(2));
    assert_eq!(
        keyless_refusal(BETTER, &explicit, &clean),
        Some(LibraryActionExecutor::OTHER_ADVISORY)
    );
    let clean_original = sound(Some(a.clone()), "Teardrop", Some(2));
    let explicit_copy = sound(Some(noisy(&a, 3)), "Teardrop", Some(1));
    assert_eq!(
        keyless_refusal(BETTER, &clean_original, &explicit_copy),
        Some(LibraryActionExecutor::OTHER_ADVISORY)
    );
    let also_explicit = sound(Some(noisy(&a, 3)), "Teardrop", Some(1));
    assert_eq!(keyless_refusal(BETTER, &explicit, &also_explicit), None);
    let untagged = sound(Some(noisy(&a, 3)), "Teardrop", None);
    assert_eq!(keyless_refusal(BETTER, &explicit, &untagged), None);
}

/// A "(Live)" title on either side, or a live release's name, is a version the other lacks.
#[test]
fn better_quality_refuses_a_version_named_on_one_side() {
    let a = varied(1, 1200);
    let plain = sound(Some(a.clone()), "Teardrop", None);
    let live = sound(Some(noisy(&a, 3)), "Teardrop (Live)", None);
    assert_eq!(
        keyless_refusal(BETTER, &plain, &live),
        Some(LibraryActionExecutor::NOT_PROVEN_SAME)
    );
    assert_eq!(
        keyless_refusal(BETTER, &live, &plain),
        Some(LibraryActionExecutor::NOT_PROVEN_SAME)
    );
    let mut on_a_live_album = sound(Some(noisy(&a, 3)), "Teardrop", None);
    on_a_live_album.names.album = Some("Live at the BBC".into());
    assert_eq!(
        keyless_refusal(BETTER, &plain, &on_a_live_album),
        Some(LibraryActionExecutor::NOT_PROVEN_SAME)
    );
}

/// Wrong song refuses a copy that sounds like the wrong one, even a copy with a changed middle.
#[test]
fn wrong_song_refuses_a_copy_that_sounds_like_the_original() {
    let a = varied(1, 1200);
    let original = sound(Some(a.clone()), "Teardrop", None);
    let copy = sound(Some(noisy(&a, 3)), "Teardrop", None);
    assert_eq!(
        keyless_refusal(SONG, &original, &copy),
        Some(LibraryActionExecutor::SOUNDS_LIKE_WRONG_SONG)
    );
    let mut middle = a.clone();
    middle[400..700].copy_from_slice(&varied(9, 300));
    assert_eq!(
        keyless_refusal(SONG, &original, &sound(Some(middle), "Teardrop", None)),
        Some(LibraryActionExecutor::SOUNDS_LIKE_WRONG_SONG)
    );
}

/// Wrong song admits another song, and a copy or original it could not print.
#[test]
fn wrong_song_admits_another_song_and_an_unreadable_print() {
    let a = varied(1, 1200);
    let original = sound(Some(a.clone()), "Teardrop", None);
    assert_eq!(
        keyless_refusal(SONG, &original, &sound(Some(varied(3, 1200)), "Teardrop", None)),
        None
    );
    assert_eq!(
        keyless_refusal(SONG, &original, &sound(None, "Teardrop", None)),
        None
    );
    assert_eq!(
        keyless_refusal(
            SONG,
            &sound(None, "Teardrop", None),
            &sound(Some(a), "Teardrop", None)
        ),
        None
    );
}

/// Wrong version refuses an exact twin: the same recording, length, advisory and version words.
#[test]
fn wrong_version_refuses_an_exact_twin() {
    let a = varied(1, 1200);
    let original = sound(Some(a.clone()), "Teardrop", Some(1));
    let twin = sound(Some(noisy(&a, 3)), "Teardrop", Some(1));
    assert_eq!(
        keyless_refusal(VERSION, &original, &twin),
        Some(LibraryActionExecutor::SAME_AS_WRONG_VERSION)
    );
}

/// Wrong version admits what the person may want instead: a clean edit, a remaster the sound
/// cannot settle, a shorter cut, a named live version, and a copy it could not print.
#[test]
fn wrong_version_admits_a_clean_edit_a_remaster_and_the_rest() {
    let a = varied(1, 1200);
    let original = sound(Some(a.clone()), "Teardrop", Some(1));
    let clean_edit = sound(Some(noisy(&a, 3)), "Teardrop", Some(2));
    assert_eq!(keyless_refusal(VERSION, &original, &clean_edit), None);
    let remaster = sound(Some(noisy(&a, 10)), "Teardrop", Some(1));
    assert_eq!(keyless_refusal(VERSION, &original, &remaster), None);
    let cut = sound(Some(a[..1150].to_vec()), "Teardrop", Some(1));
    assert_eq!(keyless_refusal(VERSION, &original, &cut), None);
    let live = sound(Some(noisy(&a, 3)), "Teardrop (Live)", Some(1));
    assert_eq!(keyless_refusal(VERSION, &original, &live), None);
    assert_eq!(
        keyless_refusal(VERSION, &original, &sound(None, "Teardrop", Some(1))),
        None
    );
}

/// No other action compares anything.
#[test]
fn other_actions_compare_nothing() {
    let a = varied(1, 1200);
    let original = sound(Some(a.clone()), "Teardrop", None);
    let copy = sound(Some(noisy(&a, 3)), "Teardrop", None);
    for action in [
        LibraryAction::Delete,
        LibraryAction::Keep,
        LibraryAction::WrongLyrics,
    ] {
        assert_eq!(keyless_refusal(action, &original, &copy), None);
    }
}

/// A tagged file's names and advisory are read; a file with no tags has only its name.
#[test]
fn a_tagged_files_names_and_advisory_are_read() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("Massive Attack - Teardrop.mp3");
    let mut bytes = vec![0u8; 417 * 20];
    for frame in 0..20 {
        bytes[frame * 417..frame * 417 + 4].copy_from_slice(&[0xFF, 0xFB, 0x90, 0x64]);
    }
    std::fs::write(&path, bytes).expect("written");
    let mut file = octo_media::tags::TagFile::open(&path).expect("an MP3");
    file.set_title(Some("Teardrop (Live)"));
    file.set_album(Some("Mezzanine"));
    tag_writer_extras::set_advisory(&mut file, Some(1));
    file.save_fixture().expect("saved");

    let read = SoundFile::tagged(&slash_root(&path));
    assert_eq!(read.names.title.as_deref(), Some("Teardrop (Live)"));
    assert_eq!(read.names.album.as_deref(), Some("Mezzanine"));
    assert_eq!(read.names.file.as_deref(), Some("Massive Attack - Teardrop"));
    assert_eq!(read.advisory, Some(1));
    assert_eq!(read.catalog_status(), Some(explicit_status::EXPLICIT));

    let bare = dir.path().join("bare.flac");
    std::fs::write(&bare, b"not audio").expect("written");
    let read = SoundFile::tagged(&slash_root(&bare));
    assert_eq!(read.names.title, None);
    assert_eq!(read.names.file.as_deref(), Some("bare"));
    assert_eq!(read.advisory, None);
}

// ---- The Admission, end to end through `admit` --------------------------------------------

struct Rig {
    _dir: tempfile::TempDir,
    root: PathBuf,
    original: ResolvedSongFile,
    actions: Arc<LibraryActionExecutor>,
    notices: Arc<NoticeQueue>,
    a: Vec<u32>,
}

/// A song file whose bytes are `varied(1, 1200)` (a test printer reads a file's bytes as its
/// print), an executor whose settings hold the owner key and a pasted user key when `keyed`, and
/// `verify` for verify downloads.
async fn rig(keyed: bool, verify: bool) -> Rig {
    let dir = tempfile::tempdir().expect("a temp dir");
    let root = dir.path().join("music");
    std::fs::create_dir_all(&root).expect("the music root");
    let a = varied(1, 1200);
    let song = root.join("Massive Attack - Teardrop.mp3");
    std::fs::write(&song, bytes_of(&a)).expect("the original");
    let original = ResolvedSongFile {
        navidrome_id: "nd-1".into(),
        absolute_path: slash_root(&song),
        size_bytes: std::fs::metadata(&song).expect("written").len() as i64,
        title: "Teardrop".into(),
        artist: "Massive Attack".into(),
        album: "Mezzanine".into(),
        suffix: "mp3".into(),
        duration_seconds: Some(149),
        source: PathSource::NativeApi,
        album_artist: None,
        raw_path: None,
        library_id: None,
    };
    let settings = store(AppSettings {
        library_actions: LibraryActionSettings {
            enabled: true,
            dry_run: false,
            keep_replaced_originals: true,
            ..Default::default()
        },
        soulseek: SoulseekSettings {
            verify_downloads: verify,
            acoust_id_api_key: if keyed { "owner-key".into() } else { String::new() },
            acoust_id_user_api_key: if keyed { "user-key".into() } else { String::new() },
            ..Default::default()
        },
        ..Default::default()
    });
    settings.set_raw("Library:DownloadPath", Some(&slash_root(&root)));
    let library = Arc::new(RecordingLibrary::default());
    let notices = Arc::new(NoticeQueue::new());
    let actions = executor(
        &settings,
        Extras {
            library: Some(library.clone()),
            notices: Some(notices.clone()),
            ..Default::default()
        },
    );
    let limiter = Arc::new(
        AcoustIdRateLimiter::with_gaps(Duration::from_millis(1), Duration::from_millis(1))
            .with_jitter(|| 1.0),
    );
    let client = Arc::new(AcoustIdClient::with_built_in_key(
        Arc::new(AcoustIdRateLimitHandler::with_base_url(
            limiter,
            Url::parse("http://127.0.0.1:9/").expect("parses"),
        )),
        settings.clone(),
        None,
    ));
    let samples = crate::services::prefetch::heard_samples::tests::rig_in(
        &dir.path().join("samples"),
        "http://127.0.0.1:9",
        Arc::new(crate::services::common::SoulseekHoldStore::new(None::<PathBuf>)),
        16,
        64 << 20,
    )
    .samples;
    let rechecks = KeptRechecks::new(
        library,
        client,
        settings,
        Arc::new(ExternalIdRegistry::in_memory()),
    );
    rechecks.use_samples(samples);
    actions.use_kept_rechecks(Arc::new(rechecks));
    actions.configure(|seams| {
        seams.event_send = Some(Arc::new(|_inbox, msg| {
            if let DriverMsg::Event {
                event: ActionEvent::Record { ack: Some(ack), .. },
                ..
            } = msg
            {
                ack.send(AckAnswer::Saved);
            }
            true
        }));
    });
    Rig {
        _dir: dir,
        root,
        original,
        actions,
        notices,
        a,
    }
}

impl Rig {
    /// A staged copy whose print is `print`, one byte longer than its items so that it is larger
    /// than the original, in the named file.
    fn staged(&self, name: &str, print: &[u32]) -> String {
        let incoming = self.root.join(".octo-incoming");
        std::fs::create_dir_all(&incoming).expect("the incoming folder");
        let path = incoming.join(name);
        let mut bytes = bytes_of(print);
        bytes.push(0);
        std::fs::write(&path, bytes).expect("the staged copy");
        slash_root(&path)
    }

    fn request(&self, action: LibraryAction) -> LibraryActionRequest {
        LibraryActionRequest::app(action, "nd-1", "admin")
    }

    /// The Admission `reacquire` builds for `request`, over the original this rig made.
    async fn admission(&self, request: &LibraryActionRequest) -> Admission {
        let keyless = self
            .actions
            .keyless_original(request, &self.original, false)
            .await;
        let (driver_inbox, _inbox) = root_mailbox();
        Admission {
            executor: self.actions.clone(),
            action: request.action,
            username: "admin".into(),
            action_id: ActionKey::new("key-1".into()),
            original: self.original.clone(),
            music_root: slash_root(&self.root),
            started_last_write: last_write_ticks(&self.original.absolute_path),
            quarantine_path: Mutex::new(None),
            handoff: OnceLock::new(),
            driver_inbox,
            worker_id: WorkerId::FIRST,
            any_quality: request.anyway.is_some(),
            forgotten: Mutex::new(Vec::new()),
            picked: request.picked,
            has_picked_id: request.picked_id.is_some(),
            known: KnownSwap::default(),
            fix_spec: None,
            edit_scope: None,
            candidate_deps: self.actions.candidate_deps(),
            keyless,
            link: Mutex::new(std::sync::Weak::new()),
        }
    }

    fn original_stays(&self) -> bool {
        Path::new(&self.original.absolute_path).exists()
    }
}

/// The file's last write in .NET ticks, as the press reads it when the action starts.
fn last_write_ticks(path: &str) -> i64 {
    let modified = std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .expect("the original's last write");
    dotnet_ticks(chrono::DateTime::<Utc>::from(modified))
}

impl Admission {
    /// The admission check as the download service runs it: under passes over the music folder.
    async fn admit(&self, candidate: &str) -> Result<Option<String>, Exit> {
        use crate::services::gate::{GateCancel, PointOneOutcome, TargetSet, TestGate};

        let root = PathBuf::from(&self.music_root);
        let gate = TestGate::new(&root, root.join(".unused-pool"));
        let mut unlocked = gate.mint_unlocked();
        let passes = match gate
            .gate
            .point_one(&mut unlocked, TargetSet::music_root(), &GateCancel::none())
            .await
        {
            PointOneOutcome::Pass(pass) => pass.into_passes(),
            other => panic!("expected a pass over the music folder, got {other:?}"),
        };
        self.admit_with_pass(&passes, candidate).await
    }
}

/// Better quality of the same recording is admitted and the original moves out.
#[tokio::test]
async fn better_quality_admits_the_same_recording_through_admit() {
    let rig = rig(false, true).await;
    let admission = rig.admission(&rig.request(BETTER)).await;
    let staged = rig.staged("Teardrop.flac", &noisy(&rig.a, 3));
    assert_eq!(admission.admit(&staged).await.expect("ran"), None);
    assert!(!rig.original_stays());
}

/// A different recording is refused with its words and the original stays.
#[tokio::test]
async fn better_quality_refuses_another_recording_through_admit() {
    let rig = rig(false, true).await;
    let admission = rig.admission(&rig.request(BETTER)).await;
    let staged = rig.staged("Teardrop.flac", &varied(3, 1200));
    assert_eq!(
        admission.admit(&staged).await.expect("ran").as_deref(),
        Some(LibraryActionExecutor::OTHER_RECORDING)
    );
    assert!(rig.original_stays());
}

/// A song kept for a heart reaches the Admission (`gate_for` answers `NotKept`, so `heart_kept`
/// is false), and a different mix of it, one the sound cannot settle, is refused by it. A heart's
/// own gate (`heart_kept`) leaves the Admission unchanged.
#[tokio::test]
async fn a_different_mix_of_a_heart_file_is_refused_and_a_gated_file_is_left_to_its_gate() {
    let rig = rig(false, true).await;
    let admission = rig.admission(&rig.request(BETTER)).await;
    let staged = rig.staged("Teardrop.flac", &noisy(&rig.a, 10));
    assert_eq!(
        admission.admit(&staged).await.expect("ran").as_deref(),
        Some(LibraryActionExecutor::NOT_PROVEN_SAME)
    );
    assert!(rig.original_stays());
    assert!(
        rig.actions
            .keyless_original(&rig.request(BETTER), &rig.original, true)
            .await
            .is_none()
    );
}

/// The copy's own title, from the handoff, decides: "(Live)" arrived, and the staged file (whose
/// tags are the original's by now) says nothing of it.
#[tokio::test]
async fn an_arrived_live_title_is_refused() {
    let rig = rig(false, true).await;
    let admission = rig.admission(&rig.request(BETTER)).await;
    let handoff = Arc::new(ReplacementHandoff::new(
        rig.original.absolute_path.clone(),
        KeptIdentity::default(),
        Arc::new(|_| async { None }.boxed()),
        None,
    ));
    handoff.set_arrived(ArrivedTags {
        title: Some("Teardrop (Live)".into()),
        album: Some("Mezzanine".into()),
    });
    *admission.link.lock() = Arc::downgrade(&handoff);
    let staged = rig.staged("Teardrop.flac", &noisy(&rig.a, 3));
    assert_eq!(
        admission.admit(&staged).await.expect("ran").as_deref(),
        Some(LibraryActionExecutor::NOT_PROVEN_SAME)
    );
    assert!(rig.original_stays());
}

/// A handoff that is gone (the weak link no longer upgrades) leaves the file's own names.
#[tokio::test]
async fn a_dropped_handoff_leaves_the_files_own_names() {
    let rig = rig(false, true).await;
    let admission = rig.admission(&rig.request(BETTER)).await;
    {
        let handoff = Arc::new(ReplacementHandoff::new(
            rig.original.absolute_path.clone(),
            KeptIdentity::default(),
            Arc::new(|_| async { None }.boxed()),
            None,
        ));
        *admission.link.lock() = Arc::downgrade(&handoff);
    }
    assert!(admission.link.lock().upgrade().is_none());
    let staged = rig.staged("Teardrop.flac", &noisy(&rig.a, 3));
    assert_eq!(admission.admit(&staged).await.expect("ran"), None);
}

/// Wrong song refuses a copy that sounds like the original.
#[tokio::test]
async fn wrong_song_refuses_a_copy_that_sounds_like_the_original_through_admit() {
    let rig = rig(false, true).await;
    let admission = rig.admission(&rig.request(SONG)).await;
    let staged = rig.staged("Teardrop.mp3", &noisy(&rig.a, 3));
    assert_eq!(
        admission.admit(&staged).await.expect("ran").as_deref(),
        Some(LibraryActionExecutor::SOUNDS_LIKE_WRONG_SONG)
    );
    assert!(rig.original_stays());
    let other = rig.staged("Other.mp3", &varied(3, 1200));
    assert_eq!(admission.admit(&other).await.expect("ran"), None);
}

/// Wrong version refuses an exact twin and admits a remaster; a copy the person picked is
/// admitted whatever it sounds like.
#[tokio::test]
async fn wrong_version_refuses_a_twin_and_not_a_pick() {
    let rig = rig(false, true).await;
    let admission = rig.admission(&rig.request(VERSION)).await;
    let twin = rig.staged("Teardrop.mp3", &noisy(&rig.a, 3));
    assert_eq!(
        admission.admit(&twin).await.expect("ran").as_deref(),
        Some(LibraryActionExecutor::SAME_AS_WRONG_VERSION)
    );
    assert!(rig.original_stays());

    let mut picked = rig.request(VERSION);
    picked.picked = true;
    let admission = rig.admission(&picked).await;
    assert!(admission.keyless.is_none());
    let twin = rig.staged("Pick.mp3", &noisy(&rig.a, 3));
    assert_eq!(admission.admit(&twin).await.expect("ran"), None);
    assert!(!rig.original_stays());
}

/// A remaster the sound cannot settle is admitted by a Wrong version.
#[tokio::test]
async fn wrong_version_admits_a_remaster() {
    let rig = rig(false, true).await;
    let admission = rig.admission(&rig.request(VERSION)).await;
    let remaster = rig.staged("Teardrop.mp3", &noisy(&rig.a, 10));
    assert_eq!(admission.admit(&remaster).await.expect("ran"), None);
    assert!(!rig.original_stays());
}

/// An admitted copy and a refused one open no notice of their own.
#[tokio::test]
async fn a_keyless_admission_opens_no_notice() {
    let rig = rig(false, true).await;
    let refused = rig.admission(&rig.request(BETTER)).await;
    let other = rig.staged("Other.flac", &varied(3, 1200));
    assert!(refused.admit(&other).await.expect("ran").is_some());
    let same = rig.staged("Teardrop.flac", &noisy(&rig.a, 3));
    assert_eq!(refused.admit(&same).await.expect("ran"), None);
    assert_eq!(rig.notices.open_count(NoticeOrigin::Download), 0);
    assert_eq!(rig.notices.open_count(NoticeOrigin::LibrarySweep), 0);
}

// ---- Who is compared ----------------------------------------------------------------------

/// A keyed install, a pick, verification off, another action and a heart's own gate each leave
/// every copy judged as before: no reading of the original is made. Keyed means the owner key and
/// a pasted user key, usable on any date.
#[tokio::test]
async fn keyed_install_takes_none_of_the_keyless_paths() {
    let keyed = rig(true, true).await;
    assert!(
        keyed
            .actions
            .keyless_original(&keyed.request(BETTER), &keyed.original, false)
            .await
            .is_none()
    );

    let rig = rig(false, true).await;
    let plain = rig.request(BETTER);
    assert!(
        rig.actions
            .keyless_original(&plain, &rig.original, false)
            .await
            .is_some()
    );

    let mut picked = rig.request(VERSION);
    picked.picked = true;
    assert!(
        rig.actions
            .keyless_original(&picked, &rig.original, false)
            .await
            .is_none()
    );

    let mut found = rig.request(BETTER);
    found.only_source = Some(DownloadSource::Soulseek);
    assert!(
        rig.actions
            .keyless_original(&found, &rig.original, false)
            .await
            .is_none()
    );

    let mut sweep = rig.request(SONG);
    sweep.only_source = Some(DownloadSource::Soulseek);
    assert!(
        rig.actions
            .keyless_original(&sweep, &rig.original, false)
            .await
            .is_some()
    );

    for action in [LibraryAction::Delete, LibraryAction::Keep] {
        assert!(
            rig.actions
                .keyless_original(&rig.request(action), &rig.original, false)
                .await
                .is_none()
        );
    }
    assert!(
        rig.actions
            .keyless_original(&plain, &rig.original, true)
            .await
            .is_none()
    );

    let off = self::rig(false, false).await;
    assert!(
        off.actions
            .keyless_original(&off.request(BETTER), &off.original, false)
            .await
            .is_none()
    );
}

/// The original's reading is its whole print and its names, the resolved title and album filling
/// what the file does not carry.
#[tokio::test]
async fn the_original_is_read_whole_with_the_resolved_names_filling_gaps() {
    let rig = rig(false, true).await;
    let read = rig
        .actions
        .keyless_original(&rig.request(BETTER), &rig.original, false)
        .await
        .expect("a reading");
    assert_eq!(read.print, Some(rig.a.clone()));
    assert_eq!(read.names.title.as_deref(), Some("Teardrop"));
    assert_eq!(read.names.album.as_deref(), Some("Mezzanine"));
}
