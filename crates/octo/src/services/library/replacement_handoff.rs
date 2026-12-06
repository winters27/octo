use std::path::Path;
use std::sync::Arc;

use futures::future::BoxFuture;
use octo_media::tags::KeptIdentity;
use parking_lot::Mutex;

use crate::services::gate::{Exit, GatedFsError, PassSet, gated_fs};

/// Called once the replacement is tagged and still out of the scanner's sight, with its path.
/// `None` means go ahead, and the original has been moved out; otherwise why it is refused.
pub type BeforeReveal = Arc<dyn Fn(String) -> BoxFuture<'static, Option<String>> + Send + Sync>;

/// Pass-gated [`BeforeReveal`]: runs inside the replacement download's active part using its
/// passes so every rooted stat, quarantine move, and mapping update goes through `gated_fs`.
pub type BeforeRevealWithPass =
    Arc<dyn Fn(PassSet, String) -> BoxFuture<'static, Result<Option<String>, Exit>> + Send + Sync>;

/// Stamps `revealing_to` into the quarantined original's manifest through `passes` right before
/// the replacement renames into place.
pub type MarkRevealing = Arc<dyn Fn(&PassSet, &str, &str) -> Result<(), GatedFsError> + Send + Sync>;

/// Called with the new path right after the replacement moved in.
pub type OnRevealed = Arc<dyn Fn(&str) + Send + Sync>;

/// What a library action hands the download so the replacement takes the original's place in
/// Navidrome rather than arriving as a new song.
pub struct ReplacementHandoff {
    pub original_path: String,
    pub identity: KeptIdentity,

    /// Called once the replacement is tagged and still out of the scanner's sight.
    /// `None` means go ahead, and the original has been moved out; otherwise why it is refused.
    pub before_reveal: BeforeReveal,

    /// Optional pass-gated admission callback invoked by `reveal_replacement_with_pass`.
    before_reveal_with_pass: Option<BeforeRevealWithPass>,

    /// Optional pass-gated callback stamping `revealing_to` on the quarantine manifest.
    mark_revealing: Option<MarkRevealing>,

    /// Set by the download once the replacement moved in. `None` when the download ran
    /// without this handoff, because it joined one already in flight.
    revealed_path: Mutex<Option<String>>,

    /// Where the original waits in quarantine once admitted, or `None` before admission or after
    /// the original has been put back.
    quarantine_path: Mutex<Option<String>>,

    /// Called with the new path right after the replacement moved in, so the library
    /// action can record the swap before anything else that could fail runs.
    pub on_revealed: Option<OnRevealed>,

    /// The replacement's own title and album, as the download tagged it, read just before the
    /// original's identity was written over them.
    arrived: Mutex<Option<ArrivedTags>>,
}

/// A replacement's own title and album, before it took the original's identity.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArrivedTags {
    pub title: Option<String>,
    pub album: Option<String>,
}

impl ReplacementHandoff {
    pub fn new(
        original_path: impl Into<String>,
        identity: KeptIdentity,
        before_reveal: BeforeReveal,
        on_revealed: Option<OnRevealed>,
    ) -> Self {
        ReplacementHandoff {
            original_path: original_path.into(),
            identity,
            before_reveal,
            before_reveal_with_pass: None,
            mark_revealing: None,
            revealed_path: Mutex::new(None),
            quarantine_path: Mutex::new(None),
            on_revealed,
            arrived: Mutex::new(None),
        }
    }

    /// The replacement's own title and album, once the download has read them.
    pub fn arrived(&self) -> Option<ArrivedTags> {
        self.arrived.lock().clone()
    }

    pub fn set_arrived(&self, tags: ArrivedTags) {
        *self.arrived.lock() = Some(tags);
    }

    pub fn revealed_path(&self) -> Option<String> {
        self.revealed_path.lock().clone()
    }

    /// Where the original waits in quarantine once admitted, or `None` before admission or after
    /// the original has been put back.
    pub fn quarantine_path(&self) -> Option<String> {
        self.quarantine_path.lock().clone()
    }

    /// Records the quarantined original's path once it has moved out of the library.
    pub fn set_quarantine_path(&self, path: Option<String>) {
        *self.quarantine_path.lock() = path;
    }

    /// Clears the quarantined path after a put-back restores the original to the library.
    pub fn clear_quarantine_path(&self) {
        *self.quarantine_path.lock() = None;
    }

    /// `RevealedPath { internal set; }`: the download records where the replacement moved in.
    pub fn set_revealed_path(&self, path: impl Into<String>) {
        *self.revealed_path.lock() = Some(path.into());
    }

    /// The original's folder and name with the new extension, or `None` when another
    /// file holds that name. With the same extension this is the original's own path, which
    /// Navidrome updates in place.
    pub fn target_for(&self, extension: &str) -> Option<String> {
        let original = Path::new(&self.original_path);
        let directory = original
            .parent()
            .map(|d| d.to_string_lossy().into_owned())
            .unwrap_or_default();
        let name = original
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        // The stem: everything before the last dot of the name.
        let stem = match name.rfind('.') {
            Some(dot) => &name[..dot],
            None => name.as_str(),
        };
        let file = format!("{stem}{extension}");
        let target = if directory.is_empty() {
            file
        } else {
            Path::new(&directory).join(file).to_string_lossy().into_owned()
        };
        if std::fs::metadata(&target).is_ok_and(|m| m.is_file()) {
            None
        } else {
            Some(target)
        }
    }

    /// Attaches a pass-gated admission callback invoked by `reveal_replacement_with_pass`.
    pub fn with_gated_admit(mut self, callback: BeforeRevealWithPass) -> Self {
        self.before_reveal_with_pass = Some(callback);
        self
    }

    /// Attaches a pass-gated callback stamping `revealing_to` into the quarantine manifest.
    pub fn with_mark_revealing(mut self, callback: MarkRevealing) -> Self {
        self.mark_revealing = Some(callback);
        self
    }

    /// Runs the pass-gated admission callback when wired, falling back to `before_reveal`.
    pub async fn admit_with_pass(&self, passes: &PassSet, staged: &str) -> Result<Option<String>, Exit> {
        if let Some(gated) = &self.before_reveal_with_pass {
            return (gated)(passes.for_child(), staged.to_string()).await;
        }
        Ok((self.before_reveal)(staged.to_string()).await)
    }

    /// Stamps `revealing_to` into the quarantine manifest beside `quarantine_path` through
    /// `passes`, using the wired callback or falling back to `stamp_revealing_to_with_pass`.
    pub fn mark_revealing_with_pass(
        &self,
        passes: &PassSet,
        quarantine_path: &str,
        target: &str,
    ) -> Result<(), GatedFsError> {
        if let Some(mark) = &self.mark_revealing {
            return (mark)(passes, quarantine_path, target);
        }
        super::library_action_quarantine::stamp_revealing_to_with_pass(passes, quarantine_path, target)
    }

    /// Blocking-pool wrapper around [`Self::mark_revealing_with_pass`] for async callers.
    pub async fn mark_revealing_with_pass_async(
        &self,
        passes: &PassSet,
        quarantine_path: &str,
        target: &str,
    ) -> Result<(), GatedFsError> {
        let child = passes.for_child();
        let mark = self.mark_revealing.clone();
        let qpath = quarantine_path.to_string();
        let target = target.to_string();
        gated_fs::run_blocking(move || {
            if let Some(mark) = mark {
                (mark)(&child, &qpath, &target)
            } else {
                super::library_action_quarantine::stamp_revealing_to_with_pass(&child, &qpath, &target)
            }
        })
        .await
    }

    fn candidate_target_path(&self, extension: &str) -> String {
        let original = Path::new(&self.original_path);
        let directory = original
            .parent()
            .map(|d| d.to_string_lossy().into_owned())
            .unwrap_or_default();
        let name = original
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let stem = match name.rfind('.') {
            Some(dot) => &name[..dot],
            None => name.as_str(),
        };
        let file = format!("{stem}{extension}");
        if directory.is_empty() {
            file
        } else {
            Path::new(&directory).join(file).to_string_lossy().into_owned()
        }
    }

    /// Pass-gated [`Self::target_for`]: checks target occupancy through `gated_fs::is_file`.
    pub fn target_for_with_pass(
        &self,
        passes: &PassSet,
        extension: &str,
    ) -> Result<Option<String>, GatedFsError> {
        let target = self.candidate_target_path(extension);
        if gated_fs::is_file(passes, &target)? {
            Ok(None)
        } else {
            Ok(Some(target))
        }
    }

    /// Blocking-pool wrapper around [`Self::target_for_with_pass`] for async callers.
    pub async fn target_for_with_pass_async(
        &self,
        passes: &PassSet,
        extension: &str,
    ) -> Result<Option<String>, GatedFsError> {
        let target = self.candidate_target_path(extension);
        let child = passes.for_child();
        let probe = target.clone();
        if gated_fs::run_blocking(move || gated_fs::is_file(&child, &probe)).await? {
            Ok(None)
        } else {
            Ok(Some(target))
        }
    }
}

/// The library action refused the replacement before it was ever in the library.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{problem}")]
pub struct ReplacementRejectedException {
    pub problem: String,
}

impl ReplacementRejectedException {
    pub fn new(problem: impl Into<String>) -> Self {
        ReplacementRejectedException {
            problem: problem.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity() -> KeptIdentity {
        KeptIdentity {
            title: "Song".into(),
            album: None,
            album_artist: Vec::new(),
            album_artists: Vec::new(),
            album_version: None,
            release_date: None,
            album_id: None,
            release_track_id: None,
            track: 0,
            track_count: 0,
            disc: 0,
            disc_count: 0,
            compilation: false,
        }
    }

    /// The target keeps the original's folder and name, takes the new extension, and
    /// is refused when another file holds it (the original's own path is the original itself).
    #[test]
    fn the_target_is_the_originals_place_with_the_new_extension() {
        let dir = tempfile::tempdir().expect("temp dir");
        let original = dir.path().join("01 Song.mp3");
        std::fs::write(&original, [1]).expect("write");
        let handoff = ReplacementHandoff::new(
            original.to_string_lossy(),
            identity(),
            Arc::new(|_| Box::pin(async { None })),
            None,
        );

        assert_eq!(
            handoff.target_for(".flac").as_deref(),
            Some(dir.path().join("01 Song.flac").to_string_lossy().as_ref())
        );
        assert_eq!(handoff.target_for(".mp3"), None);
        assert_eq!(handoff.revealed_path(), None);
        handoff.set_revealed_path("/music/01 Song.flac");
        assert_eq!(handoff.revealed_path().as_deref(), Some("/music/01 Song.flac"));
        assert_eq!(ReplacementRejectedException::new("no").to_string(), "no");
    }

    #[tokio::test]
    async fn target_for_with_pass_uses_pass_and_refuses_stale_pass() {
        use crate::services::gate::{Target, TargetSet, TestGate};

        let dir = tempfile::tempdir().expect("temp dir");
        let music = dir.path().join("music");
        let pool = dir.path().join("pool");
        std::fs::create_dir_all(&music).expect("music");
        std::fs::create_dir_all(&pool).expect("pool");
        let original = music.join("01 Song.mp3");
        std::fs::write(&original, [1]).expect("write");
        let handoff = ReplacementHandoff::new(
            original.to_string_lossy(),
            identity(),
            Arc::new(|_| Box::pin(async { None })),
            None,
        );

        let gate = TestGate::new(&music, &pool);
        let mut unlocked = gate.mint_unlocked();
        let pass = match gate
            .gate
            .point_one(
                &mut unlocked,
                TargetSet::music_root(),
                &crate::services::gate::GateCancel::none(),
            )
            .await
        {
            crate::services::gate::PointOneOutcome::Pass(p) => p.into_passes(),
            other => panic!("expected fresh pass, got {other:?}"),
        };

        assert_eq!(
            handoff
                .target_for_with_pass(&pass, ".flac")
                .expect("free")
                .as_deref(),
            Some(music.join("01 Song.flac").to_string_lossy().as_ref())
        );
        assert_eq!(
            handoff.target_for_with_pass(&pass, ".mp3").expect("occupied"),
            None
        );

        gate.gate.bump_epoch_for_tests(Target::MusicRoot);
        let err = handoff
            .target_for_with_pass(&pass, ".flac")
            .expect_err("stale pass refused");
        assert!(err.is_stale(), "{err:?}");
    }

    #[test]
    fn quarantine_path_tracks_and_clears() {
        let handoff = ReplacementHandoff::new(
            "/music/artist/song.flac",
            identity(),
            Arc::new(|_| Box::pin(async { None })),
            None,
        );
        assert_eq!(handoff.quarantine_path(), None);
        handoff.set_quarantine_path(Some("/music/.octo-trash/1/song.flac".to_string()));
        assert_eq!(
            handoff.quarantine_path().as_deref(),
            Some("/music/.octo-trash/1/song.flac")
        );
        handoff.clear_quarantine_path();
        assert_eq!(handoff.quarantine_path(), None);
    }
}
