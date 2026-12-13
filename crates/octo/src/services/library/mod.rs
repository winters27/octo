//! Library actions, the upgrade queue, the generated mixes and the Navidrome song and playlist
//! plumbing.

pub mod album_ownership;
pub mod album_rule;
pub mod artist_country;
pub mod bad_copy_registry;
pub mod chart_playlist_service;
pub mod duplicate_fixer;
pub mod duplicate_scan_worker;
pub mod edit_written;
pub mod explicit_backfill;
pub mod explicit_backfill_store;
pub mod for_you_lists;
pub mod generated_playlist_service;
pub mod heart_ownership;
pub mod join_evidence;
pub mod kept_notes;
pub mod library_action_executor;
pub mod library_action_journal;
pub mod library_action_playlist_provisioner;
pub mod library_action_playlist_worker;
pub mod library_action_policy;
pub mod library_action_quarantine;
pub mod library_action_rating_worker;
pub mod library_api;
pub mod library_edit_service;
pub mod library_identity_sweep;
pub mod library_match_cache;
pub mod library_ownership;
pub mod library_review_sweep_worker;
pub mod library_snapshot;
pub mod library_tag_edits;
pub mod library_walk;
pub mod library_write_gate;
pub mod library_youtube_check;
pub mod liked_songs;
pub mod missing_rows;
pub mod navidrome_playlist_api;
pub mod navidrome_song_list;
pub mod navidrome_song_path_resolver;
pub mod navidrome_song_walk;
pub mod notice_playlist_worker;
pub mod notice_queue;
pub mod own_library_api;
pub mod quality_upgrade_worker;
pub mod quarantine_sweep_worker;
pub mod rejections;
pub mod replacement_handoff;
pub mod song_fix_service;
pub mod stamp_written;
mod state_dictionary;
pub mod tidy;
pub mod upgrade_queue;
pub mod upgrade_sources;
pub mod version_check;

#[cfg(test)]
mod library_action_keep_file_tests;
#[cfg(test)]
pub(crate) mod library_action_test_support;
#[cfg(test)]
mod library_api_tests;

pub use album_ownership::{AlbumOwnership, CatalogTrack, LibraryAlbum, LibraryAlbumIndex, Standing};
pub use album_rule::{AlbumRuleReader, LibraryRule, RuleSource};
pub use bad_copy_registry::{BadCopyEntry, BadCopyRegistry, BadCopyRole, BadCopyScope, FingerprintRule};
pub use chart_playlist_service::{ChartCover, ChartPlaylistService};
pub use duplicate_scan_worker::{DuplicateGroup, DuplicateScanResult, DuplicateScanWorker, LibraryTrack};
pub use edit_written::EditWritten;
pub use generated_playlist_service::{GeneratedPlaylist, GeneratedPlaylistService};
pub use heart_ownership::HeartOwnership;
pub use library_action_executor::{
    ActionDrivers, CatalogR, ExecutorSeams, GateRefusal, JoinerSeat, Joiners, JournalName,
    LibraryActionCodes, LibraryActionExecutor, LibraryActionExecutorParts, LibraryActionOutcome,
    LibraryActionRequest, LiveAction, OnReplacementQueued, PressStarted, ReplacementIdentity, SongAnswers,
    SongTags, SongTagsLookup, SongsClaim, press_gates,
};
pub use library_action_journal::{
    LibraryActionEntry, LibraryActionJournal, LibraryActionState, QueuedActionDownload, StoredActionState,
};
pub use library_action_playlist_provisioner::LibraryActionPlaylistProvisioner;
pub use library_action_playlist_worker::LibraryActionPlaylistWorker;
pub use library_action_quarantine::{
    FileState, FoundNote, KeptWalk, LibraryActionQuarantine, QuarantineManifest, QuarantineResult, Swept,
    TrashedNote,
};
pub use library_action_rating_worker::{
    IgnoredRating, LibraryActionRatingWorker, RatingActionRequest, RatingIgnored,
};
pub use library_edit_service::{
    EditScope, LibraryEditOutcome, LibraryEditService, LibraryRescan, OWNER_ONLY_SHARED, RestorableCopy,
    SongLookup, TrashedSong,
};
pub use library_identity_sweep::{
    EditServiceSweepEdits, IdentitySweepStatus, IdentitySweepStore, LibraryIdentitySweep,
    LibraryIdentitySweepParts, MusicBrainzRecordingFacts, MusicBrainzReleaseTracks, SnapshotSweepLibrary,
    TagFinding,
};
pub use library_match_cache::{LibraryMatchCache, MatchSession};
pub use library_ownership::{LibraryOwnership, OwnedCopy, OwnedDecision, OwnershipNavidrome};
pub use library_review_sweep_worker::{
    AutoReplace, ExecutorSweepReplacer, FingerprintSweepVerifier, IReviewSweepVerifier,
    LibraryReviewSweepParts, LibraryReviewSweepWorker, NavidromeOtherListeners, OtherListeners, RecheckState,
    RecheckStatus, ReviewSweepState, ReviewSweepStatus, ReviewSweepStore, SweepReplacer, SweepVerification,
    Today, marked_verdict,
};
pub use library_snapshot::LibrarySnapshot;
pub use missing_rows::{Forgotten, MissingRows};
pub use navidrome_playlist_api::NavidromePlaylistApi;
pub use navidrome_song_list::NavidromeSongEntry;
pub use navidrome_song_path_resolver::{NavidromeSongPathResolver, PathSource, ResolvedSongFile};
pub use notice_playlist_worker::{NoticePlan, NoticePlaylistWorker, NoticeReconcile};
pub use notice_queue::{NoticeEntry, NoticeOrigin, NoticeQueue, NoticeState};
pub use quality_upgrade_worker::{
    LibrarySongRow, QualityUpgradeAttempt, QualityUpgradeState, QualityUpgradeStatus, QualityUpgradeStore,
    QualityUpgradeWorker,
};
pub use rejections::RejectionStore;
pub use replacement_handoff::{
    ActiveCandidateContext, BeforeRevealWithLocks, CandidateCheckDeps, CandidateCheckOutcome,
    CandidateRejection, FixIssue, FixProgressCallback, FixSpec, FixSpecPin, FixSpecStore,
    PendingIngestReplace, ReplacementHandoff, ReplacementRejectedException, WrongVersionKind,
    active_fix_specs, is_explicit_instrumental_song,
};
pub use song_fix_service::{
    FFMPEG_MISSING_VOCAL_DETAIL, ROLE_REASON_ADMIN_ONLY, ROLE_REASON_KID, ROLE_REASON_LIBRARY_ACTIONS_OFF,
    ROLE_REASON_LISTENER_REQUEST, ROLE_REASON_NO_FIXES, ROLE_REASON_NO_SOURCES, ROLE_REASON_NOT_ALLOWED,
    ROLE_REASON_SHARED_REQUEST, ROLE_REASON_STREAM_BLOCKED, SongFixAction, SongFixCaller, SongFixError,
    SongFixParts, SongFixService, StartFixRequest, reload_mode_for,
};
pub use upgrade_queue::{
    AudioSummary, FixJobObserver, PersistedFixJob, UpgradeAsk, UpgradeJob, UpgradeQueue, UpgradeResult,
    UpgradeStates, UpgradeWorker, UpgradeWorkerParts, UpgradeWorkerSeams,
};
pub use upgrade_sources::UpgradeSources;
