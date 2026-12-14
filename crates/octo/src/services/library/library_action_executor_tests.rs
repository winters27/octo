//! The library action executor: Keep, which outcomes clear a request, refusing a replacement that
//! is not really lossless, carrying a favorite over a replacement, and a replacement keeping the
//! original's identity.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]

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
        .apply_app(LibraryActionRequest::app(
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
        .apply_app(LibraryActionRequest::app(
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
    assert_eq!(entry.via, None);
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
    .apply_app(LibraryActionRequest::app(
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
            &LibraryActionRequest::app(LibraryAction::BetterQuality, "nd-1", "alice")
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
            &LibraryActionRequest::app(LibraryAction::Delete, "nd-1", "alice")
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
        .was_starred_by_requester(&LibraryActionRequest::app(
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
        via: None,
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
            &LibraryActionRequest::app(LibraryAction::BetterQuality, "nd-1", "alice"),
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
            &LibraryActionRequest::app(LibraryAction::BetterQuality, "nd-1", "alice")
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
            &LibraryActionRequest::app(LibraryAction::BetterQuality, "nd-1", "alice")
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
        .wait_unlocked(crate::services::gate::test_kit::leaked_unlocked())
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
    let request = LibraryActionRequest::app(LibraryAction::BetterQuality, "nd-1", "alice");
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
            .with_priority(u8::MAX)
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
                dry_run: false,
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
            .with_priority(1)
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
                    LibraryActionRequest::app(LibraryAction::Delete, "nd-1", "alice")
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
        .apply(LibraryActionRequest::app(LibraryAction::Delete, "nd-1", "alice"))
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
                    LibraryActionRequest::app(LibraryAction::Delete, "nd-1", "alice")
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
    until(|| fx.journal.recent(10).first().and_then(|r| r.waiting_for_folder) == Some(Target::MusicRoot))
        .await;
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
    let req1 = LibraryActionRequest::app(LibraryAction::Delete, "nd-1", "alice")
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
    let req2 = LibraryActionRequest::app(LibraryAction::Delete, "nd-1", "alice")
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
                    LibraryActionRequest::app(LibraryAction::Delete, "nd-1", "alice")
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
                    LibraryActionRequest::app(LibraryAction::Delete, "nd-1", "bob")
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
    let mut pick_a = LibraryActionRequest::app(LibraryAction::WrongVersion, "nd-1", "alice")
        .with_picked_id(Some("pick-a".into()));
    pick_a.picked = true;
    let mut pick_b = LibraryActionRequest::app(LibraryAction::WrongVersion, "nd-1", "alice")
        .with_picked_id(Some("pick-b".into()));
    pick_b.picked = true;
    let mut anyway_req = LibraryActionRequest::app(LibraryAction::WrongSong, "nd-1", "alice");
    anyway_req.anyway = Some(AnywaySong {
        title: "Other".into(),
        album: None,
        length: None,
        retitle: false,
    });
    let plain_req = LibraryActionRequest::app(LibraryAction::WrongSong, "nd-1", "alice");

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
                LibraryActionRequest::app(LibraryAction::Delete, "nd-1", "alice")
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
            exec.apply(LibraryActionRequest::app(LibraryAction::Delete, "nd-1", "alice"))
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
                    LibraryActionRequest::app(LibraryAction::Delete, "nd-1", "alice")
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
                    LibraryActionRequest::app(LibraryAction::Delete, "nd-1", "alice")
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
                    LibraryActionRequest::app(LibraryAction::Delete, "nd-1", "alice")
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
                    LibraryActionRequest::app(LibraryAction::Delete, "nd-1", "alice")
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
                    LibraryActionRequest::app(LibraryAction::Delete, "nd-1", "alice"),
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
        .apply(LibraryActionRequest::app(LibraryAction::Delete, "nd-1", "alice"))
        .await
        .expect("retry");
    assert_eq!(retry.state, LibraryActionState::Applied);

    let fx_sup = PressFixture::new(PressFixture::fast_gate_settings()).await;
    fx_sup
        .executor
        .configure(|seams| seams.panic_worker_supervisor_after_end = true);
    let sup_ans = fx_sup
        .executor
        .apply(LibraryActionRequest::app(LibraryAction::Delete, "nd-1", "alice"))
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
                            LibraryActionRequest::app(LibraryAction::Delete, "nd-2", "alice")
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
                .apply(LibraryActionRequest::app(LibraryAction::Delete, "nd-3", "alice"))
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
        .apply(LibraryActionRequest::app(LibraryAction::Delete, "nd-1", "alice"))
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
        .apply(LibraryActionRequest::app(LibraryAction::Keep, "nd-1", "alice"))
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
                    LibraryActionRequest::app(LibraryAction::Delete, "nd-1", "alice")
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

    let mut req_a = LibraryActionRequest::app(LibraryAction::WrongSong, "nd-1", "alice")
        .with_credential(Some(cred_alice.clone()));
    {
        let calls_a = Arc::clone(&calls_a);
        req_a.on_replacement_queued = Some(Arc::new(move |_, _| {
            calls_a.fetch_add(1, AtomicOrdering::SeqCst);
        }));
    }
    let mut req_b =
        LibraryActionRequest::app(LibraryAction::WrongSong, "nd-1", "bob").with_credential(Some(cred_bob));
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
            policies: Vec::new(),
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
        .apply(LibraryActionRequest::app(LibraryAction::Delete, "nd-1", "alice"))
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

/// A song Lidarr keeps is never deleted or replaced by an action, and the answer says why.
#[tokio::test]
async fn an_action_on_a_song_lidarr_keeps_leaves_it_and_says_so() {
    struct KeepsAll;
    impl crate::services::gate::FileKeeper for KeepsAll {
        fn watches(&self) -> bool {
            true
        }
        fn keeps(&self, _: &Path) -> Option<&'static str> {
            Some(crate::services::lidarr::LIDARR_KEEPS)
        }
        fn made(&self, _: &Path) {}
        fn gone(&self, _: &Path) {}
    }

    let fx = PressFixture::new(PressFixture::fast_gate_settings()).await;
    fx.gate.gate.set_file_keeper(Arc::new(KeepsAll));
    for action in [
        LibraryAction::Delete,
        LibraryAction::WrongSong,
        LibraryAction::BetterQuality,
    ] {
        let outcome = fx
            .executor
            .apply(LibraryActionRequest::app(action, "nd-1", "alice"))
            .await
            .expect("answered");
        assert_eq!(outcome.state, LibraryActionState::Skipped, "{action:?}");
        assert_eq!(outcome.code.as_deref(), Some(LibraryActionCodes::KEPT_ELSEWHERE));
        assert_eq!(
            outcome.detail.as_deref(),
            Some(crate::services::lidarr::LIDARR_KEEPS)
        );
    }
    assert!(fx.song_path.exists());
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
        LibraryActionRequest::app(LibraryAction::Delete, "nd-1", "alice").with_action_id("act-del-38");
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
            exec.apply(LibraryActionRequest::app(LibraryAction::Delete, "nd-1", "alice"))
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
        .apply(LibraryActionRequest::app(LibraryAction::WrongSong, "nd-1", "bob"))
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

impl PressFixture {
    async fn seeded(
        gate_settings: octo_core::settings::GateSettings,
        build_entries: impl FnOnce(&Path) -> Vec<LibraryActionEntry>,
        customize_actions: impl FnOnce(&mut LibraryActionSettings),
    ) -> Self {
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
        let entries = build_entries(&song_path);
        let journal_path = dir.path().join("library-actions.json");
        if !entries.is_empty() {
            let text = octo_core::json::to_string(&entries);
            std::fs::write(&journal_path, text).expect("seed journal");
        }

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
            .with_priority(u8::MAX)
            .mount(&navidrome)
            .await;

        let save_seam = crate::services::library::library_action_journal::FlusherSaveSeam::new();
        let journal = Arc::new(LibraryActionJournal::with_path_and_seam(
            Some(journal_path),
            gate_settings.journal_tick(),
            gate_settings.config_watchdog(),
            Arc::clone(&save_seam),
        ));

        let mut library_actions = LibraryActionSettings {
            enabled: true,
            dry_run: false,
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
        };
        customize_actions(&mut library_actions);
        let app_settings = AppSettings {
            gate: gate_settings,
            subsonic: SubsonicSettings {
                url: Some(navidrome.uri()),
                admin_username: Some("admin".into()),
                admin_password: Some("pw".into()),
                auto_detect_download_path: false,
                ..Default::default()
            },
            library_actions,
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
}

fn user_credential(user: &str, password: &str) -> SubsonicCredential {
    let pairs = [
        ("u".to_string(), user.to_string()),
        ("p".to_string(), password.to_string()),
    ];
    SubsonicCredential::from(pairs.iter().map(|(k, v)| (k, v))).expect("test credential")
}

fn seeded_pending(
    action: LibraryAction,
    song_id: &str,
    key: &str,
    action_id: Option<&str>,
    asker: &str,
) -> LibraryActionEntry {
    LibraryActionEntry {
        key: key.to_string(),
        action,
        navidrome_id: song_id.to_string(),
        username: asker.to_string(),
        asker: asker.to_string(),
        title: "Track".to_string(),
        artist: "Artist".to_string(),
        album: "Album".to_string(),
        state: StoredActionState::Pending,
        at_utc: Utc::now(),
        action_id: action_id.map(str::to_string),
        ..LibraryActionEntry::default()
    }
}

#[tokio::test]
async fn adoption_at_new_forgets_unpromised_settles_refused_and_opens_promised_and_legacy_entries() {
    let dir = tempfile::tempdir().expect("temp dir");
    let song_path = dir.path().join("Artist - Legacy.flac");
    std::fs::write(&song_path, vec![0x66u8; 4096]).expect("legacy song");
    let legacy_path = crate::services::library::library_action_test_support::slash_root(&song_path);

    let unpromised = seeded_pending(
        LibraryAction::Delete,
        "nd-unpromised",
        "Delete|nd-unpromised|open:act-unpromised",
        Some("act-unpromised"),
        "alice",
    );
    let mut refused = seeded_pending(
        LibraryAction::Delete,
        "nd-refused",
        "Delete|nd-refused|open:act-refused",
        Some("act-refused"),
        "alice",
    );
    refused.promised = true;
    refused.refused = true;

    let mut promised = seeded_pending(
        LibraryAction::Delete,
        "nd-promised",
        "Delete|nd-promised|open:act-promised",
        Some("act-promised"),
        "alice",
    );
    promised.promised = true;

    let mut legacy = seeded_pending(
        LibraryAction::Delete,
        "nd-legacy",
        "Delete|nd-legacy|4096:12345",
        None,
        "alice",
    );
    legacy.source_path = Some(legacy_path.clone());

    let fx = PressFixture::seeded(
        PressFixture::fast_gate_settings(),
        |_| vec![unpromised, refused, promised, legacy],
        |_| {},
    )
    .await;

    // Right after `new`, before `start_runtime` runs:
    // 1. Unpromised action-id entry is forgotten with zero "no longer at" entries.
    let recent = fx.journal.recent(20);
    assert!(
        !recent.iter().any(|e| e.navidrome_id == "nd-unpromised"),
        "unpromised untouched entry must be forgotten in new: {recent:?}"
    );
    assert!(
        !recent
            .iter()
            .any(|e| e.detail.as_deref().unwrap_or("").contains("no longer at")),
        "unpromised entry must never produce 'no longer at': {recent:?}"
    );

    // 2. Refused entry (even with promised: true) is settled Failed immediately and never adopted.
    let refused_row = recent
        .iter()
        .find(|e| e.navidrome_id == "nd-refused")
        .expect("refused row present");
    assert_eq!(refused_row.state, StoredActionState::Failed);
    assert_eq!(refused_row.detail.as_deref(), Some(UNRECORDED_LINE));

    // 3. Promised and legacy entries are both open, seated in Joiners, and hold busy keys.
    assert_eq!(fx.journal.ledger().open_count(), 2);
    assert_eq!(fx.executor.joiners().len(), 2);
    assert!(
        fx.journal
            .ledger()
            .busy_contains(&BusyKey::Song("nd-promised".into()))
    );
    assert!(
        fx.journal
            .ledger()
            .busy_contains(&BusyKey::Song("nd-legacy".into()))
    );
    assert!(
        fx.journal
            .ledger()
            .busy_contains(&BusyKey::Path(get_full_path(&legacy_path)))
    );

    // 4. Legacy entry gained a newly minted action_id and a live press right after `new` joins it.
    let legacy_row = recent
        .iter()
        .find(|e| e.navidrome_id == "nd-legacy")
        .expect("legacy row");
    assert!(
        legacy_row
            .action_id
            .as_deref()
            .is_some_and(|id| id.starts_with("act-")),
        "legacy entry must receive minted action_id: {legacy_row:?}"
    );
    let started = fx
        .gate
        .gate
        .run_root(|mut u| {
            let exec = Arc::clone(&fx.executor);
            async move {
                exec.start_press(
                    &mut u,
                    LibraryActionRequest::app(LibraryAction::Delete, "nd-legacy", "alice"),
                )
                .await
                .expect("start_press")
            }
        })
        .await;
    match started {
        PressStarted::Live(live) => {
            assert!(
                live.joined,
                "press right after new must join adopted legacy entry"
            );
            assert_eq!(Some(live.id.as_str()), legacy_row.action_id.as_deref());
        }
        PressStarted::Immediate(other) => panic!("expected Live join, got {other:?}"),
    }

    // 5. Owned BusyGuard dropped on ActionDrivers frees its keys cleanly.
    let standalone_guard = fx
        .journal
        .take(&[BusyKey::Song("nd-driver-drop".into())])
        .expect("take free key");
    assert!(
        fx.journal
            .ledger()
            .busy_contains(&BusyKey::Song("nd-driver-drop".into()))
    );
    drop(standalone_guard);
    assert!(
        !fx.journal
            .ledger()
            .busy_contains(&BusyKey::Song("nd-driver-drop".into()))
    );

    fx.shutdown().await;
}

#[tokio::test]
async fn adopted_reconcile_on_closed_root_skips_no_longer_at_and_keeps_busy_keys_across_presses() {
    let mut promised_del = seeded_pending(
        LibraryAction::Delete,
        "nd-1",
        "Delete|nd-1|open:act-del-closed",
        Some("act-del-closed"),
        "alice",
    );
    promised_del.promised = true;

    let mut promised_rep = seeded_pending(
        LibraryAction::BetterQuality,
        "nd-2",
        "BetterQuality|nd-2|open:act-rep-closed",
        Some("act-rep-closed"),
        "alice",
    );
    promised_rep.promised = true;

    let fx = PressFixture::seeded(
        PressFixture::fast_gate_settings(),
        |_| vec![promised_del, promised_rep],
        |_| {},
    )
    .await;

    // Close the music root before starting startup adoption (simulating a bare mount).
    fx.gate
        .checker
        .set_wait(Target::MusicRoot, "bare mount offline", false);
    fx.executor.start_runtime();

    // Wait for `reconciled` while the root is closed, and for adopted workers to park.
    let reconciled = fx.journal.reconciled();
    fx.gate
        .gate
        .run_root(|mut u| async move {
            reconciled
                .wait_for(&mut u, |done| *done)
                .await
                .expect("reconciled");
        })
        .await;
    let _ = fx.sleeper.wait_next_sleep().await;

    // Zero "no longer at" writes on a closed root.
    assert!(
        !fx.journal
            .recent(10)
            .iter()
            .any(|e| e.detail.as_deref().unwrap_or("").contains("no longer at"))
    );

    // Pressing the exact same BetterQuality on nd-2 joins the adopted row (1 entry).
    let joined = fx
        .gate
        .gate
        .run_root(|mut u| {
            let exec = Arc::clone(&fx.executor);
            async move {
                exec.start_press(
                    &mut u,
                    LibraryActionRequest::app(LibraryAction::BetterQuality, "nd-2", "alice"),
                )
                .await
                .expect("join")
            }
        })
        .await;
    match joined {
        PressStarted::Live(live) => {
            assert!(live.joined);
            assert_eq!(live.id.as_str(), "act-rep-closed");
        }
        PressStarted::Immediate(other) => panic!("expected joined live action, got {other:?}"),
    }

    // Pressing a different action (Delete) on nd-2 meets the Song busy key, and a third action
    // (WrongSong) STILL meets it because busy keys are test-and-take.
    let busy_one = fx
        .executor
        .apply(LibraryActionRequest::app(LibraryAction::Delete, "nd-2", "bob"))
        .await
        .expect("busy 1");
    assert_eq!(busy_one.state, LibraryActionState::Skipped);
    assert_eq!(busy_one.detail.as_deref(), Some(LibraryActionExecutor::BUSY_TEXT));

    let busy_two = fx
        .executor
        .apply(LibraryActionRequest::app(LibraryAction::WrongSong, "nd-2", "bob"))
        .await
        .expect("busy 2");
    assert_eq!(busy_two.state, LibraryActionState::Skipped);
    assert_eq!(busy_two.detail.as_deref(), Some(LibraryActionExecutor::BUSY_TEXT));
    assert!(fx.journal.ledger().busy_contains(&BusyKey::Song("nd-2".into())));

    // Reopen the music root: the promised Delete on nd-1 runs once after the gate passes.
    fx.gate.checker.set_pass(Target::MusicRoot);
    assert!(fx.sleeper.release_one());
    until(|| {
        !fx.song_path.exists()
            && fx
                .journal
                .recent(10)
                .iter()
                .any(|e| e.navidrome_id == "nd-1" && e.state == StoredActionState::Applied)
    })
    .await;

    fx.shutdown().await;
}

#[tokio::test]
async fn startup_reconcile_publishes_reconciled_while_root_held_and_skips_open_entries_in_reconcile_named() {
    let mut promised_rep = seeded_pending(
        LibraryAction::BetterQuality,
        "nd-rep",
        "BetterQuality|nd-rep|open:act-rep-held",
        Some("act-rep-held"),
        "alice",
    );
    promised_rep.promised = true;

    let mut waiting_del = seeded_pending(
        LibraryAction::Delete,
        "nd-1",
        "Delete|nd-1|open:act-del-waiting",
        Some("act-del-waiting"),
        "alice",
    );
    waiting_del.waiting_for_folder = Some(Target::MusicRoot);

    let keep_marks_key = format!("Delete|nd-km|{KEEP_MARKS_MARK}100");
    let keep_marks_entry = seeded_pending(LibraryAction::Delete, "nd-km", &keep_marks_key, None, "alice");

    let fx = PressFixture::seeded(
        PressFixture::fast_gate_settings(),
        |_| vec![promised_rep, waiting_del, keep_marks_entry],
        |_| {},
    )
    .await;

    let hold = fx.gate.checker.hold_next(Target::MusicRoot);
    fx.executor.start_runtime();

    // `reconciled` turns true while the music root check is still held.
    let reconciled = fx.journal.reconciled();
    fx.gate
        .gate
        .run_root(|mut u| async move {
            reconciled
                .wait_for(&mut u, |done| *done)
                .await
                .expect("reconciled");
        })
        .await;
    hold.wait_entered().await;

    // `reconcile_named` skips open entries and settles only the keep-marks entry.
    let settled = fx.journal.reconcile_named(&[
        "BetterQuality|nd-rep|open:act-rep-held".into(),
        keep_marks_key.clone(),
    ]);
    assert_eq!(settled, 1);
    let rep_row = fx
        .journal
        .recent(10)
        .into_iter()
        .find(|e| e.action_id.as_deref() == Some("act-rep-held"))
        .expect("rep entry still present");
    assert_eq!(rep_row.state, StoredActionState::Pending);

    // A sweep press of nd-rep after `reconciled` joins the open adopted entry.
    let joined = fx
        .gate
        .gate
        .run_root(|mut u| {
            let exec = Arc::clone(&fx.executor);
            async move {
                exec.start_press(
                    &mut u,
                    LibraryActionRequest::app(LibraryAction::BetterQuality, "nd-rep", "alice"),
                )
                .await
                .expect("sweep join")
            }
        })
        .await;
    match joined {
        PressStarted::Live(live) => {
            assert!(live.joined);
            assert_eq!(live.id.as_str(), "act-rep-held");
        }
        PressStarted::Immediate(other) => panic!("expected joined live action, got {other:?}"),
    }

    // Release root check: waiting Delete on nd-1 completes once.
    fx.gate.checker.set_pass(Target::MusicRoot);
    hold.release();
    until(|| {
        !fx.song_path.exists()
            && fx
                .journal
                .recent(10)
                .iter()
                .any(|e| e.navidrome_id == "nd-1" && e.state == StoredActionState::Applied)
    })
    .await;

    fx.shutdown().await;
}

#[tokio::test]
async fn live_press_joins_loaded_fingerprint_pending_entry_and_reruns_to_applied_without_failed_writes() {
    let fx = PressFixture::seeded(
        PressFixture::fast_gate_settings(),
        |song_path| {
            let mut legacy = seeded_pending(
                LibraryAction::Delete,
                "nd-1",
                "Delete|nd-1|4096:999999",
                None,
                "alice",
            );
            legacy.source_path = Some(crate::services::library::library_action_test_support::slash_root(
                song_path,
            ));
            vec![legacy]
        },
        |_| {},
    )
    .await;

    let hold = fx.gate.checker.hold_next(Target::MusicRoot);
    fx.executor.start_runtime();
    hold.wait_entered().await;

    // Live HTTP Delete joins the loaded entry and returns Pending at patience.
    let http_task = {
        let exec = Arc::clone(&fx.executor);
        let gate = Arc::clone(&fx.gate.gate);
        tokio::spawn(async move {
            gate.run_root(|mut u| async move {
                exec.start_http(
                    &mut u,
                    LibraryActionRequest::app(LibraryAction::Delete, "nd-1", "alice")
                        .with_patience(Some(Duration::from_millis(50))),
                )
                .await
                .expect("http pending")
            })
            .await
        })
    };
    let _ = fx.timer_seam.wait_armed("patience").await;
    assert!(fx.timer_seam.fire_label("patience"));
    let pending = http_task.await.expect("http task");
    assert_eq!(pending.state, LibraryActionState::Pending);
    assert_eq!(fx.journal.recent(10).len(), 1);

    // Reopen root: worker 1 sees nothing happened + rerun == true -> worker 2 deletes once.
    fx.gate.checker.set_pass(Target::MusicRoot);
    hold.release();
    until(|| {
        !fx.song_path.exists()
            && fx
                .journal
                .recent(10)
                .iter()
                .any(|e| e.navidrome_id == "nd-1" && e.state == StoredActionState::Applied)
    })
    .await;
    let entries = fx.journal.recent(10);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].state, StoredActionState::Applied);

    fx.shutdown().await;
}

#[tokio::test]
async fn adopted_rerun_extends_busy_guard_for_same_path_and_swaps_for_moved_path() {
    use futures::FutureExt;

    // Part A: promised Delete with source_path `p` where file is still at `p`.
    let fx = PressFixture::seeded(
        PressFixture::fast_gate_settings(),
        |song_path| {
            let mut same_entry = seeded_pending(
                LibraryAction::Delete,
                "nd-1",
                "Delete|nd-1|4096:100",
                Some("act-same-path"),
                "alice",
            );
            same_entry.promised = true;
            same_entry.source_path = Some(crate::services::library::library_action_test_support::slash_root(
                song_path,
            ));
            vec![same_entry]
        },
        |_| {},
    )
    .await;
    fx.executor.start_runtime();

    until(|| {
        !fx.song_path.exists()
            && fx.journal.recent(10).iter().any(|e| {
                e.action_id.as_deref() == Some("act-same-path") && e.state == StoredActionState::Applied
            })
    })
    .await;
    fx.shutdown().await;

    // Part B: promised Delete with source_path `old_p`, file moved to `q` before restart.
    let mut moved_entry = seeded_pending(
        LibraryAction::Delete,
        "nd-2",
        "Delete|nd-2|4096:200",
        Some("act-moved-path"),
        "alice",
    );
    moved_entry.promised = true;
    moved_entry.source_path = Some("/music/old/Moved.flac".to_string());

    let fx = PressFixture::seeded(PressFixture::fast_gate_settings(), |_| vec![moved_entry], |_| {}).await;
    let q_file = fx.music_root.join("Moved - Track.flac");
    std::fs::write(&q_file, vec![0x77u8; 4096]).expect("write q");
    let old_p = get_full_path("/music/old/Moved.flac");
    let real_q = get_full_path(&crate::services::library::library_action_test_support::slash_root(&q_file));
    fx.mount_song("nd-2", "Moved - Track.flac", "Moved").await;

    // Observe busy set right after worker 2 passes Touched: Path(old_p) replaced by Path(real_q).
    let observed_swap = Arc::new(AtomicBool::new(false));
    {
        let journal = Arc::clone(&fx.journal);
        let observed = Arc::clone(&observed_swap);
        let old_p = old_p.clone();
        let real_q = real_q.clone();
        fx.executor.configure(move |seams| {
            seams.stage_hook = Some(Arc::new(move |stage: &str| {
                let journal = Arc::clone(&journal);
                let observed = Arc::clone(&observed);
                let old_p = old_p.clone();
                let real_q = real_q.clone();
                let hit = stage == "worker_after_touch";
                async move {
                    if hit {
                        let ledger = journal.ledger();
                        let ok = ledger.busy_contains(&BusyKey::Song("nd-2".into()))
                            && ledger.busy_contains(&BusyKey::Path(real_q))
                            && !ledger.busy_contains(&BusyKey::Path(old_p));
                        observed.store(ok, Ordering::SeqCst);
                    }
                }
                .boxed()
            }));
        });
    }

    assert!(fx.journal.ledger().busy_contains(&BusyKey::Path(old_p)));
    fx.executor.start_runtime();

    until(|| {
        !q_file.exists()
            && fx.journal.recent(10).iter().any(|e| {
                e.action_id.as_deref() == Some("act-moved-path") && e.state == StoredActionState::Applied
            })
    })
    .await;
    assert!(
        observed_swap.load(Ordering::SeqCst),
        "extend must swap old Path(p) to Path(q) in one hold while keeping Song(nd-2)"
    );

    fx.shutdown().await;
}

#[tokio::test]
async fn adopted_rerun_rebuilds_request_checks_gates_honors_by_person_and_copy_and_picked_id() {
    // 1. Rebuild unit check: copy, picked_id, by_person, and Shown(None).
    let mut entry = seeded_pending(
        LibraryAction::WrongVersion,
        "nd-pick",
        "WrongVersion|nd-pick|open:act-pick",
        Some("act-pick"),
        "alice",
    );
    entry.username = String::new();
    entry.copy = true;
    entry.by_person = true;
    entry.picked = true;
    entry.picked_id = Some("slsk:peer1:track.flac".to_string());
    let actions = LibraryActionSettings::default();
    let rebuilt = rebuild_rerun_request(&entry, &|asker: &str| adopted_run_policy(asker, &actions));
    assert_eq!(rebuilt.username, "alice");
    assert_eq!(rebuilt.journal_name, JournalName::Shown(None));
    assert!(rebuilt.only_a_copy);
    assert!(rebuilt.by_person);
    assert!(rebuilt.picked);
    assert_eq!(rebuilt.picked_id.as_deref(), Some("slsk:peer1:track.flac"));
    assert!(rebuilt.credential.is_none());
    assert!(rebuilt.patience.is_none());

    // 2. Adopted hidden-asker allowlist refusal with joiner carol: detail is ASKER_NOT_ALLOWED.
    let mut hidden_del = seeded_pending(
        LibraryAction::Delete,
        "nd-1",
        "Delete|nd-1|open:act-hidden-asker",
        Some("act-hidden-asker"),
        "alice",
    );
    hidden_del.username = String::new();
    hidden_del.promised = true;
    let fx = PressFixture::seeded(
        PressFixture::fast_gate_settings(),
        |_| vec![hidden_del],
        |settings| {
            settings.allowed_users = vec!["bob".into()];
        },
    )
    .await;
    // Push non-allowed joiner `carol` into seat before start_runtime: refusal still names neither.
    fx.executor.joiners().insert_fresh(
        ActionKey::new("act-hidden-asker".into()),
        JoinerSeat {
            names: vec!["alice".into(), "carol".into()],
            policies: Vec::new(),
            credential: None,
            listeners: Vec::new(),
            queued: None,
            sealed: false,
        },
    );
    fx.executor.start_runtime();
    until(|| {
        fx.journal.recent(10).iter().any(|e| {
            e.action_id.as_deref() == Some("act-hidden-asker") && e.state == StoredActionState::Skipped
        })
    })
    .await;
    let refused = fx
        .journal
        .recent(10)
        .into_iter()
        .find(|e| e.action_id.as_deref() == Some("act-hidden-asker"))
        .expect("refused entry");
    assert_eq!(
        refused.detail.as_deref(),
        Some(LibraryActionExecutor::ASKER_NOT_ALLOWED)
    );
    assert!(fx.song_path.exists());
    fx.shutdown().await;

    // 3. Delete disabled before restart: promised Delete refuses with disabled line, while
    //    past-the-touch Delete (already quarantined) still settles Applied with zero gate refusals.
    let mut disabled_del = seeded_pending(
        LibraryAction::Delete,
        "nd-1",
        "Delete|nd-1|open:act-disabled-del",
        Some("act-disabled-del"),
        "alice",
    );
    disabled_del.promised = true;
    let fx = PressFixture::seeded(
        PressFixture::fast_gate_settings(),
        |_| vec![disabled_del],
        |settings| {
            for def in &mut settings.actions {
                if def.action == LibraryAction::Delete {
                    def.enabled = false;
                }
            }
        },
    )
    .await;
    fx.executor.start_runtime();
    until(|| {
        fx.journal.recent(10).iter().any(|e| {
            e.action_id.as_deref() == Some("act-disabled-del") && e.state == StoredActionState::Skipped
        })
    })
    .await;
    let disabled_row = fx
        .journal
        .recent(10)
        .into_iter()
        .find(|e| e.action_id.as_deref() == Some("act-disabled-del"))
        .expect("disabled row");
    assert_eq!(disabled_row.detail.as_deref(), Some("Delete is not enabled."));
    assert!(fx.song_path.exists());
    fx.shutdown().await;

    // 4. Library actions turned off: promised BetterQuality refuses with off line.
    let mut off_bq = seeded_pending(
        LibraryAction::BetterQuality,
        "nd-1",
        "BetterQuality|nd-1|open:act-off-bq",
        Some("act-off-bq"),
        "alice",
    );
    off_bq.promised = true;
    let fx = PressFixture::seeded(
        PressFixture::fast_gate_settings(),
        |_| vec![off_bq],
        |settings| {
            settings.enabled = false;
        },
    )
    .await;
    fx.executor.start_runtime();
    until(|| {
        fx.journal
            .recent(10)
            .iter()
            .any(|e| e.action_id.as_deref() == Some("act-off-bq") && e.state == StoredActionState::Skipped)
    })
    .await;
    let off_row = fx
        .journal
        .recent(10)
        .into_iter()
        .find(|e| e.action_id.as_deref() == Some("act-off-bq"))
        .expect("off row");
    assert_eq!(off_row.detail.as_deref(), Some("Library actions are off."));
    fx.shutdown().await;

    // 5. Adopted duplicate-copy Delete (`copy: true`) re-runs, preserves `copy: true` and copy
    //    detail, and does NOT block future requests (`is_never_requested == false`).
    let mut copy_del = seeded_pending(
        LibraryAction::Delete,
        "nd-1",
        "Delete|nd-1|open:act-copy-del",
        Some("act-copy-del"),
        "alice",
    );
    copy_del.promised = true;
    copy_del.copy = true;
    let fx = PressFixture::seeded(PressFixture::fast_gate_settings(), |_| vec![copy_del], |_| {}).await;
    fx.executor.start_runtime();
    until(|| {
        !fx.song_path.exists()
            && fx.journal.recent(10).iter().any(|e| {
                e.action_id.as_deref() == Some("act-copy-del") && e.state == StoredActionState::Applied
            })
    })
    .await;
    let copy_row = fx
        .journal
        .recent(10)
        .into_iter()
        .find(|e| e.action_id.as_deref() == Some("act-copy-del"))
        .expect("copy row");
    assert!(copy_row.copy);
    assert_eq!(
        copy_row.detail.as_deref(),
        Some("Removed this copy. The song stays in the library.")
    );
    assert!(!fx.journal.is_never_requested(Some("Artist"), Some("Track")));
    fx.shutdown().await;

    // 6. Adopted Find songs pick preserves `picked_id` in its `OpenKey` so a live press of the
    //    same pick joins it.
    let mut pick_entry = seeded_pending(
        LibraryAction::WrongVersion,
        "nd-1",
        "WrongVersion|nd-1|open:act-pick-join",
        Some("act-pick-join"),
        "alice",
    );
    pick_entry.promised = true;
    pick_entry.picked = true;
    pick_entry.picked_id = Some("slsk:peer9:track.flac".into());
    let fx = PressFixture::seeded(PressFixture::fast_gate_settings(), |_| vec![pick_entry], |_| {}).await;
    let joined = fx
        .gate
        .gate
        .run_root(|mut u| {
            let exec = Arc::clone(&fx.executor);
            async move {
                let mut req = LibraryActionRequest::app(LibraryAction::WrongVersion, "nd-1", "alice")
                    .with_picked_id(Some("slsk:peer9:track.flac".into()));
                req.picked = true;
                exec.start_press(&mut u, req).await.expect("join pick")
            }
        })
        .await;
    match joined {
        PressStarted::Live(live) => {
            assert!(live.joined);
            assert_eq!(live.id.as_str(), "act-pick-join");
        }
        PressStarted::Immediate(other) => panic!("expected joined pick, got {other:?}"),
    }
    fx.shutdown().await;
}

#[tokio::test]
async fn restart_recovery_finds_quarantine_by_action_id_and_reveal_by_revealing_to_and_restores_unrevealed() {
    // 1. Delete moved to quarantine before its Quarantined journal save landed -> recovered via
    //    manifest `action_id` and settled Applied even when Delete is disabled.
    let fx = PressFixture::seeded(
        PressFixture::fast_gate_settings(),
        |_| Vec::new(),
        |settings| {
            for def in &mut settings.actions {
                if def.action == LibraryAction::Delete {
                    def.enabled = false;
                }
            }
        },
    )
    .await;
    let music_root_str = crate::services::library::library_action_test_support::slash_root(&fx.music_root);
    let song_str = crate::services::library::library_action_test_support::slash_root(&fx.song_path);
    let resolved = ResolvedSongFile {
        navidrome_id: "nd-1".into(),
        absolute_path: song_str.clone(),
        size_bytes: 4096,
        title: "Track".into(),
        artist: "Artist".into(),
        album: "Album".into(),
        suffix: "flac".into(),
        album_artist: None,
        duration_seconds: Some(180),
        source: PathSource::NativeApi,
        raw_path: None,
        library_id: None,
    };
    let mut unlocked = fx.gate.mint_unlocked();
    let pass = match fx
        .gate
        .gate
        .point_one(
            &mut unlocked,
            TargetSet::music_root(),
            &crate::services::gate::GateCancel::none(),
        )
        .await
    {
        crate::services::gate::PointOneOutcome::Pass(p) => p.into_passes(),
        other => panic!("expected pass, got {other:?}"),
    };
    let moved = fx
        .executor
        .quarantine()
        .move_file_with_sidecars_with_pass(
            &pass,
            &resolved,
            &music_root_str,
            LibraryAction::Delete,
            "alice",
            true,
            Some("act-del-manifest"),
        )
        .expect("quarantined");
    assert!(moved.moved);
    let qpath = moved.quarantine_path.expect("qpath");
    assert!(!fx.song_path.exists());

    // Persist an entry with source_path + action_id but quarantine_path == None, then restart.
    let mut del_entry = seeded_pending(
        LibraryAction::Delete,
        "nd-1",
        "Delete|nd-1|4096:111",
        Some("act-del-manifest"),
        "alice",
    );
    del_entry.source_path = Some(song_str.clone());
    fx.journal.record(del_entry);
    assert!(fx.journal.flush());
    let journal_path = fx.journal.path().expect("path").to_path_buf();
    fx.shutdown().await;

    let reloaded_journal = Arc::new(LibraryActionJournal::with_path(Some(journal_path)));
    let restarted = executor(
        &fx.gate.settings,
        Extras {
            journal: Some(Arc::clone(&reloaded_journal)),
            ..Default::default()
        },
    );
    restarted.set_gate_parts(fx.gate.parts());
    let drivers2 = Arc::new(ActionDrivers::start().expect("drivers2"));
    restarted.set_action_drivers(Arc::clone(&drivers2));
    restarted.start_runtime();

    until(|| {
        reloaded_journal.recent(10).iter().any(|e| {
            e.action_id.as_deref() == Some("act-del-manifest")
                && e.state == StoredActionState::Applied
                && e.quarantine_path.as_deref() == Some(qpath.as_str())
        })
    })
    .await;
    assert!(!fx.song_path.exists());
    drivers2.shutdown();
    restarted.shutdown_supervisors().await;
    reloaded_journal.shutdown();

    // 2. Replacement with `revealing_to` naming an existing file -> settles Applied, original
    //    stays in trash, zero restores.
    let fx2 = PressFixture::seeded(PressFixture::fast_gate_settings(), |_| Vec::new(), |_| {}).await;
    let root2 = crate::services::library::library_action_test_support::slash_root(&fx2.music_root);
    let song2 = crate::services::library::library_action_test_support::slash_root(&fx2.song_path);
    let resolved2 = ResolvedSongFile {
        navidrome_id: "nd-1".into(),
        absolute_path: song2.clone(),
        size_bytes: 4096,
        title: "Track".into(),
        artist: "Artist".into(),
        album: "Album".into(),
        suffix: "flac".into(),
        album_artist: None,
        duration_seconds: Some(180),
        source: PathSource::NativeApi,
        raw_path: None,
        library_id: None,
    };
    let mut u2 = fx2.gate.mint_unlocked();
    let pass2 = match fx2
        .gate
        .gate
        .point_one(
            &mut u2,
            TargetSet::music_root(),
            &crate::services::gate::GateCancel::none(),
        )
        .await
    {
        crate::services::gate::PointOneOutcome::Pass(p) => p.into_passes(),
        other => panic!("expected pass2, got {other:?}"),
    };
    let moved2 = fx2
        .executor
        .quarantine()
        .move_file_with_pass(
            &pass2,
            &resolved2,
            &root2,
            LibraryAction::BetterQuality,
            "alice",
            Some("act-rev-present"),
        )
        .expect("moved2");
    let q2 = moved2.quarantine_path.expect("q2");
    let new_file = fx2.music_root.join("Artist - Track (Lossless).flac");
    std::fs::write(&new_file, vec![0x88u8; 8192]).expect("revealed file");
    let new_str = crate::services::library::library_action_test_support::slash_root(&new_file);
    fx2.executor
        .quarantine()
        .write_revealing_to_with_pass(&pass2, &q2, &new_str)
        .expect("stamp revealing_to");

    let mut rep_entry = seeded_pending(
        LibraryAction::BetterQuality,
        "nd-1",
        "BetterQuality|nd-1|4096:222",
        Some("act-rev-present"),
        "alice",
    );
    rep_entry.source_path = Some(song2.clone());
    rep_entry.quarantine_path = Some(q2.clone());
    fx2.journal.record(rep_entry);
    assert!(fx2.journal.flush());
    let jpath2 = fx2.journal.path().expect("jpath2").to_path_buf();
    fx2.shutdown().await;

    let restores = Arc::new(AtomicUsize::new(0));
    let j2 = Arc::new(LibraryActionJournal::with_path(Some(jpath2)));
    let exec2 = executor(
        &fx2.gate.settings,
        Extras {
            journal: Some(Arc::clone(&j2)),
            ..Default::default()
        },
    );
    exec2.set_gate_parts(fx2.gate.parts());
    let d2 = Arc::new(ActionDrivers::start().expect("d2"));
    exec2.set_action_drivers(Arc::clone(&d2));
    {
        let restores = Arc::clone(&restores);
        exec2.configure(move |seams| {
            seams.on_restore = Some(Arc::new(move |_| {
                restores.fetch_add(1, AtomicOrdering::SeqCst);
            }));
        });
    }
    exec2.start_runtime();

    until(|| {
        j2.recent(10).iter().any(|e| {
            e.action_id.as_deref() == Some("act-rev-present")
                && e.state == StoredActionState::Applied
                && e.revealed_path.as_deref() == Some(new_str.as_str())
        })
    })
    .await;
    assert_eq!(restores.load(AtomicOrdering::SeqCst), 0);
    assert!(Path::new(&q2).exists(), "original stays in trash");
    d2.shutdown();
    exec2.shutdown_supervisors().await;
    j2.shutdown();

    // 3. Replacement with `revealing_to` naming a missing file -> original is restored cleanly.
    let fx3 = PressFixture::seeded(PressFixture::fast_gate_settings(), |_| Vec::new(), |_| {}).await;
    let root3 = crate::services::library::library_action_test_support::slash_root(&fx3.music_root);
    let song3 = crate::services::library::library_action_test_support::slash_root(&fx3.song_path);
    let resolved3 = ResolvedSongFile {
        navidrome_id: "nd-1".into(),
        absolute_path: song3.clone(),
        size_bytes: 4096,
        title: "Track".into(),
        artist: "Artist".into(),
        album: "Album".into(),
        suffix: "flac".into(),
        album_artist: None,
        duration_seconds: Some(180),
        source: PathSource::NativeApi,
        raw_path: None,
        library_id: None,
    };
    let mut u3 = fx3.gate.mint_unlocked();
    let pass3 = match fx3
        .gate
        .gate
        .point_one(
            &mut u3,
            TargetSet::music_root(),
            &crate::services::gate::GateCancel::none(),
        )
        .await
    {
        crate::services::gate::PointOneOutcome::Pass(p) => p.into_passes(),
        other => panic!("expected pass3, got {other:?}"),
    };
    let moved3 = fx3
        .executor
        .quarantine()
        .move_file_with_pass(
            &pass3,
            &resolved3,
            &root3,
            LibraryAction::BetterQuality,
            "alice",
            Some("act-rev-missing"),
        )
        .expect("moved3");
    let q3 = moved3.quarantine_path.expect("q3");
    let missing_target = format!("{root3}/never-landed.flac");
    fx3.executor
        .quarantine()
        .write_revealing_to_with_pass(&pass3, &q3, &missing_target)
        .expect("stamp missing revealing_to");
    assert!(!fx3.song_path.exists());

    let mut unrev_entry = seeded_pending(
        LibraryAction::BetterQuality,
        "nd-1",
        "BetterQuality|nd-1|4096:333",
        Some("act-rev-missing"),
        "alice",
    );
    unrev_entry.source_path = Some(song3);
    unrev_entry.quarantine_path = Some(q3);
    fx3.journal.record(unrev_entry);
    assert!(fx3.journal.flush());
    let jpath3 = fx3.journal.path().expect("jpath3").to_path_buf();
    fx3.shutdown().await;

    let j3 = Arc::new(LibraryActionJournal::with_path(Some(jpath3)));
    let exec3 = executor(
        &fx3.gate.settings,
        Extras {
            journal: Some(Arc::clone(&j3)),
            ..Default::default()
        },
    );
    exec3.set_gate_parts(fx3.gate.parts());
    let d3 = Arc::new(ActionDrivers::start().expect("d3"));
    exec3.set_action_drivers(Arc::clone(&d3));
    exec3.start_runtime();

    until(|| {
        fx3.song_path.exists()
            && j3.recent(10).iter().any(|e| {
                e.action_id.as_deref() == Some("act-rev-missing")
                    && e.state == StoredActionState::Failed
                    && e.detail
                        .as_deref()
                        .unwrap_or("")
                        .contains("The original was put back.")
            })
    })
    .await;
    d3.shutdown();
    exec3.shutdown_supervisors().await;
    j3.shutdown();

    // 4. Delete whose `Quarantined` save fails (`NotSaved`) puts the file back and ends Failed.
    let fx4 = PressFixture::new(PressFixture::fast_gate_settings()).await;
    let fail_on_quarantined = Arc::clone(&fx4.save_seam);
    fx4.executor.configure(move |seams| {
        seams.event_send = Some(Arc::new(move |inbox, msg| {
            if matches!(
                &msg,
                DriverMsg::Event {
                    event: ActionEvent::Record {
                        record: RecordEdit::Quarantined(_),
                        ..
                    },
                    ..
                }
            ) {
                fail_on_quarantined.fail_before_rename(true);
            }
            let _ = inbox.send(msg);
            true
        }));
    });
    let outcome4 = fx4
        .executor
        .apply(LibraryActionRequest::app(LibraryAction::Delete, "nd-1", "alice"))
        .await
        .expect("delete put back");
    assert_eq!(outcome4.state, LibraryActionState::Failed);
    assert_eq!(
        outcome4.detail.as_deref(),
        Some("Could not write the action journal, so the file was put back.")
    );
    assert!(fx4.song_path.exists());
    fx4.shutdown().await;
}

#[tokio::test]
async fn joiners_listeners_preserve_earlier_listeners_call_late_joiners_and_bump_asks_concurrently() {
    let joiners = Arc::new(Joiners::default());
    let act_id = ActionKey::new("act-listeners".into());
    let l0_calls = Arc::new(AtomicUsize::new(0));
    let l1_calls = Arc::new(AtomicUsize::new(0));
    let l3_calls = Arc::new(AtomicUsize::new(0));

    let l0: OnReplacementQueued = {
        let c = Arc::clone(&l0_calls);
        Arc::new(move |provider, id| {
            assert_eq!(provider, "soulseek");
            assert_eq!(id, "dl-shared");
            c.fetch_add(1, AtomicOrdering::SeqCst);
        })
    };
    joiners.insert_fresh(
        act_id.clone(),
        JoinerSeat {
            names: vec!["alice".into()],
            policies: Vec::new(),
            credential: None,
            listeners: vec![l0],
            queued: None,
            sealed: false,
        },
    );

    // Joiner 1 adds listener 1; joiner 2 adds None (must NOT clear listener 0 or 1).
    let l1: OnReplacementQueued = {
        let c = Arc::clone(&l1_calls);
        Arc::new(move |provider, id| {
            assert_eq!(provider, "soulseek");
            assert_eq!(id, "dl-shared");
            c.fetch_add(1, AtomicOrdering::SeqCst);
        })
    };
    let j1 = ActionKey::new("act-j1".into());
    joiners.insert_fresh(
        j1.clone(),
        JoinerSeat {
            names: vec!["bob".into()],
            policies: Vec::new(),
            credential: None,
            listeners: vec![l1],
            queued: None,
            sealed: false,
        },
    );
    assert!(matches!(joiners.merge_joiner(&j1, &act_id), JoinMerge::Joined));

    let j2 = ActionKey::new("act-j2".into());
    joiners.insert_fresh(
        j2.clone(),
        JoinerSeat {
            names: vec!["carol".into()],
            policies: Vec::new(),
            credential: None,
            listeners: Vec::new(),
            queued: None,
            sealed: false,
        },
    );
    assert!(matches!(joiners.merge_joiner(&j2, &act_id), JoinMerge::Joined));

    let listeners = joiners.record_queued(
        &act_id,
        QueuedActionDownload {
            provider: "soulseek".into(),
            id: "dl-shared".into(),
        },
    );
    fire_listeners(&listeners, "soulseek", "dl-shared");
    assert_eq!(l0_calls.load(AtomicOrdering::SeqCst), 1);
    assert_eq!(l1_calls.load(AtomicOrdering::SeqCst), 1);

    // Joiner 3 arrives AFTER `record_queued`: receives `JoinedAlreadyQueued` and fires once.
    let l3: OnReplacementQueued = {
        let c = Arc::clone(&l3_calls);
        Arc::new(move |provider, id| {
            assert_eq!(provider, "soulseek");
            assert_eq!(id, "dl-shared");
            c.fetch_add(1, AtomicOrdering::SeqCst);
        })
    };
    let j3 = ActionKey::new("act-j3".into());
    joiners.insert_fresh(
        j3.clone(),
        JoinerSeat {
            names: vec!["dave".into()],
            policies: Vec::new(),
            credential: None,
            listeners: vec![l3],
            queued: None,
            sealed: false,
        },
    );
    match joiners.merge_joiner(&j3, &act_id) {
        JoinMerge::JoinedAlreadyQueued { queued, listeners } => {
            fire_listeners(&listeners, &queued.provider, &queued.id);
        }
        _ => panic!("expected JoinedAlreadyQueued"),
    }
    assert_eq!(l3_calls.load(AtomicOrdering::SeqCst), 1);

    // Two concurrent `send_modify` bumps on `Asks` both count (joined == 2).
    let asks = Arc::new(RootSend::new(Asks::default()));
    let asks_rx = asks.subscribe();
    let t1 = tokio::spawn({
        let a = Arc::clone(&asks);
        async move { a.send_modify(|s| s.joined += 1) }
    });
    let t2 = tokio::spawn({
        let a = Arc::clone(&asks);
        async move { a.send_modify(|s| s.joined += 1) }
    });
    let _ = tokio::join!(t1, t2);
    assert_eq!(asks_rx.current().joined, 2);
}

#[tokio::test]
async fn two_adopted_entries_for_same_song_run_first_and_skip_second_and_guardless_rerun_logs_anomaly() {
    // Part A: Two promised entries for song nd-1: first takes Song(nd-1) and runs; second gets
    // guard == None and completes Skipped with BUSY_TEXT.
    let mut first = seeded_pending(
        LibraryAction::Delete,
        "nd-1",
        "Delete|nd-1|open:act-first-same",
        Some("act-first-same"),
        "alice",
    );
    first.promised = true;
    let mut second = seeded_pending(
        LibraryAction::BetterQuality,
        "nd-1",
        "BetterQuality|nd-1|open:act-second-same",
        Some("act-second-same"),
        "bob",
    );
    second.promised = true;

    let fx = PressFixture::seeded(
        PressFixture::fast_gate_settings(),
        |_| vec![first, second],
        |_| {},
    )
    .await;
    fx.executor.start_runtime();

    until(|| {
        let rows = fx.journal.recent(10);
        let first_done = rows.iter().any(|e| {
            e.action_id.as_deref() == Some("act-first-same") && e.state == StoredActionState::Applied
        });
        let second_done = rows.iter().any(|e| {
            e.action_id.as_deref() == Some("act-second-same")
                && e.state == StoredActionState::Skipped
                && e.detail.as_deref() == Some(LibraryActionExecutor::BUSY_TEXT)
        });
        first_done && second_done
    })
    .await;
    assert!(!fx.song_path.exists());
    fx.shutdown().await;

    // Part B: Second adopted entry has guard == None and a seam forces worker 1 to emit
    // Finish::Rerun anyway: driver completes Skipped with BUSY_LINE, 0 RerunAsked reach the desk,
    // and supervisor logs `RerunWithoutGuard`.
    let mut a = seeded_pending(
        LibraryAction::Delete,
        "nd-1",
        "Delete|nd-1|open:act-guard-a",
        Some("act-guard-a"),
        "alice",
    );
    a.promised = true;
    let mut b = seeded_pending(
        LibraryAction::BetterQuality,
        "nd-1",
        "BetterQuality|nd-1|open:act-guard-b",
        Some("act-guard-b"),
        "bob",
    );
    b.promised = true;

    let fx2 = PressFixture::seeded(PressFixture::fast_gate_settings(), |_| vec![a, b], |_| {}).await;
    let desk_for_b = Arc::new(AtomicUsize::new(0));
    {
        let desk_for_b = Arc::clone(&desk_for_b);
        fx2.executor.configure(move |seams| {
            seams.force_adopted_rerun = true;
            seams.on_rerun_asked = Some(Arc::new(move |id, _| {
                if id.as_str() == "act-guard-b" {
                    desk_for_b.fetch_add(1, AtomicOrdering::SeqCst);
                }
            }));
        });
    }
    fx2.executor.start_runtime();

    until(|| {
        fx2.journal.recent(10).iter().any(|e| {
            e.action_id.as_deref() == Some("act-guard-b")
                && e.state == StoredActionState::Skipped
                && e.detail.as_deref() == Some(BUSY_LINE)
        })
    })
    .await;
    assert_eq!(
        desk_for_b.load(AtomicOrdering::SeqCst),
        0,
        "guardless driver must never send RerunAsked to desk"
    );
    fx2.shutdown().await;
}

#[tokio::test]
async fn one_driver_from_restart_to_end_carries_joiner_credential_handles_slow_desk_and_sealed_retry() {
    use futures::FutureExt;
    use tokio::sync::Notify;

    // Part A (adoption gap + adopted queued starts None + first credential wins + slow desk
    // still answers promise asks):
    let mut adopted_entry = seeded_pending(
        LibraryAction::Delete,
        "nd-1",
        "Delete|nd-1|open:act-single-driver",
        Some("act-single-driver"),
        "alice",
    );
    adopted_entry.promised = true;
    adopted_entry.queued = Some(QueuedActionDownload {
        provider: "soulseek".into(),
        id: "old-pre-restart-id".into(),
    });

    let fx = PressFixture::seeded(
        PressFixture::fast_gate_settings(),
        |_| vec![adopted_entry],
        |_| {},
    )
    .await;

    let hold_start = Arc::new(Notify::new());
    let start_entered = Arc::new(Notify::new());
    let desk_entered = Arc::new(Notify::new());
    let release_desk = Arc::new(Notify::new());
    let rerun_count = Arc::new(AtomicUsize::new(0));
    let driver_starts = Arc::new(AtomicUsize::new(0));
    {
        let hold_start = Arc::clone(&hold_start);
        let start_entered = Arc::clone(&start_entered);
        let desk_entered = Arc::clone(&desk_entered);
        let release_desk = Arc::clone(&release_desk);
        let rerun_count = Arc::clone(&rerun_count);
        let driver_starts = Arc::clone(&driver_starts);
        fx.executor.configure(move |seams| {
            seams.stage_hook = Some(Arc::new(move |stage: &str| {
                let hold_start = Arc::clone(&hold_start);
                let start_entered = Arc::clone(&start_entered);
                let desk_entered = Arc::clone(&desk_entered);
                let release_desk = Arc::clone(&release_desk);
                let stage = stage.to_string();
                async move {
                    if stage == "before_start_adopted" {
                        start_entered.notify_one();
                        hold_start.notified().await;
                    } else if stage == "desk_turn_start" {
                        desk_entered.notify_one();
                        release_desk.notified().await;
                    }
                }
                .boxed()
            }));
            seams.on_rerun_asked = Some(Arc::new(move |_, _| {
                rerun_count.fetch_add(1, AtomicOrdering::SeqCst);
            }));
            seams.driver_start = Some(Arc::new(move |drivers, parts| {
                driver_starts.fetch_add(1, AtomicOrdering::SeqCst);
                Driver::start(drivers, parts)
            }));
        });
    }

    fx.executor.start_runtime();
    start_entered.notified().await;

    // Two joiners arrive BEFORE `start_adopted`: credential A wins, and neither hears the dead
    // pre-restart queued download id because adopted seats start with `queued: None`.
    let dead_listener_hits = Arc::new(AtomicUsize::new(0));
    let cred_a = user_credential("alice", "pw-a");
    let cred_b = user_credential("bob", "pw-b");

    let join1 = fx
        .gate
        .gate
        .run_root(|mut u| {
            let exec = Arc::clone(&fx.executor);
            let cred_a = cred_a.clone();
            let hits = Arc::clone(&dead_listener_hits);
            async move {
                let mut req = LibraryActionRequest::app(LibraryAction::Delete, "nd-1", "alice")
                    .with_credential(Some(cred_a));
                req.on_replacement_queued = Some(Arc::new(move |_, _| {
                    hits.fetch_add(1, AtomicOrdering::SeqCst);
                }));
                exec.start_press(&mut u, req).await.expect("join1")
            }
        })
        .await;
    let join1_live = match join1 {
        PressStarted::Live(live) => {
            assert!(live.joined);
            assert_eq!(live.id.as_str(), "act-single-driver");
            live
        }
        PressStarted::Immediate(other) => panic!("expected join1 Live, got {other:?}"),
    };
    assert_eq!(dead_listener_hits.load(AtomicOrdering::SeqCst), 0);

    let join2 = fx
        .gate
        .gate
        .run_root(|mut u| {
            let exec = Arc::clone(&fx.executor);
            let cred_b = cred_b.clone();
            async move {
                let req = LibraryActionRequest::app(LibraryAction::Delete, "nd-1", "bob")
                    .with_credential(Some(cred_b));
                exec.start_press(&mut u, req).await.expect("join2")
            }
        })
        .await;
    assert!(matches!(join2, PressStarted::Live(live) if live.joined));
    assert_eq!(
        fx.executor
            .joiners()
            .credential(&ActionKey::new("act-single-driver".into()))
            .as_ref()
            .and_then(SubsonicCredential::user),
        Some("alice"),
        "first credential must win and never be overwritten by bob"
    );

    // Release startup adoption: worker 1 settles and hits the held desk turn.
    hold_start.notify_one();
    desk_entered.notified().await;

    // While the desk turn is held, a third HTTP press joins the SAME row (zero CloseRow between
    // worker 1 and worker 2) and gets Pending once its promise save lands (driver never waits on
    // the desk!).
    let http_during_desk = {
        let exec = Arc::clone(&fx.executor);
        let gate = Arc::clone(&fx.gate.gate);
        tokio::spawn(async move {
            gate.run_root(|mut u| async move {
                exec.start_http(
                    &mut u,
                    LibraryActionRequest::app(LibraryAction::Delete, "nd-1", "alice")
                        .with_patience(Some(Duration::from_millis(50))),
                )
                .await
                .expect("http pending during slow desk")
            })
            .await
        })
    };
    let _ = fx.timer_seam.wait_armed("patience").await;
    assert!(fx.timer_seam.fire_label("patience"));
    let pending_resp = http_during_desk.await.expect("pending resp");
    assert_eq!(pending_resp.state, LibraryActionState::Pending);

    // Release desk: single driver runs worker 2 and finishes Applied; joiner 1's original signal
    // sees Done(Applied), never Errored!
    release_desk.notify_one();
    let final_answer = fx
        .gate
        .gate
        .run_root(|mut u| async move {
            join1_live
                .answer
                .wait_for(&mut u, ActionAnswer::is_final)
                .await
                .expect("final answer")
        })
        .await;
    assert!(
        matches!(final_answer, ActionAnswer::Done(ref o) if o.state == octo_action_driver::OutcomeState::Applied),
        "expected Done(Applied), got {final_answer:?}"
    );
    assert_eq!(
        driver_starts.load(AtomicOrdering::SeqCst),
        1,
        "one driver from restart to end"
    );
    assert_eq!(rerun_count.load(AtomicOrdering::SeqCst), 1);
    fx.shutdown().await;

    // Part B (sealed joiner retry when allowlist holds only bob, asker is alice):
    let mut refused_alice = seeded_pending(
        LibraryAction::Delete,
        "nd-1",
        "Delete|nd-1|open:act-sealed-alice",
        Some("act-sealed-alice"),
        "alice",
    );
    refused_alice.promised = true;
    let fx2 = PressFixture::seeded(
        PressFixture::fast_gate_settings(),
        |_| vec![refused_alice],
        |settings| {
            settings.allowed_users = vec!["bob".into()];
        },
    )
    .await;
    // Hold bob's joiner right after `OpenResult::Joined` until desk has refused and sealed seat!
    let bob_at_merge = Arc::new(Notify::new());
    let release_bob = Arc::new(Notify::new());
    {
        let bob_at_merge = Arc::clone(&bob_at_merge);
        let release_bob = Arc::clone(&release_bob);
        fx2.executor.configure(move |seams| {
            seams.stage_hook = Some(Arc::new(move |stage: &str| {
                let bob_at_merge = Arc::clone(&bob_at_merge);
                let release_bob = Arc::clone(&release_bob);
                let hit = stage == "after_joined_before_merge";
                async move {
                    if hit {
                        bob_at_merge.notify_one();
                        release_bob.notified().await;
                    }
                }
                .boxed()
            }));
        });
    }

    // Bob starts his press before start_runtime, pauses right before merge_joiner.
    let bob_task = {
        let exec = Arc::clone(&fx2.executor);
        tokio::spawn(async move {
            exec.apply(LibraryActionRequest::app(LibraryAction::Delete, "nd-1", "bob"))
                .await
                .expect("bob outcome")
        })
    };
    bob_at_merge.notified().await;

    // Now start_runtime: desk checks alice alone -> refuses & seals seat -> driver drops share,
    // frees busy key, closes row, publishes Done(Skipped)!
    fx2.executor.start_runtime();
    until(|| {
        fx2.journal.recent(10).iter().any(|e| {
            e.action_id.as_deref() == Some("act-sealed-alice") && e.state == StoredActionState::Skipped
        }) && fx2.journal.ledger().busy_count() == 0
    })
    .await;

    // Release bob: bob sees Sealed (or Ended), retries fresh, opens his own entry, and runs to
    // Applied with zero busy skips!
    release_bob.notify_one();
    let bob_outcome = bob_task.await.expect("bob joined");
    assert_eq!(bob_outcome.state, LibraryActionState::Applied);
    assert!(!fx2.song_path.exists());
    fx2.shutdown().await;
}

#[tokio::test]
async fn sealed_joiner_retry_never_hits_busy_skip_across_thousand_iterations() {
    use octo_action_driver::OutcomeState;

    // Reuse one ActionDrivers thread across 1,000 fresh pathless journals, seats, and desk turns
    // so the stress loop proves freed-before-Done ordering deterministically without disk overhead.
    let drivers = Arc::new(ActionDrivers::start().expect("stress drivers"));
    let settings = store(AppSettings {
        library_actions: LibraryActionSettings {
            enabled: true,
            allowed_users: vec!["bob".into()],
            actions: vec![LibraryActionDefinition {
                action: LibraryAction::Delete,
                enabled: true,
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    });

    for iter in 0..1_000usize {
        let song_id = format!("nd-stress-{iter}");
        let journal = Arc::new(LibraryActionJournal::new());
        let mut alice = seeded_pending(
            LibraryAction::Delete,
            &song_id,
            &format!("Delete|{song_id}|open:act-s-{iter}"),
            Some(&format!("act-s-{iter}")),
            "alice",
        );
        alice.promised = true;
        journal.record(alice);

        let joiners = Arc::new(Joiners::default());
        let adopted = adopt_loaded_entries(&journal, &joiners);
        assert_eq!(adopted.len(), 1);
        let item = adopted.into_iter().next().expect("one adopted");

        let guard = item.guard.expect("alice holds Song key");
        let freed = guard.freed();
        let worker_share = guard.share();
        let (inbox_tx, inbox_rx) = root_mailbox();
        let to_worker = RootSend::new(WorkerInput {
            verdict: None,
            rerun: true,
        });
        let (rerun_tx, mut rerun_rx) = root_mailbox::<RerunAsked>();
        let (report_tx, _report_rx) = root_mailbox();
        let answer_rx = item.answer_tx.subscribe();

        let parts = DriverParts {
            id: item.id.clone(),
            open_key: item.open_key.clone(),
            inbox: inbox_rx,
            answer: Arc::clone(&item.answer_tx),
            asks: item.asks_rx,
            to_worker,
            to_executor: rerun_tx,
            report: report_tx,
            ledger: journal.ledger(),
            saved: journal.saved(),
            save: journal.save_link(),
            guard: Some(guard),
            freed: Some(freed),
            adopted: true,
            times: Times {
                patience: None,
                promise_save: Duration::from_millis(500),
                ack: Duration::from_millis(2_000),
            },
        };
        let _driver = Driver::start(&drivers, parts);

        // Worker 1 finishes with Finish::Rerun and drops its share, then sends WorkerEnded.
        let pending = LibraryActionOutcome::new(LibraryActionState::Pending, None);
        let _ = inbox_tx.send(DriverMsg::Event {
            worker: WorkerId::FIRST,
            event: ActionEvent::Done {
                outcome: outcome_to_driver(&pending),
                finish: Finish::Rerun,
                at_ms: None,
            },
        });
        drop(worker_share);
        let _ = inbox_tx.send(DriverMsg::WorkerEnded {
            worker: WorkerId::FIRST,
            panicked: false,
        });

        let gate = PlacementGate::standalone_parts(
            Arc::clone(&settings),
            crate::services::common::MusicFolder::new(&settings),
            crate::services::gate::Locks::new(),
            CancellationToken::new(),
        );
        let asked = gate
            .gate
            .run_root(|mut u| async move { rerun_rx.recv(&mut u).await.expect("RerunAsked") })
            .await;

        // Desk seals seat under Joiners hold, drops share before replying Refused.
        let actions = settings.current().library_actions.clone();
        let gate_res = joiners.check_gates_and_maybe_seal(
            &asked.id,
            &|asker: &str| adopted_run_policy(asker, &actions),
            LibraryAction::Delete,
            "alice",
            false,
        );
        let err = gate_res.expect_err("alice refused");
        let line = err.line(LibraryAction::Delete, &JournalName::Asker, "alice");
        drop(asked.share);
        asked
            .reply
            .send(RerunReply::Refused { line })
            .expect("reply sent");

        // Bob waits on alice's final Done(Skipped) and immediately takes BusyKey::Song.
        let bob_wait = answer_rx;
        let final_ans = gate
            .gate
            .run_root(|mut u| async move {
                bob_wait
                    .wait_for(&mut u, ActionAnswer::is_final)
                    .await
                    .expect("final")
            })
            .await;
        assert!(
            matches!(final_ans, ActionAnswer::Done(ref o) if o.state == OutcomeState::Skipped),
            "iter {iter}: expected Done(Skipped), got {final_ans:?}"
        );

        let bob_guard = journal.take(&[BusyKey::Song(song_id.clone())]);
        assert!(
            bob_guard.is_some(),
            "iter {iter}: sealed joiner must never meet refused entry's busy key after Done"
        );
        assert_eq!(journal.ledger().open_count(), 0);
        drop(bob_guard);
    }

    let d = Arc::clone(&drivers);
    let _ = tokio::task::spawn_blocking(move || d.shutdown()).await;
}

#[tokio::test]
async fn supervised_desk_recovers_from_turn_panic_dead_driver_supervisor_panic_unpoisoned_joiners_and_unpolled_worker()
 {
    use futures::FutureExt;
    use tokio::sync::Notify;

    // (a) Turn panics after press_gates passed: driver gets dropped reply -> Errored with
    //     ACTION_STOPPED_LINE, open row closed, entry stays Pending, busy set empty at publish.
    let mut entry_a = seeded_pending(
        LibraryAction::Delete,
        "nd-1",
        "Delete|nd-1|open:act-turn-panic",
        Some("act-turn-panic"),
        "alice",
    );
    entry_a.promised = true;
    let fx_a = PressFixture::seeded(PressFixture::fast_gate_settings(), |_| vec![entry_a], |_| {}).await;
    fx_a.executor.configure(|seams| {
        seams.stage_hook = Some(Arc::new(|stage: &str| {
            let hit = stage == "desk_turn_after_gates";
            async move {
                if hit {
                    panic!("injected desk turn panic after gates");
                }
            }
            .boxed()
        }));
    });
    let answer_a = match fx_a
        .gate
        .gate
        .run_root(|mut u| {
            let exec = Arc::clone(&fx_a.executor);
            async move {
                exec.start_press(
                    &mut u,
                    LibraryActionRequest::app(LibraryAction::Delete, "nd-1", "alice"),
                )
                .await
                .expect("join a")
            }
        })
        .await
    {
        PressStarted::Live(live) => live.answer,
        PressStarted::Immediate(other) => panic!("expected Live, got {other:?}"),
    };
    fx_a.executor.start_runtime();
    let ans_a = fx_a
        .gate
        .gate
        .run_root(|mut u| async move {
            answer_a
                .wait_for(&mut u, ActionAnswer::is_final)
                .await
                .expect("final a")
        })
        .await;
    assert_eq!(ans_a, ActionAnswer::Errored(ACTION_STOPPED_LINE.to_string()));
    assert_eq!(fx_a.journal.ledger().busy_count(), 0);
    assert_eq!(fx_a.journal.ledger().open_count(), 0);
    assert!(fx_a.journal.recent(10).iter().any(|e| {
        e.action_id.as_deref() == Some("act-turn-panic") && e.state == StoredActionState::Pending
    }));
    fx_a.shutdown().await;

    // (b) Driver panics after sending RerunAsked while desk check is held -> reply.send(Go) fails
    //     -> 0 starts of worker 2, supervisor publishes Errored once busy set is empty.
    let mut entry_b = seeded_pending(
        LibraryAction::Delete,
        "nd-1",
        "Delete|nd-1|open:act-driver-dead",
        Some("act-driver-dead"),
        "alice",
    );
    entry_b.promised = true;
    let fx_b = PressFixture::seeded(PressFixture::fast_gate_settings(), |_| vec![entry_b], |_| {}).await;
    let desk_held_b = Arc::new(Notify::new());
    let release_desk_b = Arc::new(Notify::new());
    let worker2_starts = Arc::new(AtomicUsize::new(0));
    {
        let desk_held_b = Arc::clone(&desk_held_b);
        let release_desk_b = Arc::clone(&release_desk_b);
        let worker2_starts = Arc::clone(&worker2_starts);
        fx_b.executor.configure(move |seams| {
            seams.stage_hook = Some(Arc::new(move |stage: &str| {
                let desk_held_b = Arc::clone(&desk_held_b);
                let release_desk_b = Arc::clone(&release_desk_b);
                let hit = stage == "desk_turn_start";
                async move {
                    if hit {
                        desk_held_b.notify_one();
                        release_desk_b.notified().await;
                    }
                }
                .boxed()
            }));
            seams.on_worker_spawn = Some(Arc::new(move |_, worker| {
                if worker != WorkerId::FIRST {
                    worker2_starts.fetch_add(1, AtomicOrdering::SeqCst);
                }
            }));
            seams.driver_start = Some(Arc::new(move |_drivers, parts| {
                octo_gate_ticket::RootHandle::spawn(async move {
                    let mut inbox = parts.inbox;
                    let locks = crate::services::gate::Locks::new();
                    let mut u = crate::services::gate::test_kit::mint_unlocked(locks);
                    loop {
                        match inbox.recv(&mut u).await {
                            Ok(DriverMsg::WorkerEnded { .. }) | Err(_) => break,
                            Ok(_) => {}
                        }
                    }
                    let guard = parts.guard.expect("adopted guard");
                    let share = guard.share();
                    let (reply_tx, reply_rx) = octo_gate_ticket::once_channel::<RerunReply>();
                    let worker_input = parts.to_worker.subscribe();
                    let _ = parts.to_executor.send(RerunAsked {
                        id: parts.id,
                        worker: WorkerId::FIRST.next(),
                        reply: reply_tx,
                        input: worker_input,
                        share,
                    });
                    // Drop the reply receiver and driver's guard share, then panic while the
                    // desk turn still holds its share.
                    drop(reply_rx);
                    drop(guard);
                    panic!("driver panicked right after sending RerunAsked");
                })
            }));
        });
    }
    let answer_b = match fx_b
        .gate
        .gate
        .run_root(|mut u| {
            let exec = Arc::clone(&fx_b.executor);
            async move {
                exec.start_press(
                    &mut u,
                    LibraryActionRequest::app(LibraryAction::Delete, "nd-1", "alice"),
                )
                .await
                .expect("join b")
            }
        })
        .await
    {
        PressStarted::Live(live) => live.answer,
        PressStarted::Immediate(other) => panic!("expected Live, got {other:?}"),
    };
    fx_b.executor.start_runtime();
    desk_held_b.notified().await;
    // Wait until the driver supervisor closed the row after the driver panicked; answer must
    // still not be Errored while the desk holds the busy-guard share.
    until(|| fx_b.journal.ledger().open_count() == 0).await;
    assert_eq!(fx_b.journal.ledger().busy_count(), 1);
    assert!(!answer_b.current().is_final());

    release_desk_b.notify_one();
    let ans_b = fx_b
        .gate
        .gate
        .run_root(|mut u| async move {
            answer_b
                .wait_for(&mut u, ActionAnswer::is_final)
                .await
                .expect("final b")
        })
        .await;
    assert_eq!(ans_b, ActionAnswer::Errored(ACTION_STOPPED_LINE.to_string()));
    assert_eq!(worker2_starts.load(AtomicOrdering::SeqCst), 0);
    assert_eq!(fx_b.journal.ledger().busy_count(), 0);
    fx_b.shutdown().await;

    // (c) Turn supervisor panics after turn returned Go and before sending reply.
    let mut entry_c = seeded_pending(
        LibraryAction::Delete,
        "nd-1",
        "Delete|nd-1|open:act-sup-panic",
        Some("act-sup-panic"),
        "alice",
    );
    entry_c.promised = true;
    let fx_c = PressFixture::seeded(PressFixture::fast_gate_settings(), |_| vec![entry_c], |_| {}).await;
    fx_c.executor.configure(|seams| {
        seams.stage_hook = Some(Arc::new(|stage: &str| {
            let hit = stage == "desk_supervisor_before_go_send";
            async move {
                if hit {
                    panic!("injected turn supervisor panic before Go send");
                }
            }
            .boxed()
        }));
    });
    let answer_c = match fx_c
        .gate
        .gate
        .run_root(|mut u| {
            let exec = Arc::clone(&fx_c.executor);
            async move {
                exec.start_press(
                    &mut u,
                    LibraryActionRequest::app(LibraryAction::Delete, "nd-1", "alice"),
                )
                .await
                .expect("join c")
            }
        })
        .await
    {
        PressStarted::Live(live) => live.answer,
        PressStarted::Immediate(other) => panic!("expected Live, got {other:?}"),
    };
    fx_c.executor.start_runtime();
    let ans_c = fx_c
        .gate
        .gate
        .run_root(|mut u| async move {
            answer_c
                .wait_for(&mut u, ActionAnswer::is_final)
                .await
                .expect("final c")
        })
        .await;
    assert_eq!(ans_c, ActionAnswer::Errored(ACTION_STOPPED_LINE.to_string()));
    assert_eq!(fx_c.journal.ledger().busy_count(), 0);
    fx_c.shutdown().await;

    // (d) Panic inside `press_gates` under `Joiners` hold does NOT poison `Joiners`: the next
    //     press of another song seats and runs to Applied.
    let mut entry_d = seeded_pending(
        LibraryAction::Delete,
        "nd-1",
        "Delete|nd-1|open:act-gates-panic",
        Some("act-gates-panic"),
        "alice",
    );
    entry_d.promised = true;
    let fx_d = PressFixture::seeded(PressFixture::fast_gate_settings(), |_| vec![entry_d], |_| {}).await;
    let song2 = fx_d.music_root.join("Artist - Second.flac");
    std::fs::write(&song2, vec![0x66u8; 4096]).expect("song 2");
    fx_d.mount_song("nd-2", "Artist - Second.flac", "Second").await;
    fx_d.executor.configure(|seams| {
        seams.panic_in_desk_press_gates = true;
    });
    let answer_d = match fx_d
        .gate
        .gate
        .run_root(|mut u| {
            let exec = Arc::clone(&fx_d.executor);
            async move {
                exec.start_press(
                    &mut u,
                    LibraryActionRequest::app(LibraryAction::Delete, "nd-1", "alice"),
                )
                .await
                .expect("join d")
            }
        })
        .await
    {
        PressStarted::Live(live) => live.answer,
        PressStarted::Immediate(other) => panic!("expected Live, got {other:?}"),
    };
    fx_d.executor.start_runtime();
    let ans_d = fx_d
        .gate
        .gate
        .run_root(|mut u| async move {
            answer_d
                .wait_for(&mut u, ActionAnswer::is_final)
                .await
                .expect("final d")
        })
        .await;
    assert_eq!(ans_d, ActionAnswer::Errored(ACTION_STOPPED_LINE.to_string()));

    let next_outcome = fx_d
        .executor
        .apply(LibraryActionRequest::app(LibraryAction::Delete, "nd-2", "alice"))
        .await
        .expect("next song after unpoisoned Joiners");
    assert_eq!(next_outcome.state, LibraryActionState::Applied);
    assert!(!song2.exists());
    fx_d.shutdown().await;

    // (e) Worker 1's supervisor future dropped unpolled: WorkerEndedGuard armed before spawn
    //     still delivers WorkerEnded { worker: 1, panicked: true }, driver ends, and seat is gone.
    let mut entry_e = seeded_pending(
        LibraryAction::Delete,
        "nd-1",
        "Delete|nd-1|open:act-unpolled-sup",
        Some("act-unpolled-sup"),
        "alice",
    );
    entry_e.promised = true;
    let fx_e = PressFixture::seeded(PressFixture::fast_gate_settings(), |_| vec![entry_e], |_| {}).await;
    fx_e.executor.configure(|seams| {
        seams.drop_worker_supervisor_unpolled = true;
    });
    let answer_e = match fx_e
        .gate
        .gate
        .run_root(|mut u| {
            let exec = Arc::clone(&fx_e.executor);
            async move {
                exec.start_press(
                    &mut u,
                    LibraryActionRequest::app(LibraryAction::Delete, "nd-1", "alice"),
                )
                .await
                .expect("join e")
            }
        })
        .await
    {
        PressStarted::Live(live) => live.answer,
        PressStarted::Immediate(other) => panic!("expected Live, got {other:?}"),
    };
    fx_e.executor.start_runtime();
    let ans_e = fx_e
        .gate
        .gate
        .run_root(|mut u| async move {
            answer_e
                .wait_for(&mut u, ActionAnswer::is_final)
                .await
                .expect("final e")
        })
        .await;
    assert_eq!(ans_e, ActionAnswer::Errored(ACTION_STOPPED_LINE.to_string()));
    until(|| fx_e.executor.joiners().is_empty()).await;
    fx_e.shutdown().await;
}

#[tokio::test]
async fn close_row_by_id_preserves_newer_open_row_and_shutdown_cancel_leaves_row_without_close_row() {
    use tokio::sync::Notify;

    // Part A: Driver A closes its own row normally, then panics after Press B opened a new row on
    // the same OpenKey. Supervisor A's `CloseRow { key, id: act-first-row }` leaves B's open row
    // intact, and Press C joins B.
    let fx = PressFixture::new(PressFixture::fast_gate_settings()).await;
    let a_finished = Arc::new(Notify::new());
    let release_a_panic = Arc::new(Notify::new());
    let first_call = Arc::new(AtomicBool::new(true));
    {
        let a_finished = Arc::clone(&a_finished);
        let release_a_panic = Arc::clone(&release_a_panic);
        let first_call = Arc::clone(&first_call);
        fx.executor.configure(move |seams| {
            seams.driver_start = Some(Arc::new(move |drivers, parts| {
                let real = Driver::start(drivers, parts);
                if first_call.swap(false, Ordering::SeqCst) {
                    let a_finished = Arc::clone(&a_finished);
                    let release_a_panic = Arc::clone(&release_a_panic);
                    octo_gate_ticket::RootHandle::spawn(async move {
                        let locks = crate::services::gate::Locks::new();
                        let mut u = crate::services::gate::test_kit::mint_unlocked(locks);
                        let _ = real.wait(&mut u).await;
                        a_finished.notify_one();
                        release_a_panic.notified().await;
                        panic!("late driver A panic after row already closed");
                    })
                } else {
                    real
                }
            }));
        });
    }

    // Run Press A to completion (removes song, closes A's row).
    let outcome_a = fx
        .executor
        .apply(
            LibraryActionRequest::app(LibraryAction::Delete, "nd-1", "alice").with_action_id("act-first-row"),
        )
        .await
        .expect("press A");
    assert_eq!(outcome_a.state, LibraryActionState::Applied);
    a_finished.notified().await;

    // Re-seed song and hold gate so Press B stays open under the exact same OpenKey.
    std::fs::write(&fx.song_path, vec![0x66u8; 4096]).expect("reseed song");
    let hold_b = fx.gate.checker.hold_next(Target::MusicRoot);
    let press_b = fx
        .gate
        .gate
        .run_root(|mut u| {
            let exec = Arc::clone(&fx.executor);
            async move {
                exec.start_press(
                    &mut u,
                    LibraryActionRequest::app(LibraryAction::Delete, "nd-1", "alice")
                        .with_action_id("act-second-row"),
                )
                .await
                .expect("press B")
            }
        })
        .await;
    let b_id = match press_b {
        PressStarted::Live(live) => {
            assert!(!live.joined);
            live.id
        }
        PressStarted::Immediate(other) => panic!("expected Live B, got {other:?}"),
    };
    hold_b.wait_entered().await;

    // Now let Driver A's wrapper panic -> Supervisor A runs `CloseRow { key, id: act-first-row }`.
    release_a_panic.notify_one();
    tokio::task::yield_now().await;

    // Press C on the same OpenKey must still join Press B (B's open row was NOT removed!).
    let press_c = fx
        .gate
        .gate
        .run_root(|mut u| {
            let exec = Arc::clone(&fx.executor);
            async move {
                exec.start_press(
                    &mut u,
                    LibraryActionRequest::app(LibraryAction::Delete, "nd-1", "alice"),
                )
                .await
                .expect("press C")
            }
        })
        .await;
    match press_c {
        PressStarted::Live(live) => {
            assert!(
                live.joined,
                "CloseRow for act-first-row must leave act-second-row open"
            );
            assert_eq!(live.id, b_id);
        }
        PressStarted::Immediate(other) => panic!("expected Live C joining B, got {other:?}"),
    }

    // Part B: Shutdown cancels B's driver (`RootEnded { panicked: false }`): supervisor applies
    // NO CloseRow and drops B's seat cleanly on the main runtime.
    hold_b.release();
    fx.shutdown().await;
    assert!(fx.executor.joiners().is_empty());
}

#[test]
fn pending_line_names_the_actual_waiting_folder_target() {
    assert_eq!(
        pending_line_for(LibraryAction::Delete, Some(Target::MusicRoot)),
        "Will finish when the music folder answers."
    );
    assert_eq!(
        pending_line_for(LibraryAction::Delete, Some(Target::Pool)),
        "Will finish when the members folder answers."
    );
    assert_eq!(
        pending_line_for(LibraryAction::Delete, None),
        "Will finish when the folders answer."
    );

    let music_outcome = answer_to_http_outcome(
        LibraryAction::Delete,
        ActionAnswer::Pending {
            action_id: ActionKey::new("act-1".to_string()),
            line: None,
        },
        Some(Target::MusicRoot),
    )
    .expect("outcome");
    assert_eq!(music_outcome.state, LibraryActionState::Pending);
    assert_eq!(
        music_outcome.detail.as_deref(),
        Some("Will finish when the music folder answers.")
    );

    let pool_outcome = answer_to_http_outcome(
        LibraryAction::Delete,
        ActionAnswer::Pending {
            action_id: ActionKey::new("act-2".to_string()),
            line: None,
        },
        Some(Target::Pool),
    )
    .expect("outcome");
    assert_eq!(pool_outcome.state, LibraryActionState::Pending);
    assert_eq!(
        pool_outcome.detail.as_deref(),
        Some("Will finish when the members folder answers.")
    );
}

#[tokio::test]
async fn under_stream_only_the_actions_that_fetch_a_new_copy_are_skipped_with_the_words() {
    use crate::services::outside_music::{STREAM_ONLY_SAVES, set_outside_music};
    use octo_core::settings::{
        AppSettings, LibraryAction, LibraryActionDefinition, LibraryActionSettings, OutsideMusic,
    };

    let fetching = [
        LibraryAction::WrongSong,
        LibraryAction::WrongVersion,
        LibraryAction::BetterQuality,
    ];
    let journal = Arc::new(LibraryActionJournal::new());
    let settings = store(AppSettings {
        library_actions: LibraryActionSettings {
            enabled: true,
            dry_run: false,
            allowed_users: vec!["alice".into()],
            actions: fetching
                .iter()
                .map(|action| LibraryActionDefinition {
                    action: *action,
                    enabled: true,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        },
        ..Default::default()
    });
    set_outside_music(&settings, OutsideMusic::StreamOnly);
    let executor = executor(
        &settings,
        Extras {
            journal: Some(journal.clone()),
            ..Default::default()
        },
    );

    for action in fetching {
        let outcome = executor
            .apply_app(LibraryActionRequest::app(action, "nd-1", "alice"))
            .await
            .expect("an outcome");
        assert_eq!(outcome.state, LibraryActionState::Skipped, "{action:?}");
        assert_eq!(outcome.detail.as_deref(), Some(STREAM_ONLY_SAVES), "{action:?}");
    }
    assert!(journal.recent(200).is_empty());

    set_outside_music(&settings, OutsideMusic::StreamAndSave);
    let outcome = executor
        .apply_app(LibraryActionRequest::app(
            LibraryAction::BetterQuality,
            "nd-1",
            "alice",
        ))
        .await
        .expect("an outcome");
    assert_ne!(outcome.detail.as_deref(), Some(STREAM_ONLY_SAVES));
}
