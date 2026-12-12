//! What the heart gate's tests stand on: files whose sound is named in their own bytes, a printer
//! and a decoder that read that name, an AcoustID that answers each print by the name it was sent
//! under, a MusicBrainz that knows every recording id as itself, and the gate's service over them.

use std::collections::HashMap;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use octo_core::fingerprint::heart_gate::{
    AcquisitionOrigin, ExpectedSeconds, HeardReading, HeardRecord, HeardRecording, HeartGate,
};
use octo_core::fingerprint::heart_release::{CatalogAlbum, CatalogAlbumHit, CatalogTrack};
use octo_core::fingerprint::keyless::{ClipFound, KeylessClip, KeylessClipFacts};
use octo_core::settings::{AppSettings, SettingsStore, SoulseekSettings};
use octo_core::soulseek::soulseek_metadata_service::{RoutingKind, SoulseekRouting};
use octo_media::audio::RawFingerprint;
use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use url::Url;
use wiremock::matchers::{any, path_regex, query_param_contains};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use super::acoust_id_client::AcoustIdClient;
use super::acoust_id_rate_limit_handler::AcoustIdRateLimitHandler;
use super::acoust_id_rate_limiter::AcoustIdRateLimiter;
use super::catalog_clip::CatalogClip;
use super::checked_videos::{CheckedFacts, CheckedVideos};
use super::download_verification_service::{DownloadVerificationService, HeartParts};
use super::heard_master_check::{DecodeRun, Decoder, HeardMasterCheck};
use super::music_brainz_client::{CatalogQuestions, Lane, MusicBrainzClient};
use crate::services::common::soulseek_hold_store::SoulseekHoldStore;
use crate::services::metadata::deezer_metadata_service::{DeezerAsked, DeezerMetadataService};
use crate::services::metadata::deezer_rate_limit_handler::DeezerRateLimitHandler;
use crate::services::metadata::deezer_rate_limiter::DeezerRateLimiter;
use crate::services::prefetch::heard_samples::tests::{Rig, items_of, rig_in};
use crate::services::prefetch::heard_samples::{ITEM_SECONDS, Printer};
use crate::services::soulseek::rejected_peer_registry::RejectedPeerRegistry;
use crate::services::you_tube::YouTubeResolver;

/// Octo's own AcoustID key in these tests.
pub(crate) const OCTO_KEY: &str = "octo-key";

const MARK: &[u8] = b"OCTO-SOUND[";

/// The bytes that name a file's sound: `print` names its fingerprint (files of one print name
/// print alike), `master` its audio (files of one master name are one master, window by window),
/// and `answer` the name its print is sent to AcoustID under.
pub(crate) fn sound_bytes(print: &str, master: &str, answer: &str) -> Vec<u8> {
    let mut bytes = MARK.to_vec();
    bytes.extend_from_slice(format!("{print}|{master}|{answer}]").as_bytes());
    bytes
}

/// The sound a file's bytes name: (print, master, answer).
fn sound_in(bytes: &[u8]) -> Option<(String, String, String)> {
    let start = bytes.windows(MARK.len()).position(|w| w == MARK)? + MARK.len();
    let end = start + bytes[start..].iter().position(|b| *b == b']')?;
    let text = std::str::from_utf8(&bytes[start..end]).ok()?;
    let mut parts = text.split('|');
    Some((
        parts.next()?.to_string(),
        parts.next()?.to_string(),
        parts.next()?.to_string(),
    ))
}

/// A FLAC header that says `seconds` long, as a peer's file of that length lists.
pub(crate) fn flac_header(seconds: u64) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"fLaC");
    bytes.extend_from_slice(&[0x80, 0x00, 0x00, 0x22]);
    bytes.extend_from_slice(&[0x10, 0x00, 0x10, 0x00]);
    bytes.extend_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
    let (sample_rate, channels_minus_one, bits_minus_one): (u64, u64, u64) = (44100, 1, 15);
    let total_samples = 44100u64 * seconds;
    let packed = (sample_rate << 44) | (channels_minus_one << 41) | (bits_minus_one << 36) | total_samples;
    bytes.extend_from_slice(&packed.to_be_bytes());
    bytes.extend_from_slice(&[0u8; 16]);
    bytes
}

/// A FLAC of `seconds` at `path` whose sound is named, with `isrc` as its own ISRC tag.
pub(crate) fn sound_flac(path: &Path, seconds: u64, sound: &[u8], isrc: Option<&str>) {
    let mut bytes = flac_header(seconds);
    bytes.extend_from_slice(sound);
    std::fs::write(path, bytes).expect("the file is written");
    if let Some(isrc) = isrc {
        let mut file = octo_media::tags::TagFile::open(path).expect("the FLAC opens");
        octo_media::tags::tag_writer_extras::set_text(
            &mut file,
            octo_media::tags::TagFields::ISRC,
            Some(isrc),
        );
        file.save_fixture().expect("the tag is saved");
    }
}

/// [`sound_flac`] padded to at least 8 kbps of audio so `TagFile::open` reports `seconds`
/// instead of zero duration.
pub(crate) fn sound_flac_sized(path: &Path, seconds: u64, sound: &[u8], isrc: Option<&str>) {
    let mut bytes = flac_header(seconds);
    bytes.extend_from_slice(sound);
    bytes.extend(std::iter::repeat_n(0u8, (seconds * 1_024) as usize));
    std::fs::write(path, bytes).expect("the file is written");
    if let Some(isrc) = isrc {
        let mut file = octo_media::tags::TagFile::open(path).expect("the FLAC opens");
        octo_media::tags::tag_writer_extras::set_text(
            &mut file,
            octo_media::tags::TagFields::ISRC,
            Some(isrc),
        );
        file.save_fixture().expect("the tag is saved");
    }
}

fn seed_of(name: &str) -> u32 {
    name.bytes().fold(2_166_136_261u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(16_777_619)
    })
}

/// `seconds` of print items for a print name: one name, one print.
pub(crate) fn print_items(name: &str, seconds: f64) -> Vec<u32> {
    let mut x = seed_of(name);
    (0..(seconds / ITEM_SECONDS) as usize)
        .map(|_| {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            x
        })
        .collect()
}

/// Prints a file from the sound its bytes name, or a frozen `fpcalc -raw -json` print as it is.
/// A print name registered with [`SoundPrinter::register`] prints as the items given.
#[derive(Default)]
pub(crate) struct SoundPrinter {
    prints: Mutex<HashMap<String, Vec<u32>>>,
}

impl SoundPrinter {
    /// Files whose print is `name` print as `items`.
    pub(crate) fn register(&self, name: &str, items: Vec<u32>) {
        self.prints.lock().insert(name.to_string(), items);
    }

    /// The items files whose print is `name` print as.
    pub(crate) fn items(&self, name: &str) -> Vec<u32> {
        self.prints
            .lock()
            .get(name)
            .cloned()
            .unwrap_or_else(|| print_items(name, 240.0))
    }

    fn read(&self, path: &Path) -> Option<(Vec<u32>, String)> {
        let bytes = std::fs::read(path).ok()?;
        if let Some((print, _, answer)) = sound_in(&bytes) {
            return Some((self.items(&print), answer));
        }
        let items = items_of(path);
        let name = path.file_stem()?.to_string_lossy().to_string();
        (!items.is_empty()).then_some((items, name))
    }
}

#[async_trait]
impl Printer for SoundPrinter {
    async fn raw(&self, path: &Path, length_seconds: i32, _: i32) -> Option<RawFingerprint> {
        let (items, _) = self.read(path)?;
        let seconds = items.len() as f64 * ITEM_SECONDS;
        let kept = if length_seconds > 0 {
            items
                .into_iter()
                .take((f64::from(length_seconds) / ITEM_SECONDS) as usize)
                .collect()
        } else {
            items
        };
        Some(RawFingerprint { items: kept, seconds })
    }

    async fn compressed(&self, path: &Path, length_seconds: i32, _: i32) -> Option<(String, i32)> {
        let (items, answer) = self.read(path)?;
        let seconds = (items.len() as f64 * ITEM_SECONDS) as i32;
        let seconds = if length_seconds > 0 {
            seconds.min(length_seconds)
        } else {
            seconds
        };
        Some((answer, seconds))
    }
}

/// The seconds of audio a master decodes to: enough long windows for the heard-master rule.
const MASTER_SECONDS: f64 = 24.0;
const MASTER_RATE: f64 = 11_025.0;

/// A master's audio as `f32le` stereo at 11,025 Hz: beating sine voices and drum hits whose
/// pitches and times come from the master's name, so two names are two masters.
fn master_audio(name: &str) -> Vec<u8> {
    let mut x = seed_of(name);
    let mut noise = move || {
        x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        f64::from(x) / 4_294_967_296.0 * 2.0 - 1.0
    };
    let voices: Vec<(f64, f64, f64)> = (0..6)
        .map(|i| {
            let frequency = 110.0 * (1.0 + f64::from(i) * 0.5) * (1.0 + 0.2 * noise());
            (frequency, 0.5 + f64::from(i) * 0.25, -0.8 + f64::from(i) * 0.33)
        })
        .collect();
    let mut hits = vec![0.2];
    while *hits.last().expect("a hit") < MASTER_SECONDS {
        let gap = 0.3 + 0.4 * (noise() + 1.0) / 2.0;
        hits.push(hits.last().expect("a hit") + gap);
    }
    let frames = (MASTER_SECONDS * MASTER_RATE) as usize;
    let mut out = Vec::with_capacity(frames * 8);
    let mut last = 0;
    for i in 0..frames {
        let t = i as f64 / MASTER_RATE;
        let mut frame = [0.0f64; 2];
        for &(frequency, beat, pan) in &voices {
            let value = 0.15
                * (0.5 + 0.5 * (2.0 * std::f64::consts::PI * beat * t).cos())
                * (2.0 * std::f64::consts::PI * frequency * t).sin();
            frame[0] += value * ((pan + 1.0) * std::f64::consts::PI / 4.0).cos();
            frame[1] += value * ((pan + 1.0) * std::f64::consts::PI / 4.0).sin();
        }
        while last + 1 < hits.len() && hits[last + 1] <= t {
            last += 1;
        }
        if t >= hits[0] {
            let drum = noise() * 0.3 * (-(t - hits[last]) / 0.05).exp();
            frame[0] += drum;
            frame[1] += drum;
        }
        out.extend_from_slice(&(frame[0] as f32).to_le_bytes());
        out.extend_from_slice(&(frame[1] as f32).to_le_bytes());
    }
    out
}

/// Decodes a file to the master its bytes name; a file that names none decodes to nothing.
#[derive(Default)]
pub(crate) struct SoundDecoder {
    made: Mutex<HashMap<String, Arc<Vec<u8>>>>,
}

impl Decoder for SoundDecoder {
    fn open(&self, path: &Path) -> std::io::Result<DecodeRun> {
        let bytes = std::fs::read(path)?;
        let audio = match sound_in(&bytes) {
            Some((_, master, _)) => {
                let made = self.made.lock().get(&master).cloned();
                match made {
                    Some(audio) => audio,
                    None => {
                        let audio = Arc::new(master_audio(&master));
                        self.made.lock().insert(master, audio.clone());
                        audio
                    }
                }
            }
            None => Arc::new(Vec::new()),
        };
        Ok(DecodeRun {
            output: Box::new(Cursor::new(audio.as_ref().clone())),
            stop: Box::new(|| {}),
            wait: Box::new(|| true),
        })
    }
}

/// AcoustID, answering each lookup by the fingerprint it was sent: a body set for that name, else
/// a status set for it, else no entry.
#[derive(Clone, Default)]
pub(crate) struct AcoustIdByPrint {
    answers: Arc<Mutex<HashMap<String, (u16, String)>>>,
    asked: Arc<Mutex<Vec<String>>>,
}

impl AcoustIdByPrint {
    /// Prints sent as `name` are answered `body`.
    pub(crate) fn answer(&self, name: &str, body: &str) {
        self.answers
            .lock()
            .insert(name.to_string(), (200, body.to_string()));
    }

    /// Prints sent as `name` are answered with `status` and no body.
    pub(crate) fn status(&self, name: &str, status: u16) {
        self.answers
            .lock()
            .insert(name.to_string(), (status, String::new()));
    }

    /// The names prints were sent as, in order.
    pub(crate) fn asked(&self) -> Vec<String> {
        self.asked.lock().clone()
    }
}

impl Respond for AcoustIdByPrint {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let name = url::form_urlencoded::parse(&request.body)
            .find(|(key, _)| key == "fingerprint")
            .map(|(_, value)| value.into_owned())
            .unwrap_or_default();
        self.asked.lock().push(name.clone());
        match self.answers.lock().get(&name).cloned() {
            Some((200, body)) => ResponseTemplate::new(200).set_body_raw(body, "application/json"),
            Some((status, _)) => ResponseTemplate::new(status),
            None => {
                ResponseTemplate::new(200).set_body_raw(r#"{"status":"ok","results":[]}"#, "application/json")
            }
        }
    }
}

/// The frozen AcoustID answer `name` (a `gate/answers` file), as AcoustID sent it.
pub(crate) fn frozen_body(name: &str) -> String {
    let text =
        std::fs::read_to_string(gate_fixture(&format!("answers/{name}.json"))).expect("the frozen answer");
    let root: serde_json::Value = serde_json::from_str(&text).expect("JSON");
    root["answer"].to_string()
}

/// A file under the frozen gate fixtures.
pub(crate) fn gate_fixture(name: &str) -> PathBuf {
    PathBuf::from(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../octo-core/tests/fixtures/heart_album/gate"
    ))
    .join(name)
}

/// MusicBrainz, knowing every recording id as itself and each code by the recordings set for it;
/// any other question is one it does not answer.
#[derive(Clone, Default)]
pub(crate) struct MusicBrainzByQuestion {
    codes: Arc<Mutex<HashMap<String, (u16, String)>>>,
    asked: Arc<Mutex<Vec<String>>>,
}

impl MusicBrainzByQuestion {
    /// The code lookup of `code` answers `body`.
    pub(crate) fn code(&self, code: &str, body: &str) {
        self.codes
            .lock()
            .insert(code.to_string(), (200, body.to_string()));
    }

    /// The code lookup of `code` answers `status`.
    pub(crate) fn code_status(&self, code: &str, status: u16) {
        self.codes
            .lock()
            .insert(code.to_string(), (status, String::new()));
    }

    /// The paths asked, in order.
    pub(crate) fn asked(&self) -> Vec<String> {
        self.asked.lock().clone()
    }
}

impl Respond for MusicBrainzByQuestion {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let path = request.url.path().to_string();
        self.asked.lock().push(path.clone());
        if let Some(id) = path.strip_prefix("/ws/2/recording/") {
            return ResponseTemplate::new(200)
                .set_body_raw(format!(r#"{{"id":"{id}","title":"x"}}"#), "application/json");
        }
        if let Some(code) = path.strip_prefix("/ws/2/isrc/") {
            return match self.codes.lock().get(code).cloned() {
                Some((200, body)) => ResponseTemplate::new(200).set_body_raw(body, "application/json"),
                Some((status, _)) => ResponseTemplate::new(status),
                None => ResponseTemplate::new(404),
            };
        }
        // A search by an artist's name finds nobody, and an artist's aliases are not known.
        if path == "/ws/2/artist/" {
            return ResponseTemplate::new(200).set_body_raw(r#"{"artists":[]}"#, "application/json");
        }
        if path.starts_with("/ws/2/artist/")
            && request
                .url
                .query()
                .is_some_and(|query| query.contains("inc=aliases"))
        {
            return ResponseTemplate::new(404);
        }
        ResponseTemplate::new(500)
    }
}

/// A shim that names the channel's links on fresh facts.
pub(crate) const LINKED_SHIM: &str = "features=seconds,loudness,urgent,channels; shim=3; ytdlp=x; boot=b";
/// The channel id the linked channel's facts name.
pub(crate) const LINKED_CHANNEL: &str = "UCFyDhQ3yNr8eYl895l7nYJw";
/// The artist MusicBrainz relates the linked channel to.
pub(crate) const LINKED_ARTIST: &str = "e5fcf499-cef6-41c0-ba37-20d1f2c57552";

/// A shim too old to name the channel's links.
pub(crate) const OLD_SHIM: &str = "features=seconds,loudness,urgent; shim=2; ytdlp=x; boot=b";
/// The video the walrus row's person heard.
pub(crate) const WALRUS_VIDEO: &str = "AAAAAAAAAA1";

/// The heard `video`'s channel `name` by a fresh `/facts` of a shim that names its links, the
/// channel's id [`LINKED_CHANNEL`].
pub(crate) async fn linked_channel_facts(shim: &MockServer, video: &str, name: &str) {
    channel_facts_from(shim, video, name, LINKED_SHIM).await;
}

/// [`linked_channel_facts`] from a shim answering `features`.
pub(crate) async fn channel_facts_from(shim: &MockServer, video: &str, name: &str, features: &str) {
    Mock::given(wiremock::matchers::path("/facts"))
        .and(wiremock::matchers::query_param("id", video))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("X-Octo-Shim-Features", features)
                .set_body_raw(
                    format!(r#"{{"fresh":true,"channel":"{name}","channel_id":"{LINKED_CHANNEL}"}}"#),
                    "application/json",
                ),
        )
        .mount(shim)
        .await;
}

/// A MusicBrainz for the catalog's clip alone, at its own mock server, at a test's pace, keeping a
/// channel's answers `link_ttl`.
pub(crate) async fn clip_music_brainz(link_ttl: Duration) -> (MockServer, Arc<MusicBrainzClient>) {
    let server = MockServer::start().await;
    let base = Url::parse(&format!("{}/ws/2/", server.uri())).expect("parses");
    let quick = Duration::from_millis(5);
    let client = Arc::new(
        MusicBrainzClient::with_base_url(base)
            .with_pace(quick, Duration::from_millis(500), quick)
            .with_link_ttl(link_ttl),
    );
    (server, client)
}

/// MusicBrainz relates the linked channel to [`LINKED_ARTIST`], whose recordings of a title are
/// `title`, `ms` long.
pub(crate) async fn links_to_artist_with(server: &MockServer, title: &str, ms: i64) {
    let lookup = serde_json::json!({
        "resource": format!("https://www.youtube.com/channel/{LINKED_CHANNEL}"),
        "relations": [{
            "type": "youtube", "target-type": "artist", "ended": false,
            "artist": { "id": LINKED_ARTIST, "name": "Someone" },
        }],
    });
    Mock::given(wiremock::matchers::path("/ws/2/url"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(lookup.to_string(), "application/json"))
        .mount(server)
        .await;
    let recordings = serde_json::json!({ "recordings": [{
        "id": "00000000-0000-0000-0000-000000000001", "score": 100, "title": title, "length": ms,
        "artist-credit": [{ "name": "Someone", "artist": { "id": LINKED_ARTIST } }],
    }]});
    Mock::given(wiremock::matchers::path("/ws/2/recording/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(recordings.to_string(), "application/json"))
        .mount(server)
        .await;
}

/// The 2009 Walrus row, its catalog's length known, whose person heard [`WALRUS_VIDEO`] play the
/// 2023 mix (the clip reads it as this song by its sound) on a channel "Apple Corps Archive", which
/// does not name the Beatles, from a shim answering `features`. Answers the song's id and the
/// heard record.
pub(crate) async fn walrus_on_a_channel(rig: &GateRig, features: &str) -> (String, HeardRecord) {
    use octo_core::soulseek::soulseek_metadata_service::{RoutingKind, SoulseekRouting};

    const CODE: &str = "GBAYE0601638";
    let id = rig.rig.registry.register(SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some("The Beatles".into()),
        title: Some("I Am The Walrus (Remastered 2009)".into()),
        duration: Some(276),
        catalog_seconds: Some(276),
        catalog_seconds_from: Some(octo_core::soulseek::catalog_length::CatalogSource::Deezer),
        isrc: Some(CODE.into()),
        you_tube_id: Some(WALRUS_VIDEO.into()),
        ..Default::default()
    });
    let preview = format!("{}/clip/walrus-2009.mp3?hdnea=x", rig.shim.uri());
    Mock::given(wiremock::matchers::path(format!("/track/isrc:{CODE}")))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            format!(
                r#"{{"id":116,"title":"I Am The Walrus (Remastered 2009)","duration":276,"isrc":"{CODE}","preview":"{preview}","artist":{{"id":1,"name":"The Beatles"}},"album":{{"id":9,"title":"x"}}}}"#
            ),
            "application/json",
        ))
        .mount(&rig.shim)
        .await;
    let clip_print =
        std::fs::read(gate_fixture("../clip").join("walrus-2009-clip.json")).expect("the clip print");
    Mock::given(wiremock::matchers::path("/clip/walrus-2009.mp3"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(clip_print, "audio/mpeg"))
        .mount(&rig.shim)
        .await;
    let heard_print = items_of(&gate_fixture("prints/walrus-2023-240.json"));
    rig.printer.register("walrus-2023-heard", heard_print.clone());
    rig.shim_streams(
        WALRUS_VIDEO,
        sound_bytes("walrus-2023-heard", "walrus-2023-master", "-"),
    )
    .await;
    let source = octo_core::fingerprint::heart_gate::HeardSource::Video {
        id: WALRUS_VIDEO.into(),
        size: Some(4_000_000),
        content_type: "audio/mp4".into(),
        itag: None,
    };
    let sample_id = crate::services::prefetch::heard_samples::sample_id_of(&source);
    rig.rig.samples.store(
        &sample_id,
        &crate::services::prefetch::heard_samples::HeardPrints {
            raw: heard_print,
            compressed: "heard".into(),
            seconds: 240,
            whole: true,
            reaches_end: false,
        },
        Some(WALRUS_VIDEO),
    );
    channel_facts_from(&rig.shim, WALRUS_VIDEO, "Apple Corps Archive", features).await;
    let record = HeardRecord {
        heard_at: chrono::Utc::now(),
        source,
        sample_id: Some(sample_id),
        seconds: None,
        server_made: false,
    };
    (id, record)
}

/// How often the clip's MusicBrainz was asked at `path`.
pub(crate) async fn asked_at_path(server: &MockServer, path: &str) -> usize {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|request| request.url.path() == path)
        .count()
}

/// Deezer, never asked by these tests' identities.
pub(crate) struct NoCatalog;

#[async_trait]
impl CatalogQuestions for NoCatalog {
    async fn album_search(&self, _: &str, _: &str, _: Lane) -> DeezerAsked<Vec<CatalogAlbumHit>> {
        DeezerAsked::NoData
    }

    async fn album(&self, _: &str, _: Lane) -> DeezerAsked<(CatalogAlbum, Vec<CatalogTrack>)> {
        DeezerAsked::NoData
    }
}

/// How a gate's service is set up.
pub(crate) struct GateSetup {
    /// AcoustID turned off in the settings.
    pub acoust_id_off: bool,
    /// AcoustID answering every lookup with code 21: a user key is needed and none is connected.
    pub user_key_required: bool,
    /// The day the AcoustID client reads (its tests' fixed day when None).
    pub acoust_id_clock: Option<crate::services::fingerprint::acoust_id_link::Clock>,
    /// MusicBrainz at its own mock server.
    pub music_brainz: bool,
    /// Deezer's side of a heart's questions.
    pub catalog: Arc<dyn CatalogQuestions>,
    /// The MusicBrainz the catalog's clip asks which artist a channel is, when it is not the
    /// gate's own.
    pub clip_music_brainz: Option<Arc<MusicBrainzClient>>,
}

impl Default for GateSetup {
    fn default() -> Self {
        Self {
            acoust_id_off: false,
            user_key_required: false,
            acoust_id_clock: None,
            music_brainz: true,
            catalog: Arc::new(NoCatalog),
            clip_music_brainz: None,
        }
    }
}

/// The heart gate's service over mock hosts: AcoustID answering by print, the shim and Deezer on
/// one server (clips fetched from it), MusicBrainz knowing ids as themselves, and every print and
/// decode read from the sounds files name.
pub(crate) struct GateRig {
    pub service: Arc<DownloadVerificationService>,
    pub rig: Rig,
    pub holds: Arc<SoulseekHoldStore>,
    /// AcoustID, kept running for the rig's life.
    _acoust_id: MockServer,
    pub answers: AcoustIdByPrint,
    /// The shim, Deezer and the clips' CDN.
    pub shim: MockServer,
    pub music_brainz: Option<(MockServer, MusicBrainzByQuestion, Arc<MusicBrainzClient>)>,
    pub printer: Arc<SoundPrinter>,
    /// The settings store the service and the clip read.
    pub settings: Arc<SettingsStore>,
    pub rejected: Arc<RejectedPeerRegistry>,
    /// The notes of each song heart's final clip check.
    pub checked: Arc<CheckedVideos>,
    pub dir: tempfile::TempDir,
}

pub(crate) async fn gate_rig(setup: GateSetup) -> GateRig {
    let acoust_id = MockServer::start().await;
    let answers = AcoustIdByPrint::default();
    if setup.user_key_required {
        Mock::given(path_regex("^/v2/lookup$"))
            .respond_with(ResponseTemplate::new(400).set_body_string(
                r#"{"status":"error","error":{"code":21,"message":"missing required parameter \"user\""}}"#,
            ))
            .mount(&acoust_id)
            .await;
    }
    Mock::given(path_regex("^/v2/lookup$"))
        .respond_with(answers.clone())
        .mount(&acoust_id)
        .await;
    // Its own server, not the pooled one: the tests count the requests it saw.
    let shim = MockServer::builder().start().await;
    // A keyless build asks Deezer's searches (the song's other versions, its album); unmocked they
    // answer 404, which reads as busy. Empty answers at the lowest priority, so any mock a test
    // adds wins.
    if setup.acoust_id_off || setup.user_key_required {
        for route in ["/search", "/search/album"] {
            Mock::given(wiremock::matchers::path(route))
                .and(query_param_contains("limit", ""))
                .respond_with(
                    ResponseTemplate::new(200).set_body_raw(r#"{"data":[],"total":0}"#, "application/json"),
                )
                .with_priority(10)
                .mount(&shim)
                .await;
        }
    }
    let dir = tempfile::tempdir().expect("a temp dir");
    let holds = Arc::new(SoulseekHoldStore::new(None::<PathBuf>));
    let rig = rig_in(dir.path(), &shim.uri(), holds.clone(), 16, 64 << 20);
    let printer = Arc::new(SoundPrinter::default());
    rig.samples.use_printer(printer.clone());
    let settings = Arc::new(SettingsStore::for_tests(AppSettings {
        soulseek: SoulseekSettings {
            acoust_id_timeout_seconds: 2,
            acoust_id_api_key: if setup.acoust_id_off {
                octo_core::settings::soulseek::ACOUSTID_OFF.to_string()
            } else {
                String::new()
            },
            ..Default::default()
        },
        ..Default::default()
    }));
    let limiter = Arc::new(
        AcoustIdRateLimiter::with_gaps(Duration::from_millis(1), Duration::from_millis(20))
            .with_jitter(|| 1.0),
    );
    let base = Url::parse(&format!("{}/", acoust_id.uri())).expect("parses");
    let client = AcoustIdClient::with_built_in_key(
        Arc::new(AcoustIdRateLimitHandler::with_base_url(limiter, base)),
        settings.clone(),
        Some(OCTO_KEY),
    );
    let client = Arc::new(match setup.acoust_id_clock.clone() {
        Some(clock) => client.with_clock(clock),
        None => client,
    });
    let music_brainz = if setup.music_brainz {
        let server = MockServer::start().await;
        let questions = MusicBrainzByQuestion::default();
        Mock::given(any())
            .respond_with(questions.clone())
            .mount(&server)
            .await;
        let base = Url::parse(&format!("{}/ws/2/", server.uri())).expect("parses");
        let quick = Duration::from_millis(5);
        let client = Arc::new(MusicBrainzClient::with_base_url(base).with_pace(
            quick,
            Duration::from_millis(500),
            quick,
        ));
        Some((server, questions, client))
    } else {
        None
    };
    let service = Arc::new(DownloadVerificationService::new(
        Arc::new(octo_media::audio::AudioFingerprinter::new()),
        client,
        settings.clone(),
        music_brainz.as_ref().map(|(_, _, client)| client.clone()),
        None,
    ));
    // The clip's own shim client, whose answers say whether the shim names channel links: the notes
    // read it as production's do.
    let clip_shim = Arc::new(YouTubeResolver::with_base_url(Some(&shim.uri())));
    let clip = CatalogClip::new(
        Arc::new(DeezerMetadataService::with_base_url(
            Arc::new(DeezerRateLimitHandler::new(Arc::new(DeezerRateLimiter::new()))),
            settings.clone(),
            shim.uri(),
        )),
        rig.samples.clone(),
        clip_shim.clone(),
    )
    .with_music_brainz(
        setup
            .clip_music_brainz
            .clone()
            .or_else(|| music_brainz.as_ref().map(|(_, _, client)| client.clone())),
    );
    let cdn = Url::parse(&shim.uri()).expect("parses");
    clip.use_clip_hosts(Arc::new(move |url: &Url| {
        url.host_str() == cdn.host_str() && url.port() == cdn.port()
    }));
    let master = Arc::new(HeardMasterCheck::new(rig.samples.clone()));
    master.use_decoder(Arc::new(SoundDecoder::default()));
    let rejected = Arc::new(RejectedPeerRegistry::in_memory());
    let checked = Arc::new(CheckedVideos::new(CheckedFacts {
        acoust_id_off: Arc::new(move || setup.acoust_id_off),
        shim_channels: Arc::new(move || clip_shim.answers_channels()),
        refused: {
            let rejected = rejected.clone();
            Arc::new(move |song: &str, video: &str| {
                rejected.is_denied_for_song_hearts(
                    song,
                    Some(super::download_verification_service::YOUTUBE_PEER),
                    Some(video),
                )
            })
        },
    }));
    service.use_heart(HeartParts {
        registry: rig.registry.clone(),
        samples: rig.samples.clone(),
        master,
        clip: Arc::new(clip),
        catalog: setup.catalog,
        holds: holds.clone(),
        rejected: rejected.clone(),
        picker: crate::services::soulseek::song_video_pick::VideoPicker::new(
            Arc::new(YouTubeResolver::with_base_url(Some(&shim.uri()))),
            rig.registry.clone(),
            Some(rig.samples.clone()),
            rejected.clone(),
        ),
        copies: rig.copies.clone(),
        lane: Arc::new(crate::services::fingerprint::imitation_play::ImitationLane::new()),
        checked: checked.clone(),
    });
    GateRig {
        service,
        rig,
        holds,
        _acoust_id: acoust_id,
        answers,
        shim,
        music_brainz,
        printer,
        settings: settings.clone(),
        rejected,
        checked,
        dir,
    }
}

impl GateRig {
    /// The shim's fresh `/stream` of `video` sends `bytes`.
    pub(crate) async fn shim_streams(&self, video: &str, bytes: Vec<u8>) {
        Mock::given(wiremock::matchers::path("/stream"))
            .and(wiremock::matchers::query_param("id", video))
            .and(wiremock::matchers::query_param("fresh", "1"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("X-Octo-Fresh", "1")
                    .set_body_raw(bytes, "audio/mp4"),
            )
            .mount(&self.shim)
            .await;
    }

    /// How often the shim's fresh `/stream` was asked for `video`.
    pub(crate) async fn streams_of(&self, video: &str) -> usize {
        self.shim
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|r| r.url.path() == "/stream")
            .filter(|r| r.url.query_pairs().any(|(k, v)| k == "id" && v == video))
            .count()
    }

    /// The MusicBrainz mock's questions.
    pub(crate) fn music_brainz(&self) -> &MusicBrainzByQuestion {
        &self.music_brainz.as_ref().expect("MusicBrainz is set up").1
    }
}

// ---- the keyless tests' synthetic sounds, deezer and files --------------------------------------

/// The ISRC of the Help! these tests' Deezer lists, and of the walrus.
pub(crate) const KEYLESS_ISRC: &str = "GBAYE0601465";
pub(crate) const WALRUS_ISRC: &str = "GBAYE0601638";

/// The items of a 30 s clip.
pub(crate) const CLIP_ITEMS: usize = 242;

/// `n` items that change at every step, every bit as likely set as not (xorshift): one seed, one
/// sound.
pub(crate) fn varied(seed: u32, n: usize) -> Vec<u32> {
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

/// `print` with `share` of the bits of its kept items (the clip check drops each end) flipped, so
/// a clip made of it reads exactly that far from `print` itself.
pub(crate) fn flipped(print: &[u32], share: f64) -> Vec<u32> {
    let edge = octo_core::fingerprint::clip_check::EDGE_ITEMS;
    let kept = edge..print.len() - edge;
    let items = kept.len();
    let count = (share * (32 * items) as f64).round() as usize;
    let mut out = print.to_vec();
    for j in 0..count {
        out[kept.start + j % items] ^= 1u32 << (j / items);
    }
    out
}

/// Help!'s sound, and the walrus's: two unrelated 30 s sounds.
pub(crate) fn help_song() -> Vec<u32> {
    varied(41, CLIP_ITEMS)
}

pub(crate) fn walrus_song() -> Vec<u32> {
    varied(43, CLIP_ITEMS)
}

/// The catalog's clip of Help!: it reads 0.1 from the song itself.
pub(crate) fn help_clip_print() -> Vec<u32> {
    flipped(&help_song(), 0.1)
}

/// A file's print: ten unrelated items, the song, ten more.
pub(crate) fn file_of(song: &[u32]) -> Vec<u32> {
    [varied(901, 10), song.to_vec(), varied(902, 10)].concat()
}

/// The bytes the CDN serves for a clip of these items: their little-endian words.
pub(crate) fn words_bytes(items: &[u32]) -> Vec<u8> {
    items.iter().flat_map(|item| item.to_le_bytes()).collect()
}

/// A found Help! clip, found by its ISRC, whose sound words are R's.
pub(crate) fn found_help_clip() -> KeylessClip {
    KeylessClip::Found(KeylessClipFacts {
        print: help_clip_print(),
        found: ClipFound::Isrc,
        title: "Help!".into(),
        version_words_match: true,
        versions: Vec::new(),
    })
}

/// The routing of a song by the Beatles `seconds` long with ISRC `isrc`.
pub(crate) fn keyless_routing(title: &str, seconds: i32, isrc: Option<&str>) -> SoulseekRouting {
    SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some("The Beatles".into()),
        title: Some(title.into()),
        duration: Some(seconds),
        isrc: isrc.map(str::to_string),
        ..Default::default()
    }
}

/// The JSON of Deezer's track `id`, whose clip is `preview`.
fn deezer_track_body(id: u64, isrc: &str, title: &str, seconds: i32, preview: &str) -> String {
    format!(
        r#"{{"id":{id},"title":"{title}","duration":{seconds},"isrc":"{isrc}","preview":"{preview}","artist":{{"id":1,"name":"The Beatles"}},"album":{{"id":9,"title":"x"}}}}"#
    )
}

/// Deezer's track `id` for `isrc`, `seconds` long, whose clip the CDN serves as `clip_body`.
pub(crate) async fn synth_deezer(
    rig: &GateRig,
    id: u64,
    isrc: &str,
    title: &str,
    seconds: i32,
    clip: &str,
    clip_body: Vec<u8>,
) {
    let preview = format!("{}/clip/{clip}.mp3?hdnea=exp=1~hmac=x", rig.shim.uri());
    Mock::given(wiremock::matchers::path(format!("/track/isrc:{isrc}")))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            deezer_track_body(id, isrc, title, seconds, &preview),
            "application/json",
        ))
        .mount(&rig.shim)
        .await;
    Mock::given(wiremock::matchers::path(format!("/clip/{clip}.mp3")))
        .respond_with(ResponseTemplate::new(200).set_body_raw(clip_body, "audio/mpeg"))
        .mount(&rig.shim)
        .await;
}

/// A Deezer track answer that is busy (429) while its flag is set and the track while it is not.
pub(crate) struct DeezerOnDemand {
    busy: Arc<AtomicBool>,
    body: String,
}

impl Respond for DeezerOnDemand {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        if self.busy.load(Ordering::SeqCst) {
            ResponseTemplate::new(429)
        } else {
            ResponseTemplate::new(200).set_body_raw(self.body.clone(), "application/json")
        }
    }
}

/// [`synth_deezer`] whose track answer is busy whenever the returned flag is set. It starts not
/// busy.
pub(crate) async fn synth_deezer_on_demand(
    rig: &GateRig,
    id: u64,
    isrc: &str,
    title: &str,
    seconds: i32,
    clip: &str,
    clip_body: Vec<u8>,
) -> Arc<AtomicBool> {
    let busy = Arc::new(AtomicBool::new(false));
    let preview = format!("{}/clip/{clip}.mp3?hdnea=exp=1~hmac=x", rig.shim.uri());
    Mock::given(wiremock::matchers::path(format!("/track/isrc:{isrc}")))
        .respond_with(DeezerOnDemand {
            busy: busy.clone(),
            body: deezer_track_body(id, isrc, title, seconds, &preview),
        })
        .mount(&rig.shim)
        .await;
    Mock::given(wiremock::matchers::path(format!("/clip/{clip}.mp3")))
        .respond_with(ResponseTemplate::new(200).set_body_raw(clip_body, "audio/mpeg"))
        .mount(&rig.shim)
        .await;
    busy
}

/// Deezer's plain search (the one that sends `limit`) lists these other versions of the song
/// (id, title, the sound the clip serves), each by the Beatles and 139 s long. It wins over any
/// other `/search` mock, and YouTube's search (no `limit`) is left to its own.
pub(crate) async fn synth_versions(rig: &GateRig, rows: &[(u64, &str, Vec<u32>)]) {
    let listed: Vec<String> = rows
        .iter()
        .map(|(id, title, _)| {
            format!(
                r#"{{"id":{id},"title":"{title}","duration":139,"preview":"{}/clip/v{id}.mp3","artist":{{"id":1,"name":"The Beatles"}},"album":{{"id":9,"title":"Help!"}}}}"#,
                rig.shim.uri()
            )
        })
        .collect();
    Mock::given(wiremock::matchers::path("/search"))
        .and(query_param_contains("limit", ""))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            format!(r#"{{"data":[{}]}}"#, listed.join(",")),
            "application/json",
        ))
        .with_priority(1)
        .mount(&rig.shim)
        .await;
    for (id, _, items) in rows {
        Mock::given(wiremock::matchers::path(format!("/clip/v{id}.mp3")))
            .respond_with(ResponseTemplate::new(200).set_body_raw(words_bytes(items), "audio/mpeg"))
            .mount(&rig.shim)
            .await;
    }
}

/// A keyless rig: no AcoustID key, no MusicBrainz.
pub(crate) async fn keyless_rig() -> GateRig {
    gate_rig(GateSetup {
        acoust_id_off: true,
        music_brainz: false,
        ..Default::default()
    })
    .await
}

/// A keyless rig whose Deezer knows Help! (track 116, [`KEYLESS_ISRC`], 139 s), its clip
/// [`help_clip_print`].
pub(crate) async fn keyless_rig_with_help() -> GateRig {
    let rig = keyless_rig().await;
    synth_deezer(
        &rig,
        116,
        KEYLESS_ISRC,
        "Help!",
        139,
        "help-synth",
        words_bytes(&help_clip_print()),
    )
    .await;
    rig
}

/// R of Help!: its title and artist and its ISRC, no recording id.
pub(crate) fn keyless_r() -> HeardRecording {
    HeardRecording {
        title: "Help!".into(),
        artist: "The Beatles".into(),
        isrcs: vec![KEYLESS_ISRC.into()],
        ..Default::default()
    }
}

/// A heart gate for a newly registered Help! (139 s) carrying `clip`, and the id the song is
/// registered under.
pub(crate) fn keyless_gate(rig: &GateRig, clip: KeylessClip) -> (String, HeartGate) {
    let id = rig
        .rig
        .registry
        .register(keyless_routing("Help!", 139, Some(KEYLESS_ISRC)));
    let gate = HeartGate {
        user: "brandon".into(),
        origin: AcquisitionOrigin::Heart,
        r: Some(keyless_r()),
        heard: None,
        heard_seconds: None,
        expected_seconds: ExpectedSeconds::Some(139),
        legacy_heard_seconds: None,
        reading: HeardReading::NotHeard,
        keyless_clip: clip,
    };
    (id, gate)
}

impl GateRig {
    /// A file `name`.flac in the rig's folder, `seconds` long, whose print is `items`.
    pub(crate) fn synth_file(&self, name: &str, items: Vec<u32>, seconds: u64) -> PathBuf {
        self.printer.register(name, items);
        let path = self.dir.path().join(format!("{name}.flac"));
        sound_flac_sized(&path, seconds, &sound_bytes(name, name, name), None);
        path
    }

    /// How many requests the shim saw whose path starts with `prefix`.
    pub(crate) async fn shim_requests(&self, prefix: &str) -> usize {
        self.shim
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|request| request.url.path().starts_with(prefix))
            .count()
    }

    /// Makes the rig's files print through a counter of the lengths `raw` is asked for.
    pub(crate) fn counting_prints(&self) -> Arc<CountingPrinter> {
        let counting = CountingPrinter::over(self.printer.clone());
        self.rig.samples.use_printer(counting.clone());
        counting
    }

    /// Sets the Soulseek print length setting.
    pub(crate) fn set_fingerprint_seconds(&self, seconds: i32) {
        let mut settings = (*self.settings.current()).clone();
        settings.soulseek.fingerprint_seconds = seconds;
        self.settings.set(settings);
    }
}

/// A printer that records the lengths `raw` is asked for and answers as `inner` does.
pub(crate) struct CountingPrinter {
    inner: Arc<SoundPrinter>,
    raw_lengths: Mutex<Vec<i32>>,
}

impl CountingPrinter {
    pub(crate) fn over(inner: Arc<SoundPrinter>) -> Arc<Self> {
        Arc::new(CountingPrinter {
            inner,
            raw_lengths: Mutex::new(Vec::new()),
        })
    }

    /// The lengths `raw` was asked for, in order (0 asks for the whole file).
    pub(crate) fn lengths(&self) -> Vec<i32> {
        self.raw_lengths.lock().clone()
    }
}

#[async_trait]
impl Printer for CountingPrinter {
    async fn raw(&self, path: &Path, length_seconds: i32, timeout_seconds: i32) -> Option<RawFingerprint> {
        self.raw_lengths.lock().push(length_seconds);
        self.inner.raw(path, length_seconds, timeout_seconds).await
    }

    async fn compressed(
        &self,
        path: &Path,
        length_seconds: i32,
        timeout_seconds: i32,
    ) -> Option<(String, i32)> {
        self.inner.compressed(path, length_seconds, timeout_seconds).await
    }
}
