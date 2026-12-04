//! ffprobe for the files TagLib cannot open: the file is fed to ffprobe's standard input from the
//! caller's handle (so every byte goes through the counted, deadline-aware read), ffprobe's JSON is
//! read into the same shape a TagLib read has, and every child is known so that a deadline or a
//! shutdown kills it.

use std::collections::BTreeMap;
use std::io::{self, ErrorKind, Read, SeekFrom, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use serde_json::Value;

use super::super::{TaglibFormat, TaglibProperties, TaglibRead, Tags, container_for_name};
use crate::path::LibPath;
use crate::read::{ExtractSource, ParseBudget, RawRead, ReadError, ReadSeek};

/// The arguments after the program: quiet, JSON, the container and every stream, read from stdin.
const ARGS: [&str; 9] = [
    "-v",
    "error",
    "-hide_banner",
    "-print_format",
    "json",
    "-show_format",
    "-show_streams",
    "-i",
    "pipe:0",
];

/// The most JSON read from one run; a file whose tags make more is refused.
const OUTPUT_CAP: u64 = 16 << 20;

/// The most of ffprobe's error text kept for the reason.
const ERROR_CAP: u64 = 4 << 10;

/// The size of each piece of the file written to ffprobe.
const FEED_BYTES: usize = 64 << 10;

/// How long the watching thread rests between checks of the deadline and the shutdown flag when
/// nothing wakes it; ffprobe's end wakes it at once.
const WATCH_INTERVAL: Duration = Duration::from_millis(10);

/// The ffprobe program and any arguments that come before ffprobe's own.
pub(crate) struct Ffprobe {
    program: PathBuf,
    leading: Vec<String>,
}

/// The ffprobe children running now, so that a shutdown can kill them.
#[derive(Default)]
pub(crate) struct Children {
    live: Mutex<BTreeMap<u64, Arc<Mutex<Child>>>>,
    next: AtomicU64,
}

/// Why a run ended before ffprobe did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cut {
    Deadline,
    Shutdown,
    /// The system could not say whether the child is still running; it was killed.
    Lost,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Children {
    fn add(&self, child: Arc<Mutex<Child>>) -> u64 {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        lock(&self.live).insert(id, child);
        id
    }

    fn remove(&self, id: u64) {
        lock(&self.live).remove(&id);
    }

    /// Kills every child running now; each read then ends at its next check.
    pub(crate) fn kill_all(&self) {
        let live: Vec<Arc<Mutex<Child>>> = lock(&self.live).values().cloned().collect();
        for child in live {
            // A child that has already ended answers an error here, which changes nothing.
            let _ = lock(&child).kill();
        }
    }

    #[cfg(all(test, unix))]
    pub(crate) fn len(&self) -> usize {
        lock(&self.live).len()
    }
}

/// Removes a child from the running set when its run ends, however it ends.
struct Registered<'a> {
    children: &'a Children,
    id: u64,
}

impl Drop for Registered<'_> {
    fn drop(&mut self) {
        self.children.remove(self.id);
    }
}

impl Ffprobe {
    pub(crate) fn new(program: PathBuf) -> Ffprobe {
        Ffprobe {
            program,
            leading: Vec::new(),
        }
    }

    /// A stand-in run as `sh -c script`, with ffprobe's arguments after it; tests only.
    #[cfg(all(test, unix))]
    pub(crate) fn script(script: &str) -> Ffprobe {
        Ffprobe {
            program: PathBuf::from("sh"),
            leading: vec!["-c".to_owned(), script.to_owned(), "ffprobe".to_owned()],
        }
    }

    /// Reads one file with ffprobe. A deadline or a shutdown while it runs kills the child.
    pub(crate) fn read(
        &self,
        file: &mut dyn ReadSeek,
        name: &LibPath,
        budget: &ParseBudget,
        stopped: &AtomicBool,
        children: &Children,
    ) -> Result<RawRead, ReadError> {
        budget.check()?;
        let mut child = Command::new(&self.program)
            .args(&self.leading)
            .args(ARGS)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| ReadError::transient(format!("ffprobe could not start: {error}")))?;
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(ReadError::transient("ffprobe started without its pipes"));
        };
        let child = Arc::new(Mutex::new(child));
        let registered = Registered {
            children,
            id: children.add(Arc::clone(&child)),
        };
        let watcher = thread::current();
        let run = thread::scope(|scope| {
            let feeder = scope.spawn(move || feed(file, stdin));
            let output = scope.spawn(move || {
                let text = read_capped(stdout, OUTPUT_CAP);
                watcher.unpark();
                text
            });
            let errors = scope.spawn(move || read_capped(stderr, ERROR_CAP));
            let ended = watch(&child, budget, stopped);
            let fed = feeder
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("the feeding thread panicked")));
            let output = output
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("the reading thread panicked")));
            let errors = errors.join().unwrap_or_else(|_| Ok(Vec::new()));
            (ended, fed, output, errors)
        });
        drop(registered);
        let (ended, fed, output, errors) = run;
        // A shutdown or a deadline at any point of the run decides, even when ffprobe ended on its
        // own in the meantime.
        if stopped.load(Ordering::Acquire) {
            return Err(ReadError::transient("the reader is shut down"));
        }
        if budget.expired() {
            return Err(ReadError::deadline());
        }
        let status = match ended {
            Ok(status) => status,
            Err(Cut::Deadline) => return Err(ReadError::deadline()),
            Err(Cut::Shutdown) => return Err(ReadError::transient("the reader is shut down")),
            Err(Cut::Lost) => return Err(ReadError::transient("ffprobe could not be watched")),
        };
        if let Err(error) = fed {
            return Err(ReadError::transient(format!(
                "the file could not be read: {error}"
            )));
        }
        let output = output
            .map_err(|error| ReadError::transient(format!("ffprobe's output could not be read: {error}")))?;
        if !status.success() {
            let text = errors.unwrap_or_default();
            let first = String::from_utf8_lossy(&text);
            let first = first.lines().next().unwrap_or("").trim();
            return Err(ReadError::permanent(format!(
                "ffprobe cannot read this file ({status}): {first}"
            )));
        }
        if output.len() as u64 > OUTPUT_CAP {
            return Err(ReadError::permanent(
                "ffprobe's output for this file is too large",
            ));
        }
        let read = probe_read(&output).map_err(ReadError::permanent)?;
        let mut raw = read.into_raw_read();
        raw.container = container_for_name(name);
        raw.source = ExtractSource::Ffprobe;
        Ok(raw)
    }
}

/// Waits for the child to end, killing it at a deadline or a shutdown. The child is always
/// waited for, so none is left behind.
fn watch(child: &Mutex<Child>, budget: &ParseBudget, stopped: &AtomicBool) -> Result<ExitStatus, Cut> {
    loop {
        let cut = if stopped.load(Ordering::Acquire) {
            Some(Cut::Shutdown)
        } else if budget.expired() {
            Some(Cut::Deadline)
        } else {
            None
        };
        let mut guard = lock(child);
        if let Some(cut) = cut {
            let _ = guard.kill();
            let _ = guard.wait();
            return Err(cut);
        }
        match guard.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {}
            Err(_) => {
                let _ = guard.kill();
                let _ = guard.wait();
                return Err(Cut::Lost);
            }
        }
        drop(guard);
        thread::park_timeout(WATCH_INTERVAL);
    }
}

/// Writes the whole file to ffprobe's input from its start. ffprobe closing its input early (it
/// has read enough, or it was killed) ends the feed without an error.
fn feed(file: &mut dyn ReadSeek, mut stdin: ChildStdin) -> io::Result<()> {
    file.seek(SeekFrom::Start(0))?;
    let mut buffer = vec![0_u8; FEED_BYTES];
    loop {
        let n = match file.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        match stdin.write_all(&buffer[..n]) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::BrokenPipe => return Ok(()),
            Err(error) => return Err(error),
        }
    }
}

/// Reads a pipe to its end, keeping at most one byte past `cap` so an oversized output shows.
fn read_capped(pipe: impl Read, cap: u64) -> io::Result<Vec<u8>> {
    let mut kept = Vec::new();
    let mut pipe = pipe;
    (&mut pipe).take(cap + 1).read_to_end(&mut kept)?;
    io::copy(&mut pipe, &mut io::sink())?;
    Ok(kept)
}

/// A number ffprobe prints either as a JSON number or as text.
fn number(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
    .filter(|n| n.is_finite())
}

/// A count in TagLib's range: rounded, below 0 as 0, past `u32::MAX` as `u32::MAX`.
fn count(value: f64) -> u32 {
    let rounded = value.round();
    if rounded <= 0.0 {
        0
    } else if rounded >= f64::from(u32::MAX) {
        u32::MAX
    } else {
        // Whole and inside the range after the checks above.
        rounded as u32
    }
}

/// A tag object's entries: keys in ASCII upper case as TagLib's property map keeps them, each
/// value cut at its first NUL as go-taglib's C strings are; keys holding a tab are left out.
fn add_tags(tags: &mut Tags, object: Option<&Value>) {
    let Some(Value::Object(object)) = object else {
        return;
    };
    for (key, value) in object {
        let Value::String(text) = value else {
            continue;
        };
        if key.is_empty() || key.contains('\t') {
            continue;
        }
        let key = key.to_ascii_uppercase();
        if tags.contains_key(&key) {
            continue;
        }
        let text = text.split('\0').next().unwrap_or_default();
        tags.insert(key, vec![text.to_owned()]);
    }
}

/// ffprobe's JSON as a TagLib-shaped read: the container's tags, then the first audio stream's
/// tags for names the container lacks; length and bitrate from the container, else the stream;
/// rate, channels, bit depth and codec from the stream; a picture for each attached picture.
fn probe_read(output: &[u8]) -> Result<TaglibRead, String> {
    let json: Value =
        serde_json::from_slice(output).map_err(|error| format!("ffprobe's output is not JSON: {error}"))?;
    let streams = json
        .get("streams")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let audio = streams
        .iter()
        .find(|s| {
            s.get("codec_type").and_then(Value::as_str) == Some("audio")
                && s.pointer("/disposition/attached_pic").and_then(Value::as_i64) != Some(1)
        })
        .ok_or_else(|| "ffprobe finds no audio stream in this file".to_owned())?;
    let format = json.get("format");
    let mut tags = Tags::new();
    add_tags(&mut tags, format.and_then(|f| f.get("tags")));
    add_tags(&mut tags, audio.get("tags"));
    let seconds = number(format.and_then(|f| f.get("duration"))).or_else(|| number(audio.get("duration")));
    let bits_per_second =
        number(format.and_then(|f| f.get("bit_rate"))).or_else(|| number(audio.get("bit_rate")));
    let bits = number(audio.get("bits_per_raw_sample"))
        .filter(|b| *b > 0.0)
        .or_else(|| number(audio.get("bits_per_sample")))
        .unwrap_or(0.0);
    let images = streams
        .iter()
        .filter(|s| s.pointer("/disposition/attached_pic").and_then(Value::as_i64) == Some(1))
        .count();
    let properties = TaglibProperties {
        length_ms: seconds.map_or(0, |s| count(s * 1000.0)),
        channels: number(audio.get("channels")).map_or(0, count),
        sample_rate: number(audio.get("sample_rate")).map_or(0, count),
        bitrate: bits_per_second.map_or(0, |b| count(b / 1000.0)),
        bits_per_sample: count(bits),
        images,
        codec: audio
            .get("codec_name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_ascii_uppercase(),
    };
    Ok(TaglibRead {
        format: TaglibFormat::Unknown,
        tags,
        raw: Tags::new(),
        properties,
    })
}

#[cfg(test)]
#[path = "ffprobe_tests.rs"]
mod tests;
