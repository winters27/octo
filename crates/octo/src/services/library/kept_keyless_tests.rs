//! A kept file while AcoustID cannot be asked: no gate is built from a stored reading, and a
//! file's sound is not printed for a lookup that cannot be made.

use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

use async_trait::async_trait;
use octo_core::settings::{AppSettings, SoulseekSettings};
use octo_media::audio::RawFingerprint;
use url::Url;

use super::*;
use crate::services::fingerprint::{AcoustIdRateLimitHandler, AcoustIdRateLimiter};
use crate::services::library::library_action_test_support::RecordingLibrary;
use crate::services::prefetch::heard_samples::Printer;

/// Every print asked for, counted; none is made.
struct Counting(Arc<AtomicUsize>);

#[async_trait]
impl Printer for Counting {
    async fn raw(&self, _: &Path, _: i32, _: i32) -> Option<RawFingerprint> {
        self.0.fetch_add(1, AtomicOrdering::SeqCst);
        None
    }

    async fn compressed(&self, _: &Path, _: i32, _: i32) -> Option<(String, i32)> {
        self.0.fetch_add(1, AtomicOrdering::SeqCst);
        None
    }
}

struct Rig {
    _dir: tempfile::TempDir,
    library: Arc<RecordingLibrary>,
    rechecks: Arc<KeptRechecks>,
    samples: Arc<HeardSamples>,
    path: String,
}

/// A kept file at a temp path holding `bytes`, with the owner key and a pasted user key in its
/// settings when `keyed` (unkeyed: no key at all, so no lookup can be made), its prints read from
/// the file's own bytes.
fn rig(keyed: bool, bytes: &[u8], mapping: impl FnOnce(&str) -> LocalSongMapping) -> Rig {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("Help!.m4a").to_string_lossy().replace('\\', "/");
    std::fs::write(&path, bytes).expect("written");
    let settings = Arc::new(SettingsStore::for_tests(AppSettings {
        soulseek: SoulseekSettings {
            acoust_id_api_key: if keyed { "owner-key".into() } else { String::new() },
            acoust_id_user_api_key: if keyed { "user-key".into() } else { String::new() },
            ..Default::default()
        },
        ..Default::default()
    }));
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
    let library = Arc::new(RecordingLibrary::default());
    library.mappings.lock().push(mapping(&path));
    let samples = crate::services::prefetch::heard_samples::tests::rig_in(
        &dir.path().join("samples"),
        "http://127.0.0.1:9",
        Arc::new(crate::services::common::SoulseekHoldStore::new(None::<PathBuf>)),
        16,
        64 << 20,
    )
    .samples;
    let rechecks = Arc::new(KeptRechecks::new(
        library.clone(),
        client,
        settings,
        Arc::new(ExternalIdRegistry::in_memory()),
    ));
    rechecks.use_samples(samples.clone());
    Rig {
        _dir: dir,
        library,
        rechecks,
        samples,
        path,
    }
}

fn help_r() -> HeardRecording {
    HeardRecording {
        ids: vec!["4416d38e-0f68-4c75-93b9-c1a793fccb49".into()],
        title: "Help!".into(),
        artist: "The Beatles".into(),
        ..Default::default()
    }
}

/// A file a heart kept: as heard when `as_heard`, else as the version Octo plays (`server_made`).
fn kept(path: &str, as_heard: bool) -> LocalSongMapping {
    LocalSongMapping {
        external_provider: "soulseek".into(),
        external_id: "help".into(),
        local_path: path.to_string(),
        artist: "The Beatles".into(),
        title: "Help!".into(),
        proof_mark: Some("as heard on YouTube".into()),
        heart: Some(KeptHeart {
            users: vec!["brandon".into()],
            recording: Some(help_r()),
            heard: as_heard.then(|| HeardRecord {
                heard_at: Utc::now(),
                source: HeardSource::Video {
                    id: "u7K72X4eo_s".into(),
                    size: Some(4_000_000),
                    content_type: "audio/mp4".into(),
                    itag: Some(140),
                },
                sample_id: Some("sample-1".into()),
                seconds: None,
                server_made: !as_heard,
            }),
            as_heard,
            print: Some("AQADtEqk".into()),
            seconds: Some(140),
            server_made: !as_heard,
        }),
        ..Default::default()
    }
}

/// `keyless` follows the client: no key is keyless, a usable key pair is not.
#[test]
fn keyless_follows_the_acoust_id_client() {
    assert!(rig(false, b"x", |path| kept(path, true)).rechecks.keyless());
    assert!(!rig(true, b"x", |path| kept(path, true)).rechecks.keyless());
}

/// A kept file that is not the audio heard (an Octo-made version, no play): while keyless it has
/// no gate, so its replacement meets the executor's sound comparison. Keyed it still has one.
#[tokio::test]
async fn keyless_a_kept_octo_version_has_no_gate() {
    let keyless = rig(false, b"x", |path| kept(path, false));
    assert!(matches!(
        keyless.rechecks.gate_for(&keyless.path, "brandon").await,
        KeptFor::NotKept
    ));
    let keyed = rig(true, b"x", |path| kept(path, false));
    assert!(matches!(
        keyed.rechecks.gate_for(&keyed.path, "brandon").await,
        KeptFor::Gate(_)
    ));
}

/// A file kept as heard has no gate while keyless either, and a reading cached from a keyed time
/// is dropped, not used.
#[tokio::test]
async fn keyless_a_file_kept_as_heard_has_no_gate_and_drops_a_cached_reading() {
    let rig = rig(false, b"x", |path| kept(path, true));
    let key = rig.library.mappings.lock()[0].key();
    rig.rechecks.read.lock().insert(key.clone(), Reread::Unread);
    assert!(matches!(
        rig.rechecks.gate_for(&rig.path, "brandon").await,
        KeptFor::NotKept
    ));
    assert!(!rig.rechecks.read.lock().contains_key(&key));
}

/// A file with no mapping is still `NotKept`, keyless or not (the keyless branch sits after the
/// lookup).
#[tokio::test]
async fn an_unmapped_file_is_not_kept() {
    let rig = rig(false, b"x", |path| kept(path, true));
    assert!(matches!(
        rig.rechecks.gate_for("/music/elsewhere.m4a", "brandon").await,
        KeptFor::NotKept
    ));
}

/// The whole print is every item of the file, and nothing when the file cannot be printed.
#[tokio::test]
async fn whole_print_is_every_item_of_the_file() {
    let items: Vec<u32> = (1..=300).collect();
    let bytes: Vec<u8> = items.iter().flat_map(|item| item.to_le_bytes()).collect();
    let rig = rig(false, &bytes, |path| kept(path, true));
    assert_eq!(rig.rechecks.whole_print(&rig.path).await, Some(items));
    assert_eq!(rig.rechecks.whole_print("/music/missing.m4a").await, None);
}

/// While keyless the original's sound is not read for a lookup that cannot be made: no print is
/// asked for. Keyed, the same call does ask (so the counter is live).
#[tokio::test]
async fn keyless_original_sound_makes_no_print() {
    let keyless = rig(false, b"x", |path| kept(path, true));
    let asked = Arc::new(AtomicUsize::new(0));
    keyless.samples.use_printer(Arc::new(Counting(asked.clone())));
    let sound = keyless
        .rechecks
        .original_sound(&keyless.path, Some(140), LookupClass::Heart)
        .await;
    assert!(matches!(sound, OriginalSound::Unread));
    assert_eq!(asked.load(AtomicOrdering::SeqCst), 0);

    let keyed = rig(true, b"x", |path| kept(path, true));
    let asked = Arc::new(AtomicUsize::new(0));
    keyed.samples.use_printer(Arc::new(Counting(asked.clone())));
    let _ = keyed
        .rechecks
        .original_sound(&keyed.path, Some(140), LookupClass::Heart)
        .await;
    assert!(asked.load(AtomicOrdering::SeqCst) > 0);
}
