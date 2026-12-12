//! Deterministic Seeded Whole-Filesystem Manipulation DST.
//!
//! Exercises Octo's real file-mutating primitives across all 7 audio formats (FLAC, MP3, M4A,
//! OGG/Vorbis, Opus, WAV, AIFF) under injected I/O faults, crash/recovery, path-escape attacks,
//! double-fault rollbacks, and concurrent readers.
//!
//! Default `cargo test` runs 64 seeds (`OCTO_FS_DST_COUNT=64`); EPYC marathon certification runs
//! 5,000 seeds (`OCTO_FS_DST_COUNT=5000`).

use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use lofty::file::AudioFile;
use lofty::probe::Probe;
use octo::services::common::music_folder::MusicFolder;
use octo::services::gate::check::{
    CheckVerdict, GateCancel, GateOptions, PlacementGate, PointOneOutcome, TargetChecker, TargetSet,
};
use octo::services::gate::file_lock::{StreamRegistry, file_locks, with_header_lock};
use octo::services::gate::gated_fs::{
    self, FileOps, FileStat, HandleTracker, MusicEvent, MusicReports, MusicSink, OpError, OpPath, OpenMode,
    OsErrno, PassSet, RealFileOps, RootDir, RootFileError, Target, WriteHooks,
};
use octo::services::gate::tag_commit::{
    CopyCheck, ReadSeek, RealFreeSpace, TagCommitEnv, commit_tags, recover,
};
use octo::services::gate::tag_journal::{FileTagJournal, Step, TagIntent, TagJournal, Tier};
use octo::services::gate::{Locks, RootSpawner};
use octo::services::health::keep_marks::rollback_target_from_trash;
use octo::services::library::library_action_quarantine::LibraryActionQuarantine;
use octo::services::library::navidrome_song_path_resolver::{PathSource, ResolvedSongFile};
use octo::services::lyrics::lyrics_service::LyricsService;
use octo::services::lyrics::lyrics_sidecar_writer::LyricsSidecarWriter;
use octo::services::lyrics::lyrics_undo_journal::{LyricsUndoEntry, LyricsUndoJournal};
use octo_core::settings::{AppSettings, LibraryAction, SettingsStore};
use octo_library::LibPath;
use octo_library::extract::RustExtractor;
use octo_library::read::{AudioProperties, Extractor, ParseBudget};
use octo_media::cover::cover_image;
use octo_media::tags::{TagFile, embed_cover, front_cover};
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AudioFormat {
    Flac,
    Mp3,
    M4a,
    Ogg,
    Opus,
    Wav,
    Aiff,
}

impl AudioFormat {
    const ALL: [AudioFormat; 7] = [
        AudioFormat::Flac,
        AudioFormat::Mp3,
        AudioFormat::M4a,
        AudioFormat::Ogg,
        AudioFormat::Opus,
        AudioFormat::Wav,
        AudioFormat::Aiff,
    ];

    fn ext(self) -> &'static str {
        match self {
            AudioFormat::Flac => "flac",
            AudioFormat::Mp3 => "mp3",
            AudioFormat::M4a => "m4a",
            AudioFormat::Ogg => "ogg",
            AudioFormat::Opus => "opus",
            AudioFormat::Wav => "wav",
            AudioFormat::Aiff => "aiff",
        }
    }

    fn supports_embedded_cover(self) -> bool {
        matches!(
            self,
            AudioFormat::Flac | AudioFormat::Mp3 | AudioFormat::M4a | AudioFormat::Ogg | AudioFormat::Opus
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ExpectedAudioProps {
    duration: Duration,
    sample_rate: Option<u32>,
    channels: Option<u8>,
}

fn read_expected_props(path: &Path) -> ExpectedAudioProps {
    let probed = Probe::open(path)
        .unwrap_or_else(|e| panic!("fixture probe open {}: {e}", path.display()))
        .read()
        .unwrap_or_else(|e| panic!("fixture lofty parse {}: {e}", path.display()));
    let props = probed.properties();
    ExpectedAudioProps {
        duration: props.duration(),
        sample_rate: props.sample_rate(),
        channels: props.channels(),
    }
}

struct AudioFixtures {
    flac: Vec<u8>,
    mp3: Vec<u8>,
    m4a: Vec<u8>,
    ogg: Vec<u8>,
    opus: Vec<u8>,
    wav: Vec<u8>,
    aiff: Vec<u8>,
    flac_props: ExpectedAudioProps,
    mp3_props: ExpectedAudioProps,
    m4a_props: ExpectedAudioProps,
    ogg_props: ExpectedAudioProps,
    opus_props: ExpectedAudioProps,
    wav_props: ExpectedAudioProps,
    aiff_props: ExpectedAudioProps,
    cover_png: Vec<u8>,
}

impl AudioFixtures {
    fn bytes(&self, fmt: AudioFormat) -> &[u8] {
        match fmt {
            AudioFormat::Flac => &self.flac,
            AudioFormat::Mp3 => &self.mp3,
            AudioFormat::M4a => &self.m4a,
            AudioFormat::Ogg => &self.ogg,
            AudioFormat::Opus => &self.opus,
            AudioFormat::Wav => &self.wav,
            AudioFormat::Aiff => &self.aiff,
        }
    }

    fn props(&self, fmt: AudioFormat) -> ExpectedAudioProps {
        match fmt {
            AudioFormat::Flac => self.flac_props,
            AudioFormat::Mp3 => self.mp3_props,
            AudioFormat::M4a => self.m4a_props,
            AudioFormat::Ogg => self.ogg_props,
            AudioFormat::Opus => self.opus_props,
            AudioFormat::Wav => self.wav_props,
            AudioFormat::Aiff => self.aiff_props,
        }
    }
}

static FIXTURES: LazyLock<AudioFixtures> = LazyLock::new(|| {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let repo_root = manifest.parent().and_then(Path::parent).expect("workspace root");
    let tag_input = repo_root.join("docs/rust-migration/fixtures/tags/input");
    let taglib = repo_root.join("crates/octo-library/testdata/taglib-tests");

    let flac_path = tag_input.join("input.flac");
    let mp3_path = tag_input.join("input.mp3");
    let m4a_path = tag_input.join("input.m4a");
    let opus_path = tag_input.join("input.opus");
    let ogg_path = taglib.join("empty.ogg");
    let wav_path = taglib.join("empty.wav");
    let aiff_path = taglib.join("empty.aiff");

    AudioFixtures {
        flac: fs::read(&flac_path).expect("input.flac"),
        mp3: fs::read(&mp3_path).expect("input.mp3"),
        m4a: fs::read(&m4a_path).expect("input.m4a"),
        opus: fs::read(&opus_path).expect("input.opus"),
        ogg: fs::read(&ogg_path).expect("empty.ogg"),
        wav: fs::read(&wav_path).expect("empty.wav"),
        aiff: fs::read(&aiff_path).expect("empty.aiff"),
        flac_props: read_expected_props(&flac_path),
        mp3_props: read_expected_props(&mp3_path),
        m4a_props: read_expected_props(&m4a_path),
        ogg_props: read_expected_props(&ogg_path),
        opus_props: read_expected_props(&opus_path),
        wav_props: read_expected_props(&wav_path),
        aiff_props: read_expected_props(&aiff_path),
        cover_png: fs::read(tag_input.join("cover.png")).expect("cover.png"),
    }
});

struct SplitMix64(u64);

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self(seed ^ 0x9E37_79B9_7F4A_7C15)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn usize_below(&mut self, bound: usize) -> usize {
        (self.next_u64() as usize) % bound
    }

    fn coin(&mut self) -> bool {
        self.next_u64() & 1 == 1
    }
}

struct OpenChecker {
    music: PathBuf,
    pool: PathBuf,
}

#[async_trait]
impl TargetChecker for OpenChecker {
    fn root_path(&self, target: Target) -> PathBuf {
        match target {
            Target::MusicRoot => self.music.clone(),
            Target::Pool => self.pool.clone(),
        }
    }

    async fn check_target(
        &self,
        _target: Target,
        root: &Path,
        tracker: Option<Arc<HandleTracker>>,
    ) -> CheckVerdict {
        let opened = match tracker {
            Some(t) => RootDir::open_tracked(root, t),
            None => RootDir::open(root),
        };
        match opened {
            Ok(dir) => CheckVerdict::Pass {
                root: root.to_path_buf(),
                root_dir: Arc::new(dir),
                ensure_top_dirs: Vec::new(),
            },
            Err(err) => CheckVerdict::Wait {
                root: root.to_path_buf(),
                line: err.to_string(),
                ask_proof: false,
            },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FaultRule {
    None,
    FailNextOpen(OsErrno),
    FailNextWriteOpen(OsErrno),
    FailNextRename(OsErrno),
    FailPostRestoreStat { errno: OsErrno },
    FailAllStats(OsErrno),
}

struct FaultFileOps {
    rule: Mutex<FaultRule>,
    watch_target: Mutex<Option<PathBuf>>,
    restored_seen: AtomicBool,
    fault_fired: AtomicBool,
    read_opens: AtomicUsize,
    write_opens: AtomicUsize,
}

impl FaultFileOps {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            rule: Mutex::new(FaultRule::None),
            watch_target: Mutex::new(None),
            restored_seen: AtomicBool::new(false),
            fault_fired: AtomicBool::new(false),
            read_opens: AtomicUsize::new(0),
            write_opens: AtomicUsize::new(0),
        })
    }

    fn clear(&self) {
        *self.rule.lock() = FaultRule::None;
        *self.watch_target.lock() = None;
        self.restored_seen.store(false, Ordering::SeqCst);
        self.fault_fired.store(false, Ordering::SeqCst);
        self.read_opens.store(0, Ordering::SeqCst);
        self.write_opens.store(0, Ordering::SeqCst);
    }

    fn arm_next_open(&self, errno: OsErrno) {
        self.clear();
        *self.rule.lock() = FaultRule::FailNextOpen(errno);
    }

    fn arm_next_write_open(&self, errno: OsErrno) {
        self.clear();
        *self.rule.lock() = FaultRule::FailNextWriteOpen(errno);
    }

    fn arm_next_rename(&self, errno: OsErrno) {
        self.clear();
        *self.rule.lock() = FaultRule::FailNextRename(errno);
    }

    fn arm_post_restore_stat(&self, target: PathBuf, errno: OsErrno) {
        self.clear();
        *self.watch_target.lock() = Some(target);
        *self.rule.lock() = FaultRule::FailPostRestoreStat { errno };
    }

    fn arm_all_stats(&self, errno: OsErrno) {
        self.clear();
        *self.rule.lock() = FaultRule::FailAllStats(errno);
    }

    fn fired(&self) -> bool {
        self.fault_fired.load(Ordering::SeqCst)
    }

    fn read_opens(&self) -> usize {
        self.read_opens.load(Ordering::SeqCst)
    }

    fn write_opens(&self) -> usize {
        self.write_opens.load(Ordering::SeqCst)
    }

    fn note_rename_target(&self, to: OpPath<'_>) {
        if let Some(target) = self.watch_target.lock().as_ref()
            && target.ends_with(to.display_path())
        {
            self.restored_seen.store(true, Ordering::SeqCst);
        }
    }
}

impl FileOps for FaultFileOps {
    fn stat_at(&self, path: OpPath<'_>) -> Result<FileStat, OpError> {
        let mut guard = self.rule.lock();
        match *guard {
            FaultRule::FailAllStats(errno) => {
                self.fault_fired.store(true, Ordering::SeqCst);
                return Err(OpError::from_errno(errno));
            }
            FaultRule::FailPostRestoreStat { errno }
                if self.restored_seen.load(Ordering::SeqCst)
                    && !self.fault_fired.swap(true, Ordering::SeqCst) =>
            {
                *guard = FaultRule::None;
                return Err(OpError::from_errno(errno));
            }
            _ => {}
        }
        drop(guard);
        RealFileOps.stat_at(path)
    }

    fn open_at(&self, path: OpPath<'_>, mode: OpenMode) -> Result<fs::File, OpError> {
        let is_read = matches!(mode, OpenMode::Read);
        if is_read {
            self.read_opens.fetch_add(1, Ordering::SeqCst);
        } else {
            self.write_opens.fetch_add(1, Ordering::SeqCst);
        }
        let mut guard = self.rule.lock();
        match *guard {
            FaultRule::FailNextOpen(errno) => {
                *guard = FaultRule::None;
                self.fault_fired.store(true, Ordering::SeqCst);
                return Err(OpError::from_errno(errno));
            }
            FaultRule::FailNextWriteOpen(errno) if !is_read => {
                *guard = FaultRule::None;
                self.fault_fired.store(true, Ordering::SeqCst);
                return Err(OpError::from_errno(errno));
            }
            _ => {}
        }
        drop(guard);
        RealFileOps.open_at(path, mode)
    }

    fn rename_at(&self, from: OpPath<'_>, to: OpPath<'_>) -> Result<(), OpError> {
        let mut guard = self.rule.lock();
        if let FaultRule::FailNextRename(errno) = *guard {
            *guard = FaultRule::None;
            self.fault_fired.store(true, Ordering::SeqCst);
            return Err(OpError::from_errno(errno));
        }
        drop(guard);
        let res = RealFileOps.rename_at(from, to);
        if res.is_ok() {
            self.note_rename_target(to);
        }
        res
    }

    fn rename_noreplace_at(&self, from: OpPath<'_>, to: OpPath<'_>) -> Result<(), OpError> {
        let res = RealFileOps.rename_noreplace_at(from, to);
        if res.is_ok() {
            self.note_rename_target(to);
        }
        res
    }
}

struct NoopMusicReports;

impl MusicReports for NoopMusicReports {
    fn report(&self, _event: MusicEvent) {}
}

struct ExtractorCopyCheck {
    extractor: Arc<RustExtractor>,
}

impl ExtractorCopyCheck {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            extractor: RustExtractor::new(None),
        })
    }

    fn extract_props(&self, reader: &mut dyn ReadSeek, path: &Path) -> Result<AudioProperties, String> {
        let size = reader
            .seek(std::io::SeekFrom::End(0))
            .map_err(|e| e.to_string())?;
        reader
            .seek(std::io::SeekFrom::Start(0))
            .map_err(|e| e.to_string())?;
        let name = LibPath::from_bytes(
            path.file_name()
                .map(|n| n.as_encoded_bytes().to_vec())
                .unwrap_or_else(|| b"track.flac".to_vec()),
        );
        self.extractor
            .extract(reader, &name, size, &ParseBudget::new())
            .map(|r| r.audio)
            .map_err(|e| e.to_string())
    }
}

impl CopyCheck for ExtractorCopyCheck {
    fn same_audio(
        &self,
        original: &mut dyn ReadSeek,
        copy: &mut dyn ReadSeek,
        path: &Path,
    ) -> Result<(), String> {
        const SAME_LENGTH_MS: i64 = 100;
        let before = self.extract_props(original, path)?;
        let after = self.extract_props(copy, path)?;
        if after.codec != before.codec {
            return Err(format!(
                "audio codec drifted: {} vs {}",
                before.codec, after.codec
            ));
        }
        if (after.duration_ms - before.duration_ms).abs() > SAME_LENGTH_MS {
            return Err(format!(
                "audio duration drifted: {} ms vs {} ms",
                before.duration_ms, after.duration_ms
            ));
        }
        if before.sample_rate != after.sample_rate || before.channels != after.channels {
            return Err(format!("audio properties drifted: {before:?} vs {after:?}"));
        }
        Ok(())
    }
}

struct SeedEnv {
    _tmp: tempfile::TempDir,
    music: PathBuf,
    data: PathBuf,
    outside_sentinel: PathBuf,
    outside_bytes: Vec<u8>,
    settings: Arc<SettingsStore>,
    ops: Arc<FaultFileOps>,
    journal: Arc<FileTagJournal>,
    tag_env: Arc<TagCommitEnv>,
    gate: Arc<PlacementGate>,
    spawner: RootSpawner,
    passes: PassSet,
}

impl SeedEnv {
    fn mint_passes(
        seed: u64,
        rt: &tokio::runtime::Runtime,
        gate: &Arc<PlacementGate>,
        spawner: &RootSpawner,
    ) -> PassSet {
        rt.block_on(async {
            let gate_inner = Arc::clone(gate);
            let (tx, rx) = std::sync::mpsc::channel();
            let _root_handle = spawner.spawn_top(move |mut unlocked| async move {
                let outcome = gate_inner
                    .point_one(&mut unlocked, TargetSet::music_root(), &GateCancel::none())
                    .await;
                let _ = tx.send(outcome);
            });
            let checked = loop {
                match rx.try_recv() {
                    Ok(outcome) => break outcome,
                    Err(std::sync::mpsc::TryRecvError::Empty) => tokio::task::yield_now().await,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        panic!("seed {seed}: point_one task disconnected")
                    }
                }
            };
            match checked {
                PointOneOutcome::Pass(pass) => pass.into_passes(),
                other => panic!("seed {seed}: gate did not open: {other:?}"),
            }
        })
    }

    fn refresh_passes(&mut self, seed: u64, rt: &tokio::runtime::Runtime) {
        self.passes = Self::mint_passes(seed, rt, &self.gate, &self.spawner);
    }

    fn new(seed: u64, rt: &tokio::runtime::Runtime) -> Self {
        let tmp = if let Ok(base) = std::env::var("OCTO_DST_TMPDIR") {
            let _ = fs::create_dir_all(&base);
            tempfile::tempdir_in(&base).expect("tempdir_in")
        } else {
            tempfile::tempdir().expect("tempdir")
        };
        let music = tmp.path().join("music");
        let pool = tmp.path().join("pool");
        let data = tmp.path().join("data");
        fs::create_dir_all(&music).expect("music dir");
        fs::create_dir_all(&pool).expect("pool dir");
        fs::create_dir_all(&data).expect("data dir");

        let outside_sentinel = tmp.path().join("outside_secret.txt");
        let outside_bytes = format!("sentinel-bytes-seed-{seed}").into_bytes();
        fs::write(&outside_sentinel, &outside_bytes).expect("write outside sentinel");

        let settings = Arc::new(SettingsStore::for_tests_in(
            AppSettings::default(),
            &[(
                "Library__DownloadPath".to_string(),
                music.to_string_lossy().into_owned(),
            )],
        ));
        let ops = FaultFileOps::new();
        let journal = Arc::new(FileTagJournal::open(&data).expect("open FileTagJournal"));
        let tag_env = Arc::new(TagCommitEnv {
            journal: Arc::clone(&journal) as Arc<dyn TagJournal>,
            locks: file_locks(),
            streams: Arc::new(StreamRegistry::default()),
            check: ExtractorCopyCheck::new(),
            space: Arc::new(RealFreeSpace),
            door: None,
            stream_wait: Duration::from_secs(2),
            cancel: CancellationToken::new(),
        });

        let checker = Arc::new(OpenChecker {
            music: music.clone(),
            pool: pool.clone(),
        });
        let locks = Locks::new();
        let token = CancellationToken::new();
        let spawner = RootSpawner::new(locks.clone(), token.clone());
        let music_folder = MusicFolder::new(&settings);
        let gate = PlacementGate::with_options(
            Arc::clone(&settings),
            music_folder,
            locks,
            spawner.clone(),
            token,
            GateOptions {
                checker: Some(checker),
                file_ops: Some(Arc::clone(&ops) as Arc<dyn FileOps>),
                ..Default::default()
            },
        );
        let noop_sink: MusicSink = Arc::new(NoopMusicReports);
        gate.set_write_hooks(WriteHooks {
            sink: noop_sink,
            tags: Some(Arc::clone(&tag_env)),
        });

        let passes = Self::mint_passes(seed, rt, &gate, &spawner);

        Self {
            _tmp: tmp,
            music,
            data,
            outside_sentinel,
            outside_bytes,
            settings,
            ops,
            journal,
            tag_env,
            gate,
            spawner,
            passes,
        }
    }
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().into()
}

fn audio_payload_digest(fmt: AudioFormat, bytes: &[u8]) -> Option<[u8; 32]> {
    match fmt {
        AudioFormat::Flac => {
            if bytes.len() < 4 || &bytes[..4] != b"fLaC" {
                return None;
            }
            let mut pos = 4usize;
            while pos + 4 <= bytes.len() {
                let header = bytes[pos];
                let is_last = (header & 0x80) != 0;
                let len = ((bytes[pos + 1] as usize) << 16)
                    | ((bytes[pos + 2] as usize) << 8)
                    | (bytes[pos + 3] as usize);
                pos = pos.checked_add(4)?.checked_add(len)?;
                if pos > bytes.len() {
                    return None;
                }
                if is_last {
                    return Some(sha256_bytes(&bytes[pos..]));
                }
            }
            None
        }
        AudioFormat::Wav => {
            if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
                return None;
            }
            let mut pos = 12usize;
            while pos + 8 <= bytes.len() {
                let id = &bytes[pos..pos + 4];
                let size = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().ok()?) as usize;
                let end = pos.checked_add(8)?.checked_add(size)?;
                if end > bytes.len() {
                    return None;
                }
                if id == b"data" {
                    return Some(sha256_bytes(&bytes[pos + 8..end]));
                }
                pos = end + (size & 1);
            }
            None
        }
        AudioFormat::Aiff => {
            if bytes.len() < 12 || &bytes[..4] != b"FORM" || &bytes[8..12] != b"AIFF" {
                return None;
            }
            let mut pos = 12usize;
            while pos + 8 <= bytes.len() {
                let id = &bytes[pos..pos + 4];
                let size = u32::from_be_bytes(bytes[pos + 4..pos + 8].try_into().ok()?) as usize;
                let end = pos.checked_add(8)?.checked_add(size)?;
                if end > bytes.len() {
                    return None;
                }
                if id == b"SSND" {
                    return Some(sha256_bytes(&bytes[pos + 8..end]));
                }
                pos = end + (size & 1);
            }
            None
        }
        _ => None,
    }
}

fn verify_audio_file(
    seed: u64,
    path: &Path,
    fmt: AudioFormat,
    expected_title: Option<&str>,
    expected_cover: Option<&[u8]>,
    expected_payload_digest: Option<[u8; 32]>,
) {
    let bytes = fs::read(path).unwrap_or_else(|e| panic!("seed {seed}: read {}: {e}", path.display()));
    assert!(
        !bytes.is_empty(),
        "seed {seed}: audio file {} must never be empty",
        path.display()
    );
    let probed = Probe::open(path)
        .unwrap_or_else(|e| panic!("seed {seed}: probe open {}: {e}", path.display()))
        .read()
        .unwrap_or_else(|e| panic!("seed {seed}: lofty parse {}: {e}", path.display()));
    let props = probed.properties();
    let expected_props = FIXTURES.props(fmt);
    assert_eq!(
        props.duration(),
        expected_props.duration,
        "seed {seed}: duration drifted for {} ({fmt:?})",
        path.display()
    );
    assert_eq!(
        props.sample_rate(),
        expected_props.sample_rate,
        "seed {seed}: sample_rate drifted for {} ({fmt:?})",
        path.display()
    );
    assert_eq!(
        props.channels(),
        expected_props.channels,
        "seed {seed}: channels drifted for {} ({fmt:?})",
        path.display()
    );

    let tag_file =
        TagFile::open(path).unwrap_or_else(|e| panic!("seed {seed}: TagFile::open {}: {e}", path.display()));
    if let Some(title) = expected_title {
        assert_eq!(
            tag_file.title().as_deref(),
            Some(title),
            "seed {seed}: title mismatch for {} ({fmt:?})",
            path.display()
        );
    }
    if let Some(cover) = expected_cover {
        let got = front_cover(&tag_file)
            .unwrap_or_else(|| panic!("seed {seed}: expected embedded cover on {}", path.display()));
        assert_eq!(
            got.data.as_slice(),
            cover,
            "seed {seed}: embedded cover bytes mismatch on {}",
            path.display()
        );
    }
    if let Some(expected_digest) = expected_payload_digest {
        let actual = audio_payload_digest(fmt, &bytes)
            .unwrap_or_else(|| panic!("seed {seed}: payload parse failed on {}", path.display()));
        assert_eq!(
            actual,
            expected_digest,
            "seed {seed}: audio payload bytes mutated on {}",
            path.display()
        );
    }
}

fn scenario_tags_and_journal_recovery(seed: u64, rng: &mut SplitMix64, env: &SeedEnv, fmt: AudioFormat) {
    let dir = env.music.join("Artist/Album");
    fs::create_dir_all(&dir).expect("album dir");
    let track = dir.join(format!("track.{ext}", ext = fmt.ext()));
    let original = FIXTURES.bytes(fmt).to_vec();
    let payload_digest = audio_payload_digest(fmt, &original);
    fs::write(&track, &original).expect("seed audio");

    let title_v1 = format!("Seed-{seed}-Alpha");
    let artist_v1 = format!("Artist-{}", rng.next_u64() % 997);
    let embed = fmt.supports_embedded_cover() && rng.coin();
    let cover_bytes = FIXTURES.cover_png.clone();
    let cover_mime = cover_image::mime_type(&cover_bytes).to_string();

    let t1 = title_v1.clone();
    let a1 = artist_v1.clone();
    let c1 = cover_bytes.clone();
    let m1 = cover_mime.clone();
    commit_tags(&env.passes, &format!("run-{seed}-1"), &track, &mut |f| {
        f.set_title(Some(&t1));
        f.set_performers(std::slice::from_ref(&a1));
        f.set_album(Some("Album One"));
        if embed {
            embed_cover(f, c1.clone(), &m1);
        }
        Ok(())
    })
    .unwrap_or_else(|e| panic!("seed {seed} ({fmt:?}): commit_tags v1 failed: {e}"));

    verify_audio_file(
        seed,
        &track,
        fmt,
        Some(&title_v1),
        embed.then_some(cover_bytes.as_slice()),
        payload_digest,
    );

    let pre_fault = fs::read(&track).expect("read pre-fault");
    let pre_fault_hash = sha256_bytes(&pre_fault);

    let fault_errno = if rng.coin() {
        OsErrno::NoSpc
    } else {
        OsErrno::Acces
    };
    let huge_title = format!("Must-Not-Half-Write-{}", "X".repeat(16 * 1024));

    env.ops.arm_next_write_open(fault_errno);
    let write_fault_res = commit_tags(&env.passes, &format!("run-{seed}-wfault"), &track, &mut |f| {
        f.set_title(Some(&huge_title));
        Ok(())
    });
    assert!(
        write_fault_res.is_err(),
        "seed {seed} ({fmt:?}): write-mode open fault must fail commit_tags"
    );
    assert!(
        env.ops.fired(),
        "seed {seed} ({fmt:?}): write-mode open fault must fire"
    );
    assert!(
        env.ops.read_opens() >= 2,
        "seed {seed} ({fmt:?}): commit_tags must proceed past open_read before write fault"
    );
    assert!(
        env.ops.write_opens() >= 1,
        "seed {seed} ({fmt:?}): commit_tags must attempt temp write open"
    );
    env.ops.clear();
    assert!(
        env.journal.open_intents().expect("open_intents").is_empty(),
        "seed {seed} ({fmt:?}): write-open fault must close copy intent cleanly"
    );
    for entry in fs::read_dir(&dir).expect("read dir after write fault").flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        assert!(
            !name.contains(".octo-edit-") && !name.starts_with(".octo-keep-") && !name.contains(".octo-tmp-"),
            "seed {seed} ({fmt:?}): write-open fault leaked staging file {name}"
        );
    }
    assert_eq!(
        sha256_bytes(&fs::read(&track).expect("read after write fault")),
        pre_fault_hash,
        "seed {seed} ({fmt:?}): write-open fault must leave file byte-identical"
    );

    let rename_errno = if rng.coin() {
        OsErrno::NoSpc
    } else {
        OsErrno::Acces
    };
    env.ops.arm_next_rename(rename_errno);
    let rename_fault_res = commit_tags(&env.passes, &format!("run-{seed}-rfault"), &track, &mut |f| {
        f.set_title(Some(&huge_title));
        Ok(())
    });
    assert!(
        rename_fault_res.is_err(),
        "seed {seed} ({fmt:?}): rename-phase fault must fail commit_tags"
    );
    assert!(
        env.ops.fired(),
        "seed {seed} ({fmt:?}): rename-phase fault must fire"
    );
    assert!(
        env.ops.read_opens() >= 2,
        "seed {seed} ({fmt:?}): commit_tags must proceed past open_read before rename fault"
    );
    assert!(
        env.ops.write_opens() >= 1,
        "seed {seed} ({fmt:?}): commit_tags must create temp copy before rename fault"
    );
    env.ops.clear();
    for entry in fs::read_dir(&dir).expect("read dir after rename fault").flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        assert!(
            !name.contains(".octo-edit-") && !name.starts_with(".octo-keep-") && !name.contains(".octo-tmp-"),
            "seed {seed} ({fmt:?}): rename-phase fault leaked staging file {name}"
        );
    }
    let settled_after_rename_fault = recover(&env.passes, &env.tag_env)
        .unwrap_or_else(|e| panic!("seed {seed} ({fmt:?}): recover after rename fault failed: {e}"));
    assert_eq!(
        settled_after_rename_fault.settled, 1,
        "seed {seed} ({fmt:?}): rename fault must settle its rename intent via recover"
    );
    assert!(settled_after_rename_fault.left.is_empty());
    assert!(
        env.journal.open_intents().expect("open_intents").is_empty(),
        "seed {seed} ({fmt:?}): all intents must be closed after rename-fault recovery"
    );
    let after_fault = fs::read(&track).expect("read after fault");
    assert_eq!(
        sha256_bytes(&after_fault),
        pre_fault_hash,
        "seed {seed} ({fmt:?}): failed commit_tags must leave file byte-identical"
    );

    if rng.coin() {
        let stat = gated_fs::stat(&env.passes, &track).expect("stat");
        let id = stat.id.expect("file id");
        let header_len = pre_fault.len().min(64) as u64;
        let key = env
            .journal
            .begin(&TagIntent {
                tier: Tier::Region,
                run: format!("crash-region-{seed}"),
                path: track.clone(),
                dev: id.dev,
                ino: id.ino,
                size: stat.size,
                temp: None,
                links: vec![],
                runs: vec![(0, header_len)],
                step: Step::Begun,
                temp_dev: None,
                temp_ino: None,
            })
            .expect("begin region intent");
        env.journal
            .write_backup(key, "region", &mut &pre_fault[..header_len as usize])
            .expect("write region backup");
        env.journal.step(key, Step::BackedUp).expect("step BackedUp");

        let mut torn = pre_fault.clone();
        for b in &mut torn[..header_len as usize] {
            *b ^= 0xA5;
        }
        fs::write(&track, &torn).expect("simulate torn header write");

        let corrupt_intent = env.data.join("tag-writes/99999.json");
        fs::write(&corrupt_intent, b"{truncated-json").expect("seed corrupt intent");

        let os_err_dir = env.data.join("tag-writes/88888.json");
        fs::create_dir(&os_err_dir).expect("seed dir for OS error");
        assert!(
            env.journal.open_intents().is_err(),
            "seed {seed}: OS read error must propagate without quarantining"
        );
        assert!(os_err_dir.is_dir());
        assert!(!env.data.join("tag-writes/88888.json.corrupt").exists());
        fs::remove_dir(&os_err_dir).expect("remove dir");

        let recovered = recover(&env.passes, &env.tag_env)
            .unwrap_or_else(|e| panic!("seed {seed}: region recover failed: {e}"));
        assert_eq!(recovered.settled, 1, "seed {seed}: expected 1 settled intent");
        assert!(recovered.left.is_empty());
        assert!(!corrupt_intent.exists());
        assert!(env.data.join("tag-writes/99999.json.corrupt").is_file());
        assert_eq!(
            fs::read(&track).expect("read recovered"),
            pre_fault,
            "seed {seed}: region recovery must restore pre-crash bytes exactly"
        );
        assert!(env.journal.open_intents().expect("open_intents").is_empty());
    } else {
        let stat = gated_fs::stat(&env.passes, &track).expect("stat");
        let id = stat.id.expect("file id");
        let staged_temp = dir.join(format!(".octo-edit-crash-{seed}-1"));
        fs::write(&staged_temp, &pre_fault).expect("write staged temp");
        let _key = env
            .journal
            .begin(&TagIntent {
                tier: Tier::Rename,
                run: format!("crash-rename-{seed}"),
                path: track.clone(),
                dev: id.dev,
                ino: id.ino,
                size: stat.size,
                temp: Some(staged_temp.clone()),
                links: vec![],
                runs: vec![],
                step: Step::Begun,
                temp_dev: None,
                temp_ino: None,
            })
            .expect("begin rename intent");

        let recovered = recover(&env.passes, &env.tag_env)
            .unwrap_or_else(|e| panic!("seed {seed}: rename recover failed: {e}"));
        assert_eq!(recovered.settled, 1);
        assert!(!staged_temp.exists(), "seed {seed}: staged temp must be cleaned");
        assert_eq!(fs::read(&track).expect("read after rename recover"), pre_fault);
        assert!(env.journal.open_intents().expect("open_intents").is_empty());
    }

    verify_audio_file(
        seed,
        &track,
        fmt,
        Some(&title_v1),
        embed.then_some(cover_bytes.as_slice()),
        payload_digest,
    );
}

fn scenario_sidecars_and_escape_attacks(
    seed: u64,
    rng: &mut SplitMix64,
    env: &mut SeedEnv,
    rt: &tokio::runtime::Runtime,
) {
    let dir = env.music.join("Artist/Album");
    fs::create_dir_all(&dir).expect("album dir");
    let lrc = dir.join("sidecar.lrc");
    let initial_lrc = format!(
        "{}\n[00:01.00] Seed {seed} initial lyrics\n",
        LyricsSidecarWriter::OCTO_MARK
    );
    gated_fs::write_atomic(&env.passes, &lrc, initial_lrc.as_bytes()).expect("initial write_atomic");
    assert_eq!(fs::read_to_string(&lrc).expect("read lrc"), initial_lrc);

    let cover_src = dir.join("cover_src.png");
    let cover_dst = dir.join("cover.png");
    gated_fs::write_atomic(&env.passes, &cover_src, &FIXTURES.cover_png).expect("write cover_src");
    gated_fs::copy_atomic(&env.passes, &cover_src, &cover_dst).expect("copy_atomic");
    assert_eq!(fs::read(&cover_dst).expect("read cover"), FIXTURES.cover_png);

    let lyrics_svc = Arc::new(LyricsService::new(Vec::new(), Arc::clone(&env.settings)));
    let writer = LyricsSidecarWriter::new(lyrics_svc, Arc::clone(&env.settings));
    let updated_lrc = format!(
        "{}\n[00:02.00] Seed {seed} restored lyrics\n",
        LyricsSidecarWriter::OCTO_MARK
    );
    let entry = LyricsUndoEntry {
        path: lrc.to_string_lossy().into_owned(),
        kind: LyricsUndoJournal::BESIDE.to_string(),
        before: Some(updated_lrc.clone()),
        run_id: format!("run-{seed}"),
        at_utc: Utc::now(),
    };
    let restored = writer
        .restore_with_pass(&env.passes, &entry)
        .expect("restore_with_pass");
    assert!(restored);
    assert_eq!(fs::read_to_string(&lrc).expect("read restored lrc"), updated_lrc);

    let errnos = [OsErrno::NoSpc, OsErrno::Acces, OsErrno::Io];
    let chosen_errno = errnos[rng.usize_below(errnos.len())];
    let fault_on_rename = rng.coin();
    if fault_on_rename {
        env.ops.arm_next_rename(chosen_errno);
    } else {
        env.ops.arm_next_open(chosen_errno);
    }
    let write_res = gated_fs::write_atomic(&env.passes, &lrc, b"[by:Octo]\n[00:09.00] Failed\n");
    let write_err = write_res.expect_err("injected fault must fail write_atomic");
    assert!(env.ops.fired());
    env.ops.clear();
    if chosen_errno == OsErrno::Io {
        assert!(write_err.as_root_file().is_some_and(RootFileError::is_lost_disk));
        env.refresh_passes(seed, rt);
        if fault_on_rename {
            for entry in fs::read_dir(&dir).expect("read dir").flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.contains(".octo-tmp-") {
                    fs::remove_file(entry.path()).expect("remove lost-disk orphan temp after remount");
                }
            }
        }
    } else {
        for entry in fs::read_dir(&dir).expect("read dir").flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            assert!(
                !name.contains(".octo-tmp-"),
                "seed {seed}: non-lost-disk {chosen_errno:?} left stray temp {name}"
            );
        }
    }
    assert_eq!(
        fs::read_to_string(&lrc).expect("existing lrc must stay intact"),
        updated_lrc
    );

    env.ops.arm_next_rename(OsErrno::NoSpc);
    let copy_res = gated_fs::copy_atomic(&env.passes, &cover_src, &cover_dst);
    assert!(
        copy_res.is_err(),
        "seed {seed}: ENOSPC on rename must fail copy_atomic"
    );
    env.ops.clear();
    assert_eq!(
        fs::read(&cover_dst).expect("existing cover must stay intact"),
        FIXTURES.cover_png
    );

    let dotdot_escape = env.music.join("../outside_secret.txt");
    assert!(
        gated_fs::write_atomic(&env.passes, &dotdot_escape, b"pwned").is_err(),
        "seed {seed}: .. traversal write_atomic must be refused"
    );
    assert!(
        gated_fs::copy_atomic(&env.passes, &cover_src, &dotdot_escape).is_err(),
        "seed {seed}: .. traversal copy_atomic must be refused"
    );
    assert_eq!(
        fs::read(&env.outside_sentinel).expect("outside sentinel"),
        env.outside_bytes
    );

    #[cfg(unix)]
    {
        let link_escape = dir.join("evil_link.txt");
        let _ = fs::remove_file(&link_escape);
        std::os::unix::fs::symlink(&env.outside_sentinel, &link_escape).expect("create symlink");
        let _ = gated_fs::write_atomic(&env.passes, &link_escape, b"pwned-via-symlink");
        assert_eq!(
            fs::read(&env.outside_sentinel).expect("outside sentinel after symlink write"),
            env.outside_bytes,
            "seed {seed}: write_atomic through symlink must never overwrite outside target"
        );
        let _ = fs::remove_file(&link_escape);

        let link_dir = dir.join("evil_dir");
        let _ = fs::remove_file(&link_dir);
        std::os::unix::fs::symlink(env.outside_sentinel.parent().expect("tmp root"), &link_dir)
            .expect("create dir symlink");
        assert!(
            gated_fs::write_atomic(&env.passes, link_dir.join("outside_secret.txt"), b"pwned-dir").is_err(),
            "seed {seed}: write_atomic through symlinked parent dir must be refused"
        );
        assert_eq!(
            fs::read(&env.outside_sentinel).expect("outside sentinel after dir symlink"),
            env.outside_bytes
        );
        let _ = fs::remove_file(&link_dir);
    }
}

fn scenario_quarantine_and_keep_marks_rollback(
    seed: u64,
    env: &mut SeedEnv,
    rt: &tokio::runtime::Runtime,
    fmt: AudioFormat,
) {
    let dir = env.music.join("QuarantineArtist/Album");
    fs::create_dir_all(&dir).expect("quarantine dir");
    let target = dir.join(format!("song.{ext}", ext = fmt.ext()));
    let sidecar = dir.join("song.lrc");
    let orig_audio = FIXTURES.bytes(fmt).to_vec();
    let orig_lrc = format!("[by:Octo]\n[00:05.00] Seed {seed} quarantine sidecar\n").into_bytes();
    fs::write(&target, &orig_audio).expect("seed audio");
    fs::write(&sidecar, &orig_lrc).expect("seed sidecar");

    let root_str = env.music.to_string_lossy().into_owned();
    let quarantine = LibraryActionQuarantine::new(Arc::clone(&env.settings));
    let resolved = ResolvedSongFile {
        navidrome_id: format!("nd-{seed}"),
        absolute_path: target.to_string_lossy().into_owned(),
        size_bytes: orig_audio.len() as i64,
        title: format!("Song {seed}"),
        artist: "QuarantineArtist".to_string(),
        album: "Album".to_string(),
        suffix: fmt.ext().to_string(),
        duration_seconds: Some(2),
        source: PathSource::LocalMappings,
        album_artist: None,
        raw_path: None,
        library_id: Some(1),
    };

    let trashed = quarantine
        .move_file_with_sidecars_with_pass(
            &env.passes,
            &resolved,
            &root_str,
            LibraryAction::Delete,
            "alice",
            true,
            None,
        )
        .expect("quarantine move");
    assert!(trashed.moved, "seed {seed}: quarantine move must succeed");
    assert!(!target.exists());
    assert!(!sidecar.exists());
    let trash_path = trashed.quarantine_path.expect("trash destination");
    assert_eq!(fs::read(&trash_path).expect("trashed bytes"), orig_audio);

    let restored = quarantine
        .restore_with_pass(&env.passes, &trash_path, Some(&root_str))
        .expect("put back");
    assert!(restored.moved, "seed {seed}: put back must succeed");
    assert_eq!(fs::read(&target).expect("restored audio"), orig_audio);
    assert_eq!(fs::read(&sidecar).expect("restored sidecar"), orig_lrc);

    let trashed2 = quarantine
        .move_file_with_sidecars_with_pass(
            &env.passes,
            &resolved,
            &root_str,
            LibraryAction::Delete,
            "alice",
            true,
            None,
        )
        .expect("second quarantine");
    assert!(trashed2.moved);
    let trash_path2 = trashed2.quarantine_path.expect("trash2 path");

    let replacement_audio = FIXTURES.bytes(AudioFormat::Flac).to_vec();
    fs::write(&target, &replacement_audio).expect("place moved-in copy");

    let missing_trash = env
        .music
        .join(".octo-trash/2026-01-01/missing.flac")
        .to_string_lossy()
        .into_owned();
    let refused = rollback_target_from_trash(&env.passes, &quarantine, &target, &missing_trash, &root_str)
        .expect("missing trash returns refusal");
    assert!(!refused.moved);
    assert_eq!(
        fs::read(&target).expect("moved-in copy intact on refusal"),
        replacement_audio
    );

    env.ops.arm_post_restore_stat(target.clone(), OsErrno::Acces);
    let err = rollback_target_from_trash(&env.passes, &quarantine, &target, &trash_path2, &root_str)
        .expect_err("post-restore error must propagate");
    assert!(!err.as_root_file().is_some_and(RootFileError::is_lost_disk));
    assert!(env.ops.fired());
    env.ops.clear();
    assert_eq!(
        fs::read(&target).expect("restored original must never be overwritten"),
        orig_audio,
        "seed {seed}: rollback must never overwrite restored original audio"
    );

    let mut aside_paths = Vec::new();
    for entry in fs::read_dir(&dir).expect("read dir").flatten() {
        let p = entry.path();
        if p != target && p != sidecar {
            aside_paths.push(p);
        }
    }
    assert_eq!(aside_paths.len(), 1, "seed {seed}: aside preserves moved-in copy");
    assert_eq!(fs::read(&aside_paths[0]).expect("aside bytes"), replacement_audio);
    fs::remove_file(&aside_paths[0]).expect("clean aside");

    let lost_target = dir.join("lost_target.flac");
    fs::write(&lost_target, &replacement_audio).expect("write lost_target");
    env.ops.arm_all_stats(OsErrno::Stale);
    let lost_err =
        rollback_target_from_trash(&env.passes, &quarantine, &lost_target, &trash_path2, &root_str)
            .expect_err("lost disk must fail");
    assert!(lost_err.as_root_file().is_some_and(RootFileError::is_lost_disk));
    env.ops.clear();
    env.refresh_passes(seed, rt);
    assert!(!lost_target.exists(), "seed {seed}: lost-disk must not undo_move");
    let mut cleaned = 0usize;
    for entry in fs::read_dir(&dir).expect("read dir").flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(".octo-keep-") {
            fs::remove_file(entry.path()).expect("clean lost-disk aside");
            cleaned += 1;
        }
    }
    assert_eq!(
        cleaned, 1,
        "seed {seed}: lost-disk rollback must leave exactly 1 .octo-keep- aside file"
    );

    let _ = quarantine
        .sweep_all_with_pass(&env.passes, &root_str)
        .expect("empty trash");
}

fn scenario_concurrent_readers(seed: u64, env: &SeedEnv, fmt: AudioFormat) {
    let dir = env.music.join("Concurrent/Album");
    fs::create_dir_all(&dir).expect("concurrent dir");
    let track = dir.join(format!("stream.{ext}", ext = fmt.ext()));
    let sidecar = dir.join("stream.lrc");

    let initial_audio = FIXTURES.bytes(fmt).to_vec();
    let payload_digest = audio_payload_digest(fmt, &initial_audio);
    fs::write(&track, &initial_audio).expect("seed stream audio");

    let mut valid_lrcs: HashSet<Vec<u8>> = HashSet::new();
    let v0 = format!("[by:Octo]\n[00:00.00] seed {seed} v0\n").into_bytes();
    gated_fs::write_atomic(&env.passes, &sidecar, &v0).expect("seed sidecar");
    valid_lrcs.insert(v0);
    for round in 1..=6usize {
        valid_lrcs.insert(
            format!(
                "[by:Octo]\n[00:{round:02}.00] seed {seed} round {round} {}",
                "x".repeat(round * 32)
            )
            .into_bytes(),
        );
    }

    let stop = Arc::new(AtomicBool::new(false));
    let reads_done = Arc::new(AtomicUsize::new(0));
    let stop_reader = Arc::clone(&stop);
    let reads_counter = Arc::clone(&reads_done);
    let track_reader = track.clone();
    let sidecar_reader = sidecar.clone();
    let valid_lrcs_reader = Arc::new(valid_lrcs);

    let reader_thread = std::thread::spawn(move || {
        while !stop_reader.load(Ordering::Acquire) {
            let lrc_bytes = fs::read(&sidecar_reader).expect("atomic sidecar must always be readable");
            assert!(
                !lrc_bytes.is_empty(),
                "seed {seed}: concurrent reader observed zero-length sidecar"
            );
            assert!(
                valid_lrcs_reader.contains(&lrc_bytes),
                "seed {seed}: concurrent reader observed torn sidecar ({} bytes)",
                lrc_bytes.len()
            );

            with_header_lock(&track_reader, || {
                let mut f = fs::File::open(&track_reader).expect("open audio for read");
                let mut buf = Vec::new();
                f.read_to_end(&mut buf).expect("read audio bytes");
                assert!(
                    !buf.is_empty(),
                    "seed {seed}: concurrent reader observed zero-length audio"
                );
                let _ = TagFile::open(&track_reader)
                    .unwrap_or_else(|e| panic!("seed {seed}: concurrent reader saw corrupt audio: {e}"));
            });
            reads_counter.fetch_add(1, Ordering::Release);
        }
    });

    while reads_done.load(Ordering::Acquire) == 0 {
        std::thread::yield_now();
    }

    for round in 1..=6usize {
        let next_lrc = format!(
            "[by:Octo]\n[00:{round:02}.00] seed {seed} round {round} {}",
            "x".repeat(round * 32)
        );
        gated_fs::write_atomic(&env.passes, &sidecar, next_lrc.as_bytes()).expect("atomic sidecar swap");

        let title = format!("Stream-{seed}-R{round}");
        commit_tags(&env.passes, &format!("conc-{seed}-{round}"), &track, &mut |f| {
            f.set_title(Some(&title));
            Ok(())
        })
        .unwrap_or_else(|e| panic!("seed {seed} round {round}: commit_tags failed: {e}"));
    }

    stop.store(true, Ordering::Release);
    reader_thread.join().expect("reader thread clean");
    assert!(
        reads_done.load(Ordering::Acquire) > 0,
        "seed {seed}: concurrent reader must complete at least one read"
    );

    verify_audio_file(
        seed,
        &track,
        fmt,
        Some(&format!("Stream-{seed}-R6")),
        None,
        payload_digest,
    );
}

fn audit_tree_invariants(seed: u64, root: &Path) {
    fn walk(seed: u64, dir: &Path) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            assert!(
                !name.contains(".octo-tmp-")
                    && !name.contains(".octo-edit-")
                    && !name.starts_with(".octo-keep-")
                    && !name.ends_with(".tmp"),
                "seed {seed}: stray temp file left behind at {}",
                path.display()
            );
            if path.is_dir() {
                walk(seed, &path);
            } else if path.is_file() {
                let ext = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if matches!(
                    ext.as_str(),
                    "flac" | "mp3" | "m4a" | "ogg" | "opus" | "wav" | "aiff"
                ) {
                    let meta = fs::metadata(&path).expect("audio metadata");
                    assert!(
                        meta.len() > 0,
                        "seed {seed}: zero-byte audio file at {}",
                        path.display()
                    );
                    TagFile::open(&path).unwrap_or_else(|e| {
                        panic!(
                            "seed {seed}: final audit failed TagFile::open on {}: {e}",
                            path.display()
                        )
                    });
                }
            }
        }
    }
    walk(seed, root);
}

fn run_seed(seed: u64, rt: &tokio::runtime::Runtime) {
    let mut rng = SplitMix64::new(seed);
    let mut env = SeedEnv::new(seed, rt);
    let fmt_primary = AudioFormat::ALL[(seed as usize) % AudioFormat::ALL.len()];
    let fmt_secondary = AudioFormat::ALL[((seed as usize) + 3) % AudioFormat::ALL.len()];

    scenario_tags_and_journal_recovery(seed, &mut rng, &env, fmt_primary);
    scenario_sidecars_and_escape_attacks(seed, &mut rng, &mut env, rt);
    scenario_quarantine_and_keep_marks_rollback(seed, &mut env, rt, fmt_secondary);
    scenario_concurrent_readers(seed, &env, fmt_primary);

    audit_tree_invariants(seed, &env.music);
    audit_tree_invariants(seed, &env.data);
    assert_eq!(
        fs::read(&env.outside_sentinel).expect("outside sentinel final"),
        env.outside_bytes,
        "seed {seed}: outside sentinel was modified"
    );
}

#[test]
fn file_safety_dst_suite() {
    let _ = &*FIXTURES;
    let (start, count) = if let Ok(single) = std::env::var("OCTO_FS_DST_SEED") {
        (
            single.parse::<u64>().expect("OCTO_FS_DST_SEED must be u64"),
            1usize,
        )
    } else {
        let start = std::env::var("OCTO_FS_DST_START")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0u64);
        let count = std::env::var("OCTO_FS_DST_COUNT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(64usize);
        (start, count)
    };

    let workers = std::env::var("OCTO_FS_DST_WORKERS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
                .clamp(1, 8)
        })
        .min(count.max(1));

    let next_idx = Arc::new(AtomicUsize::new(0));
    let mut handles = Vec::with_capacity(workers);
    for _ in 0..workers {
        let next = Arc::clone(&next_idx);
        handles.push(std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime");
            loop {
                let idx = next.fetch_add(1, Ordering::Relaxed);
                if idx >= count {
                    break;
                }
                let seed = start + idx as u64;
                run_seed(seed, &rt);
            }
        }));
    }

    for handle in handles {
        handle.join().expect("file_safety_dst worker panicked");
    }

    println!("file_safety_dst: {count} seeds passed, 0 corruptions, 0 data loss, 0 stray temps");
}
