//! What the service tests share: a mock server that answers by URL substring, and a capture of
//! the log lines.

use std::collections::HashMap;
use std::sync::Arc;

use octo_core::common::dotnet;
use parking_lot::Mutex;
use tracing::field::{Field, Visit};
use tracing::subscriber::DefaultGuard;
use tracing::subscriber::Interest;
use tracing::{Event, Level, Metadata, Subscriber, span};
use tracing_subscriber::Registry;
use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

/// A loopback address that refuses a connection at once on any machine, as `host:port`: a port
/// the system handed out and let go again. Not port 1: under WSL's mirrored networking a
/// connection to a closed port outside Linux's own ephemeral range is passed to Windows and
/// waits out the client's timeout instead of being refused.
pub(crate) fn refused_address() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a free loopback port");
    let address = listener.local_addr().expect("its address");
    drop(listener);
    address.to_string()
}

/// Makes `server` say it is Navidrome when asked, as every Navidrome does without a sign-in.
pub(crate) async fn says_it_is_navidrome(server: &MockServer) {
    Mock::given(wiremock::matchers::path("/rest/ping"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "subsonic-response": {
                "status": "failed", "version": "1.16.1", "type": "navidrome",
                "serverVersion": "0.65.0 (b2debbb3)", "openSubsonic": true,
                "error": { "code": 10, "message": "missing parameter: 'u'" },
            },
        })))
        .with_priority(9)
        .mount(server)
        .await;
}

/// Lets this process open as many files as the system allows it. One process runs a test per
/// processor, each with its own servers, stores and runtime, and the 1,024 a shell usually gives is
/// too few for that on a machine with many processors.
pub(crate) fn open_as_many_files_as_allowed() {
    #[cfg(unix)]
    {
        use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

        static RAISED: std::sync::Once = std::sync::Once::new();
        RAISED.call_once(|| {
            let maximum = getrlimit(Resource::Nofile).maximum;
            let _ = setrlimit(
                Resource::Nofile,
                Rlimit {
                    current: maximum,
                    maximum,
                },
            );
        });
    }
}

/// How a route's needle is compared with the request URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Matching {
    /// The URL as sent contains the needle, ignoring case.
    IgnoreCase,
    /// The unescaped URL contains the needle exactly, or ends with it for a needle ending in `$`.
    Unescaped,
}

/// Answers the first route whose needle the URL contains with that route's next body (the
/// last one repeats once they run out); anything else is a 404. Counts the calls per needle.
#[derive(Clone)]
pub struct Routes {
    routes: Arc<Vec<(String, Vec<String>)>>,
    counts: Arc<Mutex<HashMap<String, usize>>>,
    matching: Matching,
    not_found_body: Option<String>,
}

impl Routes {
    pub fn new(routes: Vec<(&str, Vec<&str>)>, matching: Matching) -> Self {
        Self {
            routes: Arc::new(
                routes
                    .into_iter()
                    .map(|(needle, bodies)| {
                        (
                            needle.to_string(),
                            bodies.into_iter().map(str::to_string).collect(),
                        )
                    })
                    .collect(),
            ),
            counts: Arc::new(Mutex::new(HashMap::new())),
            matching,
            not_found_body: None,
        }
    }

    /// One body per route.
    pub fn single(routes: Vec<(&str, &str)>) -> Self {
        Self::new(
            routes
                .into_iter()
                .map(|(needle, body)| (needle, vec![body]))
                .collect(),
            Matching::IgnoreCase,
        )
    }

    pub fn with_not_found_body(mut self, body: &str) -> Self {
        self.not_found_body = Some(body.to_string());
        self
    }

    /// How many requests the route with this needle answered.
    pub fn calls(&self, needle: &str) -> usize {
        self.counts.lock().get(needle).copied().unwrap_or(0)
    }

    /// A mock server answering with these routes.
    pub async fn serve(&self) -> MockServer {
        let server = MockServer::builder().start().await;
        Mock::given(any()).respond_with(self.clone()).mount(&server).await;
        server
    }

    fn matches(&self, url: &str, needle: &str) -> bool {
        match self.matching {
            Matching::IgnoreCase => url.to_lowercase().contains(&needle.to_lowercase()),
            Matching::Unescaped => {
                let url = dotnet::unescape_data_string(url);
                match needle.strip_suffix('$') {
                    Some(end) => url.ends_with(end),
                    None => url.contains(needle),
                }
            }
        }
    }
}

impl Respond for Routes {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let url = request.url.to_string();
        for (needle, bodies) in self.routes.iter() {
            if !self.matches(&url, needle) {
                continue;
            }
            let mut counts = self.counts.lock();
            let n = counts.entry(needle.clone()).or_insert(0);
            let body = bodies[(*n).min(bodies.len() - 1)].clone();
            *n += 1;
            return ResponseTemplate::new(200).set_body_string(body);
        }
        match &self.not_found_body {
            Some(body) => ResponseTemplate::new(404).set_body_string(body.clone()),
            None => ResponseTemplate::new(404),
        }
    }
}

/// Every request the server received, in order.
pub async fn received(server: &MockServer) -> Vec<Request> {
    server.received_requests().await.unwrap_or_default()
}

/// The log lines written while the guard is held, on this thread.
#[derive(Clone, Default)]
pub struct LogCapture {
    lines: Arc<Mutex<Vec<(Level, String)>>>,
}

impl LogCapture {
    /// Starts capturing on the current thread (a `#[tokio::test]` runs everything there).
    ///
    /// A log line remembers whether anyone listens when another thread meets it first. Without a
    /// process-wide listener, a line first met by a test with no capture while this capture is
    /// being set up can be remembered as unheard and skipped here, so the process-wide
    /// [`EveryLineAsked`] is installed once, and every line is asked again after this capture
    /// starts.
    pub fn start() -> (LogCapture, DefaultGuard) {
        static ASKED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
        ASKED.get_or_init(|| {
            let _ = tracing::subscriber::set_global_default(EveryLineAsked);
        });
        let capture = LogCapture::default();
        let subscriber = Registry::default().with(CaptureLayer {
            lines: Arc::clone(&capture.lines),
        });
        let guard = tracing::subscriber::set_default(subscriber);
        tracing::callsite::rebuild_interest_cache();
        (capture, guard)
    }

    pub fn at(&self, level: Level) -> Vec<String> {
        self.lines
            .lock()
            .iter()
            .filter(|(l, _)| *l == level)
            .map(|(_, line)| line.clone())
            .collect()
    }
}

/// The process-wide listener for tests: it records nothing, but it answers every log line with
/// "ask me each time", so no line is ever remembered as unheard and a thread's own capture always
/// gets the final say.
struct EveryLineAsked;

impl Subscriber for EveryLineAsked {
    fn register_callsite(&self, _: &'static Metadata<'static>) -> Interest {
        Interest::sometimes()
    }

    fn enabled(&self, _: &Metadata<'_>) -> bool {
        false
    }

    fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(1)
    }

    fn record(&self, _: &span::Id, _: &span::Record<'_>) {}

    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}

    fn event(&self, _: &Event<'_>) {}

    fn enter(&self, _: &span::Id) {}

    fn exit(&self, _: &span::Id) {}
}

#[test]
fn a_thread_with_no_capture_still_asks_every_log_line() {
    let (_logs, _guard) = LogCapture::start();
    let asked = std::thread::spawn(|| tracing::dispatcher::get_default(|d| d.is::<EveryLineAsked>()))
        .join()
        .expect("the thread finishes");
    assert!(asked, "the process-wide listener answers where no capture runs");
}

struct CaptureLayer {
    lines: Arc<Mutex<Vec<(Level, String)>>>,
}

struct MessageVisitor(String);

impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl<S: Subscriber> Layer<S> for CaptureLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let mut visitor = MessageVisitor(String::new());
        event.record(&mut visitor);
        self.lines.lock().push((*event.metadata().level(), visitor.0));
    }
}

/// Runs `ffmpeg -y -nostdin -hide_banner -v error <arguments>` in `dir`, panicking with ffmpeg's
/// own error when it fails.
pub fn run_ffmpeg(dir: &std::path::Path, arguments: &str) {
    let output = std::process::Command::new("ffmpeg")
        .args(["-y", "-nostdin", "-hide_banner", "-v", "error"])
        .args(arguments.split_whitespace())
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        .output()
        .expect("ffmpeg starts");
    assert!(
        output.status.success(),
        "ffmpeg {arguments}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Twenty silent MPEG-1 Layer III frames, 128 kbps, 44.1 kHz, the smallest file the tag writer
/// opens as an MP3.
pub fn mp3() -> Vec<u8> {
    const FRAME_LENGTH: usize = 417;
    let mut bytes = vec![0u8; FRAME_LENGTH * 20];
    for frame in 0..20 {
        let offset = frame * FRAME_LENGTH;
        bytes[offset..offset + 4].copy_from_slice(&[0xFF, 0xFB, 0x90, 0x64]);
    }
    bytes
}

/// A FLAC with a STREAMINFO block describing two seconds of 16-bit stereo and no frames.
pub fn flac() -> Vec<u8> {
    let mut bytes = b"fLaC".to_vec();
    bytes.extend_from_slice(&[0x80, 0x00, 0x00, 0x22]);
    bytes.extend_from_slice(&[0x10, 0x00, 0x10, 0x00]);
    bytes.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    let (sample_rate, channels_minus_one, bits_minus_one, total_samples) = (44100u64, 1u64, 15u64, 88200u64);
    let packed = (sample_rate << 44) | (channels_minus_one << 41) | (bits_minus_one << 36) | total_samples;
    bytes.extend_from_slice(&packed.to_be_bytes());
    bytes.extend_from_slice(&[0u8; 16]);
    bytes
}
