//! The reference issue draft: what "Report on GitHub" opens and puts on the clipboard.
//!
//! The URL carries the title, one line with the app version and signature, and the paste
//! instruction, so its size is bounded by the title alone. Everything else (a facts table, the
//! message, the top of the stack, the log) is the clipboard text. The Kotlin and Swift apps
//! copy this module's rules and read the same `cases.json` and `headings.json`.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::string_slice
)]

use serde::{Deserialize, Serialize};

use super::model::{
    Group, HeadingTable, Role, TITLE_UNITS, cut_at_word, cut_units, date_of, normalize_breaks, repo_for,
    tail_units, units,
};

/// What the draft is made from. Apps build it from one local report (count 1); the dashboard from
/// a group, its newest report and its newest kept text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DraftInput {
    pub platform: String,
    pub os: Option<String>,
    pub kind: String,
    pub title: String,
    pub message: Option<String>,
    pub top: Vec<String>,
    pub count: u64,
    pub first_seen: String,
    pub last_seen: String,
    pub versions: Vec<String>,
    pub app_version: String,
    pub build: String,
    pub system: String,
    pub signature: String,
    pub log: Option<String>,
}

/// The draft: `url` opens a new issue, `url_no_copy` is the same when the copy failed, and
/// `clipboard` is what the person pastes. `url_prefix` is everything in `url` up to and including
/// `body=`, and `encoded_body` the rest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Draft {
    pub repo: String,
    pub title: String,
    pub body: String,
    pub url: String,
    pub url_no_copy: String,
    pub url_prefix: String,
    pub encoded_body: String,
    pub clipboard: String,
}

const BODY_COPIED: &str = "Octo copied them to your clipboard. Paste them below.";
const BODY_COPIED_LOG: &str =
    " The whole log is also a .txt file on this crash's page in Octo, if you want to attach it.";
const BODY_NOT_COPIED: &str = "Copy them from this crash's page in Octo and paste them below.";
const BODY_NOT_COPIED_LOG: &str = " The whole log is also a .txt file there, if you want to attach it.";

/// The words for an app in titles and in the facts table.
pub fn app_words(platform: &str, os: Option<&str>) -> String {
    match platform {
        "android" => "Android".to_string(),
        "iphone" => "iPhone".to_string(),
        "server" => "Server".to_string(),
        "desktop" => match os {
            Some("windows") => "Desktop (Windows)".to_string(),
            Some("linux") => "Desktop (Linux)".to_string(),
            Some("mac") => "Desktop (Mac)".to_string(),
            _ => "Desktop".to_string(),
        },
        other => other.to_string(),
    }
}

/// RFC 3986 percent-encoding over UTF-8: `A-Z a-z 0-9 - . _ ~` stay, every other byte is `%XX`.
pub fn encode_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// The line a new issue starts with when an earlier issue for the crash was closed.
pub fn looks_like_line(number: &str) -> String {
    format!("This looks like #{number} again.\n\n")
}

/// The new-issue address with the looks-like line in front of the body.
pub fn looks_like_url(draft: &Draft, number: &str, copy_failed: bool) -> String {
    let base = if copy_failed {
        &draft.url_no_copy
    } else {
        &draft.url
    };
    let tail = base.get(draft.url_prefix.len()..).unwrap_or_default();
    format!(
        "{}{}{}",
        draft.url_prefix,
        encode_component(&looks_like_line(number)),
        tail
    )
}

/// The draft input of a stored group: its counts and dates, its newest report's version, build
/// and device, and the newest kept text as the log.
pub fn draft_input_for_group(group: &Group, log: Option<String>) -> DraftInput {
    let newest = group.reports.first();
    DraftInput {
        platform: group.platform.clone(),
        os: group.os.clone(),
        kind: group.kind.clone(),
        title: group.title.clone(),
        message: group.message.clone(),
        top: group.top.clone(),
        count: group.count,
        first_seen: date_of(group.first_seen),
        last_seen: date_of(group.last_seen),
        versions: group.versions.clone(),
        app_version: newest.map(|row| row.app_version.clone()).unwrap_or_default(),
        build: newest.map(|row| row.build.clone()).unwrap_or_default(),
        system: newest.map(|row| row.system.clone()).unwrap_or_default(),
        signature: group.signature.clone(),
        log,
    }
}

/// Backticks removed, `|` escaped, line breaks as spaces; `unknown` when nothing is left.
fn cell(value: &str) -> String {
    let cleaned = value
        .replace('`', "")
        .replace("\r\n", " ")
        .replace(['\r', '\n'], " ")
        .replace('|', "\\|");
    if cleaned.trim().is_empty() {
        "unknown".to_string()
    } else {
        cleaned
    }
}

/// Backticks removed and line breaks as spaces, for text inside a code span.
fn inline(value: &str) -> String {
    value
        .replace('`', "")
        .replace("\r\n", " ")
        .replace(['\r', '\n'], " ")
}

/// Backticks, one more than the longest run inside `content`, at least three.
fn fence_for(content: &str) -> String {
    let mut longest = 0usize;
    let mut run = 0usize;
    for ch in content.chars() {
        if ch == '`' {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    "`".repeat((longest + 1).max(3))
}

fn seen_text(count: u64, first: &str, last: &str) -> String {
    let first = cell(first);
    let last = cell(last);
    if count <= 1 {
        format!("once, {last}")
    } else if first == last {
        format!("{count} times, {first}")
    } else {
        format!("{count} times, {first} to {last}")
    }
}

fn text_block(title: &str, content: &str, fence: &str) -> String {
    format!("**{title}**\n\n{fence}text\n{content}\n{fence}")
}

fn details_block(fence: &str, content: &str) -> String {
    format!("<details><summary>Full log</summary>\n\n{fence}text\n{content}\n{fence}\n\n</details>")
}

fn issue_body(app: &str, version: &str, signature: &str, words: &str) -> String {
    format!(
        "**What happened:** (a line about what you were doing helps)\n\n`{app} {}` signature `{}`\n\n**Crash details:** {words}\n",
        inline(version),
        inline(signature)
    )
}

/// Builds the draft. The clipboard is at most 58,000 units whenever the message (1,000 units),
/// the top lines (24 of 300) and the facts are within their own limits; the log is cut to fit.
pub fn build_draft(input: &DraftInput) -> Draft {
    let app = app_words(&input.platform, input.os.as_deref());
    let repo = repo_for(&input.platform);
    let title = cut_at_word(&input.title, TITLE_UNITS);
    let has_log = input.log.is_some();

    let copied = if has_log {
        format!("{BODY_COPIED}{BODY_COPIED_LOG}")
    } else {
        BODY_COPIED.to_string()
    };
    let not_copied = if has_log {
        format!("{BODY_NOT_COPIED}{BODY_NOT_COPIED_LOG}")
    } else {
        BODY_NOT_COPIED.to_string()
    };
    let body = issue_body(&app, &input.app_version, &input.signature, &copied);
    let body_no_copy = issue_body(&app, &input.app_version, &input.signature, &not_copied);
    let url_prefix = format!(
        "https://github.com/{repo}/issues/new?title={}&body=",
        encode_component(&title)
    );
    let encoded_body = encode_component(&body);
    let url = format!("{url_prefix}{encoded_body}");
    let url_no_copy = format!("{url_prefix}{}", encode_component(&body_no_copy));

    let build_part = if input.build.is_empty() {
        String::new()
    } else {
        format!(" ({})", cell(&input.build))
    };
    let versions = if input.versions.is_empty() {
        "unknown".to_string()
    } else {
        input
            .versions
            .iter()
            .take(3)
            .map(|version| cell(version))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let table = format!(
        "| | |\n|---|---|\n| App | `{app} {}{build_part}` |\n| Device | `{}` |\n| Kind | `{}` |\n| Seen | {} |\n| Versions | `{versions}` |\n| Signature | `{}` |",
        cell(&input.app_version),
        cell(&input.system),
        cell(&input.kind),
        seen_text(input.count, &input.first_seen, &input.last_seen),
        cell(&input.signature),
    );

    let mut blocks = vec![table];
    if let Some(message) = &input.message {
        let message = normalize_breaks(message);
        blocks.push(text_block("Message", &message, &fence_for(&message)));
    }
    if !input.top.is_empty() {
        let top = input
            .top
            .iter()
            .map(|line| normalize_breaks(line))
            .collect::<Vec<_>>()
            .join("\n");
        blocks.push(text_block("Top of the stack", &top, &fence_for(&top)));
    }
    if let Some(log) = &input.log {
        let full = normalize_breaks(log);
        let fence = fence_for(&full);
        let mut sized = blocks.clone();
        sized.push(details_block(&fence, ""));
        let fixed = units(&format!("\n{}", sized.join("\n\n")));
        let table_of_headings = HeadingTable::embedded();
        let budget = i64::try_from(table_of_headings.total().saturating_sub(fixed)).unwrap_or(0);
        let content = cut_log(&full, budget, table_of_headings);
        blocks.push(details_block(&fence, &content));
    }
    let clipboard = format!("\n{}", blocks.join("\n\n"));

    Draft {
        repo: repo.to_string(),
        title,
        body,
        url,
        url_no_copy,
        url_prefix,
        encoded_body,
        clipboard,
    }
}

// ---------------------------------------------------------------------------------------------
// The log cut
// ---------------------------------------------------------------------------------------------

struct Section<'a> {
    heading: Option<&'a str>,
    role: Role,
    body: Vec<&'a str>,
}

/// A line's cost against a budget: its units and the line break after it.
fn cost(line: &str) -> i64 {
    i64::try_from(units(line)).unwrap_or(i64::MAX).saturating_add(1)
}

fn split_sections<'a>(lines: &[&'a str], table: &HeadingTable) -> Vec<Section<'a>> {
    let mut sections: Vec<Section<'a>> = Vec::new();
    let mut current = Section {
        heading: None,
        role: Role::Head,
        body: Vec::new(),
    };
    for &line in lines {
        if let Some(role) = table.role_of(line) {
            if current.heading.is_some() || !current.body.is_empty() {
                sections.push(current);
            }
            current = Section {
                heading: Some(line),
                role,
                body: Vec::new(),
            };
        } else {
            current.body.push(line);
        }
    }
    sections.push(current);
    sections
}

/// The lines of a section kept from the start within `remaining`: all of them, or whole lines
/// then a start of the next line then the cut line. A section that cannot hold its heading and
/// the cut line is dropped.
fn take_start(lines: &[&str], remaining: i64, heading_first: bool, cut_line: &str) -> (Vec<String>, i64) {
    let total: i64 = lines.iter().map(|line| cost(line)).sum();
    if total <= remaining {
        return (lines.iter().map(|line| (*line).to_string()).collect(), total);
    }
    let cut_cost = cost(cut_line);
    let room = remaining - cut_cost;
    if room < 0 {
        return (Vec::new(), 0);
    }
    if heading_first && lines.first().is_some_and(|first| cost(first) > room) {
        return (Vec::new(), 0);
    }
    let mut out: Vec<String> = Vec::new();
    let mut used = 0i64;
    for line in lines {
        let line_cost = cost(line);
        if used + line_cost <= room {
            out.push((*line).to_string());
            used += line_cost;
        } else {
            let left = room - used;
            if left >= 2 {
                let part = cut_units(line, usize::try_from(left - 1).unwrap_or(0));
                if !part.is_empty() {
                    used += cost(&part);
                    out.push(part);
                }
            }
            break;
        }
    }
    out.push(cut_line.to_string());
    used += cut_cost;
    (out, used)
}

/// A log section within `remaining`: the heading, then the newest lines (the cut line right
/// after the heading when older lines went; the oldest line kept keeps its tail when it is cut).
fn take_newest(heading: &str, body: &[&str], remaining: i64, cut_line: &str) -> (Vec<String>, i64) {
    let heading_cost = cost(heading);
    if heading_cost > remaining {
        return (Vec::new(), 0);
    }
    let rest = remaining - heading_cost;
    let total_body: i64 = body.iter().map(|line| cost(line)).sum();
    if total_body <= rest {
        let mut out = vec![heading.to_string()];
        out.extend(body.iter().map(|line| (*line).to_string()));
        return (out, heading_cost + total_body);
    }
    let cut_cost = cost(cut_line);
    let room = rest - cut_cost;
    if room < 0 {
        return (vec![heading.to_string()], heading_cost);
    }
    let mut kept: Vec<String> = Vec::new();
    let mut used = 0i64;
    for line in body.iter().rev() {
        let line_cost = cost(line);
        if used + line_cost <= room {
            kept.push((*line).to_string());
            used += line_cost;
        } else {
            let left = room - used;
            if left >= 2 {
                let part = tail_units(line, usize::try_from(left - 1).unwrap_or(0));
                if !part.is_empty() {
                    used += cost(&part);
                    kept.push(part);
                }
            }
            break;
        }
    }
    kept.reverse();
    let mut out = vec![heading.to_string(), cut_line.to_string()];
    out.extend(kept);
    (out, heading_cost + cut_cost + used)
}

/// Cuts a details text to `budget` units by section roles: `head`, `crash` and `history` keep
/// whole lines from their start within their role budgets (shared by the role's sections in
/// document order), `log` keeps the newest lines within what is left, and the sections come out
/// in document order. Every line counts its units and one line break, so the result is at most
/// `budget` units. A text with no heading at all is one `head` section given the whole budget.
/// `text` must have its line breaks normalized to LF.
pub fn cut_log(text: &str, budget: i64, table: &HeadingTable) -> String {
    let trimmed = text.trim_end_matches('\n');
    let lines: Vec<&str> = trimmed.split('\n').collect();
    let sections = split_sections(&lines, table);
    let any_heading = sections.iter().any(|section| section.heading.is_some());
    let mut emitted: Vec<Vec<String>> = vec![Vec::new(); sections.len()];
    let mut global = budget;
    for role in [Role::Head, Role::Crash, Role::History] {
        let role_budget = table
            .budget(role)
            .and_then(|b| i64::try_from(b).ok())
            .unwrap_or(0);
        let mut remaining = if any_heading {
            role_budget.min(global)
        } else {
            global
        };
        for (slot, section) in emitted.iter_mut().zip(&sections) {
            if section.role != role {
                continue;
            }
            let mut section_lines: Vec<&str> = Vec::new();
            if let Some(heading) = section.heading {
                section_lines.push(heading);
            }
            section_lines.extend(section.body.iter().copied());
            let (out, used) = take_start(
                &section_lines,
                remaining,
                section.heading.is_some(),
                table.cut_rest(),
            );
            *slot = out;
            remaining -= used;
            global -= used;
        }
    }
    let mut remaining = global;
    for (slot, section) in emitted.iter_mut().zip(&sections) {
        if section.role != Role::Log {
            continue;
        }
        let Some(heading) = section.heading else {
            continue;
        };
        let (out, used) = take_newest(heading, &section.body, remaining, table.cut_older());
        *slot = out;
        remaining -= used;
    }
    emitted.concat().join("\n")
}
