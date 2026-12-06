//! The library action executor: Keep, which outcomes clear a request, refusing a replacement that
//! is not really lossless, carrying a favorite over a replacement, and a replacement keeping the
//! original's identity.

use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

use indexmap::IndexMap;
use octo_core::settings::{
    AppSettings, LibraryActionDefinition, LibraryActionSettings, NoticeKind, NotificationSettings,
};
use octo_media::audio::spectrum_analyzer::SpectrumVerdict;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::services::common::test_fakes::until;
use crate::services::common::{AcquisitionTracker, AcquisitionWorker};
use crate::services::i_download_service::{AudioStream, DirectStreamInfo, IDownloadService};
use crate::services::library::PathSource;
use crate::services::library::library_action_test_support::{Extras, asked_about, executor, store};
use crate::services::library::notice_queue::NoticeState;
use crate::services::notifications::NotificationService;
use octo_core::common::Clock;
use octo_core::models::download::DownloadInfo;

// ---- Keep ----------------------------------------------------------------------------------
//
// Keep (#47) is an answer, not an operation: it touches no file, so it runs in rehearsal mode
// too, and on a track Octo never asked about it is just a rating.

fn keep_settings() -> LibraryActionSettings {
    LibraryActionSettings {
        enabled: true,
        review_enabled: true,
        dry_run: true,
        allowed_users: vec!["alice".into()],
        ..Default::default()
    }
}

fn keep_executor(
    settings: LibraryActionSettings,
    journal: &Arc<LibraryActionJournal>,
    notices: Option<Arc<NoticeQueue>>,
) -> Arc<LibraryActionExecutor> {
    executor(
        &store(AppSettings {
            library_actions: settings,
            ..Default::default()
        }),
        Extras {
            journal: Some(journal.clone()),
            notices,
            ..Default::default()
        },
    )
}

#[tokio::test]
async fn keep_on_a_track_octo_never_asked_about_is_skipped_and_leaves_no_record() {
    let journal = Arc::new(LibraryActionJournal::new());
    let executor = keep_executor(keep_settings(), &journal, Some(asked_about("alice", "nd-asked")));

    let outcome = executor
        .apply(LibraryActionRequest::new(
            LibraryAction::Keep,
            "nd-other",
            "alice",
        ))
        .await
        .expect("an outcome");

    assert_eq!(outcome.state, LibraryActionState::Skipped);
    assert!(outcome.consumed());
    assert!(journal.recent(200).is_empty());
}

#[tokio::test]
async fn keep_on_a_track_octo_asked_about_answers_it_even_in_rehearsal() {
    let journal = Arc::new(LibraryActionJournal::new());
    let notices = asked_about("alice", "nd-asked");
    let executor = keep_executor(keep_settings(), &journal, Some(notices.clone()));

    let outcome = executor
        .apply(LibraryActionRequest::new(
            LibraryAction::Keep,
            "nd-asked",
            "alice",
        ))
        .await
        .expect("an outcome");

    assert_eq!(outcome.state, LibraryActionState::Applied);
    let entries = journal.recent(200);
    assert_eq!(entries.len(), 1);
    let entry = &entries[0];
    assert_eq!(entry.action, LibraryAction::Keep);
    assert_eq!(entry.title, "Teardrop");
    assert!(!entry.dry_run);
    let asked = notices.for_user("alice", NoticeKind::Review);
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].state, NoticeState::Kept);
}

#[tokio::test]
async fn keep_switched_off_is_not_applied() {
    let settings = LibraryActionSettings {
        actions: vec![LibraryActionDefinition {
            action: LibraryAction::Keep,
            enabled: false,
            ..Default::default()
        }],
        ..keep_settings()
    };
    let notices = asked_about("alice", "nd-asked");

    let outcome = keep_executor(
        settings,
        &Arc::new(LibraryActionJournal::new()),
        Some(notices.clone()),
    )
    .apply(LibraryActionRequest::new(
        LibraryAction::Keep,
        "nd-asked",
        "alice",
    ))
    .await
    .expect("an outcome");

    assert_eq!(outcome.state, LibraryActionState::Skipped);
    assert_eq!(
        notices.for_user("alice", NoticeKind::Review)[0].state,
        NoticeState::Queued
    );
}

// ---- Which outcomes clear a request --------------------------------------------------------

/// A request that could not be applied must stay where it is, so fixing whatever blocked it and
/// waiting makes it work rather than requiring the user to ask again. A rehearsal is not a
/// failure, and it is not consumed either: the same set has to replay so the operator reads a
/// stable list.
/// Better quality is held to the original's own recording when its sound reads clear (with its
/// MusicBrainz duplicates), by the import rule; otherwise to the catalog's R, which the import
/// rule never holds it to. Wrong song and Wrong version keep the catalog's R, the import rule
/// holding only a Wrong version. A kept gate builds none.
#[test]
fn better_quality_keeps_the_originals_recording() {
    let original = HeardRecording {
        ids: vec!["rec-2015".into()],
        duplicates: vec!["rec-2015".into(), "rec-2015-dup".into()],
        ..Default::default()
    };
    let catalog = HeardRecording {
        ids: vec!["rec-2009".into()],
        ..Default::default()
    };
    let named = HeardRecording::default();
    assert_eq!(
        replacement_r(
            LibraryAction::BetterQuality,
            false,
            Some(&original),
            CatalogR::Known(catalog.clone()),
            named.clone()
        ),
        Some((original.clone(), true))
    );
    assert_eq!(
        replacement_r(
            LibraryAction::BetterQuality,
            false,
            None,
            CatalogR::Known(catalog.clone()),
            named.clone()
        ),
        Some((catalog.clone(), false))
    );
    for (action, rule) in [
        (LibraryAction::WrongSong, false),
        (LibraryAction::WrongVersion, true),
    ] {
        assert_eq!(
            replacement_r(
                action,
                false,
                Some(&original),
                CatalogR::Known(catalog.clone()),
                named.clone()
            ),
            Some((catalog.clone(), rule)),
            "{action:?}"
        );
    }
    assert_eq!(
        replacement_r(
            LibraryAction::BetterQuality,
            true,
            None,
            CatalogR::Known(catalog.clone()),
            named.clone()
        ),
        None
    );
    assert_eq!(
        replacement_r(LibraryAction::WrongSong, false, None, CatalogR::Unknown, named),
        None
    );
}

/// The Wrong song's refusal of the original's source is for the replacement's own song, the id
/// minted for it, and carries the scope Put back lifts it by; a file refused for that song already
/// was not refused by this action.
#[test]
fn a_replacements_put_back_carries_a_scope() {
    let rejected = RejectedPeerRegistry::in_memory();
    let scope = SongScope::of(
        "soulseek",
        "ext-1",
        "Massive Attack",
        "Teardrop",
        Some("Mezzanine"),
        Some(330),
    );
    assert!(scope.heart().ends_with(
        &crate::services::common::heart_acquisition_coordinator::track_base_key("soulseek", "ext-1")
    ));
    let denied = denied_source(
        &rejected,
        &scope,
        "peer".into(),
        "Music\\teardrop.mp3".into(),
        "reported as the wrong song by alice",
        "Massive Attack - Teardrop",
    )
    .expect("refused by this action");
    assert_eq!(denied.scope.as_deref(), Some(scope.heart().as_str()));
    assert!(rejected.is_denied_for_song(Some(&scope), Some("peer"), Some("Music\\teardrop.mp3")));
    assert_eq!(
        denied_source(
            &rejected,
            &scope,
            "peer".into(),
            "Music\\teardrop.mp3".into(),
            "reported as the wrong song by alice",
            "Massive Attack - Teardrop",
        ),
        None
    );
    assert!(rejected.allow_scoped(
        "peer",
        "Music\\teardrop.mp3",
        denied.scope.as_deref().expect("a scope")
    ));
    assert!(!rejected.is_denied_for_song(Some(&scope), Some("peer"), Some("Music\\teardrop.mp3")));
}

#[test]
fn consumed_only_terminal_success_clears_the_request() {
    for (state, consumed) in [
        (LibraryActionState::Applied, true),
        (LibraryActionState::Skipped, true),
        (LibraryActionState::Failed, false),
        (LibraryActionState::Unresolved, false),
        (LibraryActionState::Pending, false),
        (LibraryActionState::Rehearsed, false),
    ] {
        assert_eq!(
            LibraryActionOutcome::new(state, None).consumed(),
            consumed,
            "{state:?}"
        );
    }
}

// ---- A Better quality replacement that may be a transcode ----------------------------------

#[test]
fn a_better_quality_replacement_that_is_a_transcode_is_refused() {
    let fake = SpectrumReport::new(
        SpectrumVerdict::LikelyLossy,
        44100,
        Some(16929.0),
        "a cliff",
        Some("about 128 kbps MP3".into()),
    );

    assert_eq!(
        LibraryActionExecutor::not_really_lossless(&fake).as_deref(),
        Some("is likely transcoded from about 128 kbps MP3 (cutoff 16.9 kHz)")
    );
}

#[test]
fn a_better_quality_replacement_the_check_cannot_judge_is_accepted() {
    assert_eq!(
        LibraryActionExecutor::not_really_lossless(&SpectrumReport::unknown("not checked", 0)),
        None
    );
    assert_eq!(
        LibraryActionExecutor::not_really_lossless(&SpectrumReport::new(
            SpectrumVerdict::Genuine,
            44100,
            None,
            "audio up to the top of the band",
            None,
        )),
        None
    );
}

// ---- A replaced favorite stays a favorite --------------------------------------------------
//
// #71 for library actions: a replacement asked for by rating carries the rater's own sign-in,
// so whether they had favorited the song can be read before it is replaced. Nothing else reads.

type Calls = Arc<Mutex<Vec<(String, IndexMap<String, String>)>>>;

/// A `StarOnArrival` whose Navidrome calls are recorded and answered: getSong says the song is
/// (or is not) a favorite and is found under its id, and the replacement shows up as nd-new.
fn stars(calls: &Calls, starred: bool) -> Arc<StarOnArrival> {
    let stars = StarOnArrival::new(
        Arc::new(AcquisitionTracker::new(None, Clock::system())),
        None,
        store(AppSettings::default()),
        Clock::system(),
    );
    let calls = calls.clone();
    stars.configure(|seams| {
        seams.visibility_poll = Duration::from_millis(10);
        seams.library_lookup = Some(Arc::new(|_, _, _| {
            async { Ok(Some("nd-new".to_string())) }.boxed()
        }));
        seams.call = Some(Arc::new(
            move |endpoint: String, parameters: IndexMap<String, String>| {
                calls.lock().push((endpoint.clone(), parameters.clone()));
                let body = if endpoint == "rest/getSong" {
                    format!(
                        r#"{{"subsonic-response":{{"status":"ok","song":{{"id":"{}"{}}}}}}}"#,
                        parameters.get("id").cloned().unwrap_or_default(),
                        if starred {
                            r#","starred":"2026-10-01T10:00:00Z""#
                        } else {
                            ""
                        }
                    )
                } else {
                    r#"{"subsonic-response":{"status":"ok"}}"#.to_string()
                };
                async move { Ok(body.into_bytes()) }.boxed()
            },
        ));
    });
    stars
}

fn credential(extra: &[(&str, &str)]) -> Option<SubsonicCredential> {
    let mut parameters: Vec<(String, String)> = vec![
        ("u".into(), "alice".into()),
        ("t".into(), "token".into()),
        ("s".into(), "salt".into()),
    ];
    parameters.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
    SubsonicCredential::from(parameters.iter().map(|(k, v)| (k, v)))
}

fn star_executor(calls: &Calls, starred: bool) -> Arc<LibraryActionExecutor> {
    executor(
        &store(AppSettings::default()),
        Extras {
            stars: Some(stars(calls, starred)),
            ..Default::default()
        },
    )
}

#[tokio::test]
async fn replacement_of_a_favorite_is_marked_to_carry() {
    let calls = Calls::default();
    let executor = star_executor(&calls, true);

    let carry = executor
        .was_starred_by_requester(
            &LibraryActionRequest::new(LibraryAction::BetterQuality, "nd-1", "alice")
                .with_credential(credential(&[])),
        )
        .await;

    assert!(carry);
    let calls = calls.lock();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "rest/getSong");
    assert_eq!(calls[0].1["id"], "nd-1");
    assert_eq!(calls[0].1["u"], "alice");
}

#[tokio::test]
async fn delete_never_reads() {
    let calls = Calls::default();
    let executor = star_executor(&calls, true);

    let carry = executor
        .was_starred_by_requester(
            &LibraryActionRequest::new(LibraryAction::Delete, "nd-1", "alice")
                .with_credential(credential(&[])),
        )
        .await;

    assert!(!carry);
    assert!(calls.lock().is_empty());
}

#[tokio::test]
async fn playlist_action_without_sign_in_does_not_carry() {
    let calls = Calls::default();
    let executor = star_executor(&calls, true);

    let carry = executor
        .was_starred_by_requester(&LibraryActionRequest::new(
            LibraryAction::BetterQuality,
            "nd-1",
            "alice",
        ))
        .await;

    assert!(!carry);
    assert!(calls.lock().is_empty());
}

// `rating_carries_the_raters_sign_in` is in `library_action_rating_worker.rs`.

// ---- A replacement keeps the original's identity -------------------------------------------
//
// A replacement takes the original's folder and name, Octo checks that Navidrome kept the
// ORIGINAL id on the new file, records the answer on the action, and only when it did not,
// favorites the new song again for the person who rated it.

const KEY: &str = "key-1";

fn original(dir: &Path) -> ResolvedSongFile {
    ResolvedSongFile {
        navidrome_id: "nd-1".into(),
        absolute_path: dir
            .join("Massive Attack - Teardrop.mp3")
            .to_string_lossy()
            .into_owned(),
        size_bytes: 1000,
        title: "Teardrop".into(),
        artist: "Massive Attack".into(),
        album: "Mezzanine".into(),
        suffix: "mp3".into(),
        duration_seconds: Some(330),
        source: PathSource::NativeApi,
        album_artist: None,
        raw_path: None,
        library_id: None,
    }
}

fn identity_journal() -> Arc<LibraryActionJournal> {
    let journal = LibraryActionJournal::new();
    journal.record(LibraryActionEntry {
        key: KEY.into(),
        action: LibraryAction::BetterQuality,
        navidrome_id: "nd-1".into(),
        username: "alice".into(),
        title: "Teardrop".into(),
        artist: "Massive Attack".into(),
        album: "Mezzanine".into(),
        source_path: Some("/music/a.mp3".into()),
        quarantine_path: None,
        resolution: Some(PathSource::NativeApi),
        state: StoredActionState::Applied,
        detail: Some("Replaced with a.flac.".into()),
        dry_run: false,
        at_utc: Utc::now(),
        history_kept: None,
        revealed_path: None,
        copy: false,
        download_allowed: false,
        denied_source: None,
        ..Default::default()
    });
    Arc::new(journal)
}

fn identity_entry(journal: &LibraryActionJournal) -> LibraryActionEntry {
    journal
        .recent(200)
        .into_iter()
        .find(|entry| entry.key == KEY)
        .expect("the entry")
}

fn identity() -> KeptIdentity {
    KeptIdentity {
        title: "Teardrop".into(),
        album: Some("Mezzanine".into()),
        album_artist: vec!["Massive Attack".into()],
        album_artists: Vec::new(),
        album_version: None,
        release_date: None,
        album_id: None,
        release_track_id: None,
        track: 3,
        track_count: 11,
        disc: 1,
        disc_count: 1,
        compilation: false,
    }
}

fn identity_executor(
    journal: &Arc<LibraryActionJournal>,
    stars: Option<Arc<StarOnArrival>>,
) -> Arc<LibraryActionExecutor> {
    let executor = executor(
        &store(AppSettings::default()),
        Extras {
            journal: Some(journal.clone()),
            stars,
            ..Default::default()
        },
    );
    executor.configure(|seams| {
        seams.history_poll = Duration::from_millis(1);
        seams.history_attempts = 3;
    });
    executor
}

fn no_admit() -> BeforeReveal {
    Arc::new(|_| async { None }.boxed())
}

#[test]
fn the_replacement_target_is_the_originals_folder_and_stem() {
    let dir = tempfile::tempdir().expect("temp dir");
    let original = original(dir.path());
    std::fs::write(&original.absolute_path, [1, 2, 3]).expect("written");
    let handoff = LibraryActionExecutor::handoff_for(&original, identity(), no_admit(), None);

    let flac = dir
        .path()
        .join("Massive Attack - Teardrop.flac")
        .to_string_lossy()
        .into_owned();
    assert_eq!(handoff.target_for(".flac"), Some(flac.clone()));
    assert_eq!(handoff.target_for(".mp3"), None);
    std::fs::remove_file(&original.absolute_path).expect("removed");
    assert_eq!(handoff.target_for(".mp3"), Some(original.absolute_path.clone()));
    std::fs::write(&flac, [1, 2, 3]).expect("written");
    assert_eq!(handoff.target_for(".flac"), None);
}

#[tokio::test]
async fn the_original_id_showing_the_new_file_is_history_kept() {
    let dir = tempfile::tempdir().expect("temp dir");
    let journal = identity_journal();
    let executor = identity_executor(&journal, None);
    let asked: Arc<Mutex<Vec<String>>> = Arc::default();
    let scans = Arc::new(AtomicUsize::new(0));
    let (asked_seen, scans_seen) = (asked.clone(), scans.clone());
    executor.configure(move |seams| {
        seams.shows_at = Some(Arc::new(move |id, _| {
            let mut asked = asked_seen.lock();
            asked.push(id);
            let shown = asked.len() >= 2;
            async move { shown }.boxed()
        }));
        seams.force_scan = Some(Arc::new(move || {
            scans_seen.fetch_add(1, AtomicOrdering::SeqCst);
            async { true }.boxed()
        }));
    });

    let kept = executor
        .confirm_history_kept(
            &LibraryActionRequest::new(LibraryAction::BetterQuality, "nd-1", "alice"),
            &original(dir.path()),
            &dir.path()
                .join("Massive Attack - Teardrop.flac")
                .to_string_lossy(),
            KEY,
            false,
        )
        .await;

    assert!(kept);
    assert_eq!(asked.lock().len(), 2);
    assert!(asked.lock().iter().all(|id| id == "nd-1"));
    assert_eq!(scans.load(AtomicOrdering::SeqCst), 1);
    let entry = identity_entry(&journal);
    assert_eq!(entry.history_kept, Some(true));
    assert!(
        entry
            .detail
            .unwrap_or_default()
            .contains(LibraryActionExecutor::HISTORY_KEPT_TEXT)
    );
}

fn never_shown(executor: &LibraryActionExecutor) {
    executor.configure(|seams| {
        seams.shows_at = Some(Arc::new(|_, _| async { false }.boxed()));
        seams.force_scan = Some(Arc::new(|| async { true }.boxed()));
    });
}

#[tokio::test]
async fn navidrome_taking_it_for_a_new_song_falls_back_to_the_raters_favorite() {
    let dir = tempfile::tempdir().expect("temp dir");
    let calls = Calls::default();
    let journal = identity_journal();
    let executor = identity_executor(&journal, Some(stars(&calls, false)));
    never_shown(&executor);

    let kept = executor
        .confirm_history_kept(
            &LibraryActionRequest::new(LibraryAction::BetterQuality, "nd-1", "alice")
                .with_credential(credential(&[("c", "Symfonium")])),
            &original(dir.path()),
            &dir.path()
                .join("Massive Attack - Teardrop.flac")
                .to_string_lossy(),
            KEY,
            true,
        )
        .await;

    assert!(!kept);
    let entry = identity_entry(&journal);
    assert_eq!(entry.history_kept, Some(false));
    assert!(
        entry
            .detail
            .unwrap_or_default()
            .contains(LibraryActionExecutor::HISTORY_LOST_TEXT)
    );
    let starred = || {
        calls
            .lock()
            .iter()
            .filter(|(endpoint, _)| endpoint == "rest/star")
            .map(|(_, parameters)| parameters.clone())
            .collect::<Vec<_>>()
    };
    until(|| starred().len() == 1).await;
    let star = &starred()[0];
    assert_eq!(star["id"], "nd-new");
    assert_eq!(star["u"], "alice");
}

#[tokio::test]
async fn not_kept_without_a_favorite_stars_nothing() {
    let dir = tempfile::tempdir().expect("temp dir");
    let calls = Calls::default();
    let journal = identity_journal();
    let executor = identity_executor(&journal, Some(stars(&calls, false)));
    never_shown(&executor);

    let kept = executor
        .confirm_history_kept(
            &LibraryActionRequest::new(LibraryAction::BetterQuality, "nd-1", "alice")
                .with_credential(credential(&[("c", "Symfonium")])),
            &original(dir.path()),
            &dir.path()
                .join("Massive Attack - Teardrop.flac")
                .to_string_lossy(),
            KEY,
            false,
        )
        .await;

    assert!(!kept);
    assert_eq!(identity_entry(&journal).history_kept, Some(false));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(calls.lock().is_empty());
}

/// A stand-in `IDownloadService` set up for exactly one acquisition: the worker must hand the
/// download this handoff, the Soulseek source, the slow search and the permanent copy.
struct ExpectingDownloads {
    handoff: Arc<ReplacementHandoff>,
}

#[async_trait::async_trait]
impl IDownloadService for ExpectingDownloads {
    async fn download_song(&self, _: &str, _: &str, _: &CancellationToken) -> anyhow::Result<String> {
        anyhow::bail!("not set up")
    }

    async fn download_and_stream(
        &self,
        _: &str,
        _: &str,
        _: &CancellationToken,
    ) -> anyhow::Result<AudioStream> {
        anyhow::bail!("not set up")
    }

    fn download_remaining_album_tracks_in_background(&self, _: &str, _: &str, _: &str) {}

    async fn execute_acquisition(
        &self,
        provider: &str,
        external_id: &str,
        trigger_album_download: bool,
        force_permanent: bool,
        source_override: Option<DownloadSource>,
        _: &CancellationToken,
        _: Option<Vec<String>>,
        upgrade_search: bool,
        replacement: Option<Arc<ReplacementHandoff>>,
    ) -> anyhow::Result<String> {
        let expected = (
            provider,
            external_id,
            trigger_album_download,
            force_permanent,
            source_override,
            upgrade_search,
        );
        if expected
            != (
                "soulseek",
                "id-1",
                false,
                true,
                Some(DownloadSource::Soulseek),
                true,
            )
            || !replacement.is_some_and(|h| Arc::ptr_eq(&h, &self.handoff))
        {
            anyhow::bail!("not the acquisition that was set up");
        }
        Ok("/music/a.flac".into())
    }

    async fn download_album_with_source(
        &self,
        _: &str,
        _: &str,
        _: DownloadSource,
        _: bool,
        _: &CancellationToken,
        _: Option<Vec<String>>,
    ) -> anyhow::Result<bool> {
        Ok(false)
    }

    fn get_download_status(&self, _: &str) -> Option<DownloadInfo> {
        None
    }

    async fn get_local_path_if_exists(&self, _: &str, _: &str) -> Option<String> {
        None
    }

    async fn is_available(&self) -> bool {
        true
    }

    async fn get_direct_stream(
        &self,
        _: &str,
        _: &str,
        _: Option<&str>,
        _: Option<&crate::services::i_download_service::StreamPlay>,
        _: &CancellationToken,
    ) -> anyhow::Result<Option<DirectStreamInfo>> {
        Ok(None)
    }
}

#[tokio::test]
async fn the_worker_hands_the_replacement_handoff_to_the_download() {
    let dir = tempfile::tempdir().expect("temp dir");
    let handoff = Arc::new(LibraryActionExecutor::handoff_for(
        &original(dir.path()),
        identity(),
        no_admit(),
        None,
    ));
    let queue = Arc::new(TrackAcquisitionQueue::new());
    let settings = store(AppSettings {
        notifications: NotificationSettings::default(),
        ..Default::default()
    });
    let worker = Arc::new(AcquisitionWorker::new(
        queue.clone(),
        Arc::new(ExpectingDownloads {
            handoff: handoff.clone(),
        }),
        Arc::new(ExternalIdRegistry::new(None::<&Path>)),
        Arc::new(NotificationService::new(Vec::new(), Arc::clone(&settings), None)),
        None,
        settings,
    ));
    let stopping = CancellationToken::new();
    let running = tokio::spawn(worker.run(stopping.clone()));

    let path = queue
        .enqueue(
            "soulseek",
            "id-1",
            true,
            false,
            true,
            Some(DownloadSource::Soulseek),
            false,
            None,
            true,
            Some(handoff),
        )
        .wait()
        .await;
    stopping.cancel();
    let _ = running.await;

    assert_eq!(path.expect("the download's path"), "/music/a.flac");
}

/// Navidrome's answers in turn from `script`, then no answer.
fn scripted(script: &[Option<bool>]) -> AnswersAt {
    let left = Arc::new(Mutex::new(std::collections::VecDeque::from(script.to_vec())));
    Arc::new(move |_, _| {
        let answer = left.lock().pop_front().flatten();
        async move { answer }.boxed()
    })
}

#[tokio::test]
async fn wait_for_answer_tells_a_song_not_there_from_no_answer() {
    let executor = identity_executor(&identity_journal(), None);
    for (script, expected) in [
        (vec![None, Some(false), None], Some(false)),
        (vec![None, None, None], None),
        (vec![None, Some(true)], Some(true)),
    ] {
        let answers = scripted(&script);
        executor.configure(move |seams| seams.answers_at = Some(answers));
        assert_eq!(
            executor.wait_for_answer("nd-1", "/music/a.flac").await,
            expected,
            "{script:?}"
        );
    }
    // With only the old seam set, its "not shown" is an answer.
    executor.configure(|seams| {
        seams.answers_at = None;
        seams.shows_at = Some(Arc::new(|_, _| async { false }.boxed()));
    });
    assert_eq!(
        executor.wait_for_answer("nd-1", "/music/a.flac").await,
        Some(false)
    );
}

#[tokio::test]
async fn no_answer_from_navidrome_leaves_the_replacements_entry_as_it_was() {
    let dir = tempfile::tempdir().expect("temp dir");
    let journal = identity_journal();
    let executor = identity_executor(&journal, None);
    let request = LibraryActionRequest::new(LibraryAction::BetterQuality, "nd-1", "alice");
    let new_path = dir
        .path()
        .join("Massive Attack - Teardrop.flac")
        .to_string_lossy()
        .into_owned();
    executor.configure(|seams| seams.answers_at = Some(scripted(&[])));
    let before = identity_entry(&journal);

    let unanswered = executor
        .confirm_history_answer(&request, &original(dir.path()), &new_path, KEY, false)
        .await;

    assert_eq!(unanswered, None);
    assert_eq!(identity_entry(&journal), before);
    executor.configure(|seams| seams.answers_at = Some(scripted(&[Some(true)])));
    let answered = executor
        .confirm_history_answer(&request, &original(dir.path()), &new_path, KEY, false)
        .await;
    assert_eq!(answered, Some(true));
    assert_eq!(identity_entry(&journal).history_kept, Some(true));
}

struct PressFixture {
    _dir: tempfile::TempDir,
    music_root: PathBuf,
    song_path: PathBuf,
    journal: Arc<LibraryActionJournal>,
    save_seam: Arc<crate::services::library::library_action_journal::FlusherSaveSeam>,
    timer_seam: octo_gate_ticket::TimerSeam,
    drivers: Arc<ActionDrivers>,
    sleeper: Arc<crate::services::gate::ManualProbeSleeper>,
    gate: octo_gate_ticket::Guarded<crate::services::gate::TestGate>,
    executor: Arc<LibraryActionExecutor>,
    navidrome: wiremock::MockServer,
}

impl PressFixture {
    async fn new(gate_settings: octo_core::settings::GateSettings) -> Self {
        use octo_core::settings::SubsonicSettings;
        use wiremock::matchers::{any, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let dir = tempfile::tempdir().expect("temp dir");
        let music_root = dir.path().join("music");
        let pool_root = dir.path().join("pool");
        std::fs::create_dir_all(&music_root).expect("music dir");
        std::fs::create_dir_all(&pool_root).expect("pool dir");
        let song_path = music_root.join("Artist - Track.flac");
        std::fs::write(&song_path, vec![0x66u8; 4096]).expect("seed song");
        let journal_path = dir.path().join("library-actions.json");

        let navidrome = MockServer::start().await;
        Mock::given(path("/auth/login"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"token":"jwt","isAdmin":true,"username":"admin"}"#,
                "application/json",
            ))
            .mount(&navidrome)
            .await;
        Mock::given(path("/api/song/nd-1"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"id":"nd-1","path":"Artist - Track.flac","size":4096,"title":"Track","artist":"Artist","album":"Album","suffix":"flac","duration":180}"#,
                "application/json",
            ))
            .mount(&navidrome)
            .await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(200).set_body_raw("[]", "application/json"))
            .mount(&navidrome)
            .await;

        let save_seam = crate::services::library::library_action_journal::FlusherSaveSeam::new();
        let journal = Arc::new(LibraryActionJournal::with_path_and_seam(
            Some(journal_path),
            gate_settings.journal_tick(),
            gate_settings.config_watchdog(),
            Arc::clone(&save_seam),
        ));

        let app_settings = AppSettings {
            gate: gate_settings,
            subsonic: SubsonicSettings {
                url: Some(navidrome.uri()),
                admin_username: Some("admin".into()),
                admin_password: Some("pw".into()),
                auto_detect_download_path: false,
                ..Default::default()
            },
            library_actions: LibraryActionSettings {
                enabled: true,
                allowed_users: vec!["alice".into(), "bob".into()],
                actions: vec![
                    LibraryActionDefinition {
                        action: LibraryAction::Delete,
                        enabled: true,
                        ..Default::default()
                    },
                    LibraryActionDefinition {
                        action: LibraryAction::WrongSong,
                        enabled: true,
                        ..Default::default()
                    },
                    LibraryActionDefinition {
                        action: LibraryAction::WrongVersion,
                        enabled: true,
                        ..Default::default()
                    },
                    LibraryActionDefinition {
                        action: LibraryAction::BetterQuality,
                        enabled: true,
                        ..Default::default()
                    },
                    LibraryActionDefinition {
                        action: LibraryAction::Keep,
                        enabled: true,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
            ..Default::default()
        };

        let sleeper = Arc::new(crate::services::gate::ManualProbeSleeper::new());
        let gate = crate::services::gate::TestGate::with_settings(
            &music_root,
            &pool_root,
            app_settings,
            Some(Arc::clone(&sleeper)),
        );
        gate.settings.set_raw(
            "Library:DownloadPath",
            Some(&crate::services::library::library_action_test_support::slash_root(&music_root)),
        );

        let exec = executor(
            &gate.settings,
            Extras {
                journal: Some(Arc::clone(&journal)),
                ..Default::default()
            },
        );
        let timer_seam = octo_gate_ticket::TimerSeam::new();
        let drivers =
            Arc::new(ActionDrivers::start_with_timer(timer_seam.clone()).expect("octo-action-drivers"));
        exec.set_gate_parts(gate.parts());
        exec.set_action_drivers(Arc::clone(&drivers));
        let seam_clone = timer_seam.clone();
        exec.configure(move |seams| {
            seams.timer_seam = Some(seam_clone);
        });

        Self {
            _dir: dir,
            music_root,
            song_path,
            journal,
            save_seam,
            timer_seam,
            drivers,
            sleeper,
            gate,
            executor: exec,
            navidrome,
        }
    }

    fn fast_gate_settings() -> octo_core::settings::GateSettings {
        octo_core::settings::GateSettings {
            action_patience_ms: 50,
            promise_save_ms: 500,
            config_watchdog_ms: 2_000,
            ..octo_core::settings::GateSettings::default()
        }
    }

    async fn mount_song(&self, id: &str, filename: &str, title: &str) {
        use wiremock::matchers::path;
        use wiremock::{Mock, ResponseTemplate};

        Mock::given(path(format!("/api/song/{id}")))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                format!(
                    r#"{{"id":"{id}","path":"{filename}","size":4096,"title":"{title}","artist":"Artist","album":"Album","suffix":"flac","duration":180}}"#
                ),
                "application/json",
            ))
            .mount(&self.navidrome)
            .await;
    }

    async fn shutdown(&self) {
        let drivers = Arc::clone(&self.drivers);
        let _ = tokio::task::spawn_blocking(move || drivers.shutdown()).await;
        self.executor.shutdown_supervisors().await;
        let journal = Arc::clone(&self.journal);
        let _ = tokio::task::spawn_blocking(move || journal.shutdown()).await;
    }
}

#[tokio::test]
async fn press_while_closed_returns_folder_unavailable_or_pending_and_finishes_on_reopen() {
    let fx = PressFixture::new(PressFixture::fast_gate_settings()).await;

    // Immediate closed root: HTTP press returns folderunavailable, 0 entries, file intact.
    fx.gate
        .checker
        .set_wait(Target::MusicRoot, "music folder offline", false);
    let outcome = fx
        .gate
        .gate
        .run_root(|mut u| {
            let exec = Arc::clone(&fx.executor);
            async move {
                exec.start_http(
                    &mut u,
                    LibraryActionRequest::new(LibraryAction::Delete, "nd-1", "alice")
                        .with_patience(Some(Duration::from_millis(50))),
                )
                .await
                .expect("http outcome")
            }
        })
        .await;
    assert_eq!(outcome.state, LibraryActionState::FolderUnavailable);
    assert_eq!(
        outcome.code.as_deref(),
        Some(LibraryActionCodes::MUSIC_FOLDER_UNAVAILABLE)
    );
    assert!(fx.song_path.exists());
    assert!(fx.journal.recent(10).is_empty());

    // Background caller also sees FolderUnavailable with code naming the root.
    let bg = fx
        .executor
        .apply(LibraryActionRequest::new(LibraryAction::Delete, "nd-1", "alice"))
        .await
        .expect("bg outcome");
    assert_eq!(bg.state, LibraryActionState::FolderUnavailable);
    assert_eq!(
        bg.code.as_deref(),
        Some(LibraryActionCodes::MUSIC_FOLDER_UNAVAILABLE)
    );
    assert!(!bg.consumed());

    // Held check where patience fires first: HTTP returns pending, promised saved, then reopen
    // deletes the file once.
    let hold = fx.gate.checker.hold_next(Target::MusicRoot);
    let http_task = {
        let exec = Arc::clone(&fx.executor);
        let gate = Arc::clone(&fx.gate.gate);
        tokio::spawn(async move {
            gate.run_root(|mut u| async move {
                exec.start_http(
                    &mut u,
                    LibraryActionRequest::new(LibraryAction::Delete, "nd-1", "alice")
                        .with_patience(Some(Duration::from_millis(50))),
                )
                .await
                .expect("http outcome")
            })
            .await
        })
    };
    hold.wait_entered().await;
    let _ = fx.timer_seam.wait_armed("patience").await;
    assert!(fx.timer_seam.fire_label("patience"));
    let pending = http_task.await.expect("http joined");
    assert_eq!(pending.state, LibraryActionState::Pending);
    assert!(
        pending
            .detail
            .as_deref()
            .is_some_and(|d| d.contains("music folder"))
    );
    assert!(fx.song_path.exists(), "file untouched while check held");

    // Release check as closed so it parks with waiting_for_folder, then reopen through probe.
    fx.gate
        .checker
        .set_wait(Target::MusicRoot, "music folder still offline", false);
    hold.release();
    let _ = fx.sleeper.wait_next_sleep().await;
    let parked_rows = fx.journal.recent(10);
    assert_eq!(parked_rows.len(), 1);
    assert!(parked_rows[0].promised);
    assert_eq!(parked_rows[0].waiting_for_folder, Some(Target::MusicRoot));

    fx.gate.checker.set_pass(Target::MusicRoot);
    assert!(fx.sleeper.release_one());
    fx.executor.shutdown_supervisors().await;
    assert!(!fx.song_path.exists(), "file deleted once after reopen");
    let finished = fx.journal.recent(10);
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0].state, StoredActionState::Applied);

    fx.shutdown().await;
}

#[tokio::test]
async fn patience_and_closed_decide_once_across_both_orders_and_same_turn() {
    // Order 1: Wait arrives before patience -> folderunavailable, 0 entries on disk.
    let fx1 = PressFixture::new(PressFixture::fast_gate_settings()).await;
    let hold1 = fx1.gate.checker.hold_next(Target::MusicRoot);
    let req1 = LibraryActionRequest::new(LibraryAction::Delete, "nd-1", "alice")
        .with_patience(Some(Duration::from_millis(50)));
    let live1 = fx1
        .gate
        .gate
        .run_root(|mut u| {
            let exec = Arc::clone(&fx1.executor);
            async move { exec.start_press(&mut u, req1).await.expect("start") }
        })
        .await;
    let PressStarted::Live(live1) = live1 else {
        panic!("expected live action");
    };
    hold1.wait_entered().await;
    fx1.gate
        .checker
        .set_wait(Target::MusicRoot, "closed first", false);
    hold1.release();
    let ans1 = fx1
        .gate
        .gate
        .run_root(|mut u| async move {
            live1
                .answer
                .wait_for(&mut u, |a| *a != ActionAnswer::Deciding)
                .await
                .expect("answer")
        })
        .await;
    assert!(matches!(ans1, ActionAnswer::Closed { .. }));
    fx1.executor.shutdown_supervisors().await;
    assert!(fx1.journal.recent(10).is_empty());
    assert!(fx1.song_path.exists());
    fx1.shutdown().await;

    // Order 2: Patience fires before Wait -> Pending (promised on disk before publish), then
    // Wait parks it and reopen completes once.
    let fx2 = PressFixture::new(PressFixture::fast_gate_settings()).await;
    let hold2 = fx2.gate.checker.hold_next(Target::MusicRoot);
    let req2 = LibraryActionRequest::new(LibraryAction::Delete, "nd-1", "alice")
        .with_patience(Some(Duration::from_millis(50)));
    let live2 = fx2
        .gate
        .gate
        .run_root(|mut u| {
            let exec = Arc::clone(&fx2.executor);
            async move { exec.start_press(&mut u, req2).await.expect("start") }
        })
        .await;
    let PressStarted::Live(live2) = live2 else {
        panic!("expected live action");
    };
    hold2.wait_entered().await;
    let _ = fx2.timer_seam.wait_armed("patience").await;
    assert!(fx2.timer_seam.fire_label("patience"));
    let ans2 = fx2
        .gate
        .gate
        .run_root(|mut u| {
            let answer = live2.answer.clone();
            async move {
                answer
                    .wait_for(&mut u, |a| matches!(a, ActionAnswer::Pending { .. }))
                    .await
                    .expect("pending")
            }
        })
        .await;
    assert!(matches!(ans2, ActionAnswer::Pending { .. }));
    assert!(
        fx2.save_seam.save_count() >= 1,
        "promised save must land before pending is published"
    );
    fx2.gate
        .checker
        .set_wait(Target::MusicRoot, "closed after pending", false);
    hold2.release();
    let _ = fx2.sleeper.wait_next_sleep().await;
    fx2.gate.checker.set_pass(Target::MusicRoot);
    assert!(fx2.sleeper.release_one());
    let final2 = fx2
        .gate
        .gate
        .run_root(|mut u| async move {
            live2
                .answer
                .wait_for(&mut u, ActionAnswer::is_final)
                .await
                .expect("done")
        })
        .await;
    assert!(matches!(
        final2,
        ActionAnswer::Done(Outcome {
            state: octo_action_driver::OutcomeState::Applied,
            ..
        })
    ));
    assert!(!fx2.song_path.exists());
    fx2.shutdown().await;
}

#[tokio::test]
async fn second_press_joins_first_while_different_picks_and_anyway_stay_separate() {
    let fx = PressFixture::new(PressFixture::fast_gate_settings()).await;
    let hold = fx.gate.checker.hold_next(Target::MusicRoot);

    let p1 = fx
        .gate
        .gate
        .run_root(|mut u| {
            let exec = Arc::clone(&fx.executor);
            async move {
                exec.start_press(
                    &mut u,
                    LibraryActionRequest::new(LibraryAction::Delete, "nd-1", "alice")
                        .with_patience(Some(Duration::from_millis(50))),
                )
                .await
                .expect("p1")
            }
        })
        .await;
    let PressStarted::Live(l1) = p1 else {
        panic!("expected live p1");
    };
    hold.wait_entered().await;

    // Second press of the same Delete joins while Deciding.
    let p2 = fx
        .gate
        .gate
        .run_root(|mut u| {
            let exec = Arc::clone(&fx.executor);
            async move {
                exec.start_press(
                    &mut u,
                    LibraryActionRequest::new(LibraryAction::Delete, "nd-1", "bob")
                        .with_patience(Some(Duration::from_millis(50))),
                )
                .await
                .expect("p2")
            }
        })
        .await;
    let PressStarted::Live(l2) = p2 else {
        panic!("expected live p2");
    };
    assert!(l2.joined);
    assert_eq!(l1.id, l2.id);
    assert_eq!(fx.journal.recent(10).len(), 1);

    // First meets Closed before patience -> both read Closed and 0 entries remain.
    fx.gate.checker.set_wait(Target::MusicRoot, "offline", false);
    hold.release();
    let (a1, a2) = fx
        .gate
        .gate
        .run_root(|mut u| async move {
            let a1 = l1
                .answer
                .wait_for(&mut u, ActionAnswer::is_final)
                .await
                .expect("a1");
            let a2 = l2
                .answer
                .wait_for(&mut u, ActionAnswer::is_final)
                .await
                .expect("a2");
            (a1, a2)
        })
        .await;
    assert!(matches!(a1, ActionAnswer::Closed { .. }));
    assert!(matches!(a2, ActionAnswer::Closed { .. }));
    fx.executor.shutdown_supervisors().await;
    assert!(fx.journal.recent(10).is_empty());

    // Different picked_id and Replace anyway vs plain WrongSong open separate open rows.
    let hold_picks = fx.gate.checker.hold_next(Target::MusicRoot);
    let mut pick_a = LibraryActionRequest::new(LibraryAction::WrongVersion, "nd-1", "alice")
        .with_picked_id(Some("pick-a".into()));
    pick_a.picked = true;
    let mut pick_b = LibraryActionRequest::new(LibraryAction::WrongVersion, "nd-1", "alice")
        .with_picked_id(Some("pick-b".into()));
    pick_b.picked = true;
    let mut anyway_req = LibraryActionRequest::new(LibraryAction::WrongSong, "nd-1", "alice");
    anyway_req.anyway = Some(AnywaySong {
        title: "Other".into(),
        album: None,
        length: None,
        retitle: false,
    });
    let plain_req = LibraryActionRequest::new(LibraryAction::WrongSong, "nd-1", "alice");

    let (r_a, r_b, r_any, r_plain) = fx
        .gate
        .gate
        .run_root(|mut u| {
            let exec = Arc::clone(&fx.executor);
            async move {
                let a = exec.start_press(&mut u, pick_a).await.expect("pick a");
                let b = exec.start_press(&mut u, pick_b).await.expect("pick b");
                let c = exec.start_press(&mut u, anyway_req).await.expect("anyway");
                let d = exec.start_press(&mut u, plain_req).await.expect("plain");
                (a, b, c, d)
            }
        })
        .await;
    let (PressStarted::Live(la), PressStarted::Live(lb), PressStarted::Live(lc), PressStarted::Live(ld)) =
        (r_a, r_b, r_any, r_plain)
    else {
        panic!("all four must open live rows");
    };
    assert!(!la.joined && !lb.joined && !lc.joined && !ld.joined);
    assert_ne!(la.id, lb.id);
    assert_ne!(lc.id, ld.id);
    hold_picks.release();
    fx.shutdown().await;
}

#[test]
fn blocking_worker_op_on_single_thread_runtime_still_publishes_pending_via_flusher() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("1-worker runtime");

    let block_entered = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let block_release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));

    let fx = rt.block_on(PressFixture::new(PressFixture::fast_gate_settings()));
    {
        let entered = Arc::clone(&block_entered);
        let release = Arc::clone(&block_release);
        fx.executor.configure(move |seams| {
            seams.stage_hook = Some(Arc::new(move |stage: &str| {
                let entered = Arc::clone(&entered);
                let release = Arc::clone(&release);
                let is_target = stage == "worker_after_touch";
                async move {
                    if !is_target {
                        return;
                    }
                    {
                        let mut flag = entered.0.lock().expect("entered lock");
                        *flag = true;
                        entered.1.notify_all();
                    }
                    let mut flag = release.0.lock().expect("release lock");
                    while !*flag {
                        flag = release.1.wait(flag).expect("release wait");
                    }
                }
                .boxed()
            }));
        });
    }

    let live = rt.block_on(fx.gate.gate.run_root(|mut u| {
        let exec = Arc::clone(&fx.executor);
        async move {
            exec.start_press(
                &mut u,
                LibraryActionRequest::new(LibraryAction::Delete, "nd-1", "alice")
                    .with_patience(Some(Duration::from_millis(50))),
            )
            .await
            .expect("start")
        }
    }));
    let PressStarted::Live(live) = live else {
        panic!("expected live action");
    };

    {
        let mut flag = block_entered.0.lock().expect("entered");
        while !*flag {
            flag = block_entered.1.wait(flag).expect("wait entered");
        }
    }

    let _ = fx.timer_seam.wait_armed_blocking("patience");
    assert!(fx.timer_seam.fire_label("patience"));

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut saw_pending = false;
    while std::time::Instant::now() < deadline {
        if matches!(live.answer.current(), ActionAnswer::Pending { .. }) {
            saw_pending = true;
            break;
        }
        std::thread::yield_now();
    }
    assert!(
        saw_pending,
        "Pending must publish from octo-action-drivers while the 1-thread runtime is blocked"
    );
    assert!(
        fx.save_seam
            .thread_names()
            .iter()
            .any(|name| name == "octo-journal-flusher"),
        "promised save must run on octo-journal-flusher: {:?}",
        fx.save_seam.thread_names()
    );

    {
        let mut flag = block_release.0.lock().expect("release");
        *flag = true;
        block_release.1.notify_all();
    }
    rt.block_on(async {
        let ans = live.answer.clone();
        let final_ans = fx
            .gate
            .gate
            .run_root(
                |mut u| async move { ans.wait_for(&mut u, ActionAnswer::is_final).await.expect("done") },
            )
            .await;
        assert!(matches!(
            final_ans,
            ActionAnswer::Done(Outcome {
                state: octo_action_driver::OutcomeState::Applied,
                ..
            })
        ));
        fx.shutdown().await;
    });
}

#[tokio::test]
async fn joined_http_press_asks_for_promise_and_reads_done_if_ended_mid_join() {
    let fx = PressFixture::new(PressFixture::fast_gate_settings()).await;
    let hold = fx.gate.checker.hold_next(Target::MusicRoot);

    let bg_task = {
        let exec = Arc::clone(&fx.executor);
        tokio::spawn(async move {
            exec.apply(LibraryActionRequest::new(LibraryAction::Delete, "nd-1", "alice"))
                .await
                .expect("bg")
        })
    };
    hold.wait_entered().await;

    let http_task = {
        let exec = Arc::clone(&fx.executor);
        let gate = Arc::clone(&fx.gate.gate);
        tokio::spawn(async move {
            gate.run_root(|mut u| async move {
                exec.start_http(
                    &mut u,
                    LibraryActionRequest::new(LibraryAction::Delete, "nd-1", "alice")
                        .with_patience(Some(Duration::from_millis(50))),
                )
                .await
                .expect("http")
            })
            .await
        })
    };
    let _ = fx.timer_seam.wait_armed("patience").await;
    assert!(fx.timer_seam.fire_label("patience"));
    let http_ans = http_task.await.expect("http joined");
    assert_eq!(http_ans.state, LibraryActionState::Pending);
    assert!(
        !bg_task.is_finished(),
        "background caller keeps waiting for final Done"
    );
    assert_eq!(fx.journal.recent(10).len(), 1);
    assert!(fx.journal.recent(10)[0].promised);

    fx.gate.checker.set_pass(Target::MusicRoot);
    hold.release();
    let bg_ans = bg_task.await.expect("bg joined");
    assert_eq!(bg_ans.state, LibraryActionState::Applied);
    assert!(!fx.song_path.exists());

    fx.shutdown().await;
}

#[tokio::test]
async fn promise_save_timeout_error_and_after_touch_publish_honest_answers() {
    use octo_action_driver::{UNRECORDED_LINE, UNSAVED_AFTER_TOUCH_LINE};

    let fx = PressFixture::new(PressFixture::fast_gate_settings()).await;
    fx.save_seam.hold_write(true);
    let hold = fx.gate.checker.hold_next(Target::MusicRoot);

    let http_task = {
        let exec = Arc::clone(&fx.executor);
        let gate = Arc::clone(&fx.gate.gate);
        tokio::spawn(async move {
            gate.run_root(|mut u| async move {
                exec.start_http(
                    &mut u,
                    LibraryActionRequest::new(LibraryAction::Delete, "nd-1", "alice")
                        .with_patience(Some(Duration::from_millis(50))),
                )
                .await
                .expect("http")
            })
            .await
        })
    };
    hold.wait_entered().await;
    let _ = fx.timer_seam.wait_armed("patience").await;
    assert!(fx.timer_seam.fire_label("patience"));
    let _ = fx.timer_seam.wait_armed("promise").await;
    assert!(fx.timer_seam.fire_label("promise"));

    let ans = http_task.await.expect("http");
    assert_eq!(ans.state, LibraryActionState::Failed);
    assert_eq!(ans.detail.as_deref(), Some(UNRECORDED_LINE));
    let row = &fx.journal.recent(10)[0];
    assert!(!row.promised);
    assert!(row.refused);

    fx.save_seam.hold_write(false);
    fx.gate.checker.set_pass(Target::MusicRoot);
    hold.release();
    fx.executor.shutdown_supervisors().await;
    assert!(fx.song_path.exists(), "refused promise must never move the file");
    assert_eq!(fx.journal.recent(10)[0].state, StoredActionState::Failed);
    fx.shutdown().await;

    let fx2 = PressFixture::new(PressFixture::fast_gate_settings()).await;
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    {
        let entered = Arc::clone(&entered);
        let release = Arc::clone(&release);
        fx2.executor.configure(move |seams| {
            seams.stage_hook = Some(Arc::new(move |stage: &str| {
                let entered = Arc::clone(&entered);
                let release = Arc::clone(&release);
                let is_after = stage == "worker_after_touch";
                async move {
                    if is_after {
                        entered.notify_one();
                        release.notified().await;
                    }
                }
                .boxed()
            }));
        });
    }
    let http2 = {
        let exec = Arc::clone(&fx2.executor);
        let gate = Arc::clone(&fx2.gate.gate);
        tokio::spawn(async move {
            gate.run_root(|mut u| async move {
                exec.start_http(
                    &mut u,
                    LibraryActionRequest::new(LibraryAction::Delete, "nd-1", "alice")
                        .with_patience(Some(Duration::from_millis(50))),
                )
                .await
                .expect("http")
            })
            .await
        })
    };
    entered.notified().await;
    fx2.save_seam.fail_before_rename(true);
    let _ = fx2.timer_seam.wait_armed("patience").await;
    assert!(fx2.timer_seam.fire_label("patience"));
    let ans2 = http2.await.expect("http2");
    assert_eq!(ans2.state, LibraryActionState::Pending);
    assert_eq!(ans2.detail.as_deref(), Some(UNSAVED_AFTER_TOUCH_LINE));
    assert!(!fx2.journal.recent(10)[0].promised);

    fx2.save_seam.fail_before_rename(false);
    release.notify_one();
    fx2.executor.shutdown_supervisors().await;
    assert!(!fx2.song_path.exists());
    assert_eq!(fx2.journal.recent(10)[0].state, StoredActionState::Applied);
    fx2.shutdown().await;
}

#[tokio::test]
async fn admit_ack_uses_watchdog_not_promise_timeout_and_clears_quarantine_path_on_put_back() {
    let gate_settings = octo_core::settings::GateSettings {
        action_patience_ms: 50,
        promise_save_ms: 500,
        config_watchdog_ms: 2_500,
        ..octo_core::settings::GateSettings::default()
    };
    let fx = PressFixture::new(gate_settings.clone()).await;

    let restore_count = Arc::new(AtomicUsize::new(0));
    {
        let count = Arc::clone(&restore_count);
        fx.executor.configure(move |seams| {
            seams.on_restore = Some(Arc::new(move |_| {
                count.fetch_add(1, AtomicOrdering::SeqCst);
            }));
        });
    }

    fx.save_seam.hold_write(true);
    let (inbox_tx, inbox_rx) = root_mailbox();
    let (answer_tx, _answer_rx) = root_channel(ActionAnswer::Deciding);
    let asks_tx = RootSend::new(Asks::default());
    let to_worker = RootSend::new(WorkerInput::default());
    let (report_tx, _report_rx) = root_mailbox();
    let (rerun_tx, _rerun_rx) = root_mailbox();
    let id = ActionKey::new(String::from("act-admit-budget"));
    let open_key = OpenKey {
        action: octo_action_driver::ActionKind::WrongSong,
        navidrome_id: "nd-admit".into(),
        picked_id: None,
        anyway: None,
        only_source: None,
    };
    let open_entry = LibraryActionEntry {
        key: "WrongSong|nd-admit|open".into(),
        action: LibraryAction::WrongSong,
        navidrome_id: "nd-admit".into(),
        username: "alice".into(),
        action_id: Some(id.as_str().to_string()),
        state: StoredActionState::Pending,
        ..Default::default()
    };
    let _ = fx.journal.open(
        open_key.clone(),
        open_entry,
        OpenRow {
            id: id.clone(),
            answer: answer_tx.subscribe(),
            asks: Arc::new(RootSend::new(Asks::default())),
        },
    );
    let driver = Driver::start(
        &fx.drivers,
        DriverParts {
            id: id.clone(),
            open_key,
            inbox: inbox_rx,
            answer: Arc::new(answer_tx),
            asks: asks_tx.subscribe(),
            to_worker,
            to_executor: rerun_tx,
            report: report_tx,
            ledger: fx.journal.ledger(),
            saved: fx.journal.saved(),
            save: fx.journal.save_link(),
            guard: None,
            freed: None,
            adopted: false,
            times: Times {
                patience: None,
                promise_save: gate_settings.promise_save(),
                ack: gate_settings.config_watchdog(),
            },
        },
    );

    let (event, ack_wait) =
        ActionEvent::with_ack(RecordEdit::Quarantined("/music/.octo-trash/1/a.flac".into()));
    inbox_tx
        .send(DriverMsg::Event {
            worker: WorkerId::FIRST,
            event,
        })
        .expect("send quarantined");

    let armed = fx.timer_seam.wait_armed("ack").await;
    assert_eq!(
        armed.duration,
        gate_settings.config_watchdog(),
        "admit ack must arm ConfigWatchdogMs, never PromiseSaveMs"
    );
    assert_eq!(
        fx.timer_seam.fire_all_with_duration(gate_settings.promise_save()),
        0
    );
    fx.save_seam.hold_write(false);
    assert_eq!(ack_wait.wait().await, AckAnswer::Saved);

    let handoff = Arc::new(ReplacementHandoff::new(
        fx.song_path.to_string_lossy().into_owned(),
        KeptIdentity::default(),
        Arc::new(|_| async { None }.boxed()),
        None,
    ));
    let moved = fx.executor.quarantine().move_file(
        &ResolvedSongFile {
            navidrome_id: "nd-1".into(),
            absolute_path: fx.song_path.to_string_lossy().into_owned(),
            size_bytes: 4096,
            title: "Track".into(),
            artist: "Artist".into(),
            album: "Album".into(),
            suffix: "flac".into(),
            duration_seconds: Some(180),
            source: PathSource::NativeApi,
            album_artist: None,
            raw_path: None,
            library_id: None,
        },
        &fx.music_root.to_string_lossy(),
        LibraryAction::WrongSong,
        "alice",
    );
    assert!(moved.moved);
    let trashed = moved.quarantine_path.expect("trashed");
    handoff.set_quarantine_path(Some(trashed.clone()));
    assert_eq!(handoff.quarantine_path().as_deref(), Some(trashed.as_str()));

    fx.save_seam.fail_before_rename(true);
    let (event2, ack_wait2) = ActionEvent::with_ack(RecordEdit::Quarantined(trashed.clone()));
    inbox_tx
        .send(DriverMsg::Event {
            worker: WorkerId::FIRST,
            event: event2,
        })
        .expect("send fail ack");
    assert_eq!(ack_wait2.wait().await, AckAnswer::NotSaved);
    let put_back = fx.executor.restore_quarantined_file(&trashed);
    assert!(put_back.moved);
    handoff.clear_quarantine_path();
    assert_eq!(handoff.quarantine_path(), None);
    assert_eq!(restore_count.load(AtomicOrdering::SeqCst), 1);

    let _ = inbox_tx.send(DriverMsg::WorkerEnded {
        worker: WorkerId::FIRST,
        panicked: false,
    });
    fx.gate
        .gate
        .run_root(|mut u| async move {
            let _ = driver.wait(&mut u).await;
        })
        .await;
    fx.shutdown().await;
}

#[tokio::test]
async fn held_park_during_promise_save_and_dropped_ack_and_driver_panic_after_freed() {
    let fx = PressFixture::new(PressFixture::fast_gate_settings()).await;
    fx.save_seam.hold_write(true);
    let hold = fx.gate.checker.hold_next(Target::MusicRoot);
    let live = fx
        .gate
        .gate
        .run_root(|mut u| {
            let exec = Arc::clone(&fx.executor);
            async move {
                exec.start_press(
                    &mut u,
                    LibraryActionRequest::new(LibraryAction::Delete, "nd-1", "alice")
                        .with_patience(Some(Duration::from_millis(50))),
                )
                .await
                .expect("start")
            }
        })
        .await;
    let PressStarted::Live(live) = live else {
        panic!("expected live");
    };
    hold.wait_entered().await;
    let _ = fx.timer_seam.wait_armed("patience").await;
    assert!(fx.timer_seam.fire_label("patience"));
    let _ = fx.timer_seam.wait_armed("promise").await;
    fx.gate
        .checker
        .set_wait(Target::MusicRoot, "closed while saving", false);
    hold.release();
    assert_eq!(live.answer.current(), ActionAnswer::Deciding);
    fx.save_seam.fail_before_rename(true);
    fx.save_seam.hold_write(false);
    let ans = fx
        .gate
        .gate
        .run_root(|mut u| async move {
            live.answer
                .wait_for(&mut u, ActionAnswer::is_final)
                .await
                .expect("closed")
        })
        .await;
    assert!(matches!(ans, ActionAnswer::Closed { .. }));
    fx.executor.shutdown_supervisors().await;
    assert!(fx.journal.recent(10).is_empty());
    fx.shutdown().await;

    let (event, ack_wait) = ActionEvent::with_ack(RecordEdit::Quarantined("/tmp/x.flac".into()));
    drop(event);
    assert_eq!(ack_wait.wait().await, AckAnswer::NotSaved);

    let fx_panic = PressFixture::new(PressFixture::fast_gate_settings()).await;
    let worker_held = Arc::new(tokio::sync::Notify::new());
    let release_worker = Arc::new(tokio::sync::Notify::new());
    let trigger_panic = Arc::new(tokio::sync::Notify::new());
    {
        let worker_held = Arc::clone(&worker_held);
        let release_worker = Arc::clone(&release_worker);
        let trigger_panic = Arc::clone(&trigger_panic);
        fx_panic.executor.configure(move |seams| {
            seams.stage_hook = Some(Arc::new(move |stage: &str| {
                let worker_held = Arc::clone(&worker_held);
                let release_worker = Arc::clone(&release_worker);
                let is_before = stage == "worker_before_gate_check";
                async move {
                    if is_before {
                        worker_held.notify_one();
                        release_worker.notified().await;
                    }
                }
                .boxed()
            }));
            seams.driver_start = Some(Arc::new(move |_drivers, parts| {
                let trigger_panic = Arc::clone(&trigger_panic);
                RootHandle::spawn(async move {
                    let _parts = parts;
                    trigger_panic.notified().await;
                    panic!("simulated driver panic while worker holds guard");
                })
            }));
        });
    }
    let live_p = fx_panic
        .gate
        .gate
        .run_root(|mut u| {
            let exec = Arc::clone(&fx_panic.executor);
            async move {
                exec.start_press(
                    &mut u,
                    LibraryActionRequest::new(LibraryAction::Delete, "nd-1", "alice"),
                )
                .await
                .expect("start")
            }
        })
        .await;
    let PressStarted::Live(live_p) = live_p else {
        panic!("expected live");
    };
    worker_held.notified().await;
    trigger_panic.notify_one();
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    assert!(fx_panic.journal.ledger().busy_count() > 0);
    assert_eq!(
        live_p.answer.current(),
        ActionAnswer::Deciding,
        "supervisor must wait for freed before publishing Errored"
    );

    fx_panic.executor.configure(|seams| {
        seams.stage_hook = None;
        seams.driver_start = None;
    });
    release_worker.notify_one();
    let err_ans = fx_panic
        .gate
        .gate
        .run_root(|mut u| async move {
            live_p
                .answer
                .wait_for(&mut u, ActionAnswer::is_final)
                .await
                .expect("errored")
        })
        .await;
    assert_eq!(err_ans, ActionAnswer::Errored(String::from(ACTION_STOPPED_LINE)));
    assert_eq!(
        fx_panic.journal.ledger().busy_count(),
        0,
        "busy set must be empty at the moment Errored is published"
    );

    let retry = fx_panic
        .executor
        .apply(LibraryActionRequest::new(LibraryAction::Delete, "nd-1", "alice"))
        .await
        .expect("retry");
    assert_eq!(retry.state, LibraryActionState::Applied);

    let fx_sup = PressFixture::new(PressFixture::fast_gate_settings()).await;
    fx_sup
        .executor
        .configure(|seams| seams.panic_worker_supervisor_after_end = true);
    let sup_ans = fx_sup
        .executor
        .apply(LibraryActionRequest::new(LibraryAction::Delete, "nd-1", "alice"))
        .await
        .expect("sup outcome");
    assert_eq!(sup_ans.state, LibraryActionState::Applied);
    fx_sup.executor.shutdown_supervisors().await;
    assert!(fx_sup.executor.joiners().is_empty());
    assert_eq!(fx_sup.journal.ledger().busy_count(), 0);
    fx_sup.shutdown().await;
    fx_panic.shutdown().await;
}

#[test]
fn panic_inside_data_mutex_on_drivers_thread_stays_quiet_under_held_note_write() {
    use crate::services::crash_reports::server_panic::{self, DrainOutcome, drain_notes, install_panic_hook};

    const ENV_KEY: &str = "OCTO_PANIC_IN_DATA_MUTEX_CHILD";
    if std::env::var_os(ENV_KEY).is_some() {
        let rt = crate::runtime::builder()
            .worker_threads(2)
            .build()
            .expect("runtime");
        rt.block_on(async {
            let root = tempfile::tempdir().expect("temp dir");
            let pending_dir = root.path().join("crash-reports").join("pending");
            let log_path = root.path().join("octo.log");
            std::fs::write(&log_path, "2026-12-05 INFO startup ready\n").expect("log");
            let log_file = crate::logging::LogFile::at(log_path);

            let write_seam = server_panic::test_seams::NoteWriteSeam::new(true);
            let _write_guard = server_panic::test_seams::install_write_seam(write_seam.clone());
            assert!(install_panic_hook(
                pending_dir.clone(),
                log_file,
                octo_core::settings::GateSettings::default().panic_note_wait(),
            ));

            let fx = PressFixture::new(PressFixture::fast_gate_settings()).await;
            let song_b = fx.music_root.join("Artist - TrackB.flac");
            let song_c = fx.music_root.join("Artist - TrackC.flac");
            std::fs::write(&song_b, vec![0x66u8; 4096]).expect("seed b");
            std::fs::write(&song_c, vec![0x66u8; 4096]).expect("seed c");
            fx.mount_song("nd-2", "Artist - TrackB.flac", "TrackB").await;
            fx.mount_song("nd-3", "Artist - TrackC.flac", "TrackC").await;

            struct PanicKey;
            let test_drivers = DriverThread::<PanicKey>::start().expect("panic driver thread");
            let guarded_ledger: Arc<octo_gate_ticket::DataMutex<octo_action_driver::LedgerHandle, PanicKey>> =
                Arc::new(octo_gate_ticket::DataMutex::new(fx.journal.ledger()));
            let guarded_for_task = Arc::clone(&guarded_ledger);
            let panicked_task = test_drivers.spawn(&PanicKey, async move {
                let guard = guarded_for_task.lock(&PanicKey);
                let _ = guard.seq();
                panic!("injected ledger mutex panic");
            });
            let err = fx
                .gate
                .gate
                .run_root(|mut u| async move { panicked_task.wait(&mut u).await })
                .await
                .expect_err("task must panic");
            assert!(err.panicked);
            let _ = guarded_ledger.lock(&PanicKey).seq();

            let hold_b = fx.gate.checker.hold_next(Target::MusicRoot);
            let b_http = {
                let exec = Arc::clone(&fx.executor);
                let gate = Arc::clone(&fx.gate.gate);
                tokio::spawn(async move {
                    gate.run_root(|mut u| async move {
                        exec.start_http(
                            &mut u,
                            LibraryActionRequest::new(LibraryAction::Delete, "nd-2", "alice")
                                .with_patience(Some(Duration::from_millis(50))),
                        )
                        .await
                        .expect("b http")
                    })
                    .await
                })
            };
            hold_b.wait_entered().await;
            let _ = fx.timer_seam.wait_armed("patience").await;
            assert!(fx.timer_seam.fire_label("patience"));
            let b_ans = b_http.await.expect("b joined");
            assert_eq!(b_ans.state, LibraryActionState::Pending);
            fx.gate.checker.set_pass(Target::MusicRoot);
            hold_b.release();

            let c_ans = fx
                .executor
                .apply(LibraryActionRequest::new(LibraryAction::Delete, "nd-3", "alice"))
                .await
                .expect("c applied");
            assert_eq!(c_ans.state, LibraryActionState::Applied);

            let notes_while_held: Vec<_> = std::fs::read_dir(&pending_dir)
                .ok()
                .into_iter()
                .flatten()
                .flatten()
                .collect();
            assert!(
                notes_while_held.is_empty(),
                "no note may land on disk while NoteWriteSeam holds the writer"
            );

            write_seam.release();
            assert_eq!(drain_notes(Duration::from_secs(5)), DrainOutcome::Drained);
            let notes: Vec<PathBuf> = std::fs::read_dir(&pending_dir)
                .expect("pending dir")
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
                .collect();
            assert_eq!(notes.len(), 1, "expected 1 note in {pending_dir:?}");
            let note_text = std::fs::read_to_string(&notes[0]).expect("read note");
            let note_json: serde_json::Value = serde_json::from_str(&note_text).expect("parse note");
            assert_eq!(note_json["thread"], "octo-action-drivers");
            assert!(
                note_json["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("injected ledger mutex panic")),
                "note={note_text}"
            );
            assert!(
                note_json["tail"].as_str().is_some_and(|t| !t.trim().is_empty()),
                "note tail must be non-empty: {note_text}"
            );

            test_drivers.shutdown();
            fx.shutdown().await;
        });
        return;
    }

    let exe = std::env::current_exe().expect("test exe");
    let output = std::process::Command::new(exe)
        .arg("--exact")
        .arg("services::library::library_action_executor::tests::panic_inside_data_mutex_on_drivers_thread_stays_quiet_under_held_note_write")
        .arg("--nocapture")
        .env(ENV_KEY, "1")
        .output()
        .expect("spawn child");
    assert!(
        output.status.success(),
        "child failed: status={:?}\nstdout={}\nstderr={}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("injected ledger mutex panic"),
        "stderr must carry the panic line written by octo-panic-notes: {stderr}"
    );
}

#[tokio::test]
async fn busy_skip_answers_without_root_check_and_keep_runs_while_replace_active() {
    let fx = PressFixture::new(PressFixture::fast_gate_settings()).await;
    fx.executor.configure(|seams| {
        seams.song_tags = Some(Arc::new(|_id| {
            async {
                Some(SongTags {
                    title: "Teardrop".into(),
                    artist: "Massive Attack".into(),
                    album: "Mezzanine".into(),
                })
            }
            .boxed()
        }));
    });

    let active_guard = fx
        .journal
        .take(&[BusyKey::Song("nd-1".into())])
        .expect("song guard");
    fx.gate.checker.set_wait(Target::MusicRoot, "outage", false);
    let checks_before = fx.gate.checker.checks_for(Target::MusicRoot);

    let skip = fx
        .executor
        .apply(LibraryActionRequest::new(LibraryAction::Delete, "nd-1", "alice"))
        .await
        .expect("busy skip");
    assert_eq!(skip.state, LibraryActionState::Skipped);
    assert_eq!(skip.detail.as_deref(), Some(BUSY_LINE));
    assert_eq!(
        fx.gate.checker.checks_for(Target::MusicRoot),
        checks_before,
        "busy skip at Song must make zero root checks"
    );
    let records = fx.journal.recent(10);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].title, "Teardrop");
    assert_eq!(records[0].artist, "Massive Attack");
    assert_eq!(records[0].album, "Mezzanine");

    let keep = fx
        .executor
        .apply(LibraryActionRequest::new(LibraryAction::Keep, "nd-1", "alice"))
        .await
        .expect("keep");
    assert_eq!(keep.state, LibraryActionState::Skipped);
    assert_eq!(
        keep.detail.as_deref(),
        Some("This song has no open question to keep.")
    );

    drop(active_guard);
    fx.shutdown().await;
}

#[tokio::test]
async fn promise_refusal_stops_waiting_file_touch_in_same_turn_with_zero_moves() {
    use octo_action_driver::UNRECORDED_LINE;

    let fx = PressFixture::new(PressFixture::fast_gate_settings()).await;
    fx.save_seam.hold_write(true);

    let http_task = {
        let exec = Arc::clone(&fx.executor);
        let gate = Arc::clone(&fx.gate.gate);
        tokio::spawn(async move {
            gate.run_root(|mut u| async move {
                exec.start_http(
                    &mut u,
                    LibraryActionRequest::new(LibraryAction::Delete, "nd-1", "alice")
                        .with_patience(Some(Duration::from_millis(50))),
                )
                .await
                .expect("http")
            })
            .await
        })
    };

    let _ = fx.timer_seam.wait_armed("ack").await;
    let _ = fx.timer_seam.wait_armed("patience").await;
    assert!(fx.timer_seam.fire_label("patience"));
    let _ = fx.timer_seam.wait_armed("promise").await;
    assert!(fx.timer_seam.fire_label("promise"));

    let ans = http_task.await.expect("http joined");
    assert_eq!(ans.state, LibraryActionState::Failed);
    assert_eq!(ans.detail.as_deref(), Some(UNRECORDED_LINE));

    fx.save_seam.hold_write(false);
    fx.executor.shutdown_supervisors().await;
    assert!(fx.song_path.exists(), "file must not move after promise refusal");
    let rows = fx.journal.recent(10);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, StoredActionState::Failed);
    assert_eq!(rows[0].detail.as_deref(), Some(UNRECORDED_LINE));

    fx.shutdown().await;
}

#[tokio::test]
async fn joiner_seat_merges_before_spawns_avoids_orphans_and_keeps_first_credential() {
    let fx = PressFixture::new(PressFixture::fast_gate_settings()).await;
    let entered_open = Arc::new(tokio::sync::Notify::new());
    let release_open = Arc::new(tokio::sync::Notify::new());
    {
        let entered = Arc::clone(&entered_open);
        let release = Arc::clone(&release_open);
        fx.executor.configure(move |seams| {
            seams.stage_hook = Some(Arc::new(move |stage: &str| {
                let entered = Arc::clone(&entered);
                let release = Arc::clone(&release);
                let hit = stage == "after_opened_before_spawns";
                async move {
                    if hit {
                        entered.notify_one();
                        release.notified().await;
                    }
                }
                .boxed()
            }));
        });
    }

    let cred_alice = SubsonicCredential::from(&IndexMap::from([
        ("u".to_string(), "alice".to_string()),
        ("p".to_string(), "pw-a".to_string()),
    ]))
    .expect("cred a");
    let cred_bob = SubsonicCredential::from(&IndexMap::from([
        ("u".to_string(), "bob".to_string()),
        ("p".to_string(), "pw-b".to_string()),
    ]))
    .expect("cred b");
    let calls_a = Arc::new(AtomicUsize::new(0));
    let calls_b = Arc::new(AtomicUsize::new(0));

    let mut req_a = LibraryActionRequest::new(LibraryAction::WrongSong, "nd-1", "alice")
        .with_credential(Some(cred_alice.clone()));
    {
        let calls_a = Arc::clone(&calls_a);
        req_a.on_replacement_queued = Some(Arc::new(move |_, _| {
            calls_a.fetch_add(1, AtomicOrdering::SeqCst);
        }));
    }
    let mut req_b =
        LibraryActionRequest::new(LibraryAction::WrongSong, "nd-1", "bob").with_credential(Some(cred_bob));
    {
        let calls_b = Arc::clone(&calls_b);
        req_b.on_replacement_queued = Some(Arc::new(move |_, _| {
            calls_b.fetch_add(1, AtomicOrdering::SeqCst);
        }));
    }

    let p1_task = {
        let exec = Arc::clone(&fx.executor);
        let gate = Arc::clone(&fx.gate.gate);
        tokio::spawn(async move {
            gate.run_root(|mut u| async move { exec.start_press(&mut u, req_a).await.expect("p1") })
                .await
        })
    };
    entered_open.notified().await;

    let p2 = fx
        .gate
        .gate
        .run_root(|mut u| {
            let exec = Arc::clone(&fx.executor);
            async move { exec.start_press(&mut u, req_b).await.expect("p2") }
        })
        .await;
    let PressStarted::Live(l2) = p2 else {
        panic!("expected joined p2");
    };
    assert!(l2.joined);
    assert_eq!(fx.executor.joiners().len(), 1);
    assert_eq!(fx.executor.joiners().credential(&l2.id), Some(cred_alice));

    let listeners = fx.executor.joiners().record_queued(
        &l2.id,
        QueuedActionDownload {
            provider: "soulseek".into(),
            id: "ext-1".into(),
        },
    );
    for l in listeners {
        l("soulseek", "ext-1");
    }
    assert_eq!(calls_a.load(AtomicOrdering::SeqCst), 1);
    assert_eq!(calls_b.load(AtomicOrdering::SeqCst), 1);

    fx.gate.checker.set_wait(Target::MusicRoot, "stop cleanly", false);
    release_open.notify_one();
    let _ = p1_task.await.expect("p1 joined");
    fx.executor.shutdown_supervisors().await;
    assert!(fx.executor.joiners().is_empty());

    let orphan_id = ActionKey::new(String::from("act-orphan"));
    fx.executor.joiners().insert_fresh(
        orphan_id.clone(),
        JoinerSeat {
            names: vec!["bob".into()],
            credential: None,
            listeners: Vec::new(),
            queued: None,
            sealed: false,
        },
    );
    let merged = fx.executor.joiners().merge_joiner(&orphan_id, &l2.id);
    assert!(matches!(merged, JoinMerge::Ended(_)));
    assert!(fx.executor.joiners().is_empty());
    fx.shutdown().await;
}

#[tokio::test]
async fn driver_anomalies_log_on_main_runtime_never_on_drivers_thread() {
    use tracing::Subscriber;
    use tracing_subscriber::Layer;
    use tracing_subscriber::layer::{Context, SubscriberExt};

    #[derive(Clone, Default)]
    struct ThreadRecorder {
        events: Arc<Mutex<Vec<(String, String)>>>,
    }

    impl<S: Subscriber> Layer<S> for ThreadRecorder {
        fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
            let mut msg = String::new();
            struct Visit<'a>(&'a mut String);
            impl tracing::field::Visit for Visit<'_> {
                fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                    if field.name() == "message" {
                        use std::fmt::Write;
                        let _ = write!(self.0, "{value:?}");
                    }
                }
            }
            event.record(&mut Visit(&mut msg));
            let thread = std::thread::current().name().unwrap_or("unnamed").to_string();
            self.events.lock().push((thread, msg));
        }
    }

    let recorder = ThreadRecorder::default();
    let subscriber = tracing_subscriber::registry().with(recorder.clone());
    let _sub_guard = tracing::subscriber::set_default(subscriber);

    let fx = PressFixture::new(PressFixture::fast_gate_settings()).await;
    let injected = Arc::new(AtomicUsize::new(0));
    {
        let injected = Arc::clone(&injected);
        fx.executor.configure(move |seams| {
            seams.event_send = Some(Arc::new(move |inbox, msg| {
                if injected.fetch_add(1, AtomicOrdering::SeqCst) == 0 {
                    let _ = inbox.send(DriverMsg::Event {
                        worker: WorkerId::new(9),
                        event: ActionEvent::Failed("stale".into()),
                    });
                }
                let _ = inbox.send(msg);
                true
            }));
        });
    }

    let outcome = fx
        .executor
        .apply(LibraryActionRequest::new(LibraryAction::Delete, "nd-1", "alice"))
        .await
        .expect("applied");
    assert_eq!(outcome.state, LibraryActionState::Applied);
    fx.executor.shutdown_supervisors().await;

    let events = recorder.events.lock().clone();
    assert!(
        !events.iter().any(|(thread, _)| thread == "octo-action-drivers"),
        "zero tracing events may run on octo-action-drivers: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|(thread, msg)| thread != "octo-action-drivers" && msg.contains("StaleEvent")),
        "supervisor must log StaleEvent on a main runtime thread: {events:?}"
    );

    fx.shutdown().await;
}

#[tokio::test]
async fn delete_stamps_action_id_and_replacement_stamps_revealing_to_through_passes() {
    use crate::services::gate::{GateCancel, PointOneOutcome, Target, TargetSet};
    use crate::services::library::library_action_quarantine::stamp_revealing_to_with_pass;
    use crate::services::library::replacement_handoff::ReplacementHandoff;

    let fx = PressFixture::new(PressFixture::fast_gate_settings()).await;

    // Delete runs through execute_delete_move -> move_file_with_sidecars_with_pass and stamps
    // action_id into the quarantine manifest.
    let del_req =
        LibraryActionRequest::new(LibraryAction::Delete, "nd-1", "alice").with_action_id("act-del-38");
    let del_outcome = fx.executor.apply(del_req).await.expect("delete applied");
    assert_eq!(del_outcome.state, LibraryActionState::Applied);
    let del_qpath = del_outcome.quarantine_path.as_deref().expect("quarantine path");
    let del_note = fx
        .executor
        .quarantine()
        .read_note(del_qpath)
        .expect("read note")
        .expect("manifest present");
    assert_eq!(del_note.action_id.as_deref(), Some("act-del-38"));
    assert!(!fx.song_path.exists());

    // Replacement handoff: restore the song, run gated admit + mark_revealing through an active
    // pass, and assert both action_id and revealing_to are persisted in the quarantine manifest.
    let restored = fx.executor.quarantine().restore(del_qpath, None);
    assert!(restored.moved);

    let mut unlocked = fx.gate.mint_unlocked();
    let pass = match fx
        .gate
        .gate
        .point_one(&mut unlocked, TargetSet::music_root(), &GateCancel::none())
        .await
    {
        PointOneOutcome::Pass(p) => p.into_passes(),
        other => panic!("expected fresh pass, got {other:?}"),
    };
    let resolved = fx
        .executor
        .resolver
        .resolve_with_pass(&pass, "nd-1")
        .await
        .expect("resolve_with_pass")
        .expect("resolved");
    let moved = fx
        .executor
        .quarantine()
        .move_file_with_pass(
            &pass,
            &resolved,
            &fx.music_root.to_string_lossy(),
            LibraryAction::WrongSong,
            "alice",
            Some("act-rep-38"),
        )
        .expect("quarantined");
    assert!(moved.moved);
    let rep_qpath = moved.quarantine_path.expect("rep qpath");

    let handoff = ReplacementHandoff::new(
        resolved.absolute_path.clone(),
        KeptIdentity::default(),
        Arc::new(|_| async { None }.boxed()),
        None,
    );
    handoff.set_quarantine_path(Some(rep_qpath.clone()));
    let target = handoff
        .target_for_with_pass(&pass, ".flac")
        .expect("target")
        .expect("free");
    handoff
        .mark_revealing_with_pass(&pass, &rep_qpath, &target)
        .expect("mark revealing");
    let rep_note = fx
        .executor
        .quarantine()
        .read_note_with_pass(&pass, &rep_qpath)
        .expect("read_note_with_pass")
        .expect("parsed")
        .expect("present");
    assert_eq!(rep_note.action_id.as_deref(), Some("act-rep-38"));
    assert_eq!(rep_note.revealing_to.as_deref(), Some(target.as_str()));

    // A stale pass is refused before touching disk.
    fx.gate.gate.bump_epoch_for_tests(Target::MusicRoot);
    let err = stamp_revealing_to_with_pass(&pass, &rep_qpath, &target).expect_err("stale pass refused");
    assert!(err.is_stale(), "{err:?}");

    fx.shutdown().await;
}

#[tokio::test]
async fn wrong_lyrics_and_delete_park_on_root_outage_mid_worker_and_finish_on_reopen() {
    use futures::FutureExt;
    use tokio::sync::Notify;

    use crate::services::gate::Target;

    let fx = PressFixture::new(PressFixture::fast_gate_settings()).await;

    // Close the music root right after the pre-touch verdict so execute_delete_move hits a closed
    // root inside outer_loop, parks cleanly without moving the file, and finishes on reopen.
    let reached_touch = Arc::new(Notify::new());
    let release_touch = Arc::new(Notify::new());
    {
        let reached = Arc::clone(&reached_touch);
        let release = Arc::clone(&release_touch);
        fx.executor.configure(move |seams| {
            seams.stage_hook = Some(Arc::new(move |stage: &str| {
                let reached = Arc::clone(&reached);
                let release = Arc::clone(&release);
                let hit = stage == "worker_after_touch";
                async move {
                    if hit {
                        reached.notify_one();
                        release.notified().await;
                    }
                }
                .boxed()
            }));
        });
    }

    let del_task = {
        let exec = Arc::clone(&fx.executor);
        tokio::spawn(async move {
            exec.apply(LibraryActionRequest::new(LibraryAction::Delete, "nd-1", "alice"))
                .await
                .expect("delete")
        })
    };

    reached_touch.notified().await;
    fx.gate
        .checker
        .set_wait(Target::MusicRoot, "music folder closed mid-worker", false);
    release_touch.notify_one();

    // Wait for execute_delete_move's outer_loop to park on the closed root.
    let _ = fx.sleeper.wait_next_sleep().await;
    assert!(fx.song_path.exists(), "file must not move while root is closed");

    // While the first action is parked mid-worker and the root is closed, a second action on the
    // same song still skips as busy using zero-disk resolver.song_tags.
    let busy = fx
        .executor
        .apply(LibraryActionRequest::new(LibraryAction::WrongSong, "nd-1", "bob"))
        .await
        .expect("busy skip");
    assert_eq!(busy.state, LibraryActionState::Skipped);
    assert_eq!(busy.detail.as_deref(), Some(LibraryActionExecutor::BUSY_TEXT));

    // Reopen the music root and release the probe sleeper: the parked delete finishes cleanly.
    fx.gate.checker.set_pass(Target::MusicRoot);
    assert!(fx.sleeper.release_one());
    let del_outcome = del_task.await.expect("delete joined");
    assert_eq!(del_outcome.state, LibraryActionState::Applied);
    assert!(!fx.song_path.exists());

    fx.shutdown().await;
}
