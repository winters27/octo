//! The crash report store's data: the index and its rows, the limits, what an upload is checked
//! and cleaned for, issue links, the text cutting every limit uses, and the heading table the
//! issue draft cuts logs by.
//!
//! All limits count UTF-16 code units for text and UTF-8 bytes for storage, and a cut never
//! splits a character. Times in the index are milliseconds since the epoch, by the server's
//! clock.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::string_slice
)]

use std::collections::BTreeMap;
use std::sync::OnceLock;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const INDEX_VERSION: u32 = 1;
pub const DAY_MS: i64 = 86_400_000;

pub const TITLE_UNITS: usize = 120;
pub const PROBLEM_UNITS: usize = 200;
pub const MESSAGE_UNITS: usize = 1_000;
pub const SYSTEM_UNITS: usize = 120;
pub const TOP_LINES: usize = 24;
pub const TOP_LINE_UNITS: usize = 300;
pub const DETAILS_BYTES: usize = 400_000;
pub const USER_UNITS: usize = 64;
pub const VERSION_CHARS: usize = 40;
pub const BUILD_CHARS: usize = 20;
pub const VERSIONS_KEPT: usize = 10;
pub const SYSTEMS_KEPT: usize = 10;
pub const PEOPLE_KEPT: usize = 20;

/// The upload route's body limit.
pub const UPLOAD_BODY_BYTES: usize = 512 * 1024;

pub const APP_REPO: &str = "winters27/octo-player";
pub const SERVER_REPO: &str = "winters27/octo";

const OWNER: &str = "winters27";
const OS_NAMES: [&str; 3] = ["windows", "linux", "mac"];

/// Every limit the store applies. Tests build smaller ones from [`Limits::standard`].
#[derive(Debug, Clone)]
pub struct Limits {
    pub max_groups: usize,
    pub texts_per_group: usize,
    pub max_text_bytes: u64,
    pub max_age_ms: i64,
    pub seen_ids: usize,
    pub person_window_ms: i64,
    pub person_per_window: usize,
}

impl Limits {
    pub fn standard() -> Limits {
        Limits {
            max_groups: 100,
            texts_per_group: 5,
            max_text_bytes: 64 * 1024 * 1024,
            max_age_ms: 90 * DAY_MS,
            seen_ids: 2_000,
            person_window_ms: DAY_MS,
            person_per_window: 60,
        }
    }
}

/// The limits as the list answer shows them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LimitsView {
    pub max_groups: usize,
    pub texts_per_group: usize,
    pub max_text_bytes: u64,
    pub max_age_days: i64,
}

impl LimitsView {
    pub fn of(limits: &Limits) -> LimitsView {
        LimitsView {
            max_groups: limits.max_groups,
            texts_per_group: limits.texts_per_group,
            max_text_bytes: limits.max_text_bytes,
            max_age_days: limits.max_age_ms / DAY_MS,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Text cutting
// ---------------------------------------------------------------------------------------------

/// The length in UTF-16 code units.
pub fn units(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

/// The longest start of `text` of at most `limit` units, never splitting a character.
pub fn cut_units(text: &str, limit: usize) -> String {
    let mut used = 0usize;
    let mut kept = String::new();
    for ch in text.chars() {
        let width = ch.len_utf16();
        if used + width > limit {
            break;
        }
        used += width;
        kept.push(ch);
    }
    kept
}

/// The longest end of `text` of at most `limit` units, never splitting a character.
pub fn tail_units(text: &str, limit: usize) -> String {
    let mut used = 0usize;
    let mut kept: Vec<char> = Vec::new();
    for ch in text.chars().rev() {
        let width = ch.len_utf16();
        if used + width > limit {
            break;
        }
        used += width;
        kept.push(ch);
    }
    kept.iter().rev().collect()
}

/// `text` as it is when it fits; otherwise cut at the last U+0020 whose start is within the
/// limit (trailing spaces dropped), and with none at the limit.
pub fn cut_at_word(text: &str, limit: usize) -> String {
    if units(text) <= limit {
        return text.to_string();
    }
    let mut used = 0usize;
    let mut last_space: Option<usize> = None;
    for (index, ch) in text.char_indices() {
        if used > limit {
            break;
        }
        if ch == ' ' {
            last_space = Some(index);
        }
        used += ch.len_utf16();
    }
    if let Some(index) = last_space
        && index > 0
        && let Some(head) = text.get(..index)
    {
        let head = head.trim_end_matches(' ');
        if !head.is_empty() {
            return head.to_string();
        }
    }
    cut_units(text, limit)
}

/// The longest start of `text` of at most `limit` UTF-8 bytes, never splitting a character.
pub fn cut_bytes(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_string();
    }
    let mut end = 0usize;
    for (index, ch) in text.char_indices() {
        if index + ch.len_utf8() > limit {
            break;
        }
        end = index + ch.len_utf8();
    }
    text.get(..end).unwrap_or_default().to_string()
}

/// Line breaks, tabs and other control characters as spaces, then trimmed.
pub fn single_line(text: &str) -> String {
    let spaced: String = text
        .chars()
        .map(|c| {
            if c.is_control() || c == '\u{2028}' || c == '\u{2029}' {
                ' '
            } else {
                c
            }
        })
        .collect();
    spaced.trim().to_string()
}

/// CRLF and lone CR as LF.
pub fn normalize_breaks(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// A report id in the one form the store keeps: a UUID, lowercase and hyphenated. The braced,
/// simple, URN and upper-case forms are read; anything else is None.
pub fn normalize_id(text: &str) -> Option<String> {
    Uuid::parse_str(text.trim())
        .ok()
        .map(|id| id.hyphenated().to_string())
}

/// An id that is safe as a file name: lowercase hex digits and hyphens only.
pub fn is_file_safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b) || b == b'-')
}

/// `yyyy-MM-dd` (UTC) of a time in milliseconds; empty when it is out of range.
pub fn date_of(ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .map(|at| at.format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

/// The download name of a report's text: `octo-crash-<sig>-<yyyy-MM-dd>.txt`.
pub fn download_file_name(signature: &str, received_at: i64) -> String {
    format!("octo-crash-{signature}-{}.txt", date_of(received_at))
}

/// The repository a platform's crashes are reported to.
pub fn repo_for(platform: &str) -> &'static str {
    if platform == "server" {
        SERVER_REPO
    } else {
        APP_REPO
    }
}

// ---------------------------------------------------------------------------------------------
// The heading table
// ---------------------------------------------------------------------------------------------

/// How the log cut treats a section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Head,
    Crash,
    History,
    Log,
}

impl Role {
    fn parse(name: &str) -> Option<Role> {
        match name {
            "head" => Some(Role::Head),
            "crash" => Some(Role::Crash),
            "history" => Some(Role::History),
            "log" => Some(Role::Log),
            _ => None,
        }
    }
}

/// The headings the server's own details text writes. Details builders write a heading only
/// through [`DetailsHeading::line`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetailsHeading {
    Server,
    Panic,
    ServerLog,
}

impl DetailsHeading {
    pub const ALL: [DetailsHeading; 3] = [
        DetailsHeading::Server,
        DetailsHeading::Panic,
        DetailsHeading::ServerLog,
    ];

    /// The heading line exactly as it is written in a details text.
    pub fn line(self) -> &'static str {
        match self {
            DetailsHeading::Server => "Server:",
            DetailsHeading::Panic => "Panic:",
            DetailsHeading::ServerLog => "Log (newest last):",
        }
    }
}

/// The lines of a details text that look like headings: line 1 and any line after a blank line,
/// when it ends with `:`. The coverage test of every details builder runs this on real output
/// and checks each is in the table.
pub fn heading_shaped_lines(text: &str) -> Vec<&str> {
    let mut found = Vec::new();
    let mut after_blank = true;
    for line in text.split('\n') {
        if after_blank && line.ends_with(':') {
            found.push(line);
        }
        after_blank = line.trim().is_empty();
    }
    found
}

const HEADINGS_JSON: &str = include_str!("headings.json");

#[derive(Deserialize)]
struct TableFile {
    version: u32,
    total: usize,
    budgets: TableBudgets,
    cut: TableCuts,
    headings: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct TableBudgets {
    head: usize,
    crash: usize,
    history: usize,
}

#[derive(Deserialize)]
struct TableCuts {
    rest: String,
    older: String,
}

/// `headings.json`: the heading of every details text any app writes, the role of each, the
/// role budgets and the two cut lines. The apps read the same file.
#[derive(Debug, Clone)]
pub struct HeadingTable {
    total: usize,
    head: usize,
    crash: usize,
    history: usize,
    cut_rest: String,
    cut_older: String,
    roles: BTreeMap<String, Role>,
}

impl HeadingTable {
    /// Reads the table's JSON; None when it is not the version-1 shape or names an unknown role.
    pub fn parse(text: &str) -> Option<HeadingTable> {
        let file: TableFile = serde_json::from_str(text).ok()?;
        if file.version != 1 {
            return None;
        }
        let mut roles = BTreeMap::new();
        for (heading, role) in file.headings {
            roles.insert(heading, Role::parse(&role)?);
        }
        Some(HeadingTable {
            total: file.total,
            head: file.budgets.head,
            crash: file.budgets.crash,
            history: file.budgets.history,
            cut_rest: file.cut.rest,
            cut_older: file.cut.older,
            roles,
        })
    }

    /// The table compiled into the server. A table that does not parse gives no headings, so a
    /// log is cut as one section; a test fails first.
    pub fn embedded() -> &'static HeadingTable {
        static TABLE: OnceLock<HeadingTable> = OnceLock::new();
        TABLE.get_or_init(|| {
            HeadingTable::parse(HEADINGS_JSON).unwrap_or(HeadingTable {
                total: 58_000,
                head: 2_000,
                crash: 30_000,
                history: 6_000,
                cut_rest: "(cut, the .txt file has the rest)".to_string(),
                cut_older: "(older lines cut, the .txt file has them)".to_string(),
                roles: BTreeMap::new(),
            })
        })
    }

    /// The most units a whole clipboard may have.
    pub fn total(&self) -> usize {
        self.total
    }

    /// The role of a line that is exactly a heading, else None.
    pub fn role_of(&self, line: &str) -> Option<Role> {
        self.roles.get(line).copied()
    }

    /// Every heading and its role.
    pub fn headings(&self) -> impl Iterator<Item = (&str, Role)> + '_ {
        self.roles.iter().map(|(heading, role)| (heading.as_str(), *role))
    }

    /// The units a role may use over all its sections; the log role has none (it gets the rest).
    pub fn budget(&self, role: Role) -> Option<usize> {
        match role {
            Role::Head => Some(self.head),
            Role::Crash => Some(self.crash),
            Role::History => Some(self.history),
            Role::Log => None,
        }
    }

    /// The line that ends a section kept from its start.
    pub fn cut_rest(&self) -> &str {
        &self.cut_rest
    }

    /// The line after a log heading when older lines were cut.
    pub fn cut_older(&self) -> &str {
        &self.cut_older
    }
}

// ---------------------------------------------------------------------------------------------
// The index
// ---------------------------------------------------------------------------------------------

/// A pasted or found GitHub issue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueLink {
    pub repo: String,
    pub number: u64,
    pub url: String,
    pub linked_at: i64,
}

impl IssueLink {
    pub fn new(repo: &str, number: u64, linked_at: i64) -> IssueLink {
        IssueLink {
            repo: repo.to_string(),
            number,
            url: format!("https://github.com/{repo}/issues/{number}"),
            linked_at,
        }
    }
}

/// One stored report of a group. `text` is false when its text file is gone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportRow {
    pub id: String,
    pub received_at: i64,
    pub happened_at: String,
    pub app_version: String,
    pub build: String,
    pub system: String,
    pub user: String,
    pub bytes: u64,
    pub text: bool,
}

/// Every report with one signature.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Group {
    pub signature: String,
    pub platform: String,
    pub os: Option<String>,
    pub kind: String,
    pub title: String,
    pub problem: String,
    pub place: String,
    pub message: Option<String>,
    #[serde(default)]
    pub top: Vec<String>,
    pub first_seen: i64,
    pub last_seen: i64,
    pub count: u64,
    #[serde(default)]
    pub versions: Vec<String>,
    #[serde(default)]
    pub systems: Vec<String>,
    #[serde(default)]
    pub people: Vec<String>,
    #[serde(default)]
    pub reports: Vec<ReportRow>,
    pub issue: Option<IssueLink>,
    #[serde(rename = "openedOnGitHubAt")]
    pub opened_on_github_at: Option<i64>,
}

/// The whole store's state, saved as `index.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Index {
    pub version: u32,
    #[serde(default)]
    pub viewed_at: i64,
    #[serde(default)]
    pub seen_ids: Vec<String>,
    #[serde(default)]
    pub per_user: BTreeMap<String, Vec<i64>>,
    #[serde(default)]
    pub groups: Vec<Group>,
}

/// A group as the list shows it.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ListGroup {
    #[serde(flatten)]
    pub group: Group,
    pub new: bool,
}

/// The answer to the list read.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ListView {
    pub groups: Vec<ListGroup>,
    pub new: usize,
    pub limits: LimitsView,
    pub server_time: i64,
}

/// The part of the status answer the store owns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusView {
    pub new: usize,
}

/// A group that left the index (removed, over a limit, or aged out).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemovedGroup {
    pub signature: String,
    pub platform: String,
}

/// What an upload does to the store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Duplicate { count: u64 },
    Limited { retry_after: u64 },
    CountOnly,
    Store,
}

/// The answer to an upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UploadOutcome {
    Stored { count: u64 },
    Counted { count: u64 },
    Duplicate { count: u64 },
    Limited { retry_after: u64 },
}

impl UploadOutcome {
    /// The HTTP status: 429 for [`UploadOutcome::Limited`], else 200.
    pub fn status(&self) -> u16 {
        match self {
            UploadOutcome::Limited { .. } => 429,
            _ => 200,
        }
    }

    /// The JSON body: `{"stored", "duplicate", "count"}`, or `{"retryAfter"}` when limited.
    pub fn body(&self) -> String {
        match self {
            UploadOutcome::Stored { count } => {
                format!("{{\"stored\":true,\"duplicate\":false,\"count\":{count}}}")
            }
            UploadOutcome::Counted { count } => {
                format!("{{\"stored\":false,\"duplicate\":false,\"count\":{count}}}")
            }
            UploadOutcome::Duplicate { count } => {
                format!("{{\"stored\":false,\"duplicate\":true,\"count\":{count}}}")
            }
            UploadOutcome::Limited { retry_after } => format!("{{\"retryAfter\":{retry_after}}}"),
        }
    }
}

fn push_front_unique(list: &mut Vec<String>, value: &str, keep: usize) {
    if value.is_empty() {
        return;
    }
    list.retain(|existing| existing != value);
    list.insert(0, value.to_string());
    list.truncate(keep);
}

/// The key a person's uploads are counted under.
pub fn user_key(user: &str) -> String {
    user.trim().to_lowercase()
}

impl Index {
    pub fn empty() -> Index {
        Index {
            version: INDEX_VERSION,
            viewed_at: 0,
            seen_ids: Vec::new(),
            per_user: BTreeMap::new(),
            groups: Vec::new(),
        }
    }

    pub fn group(&self, signature: &str) -> Option<&Group> {
        self.groups.iter().find(|group| group.signature == signature)
    }

    pub fn group_mut(&mut self, signature: &str) -> Option<&mut Group> {
        self.groups.iter_mut().find(|group| group.signature == signature)
    }

    /// The signature and platform of every group.
    pub fn signatures(&self) -> Vec<(String, String)> {
        self.groups
            .iter()
            .map(|group| (group.signature.clone(), group.platform.clone()))
            .collect()
    }

    /// Whether this id was stored or counted before: remembered, or a row of a group.
    pub fn knows_id(&self, id: &str) -> bool {
        self.seen_ids.iter().any(|seen| seen == id)
            || self
                .groups
                .iter()
                .any(|group| group.reports.iter().any(|row| row.id == id))
    }

    /// Groups whose last report arrived after the dashboard last saw the list.
    pub fn new_count(&self) -> usize {
        self.groups
            .iter()
            .filter(|group| group.last_seen > self.viewed_at)
            .count()
    }

    /// The bytes of every text still kept.
    pub fn text_bytes(&self) -> u64 {
        self.groups
            .iter()
            .flat_map(|group| group.reports.iter())
            .filter(|row| row.text)
            .map(|row| row.bytes)
            .sum()
    }

    pub fn any_aged(&self, now: i64, limits: &Limits) -> bool {
        let cutoff = now.saturating_sub(limits.max_age_ms);
        self.groups.iter().any(|group| group.last_seen < cutoff)
    }

    /// Drops groups not seen for the age limit, adding their text ids to `evicted`. Returns
    /// whether any group went.
    pub fn age_out(&mut self, now: i64, limits: &Limits, evicted: &mut Vec<String>) -> bool {
        let cutoff = now.saturating_sub(limits.max_age_ms);
        let before = self.groups.len();
        self.groups.retain(|group| {
            if group.last_seen < cutoff {
                evicted.extend(
                    group
                        .reports
                        .iter()
                        .filter(|row| row.text)
                        .map(|row| row.id.clone()),
                );
                false
            } else {
                true
            }
        });
        self.groups.len() != before
    }

    /// What storing `report` would do now. Pure: nothing changes.
    pub fn decide(&self, report: &NewReport, now: i64, limits: &Limits) -> Decision {
        let known_count = self.group(&report.signature).map(|group| group.count);
        if self.knows_id(&report.id) {
            return Decision::Duplicate {
                count: known_count.unwrap_or(0),
            };
        }
        let window_start = now.saturating_sub(limits.person_window_ms);
        let recent: Vec<i64> = self
            .per_user
            .get(&user_key(&report.user))
            .map(|times| times.iter().copied().filter(|at| *at > window_start).collect())
            .unwrap_or_default();
        if recent.len() >= limits.person_per_window {
            if known_count.is_some() {
                return Decision::CountOnly;
            }
            let oldest = recent.iter().copied().min().unwrap_or(now);
            let wait_ms = oldest
                .saturating_add(limits.person_window_ms)
                .saturating_sub(now)
                .max(1_000);
            let wait_ms = u64::try_from(wait_ms).unwrap_or(DAY_MS.unsigned_abs());
            return Decision::Limited {
                retry_after: wait_ms.div_ceil(1_000),
            };
        }
        Decision::Store
    }

    /// Counts a report of a known signature without keeping its text, and remembers its id.
    /// Returns the group's count.
    pub fn count_only(&mut self, report: &NewReport, now: i64, limits: &Limits) -> u64 {
        let mut count = 0;
        if let Some(group) = self.group_mut(&report.signature) {
            group.count = group.count.saturating_add(1);
            group.last_seen = now;
            count = group.count;
        }
        self.remember_id(&report.id, limits);
        count
    }

    /// Adds `report` (its text is kept by the caller as `texts/<id>.txt`): creates or updates its
    /// group, remembers the id and the person's time, and applies the group and byte limits.
    /// Text ids that must go are added to `evicted`. Returns the group's count.
    pub fn add_report(
        &mut self,
        report: &NewReport,
        now: i64,
        limits: &Limits,
        evicted: &mut Vec<String>,
    ) -> u64 {
        let row = ReportRow {
            id: report.id.clone(),
            received_at: now,
            happened_at: report.happened_at.clone(),
            app_version: report.app_version.clone(),
            build: report.build.clone(),
            system: report.system.clone(),
            user: report.user.clone(),
            bytes: report.details_bytes(),
            text: true,
        };
        let count;
        if let Some(group) = self.group_mut(&report.signature) {
            group.title = report.title.clone();
            group.problem = report.problem.clone();
            group.place = report.place.clone();
            group.message = report.message.clone();
            group.top = report.top.clone();
            group.count = group.count.saturating_add(1);
            group.last_seen = now;
            push_front_unique(&mut group.versions, &report.app_version, VERSIONS_KEPT);
            push_front_unique(&mut group.systems, &report.system, SYSTEMS_KEPT);
            push_front_unique(&mut group.people, &report.user, PEOPLE_KEPT);
            group.reports.insert(0, row);
            while group.reports.len() > limits.texts_per_group {
                match group.reports.pop() {
                    Some(old) => {
                        if old.text {
                            evicted.push(old.id);
                        }
                    }
                    None => break,
                }
            }
            count = group.count;
        } else {
            let mut group = Group {
                signature: report.signature.clone(),
                platform: report.platform.clone(),
                os: report.os.clone(),
                kind: report.kind.clone(),
                title: report.title.clone(),
                problem: report.problem.clone(),
                place: report.place.clone(),
                message: report.message.clone(),
                top: report.top.clone(),
                first_seen: now,
                last_seen: now,
                count: 1,
                versions: Vec::new(),
                systems: Vec::new(),
                people: Vec::new(),
                reports: vec![row],
                issue: None,
                opened_on_github_at: None,
            };
            push_front_unique(&mut group.versions, &report.app_version, VERSIONS_KEPT);
            push_front_unique(&mut group.systems, &report.system, SYSTEMS_KEPT);
            push_front_unique(&mut group.people, &report.user, PEOPLE_KEPT);
            self.groups.push(group);
            count = 1;
        }
        self.remember_id(&report.id, limits);
        self.remember_user(&report.user, now, limits);
        self.enforce_limits(limits, &report.signature, evicted);
        count
    }

    fn remember_id(&mut self, id: &str, limits: &Limits) {
        self.seen_ids.push(id.to_string());
        while self.seen_ids.len() > limits.seen_ids {
            self.seen_ids.remove(0);
        }
    }

    fn remember_user(&mut self, user: &str, now: i64, limits: &Limits) {
        let key = user_key(user);
        if key.is_empty() {
            return;
        }
        let window_start = now.saturating_sub(limits.person_window_ms);
        let times = self.per_user.entry(key).or_default();
        times.retain(|at| *at > window_start);
        times.push(now);
        while times.len() > limits.person_per_window {
            times.remove(0);
        }
    }

    /// Keeps at most `max_groups` groups (the oldest by last report go, never `keep`) and at most
    /// `max_text_bytes` of text (the oldest groups' texts go, never `keep`'s).
    fn enforce_limits(&mut self, limits: &Limits, keep: &str, evicted: &mut Vec<String>) {
        while self.groups.len() > limits.max_groups {
            let oldest = self
                .groups
                .iter()
                .enumerate()
                .filter(|(_, group)| group.signature != keep)
                .min_by_key(|(_, group)| group.last_seen)
                .map(|(position, _)| position);
            let Some(position) = oldest else { break };
            let gone = self.groups.remove(position);
            evicted.extend(gone.reports.into_iter().filter(|row| row.text).map(|row| row.id));
        }
        while self.text_bytes() > limits.max_text_bytes {
            let oldest = self
                .groups
                .iter_mut()
                .filter(|group| group.signature != keep && group.reports.iter().any(|row| row.text))
                .min_by_key(|group| group.last_seen);
            let Some(group) = oldest else { break };
            for row in group.reports.iter_mut().filter(|row| row.text) {
                row.text = false;
                evicted.push(row.id.clone());
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// An upload: checked, cleaned, scrubbed, cut
// ---------------------------------------------------------------------------------------------

/// What the upload route reads from the body. Every field is optional here so a missing one is
/// refused with words instead of a parse error.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UploadBody {
    pub schema: Option<serde_json::Value>,
    pub id: Option<String>,
    pub platform: Option<String>,
    pub os: Option<String>,
    pub app_version: Option<String>,
    pub build: Option<String>,
    pub system: Option<String>,
    pub kind: Option<String>,
    pub happened_at: Option<String>,
    pub signature: Option<String>,
    pub title: Option<String>,
    pub problem: Option<String>,
    pub place: Option<String>,
    pub message: Option<String>,
    pub top: Option<Vec<String>>,
    pub details: Option<String>,
}

/// An upload the server refuses (HTTP 400); the words go back to the app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal(pub String);

impl Refusal {
    fn new(words: &str) -> Refusal {
        Refusal(words.to_string())
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// A checked, cleaned, scrubbed and cut report, ready for [`crate::services::crash_reports::store::CrashStore::upload`].
/// The server's own panic reports are made in this shape too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewReport {
    pub id: String,
    pub platform: String,
    pub os: Option<String>,
    pub app_version: String,
    pub build: String,
    pub system: String,
    pub kind: String,
    pub happened_at: String,
    pub signature: String,
    pub title: String,
    pub problem: String,
    pub place: String,
    pub message: Option<String>,
    pub top: Vec<String>,
    pub details: String,
    pub user: String,
}

impl NewReport {
    /// The size of the details text in UTF-8 bytes.
    pub fn details_bytes(&self) -> u64 {
        u64::try_from(self.details.len()).unwrap_or(u64::MAX)
    }
}

/// The kinds an upload may carry per platform.
pub fn kinds_for(platform: &str) -> &'static [&'static str] {
    match platform {
        "android" => &["crash", "native", "freeze", "launch"],
        "desktop" => &["crash", "native", "freeze", "panic", "error"],
        "iphone" => &["crash", "freeze", "launch"],
        _ => &[],
    }
}

/// Reads an upload body.
pub fn parse_upload(bytes: &[u8]) -> Result<UploadBody, Refusal> {
    serde_json::from_slice(bytes).map_err(|_| Refusal::new("The report is not valid JSON."))
}

fn required(value: Option<String>, field: &str) -> Result<String, Refusal> {
    value.ok_or_else(|| Refusal(format!("{field} is missing.")))
}

/// Every character outside `[0-9A-Za-z.]` (and `+-` when allowed) as `_`, at most `max` of them.
pub fn clean_token(value: &str, allow_plus_minus: bool, max: usize) -> String {
    value
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || (allow_plus_minus && (c == '+' || c == '-')) {
                c
            } else {
                '_'
            }
        })
        .take(max)
        .collect()
}

/// Checks an upload and makes it a [`NewReport`]: structure (refused with words), then the
/// cleaning of version and build, then `scrub` over `message`, each `top` line, `system` and
/// `details`, then the cuts. The signature is never recomputed. Slow for a large `details`:
/// call it on the blocking pool, outside the store lock.
pub fn prepare_upload(
    body: UploadBody,
    user: &str,
    scrub: &dyn Fn(&str) -> String,
) -> Result<NewReport, Refusal> {
    let schema_ok = body
        .schema
        .as_ref()
        .and_then(serde_json::Value::as_i64)
        .is_some_and(|schema| schema == 1);
    if !schema_ok {
        return Err(Refusal::new("schema must be 1."));
    }
    let id_text = required(body.id, "id")?;
    let id = normalize_id(&id_text).ok_or_else(|| Refusal::new("id is not a UUID."))?;
    let platform = required(body.platform, "platform")?;
    if !matches!(platform.as_str(), "android" | "desktop" | "iphone") {
        return Err(Refusal::new("platform must be android, desktop or iphone."));
    }
    let kind = required(body.kind, "kind")?;
    if !kinds_for(&platform).contains(&kind.as_str()) {
        return Err(Refusal(format!("kind {kind} is not allowed for {platform}.")));
    }
    let os = match (platform == "desktop", body.os.as_deref()) {
        (true, Some(os)) if OS_NAMES.contains(&os) => Some(os.to_string()),
        (true, _) => return Err(Refusal::new("os must be windows, linux or mac for desktop.")),
        (false, None) => None,
        (false, Some(_)) => return Err(Refusal::new("os must be null unless the platform is desktop.")),
    };
    let signature = required(body.signature, "signature")?;
    if signature.len() != 16
        || !signature
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(Refusal::new("signature must be 16 lowercase hex characters."));
    }
    let happened = required(body.happened_at, "happenedAt")?;
    let happened_at = DateTime::parse_from_rfc3339(happened.trim())
        .map_err(|_| Refusal::new("happenedAt is not a date and time."))?
        .with_timezone(&Utc)
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    let app_version = clean_token(&required(body.app_version, "appVersion")?, true, VERSION_CHARS);
    let build = clean_token(&required(body.build, "build")?, false, BUILD_CHARS);
    let system = required(body.system, "system")?;
    let title = required(body.title, "title")?;
    let problem = required(body.problem, "problem")?;
    let place = required(body.place, "place")?;
    let top = body.top.ok_or_else(|| Refusal::new("top is missing."))?;
    let details = required(body.details, "details")?;

    let message = match body.message {
        Some(message) => {
            let scrubbed = scrub(&message);
            if scrubbed.trim().is_empty() {
                None
            } else {
                Some(cut_at_word(&scrubbed, MESSAGE_UNITS))
            }
        }
        None => None,
    };
    let top: Vec<String> = top
        .iter()
        .take(TOP_LINES)
        .map(|line| cut_units(&single_line(&scrub(line)), TOP_LINE_UNITS))
        .collect();

    Ok(NewReport {
        id,
        platform,
        os,
        app_version,
        build,
        system: cut_units(&single_line(&scrub(&system)), SYSTEM_UNITS),
        kind,
        happened_at,
        signature,
        title: cut_at_word(&single_line(&title), TITLE_UNITS),
        problem: cut_units(&single_line(&problem), PROBLEM_UNITS),
        place: cut_units(&single_line(&place), PROBLEM_UNITS),
        message,
        top,
        details: cut_bytes(&scrub(&details), DETAILS_BYTES),
        user: cut_units(user.trim(), USER_UNITS),
    })
}

// ---------------------------------------------------------------------------------------------
// Issue links
// ---------------------------------------------------------------------------------------------

fn issue_number(digits: &str) -> Option<u64> {
    if digits.is_empty() || digits.len() > 10 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let number: u64 = digits.parse().ok()?;
    (number > 0).then_some(number)
}

/// Reads what a person pastes as a crash group's issue: an issue URL on one of the two
/// repositories (fragment, query and trailing slashes ignored), or a bare `31` or `#31` that
/// means an issue of `group_repo`. The number has at most 10 digits. Returns the repository and
/// the number.
pub fn parse_issue_link(link: &str, group_repo: &str) -> Option<(String, u64)> {
    let trimmed = link.trim();
    let bare = trimmed.strip_prefix('#').unwrap_or(trimmed);
    if !bare.is_empty() && bare.bytes().all(|b| b.is_ascii_digit()) {
        return issue_number(bare).map(|number| (group_repo.to_string(), number));
    }
    let lower = trimmed.to_ascii_lowercase();
    let rest = lower.strip_prefix("https://github.com/")?;
    let path = rest.split(['#', '?']).next().unwrap_or_default();
    let path = path.trim_end_matches('/');
    let parts: Vec<&str> = path.split('/').collect();
    match parts.as_slice() {
        [owner, name, "issues", number] if *owner == OWNER && (*name == "octo" || *name == "octo-player") => {
            issue_number(number).map(|number| (format!("{OWNER}/{name}"), number))
        }
        _ => None,
    }
}
