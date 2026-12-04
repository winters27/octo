//! The holder record: who holds the store, written to the lock file and to the owner file.

/// The record's first line.
pub const RECORD_HEAD: &str = "octo-store-holder 1";

/// A server that holds, or held, the store. `beat` rises every heartbeat in the owner file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holder {
    pub host: String,
    pub boot_id: String,
    pub instance: String,
    pub pid: u32,
    pub start_ticks: u64,
    pub beat: u64,
}

impl Holder {
    /// The record text. The beat is written as 20 digits, so one holder's record keeps one length and an overwrite
    /// in place never leaves a shorter file behind.
    pub fn record(&self) -> String {
        format!(
            "{RECORD_HEAD}\nhost={}\nboot={}\ninstance={}\npid={}\nstart={}\nbeat={:020}\n",
            one_line(&self.host),
            one_line(&self.boot_id),
            one_line(&self.instance),
            self.pid,
            self.start_ticks,
            self.beat
        )
    }

    /// The holder in `text`, when it is a record with an instance and a beat.
    pub fn parse(text: &str) -> Option<Holder> {
        let mut lines = text.lines();
        if lines.next()? != RECORD_HEAD {
            return None;
        }
        let mut holder = Holder {
            host: String::new(),
            boot_id: String::new(),
            instance: String::new(),
            pid: 0,
            start_ticks: 0,
            beat: 0,
        };
        let mut beat = None;
        for line in lines {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            match key {
                "host" => holder.host = value.to_string(),
                "boot" => holder.boot_id = value.to_string(),
                "instance" => holder.instance = value.to_string(),
                "pid" => holder.pid = value.parse().unwrap_or(0),
                "start" => holder.start_ticks = value.parse().unwrap_or(0),
                "beat" => beat = value.parse().ok(),
                _ => {}
            }
        }
        holder.beat = beat?;
        if holder.instance.is_empty() {
            return None;
        }
        Some(holder)
    }

    /// "host (process pid)", for status lines.
    pub fn describe(&self) -> String {
        let host = if self.host.is_empty() {
            "an unnamed host"
        } else {
            &self.host
        };
        format!("{host} (process {})", self.pid)
    }
}

fn one_line(value: &str) -> String {
    value.replace(['\n', '\r'], " ")
}

/// What a liveness check compares between two reads of an owner file.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Mark {
    Holder { instance: String, beat: u64 },
    Raw(Vec<u8>),
}

pub(crate) fn mark(bytes: &[u8]) -> Mark {
    match Holder::parse(&String::from_utf8_lossy(bytes)) {
        Some(holder) => Mark::Holder {
            instance: holder.instance,
            beat: holder.beat,
        },
        None => Mark::Raw(bytes.to_vec()),
    }
}

/// The holder a record names, or "another server" when it names none.
pub(crate) fn describe_bytes(bytes: &[u8]) -> String {
    Holder::parse(&String::from_utf8_lossy(bytes))
        .map(|holder| holder.describe())
        .unwrap_or_else(|| "another server".to_string())
}
