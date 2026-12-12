//! The dashboard card's words for every state of the library. Pure: the service gathers
//! the facts, this decides what a person reads and which buttons they get.

use octo_core::fingerprint::heart_gate::AcquisitionOrigin;
use octo_store::StoreState as StoreLife;
use serde::{Deserialize, Serialize};

use super::kinds::{PassKind, ReportKind};
use super::scanner::{AcceptMode, RootCounts};
use super::seam::SeamStatus;
use super::service::Mode;
use super::state::{Adoption, Breaker, LibraryState, Mounted};
use crate::services::common::{AlbumWalksStatus, GateParkedStatus, ParkedSummary};
use crate::services::gate::{LastAnswer, Target};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    #[default]
    Off,
    Opening,
    WaitingForFolder,
    CheckingRoot,
    Running,
}

/// An accept-root pass's result, as the card shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AcceptSeen {
    pub asked: AcceptMode,
    pub accepted: bool,
    pub found: RootCounts,
    /// An apply that found other counts than the ones confirmed, and ran as a preview.
    pub changed: bool,
}

/// What the service knows beyond the library state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CardFacts {
    pub phase: Phase,
    pub root: Option<String>,
    pub root_line: Option<String>,
    pub placement_line: Option<String>,
    pub follow_line: Option<String>,
    pub last_error: Option<String>,
    pub open_error: Option<String>,
    pub last_root: Option<RootCounts>,
    pub accept: Option<AcceptSeen>,
    pub unreadable: u64,
    pub raw_cut: u64,
    pub held: u64,
    pub last_whole_ms: Option<i64>,
    /// Navidrome's songs were found where the root says (adoption may run).
    pub verified: bool,
    /// Selected Navidrome library name when Navidrome reports more than one library.
    pub indexed_library_name: Option<String>,
    /// Number of other Navidrome libraries not included in Octo's own index.
    pub other_library_count: usize,
}

/// Snapshot of work waiting on the music folder or the members folder, plus the health of the
/// persisted waiting-work files (`gate-parked.json` and `album-walks.json`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaitingWork {
    /// Queue-parked entries summarized by target and origin (record followers counted under
    /// their owner's target).
    pub queue: ParkedSummary,
    /// Live probe tickets registered per target: `[MusicRoot, Pool]`. Includes queue parks,
    /// walks and direct callers in `await_free`, chain waits, Lidarr held placements, paused
    /// jobs, and loaded records waiting at startup.
    pub probe_tickets: [usize; 2],
    /// Last recorded gate answer per target: `[MusicRoot, Pool]`.
    pub last_answers: [LastAnswer; 2],
    /// Measured monotonic closed duration per target in milliseconds: `[MusicRoot, Pool]`.
    pub closed_ms: [u64; 2],
    /// Health of `gate-parked.json`.
    pub parked_store: GateParkedStatus,
    /// Health of `album-walks.json`.
    pub album_walks: AlbumWalksStatus,
}

impl Default for WaitingWork {
    fn default() -> Self {
        WaitingWork {
            queue: ParkedSummary::default(),
            probe_tickets: [0, 0],
            last_answers: [LastAnswer::Unknown, LastAnswer::Unknown],
            closed_ms: [0, 0],
            parked_store: GateParkedStatus::default(),
            album_walks: AlbumWalksStatus::Ok,
        }
    }
}

impl WaitingWork {
    /// Total waiting items for `target`, combining queue parks (including record followers under
    /// their owner's target) and any other live probe tickets on that target without double
    /// counting queue entries that hold a probe ticket.
    pub fn target_count(&self, target: Target) -> u64 {
        let idx = target_index(target);
        self.queue.by_target[idx].max(self.probe_tickets[idx]) as u64
    }

    /// Total waiting items across both targets.
    pub fn total_waiting(&self) -> u64 {
        self.target_count(Target::MusicRoot) + self.target_count(Target::Pool)
    }

    /// Live probe tickets beyond queue-parked entries (album walks, chain waits, Lidarr held
    /// placements, paused jobs, and loaded startup records).
    pub fn other_probe_tickets(&self) -> u64 {
        let music_extra = self.probe_tickets[0].saturating_sub(self.queue.by_target[0]);
        let pool_extra = self.probe_tickets[1].saturating_sub(self.queue.by_target[1]);
        (music_extra + pool_extra) as u64
    }

    /// Whether `gate-parked.json` or `album-walks.json` has an active warning to surface.
    pub fn has_store_warnings(&self) -> bool {
        self.parked_store.last_write_error.is_some()
            || self.parked_store.memory_only
            || !self.parked_store.bad_copies.is_empty()
            || !matches!(self.album_walks, AlbumWalksStatus::Ok)
    }

    /// Whether either target has waiting work, an active closed state, or a store warning.
    pub fn has_notice(&self) -> bool {
        self.total_waiting() > 0
            || self.has_store_warnings()
            || matches!(self.last_answers[0], LastAnswer::Wait { .. })
            || matches!(self.last_answers[1], LastAnswer::Wait { .. })
    }
}

pub struct CardInput<'a> {
    pub enabled: bool,
    pub mode: Mode,
    pub store: Option<&'a StoreLife>,
    /// The live library file's name (`Store::path`): `library.db`, or `library.<n>.db` after a take-over copied it.
    pub db_file: &'a str,
    pub library: &'a LibraryState,
    pub facts: &'a CardFacts,
    pub seam: Option<&'a SeamStatus>,
    /// The lines of the newest album-rule, version and settings reports.
    pub report_lines: &'a [String],
    pub waiting: Option<&'a WaitingWork>,
    pub retry_seconds: u64,
    pub now_ms: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Tone {
    Ok,
    Warn,
    Bad,
    Off,
    Pending,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Progress {
    pub done: u64,
    /// `None` while the count is not known (listing).
    pub total: Option<u64>,
    pub words: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Fact {
    pub label: String,
    pub value: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Line {
    pub tone: Tone,
    pub text: String,
    /// The report the line's "Show files" opens.
    pub report: Option<ReportKind>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ActionKind {
    Primary,
    Quiet,
    Danger,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Confirm {
    pub title: String,
    pub body: String,
    pub ok: String,
}

/// The counts an apply carries back, as the admin saw them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Expect {
    pub files_here: u64,
    pub known_found: u64,
    pub known: u64,
}

impl From<RootCounts> for Expect {
    fn from(counts: RootCounts) -> Expect {
        Expect {
            files_here: counts.files_here,
            known_found: counts.known_found,
            known: counts.known,
        }
    }
}

impl From<Expect> for RootCounts {
    fn from(expect: Expect) -> RootCounts {
        RootCounts {
            files_here: expect.files_here,
            known_found: expect.known_found,
            known: expect.known,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Action {
    /// `scan`, `accept-preview`, `accept-apply`, `rebuild` or `retry`.
    pub id: String,
    pub label: String,
    pub kind: ActionKind,
    pub confirm: Option<Confirm>,
    pub expect: Option<Expect>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WaitingTarget {
    pub id: &'static str,
    pub label: String,
    pub count: u64,
    pub state: Tone,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closed_for: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WaitingOrigin {
    pub id: &'static str,
    pub label: String,
    pub count: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WaitingView {
    pub total: u64,
    pub summary: String,
    pub targets: Vec<WaitingTarget>,
    pub origins: Vec<WaitingOrigin>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CardView {
    pub tone: Tone,
    pub headline: String,
    pub detail: Option<String>,
    pub progress: Option<Progress>,
    pub facts: Vec<Fact>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting: Option<WaitingView>,
    pub lines: Vec<Line>,
    pub actions: Vec<Action>,
    /// The card asks again soon while this is set.
    pub busy: bool,
    /// Show this card on the Status page even while Octo's own library is turned off
    /// (for example, when work is waiting on the members folder or a saved waiting-work
    /// file needs attention).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub show_when_off: bool,
    /// Footer caption naming the affected folder(s).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub foot: Option<String>,
}

fn card(tone: Tone, headline: &str, detail: Option<String>) -> CardView {
    CardView {
        tone,
        headline: headline.to_owned(),
        detail,
        progress: None,
        facts: Vec::new(),
        waiting: None,
        lines: Vec::new(),
        actions: Vec::new(),
        busy: false,
        show_when_off: false,
        foot: None,
    }
}

fn action(id: &str, label: &str, kind: ActionKind) -> Action {
    Action {
        id: id.to_owned(),
        label: label.to_owned(),
        kind,
        confirm: None,
        expect: None,
    }
}

fn plural(count: u64, one: &str, many: &str) -> String {
    format!("{} {}", grouped(count), if count == 1 { one } else { many })
}

/// A count with thousands separated by commas.
pub fn grouped(count: u64) -> String {
    let digits = count.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

fn counts_words(counts: &RootCounts) -> String {
    format!(
        "{} here, {} of {} found.",
        plural(counts.files_here, "file", "files"),
        grouped(counts.known_found),
        plural(counts.known, "known song", "known songs"),
    )
}

/// Another module's line as a sentence on the card: a capital first letter and a closing period.
pub fn sentence(line: &str) -> String {
    let line = line.trim();
    let mut chars = line.chars();
    let mut out: String = match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => return String::new(),
    };
    if !out.ends_with(['.', '!', '?']) {
        out.push('.');
    }
    out
}

/// "just now", "1 min ago", "5 min ago", "3 h ago", "2 days ago".
pub fn ago(now_ms: i64, then_ms: i64) -> String {
    let minutes = ((now_ms - then_ms).max(0) / 60_000) as u64;
    match minutes {
        0 => "just now".to_owned(),
        1..=59 => format!("{minutes} min ago"),
        60..=2_879 => format!("{} h ago", minutes / 60),
        _ => format!("{} days ago", minutes / 1_440),
    }
}

/// Formats a measured closed duration in milliseconds for status cards and activity items:
/// `"just now"`, `"45 s"`, `"1 min"`, `"12 min"`, `"1 h 5 min"`, `"2 h"`, `"2 days 2 h"`.
pub fn held_for(ms: u64) -> String {
    let total_secs = ms / 1_000;
    if total_secs < 60 {
        return if total_secs == 0 {
            "just now".to_owned()
        } else {
            format!("{total_secs} s")
        };
    }
    let total_mins = total_secs / 60;
    if total_mins < 60 {
        return format!("{total_mins} min");
    }
    let total_hours = total_mins / 60;
    let rem_mins = total_mins % 60;
    if total_hours < 48 {
        return if rem_mins == 0 {
            format!("{total_hours} h")
        } else {
            format!("{total_hours} h {rem_mins} min")
        };
    }
    let days = total_hours / 24;
    let rem_hours = total_hours % 24;
    let day_word = if days == 1 { "day" } else { "days" };
    if rem_hours == 0 {
        format!("{days} {day_word}")
    } else {
        format!("{days} {day_word} {rem_hours} h")
    }
}

/// The card for this moment.
pub fn view(input: &CardInput<'_>) -> CardView {
    let facts = input.facts;
    if !input.enabled {
        if let Some(waiting) = input.waiting.filter(|w| w.has_notice()) {
            let pool_count = waiting.target_count(Target::Pool);
            let music_count = waiting.target_count(Target::MusicRoot);
            let pool_closed = matches!(waiting.last_answers[1], LastAnswer::Wait { .. });
            let headline = if pool_count > 0 || pool_closed {
                "Waiting for the members folder"
            } else if music_count > 0 {
                "Waiting for the music folder"
            } else {
                "Saved waiting work needs attention"
            };
            let detail = (waiting.total_waiting() > 0 || pool_closed).then(|| {
                "Octo keeps waiting work queued and finishes it automatically once the folder answers."
                    .to_owned()
            });
            let mut view = card(Tone::Warn, headline, detail);
            view.show_when_off = true;
            attach_waiting(waiting, &mut view);
            view.foot = Some(off_waiting_foot(view.waiting.as_ref()));
            return view;
        }
        return card(
            Tone::Off,
            "Off",
            Some("When this is on, Octo keeps its own index of your music folder. Navidrome keeps serving your music either way.".to_owned()),
        );
    }
    let mut view = if let Some(error) = &facts.open_error {
        let mut view = card(
            Tone::Bad,
            "The library database could not be opened",
            Some(format!("{} Octo tries again every few seconds.", sentence(error))),
        );
        view.busy = true;
        view.actions.push(action("retry", "Try again", ActionKind::Quiet));
        view
    } else {
        match input.store {
            None | Some(StoreLife::Opening) => {
                let mut view = card(Tone::Pending, "Opening the library database", None);
                view.busy = true;
                view
            }
            Some(StoreLife::Held { holder }) => {
                let mut view = card(
                    Tone::Warn,
                    "Another Octo is using this library",
                    Some(format!(
                        "{holder} holds {}. This server tries again every few seconds and starts once it is free.",
                        input.db_file
                    )),
                );
                view.busy = true;
                view
            }
            Some(StoreLife::TakenOver { by }) => {
                let mut view = card(
                    Tone::Bad,
                    "Another Octo took over this library",
                    Some(format!(
                        "{by} took {} over. This server stopped writing to it and tries again every few seconds.",
                        input.db_file
                    )),
                );
                view.busy = true;
                view
            }
            Some(StoreLife::Corrupt { detail }) => {
                let mut view = card(Tone::Bad, "The library database is damaged", Some(detail.clone()));
                view.actions.push(Action {
                    confirm: Some(Confirm {
                        title: "Rebuild the library database?".to_owned(),
                        body: match input.mode {
                            Mode::Navidrome => "Octo moves the damaged file aside, keeping it, and indexes your music folder again. Navidrome's songs and your files are not touched.",
                            Mode::Octo => "Octo moves the damaged file aside, keeping it, and indexes your music folder again. Your music files are not touched.",
                        }
                        .to_owned(),
                        ok: "Rebuild".to_owned(),
                    }),
                    ..action("rebuild", "Rebuild", ActionKind::Danger)
                });
                view
            }
            Some(StoreLife::TooNew { .. }) => card(
                Tone::Bad,
                "The library database is from a newer Octo",
                Some("Update Octo to use it, or turn Octo's own library off.".to_owned()),
            ),
            Some(StoreLife::Failed { error }) => {
                let mut view = card(
                    Tone::Bad,
                    "The library database could not be opened",
                    Some(format!("{} Octo tries again every few seconds.", sentence(error))),
                );
                view.busy = true;
                view
            }
            Some(StoreLife::Closed) => {
                let mut view = card(Tone::Pending, "Closing the library database", None);
                view.busy = true;
                view
            }
            Some(StoreLife::Open | StoreLife::WriteFailed { .. }) => running(input),
        }
    };
    if let Some(StoreLife::WriteFailed { code }) = input.store {
        view.lines.push(Line {
            tone: Tone::Warn,
            text: format!(
                "The last write to the library database failed ({code}). Octo tries again with the next one."
            ),
            report: None,
        });
    }
    if let Some(waiting) = input.waiting {
        attach_waiting(waiting, &mut view);
    }
    view.foot = Some(match facts.root.as_deref().filter(|root| !root.is_empty()) {
        Some(root) => format!("Your music folder, {root}"),
        None => "Your music folder".to_owned(),
    });
    view
}

fn off_waiting_foot(waiting: Option<&WaitingView>) -> String {
    let Some(waiting) = waiting else {
        return "Config folder".to_owned();
    };
    let has_music = waiting.targets.iter().any(|target| target.id == "music");
    let has_pool = waiting.targets.iter().any(|target| target.id == "pool");
    match (has_music, has_pool) {
        (true, true) => "Music and members folders".to_owned(),
        (true, false) => "Music folder".to_owned(),
        (false, true) => "Members folder".to_owned(),
        (false, false) => "Config folder".to_owned(),
    }
}

fn target_index(target: Target) -> usize {
    match target {
        Target::MusicRoot => 0,
        Target::Pool => 1,
    }
}

fn origin_id(origin: Option<AcquisitionOrigin>) -> &'static str {
    match origin {
        Some(AcquisitionOrigin::Heart) => "heart",
        Some(AcquisitionOrigin::AlbumHeart) => "album-heart",
        Some(AcquisitionOrigin::Play) => "play",
        Some(AcquisitionOrigin::Import) => "import",
        Some(AcquisitionOrigin::Request) => "request",
        Some(AcquisitionOrigin::Replacement) => "replacement",
        Some(AcquisitionOrigin::SongFinderPick) => "pick",
        None => "other",
    }
}

fn origin_label(origin: Option<AcquisitionOrigin>, count: u64) -> &'static str {
    let one = count == 1;
    match origin {
        Some(AcquisitionOrigin::Heart) => {
            if one {
                "heart"
            } else {
                "hearts"
            }
        }
        Some(AcquisitionOrigin::AlbumHeart) => {
            if one {
                "album heart"
            } else {
                "album hearts"
            }
        }
        Some(AcquisitionOrigin::Play) => {
            if one {
                "play"
            } else {
                "plays"
            }
        }
        Some(AcquisitionOrigin::Import) => {
            if one {
                "import"
            } else {
                "imports"
            }
        }
        Some(AcquisitionOrigin::Request) => {
            if one {
                "family request"
            } else {
                "family requests"
            }
        }
        Some(AcquisitionOrigin::Replacement) => {
            if one {
                "replacement"
            } else {
                "replacements"
            }
        }
        Some(AcquisitionOrigin::SongFinderPick) => {
            if one {
                "Find songs pick"
            } else {
                "Find songs picks"
            }
        }
        None => {
            if one {
                "other request"
            } else {
                "other requests"
            }
        }
    }
}

fn attach_waiting(waiting: &WaitingWork, view: &mut CardView) {
    let mut targets = Vec::new();
    for (target, id, label) in [
        (Target::MusicRoot, "music", "Music folder"),
        (Target::Pool, "pool", "Members folder"),
    ] {
        let idx = target_index(target);
        let count = waiting.target_count(target);
        let last = &waiting.last_answers[idx];
        let closed = matches!(last, LastAnswer::Wait { .. });
        if count == 0 && !closed {
            continue;
        }
        let closed_for = (closed && waiting.closed_ms[idx] > 0)
            .then(|| format!("Unavailable for {}", held_for(waiting.closed_ms[idx])));
        let line = match last {
            LastAnswer::Wait { line } if !line.trim().is_empty() => Some(sentence(line)),
            _ => None,
        };
        targets.push(WaitingTarget {
            id,
            label: label.to_owned(),
            count,
            state: if closed { Tone::Warn } else { Tone::Pending },
            closed_for,
            line,
        });
    }

    let total = waiting.total_waiting();
    if !targets.is_empty() {
        let mut origins = Vec::new();
        for &(origin, count) in &waiting.queue.by_origin {
            if count == 0 {
                continue;
            }
            let count = count as u64;
            origins.push(WaitingOrigin {
                id: origin_id(origin),
                label: origin_label(origin, count).to_owned(),
                count,
            });
        }
        if waiting.queue.settle_count > 0 {
            let count = waiting.queue.settle_count as u64;
            origins.push(WaitingOrigin {
                id: "member-link",
                label: if count == 1 {
                    "member link".to_owned()
                } else {
                    "member links".to_owned()
                },
                count,
            });
        }
        let other = waiting.other_probe_tickets();
        if other > 0 {
            origins.push(WaitingOrigin {
                id: "other-task",
                label: if other == 1 {
                    "other waiting task".to_owned()
                } else {
                    "other waiting tasks".to_owned()
                },
                count: other,
            });
        }
        let summary = if total > 0 {
            format!("{} waiting", plural(total, "item", "items"))
        } else if targets.len() == 2 {
            "Music and members folders unavailable".to_owned()
        } else if targets[0].id == "music" {
            "Music folder unavailable".to_owned()
        } else {
            "Members folder unavailable".to_owned()
        };
        view.waiting = Some(WaitingView {
            total,
            summary,
            targets,
            origins,
        });
        view.busy = true;
    }

    if let Some(error) = &waiting.parked_store.last_write_error {
        view.lines.push(Line {
            tone: Tone::Warn,
            text: format!(
                "Could not save waiting work (gate-parked.json): {}. Waiting items stay in memory and Octo tries writing again at the next change.",
                error.trim().trim_end_matches('.')
            ),
            report: None,
        });
    }
    if waiting.parked_store.memory_only {
        let text = match &waiting.parked_store.io_error {
            Some(error) if !error.trim().is_empty() => format!(
                "Saved waiting work (gate-parked.json) could not be read ({}). Octo keeps new waiting work in memory without overwriting the file and tries reading it again later.",
                error.trim().trim_end_matches('.')
            ),
            _ => "Saved waiting work (gate-parked.json) could not be read. Octo keeps new waiting work in memory without overwriting the file and tries reading it again later.".to_owned(),
        };
        view.lines.push(Line {
            tone: Tone::Warn,
            text,
            report: None,
        });
    }
    if !waiting.parked_store.bad_copies.is_empty() {
        let count = waiting.parked_store.bad_copies.len() as u64;
        let latest = waiting
            .parked_store
            .bad_copies
            .last()
            .map(String::as_str)
            .unwrap_or("gate-parked.json.bad");
        let text = if count == 1 {
            format!(
                "An unreadable waiting-work file was moved aside as {latest}. Octo keeps it until you remove it."
            )
        } else {
            format!(
                "{} unreadable waiting-work files were moved aside (latest: {latest}). Octo keeps them until you remove them.",
                grouped(count)
            )
        };
        view.lines.push(Line {
            tone: Tone::Warn,
            text,
            report: None,
        });
    }
    match &waiting.album_walks {
        AlbumWalksStatus::Ok => {}
        AlbumWalksStatus::WriteError { message } => {
            view.lines.push(Line {
                tone: Tone::Warn,
                text: format!(
                    "Could not save album downloads (album-walks.json): {}. Running album downloads stay in memory.",
                    message.trim().trim_end_matches('.')
                ),
                report: None,
            });
        }
        AlbumWalksStatus::ReadError { message } => {
            view.lines.push(Line {
                tone: Tone::Warn,
                text: format!(
                    "Saved album downloads (album-walks.json) could not be read ({}). Octo keeps new ones in memory without overwriting the file.",
                    message.trim().trim_end_matches('.')
                ),
                report: None,
            });
        }
        AlbumWalksStatus::BadFile { copies } if !copies.is_empty() => {
            let count = copies.len() as u64;
            let latest = copies
                .last()
                .map(String::as_str)
                .unwrap_or("album-walks.json.bad");
            let text = if count == 1 {
                format!(
                    "An unreadable album-downloads file was moved aside as {latest}. Octo keeps it until you remove it."
                )
            } else {
                format!(
                    "{} unreadable album-downloads files were moved aside (latest: {latest}). Octo keeps them until you remove them.",
                    grouped(count)
                )
            };
            view.lines.push(Line {
                tone: Tone::Warn,
                text,
                report: None,
            });
        }
        AlbumWalksStatus::BadFile { .. } => {}
    }
}

fn running(input: &CardInput<'_>) -> CardView {
    let (facts, library) = (input.facts, input.library);
    let mut view = match facts.phase {
        Phase::Off | Phase::Opening => {
            let mut view = card(Tone::Pending, "Opening the library database", None);
            view.busy = true;
            view
        }
        Phase::WaitingForFolder => card(
            Tone::Pending,
            "Waiting for the music folder",
            Some("Octo learns where your music is from Navidrome when it starts.".to_owned()),
        ),
        Phase::CheckingRoot => {
            let mut view = card(
                Tone::Pending,
                "Checking the music folder",
                Some(facts.root_line.clone().unwrap_or_else(|| {
                    match input.mode {
                        Mode::Navidrome => {
                            "Octo is finding where your music folder sits in Navidrome's library."
                        }
                        Mode::Octo => "Octo is opening your music folder.",
                    }
                    .to_owned()
                })),
            );
            view.busy = facts.root_line.is_none();
            view
        }
        Phase::Running => state_card(input),
    };
    if facts.phase == Phase::Running && library.counts.present + library.counts.missing > 0 {
        view.facts = vec![
            Fact {
                label: "Songs".to_owned(),
                value: grouped(library.counts.present),
            },
            Fact {
                label: "Missing".to_owned(),
                value: grouped(library.counts.missing),
            },
            Fact {
                label: "Unreadable".to_owned(),
                value: grouped(facts.unreadable),
            },
        ];
    }
    lines(input, &mut view);
    view
}

fn state_card(input: &CardInput<'_>) -> CardView {
    let (facts, library) = (input.facts, input.library);
    if let Breaker::Open { kind } = library.breaker {
        let mut view = card(
            Tone::Warn,
            "The music folder stopped answering",
            Some(format!(
                "Its {} calls ran past their time. Octo changes nothing in the library meanwhile and tries the folder again every {} s.",
                kind.name(),
                input.retry_seconds
            )),
        );
        view.busy = true;
        return view;
    }
    if let Some(pass) = &library.pass {
        let first = library.last_pass.is_none() && pass.kind == PassKind::Whole;
        let mut view = card(
            Tone::Pending,
            if first {
                "Indexing your music for the first time"
            } else {
                "Checking for changes"
            },
            first.then(|| {
                match input.mode {
                    Mode::Navidrome => {
                        "Every song is read once. Navidrome keeps serving your music meanwhile."
                    }
                    Mode::Octo => "Every song is read once. Songs show up in your apps as they are read.",
                }
                .to_owned()
            }),
        );
        view.busy = true;
        view.progress = Some(if pass.to_read > 0 {
            Progress {
                done: pass.read,
                total: Some(pass.to_read),
                words: format!(
                    "{} of {} read",
                    grouped(pass.read),
                    plural(pass.to_read, "file", "files")
                ),
            }
        } else {
            Progress {
                done: pass.listed,
                total: None,
                words: format!("{} found so far", plural(pass.listed, "file", "files")),
            }
        });
        return view;
    }
    match library.mounted {
        Mounted::Unproven => {
            let mut view = card(
                Tone::Warn,
                "The music folder looks different",
                Some(match &facts.last_root {
                    Some(counts) => {
                        format!("{} Octo changes nothing until you choose.", counts_words(counts))
                    }
                    None => "Octo changes nothing until you choose.".to_owned(),
                }),
            );
            view.actions
                .push(action("accept-preview", "Check again", ActionKind::Quiet));
            if let Some(counts) = facts.last_root {
                view.actions.push(Action {
                    confirm: Some(Confirm {
                        title: "Use this folder as the library?".to_owned(),
                        body: format!(
                            "{} Songs that are not here show as missing; their ids come back if they return.",
                            counts_words(&counts)
                        ),
                        ok: "Use this folder".to_owned(),
                    }),
                    expect: Some(counts.into()),
                    ..action(
                        "accept-apply",
                        "Use this folder as the library",
                        ActionKind::Danger,
                    )
                });
            }
            view
        }
        Mounted::Unknown => card(Tone::Pending, "Waiting for the first check", None),
        Mounted::Proven => {
            let mut view = card(
                Tone::Ok,
                "Up to date",
                facts
                    .last_whole_ms
                    .map(|then| format!("Last checked {}.", ago(input.now_ms, then))),
            );
            view.actions.push(action("scan", "Check now", ActionKind::Quiet));
            view
        }
    }
}

fn lines(input: &CardInput<'_>, view: &mut CardView) {
    let (facts, library) = (input.facts, input.library);
    let mut push =
        |tone: Tone, text: String, report: Option<ReportKind>| view.lines.push(Line { tone, text, report });
    if let Some(accept) = &facts.accept {
        match (accept.asked, accept.accepted, accept.changed) {
            (_, _, true) => push(
                Tone::Warn,
                format!(
                    "The folder changed before Octo used it, so nothing changed. Now: {}",
                    counts_words(&accept.found)
                ),
                None,
            ),
            (AcceptMode::Apply, true, false) => {
                push(Tone::Ok, "This folder is now the library.".to_owned(), None)
            }
            (AcceptMode::Preview, _, false) => push(
                Tone::Ok,
                format!("Checked: {}", counts_words(&accept.found)),
                None,
            ),
            _ => {}
        }
    }
    if facts.held > 0 || library.held > 0 {
        let held = facts.held.max(library.held);
        push(
            Tone::Warn,
            format!(
                "{} look gone. Octo waits for the next folder check before it marks them missing. Click Check now to run one right away.",
                plural(held, "song", "songs")
            ),
            Some(ReportKind::Held),
        );
    }
    if facts.unreadable > 0 {
        push(
            Tone::Warn,
            format!("{} could not be read.", plural(facts.unreadable, "file", "files")),
            Some(ReportKind::Unreadable),
        );
    }
    if facts.raw_cut > 0 {
        push(
            Tone::Ok,
            format!(
                "{} carry more tags than Octo keeps whole; the rest are cut.",
                plural(facts.raw_cut, "file", "files")
            ),
            Some(ReportKind::RawCut),
        );
    }
    if let Some(line) = &facts.root_line
        && facts.phase == Phase::Running
    {
        push(Tone::Warn, line.clone(), None);
    }
    if input.mode == Mode::Navidrome {
        if facts.other_library_count > 0 {
            let other = plural(
                facts.other_library_count as u64,
                "other library",
                "other libraries",
            );
            let verb = if facts.other_library_count == 1 {
                "stays"
            } else {
                "stay"
            };
            let text = match facts
                .indexed_library_name
                .as_deref()
                .filter(|name| !name.is_empty())
            {
                Some(name) => {
                    format!("Indexing Navidrome library '{name}'; {other} {verb} on Navidrome only.")
                }
                None => format!("Indexing one Navidrome library; {other} {verb} on Navidrome only."),
            };
            push(Tone::Ok, text, None);
        }
        if let Some(line) = &facts.placement_line {
            push(Tone::Warn, sentence(line), None);
        }
        if let Some(line) = &facts.follow_line {
            push(Tone::Warn, sentence(line), None);
        }
        if library.adoption == Adoption::Running {
            push(Tone::Pending, "Taking Navidrome's song ids.".to_owned(), None);
        }
    }
    if !matches!(library.breaker, Breaker::Open { .. })
        && let Some(line) = input.seam.and_then(SeamStatus::line)
    {
        push(Tone::Warn, sentence(&line), None);
    }
    for line in input.report_lines {
        push(Tone::Warn, sentence(line), None);
    }
    if let Some(error) = &facts.last_error {
        push(Tone::Bad, error.clone(), None);
    }
}

#[cfg(test)]
#[path = "card_tests.rs"]
mod tests;
