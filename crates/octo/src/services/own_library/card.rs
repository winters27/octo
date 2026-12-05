//! The dashboard card's words for every state of the library. Pure: the service gathers
//! the facts, this decides what a person reads and which buttons they get.

use octo_store::StoreState as StoreLife;
use serde::{Deserialize, Serialize};

use super::kinds::{PassKind, ReportKind};
use super::scanner::{AcceptMode, RootCounts};
use super::seam::SeamStatus;
use super::service::Mode;
use super::state::{Adoption, Breaker, LibraryState, Mounted};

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
    /// `scan`, `accept-preview`, `accept-apply` or `rebuild`.
    pub id: String,
    pub label: String,
    pub kind: ActionKind,
    pub confirm: Option<Confirm>,
    pub expect: Option<Expect>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CardView {
    pub tone: Tone,
    pub headline: String,
    pub detail: Option<String>,
    pub progress: Option<Progress>,
    pub facts: Vec<Fact>,
    pub lines: Vec<Line>,
    pub actions: Vec<Action>,
    /// The card asks again soon while this is set.
    pub busy: bool,
}

fn card(tone: Tone, headline: &str, detail: Option<String>) -> CardView {
    CardView {
        tone,
        headline: headline.to_owned(),
        detail,
        progress: None,
        facts: Vec::new(),
        lines: Vec::new(),
        actions: Vec::new(),
        busy: false,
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

/// The card for this moment.
pub fn view(input: &CardInput<'_>) -> CardView {
    let facts = input.facts;
    if !input.enabled {
        return card(
            Tone::Off,
            "Off",
            Some("When this is on, Octo keeps its own index of your music folder. Navidrome keeps serving your music either way.".to_owned()),
        );
    }
    if let Some(error) = &facts.open_error {
        return card(
            Tone::Bad,
            "The library database could not be opened",
            Some(error.clone()),
        );
    }
    let mut view = match input.store {
        None | Some(StoreLife::Opening) => {
            let mut view = card(Tone::Pending, "Opening the library database", None);
            view.busy = true;
            return view;
        }
        Some(StoreLife::Held { holder }) => {
            return card(
                Tone::Warn,
                "Another Octo is using this library",
                Some(format!(
                    "{holder} holds {}. This server tries again every few seconds and starts once it is free.",
                    input.db_file
                )),
            );
        }
        Some(StoreLife::TakenOver { by }) => {
            return card(
                Tone::Bad,
                "Another Octo took over this library",
                Some(format!(
                    "{by} took {} over. This server stopped writing to it and tries again every few seconds.",
                    input.db_file
                )),
            );
        }
        Some(StoreLife::Corrupt { detail }) => {
            let mut view = card(Tone::Bad, "The library database is damaged", Some(detail.clone()));
            view.actions.push(Action {
                confirm: Some(Confirm {
                    title: "Rebuild the library database?".to_owned(),
                    body: "Octo moves the damaged file aside, keeping it, and indexes your music folder again. Navidrome's songs and your files are not touched.".to_owned(),
                    ok: "Rebuild".to_owned(),
                }),
                ..action("rebuild", "Rebuild", ActionKind::Danger)
            });
            return view;
        }
        Some(StoreLife::TooNew { .. }) => {
            return card(
                Tone::Bad,
                "The library database is from a newer Octo",
                Some("Update Octo to use it, or turn Octo's own library off.".to_owned()),
            );
        }
        Some(StoreLife::Failed { error }) => {
            return card(
                Tone::Bad,
                "The library database could not be opened",
                Some(format!("{error}. Octo tries again every few seconds.")),
            );
        }
        Some(StoreLife::Closed) => {
            let mut view = card(Tone::Pending, "Closing the library database", None);
            view.busy = true;
            return view;
        }
        Some(StoreLife::Open | StoreLife::WriteFailed { .. }) => running(input),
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
    view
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
                    "Octo is finding where your music folder sits in Navidrome's library.".to_owned()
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
        return card(
            Tone::Warn,
            "The music folder stopped answering",
            Some(format!(
                "Its {} calls ran past their time. Octo changes nothing in the library meanwhile and tries the folder again every {} s.",
                kind.name(),
                input.retry_seconds
            )),
        );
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
            first
                .then(|| "Every song is read once. Navidrome keeps serving your music meanwhile.".to_owned()),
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
                "{} look gone. Octo waits for the next full check before it marks them missing.",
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
