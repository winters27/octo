//! Logging: the `tracing` subscriber that writes Octo's console log, its level filter, and the
//! credential redaction wrapped around every line it writes.
//!
//! Levels come from `RUST_LOG` when it is set. Otherwise the `Logging__LogLevel__Default` and
//! `Logging__LogLevel__<Category>` variables are honored, with their level names (Trace, Debug,
//! Information, Warning, Error, Critical, None). With neither, Octo's own lines log at
//! Information and [`QUIET_BY_DEFAULT`] leaves out the two lines for every request and the HTTP
//! client's: they were most of the log, and writing them cost CPU. A variable for one of those
//! categories (docker-compose.yml passes `LOG_LEVEL_ASPNETCORE` and `LOG_LEVEL_HTTPCLIENT`)
//! brings it back.
//!
//! Redaction happens on the formatted line, so it covers the message, every field and every
//! span field, whatever level an operator turns them up to.

use std::cell::Cell;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use octo_core::common::Clock;
use parking_lot::Mutex;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::fmt::writer::BoxMakeWriter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// The tracing target of the request lines ("Request starting ...", "Request finished ..."),
/// named so `Logging__LogLevel__Microsoft.AspNetCore` turns them off.
pub const HOSTING_DIAGNOSTICS: &str = "Microsoft.AspNetCore.Hosting.Diagnostics";

/// The tracing target of the host's lifetime lines ("Now listening on", "Application started").
pub const HOSTING_LIFETIME: &str = "Microsoft.Hosting.Lifetime";

/// What replaces a secret value.
pub const MASK: &str = "***";

/// The categories that log only warnings unless a `Logging__LogLevel__<Category>` variable says
/// otherwise: the request lines ("Request starting ...", "Request finished ...") and the HTTP
/// client's.
pub const QUIET_BY_DEFAULT: [(&str, &str); 2] = [
    ("Microsoft.AspNetCore", "Warning"),
    ("System.Net.Http.HttpClient", "Warning"),
];

/// The text with every secret query parameter's value replaced by [`MASK`]; see
/// [`octo_core::common::log_redaction`].
pub use octo_core::common::log_redaction::redact;

/// A writer that redacts each formatted event before passing it on. The fmt layer formats a
/// whole event into one buffer and writes it in one call, so the pattern always sees a complete
/// line.
#[derive(Clone)]
pub struct RedactingMakeWriter<M> {
    inner: M,
}

impl<M> RedactingMakeWriter<M> {
    pub fn new(inner: M) -> Self {
        RedactingMakeWriter { inner }
    }
}

impl<'a, M: MakeWriter<'a>> MakeWriter<'a> for RedactingMakeWriter<M> {
    type Writer = RedactingWriter<M::Writer>;

    fn make_writer(&'a self) -> Self::Writer {
        RedactingWriter {
            inner: self.inner.make_writer(),
        }
    }

    fn make_writer_for(&'a self, meta: &tracing::Metadata<'_>) -> Self::Writer {
        RedactingWriter {
            inner: self.inner.make_writer_for(meta),
        }
    }
}

pub struct RedactingWriter<W> {
    inner: W,
}

impl<W: Write> Write for RedactingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match std::str::from_utf8(buf) {
            Ok(text) => self.inner.write_all(redact(text).as_bytes())?,
            // The formatter only ever writes UTF-8; anything else passes through untouched.
            Err(_) => self.inner.write_all(buf)?,
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// A `Logging__LogLevel__*` level name as a tracing level directive. `None` turns a category off;
/// `Critical` has no tracing equivalent and maps to `error`.
pub fn dotnet_level(name: &str) -> Option<&'static str> {
    match name.trim().to_ascii_lowercase().as_str() {
        "trace" => Some("trace"),
        "debug" => Some("debug"),
        "information" => Some("info"),
        "warning" => Some("warn"),
        "error" | "critical" => Some("error"),
        "none" => Some("off"),
        _ => None,
    }
}

/// The tracing targets a `Logging__LogLevel__<Category>` category stands for.
///
/// - `Octo` and `Octo.Some.Namespace` become the Rust crates and modules
///   (`octo::some::namespace`, also under `octo_core`, `octo_media` and `octo_subsonic`).
/// - `Microsoft.AspNetCore` (or a prefix of it) keeps its own name, which the request and
///   lifetime lines log under, and adds the HTTP stack (`axum`, `tower_http`, `hyper`).
/// - `System.Net.Http` (or a prefix) adds the HTTP client (`reqwest`, `hyper_util`).
/// - Anything else is used as a target as written.
pub fn category_targets(category: &str) -> Vec<String> {
    let lower = category.to_ascii_lowercase();
    let mut targets = Vec::new();
    if lower == "octo" || lower.starts_with("octo.") {
        let rest: Vec<String> = category.split('.').skip(1).map(snake_case).collect();
        for krate in ["octo", "octo_core", "octo_media", "octo_subsonic"] {
            let mut path = vec![krate.to_string()];
            path.extend(rest.iter().cloned());
            targets.push(path.join("::"));
        }
        return targets;
    }
    let is_prefix_of = |full: &str| full.to_ascii_lowercase().starts_with(&lower);
    let mut matched_known = false;
    for known in [HOSTING_DIAGNOSTICS, HOSTING_LIFETIME] {
        if is_prefix_of(known) {
            // The category as the code spells it, so the case-sensitive target match works.
            targets.push(known[..category.len()].to_string());
            matched_known = true;
        }
    }
    if is_prefix_of("Microsoft.AspNetCore") {
        targets.extend(["axum", "tower_http", "hyper"].map(String::from));
        matched_known = true;
    }
    // System.Net.Http, a prefix of it, or a category under it (System.Net.Http.HttpClient, the
    // category of the HTTP client's per-call lines).
    if is_prefix_of("System.Net.Http") || lower.starts_with("system.net.http.") {
        targets.extend(["reqwest", "hyper_util"].map(String::from));
        if lower.starts_with("system.net.http.") {
            targets.push(category.to_string());
        }
        matched_known = true;
    }
    if !matched_known {
        targets.push(category.to_string());
    }
    targets.dedup();
    targets
}

/// `LastFm` → `last_fm`, `SubsonicProxyService` → `subsonic_proxy_service`.
fn snake_case(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len() + 4);
    let chars: Vec<char> = segment.chars().collect();
    for (i, c) in chars.iter().enumerate() {
        if c.is_ascii_uppercase() {
            let prev_lower = i > 0 && (chars[i - 1].is_ascii_lowercase() || chars[i - 1].is_ascii_digit());
            let next_lower = chars.get(i + 1).is_some_and(|n| n.is_ascii_lowercase());
            let prev_upper = i > 0 && chars[i - 1].is_ascii_uppercase();
            if prev_lower || (prev_upper && next_lower) {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(*c);
        }
    }
    out
}

/// The filter directives for an environment: `RUST_LOG` verbatim when set and not blank,
/// else the `Logging__LogLevel__*` variables translated over `info` and [`QUIET_BY_DEFAULT`].
pub fn filter_directives(env: &[(String, String)]) -> String {
    if let Some((_, v)) = env.iter().find(|(k, v)| k == "RUST_LOG" && !v.trim().is_empty()) {
        return v.clone();
    }
    const PREFIX: &str = "logging__loglevel__";
    let mut default = "info";
    let mut directives = Vec::new();
    let named = |category: &str| {
        env.iter().any(|(key, _)| {
            key.to_ascii_lowercase()
                .strip_prefix(PREFIX)
                .is_some_and(|c| c.eq_ignore_ascii_case(category))
        })
    };
    for (category, level) in QUIET_BY_DEFAULT {
        if !named(category) {
            let level = dotnet_level(level).unwrap_or("warn");
            directives.extend(
                category_targets(category)
                    .into_iter()
                    .map(|t| format!("{t}={level}")),
            );
        }
    }
    for (key, value) in env {
        let lower = key.to_ascii_lowercase();
        let Some(category) = lower.strip_prefix(PREFIX).map(|_| &key[PREFIX.len()..]) else {
            continue;
        };
        let Some(level) = dotnet_level(value) else {
            eprintln!("Ignoring {key}={value}: not a .NET log level");
            continue;
        };
        if category.eq_ignore_ascii_case("Default") {
            default = level;
        } else {
            directives.extend(
                category_targets(category)
                    .into_iter()
                    .map(|t| format!("{t}={level}")),
            );
        }
    }
    let mut all = vec![default.to_string()];
    all.extend(directives);
    all.join(",")
}

/// The file name of the server's own log, in the settings folder. The file that was current
/// before the last roll is `server.log.1`.
pub const LOG_FILE_NAME: &str = "server.log";

/// The size at which the log is moved to `server.log.1` and a new one starts.
pub const ROLL_BYTES: u64 = 2 * 1024 * 1024;

/// How long a failing log file waits before it tries again.
pub const RETRY_AFTER_MS: i64 = 60_000;

/// How much of the end of the log a panic note and the for-issue text read.
pub const TAIL_BYTES: usize = 256 * 1024;

/// How much of the end of the log the Everything view reads.
pub const RECENT_BYTES: usize = 1024 * 1024;

/// Where the log file reports its own trouble: stderr in the process, a buffer in a test.
pub type Sink = Arc<Mutex<dyn Write + Send>>;

/// The process's stderr as a [`Sink`].
pub fn stderr_sink() -> Sink {
    Arc::new(Mutex::new(io::stderr()))
}

thread_local! {
    /// Set while this thread is inside [`LogFile::write_event`], so an event raised by the writer
    /// itself (or by its sink) is dropped instead of waiting on the lock it already holds.
    static IN_WRITER: Cell<bool> = const { Cell::new(false) };
}

struct WriterGuard;

impl WriterGuard {
    fn enter() -> Option<WriterGuard> {
        let free = IN_WRITER.try_with(|busy| !busy.replace(true)).unwrap_or(false);
        free.then_some(WriterGuard)
    }
}

impl Drop for WriterGuard {
    fn drop(&mut self) {
        let _ = IN_WRITER.try_with(|busy| busy.set(false));
    }
}

struct FileState {
    file: Option<File>,
    len: u64,
    failing: bool,
    retry_at_ms: i64,
}

struct LogInner {
    enabled: bool,
    path: PathBuf,
    rolled: PathBuf,
    offset: AtomicU64,
    off: AtomicBool,
    sink: Sink,
    clock: Clock,
    state: Mutex<FileState>,
}

/// The server's own log file: every event the console shows, one line each, appended and rolled
/// at [`ROLL_BYTES`]. A write that fails is reported once on the sink, the file is left alone for
/// [`RETRY_AFTER_MS`], and the first write that works afterwards says so. The reads (`tail_*`,
/// `recent_lines`) open their own handles and take no lock, so a panic note can read the log
/// while any thread holds the writer.
#[derive(Clone)]
pub struct LogFile(Arc<LogInner>);

impl LogFile {
    /// A log that never writes (a state that has no file behind it).
    pub fn off() -> LogFile {
        LogFile(Arc::new(LogInner {
            enabled: false,
            path: PathBuf::new(),
            rolled: PathBuf::new(),
            offset: AtomicU64::new(0),
            off: AtomicBool::new(true),
            sink: stderr_sink(),
            clock: Clock::system(),
            state: Mutex::new(FileState {
                file: None,
                len: 0,
                failing: false,
                retry_at_ms: 0,
            }),
        }))
    }

    /// A log at `path` reporting on stderr by the system clock. The file is opened by
    /// [`LogFile::open_at_start`] or by the first event.
    pub fn at(path: impl Into<PathBuf>) -> LogFile {
        LogFile::at_with(path, stderr_sink(), Clock::system())
    }

    pub fn at_with(path: impl Into<PathBuf>, sink: Sink, clock: Clock) -> LogFile {
        let path = path.into();
        let mut rolled = path.clone().into_os_string();
        rolled.push(".1");
        LogFile(Arc::new(LogInner {
            enabled: true,
            rolled: PathBuf::from(rolled),
            path,
            offset: AtomicU64::new(0),
            off: AtomicBool::new(false),
            sink,
            clock,
            state: Mutex::new(FileState {
                file: None,
                len: 0,
                failing: false,
                retry_at_ms: 0,
            }),
        }))
    }

    pub fn path(&self) -> &Path {
        &self.0.path
    }

    /// The bytes in the current file, as this process wrote them.
    pub fn offset(&self) -> u64 {
        self.0.offset.load(Ordering::Acquire)
    }

    /// False only for [`LogFile::off`].
    pub fn is_enabled(&self) -> bool {
        self.0.enabled
    }

    /// True while the log is not being written: it has no file, or the last write failed.
    pub fn is_off(&self) -> bool {
        !self.0.enabled || self.0.off.load(Ordering::Acquire)
    }

    fn now_ms(&self) -> i64 {
        self.0.clock.now().timestamp_millis()
    }

    /// Opens the file (making its folder) and writes the opening line. A failure leaves the log
    /// off with its first retry due at once, so the first event reports it.
    pub fn open_at_start(&self) {
        if !self.0.enabled {
            return;
        }
        let now = self.now_ms();
        let mut state = self.0.state.lock();
        if self.open(&mut state, now).is_err() {
            state.file = None;
            self.0.off.store(true, Ordering::Release);
        }
    }

    fn open(&self, state: &mut FileState, now: i64) -> io::Result<()> {
        if let Some(folder) = self.0.path.parent()
            && !folder.as_os_str().is_empty()
        {
            std::fs::create_dir_all(folder)?;
        }
        let mut file = OpenOptions::new().create(true).append(true).open(&self.0.path)?;
        let mut len = file.metadata()?.len();
        let opening = format!(
            "{}  INFO octo::logging: Log file opened by Octo {}\n",
            stamp(now),
            octo_core::VERSION
        );
        file.write_all(opening.as_bytes())?;
        len += opening.len() as u64;
        state.file = Some(file);
        state.len = len;
        self.0.offset.store(len, Ordering::Release);
        self.0.off.store(false, Ordering::Release);
        Ok(())
    }

    fn roll(&self, state: &mut FileState, now: i64) -> io::Result<()> {
        state.file = None;
        std::fs::rename(&self.0.path, &self.0.rolled)?;
        self.open(state, now)
    }

    fn append(&self, state: &mut FileState, line: &str, now: i64) -> io::Result<()> {
        if state.file.is_none() {
            self.open(state, now)?;
        }
        if state.len >= ROLL_BYTES {
            self.roll(state, now)?;
        }
        let file = state
            .file
            .as_mut()
            .ok_or_else(|| io::Error::other("the log file is not open"))?;
        file.write_all(line.as_bytes())?;
        state.len += line.len() as u64;
        self.0.offset.store(state.len, Ordering::Release);
        Ok(())
    }

    /// Writes one event as one line (a newline inside it is written as `\n`). Never panics,
    /// never waits on itself, and never makes a caller wait on the disk's retry.
    pub fn write_event(&self, text: &str) {
        if !self.0.enabled {
            return;
        }
        let Some(_guard) = WriterGuard::enter() else {
            return;
        };
        let line = one_line(text);
        let now = self.now_ms();
        let mut report: Option<String> = None;
        {
            let mut state = self.0.state.lock();
            if state.failing && now < state.retry_at_ms {
                return;
            }
            let was_failing = state.failing;
            match self.append(&mut state, &line, now) {
                Ok(()) => {
                    if was_failing {
                        state.failing = false;
                        report = Some("Octo is writing its log file again.".to_string());
                    }
                }
                Err(error) => {
                    state.file = None;
                    state.failing = true;
                    state.retry_at_ms = now + RETRY_AFTER_MS;
                    self.0.off.store(true, Ordering::Release);
                    if !was_failing {
                        report = Some(format!(
                            "Octo could not write its log file ({}): {error}. The log stays on the console and Octo tries again every minute.",
                            self.0.path.display()
                        ));
                    }
                }
            }
        }
        if let Some(words) = report {
            // One write for the whole line, so it is never split on the sink.
            let _ = self.0.sink.lock().write_all(format!("{words}\n").as_bytes());
        }
    }

    // ---- lock-free reads ----
    /// The last `max` bytes of the log; when the current file is shorter, the end of the rolled
    /// file comes first. Reads through its own file handles.
    pub fn tail_bytes(&self, max: usize) -> Vec<u8> {
        self.tail_parts(max).0
    }

    fn tail_parts(&self, max: usize) -> (Vec<u8>, bool) {
        if !self.0.enabled || max == 0 {
            return (Vec::new(), false);
        }
        let wanted = max as u64;
        let (current, cut) = read_tail(&self.0.path, wanted);
        if cut || (current.len() as u64) >= wanted {
            return (current, cut);
        }
        let (mut older, older_cut) = read_tail(&self.0.rolled, wanted - current.len() as u64);
        older.extend_from_slice(&current);
        (older, older_cut)
    }

    /// The last `max` bytes as text; a first line that the cut went through is dropped.
    pub fn tail_text(&self, max: usize) -> String {
        let (bytes, cut) = self.tail_parts(max);
        let text = String::from_utf8_lossy(&bytes).into_owned();
        if !cut {
            return text;
        }
        match text.find('\n') {
            Some(at) => text.get(at + 1..).unwrap_or("").to_string(),
            None => String::new(),
        }
    }
    // ---- end of lock-free reads ----

    /// The last `count` lines of the log, redacted again on the way out.
    pub fn recent_lines(&self, count: usize) -> Vec<String> {
        let text = self.tail_text(RECENT_BYTES);
        let lines: Vec<&str> = text.lines().collect();
        let skip = lines.len().saturating_sub(count);
        lines
            .into_iter()
            .skip(skip)
            .map(|line| redact(line).to_string())
            .collect()
    }
}

/// The last `max` bytes of a file, and whether the file had more before them. A missing file
/// reads as empty.
fn read_tail(path: &Path, max: u64) -> (Vec<u8>, bool) {
    let Ok(mut file) = File::open(path) else {
        return (Vec::new(), false);
    };
    let Ok(len) = file.metadata().map(|meta| meta.len()) else {
        return (Vec::new(), false);
    };
    let start = len.saturating_sub(max);
    if start > 0 && file.seek(SeekFrom::Start(start)).is_err() {
        return (Vec::new(), false);
    }
    let mut bytes = Vec::new();
    if (&mut file).take(max).read_to_end(&mut bytes).is_err() {
        return (Vec::new(), false);
    }
    (bytes, start > 0)
}

/// One event as one line: a newline or a carriage return inside it is written as `\n` or `\r`.
fn one_line(text: &str) -> String {
    let body = text.strip_suffix('\n').unwrap_or(text);
    let mut line = String::with_capacity(body.len() + 1);
    for c in body.chars() {
        match c {
            '\n' => line.push_str("\\n"),
            '\r' => line.push_str("\\r"),
            other => line.push(other),
        }
    }
    line.push('\n');
    line
}

fn stamp(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|at| at.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
        .unwrap_or_default()
}

/// The fmt layer's writer for the log file; wrap it in [`RedactingMakeWriter`].
#[derive(Clone)]
pub struct FileMakeWriter(LogFile);

impl FileMakeWriter {
    pub fn new(log: LogFile) -> Self {
        FileMakeWriter(log)
    }
}

impl<'a> MakeWriter<'a> for FileMakeWriter {
    type Writer = FileWriter;

    fn make_writer(&'a self) -> Self::Writer {
        FileWriter(self.0.clone())
    }
}

pub struct FileWriter(LogFile);

impl Write for FileWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write_event(&String::from_utf8_lossy(buf));
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The console half of the subscriber: where its lines go, and whether they carry color.
pub struct Console {
    make: BoxMakeWriter,
    ansi: bool,
}

impl Console {
    pub fn new<M>(make: M, ansi: bool) -> Console
    where
        M: for<'a> MakeWriter<'a> + Send + Sync + 'static,
    {
        Console {
            make: BoxMakeWriter::new(make),
            ansi,
        }
    }
}

/// Opens `<folder>/server.log`, then installs the global subscriber: the console and the file,
/// each redacted, filtered as [`filter_directives`] decides from `env`. A second call leaves
/// the first subscriber in place (the file it opened still works). `stderr` is where a failing
/// file reports; `clock` times its retries.
pub fn init_in(
    folder: &Path,
    env: &[(String, String)],
    stdout: Console,
    stderr: Sink,
    clock: Clock,
) -> LogFile {
    let log = LogFile::at_with(folder.join(LOG_FILE_NAME), stderr, clock);
    log.open_at_start();
    let filter = EnvFilter::builder().parse_lossy(filter_directives(env));
    let console = tracing_subscriber::fmt::layer()
        .with_ansi(stdout.ansi)
        .with_writer(RedactingMakeWriter::new(stdout.make));
    let file = tracing_subscriber::fmt::layer()
        .with_ansi(false)
        .with_writer(RedactingMakeWriter::new(FileMakeWriter::new(log.clone())));
    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(console)
        .with(file)
        .try_init();
    log
}

/// [`init_in`] for the process: the settings folder, the process environment, stdout and
/// stderr, the system clock.
pub fn init() -> LogFile {
    let env: Vec<(String, String)> = std::env::vars().collect();
    let settings = octo_core::settings::SettingsStore::default_settings_path();
    let folder = settings.parent().map(Path::to_path_buf).unwrap_or_default();
    let ansi = std::io::IsTerminal::is_terminal(&std::io::stdout());
    init_in(
        &folder,
        &env,
        Console::new(std::io::stdout, ansi),
        stderr_sink(),
        Clock::system(),
    )
}

#[cfg(test)]
#[path = "logging_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "logging_file_tests.rs"]
mod file_tests;
