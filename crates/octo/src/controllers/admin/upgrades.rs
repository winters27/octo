//! The Better quality page: the library's lossy songs and the upgrade queue, which acts as the
//! Navidrome admin signed in on the page with the dashboard's Library actions policy, so only a
//! download source and a Navidrome admin account can hold a replacement back.

use std::collections::HashMap;

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, post};
use octo_core::common::dotnet::{eq_ignore_case, ordinal_ignore_case_key, to_lower_invariant};
use octo_core::fingerprint::check_line::{CheckedMatch, checked_match};
use octo_core::models::download::acquisition_event::acquisition_event_kinds;
use octo_core::settings::{DownloadSource, LibraryAction};
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::info;

use super::json_body::{FromBody, Kind, Member, Shape};
use super::request_binding::{
    bind_body, browse_user, error, ok, query, required, sign_in, split, status, utc, utc_opt,
};
use crate::app::AppState;
use crate::controllers::admin::run_caller::AdminRun;
use crate::http::error::validation_problem;
use crate::http::routes::RouteSet;
use crate::services::common::acquisition_tracker::AcquisitionSnapshot;
use crate::services::common::shown_names::shown_one;
use crate::services::common::song_finder::UpgradeGate;
use crate::services::library::library_action_policy::{LibraryActionPolicy, RunCaller};
use crate::services::library::library_identity_sweep::CheckedSong;
use crate::services::library::quality_upgrade_worker::QualityUpgradeWorker;
use crate::services::library::upgrade_queue::{
    UpgradeAsk, UpgradeJob, UpgradeQueue, UpgradeResult, UpgradeStates,
};
use crate::services::library::upgrade_sources::UpgradeSources;
use crate::services::soulseek::ISoulseekLink;

pub fn routes() -> RouteSet {
    RouteSet::new()
        .route("/api/admin/lossy", get(get_lossy))
        .route("/api/admin/upgrades", get(get_upgrades).post(queue_upgrades))
        .route("/api/admin/upgrades/cancel", post(cancel_upgrades))
        .route("/api/admin/upgrades/clear", post(clear_upgrades))
}

/// Most songs one press of the page's button may queue.
pub const MAX_UPGRADES_PER_REQUEST: usize = 2000;

const NO_ADMIN_CREDENTIAL: &str = "Octo needs a Navidrome admin credential to read the whole library.";

/// The last part of a path already written with forward slashes.
fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// A file Octo fetched, as its fetched-songs entry remembers it.
struct Fetched {
    path: String,
    from_you_tube: bool,
    /// What AcoustID said of the file when the download checked it.
    checked: Option<CheckedMatch>,
}

/// How sure Octo is that a song is the recording its tags name: from the download's own AcoustID
/// check (with its score), else from the library tag check, else not checked.
fn match_json(checked: Option<CheckedMatch>, swept: Option<&CheckedSong>) -> Value {
    let word = |sure: bool| if sure { "sure" } else { "unsure" };
    if let Some(checked) = checked {
        return json!({ "state": word(checked.sure), "score": checked.score, "by": "download" });
    }
    match swept.filter(|song| !song.retry && song.checked_utc.is_some()) {
        Some(song) => json!({
            "state": word(song.sure && song.recording_id.is_some()),
            "score": null,
            "by": "tagCheck",
        }),
        None => json!({ "state": "unchecked", "score": null, "by": null }),
    }
}

/// The Better quality page's list: every song in the library that is not lossless, with whether
/// Octo got it from YouTube, how sure the AcoustID match is, when it was added, its genres, when
/// the weekly upgrade last tried it, and any job for it now. Session-gated, because it lists
/// paths.
async fn get_lossy(State(state): State<AppState>, request: Request) -> Response {
    let (parts, _) = request.into_parts();
    let browse = browse_user(&state, &parts);
    if !browse.signed_in() {
        return browse.finish(sign_in());
    }
    if !state.navidrome_identity.has_admin_identity() {
        return browse.finish(error(StatusCode::BAD_REQUEST, NO_ADMIN_CREDENTIAL));
    }

    // "1", "true" or "yes": a bool parameter refused "1" with a bare 400 before this ran.
    let fresh = query(&parts.uri, "refresh")
        .is_some_and(|r| matches!(to_lower_invariant(r.trim()).as_str(), "1" | "true" | "yes"));
    let rows = match state.quality_upgrade_worker.lossy_rows(fresh).await {
        Ok(rows) => rows,
        Err(words) => return browse.finish(error(StatusCode::BAD_GATEWAY, &words)),
    };

    // Octo's own record of what it fetched, newest first, matched by file name, then by path:
    // whether it came from YouTube, and what AcoustID said of it.
    let mut fetched: HashMap<String, Vec<Fetched>> = HashMap::new();
    for entry in state.download_history.get_recent(i32::MAX) {
        if entry.path.is_empty() {
            continue;
        }
        let from_you_tube = eq_ignore_case(&entry.source, "YouTube");
        let checked = entry
            .log
            .iter()
            .flatten()
            .rev()
            .filter(|line| line.kind == acquisition_event_kinds::CHECK)
            .find_map(|line| line.detail.as_deref().and_then(checked_match));
        if !from_you_tube && checked.is_none() {
            continue;
        }
        let path = entry.path.replace('\\', "/");
        fetched
            .entry(ordinal_ignore_case_key(file_name(&path)))
            .or_default()
            .push(Fetched {
                path,
                from_you_tube,
                checked,
            });
    }
    let tried = state.quality_upgrade_worker.tried().attempts;
    // Keyed by Navidrome id: ids are unique in the queue.
    let jobs: HashMap<String, UpgradeJob> = state
        .upgrade_queue
        .snapshot()
        .into_iter()
        .map(|job| (job.navidrome_id.clone(), job))
        .collect();

    let songs: Vec<Value> = state.identity_sweep_store.read(|sweep| {
        rows.iter()
            .map(|row| {
                let key = QualityUpgradeWorker::key_of(row);
                let relative = &key[..key.rfind('|').unwrap_or(key.len())];
                let own: Vec<&Fetched> = fetched
                    .get(&ordinal_ignore_case_key(file_name(relative)))
                    .map(|named| {
                        named
                            .iter()
                            .filter(|f| ends_with_ignore_case(&f.path, &format!("/{relative}")) || f.path == relative)
                            .collect()
                    })
                    .unwrap_or_default();
                let from_you_tube = own.iter().any(|f| f.from_you_tube);
                let checked = own.iter().find_map(|f| f.checked);
                json!({
                    "id": row.id,
                    "title": row.title,
                    "artist": row.artist,
                    "album": row.album,
                    "suffix": row.suffix,
                    "bitRate": row.bit_rate,
                    "size": row.size,
                    "path": relative,
                    "fromYouTube": from_you_tube,
                    "attemptKey": key,
                    "lastTried": tried.get(&key).map(|a| json!({ "atUtc": utc(&a.at_utc), "outcome": a.outcome })),
                    "job": jobs.get(&row.id).map(|j| json!({ "state": j.state, "detail": j.detail })),
                    "added": utc_opt(&row.added_utc),
                    "genres": row.genres,
                    "year": row.year,
                    "match": match_json(checked, sweep.songs.get(&row.id)),
                })
            })
            .collect()
    });
    browse.finish(ok(&json!({
        "total": rows.len(),
        "songs": songs,
        // How many one press may send, and how many may wait in the queue at once.
        "limits": { "perPress": MAX_UPGRADES_PER_REQUEST, "openJobs": UpgradeQueue::MAX_OPEN_JOBS },
    })))
}

/// Whether `text` ends with `suffix`, ignoring case.
fn ends_with_ignore_case(text: &str, suffix: &str) -> bool {
    let text: Vec<char> = text.chars().collect();
    let suffix: Vec<char> = suffix.chars().collect();
    text.len() >= suffix.len()
        && eq_ignore_case(
            &text[text.len() - suffix.len()..].iter().collect::<String>(),
            &suffix.iter().collect::<String>(),
        )
}

/// `UpgradeSourcesNow?.Ready`, with the Soulseek check when no `UpgradeSources` is registered.
fn source_ready(sources: &UpgradeSources) -> bool {
    sources.ready()
}

/// Why a replacement cannot run without a Navidrome admin account, and where to add one.
const NO_EXECUTOR: &str = "Octo needs a Navidrome admin account to replace songs. Add one on Music server.";

/// A source Better quality would accept, in words, and the dashboard tab that sets it up.
struct SourceFix {
    word: &'static str,
    tab: &'static str,
}

/// Every source Better quality would accept here, in the order "Where to look" tries them. The
/// Soulseek step counts slskd or Mornye (`UpgradeSources::plan` reads the same rule), so both
/// are named for it.
fn source_fixes(sources: &UpgradeSources) -> Vec<SourceFix> {
    let mut fixes = Vec::new();
    for source in sources.wanted() {
        match source {
            DownloadSource::Soulseek => {
                fixes.push(SourceFix {
                    word: "Soulseek",
                    tab: "soulseek",
                });
                fixes.push(SourceFix {
                    word: "Mornye",
                    tab: "spotiflac",
                });
            }
            DownloadSource::Lidarr => fixes.push(SourceFix {
                word: "Lidarr",
                tab: "lidarr",
            }),
            _ => {}
        }
    }
    fixes
}

/// "a", "a or b", "a, b or c".
fn either(words: &[&str]) -> String {
    match words {
        [] => String::new(),
        [one] => (*one).to_string(),
        [rest @ .., last] => format!("{} or {last}", rest.join(", ")),
    }
}

/// What a Better quality look is missing for a download source: the words, and one Set up button
/// per source it would accept. None while a source is ready.
fn missing_source(sources: &UpgradeSources) -> Option<(String, Vec<Value>)> {
    if source_ready(sources) {
        return None;
    }
    let fixes = source_fixes(sources);
    let words: Vec<&str> = fixes.iter().map(|fix| fix.word).collect();
    let tabs = fixes
        .iter()
        .map(|fix| json!({ "tab": fix.tab, "label": format!("Set up {}", fix.word) }))
        .collect();
    Some((
        format!(
            "Finding higher quality needs {}. Set one up first.",
            either(&words)
        ),
        tabs,
    ))
}

/// An `UpgradeResult` as the controller wrote it (camelCase).
fn result_json(result: &UpgradeResult) -> Value {
    json!({
        "before": result.before,
        "beforeBytes": result.before_bytes,
        "after": result.after,
        "afterBytes": result.after_bytes,
        "newFile": result.new_file,
        "keptAt": result.kept_at,
        "checks": result.checks,
        "seconds": result.seconds,
    })
}

/// The upgrade queue, how many run at once and why, Soulseek's state, and the gate.
async fn get_upgrades(State(state): State<AppState>, AdminRun(run): AdminRun, request: Request) -> Response {
    let (parts, _) = request.into_parts();
    let browse = browse_user(&state, &parts);
    let Some(user) = browse.user.clone() else {
        return browse.finish(sign_in());
    };
    // One row per provider and external id: the first one seen.
    let mut live: HashMap<String, AcquisitionSnapshot> = HashMap::new();
    for row in state.acquisition_tracker.all() {
        live.entry(format!("{}:{}", row.provider, row.external_id))
            .or_insert(row);
    }
    let reading = state.soulseek_link.read(false).await;
    let settings = state.settings.current();
    let (up, warning, detail) = octo_core::soulseek::soulseek_link::describe(
        reading.as_ref(),
        settings.soulseek.effective_outage_hold_hours(),
    );
    let policy = LibraryActionPolicy::for_run(&run, &settings.library_actions);
    let jobs: Vec<Value> = state
        .upgrade_queue
        .snapshot()
        .iter()
        .map(|job| {
            // The replacement's own download row, while it runs: which stage, and how far.
            let row = match &job.acquisition_key {
                Some(key) if job.state == UpgradeStates::WORKING => live.get(key),
                _ => None,
            };
            let asker = shown_one(&settings, Some(job.requested_by.as_str()));
            // An allowlist skip names the person it acted for; while Show who asked hides them
            // (a job they queued, or one skipped while it was on), it says so in the words a
            // hidden asker's skip is written with.
            let detail = match &job.detail {
                Some(detail)
                    if asker.is_none()
                        && *detail == format!("{} is not on the allowlist.", job.requested_by) =>
                {
                    Some(crate::services::library::LibraryActionExecutor::ASKER_NOT_ALLOWED.to_string())
                }
                other => other.clone(),
            };
            json!({
                "id": job.navidrome_id,
                "title": job.title,
                "artist": job.artist,
                "album": job.album,
                "suffix": job.suffix,
                "state": job.state,
                "detail": detail,
                // Still a string: empty while Show who asked is off.
                "requestedBy": asker.unwrap_or_default(),
                "origin": job.origin,
                "queuedUtc": utc(&job.queued_utc),
                "updatedUtc": utc(&job.updated_utc),
                "startedUtc": utc_opt(&job.started_utc),
                "progress": row.and_then(|r| r.progress),
                "stage": row.map(|r| r.state.name()),
                "source": row.and_then(|r| r.source.clone()),
                "bytesDone": row.and_then(|r| r.bytes_done),
                "bytesTotal": row.and_then(|r| r.bytes_total),
                "note": row.and_then(|r| r.note.clone()),
                "result": job.result.as_ref().map(result_json),
            })
        })
        .collect();
    let sources = &state.upgrade_sources;
    let plan: Vec<&str> = sources.plan().into_iter().map(UpgradeSources::word).collect();
    // What holds a replacement back on this server, with the buttons that fix it.
    let (open, gate_why, fix_tabs) = match missing_source(sources) {
        Some((why, tabs)) => (false, Some(why), tabs),
        None if !state.navidrome_identity.has_admin_identity() => (
            false,
            Some(NO_EXECUTOR.to_string()),
            vec![json!({ "tab": "subsonic/navidrome-admin", "label": "Add a Navidrome admin" })],
        ),
        None => (true, None, Vec::new()),
    };
    browse.finish(ok(&json!({
        "jobs": jobs,
        "parallel": state.download_concurrency.current(),
        // Where an upgrade looks, and whether that source is set up, so the page never assumes.
        "source": sources.name(),
        "sourceReady": source_ready(sources),
        "plan": plan,
        "why": state.download_concurrency.why(),
        "soulseek": { "ok": up, "warning": warning, "detail": detail },
        "gate": {
            "user": user,
            "enabled": policy.on(),
            "allowed": policy.listed(),
            "dryRun": policy.rehearse(),
            "betterQuality": policy.action_on(LibraryAction::BetterQuality),
            "open": open,
            "why": gate_why,
            "fixTabs": fix_tabs,
        },
    })))
}

/// The queue body: an optional list of `songs` to upgrade.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct UpgradeQueueRequest {
    songs: Option<Vec<UpgradeAskBody>>,
}

impl FromBody for UpgradeQueueRequest {
    const SHAPE: &'static Shape = &Shape {
        name: "Octo.Controllers.AdminController+UpgradeQueueRequest",
        by_constructor: true,
        members: &[Member {
            name: "songs",
            kind: Kind::RecordList(UPGRADE_ASK),
        }],
    };
}

/// One song to upgrade, as the body carries it.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct UpgradeAskBody {
    navidrome_id: Option<String>,
    title: Option<String>,
    artist: Option<String>,
    album: Option<String>,
    suffix: Option<String>,
    attempt_key: Option<String>,
}

/// A body with an optional list of job `ids`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct UpgradeIdsRequest {
    ids: Option<Vec<String>>,
}

/// The shape of one song to upgrade, and of the picked copy it can carry.
const UPGRADE_ASK: &Shape = &Shape {
    name: "Octo.Services.Library.UpgradeAsk",
    by_constructor: true,
    members: &[
        Member {
            name: "navidromeId",
            kind: Kind::Text,
        },
        Member {
            name: "title",
            kind: Kind::Text,
        },
        Member {
            name: "artist",
            kind: Kind::Text,
        },
        Member {
            name: "album",
            kind: Kind::Text,
        },
        Member {
            name: "suffix",
            kind: Kind::Text,
        },
        Member {
            name: "attemptKey",
            kind: Kind::Text,
        },
        Member {
            name: "pick",
            kind: Kind::Record(PICKED_COPY),
        },
    ],
};

const PICKED_COPY: &Shape = &Shape {
    name: "Octo.Services.Common.PickedCopy",
    by_constructor: false,
    members: &[
        Member {
            name: "source",
            kind: Kind::Text,
        },
        Member {
            name: "peer",
            kind: Kind::Text,
        },
        Member {
            name: "file",
            kind: Kind::Text,
        },
        Member {
            name: "size",
            kind: Kind::Int64,
        },
        Member {
            name: "format",
            kind: Kind::Text,
        },
        Member {
            name: "bitRate",
            kind: Kind::OptionalInt32,
        },
        Member {
            name: "bitDepth",
            kind: Kind::OptionalInt32,
        },
        Member {
            name: "sampleRate",
            kind: Kind::OptionalInt32,
        },
        Member {
            name: "length",
            kind: Kind::OptionalInt32,
        },
        Member {
            name: "releaseGuid",
            kind: Kind::Text,
        },
        Member {
            name: "indexerId",
            kind: Kind::OptionalInt32,
        },
        Member {
            name: "releaseTitle",
            kind: Kind::Text,
        },
    ],
};

impl FromBody for UpgradeIdsRequest {
    const SHAPE: &'static Shape = &Shape {
        name: "Octo.Controllers.AdminController+UpgradeIdsRequest",
        by_constructor: true,
        members: &[Member {
            name: "ids",
            kind: Kind::TextList,
        }],
    };
}

/// Queue songs for a higher quality copy, acting as the Navidrome admin signed in on this page
/// with the dashboard's policy. Refused only for no songs, too many, or no download source.
async fn queue_upgrades(
    State(state): State<AppState>,
    AdminRun(run): AdminRun,
    request: Request,
) -> Response {
    let (parts, body) = split(request).await;
    let request: UpgradeQueueRequest = match bind_body(&parts, &body) {
        Ok(r) => r,
        Err(answer) => return *answer,
    };
    // Every ask's NavidromeId is required, checked before the action runs.
    let missing: Vec<String> = request
        .songs
        .iter()
        .flatten()
        .enumerate()
        .filter(|(_, ask)| !required(ask.navidrome_id.as_deref()))
        .map(|(i, _)| format!("Songs[{i}].NavidromeId"))
        .collect();
    if !missing.is_empty() {
        let message = ["The NavidromeId field is required."];
        let errors: Vec<(&str, &[&str])> = missing.iter().map(|key| (key.as_str(), &message[..])).collect();
        return validation_problem(&errors);
    }

    let browse = browse_user(&state, &parts);
    let Some(user) = browse.user.clone() else {
        return browse.finish(sign_in());
    };
    let songs = request.songs.unwrap_or_default();
    if songs.is_empty() {
        return browse.finish(error(StatusCode::BAD_REQUEST, "No songs picked."));
    }
    if songs.len() > MAX_UPGRADES_PER_REQUEST {
        return browse.finish(error(
            StatusCode::BAD_REQUEST,
            format!("At most {MAX_UPGRADES_PER_REQUEST} songs at a time."),
        ));
    }
    // The dashboard's policy passes every Library actions gate; the check stays so a policy that
    // does not (a caller that is not a dashboard admin) is still refused here.
    let policy = LibraryActionPolicy::for_run(&run, &state.settings.current().library_actions);
    if let Some(refused) = UpgradeGate::refusal(Some(&policy), Some(&user), true, true, "") {
        return browse.finish(error(StatusCode::FORBIDDEN, refused));
    }
    if let Some((why, _)) = missing_source(&state.upgrade_sources) {
        return browse.finish(error(StatusCode::BAD_REQUEST, why));
    }
    let asks: Vec<UpgradeAsk> = songs
        .into_iter()
        .map(|ask| UpgradeAsk {
            navidrome_id: ask.navidrome_id.unwrap_or_default(),
            title: ask.title,
            artist: ask.artist,
            album: ask.album,
            suffix: ask.suffix,
            attempt_key: ask.attempt_key,
            pick: None,
        })
        .collect();
    let via = match &run {
        RunCaller::Dashboard(admin) => Some(admin),
        _ => None,
    };
    let (jobs, refused) = state.upgrade_queue.add(asks, &user, "page", via);
    info!(
        "{user} queued {} songs for higher quality from the dashboard",
        jobs.len()
    );
    browse.finish(status(
        StatusCode::ACCEPTED,
        &json!({ "ok": true, "queued": jobs.len(), "refused": refused }),
    ))
}

/// Take back songs that have not started.
async fn cancel_upgrades(State(state): State<AppState>, request: Request) -> Response {
    let (parts, body) = split(request).await;
    let request: UpgradeIdsRequest = match bind_body(&parts, &body) {
        Ok(r) => r,
        Err(answer) => return *answer,
    };
    let browse = browse_user(&state, &parts);
    if !browse.signed_in() {
        return browse.finish(sign_in());
    }
    let cancelled = state.upgrade_queue.cancel(&request.ids.unwrap_or_default());
    browse.finish(ok(&json!({ "ok": true, "cancelled": cancelled })))
}

/// Forget finished jobs.
async fn clear_upgrades(State(state): State<AppState>, request: Request) -> Response {
    let (parts, _) = request.into_parts();
    let browse = browse_user(&state, &parts);
    if !browse.signed_in() {
        return browse.finish(sign_in());
    }
    let cleared = state.upgrade_queue.clear_finished();
    browse.finish(ok(&json!({ "ok": true, "cleared": cleared })))
}
