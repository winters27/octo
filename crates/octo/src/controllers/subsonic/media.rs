//! `stream`, `download`, `getCoverArt` and `getTranscodeDecision`.

use std::io::SeekFrom;
use std::net::IpAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use chrono::Utc;
use futures::FutureExt;
use octo_core::common::dotnet::{self, eq_ignore_case, is_blank};
use octo_core::common::{SongIdentity, playlist_id_helper};
use octo_core::fingerprint::heart_gate::{
    AcquisitionOrigin, HeardRecord, HeardSource, NATIVE_CLIENT, PlayedMark,
};
use octo_core::models::radio::{LastFmRadioStation, LastFmRadioStationKind};
use octo_core::settings::{AppSettings, HeartDownloadSource, NoticeKind, ServerMode};
use octo_core::soulseek::soulseek_metadata_service::{RoutingKind, SoulseekRouting};
use octo_media::cover::{CoverGlyph, CoverSeed, ListCover, list_kinds};
use octo_subsonic::SubsonicCredential;
use octo_subsonic::subsonic_request_parser::Parameters;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use super::action_helpers::MAX_REQUEST_BODY;
use super::caller_checks::{
    SubsonicCall, file, is_successful_subsonic_response, refuse_unless_signed_in, requester_for,
    signed_in_user,
};
use super::media_convert::{self, Funnel};
use crate::app::AppState;
use crate::http::catch_all;
use crate::http::error::{AppError, AppResult, json_status, problem};
use crate::http::routes::RouteSet;
use crate::http::static_files::{RangeOutcome, parse_range};
use crate::middleware::client_address::ClientAddress;
use crate::middleware::family_gate::sighting;
use crate::services::common::AcquisitionTarget;
use crate::services::common::base_download_service::DownloadGateClosed;
use crate::services::common::heart_acquisition_coordinator::track_base_key;
use crate::services::common::listening_plays::ListeningPlays;
use crate::services::common::track_acquisition_queue::{
    Completion, CompletionLevel, PlayOutcome, QueueGateClosed,
};
use crate::services::cover_art::local_cover_cache::{CoverPicture, Fetched, NotKept};
use crate::services::family::device_registry::detected_device_id;
use crate::services::family::{FamilyCaller, audio_gate, family_caller};
use crate::services::fingerprint::music_brainz_client::heart_song;
use crate::services::gate::file_lock::{FileKey, file_locks, streams};
use crate::services::gate::{GateCancel, PlayAnswer, PlayResolved, TargetSet, Unlocked};
use crate::services::i_download_service::StreamPlay;
use crate::services::i_download_service::{DirectStream, DirectStreamInfo};
use crate::services::i_music_metadata_service::IMusicMetadataService;
use crate::services::library::GeneratedPlaylist;
use crate::services::library_server::media::{guarded_range, suffix_of};
use crate::services::manage::item_pictures;
use crate::services::outside_music::outside_saves;
use crate::services::prefetch::convert_rules::{Ask, AskOf, GateClient};
use crate::services::prefetch::held_files::{Candidate, Held, ServeInputs};
use crate::services::prefetch::{Capture, FpcalcClass, Source, from_start, sample_cap, sample_id_of};
use crate::services::soulseek::soulseek_download_service::played_size;
use crate::services::subsonic::subsonic_proxy_service::content_type_of;
use crate::services::subsonic::{CredentialVerdict, SubsonicProxyService};
use crate::services::you_tube::LoudnessClass;
use crate::services::you_tube::pin_recheck::{PlayStart, play_start};

pub fn routes() -> RouteSet {
    // The audio endpoints take HEAD themselves (see `audio_head`), at both spellings.
    let audio = [
        ("stream", get(stream).post(stream).head(audio_head)),
        ("download", get(download).post(download).head(audio_head)),
    ];
    let mut set = RouteSet::new();
    for (name, methods) in audio {
        for template in [format!("/rest/{name}"), format!("/rest/{name}.view")] {
            set = set.route_with_head(&template, methods.clone());
        }
    }
    set.subsonic("getCoverArt", get(get_cover_art).post(get_cover_art))
        .subsonic(
            "getTranscodeDecision",
            get(get_transcode_decision).post(get_transcode_decision),
        )
        .subsonic(
            "getTranscodeStream",
            get(get_transcode_stream).post(get_transcode_stream),
        )
}

// ---------------------------------------------------------------------------------------
// stream
// ---------------------------------------------------------------------------------------

/// Downloads on-the-fly if needed, or streams directly in Stream mode.
pub async fn stream(State(state): State<AppState>, mut unlocked: Unlocked, req: Request) -> AppResult {
    serve_stream(state, &mut unlocked, req, true, None).await
}

/// `stream`'s answer. `player_stream`: the request is a player's stream, so one from the first
/// byte is that player starting the song; `download` serves an outside song through here too,
/// and a download starts nothing. `forced`: the song id and the ask `getTranscodeStream`
/// decoded, in place of the request's own.
async fn serve_stream(
    state: AppState,
    unlocked: &mut Unlocked,
    req: Request,
    player_stream: bool,
    forced: Option<(String, AskOf)>,
) -> AppResult {
    let arrived = tokio::time::Instant::now();
    // This request's place among the player's play starts (the scrobble path's share the
    // sequence), taken before anything is awaited, so a later start always has a larger one.
    let start = state.prefetch.play_start();
    let caller = family_caller(req.extensions()).cloned();
    let address = ClientAddress::of(req.extensions());
    let call = match SubsonicCall::read(&state, req).await {
        Ok(call) => call,
        Err(response) => return Ok(response),
    };
    let (id, forced) = match forced {
        Some((id, ask)) => (id, Some(ask)),
        None => (call.param("id").to_string(), None),
    };
    // Needed so a failure here can answer with a real Subsonic error envelope instead
    // of the bare JSON this method used to emit.
    let format = call.format();

    if is_blank(&id) {
        return Ok(json_status(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Missing id parameter" }),
        ));
    }

    let (mut is_external, mut provider, mut external_id) = state.local_library.parse_song_id(&id);
    if !is_external
        && state.external_id_registry.lookup(&id).is_none()
        && let Ok(Some(ext)) = state.user_data.get_external_track(&id).await
        && ext.bound_song_id.is_none()
    {
        let _ = state
            .external_id_registry
            .register(crate::services::library_server::routing_for_external_track(&ext));
        let reparsed = state.local_library.parse_song_id(&id);
        is_external = reparsed.0;
        provider = reparsed.1;
        external_id = reparsed.2;
    }
    if (is_external || crate::middleware::outside_off::is_outside_id(&state, &id))
        && !state.settings.current().subsonic.outside_music.shows_outside()
    {
        return Ok(crate::services::family::audio_gate::subsonic_refusal(
            &state,
            &call.parameters,
            70,
            crate::services::outside_music::OUTSIDE_OFF,
        ));
    }

    // Verbose entry log: every stream call gets a single line tagged with
    // the client + id + isExternal + Range + UA + key headers. Diagnostics
    // for "client X never plays external songs": if a tap doesn't even
    // reach this log line, the client is filtering on its side.
    let client_name = call.param_opt("c").unwrap_or("?").to_string();
    let range_in = call.header("Range").unwrap_or_else(|| "(none)".into());
    let ua_in = call.header("User-Agent").unwrap_or_else(|| "(none)".into());
    info!(
        "STREAM-IN client={client_name} id={id} isExternal={} range={range_in} ua={ua_in}",
        if is_external { "True" } else { "False" }
    );
    let octo_beats = super::caller_checks::is_true(call.param("octoBeats"));
    if player_stream && !is_external && !octo_beats {
        note_listening(&state, &call, address, &id).await;
    }

    if !is_external {
        let mut response = call.proxy.relay_stream(&call.parameters).await;
        // Navidrome took the sign-in, so a play of a library song moves the listener's next-up
        // songs on, and the songs fetched ahead along its queue too.
        if response.status().is_success() {
            set_library_duration_headers(response.headers_mut(), || {
                state
                    .library_index
                    .song(&id)
                    .and_then(|song| i32::try_from(song.duration).ok())
            });
            play_started(&state, &call, caller.as_ref(), address, &id, player_stream, start);
        }
        return Ok(response);
    }

    // Navidrome checks the sign-in on everything relayed to it, but it never sees an outside
    // song, so without this anyone who can reach Octo could play through it with no account.
    if let Some(refused) = refuse_unless_signed_in(&state, &call, &format).await? {
        return Ok(refused);
    }

    let provider = provider.unwrap_or_default();
    let external_id = external_id.unwrap_or_default();
    // What the client asks of the song (its format and size, a time seek), read once: every play
    // check below reads it, so a time seek of a playing song never counts as a new play.
    let request = stream_play(&state, &call, caller.as_ref(), address).await;
    let endpoint = if player_stream { "stream" } else { "download" };
    let outside = media_convert::read_outside(&state, &call, &request, &id, endpoint, forced, arrived);
    let _ = call.outside.set(outside);
    if player_stream && !octo_beats {
        note_listening(&state, &call, address, &id).await;
    }

    if call.starts_play() {
        // A stream and a heart of one song id meet on one registered routing.
        state.external_id_registry.resolve_song(&external_id, true);
        warm_up_playing(&state, &external_id);
        play_started(&state, &call, caller.as_ref(), address, &id, player_stream, start);
        // A play of a held song is one of the shim's round events.
        if !state
            .soulseek_holds
            .records_for(&track_base_key(&provider, &external_id))
            .is_empty()
        {
            state.heard_samples.shim_event();
        }
    }

    // What this caller's next play takes, by the one choice every row of the song is decided by
    // too (`HeldFiles::candidate`): an Octo app's copy fetched ahead or kept version, or with Wait
    // for lossless on play the kept version, then a copy fetched ahead. A song with a file here
    // plays as that file in an Octo app, for every play that starts on it, and every other play of
    // theirs keeps the video it started on.
    let listener = signed_in_user(&state, &call).await.unwrap_or_default();
    let video = play_video(&state, &external_id, &request);
    let inputs = stream_inputs(&state, &call, caller.as_ref(), &listener, video.as_deref());
    let candidate = state
        .held_files()
        .candidate_blocking(&inputs, &provider, &external_id)
        .await;
    let owned = inputs.octo_app && !inputs.prefetch_on && !inputs.lossless && candidate.is_some();
    if inputs.octo_app && (inputs.prefetch_on || owned) {
        let play = OctoPlay {
            caller: caller.as_ref(),
            address,
            provider: &provider,
            external_id: &external_id,
            id: &id,
            format: &format,
            stream: &request,
            candidate: candidate.as_ref(),
        };
        return match play_in_octo_app(&state, &call, &play).await {
            Ok(response) => Ok(response),
            Err(error) => {
                error!("Failed to stream track {id}: {error:#}");
                Ok(json_status(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &json!({ "error": format!("Failed to stream: {error}") }),
                ))
            }
        };
    }

    // A local file may only be served under an external id when this session DECLARES that id as
    // lossless: a player picks its decoder from the suffix, bit rate and size it was told, and
    // different bytes make tracks silently refuse to start.
    if inputs.lossless
        && let Some(file) = &candidate
    {
        match outside_file(&state, &call, caller.as_ref(), &file.path).await {
            OutsideFile::Serve => {
                let source = file_source(&state, &provider, &external_id, &file.path, file.ahead);
                if file.ahead {
                    state.prefetch.store().touch(&provider, &external_id);
                }
                heard_file(&state, &call, &provider, &external_id, source, &file.path).await;
                return media_convert::serve_outside_file(&state, &call, &external_id, &file.path).await;
            }
            OutsideFile::Relayed(response) => return Ok(response),
            // Not this caller's to have as a file: it plays from its source below.
            OutsideFile::Withheld => {}
        }
    }

    match play_external(
        &state,
        unlocked,
        &call,
        &request,
        caller.as_ref(),
        address,
        &provider,
        &external_id,
        &id,
        &format,
    )
    .await
    {
        Ok(response) => Ok(response),
        Err(error) => {
            error!("Failed to stream track {id}: {error:#}");
            Ok(json_status(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({ "error": format!("Failed to stream: {error}") }),
            ))
        }
    }
}

/// A player's stream from its first byte is that player starting the song, which drops the wait
/// Download on play holds there for another song. Looked at only while some play waits.
async fn note_listening(state: &AppState, call: &SubsonicCall, address: Option<IpAddr>, id: &str) {
    let listening = state.heart_acquisition_coordinator.listening();
    if listening.is_empty() || !call.starts_play() {
        return;
    }
    let Ok(who) = signed_in_user(state, call).await else {
        return;
    };
    listening.started(&ListeningPlays::player_key(&who, address, call.param("c")), id);
}

/// How many outside songs after the one starting are measured ahead.
const LOUDNESS_AHEAD: usize = 3;

/// A play from the first byte, in the background (the stream never waits for it): the
/// listener's player moves on to this song whatever Prefetch says, the next outside songs of
/// what it plays from are measured ahead (a `stream` play only, never an offline copy), and with
/// Prefetch on the songs fetched ahead follow, from the same reading of what plays next. `start`
/// is the number the request took from the prefetch service as it arrived (E23a, the one
/// sequence scrobble starts share), so a start that lands after a newer one of the same player
/// moves nothing.
fn play_started(
    state: &AppState,
    call: &SubsonicCall,
    caller: Option<&FamilyCaller>,
    address: Option<IpAddr>,
    id: &str,
    player_stream: bool,
    start: u64,
) {
    if !call.starts_play() || id.is_empty() {
        return;
    }
    let offline = call
        .header("X-Octo-Purpose")
        .is_some_and(|purpose| purpose.trim().eq_ignore_ascii_case("offline"));
    let measure = player_stream && !offline;
    let (state, caller, id) = (state.clone(), caller.cloned(), id.to_string());
    let (parameters, proxy) = (call.parameters.clone(), call.proxy.clone());
    let client = call.param("c").to_string();
    tokio::spawn(async move {
        let who = state
            .request_identity
            .username(&parameters, &proxy)
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
        if who.trim().is_empty() {
            return;
        }
        let player = ListeningPlays::player_key(&who, address, &client);
        let Some(inputs) = state.prefetch.note_play(&player, &who, &id, start) else {
            return;
        };
        if measure {
            let next = state.prefetch.next_up(&inputs, &id, LOUDNESS_AHEAD);
            state
                .stream_size_warmer
                .ask_loudness_for(&player, LoudnessClass::Next, &next);
        }
        if state.settings.current().prefetch.enabled {
            state
                .prefetch
                .on_playing(&who, &id, caller.as_ref(), &inputs)
                .await;
        }
    });
}

/// The serve inputs of one stream request: who asks, the family caller, the client as the family
/// gate read it, the serve rules now, presence read from the disk, and the video the play starts
/// on.
fn stream_inputs<'a>(
    state: &AppState,
    call: &SubsonicCall,
    caller: Option<&'a FamilyCaller>,
    user: &'a str,
    next_video: Option<&'a str>,
) -> ServeInputs<'a> {
    let settings = state.settings.current();
    let user_agent = call.header("User-Agent").unwrap_or_default();
    let client = call
        .own_ask
        .as_ref()
        .map_or_else(|| GateClient::of(call.param("c"), &user_agent), |own| own.client);
    let user = Some(user).filter(|user| !user.trim().is_empty());
    ServeInputs {
        user,
        caller,
        octo_app: draws_its_own_marks(call),
        prefetch_on: settings.prefetch.enabled,
        lossless: state.serve_lossless(),
        client,
        lossless_timeout_zero: settings.subsonic.lossless_wait_timeout_seconds <= 0,
        play_target: state.family_write_gate.play_target(user).is_some(),
        check_disk: true,
        next_video,
    }
}

/// The video a play of the outside song `external_id` streams: the one this request's play is
/// bound to, else the one the song's next play starts on. None for a song with no routing.
fn play_video(state: &AppState, external_id: &str, request: &StreamPlay) -> Option<String> {
    let registry = &state.external_id_registry;
    if let Some(binding) = registry.bound_play(external_id, request) {
        return Some(binding.video);
    }
    registry
        .row_facts_raw(external_id)
        .filter(|raw| raw.registered)
        .and_then(|raw| raw.video)
}

/// While song hearts can go to Lidarr, a play of an outside song from its first byte asks ahead
/// what a heart of it asks MusicBrainz and Deezer first, on their background lanes, so a heart
/// that follows finds those answers kept. The stream never waits for it.
fn warm_up_playing(state: &AppState, external_id: &str) {
    if !lidarr_takes_song_hearts(&state.settings.current()) {
        return;
    }
    let Some(routing) = state
        .external_id_registry
        .resolve_song(external_id, false)
        .map(|routing| routing.snapshot())
        .filter(|routing| routing.kind == RoutingKind::Song)
    else {
        return;
    };
    // The album the song was played or listed from: the play's context, the most recently
    // played first, else the most recently listed.
    let contexts = state.external_id_registry.contexts(external_id);
    let album = contexts
        .iter()
        .filter(|context| context.played_at.is_some())
        .max_by_key(|context| context.played_at)
        .or_else(|| contexts.iter().max_by_key(|context| context.listed_at))
        .map(|context| context.catalog_album_id.clone())
        .or_else(|| routing.external_album_id.clone());
    state.music_brainz.warm_up(
        external_id,
        heart_song(
            &routing,
            crate::services::common::expected_length::stored_expected(&routing),
        ),
        album,
        state.deezer_metadata.clone(),
    );
}

/// Who a play of an outside song that starts here is heard by: the signed-in listener, when
/// there is one and the request starts a play.
pub(super) async fn heard_by_whom(state: &AppState, call: &SubsonicCall) -> Option<String> {
    if !call.starts_play() {
        return None;
    }
    signed_in_user(state, call)
        .await
        .ok()
        .map(|user| user.trim().to_string())
        .filter(|user| !user.is_empty())
}

/// Which of the listener's album contexts a play marks played: the stream's album when it names
/// one, else the most recent one its client listed. Navidrome's own web UI, and a client that
/// listed the album natively, mark the native context.
fn played_mark(state: &AppState, call: &SubsonicCall, external_id: &str, user: &str) -> PlayedMark {
    let catalog_album_id = call
        .param_opt("albumId")
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    let contexts = state.external_id_registry.contexts(external_id);
    let listed_by = |client: &str| {
        contexts.iter().any(|context| {
            eq_ignore_case(context.user.trim(), user)
                && context
                    .client
                    .as_deref()
                    .is_some_and(|listed| eq_ignore_case(listed, client))
        })
    };
    let client = match call.param_opt("c").map(str::trim).filter(|c| !c.is_empty()) {
        Some(client) if eq_ignore_case(client, "NavidromeUI") => Some(NATIVE_CLIENT.to_string()),
        Some(client) if !listed_by(client) && listed_by(NATIVE_CLIENT) => Some(NATIVE_CLIENT.to_string()),
        Some(client) => Some(client.to_string()),
        None if listed_by(NATIVE_CLIENT) => Some(NATIVE_CLIENT.to_string()),
        None => None,
    };
    PlayedMark {
        client,
        catalog_album_id,
    }
}

/// The length of what a heard capture of the song played: its record's, else the length the
/// song knows for the heard video, else a heard file's or copy's own. Never the catalog's.
pub(super) fn heard_capture_seconds(
    state: &AppState,
    external_id: &str,
    record: &HeardRecord,
) -> Option<i32> {
    use crate::services::fingerprint::heard_length::{file_seconds, recorded_seconds};
    recorded_seconds(
        Some(state.external_id_registry.as_ref()),
        external_id,
        Some(record),
    )
    .or_else(|| match &record.source {
        HeardSource::Library { path } | HeardSource::Acquired { path } => {
            file_seconds(path).and_then(|seconds| i32::try_from(seconds).ok())
        }
        HeardSource::Copy { .. } => state.heard_samples.copy_seconds(&record.source),
        HeardSource::Video { .. } => None,
    })
}

/// Whose `fpcalc` run a play's sample is: a heart's when the listener holds the song.
pub(super) fn sample_class(state: &AppState, provider: &str, external_id: &str, user: &str) -> FpcalcClass {
    let holds = state
        .soulseek_holds
        .records_for(&track_base_key(provider, external_id));
    if holds
        .iter()
        .any(|record| record.holders.iter().any(|h| eq_ignore_case(h.user.trim(), user)))
    {
        FpcalcClass::Heart
    } else {
        FpcalcClass::Other
    }
}

/// Keeps `source` as what `user` heard of the song now, with the played mark, the length of what
/// played when the answer named it, and the id of its sample when its prints are already stored.
/// Answers the record kept.
pub(super) fn keep_heard(
    state: &AppState,
    call: &SubsonicCall,
    external_id: &str,
    user: &str,
    source: HeardSource,
    seconds: Option<i32>,
) -> HeardRecord {
    let sample_id = sample_id_of(&source);
    let stored = state.heard_samples.prints(&sample_id).is_some();
    let record = HeardRecord {
        heard_at: Utc::now(),
        source,
        sample_id: stored.then_some(sample_id),
        seconds: seconds.filter(|seconds| *seconds > 0),
        server_made: false,
    };
    state.external_id_registry.remember_heard(
        external_id,
        user,
        record.clone(),
        Some(played_mark(state, call, external_id, user)),
    );
    record
}

/// A file of an outside song served from its first byte: kept as what the listener heard, and
/// printed as their sample unless a whole print of it is stored. None when nobody is heard.
async fn heard_file(
    state: &AppState,
    call: &SubsonicCall,
    provider: &str,
    external_id: &str,
    source: HeardSource,
    path: &str,
) -> Option<HeardRecord> {
    let user = heard_by_whom(state, call).await?;
    let record = keep_heard(state, call, external_id, &user, source, None);
    let whole = state
        .heard_samples
        .prints(&sample_id_of(&record.source))
        .is_some_and(|prints| prints.whole);
    if !whole {
        state.heard_samples.sample_file(
            std::path::PathBuf::from(path),
            Capture {
                external_id: external_id.to_string(),
                user: user.clone(),
                record: record.clone(),
                limit: 0,
                total: None,
                song_seconds: heard_capture_seconds(state, external_id, &record),
                class: sample_class(state, provider, external_id, &user),
            },
        );
    }
    Some(record)
}

/// What a played file of an outside song is: a song fetched ahead is that copy, any other a
/// library file.
fn file_source(state: &AppState, provider: &str, external_id: &str, path: &str, ahead: bool) -> HeardSource {
    if ahead
        && let Some((ready_at, source_file)) = state.prefetch.store().copy_identity(provider, external_id)
    {
        return HeardSource::Copy {
            key: format!("{provider}:{external_id}"),
            ready_at: Some(ready_at),
            source_file,
        };
    }
    HeardSource::Library {
        path: path.to_string(),
    }
}

/// The header naming the video an outside song's answer was made from.
const VIDEO_HEADER: &str = "x-octo-video";

/// Names the video an outside song's answer was made from, so an Octo app tells a saved copy of
/// another video from this one.
pub(super) fn name_video(response: &mut Response, video: Option<&str>) {
    if let Some(value) = video
        .filter(|video| !video.is_empty())
        .and_then(|video| HeaderValue::from_str(video).ok())
    {
        response.headers_mut().insert(VIDEO_HEADER, value);
    }
}

/// Whether a song heart can go to Lidarr: Lidarr is one of the song hearts' sources, and its
/// address and key are set.
fn lidarr_takes_song_hearts(settings: &AppSettings) -> bool {
    let lidarr = &settings.lidarr;
    lidarr.base_url.as_deref().is_some_and(|url| !is_blank(url))
        && lidarr.api_key.as_deref().is_some_and(|key| !is_blank(key))
        && settings
            .heart_steps_in_use()
            .iter()
            .any(|step| step.source == HeartDownloadSource::Lidarr && step.song_enabled == Some(true))
}

/// One play of an outside song in an Octo app, as `stream` read it.
struct OctoPlay<'a> {
    caller: Option<&'a FamilyCaller>,
    address: Option<IpAddr>,
    provider: &'a str,
    external_id: &'a str,
    id: &'a str,
    format: &'a str,
    /// The request as its play sees it.
    stream: &'a StreamPlay,
    /// The file this caller's next play takes, before the family scope.
    candidate: Option<&'a Candidate>,
}

/// The play one stream request of an outside song belongs to: its device's key (the signed-in
/// person's device as Octo tells devices apart, with no address in it, so a network change
/// mid-song is the same play; else the address and the app), with `\noffline` for an offline
/// copy, which is a play of its own; the play token Octo's apps send; the client address as Octo
/// worked it out (behind trusted proxies), else the family gate's; and what it is for.
async fn stream_play(
    state: &AppState,
    call: &SubsonicCall,
    caller: Option<&FamilyCaller>,
    address: Option<IpAddr>,
) -> StreamPlay {
    let who = signed_in_user(state, call).await.unwrap_or_default();
    let address = address
        .or(caller.map(|caller| caller.address))
        .map(|a| a.to_string());
    let purpose = call
        .header("X-Octo-Purpose")
        .map(|purpose| purpose.trim().to_ascii_lowercase())
        .filter(|purpose| !purpose.is_empty());
    let mut key = if who.trim().is_empty() {
        format!(
            "{}\n{}",
            address.as_deref().unwrap_or(""),
            call.param("c").trim().to_lowercase()
        )
    } else {
        detected_device_id(&who, &sighting(call.headers(), &call.parameters))
    };
    if purpose.as_deref() == Some("offline") {
        key.push_str("\noffline");
    }
    StreamPlay {
        key,
        token: call
            .param_opt("octoPlay")
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .map(str::to_string),
        address,
        method: call.method().as_str().to_string(),
        purpose,
        octo_device: call
            .header("X-Octo-Device-Id")
            .is_some_and(|device| !device.trim().is_empty()),
        user_agent: call.header("User-Agent").unwrap_or_default(),
    }
}

/// A play of an outside song in an Octo app, while getting songs ahead is on or the song is kept
/// here. A request from the first byte gets the song's FLAC when one is ready for this caller
/// (downloaded ahead, or kept by a heart), and the
/// preview otherwise; a later range gets what its play started on, and a refusal (503) when that
/// file has gone, so the player starts again. The play's own acquisition (DownloadOnPlay,
/// LidarrAlbumOnPlay, the lossless copy of Wait for lossless on play) is started either way, but
/// never waited for here: the play keeps its source.
async fn play_in_octo_app(
    state: &AppState,
    call: &SubsonicCall,
    play: &OctoPlay<'_>,
) -> anyhow::Result<Response> {
    let ahead = play
        .candidate
        .filter(|file| file.ahead)
        .map(|file| file.path.clone());
    let ready = play.candidate.map(|file| file.path.clone());
    let range = call.header("Range");
    // The one play-start rule decides: a play's start from the first byte takes what is ready,
    // and every later request of the play (a new token from a later byte included) gets what it
    // started on. A look at the song (a HEAD, a scout read) reads by its range and starts nothing.
    let looks = play.stream.peeks();
    let binding = state
        .external_id_registry
        .bound_play(play.external_id, play.stream);
    let starts = if looks {
        from_start(range.as_deref())
    } else {
        play_start(play.stream, range.as_deref(), binding.as_ref()) == PlayStart::Start { switch: true }
    };
    let from_first_byte = starts && call.outside_ask().map_or(0, |outside| outside.ask.offset) == 0;
    // The play's window runs the served source's own length: the ready file a start from the
    // first byte takes; for a later request, the file its play started on, else its bound video.
    let served_file = if from_first_byte {
        ready.clone()
    } else {
        state
            .prefetch
            .sources()
            .started_file(std::slice::from_ref(&play.stream.key), play.id)
            .map(|path| path.to_string_lossy().into_owned())
    };
    let length = crate::services::fingerprint::heard_length::served_seconds(
        &state.external_id_registry,
        play.external_id,
        served_file.as_deref(),
        binding.as_ref().map(|bound| bound.video.as_str()),
    );
    let source = state.prefetch.sources().choose(
        std::slice::from_ref(&play.stream.key),
        play.id,
        from_first_byte,
        ready.as_deref().map(Path::new),
        length,
        !looks,
    );
    // The play's own acquisition starts once its source is chosen, carrying what it played.
    let (response, heard) = match source {
        Source::File(file) => {
            let file = file.to_string_lossy().into_owned();
            match outside_file(state, call, play.caller, &file).await {
                OutsideFile::Serve => {
                    let fetched_ahead = ahead.as_deref() == Some(file.as_str());
                    let heard_source =
                        file_source(state, play.provider, play.external_id, &file, fetched_ahead);
                    state.prefetch.store().touch(play.provider, play.external_id);
                    info!("Playing {} from its FLAC copy ({file})", play.id);
                    let heard =
                        heard_file(state, call, play.provider, play.external_id, heard_source, &file).await;
                    let response = media_convert::serve_outside_file(state, call, play.external_id, &file)
                        .await
                        .unwrap_or_else(IntoResponse::into_response);
                    (response, heard)
                }
                OutsideFile::Relayed(response) => (response, None),
                OutsideFile::Withheld => preview_or_none(state, call, play).await?,
            }
        }
        Source::Gone => {
            info!(
                "The FLAC copy {} started on is gone; the player is asked to start again",
                play.id
            );
            (StatusCode::SERVICE_UNAVAILABLE.into_response(), None)
        }
        Source::Preview => preview_or_none(state, call, play).await?,
    };
    start_play_acquisition(state, call, play, heard).await?;
    Ok(response)
}

/// The preview with what it played, or the 404 Subsonic error when no source has one.
async fn preview_or_none(
    state: &AppState,
    call: &SubsonicCall,
    play: &OctoPlay<'_>,
) -> anyhow::Result<(Response, Option<HeardRecord>)> {
    if let Some(preview) =
        direct_stream(state, call, play.stream, play.provider, play.external_id, play.id).await?
    {
        return Ok(preview);
    }
    warn!("Direct stream not available for {}", play.id);
    let mut response = state
        .subsonic_response_builder
        .create_error(play.format, 70, "No playable source found for this track")
        .into_response();
    *response.status_mut() = StatusCode::NOT_FOUND;
    Ok((response, None))
}

/// What a play starts besides its bytes, as `play_external` starts it: from the first byte the
/// play itself (DownloadOnPlay, LidarrAlbumOnPlay) with what it played, and with Wait for
/// lossless on play the lossless copy, for a caller whose plays keep one. Nothing is waited for.
async fn start_play_acquisition(
    state: &AppState,
    call: &SubsonicCall,
    play: &OctoPlay<'_>,
    heard: Option<HeardRecord>,
) -> anyhow::Result<()> {
    let lossless = state.serve_lossless();
    let first_byte = call.starts_play();
    if !first_byte && !lossless {
        return Ok(());
    }
    let who = signed_in_user(state, call).await.map_err(anyhow::Error::new)?;
    if first_byte {
        let octo_play = call.param_opt("octoPlay");
        let octo_beats = super::caller_checks::is_true(call.param("octoBeats"));
        state.heart_acquisition_coordinator.queue_play_from_stream(
            &ListeningPlays::player_key(&who, play.address, call.param("c")),
            play.provider,
            play.external_id,
            requester_for(Some(&who)).as_deref(),
            Some(play.id),
            Some(&who),
            heard,
            octo_play,
            octo_beats,
        );
    }
    if lossless && let Some(target) = state.family_write_gate.play_target(Some(&who)) {
        let _ = queue_lossless_play(state, &target, play.provider, play.external_id, &who);
    }
    Ok(())
}

/// The lossless copy a Wait for lossless play asks for, run as a play: its gate is built inside
/// the acquisition, and its completion always resolves.
fn queue_lossless_play(
    state: &AppState,
    target: &crate::services::common::AcquisitionTarget,
    provider: &str,
    external_id: &str,
    who: &str,
) -> Completion {
    state.track_acquisition_queue.enqueue_as(
        Some(AcquisitionOrigin::Play),
        Vec::new(),
        target,
        false,
        provider,
        external_id,
        false,
        false,
        true,
        None,
        true,
        requester_for(Some(who)).as_deref(),
        false,
        None,
    )
}

/// HEAD of `stream` or `download`. Players on iPhone send one before playing, for the type and
/// size. Navidrome has never heard of an outside song, so for one of those the GET path runs
/// here and its answer goes back with the body swapped out, which also closes the source. Any
/// other id is Navidrome's to answer. `is_first_byte_request` never counts a HEAD as a play.
async fn audio_head(State(state): State<AppState>, unlocked: Unlocked, req: Request) -> AppResult {
    let (parts, body) = req.into_parts();
    let call = SubsonicCall::from_parts(&state, &parts, Default::default());
    let id = call.param("id").to_string();
    let is_download = parts.uri.path().to_ascii_lowercase().contains("download");
    let req = Request::from_parts(parts, body);
    if !state.local_library.parse_song_id(&id).0 {
        if state.settings.startup_mode().mode() == octo_core::settings::ServerMode::Octo
            && let Some(resp) = call.proxy.relay_head(&call.parameters, is_download).await
        {
            return Ok(resp);
        }
        return Ok(catch_all::catch_all(State(state), req).await);
    }
    let mut reply = stream(State(state), unlocked, req).await?;
    // An answer that names no length (a stand-in not built yet) keeps naming none: an empty body
    // of unknown size, so no length of 0 is made up for it.
    *reply.body_mut() = if reply.headers().contains_key(header::CONTENT_LENGTH) {
        Body::empty()
    } else {
        Body::from_stream(futures::stream::empty::<Result<bytes::Bytes, std::io::Error>>())
    };
    Ok(reply)
}

// ---------------------------------------------------------------------------------------
// download
// ---------------------------------------------------------------------------------------

/// An outside song downloads exactly as it streams: the bytes Octo relays, or the copy it
/// waits for, are the only file it has. A library song goes to Navidrome's own `download`
/// through the faithful relay.
pub async fn download(State(state): State<AppState>, mut unlocked: Unlocked, req: Request) -> AppResult {
    let (parts, body) = req.into_parts();
    let body = match crate::http::rest_body::read_rest_body(&state, &parts, body, MAX_REQUEST_BODY).await {
        Ok(body) => body,
        Err(refused) => return Ok(refused),
    };
    let call = SubsonicCall::from_parts(&state, &parts, body.clone());
    let outside = state.local_library.parse_song_id(call.param("id")).0;
    if outside && let Err(refused) = outside_saves(&state.settings.current()) {
        let code = if refused.0.shows_outside() { 50 } else { 70 };
        return Ok(state
            .subsonic_response_builder
            .create_error(&call.format(), code, refused.words())
            .into_response());
    }
    let req = Request::from_parts(parts, Body::from(body));
    if outside {
        serve_stream(state, &mut unlocked, req, false, None).await
    } else if state.settings.startup_mode().mode() == octo_core::settings::ServerMode::Octo
        && let Some(resp) = call.proxy.relay_download(&call.parameters).await
    {
        Ok(resp)
    } else {
        Ok(catch_all::catch_all(State(state), req).await)
    }
}

/// Queues the play, waits for a lossless copy when asked to, else serves the preview. An error
/// here is the 500 `{"error":"Failed to stream: ..."}`. (A client that hangs up drops this
/// future, and gets nothing.)
#[allow(clippy::too_many_arguments)]
async fn play_external(
    state: &AppState,
    unlocked: &mut Unlocked,
    call: &SubsonicCall,
    request: &StreamPlay,
    caller: Option<&FamilyCaller>,
    address: Option<IpAddr>,
    provider: &str,
    external_id: &str,
    id: &str,
    format: &str,
) -> anyhow::Result<Response> {
    // Lossless-on-play remains an explicit opt-in. Normal playback starts no
    // acquisition unless DownloadOnPlay or LidarrAlbumOnPlay are on: owned ids
    // already went to Navidrome above, and missing ids stream from YouTube below.
    // Hearts are the normal permanent-copy gesture.
    // Only a request that starts a play counts. Clients ask again with a later Range (or a
    // time seek) on every seek and while buffering. A transcoded request (format, maxBitRate)
    // is still a play and counts.
    let first_byte = call.starts_play();
    // The play is queued once its source is chosen, with what that source played.
    let queue_play = |heard: Option<HeardRecord>| async move {
        if !first_byte {
            return Ok::<(), anyhow::Error>(());
        }
        let who = signed_in_user(state, call).await.map_err(anyhow::Error::new)?;
        let octo_play = call.param_opt("octoPlay");
        let octo_beats = super::caller_checks::is_true(call.param("octoBeats"));
        state.heart_acquisition_coordinator.queue_play_from_stream(
            &ListeningPlays::player_key(&who, address, call.param("c")),
            provider,
            external_id,
            requester_for(Some(&who)).as_deref(),
            Some(id),
            Some(&who),
            heard,
            octo_play,
            octo_beats,
        );
        Ok(())
    };
    if state.serve_lossless() {
        let who = signed_in_user(state, call).await.map_err(anyhow::Error::new)?;
        // A family member's play keeps a copy only when they may add songs at once, and then
        // in their own library; otherwise it plays from the source below.
        if let Some(target) = state.family_write_gate.play_target(Some(&who)) {
            let acquisition = queue_lossless_play(state, &target, provider, external_id, &who);
            let (response, heard) = serve_acquired(
                state,
                unlocked,
                call,
                request,
                caller,
                &target,
                acquisition,
                provider,
                external_id,
                id,
                format,
                true,
            )
            .await?;
            queue_play(heard).await?;
            return Ok(response);
        }
    }

    if let Some((direct, heard)) = direct_stream(state, call, request, provider, external_id, id).await? {
        queue_play(heard).await?;
        return Ok(direct);
    }

    // No playable source: the play is still queued, with nothing heard.
    queue_play(None).await?;
    warn!("Direct stream not available for {id}");
    // A 404 with the Subsonic error body: a player that only reads the status still sees the
    // play failed, instead of trying to decode an error envelope as audio.
    let mut response = state
        .subsonic_response_builder
        .create_error(format, 70, "No playable source found for this track")
        .into_response();
    *response.status_mut() = StatusCode::NOT_FOUND;
    Ok(response)
}

/// The words other Subsonic apps show whoever played when no lossless copy came: the first
/// sentence of why, with no server paths.
fn lossless_failure_words(message: &str) -> String {
    let said = octo_core::common::acquisition_tracker::user_safe(Some(message))
        .unwrap_or_else(|| "no source had it".to_string());
    format!("Could not fetch a lossless copy: {said}")
}

/// Placement targets a lossless play needs for `target`.
fn play_targets(target: &AcquisitionTarget) -> TargetSet {
    match target {
        AcquisitionTarget::Shared => TargetSet::music_root(),
        AcquisitionTarget::Member(_) => TargetSet::both(),
    }
}

/// Whether an acquisition failure reports that its target folder is unavailable.
fn is_gate_closed_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.downcast_ref::<QueueGateClosed>().is_some()
            || cause.downcast_ref::<DownloadGateClosed>().is_some()
    })
}

/// Serves the play's stand-in immediately when the target folder is unavailable or the
/// acquisition parked on a closed folder. A gate wait is always fallback-eligible even when
/// `lossless_wait_timeout_seconds` is 0.
#[allow(clippy::too_many_arguments)]
async fn serve_gate_fallback(
    state: &AppState,
    call: &SubsonicCall,
    request: &StreamPlay,
    provider: &str,
    external_id: &str,
    id: &str,
    format: &str,
    allow_preview_fallback: bool,
    reason: &str,
) -> anyhow::Result<(Response, Option<HeardRecord>)> {
    info!(
        "Lossless wait ended early for {id} ({reason}); the stand-in plays while the folder is unavailable"
    );
    if let Some(served) = flac_stand_in(state, call, request, provider, external_id).await? {
        return Ok(served);
    }
    if allow_preview_fallback
        && let Some(preview) = direct_stream(state, call, request, provider, external_id, id).await?
    {
        return Ok(preview);
    }
    Ok((
        state
            .subsonic_response_builder
            .create_error(format, 70, &lossless_failure_words(reason))
            .into_response(),
        None,
    ))
}

enum AcquiredWait {
    Ready(String),
    GateClosed(String),
    Failed {
        message: String,
        timed_out: bool,
        unproven: bool,
    },
}

/// Waits for a queued acquisition and serves the file, with what the play heard. Wherever the
/// play would serve nothing lossless (a copy the gate could not prove, a bounded wait that ran
/// out, or an unavailable folder) the preview stands in as a whole FLAC file when possible, or
/// falls back to the preview stream so playback starts without hanging.
///
/// Abandoning the wait leaves the transfer running, so a client that gives up costs it nothing.
#[allow(clippy::too_many_arguments)]
async fn serve_acquired(
    state: &AppState,
    unlocked: &mut Unlocked,
    call: &SubsonicCall,
    request: &StreamPlay,
    caller: Option<&FamilyCaller>,
    target: &AcquisitionTarget,
    acquisition: Completion,
    provider: &str,
    external_id: &str,
    id: &str,
    format: &str,
    allow_preview_fallback: bool,
) -> anyhow::Result<(Response, Option<HeardRecord>)> {
    let play_cancel = GateCancel::none();
    let targets = play_targets(target);
    let mut play_wait = match state
        .placement_gate
        .play_check(unlocked, targets, &play_cancel)
        .await
    {
        PlayAnswer::Pass => None,
        PlayAnswer::Wait { line, .. } => {
            return serve_gate_fallback(
                state,
                call,
                request,
                provider,
                external_id,
                id,
                format,
                allow_preview_fallback,
                &line,
            )
            .await;
        }
        PlayAnswer::NotYet(wait) => Some(wait),
    };

    if let CompletionLevel::Parked { target: parked_on } = acquisition.level() {
        return serve_gate_fallback(
            state,
            call,
            request,
            provider,
            external_id,
            id,
            format,
            allow_preview_fallback,
            &format!("{parked_on} is unavailable"),
        )
        .await;
    }

    // Above 0, the wait is bounded and the preview stands in while the fetch keeps
    // running in the background; the next play of this id serves the landed file.
    let timeout = state
        .settings
        .current()
        .subsonic
        .lossless_wait_timeout_seconds
        .max(0);
    let fallback = allow_preview_fallback && timeout > 0;

    let level_signal = acquisition.level_signal();
    let (inner_unlocked, beside) = unlocked.beside();
    let outcome_fut = acquisition.wait_unlocked(inner_unlocked);
    tokio::pin!(outcome_fut);
    let deadline_fut = octo_gate_ticket::sleep("lossless-wait", Duration::from_secs(timeout as u64));
    tokio::pin!(deadline_fut);
    let mut play_wait_fut = play_wait.take().map(|wait| Box::pin(wait.answer(&play_cancel)));
    let mut parked_active = true;

    let waited = loop {
        let parked_fut = async {
            level_signal
                .wait_for_beside(&beside, |level| matches!(level, CompletionLevel::Parked { .. }))
                .await
        };
        tokio::pin!(parked_fut);

        tokio::select! {
            biased;
            outcome = &mut outcome_fut => {
                break match outcome {
                    Ok(path) => AcquiredWait::Ready(path),
                    Err(e) if is_gate_closed_error(&e) => AcquiredWait::GateClosed(e.to_string()),
                    Err(e) => AcquiredWait::Failed {
                        message: e.to_string(),
                        timed_out: false,
                        unproven: not_proven(&e),
                    },
                };
            }
            parked = &mut parked_fut, if parked_active => {
                match parked {
                    Ok(CompletionLevel::Parked { target: parked_on }) => {
                        break AcquiredWait::GateClosed(format!("{parked_on} is unavailable"));
                    }
                    Ok(CompletionLevel::Running) => {}
                    Err(_) => {
                        parked_active = false;
                    }
                }
            }
            resolved = async {
                match play_wait_fut.as_mut() {
                    Some(fut) => fut.await,
                    None => std::future::pending().await,
                }
            }, if play_wait_fut.is_some() => {
                play_wait_fut = None;
                match resolved {
                    PlayResolved::Pass => {}
                    PlayResolved::Wait { line, .. } => {
                        break AcquiredWait::GateClosed(line);
                    }
                    PlayResolved::Cancelled => {
                        break AcquiredWait::GateClosed("Placement check cancelled".to_string());
                    }
                }
            }
            _ = &mut deadline_fut, if fallback => {
                break AcquiredWait::Failed {
                    message: "The operation has timed out.".to_string(),
                    timed_out: true,
                    unproven: false,
                };
            }
        }
    };

    let path = match waited {
        AcquiredWait::Ready(path) => path,
        AcquiredWait::GateClosed(reason) => {
            return serve_gate_fallback(
                state,
                call,
                request,
                provider,
                external_id,
                id,
                format,
                allow_preview_fallback,
                &reason,
            )
            .await;
        }
        AcquiredWait::Failed {
            message,
            timed_out,
            unproven,
        } => {
            if fallback || unproven {
                let reason = if timed_out {
                    format!("timeout {timeout}s")
                } else {
                    message.clone()
                };
                info!(
                    "Lossless wait ended early for {id} ({reason}); the FLAC stand-in plays while the fetch continues"
                );
                if let Some(served) = flac_stand_in(state, call, request, provider, external_id).await? {
                    return Ok(served);
                }
                // The user opted into a bounded wait, trading the declared-lossless contract for
                // playback that starts; timeout 0 keeps the contract exact.
                if fallback
                    && let Some(preview) =
                        direct_stream(state, call, request, provider, external_id, id).await?
                {
                    return Ok(preview);
                }
            } else {
                // Never fall back to the lossy stream here. This session declared the id
                // lossless, so lossy bytes would be the same contract violation in reverse.
                warn!("Lossless acquisition failed for {id}: {message}");
            }
            return Ok((
                state
                    .subsonic_response_builder
                    .create_error(format, 70, &lossless_failure_words(&message))
                    .into_response(),
                None,
            ));
        }
    };

    if !Path::new(&path).is_file() {
        return Ok((
            state
                .subsonic_response_builder
                .create_error(format, 70, "Lossless copy is no longer on disk")
                .into_response(),
            None,
        ));
    }
    match outside_file(state, call, caller, &path).await {
        OutsideFile::Serve => {
            let heard = heard_file(
                state,
                call,
                provider,
                external_id,
                HeardSource::Acquired { path: path.clone() },
                &path,
            )
            .await;
            Ok((
                media_convert::serve_outside_file(state, call, external_id, &path)
                    .await
                    .map_err(anyhow::Error::new)?,
                heard,
            ))
        }
        OutsideFile::Relayed(response) => Ok((response, None)),
        OutsideFile::Withheld => {
            if let Some(preview) = direct_stream(state, call, request, provider, external_id, id).await? {
                return Ok(preview);
            }
            Ok((
                state
                    .subsonic_response_builder
                    .create_error(format, 70, "No playable source found for this track")
                    .into_response(),
                None,
            ))
        }
    }
}

/// Whether an acquisition ended because the gate could not prove the copy is what played.
fn not_proven(error: &anyhow::Error) -> bool {
    error.downcast_ref::<PlayOutcome>() == Some(&PlayOutcome::NotProven)
}

/// The song's preview as a whole FLAC file: its whole copy converted once into
/// `<preview copies>/flac/<video id>.flac` and served as a file, so a `Range` read gets its real
/// length and a seek works. The video is the play's own: a running play keeps the FLAC of the video
/// it started on, and a play's start from the first byte (or a look) takes a chosen version first.
/// A HEAD reads the built file's headers, or before it is built gets the type alone and builds
/// nothing; a play from the first byte builds it and is heard from that video. None when there is
/// no video or the file could not be made.
async fn flac_stand_in(
    state: &AppState,
    call: &SubsonicCall,
    request: &StreamPlay,
    provider: &str,
    external_id: &str,
) -> anyhow::Result<Option<(Response, Option<HeardRecord>)>> {
    // A client that asked for a format or a smaller copy gets it, made from the same video; the
    // stand-in is built as before when that copy cannot be had.
    if let Some(outside) = call.outside_ask().cloned()
        && !matches!(outside.ask.ask, Ask::None)
    {
        match media_convert::converted_stream(state, call, provider, external_id, true).await? {
            Funnel::Answer(response, heard) => return Ok(Some((response, heard))),
            Funnel::AsIs => {
                return direct_stream(state, call, request, provider, external_id, &outside.id).await;
            }
            Funnel::AsIsOpened(direct) => {
                return finish_direct_stream(state, call, provider, external_id, &outside.id, direct).await;
            }
            Funnel::Today => {}
        }
    }
    let registry = &state.external_id_registry;
    let range = call.header("Range");
    let (decision, pinned, confirmed) = stand_in_video(state, request, range.as_deref(), external_id);
    if call.method().as_str().eq_ignore_ascii_case("HEAD") {
        if let Some(built) = pinned
            .as_deref()
            .and_then(|video| state.preview_copies.built_flac(video))
        {
            let mut response = serve_file(call, &built.to_string_lossy()).await?;
            name_video(&mut response, pinned.as_deref());
            let seconds = crate::services::fingerprint::heard_length::served_seconds(
                registry,
                external_id,
                None,
                pinned.as_deref(),
            );
            set_duration_headers(response.headers_mut(), seconds);
            return Ok(Some((response, None)));
        }
        let mut response = Response::new(Body::empty());
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, HeaderValue::from_static("audio/flac"));
        response
            .headers_mut()
            .insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        return Ok(Some((response, None)));
    }
    let (video, total, opened) = match pinned {
        Some(video) => (video, confirmed, None),
        None => {
            // Nothing pinned yet: open the stream once and reuse it to seed the preview copy
            // instead of probing bytes=0-1 and reopening a second stream.
            let probe = state
                .download_service
                .get_direct_stream(provider, external_id, None, None, &CancellationToken::new())
                .await?;
            let Some(probe) = probe else {
                return Ok(None);
            };
            let total = played_size(
                probe.status_code,
                probe.content_length,
                probe.content_range.as_deref(),
            );
            let Some(video) = probe.video_id.clone() else {
                return Ok(None);
            };
            let seeded = whole_preview_of(probe);
            (video, total, seeded)
        }
    };
    let Some(flac) = state
        .preview_copies
        .flac_stand_in_with(&video, total, opened)
        .await
    else {
        warn!("No FLAC stand-in could be made of {video}");
        return Ok(None);
    };
    // A play that starts here keeps this video's FLAC for its later requests.
    if matches!(decision, PlayStart::Start { .. }) {
        registry.note_play(external_id);
        registry.bind_play(external_id, request, &video);
        // The shim never sees this play: Octo asks the measurement itself, for this player, and
        // the completion reaches this song through the video.
        state.stream_size_warmer.note_interest(&video, external_id, true);
        if let Some(who) = heard_by_whom(state, call).await {
            let player = ListeningPlays::player_key(&who, call.address, call.param("c"));
            state.stream_size_warmer.ask_loudness_for(
                &player,
                LoudnessClass::Play,
                &[external_id.to_string()],
            );
        }
        if let Some(total) = total {
            registry.confirm_play_size(external_id, request, total);
        }
    }
    let mut heard = None;
    if let Some(user) = heard_by_whom(state, call).await
        && let Some((size, content_type)) = state.preview_copies.copy_facts(&video)
    {
        let record = keep_heard(
            state,
            call,
            external_id,
            &user,
            HeardSource::Video {
                id: video.clone(),
                size: Some(size),
                content_type,
                itag: None,
            },
            registry.video_seconds_of(external_id, &video),
        );
        if let Some(copy) = state.preview_copies.copy_path_of(&video, Some(size), None) {
            state.heard_samples.sample_file(
                copy,
                Capture {
                    external_id: external_id.to_string(),
                    user: user.clone(),
                    record: record.clone(),
                    limit: 0,
                    total: Some(size),
                    song_seconds: heard_capture_seconds(state, external_id, &record),
                    class: sample_class(state, provider, external_id, &user),
                },
            );
        }
        heard = Some(record);
    }
    let mut response = serve_file(call, &flac.to_string_lossy()).await?;
    name_video(&mut response, Some(&video));
    let seconds =
        crate::services::fingerprint::heard_length::served_seconds(registry, external_id, None, Some(&video));
    set_duration_headers(response.headers_mut(), seconds);
    Ok(Some((response, heard)))
}

/// Which video the FLAC stand-in answers one request with, by the one play-start rule: a running
/// play (or a look at the song) keeps its binding's video and that video's size; a play's start
/// from the first byte, and a look, first take a chosen version (the video it leaves loses its
/// whole copy when no other song pins it). Anything else gets the song's pin, with its confirmed
/// size while the song plays that very video. Answers the request's place in its play too.
pub(crate) fn stand_in_video(
    state: &AppState,
    request: &StreamPlay,
    range: Option<&str>,
    external_id: &str,
) -> (PlayStart, Option<String>, Option<u64>) {
    let registry = &state.external_id_registry;
    let binding = registry.bound_play(external_id, request);
    let decision = play_start(request, range, binding.as_ref());
    let routing = registry.resolve_song(external_id, false);
    if matches!(decision, PlayStart::Start { switch: true } | PlayStart::Peek)
        && let Some(routing) = &routing
        && let Some(left) = registry.apply_choice_at_start(routing)
    {
        state.preview_copies.drop_copy_background(&left);
    }
    let bound = match decision {
        PlayStart::Continue | PlayStart::Peek => binding,
        PlayStart::Start { .. } => None,
    };
    match bound {
        Some(bound) => (decision, Some(bound.video), bound.size),
        None => {
            let pinned = routing
                .as_ref()
                .and_then(|routing| routing.snapshot().pinned_stream().map(str::to_string))
                .filter(|video| !video.trim().is_empty());
            let confirmed = registry
                .song_stream_facts(external_id)
                .filter(|facts| facts.size_confirmed)
                .and_then(|facts| facts.size);
            (decision, pinned, confirmed)
        }
    }
}

/// What Octo does with a file it holds for an outside song, for one caller.
enum OutsideFile {
    /// Send the file, as with Family off.
    Serve,
    /// The library copy, relayed from Navidrome with the caller's quality.
    Relayed(Response),
    /// Not for this caller as a file: play the song from its source instead.
    Withheld,
}

/// Whether to send a file Octo holds for an outside song. With Family on, a file in another
/// member's own library (or the family pool) is never sent, and when the caller's audio has a
/// ceiling the library copy is relayed with it instead, so no file goes out above it. A file
/// the library index does not know yet cannot be relayed, so it is withheld then.
async fn outside_file(
    state: &AppState,
    call: &SubsonicCall,
    caller: Option<&FamilyCaller>,
    path: &str,
) -> OutsideFile {
    let inputs = stream_inputs(state, call, caller, "", None);
    match state
        .held_files()
        .scope_of(&inputs, call.param("id"), &Candidate::at(path))
    {
        Held::RelayedAtCeiling { library_id, .. } => {
            let Some(caller) = caller else {
                return OutsideFile::Serve;
            };
            let mut parameters = call.parameters.clone();
            parameters.insert("id".into(), library_id);
            let offline = call
                .header("X-Octo-Purpose")
                .is_some_and(|purpose| purpose.trim().eq_ignore_ascii_case("offline"));
            audio_gate::rewrite_parameters(caller, "stream", &mut parameters, inputs.client, offline);
            OutsideFile::Relayed(call.proxy.relay_stream(&parameters).await)
        }
        Held::Withheld => OutsideFile::Withheld,
        Held::File { .. } | Held::None => OutsideFile::Serve,
    }
}

/// Proxy the lossy preview straight from the CDN, with what it played: a play from the first
/// byte keeps the video as what the listener heard and takes its sample from the bytes on their
/// way. The answer names its video (`X-Octo-Video`). `None` when no source resolved; while
/// YouTube rate-limits the server the answer is [`rate_limited_answer`]'s 429, never 503, and
/// while YouTube blocks it [`web_blocked_answer`]'s 404.
async fn direct_stream(
    state: &AppState,
    call: &SubsonicCall,
    request: &StreamPlay,
    provider: &str,
    external_id: &str,
    id: &str,
) -> anyhow::Result<Option<(Response, Option<HeardRecord>)>> {
    // A client that asked for a format or a smaller copy is answered first, before the range
    // check below, which reads the source's size, not the copy's.
    let preopened = match media_convert::converted_stream(state, call, provider, external_id, false).await? {
        Funnel::Answer(response, heard) => return Ok(Some((response, heard))),
        Funnel::AsIsOpened(direct) => Some(direct),
        Funnel::AsIs | Funnel::Today => None,
    };
    if let Some(direct) = preopened {
        return finish_direct_stream(state, call, provider, external_id, id, direct).await;
    }
    // Forward the client's Range header up the chain so the shim can
    // ask googlevideo for the requested byte range and we can return
    // a proper 206. iOS Subsonic clients refuse to play non-FLAC
    // audio without working byte-range support: our prior 200/none
    // response was what was making Arpeggi/Narjo silently drop
    // every external song from the queue.
    let range_header = call.header("Range");

    // A range that starts past the end of a stream whose size a play confirmed is refused here,
    // the way a file would refuse it, so a player probing the end learns the length without a
    // relay. A play bound to its video is held to that video's size; any other request to the
    // song's own, while the song plays its video. A size a lookup only reported is not refused on.
    let binding = state.external_id_registry.bound_play(external_id, request);
    let bound_size = match play_start(request, range_header.as_deref(), binding.as_ref()) {
        PlayStart::Continue | PlayStart::Peek => binding.map(|bound| bound.size),
        PlayStart::Start { .. } => None,
    };
    let confirmed = match bound_size {
        Some(size) => size,
        None => state
            .external_id_registry
            .song_stream_facts(external_id)
            .filter(|facts| facts.size_confirmed)
            .and_then(|facts| facts.size),
    };
    if let Some(size) = confirmed
        && let Some(range) = range_header.as_deref()
        && matches!(parse_range(range, size), RangeOutcome::Unsatisfiable)
    {
        return Ok(Some((range_not_satisfiable(size), None)));
    }

    let direct = match state
        .download_service
        .open_direct_stream(
            provider,
            external_id,
            range_header.as_deref(),
            Some(request),
            &CancellationToken::new(),
        )
        .await?
    {
        DirectStream::Opened(direct) => direct,
        DirectStream::RateLimited { retry_after } => {
            warn!("YouTube rate-limits the server: {id} is answered 429, try again in {retry_after} s");
            return Ok(Some((rate_limited_answer(state, call, retry_after), None)));
        }
        DirectStream::Blocked => {
            warn!("YouTube blocks the server: {id} is answered 404 and skipped");
            return Ok(Some((web_blocked_answer(state, call), None)));
        }
        DirectStream::Unplayable => return Ok(None),
    };
    finish_direct_stream(state, call, provider, external_id, id, direct).await
}

async fn finish_direct_stream(
    state: &AppState,
    call: &SubsonicCall,
    provider: &str,
    external_id: &str,
    id: &str,
    direct: DirectStreamInfo,
) -> anyhow::Result<Option<(Response, Option<HeardRecord>)>> {
    info!(
        "Direct streaming track {id} ({}, status={})",
        direct.quality.as_deref().unwrap_or(""),
        direct.status_code
    );
    // The shim measures a played song's loudness while it plays; its completion reaches this
    // song's routing through the video it played. Play binding, LiveGuard, note_play and
    // finish_play were already applied inside `get_direct_stream(..., Some(request), ...)`.
    let played = matches!(direct.status_code, 200 | 206);
    if played && let Some(video) = direct.video_id.as_deref() {
        // The shim measures a video it streams, so every answered request wakes the feed for it.
        state.stream_size_warmer.note_interest(video, external_id, true);
    }

    // What played, for the listener: the video and its sample, taken from the bytes on their way.
    let mut body = direct.audio_stream;
    let mut heard = None;
    if played
        && let Some(video) = direct.video_id.clone()
        && let Some(user) = heard_by_whom(state, call).await
    {
        let size = played_size(
            direct.status_code,
            direct.content_length,
            direct.content_range.as_deref(),
        );
        let source = HeardSource::Video {
            id: video,
            size,
            content_type: direct.content_type.clone(),
            itag: direct.itag,
        };
        let record = keep_heard(state, call, external_id, &user, source, direct.seconds);
        let song = heard_capture_seconds(state, external_id, &record);
        let extension = if direct.content_type.contains("webm") {
            "webm"
        } else {
            "m4a"
        };
        body = state.heard_samples.capture(
            body,
            Capture {
                external_id: external_id.to_string(),
                user: user.clone(),
                record: record.clone(),
                limit: sample_cap(size, song),
                total: size,
                song_seconds: song,
                class: sample_class(state, provider, external_id, &user),
            },
            extension,
        );
        state.heard_samples.stream_ok();
        heard = Some(record);
    }

    let fallback_seconds = direct.seconds.or_else(|| {
        crate::services::fingerprint::heard_length::served_seconds(
            &state.external_id_registry,
            external_id,
            None,
            direct.video_id.as_deref(),
        )
    });
    // Manual stream copy: the network stream isn't seekable, so the upstream's status code +
    // Content-Range are forwarded verbatim and the bytes copied to the response body.
    let direct = DirectStreamInfo {
        audio_stream: body,
        seconds: fallback_seconds,
        ..direct
    };
    Ok(Some((stream_response(direct), heard)))
}

/// Converts a full (HTTP 200, known positive length) [`DirectStreamInfo`] into a [`WholePreview`]
/// so `PreviewCopies` can seed a fill without opening a duplicate stream to the shim.
pub(super) fn whole_preview_of(
    direct: DirectStreamInfo,
) -> Option<crate::services::prefetch::preview_copies::WholePreview> {
    if direct.status_code != 200 {
        return None;
    }
    let total = direct.content_length.filter(|&n| n > 0)?;
    let length = direct.seconds.filter(|&s| s > 0).map_or_else(
        crate::services::prefetch::preview_copies::CopyLength::default,
        |s| crate::services::prefetch::preview_copies::CopyLength {
            seconds: Some(s),
            from: Some(octo_core::soulseek::SecondsFrom::Stream),
            itag: direct.itag.map(|i| i.to_string()),
        },
    );
    Some(crate::services::prefetch::preview_copies::WholePreview {
        content_type: direct.content_type,
        total,
        length,
        body: direct.audio_stream,
    })
}

/// The duration headers of a library song's answer. Octo's own server (`X-Octo-Stream-Mode`) says
/// what it measured, or nothing when it does not know, so nothing is added to its answer.
/// Navidrome's `X-Content-Duration` is kept to the millisecond; the listed whole seconds stand in
/// only where Navidrome says nothing.
fn set_library_duration_headers(headers: &mut HeaderMap, listed: impl FnOnce() -> Option<i32>) {
    if headers.contains_key("x-octo-stream-mode") {
        return;
    }
    let said = headers
        .get("x-content-duration")
        .and_then(|value| value.to_str().ok())
        .and_then(|text| text.trim().parse::<f64>().ok())
        .filter(|seconds| seconds.is_finite() && *seconds > 0.0);
    let Some(seconds) = said else {
        return set_duration_headers(headers, listed());
    };
    let ms_name = HeaderName::from_static("x-octo-duration-ms");
    if !headers.contains_key(&ms_name) {
        headers.insert(ms_name, HeaderValue::from((seconds * 1_000.0).round() as u64));
    }
    set_duration_headers(headers, Some(seconds.round() as i32));
}

/// Adds truthful duration headers (`X-Octo-Duration-Ms`, `X-Content-Duration`, `X-Octo-Seconds`)
/// when a positive track duration in seconds is known, without overwriting upstream values.
pub(super) fn set_duration_headers(headers: &mut HeaderMap, seconds: Option<i32>) {
    let Some(seconds) = seconds.filter(|&s| s > 0) else {
        return;
    };
    let ms = u64::from(seconds as u32) * 1000;
    let ms_name = HeaderName::from_static("x-octo-duration-ms");
    if !headers.contains_key(&ms_name) {
        headers.insert(ms_name, HeaderValue::from(ms));
    }
    let content_name = HeaderName::from_static("x-content-duration");
    if !headers.contains_key(&content_name) {
        headers.insert(content_name, HeaderValue::from(seconds));
    }
    let sec_name = HeaderName::from_static("x-octo-seconds");
    if !headers.contains_key(&sec_name) {
        headers.insert(sec_name, HeaderValue::from(seconds));
    }
}

/// A stream's answer as it came: its status, length, type and range, `Accept-Ranges`, the video
/// it was made from (`X-Octo-Video`), and its known duration headers.
pub(super) fn stream_response(direct: DirectStreamInfo) -> Response {
    let mut response = Response::new(Body::from_stream(direct.audio_stream));
    *response.status_mut() = StatusCode::from_u16(direct.status_code).unwrap_or(StatusCode::OK);
    name_video(&mut response, direct.video_id.as_deref());
    let headers = response.headers_mut();
    if let Some(length) = direct.content_length {
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from(length));
    }
    if let Ok(content_type) = HeaderValue::from_str(&direct.content_type) {
        headers.insert(header::CONTENT_TYPE, content_type);
    }
    let ranges = if direct.content_length.is_some() {
        "bytes"
    } else {
        "none"
    };
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static(ranges));
    if let Some(range) = direct.content_range.filter(|r| !r.is_empty())
        && let Ok(range) = HeaderValue::from_str(&range)
    {
        headers.insert(header::CONTENT_RANGE, range);
    }
    set_duration_headers(headers, direct.seconds);
    response
}

/// 416 with `Content-Range: bytes */<size>`, as a file past its end answers.
fn range_not_satisfiable(size: u64) -> Response {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
    let headers = response.headers_mut();
    if let Ok(range) = HeaderValue::from_str(&format!("bytes */{size}")) {
        headers.insert(header::CONTENT_RANGE, range);
    }
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from_static("0"));
    response
}

/// 429 with `Retry-After` and the Subsonic error (code 0), for a song from the web while YouTube
/// rate-limits the server: the player waits that long before it plays from the web again.
fn rate_limited_answer(state: &AppState, call: &SubsonicCall, retry_after: u64) -> Response {
    let mut response = state
        .subsonic_response_builder
        .create_error(
            &call.format(),
            0,
            "Too many songs from the web right now. Try again in a few minutes.",
        )
        .into_response();
    *response.status_mut() = StatusCode::TOO_MANY_REQUESTS;
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from(retry_after));
    response
}

/// 404 with the Subsonic error (code 70) saying songs from the web are blocked, for a song from
/// the web while YouTube blocks the server: the player skips it, as any song with no playable
/// source.
fn web_blocked_answer(state: &AppState, call: &SubsonicCall) -> Response {
    let mut response = state
        .subsonic_response_builder
        .create_error(
            &call.format(),
            70,
            "Songs from the web are blocked on this server right now.",
        )
        .into_response();
    *response.status_mut() = StatusCode::NOT_FOUND;
    response
}

/// The file, typed by its extension, with single-range support and no ETag or Last-Modified. The
/// file counts as streamed until the body is dropped, and its tag bytes are read under the file's
/// shared lock, so a tag write in place waits for the response.
pub(crate) async fn serve_file(call: &SubsonicCall, path: &str) -> Result<Response, AppError> {
    let file = tokio::fs::File::open(path).await?;
    let key = FileKey::of_path(Path::new(path), &file.metadata().await?);
    // Counted before the length is read, so a write that resizes the file in place either waits
    // for this response or has already finished.
    let stream = streams().begin(key);
    let length = {
        let _held = file_locks().shared(key).await;
        file.metadata().await?.len()
    };
    let Some(asked) = asked_range(call, length) else {
        return Ok(range_not_satisfiable(length));
    };
    let body = guarded_range(
        file,
        key,
        stream,
        asked.from,
        asked.from + asked.count,
        length,
        suffix_of(Path::new(path)),
    )
    .await?;
    Ok(ranged_response(
        Body::from_stream(body),
        asked,
        content_type_for_file(path),
    ))
}

/// An opened file of `length` bytes as `content_type`, with single-range support and no ETag or
/// Last-Modified.
pub(super) async fn serve_handle(
    call: &SubsonicCall,
    mut file: tokio::fs::File,
    length: u64,
    content_type: &str,
) -> Result<Response, AppError> {
    let Some(asked) = asked_range(call, length) else {
        return Ok(range_not_satisfiable(length));
    };
    if asked.from > 0 {
        file.seek(SeekFrom::Start(asked.from)).await?;
    }
    let body = Body::from_stream(ReaderStream::with_capacity(file.take(asked.count), 64 * 1024));
    Ok(ranged_response(body, asked, content_type))
}

/// The bytes a request asks of a file.
struct Asked {
    status: StatusCode,
    from: u64,
    count: u64,
    content_range: Option<String>,
}

/// The single range a request asks of a file of `length` bytes; `None` for one the file cannot
/// give.
fn asked_range(call: &SubsonicCall, length: u64) -> Option<Asked> {
    // An If-Range the file cannot be checked against (it has no validators) sends it whole.
    let range = call
        .headers()
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .filter(|_| !call.headers().contains_key(header::IF_RANGE))
        .map(|v| parse_range(v, length))
        .unwrap_or(RangeOutcome::Whole);
    match range {
        RangeOutcome::Whole => Some(Asked {
            status: StatusCode::OK,
            from: 0,
            count: length,
            content_range: None,
        }),
        RangeOutcome::Partial(from, to) => Some(Asked {
            status: StatusCode::PARTIAL_CONTENT,
            from,
            count: to - from + 1,
            content_range: Some(format!("bytes {from}-{to}/{length}")),
        }),
        RangeOutcome::Unsatisfiable => None,
    }
}

/// `body` as the answer to `asked`, typed `content_type`.
fn ranged_response(body: Body, asked: Asked, content_type: &str) -> Response {
    let mut response = Response::new(body);
    *response.status_mut() = asked.status;
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(asked.count));
    let content_type =
        HeaderValue::from_str(content_type).unwrap_or(HeaderValue::from_static("application/octet-stream"));
    headers.insert(header::CONTENT_TYPE, content_type);
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if let Some(range) = asked.content_range.and_then(|r| HeaderValue::from_str(&r).ok()) {
        headers.insert(header::CONTENT_RANGE, range);
    }
    response
}

/// `GetContentType`: the audio type of a file by its extension; `application/octet-stream` for
/// one it does not know.
pub(crate) fn content_type_for_file(path: &str) -> &'static str {
    let extension = Path::new(path)
        .extension()
        .map(|e| dotnet::to_lower_invariant(&e.to_string_lossy()))
        .unwrap_or_default();
    match extension.as_str() {
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "m4a" | "mp4" | "m4b" | "alac" => "audio/mp4",
        "wma" => "audio/x-ms-wma",
        "mka" => "audio/x-matroska",
        "mpc" => "audio/x-musepack",
        "dsf" => "audio/x-dsf",
        "shn" => "audio/x-shn",
        "tak" => "audio/tak",
        "wav" => "audio/wav",
        "aac" => "audio/aac",
        "aiff" | "aif" => "audio/aiff",
        "webm" => "audio/webm",
        "wv" => "audio/x-wavpack",
        "ape" => "audio/x-monkeys-audio",
        "caf" => "audio/x-caf",
        _ => "application/octet-stream",
    }
}

// ---------------------------------------------------------------------------------------
// getCoverArt
// ---------------------------------------------------------------------------------------

/// Proxies external covers. Uses type from ID to determine which API to call.
/// Format: ext-{provider}-{type}-{id} (e.g., ext-deezer-artist-259, ext-deezer-album-96126)
pub async fn get_cover_art(State(state): State<AppState>, req: Request) -> AppResult {
    let call = match SubsonicCall::read(&state, req).await {
        Ok(call) => call,
        Err(response) => return Ok(response),
    };
    let id = without_navidrome_kind(&state, call.param("id"));

    if is_blank(&id) {
        return Ok(problem(StatusCode::NOT_FOUND));
    }

    // Stable, cached Octo-branded station artwork. Deliberately static: playlist
    // requests never perform a live cover mosaic build.
    if id.eq_ignore_ascii_case("octo-radio") {
        return Ok(serve_placeholder(&state, true).await);
    }

    // Review and Duplicates: Octo's painted cover with the notice's glyph, picked by the
    // notice's title. getPlaylists hands these ids out for the listener's notice playlists.
    if let Some(kind) = id
        .strip_prefix(super::playlists::NOTICE_COVER_PREFIX)
        .and_then(super::playlists::notice_kind)
    {
        let title = state.settings.current().library_actions.notice_title(kind);
        let glyph = match kind {
            NoticeKind::Review => CoverGlyph::Magnifier,
            NoticeKind::Duplicates => CoverGlyph::Copies,
        };
        let service = Arc::clone(&state.cover_art_service);
        let size = requested_cover_size(&call);
        let bytes = tokio::task::spawn_blocking(move || {
            service.get_glyph_cover(&title, list_kinds::NOTICE, glyph, size)
        })
        .await
        .unwrap_or_default();
        if bytes.is_empty() {
            return Ok(serve_placeholder(&state, false).await);
        }
        return Ok(file(bytes, "image/jpeg"));
    }

    // Generated radio IDs already resolve through the per-user state store,
    // so station artwork follows the current station name without creating
    // a parallel metadata record or exposing that name in the cover ID.
    let owner = cover_owner(&state, &call, &id).await;
    if let Some(station) = state.last_fm_radio_state.find_station(&owner, &id) {
        let seeds = station_cover_seeds(&state, &station);
        let list = ListCover {
            name: station.name.clone(),
            label: station_cover_label(&station),
            kind: list_kinds::RADIO.to_string(),
            seeds: Some(Arc::new(move || {
                let seeds = seeds.clone();
                async move { Ok(seeds) }.boxed()
            })),
            song_count: Some(i32::try_from(station.tracks.len()).unwrap_or(i32::MAX)),
            cover_title: None,
            glyph: None,
        };
        let bytes = state
            .cover_art_service
            .get_list_cover(&list, requested_cover_size(&call))
            .await;
        return Ok(file(bytes, "image/jpeg"));
    }

    // A made list's cover id (Liked Songs, a mix or a chart list) is its list id, then `_` and
    // a tag naming the picture as drawn.
    let list_id = match id.split_once('_') {
        Some((list, _)) if list.starts_with("og") => list,
        _ => id.as_str(),
    };

    // Liked Songs: Octo's painted cover with a heart, picked by its name.
    let cover_user = owner.clone();
    if !cover_user.is_empty() && list_id == state.generated_playlists.liked_id(&cover_user) {
        let name = state
            .settings
            .current()
            .generated_playlists
            .effective_liked_songs_name();
        let service = Arc::clone(&state.cover_art_service);
        let size = requested_cover_size(&call);
        let bytes = tokio::task::spawn_blocking(move || {
            service.get_glyph_cover(&name, list_kinds::LIKED, CoverGlyph::Heart, size)
        })
        .await
        .unwrap_or_default();
        if bytes.is_empty() {
            return Ok(serve_placeholder(&state, false).await);
        }
        return Ok(file(bytes, "image/jpeg"));
    }

    // A mix is the listener's own library, so its cover carries no Octo mark: the logo says
    // where a result came from, and this came from them.
    if let Some(mix) = state.generated_playlists.find(&cover_user, list_id) {
        let song_count = state
            .generated_playlists
            .drawn(&cover_user, &mix)
            .map(|songs| i32::try_from(songs.len()).unwrap_or(i32::MAX));
        let seeds_state = state.clone();
        let seeds_proxy = call.proxy.clone();
        let parameters = call.parameters.clone();
        let seeds_mix = mix.clone();
        let list = ListCover {
            name: mix.name.clone(),
            label: Some(mix.label.clone()),
            kind: list_kinds::MIX.to_string(),
            seeds: Some(Arc::new(move || {
                let state = seeds_state.clone();
                let proxy = seeds_proxy.clone();
                let parameters = parameters.clone();
                let mix = seeds_mix.clone();
                let user = cover_user.clone();
                async move { Ok(mix_cover_seeds(&state, &proxy, &user, &mix, &parameters).await) }.boxed()
            })),
            song_count,
            cover_title: None,
            glyph: None,
        };
        let bytes = state
            .cover_art_service
            .get_list_cover(&list, requested_cover_size(&call))
            .await;
        return Ok(file(bytes, "image/jpeg"));
    }

    // A chart list's cover, drawn like a mix's from its first songs' covers. It is only ever
    // drawn from a list already made: drawing it never makes one.
    if let Some(chart) = state.chart_playlists.cover(&owner, list_id) {
        let song_count = Some(i32::try_from(chart.entries.len()).unwrap_or(i32::MAX));
        let kind = match octo_core::charts::chart_settings::kind(&chart.chart) {
            Some(octo_core::charts::chart_settings::ChartKind::NewSongs) => list_kinds::NEW_SONGS,
            Some(octo_core::charts::chart_settings::ChartKind::Trending) => list_kinds::TRENDING,
            _ => list_kinds::CHART,
        };
        let seeds = chart_cover_seeds(&state, &call.proxy, &chart, &call.parameters);
        let list = ListCover {
            name: chart.name.clone(),
            label: None,
            kind: kind.to_string(),
            seeds: Some(Arc::new(move || {
                let seeds = seeds.clone();
                async move { Ok(seeds) }.boxed()
            })),
            song_count,
            cover_title: chart_cover_words(&chart.chart, chart.country.as_deref(), &chart.name),
            glyph: None,
        };
        let bytes = state
            .cover_art_service
            .get_list_cover(&list, requested_cover_size(&call))
            .await;
        return Ok(file(bytes, "image/jpeg"));
    }

    // Playlist covers haven't changed: keep the existing path.
    if playlist_id_helper::is_external_playlist(Some(&id)) {
        return Ok(match external_playlist_cover(&state, &id).await {
            Ok(Some(response)) => response,
            Ok(None) => serve_placeholder(&state, true).await,
            Err(e) => {
                error!("Error getting playlist cover art for {id}: {e:#}");
                serve_placeholder(&state, true).await
            }
        });
    }

    // Registry-backed id (song / album / artist). Resolve to artist+title via the
    // registry and look the cover up on iTunes. Watermark with the Octo logo so
    // radio-sourced art is visually distinct from local-library art.
    // The Octo app marks songs outside the library itself, so its covers come back
    // plain, and a missing one is a 404 it draws its own empty tile for. Every other
    // client keeps the badge, the only sign it gets that a song came from Octo's search.
    // With the badge turned off, every client gets the plain picture; a missing cover is still
    // the drawn placeholder for apps that do not draw their own.
    let plain = wants_plain_cover(&call);
    let unbadged = plain || !state.settings.current().subsonic.cover_badge;
    let badged_key = state.cover_art_service.badged_key(&id);
    if state.external_id_registry.lookup_quiet(&id).is_none()
        && let Ok(Some(ext)) = state.user_data.get_external_track(&id).await
        && ext.bound_song_id.is_none()
    {
        let _ = state
            .external_id_registry
            .register(crate::services::library_server::routing_for_external_track(&ext));
    }
    if !state.settings.current().subsonic.outside_music.shows_outside()
        && crate::middleware::outside_off::is_outside_id(&state, &id)
    {
        return Ok(crate::services::family::audio_gate::subsonic_refusal(
            &state,
            &call.parameters,
            70,
            crate::services::outside_music::OUTSIDE_OFF,
        ));
    }
    if let Some(routing) = state.external_id_registry.lookup_quiet(&id) {
        if !unbadged && let Some(kept) = state.cover_art_service.kept_badged(&badged_key) {
            return Ok(file(kept, "image/jpeg"));
        }
        let raw = state.cover_art_aggregator.get_cover(&routing, false).await;
        let Some(raw) = raw else {
            debug!(
                "cover art all-source miss for {:?} '{} - {}/{}', serving placeholder",
                routing.kind,
                routing.artist.as_deref().unwrap_or(""),
                routing.title.as_deref().unwrap_or(""),
                routing.album.as_deref().unwrap_or("")
            );
            return Ok(missing_cover(&state, plain).await);
        };
        let watermarked = if unbadged {
            raw.to_vec()
        } else {
            match badge(&state, raw.to_vec()).await {
                Some(badged) => {
                    state.cover_art_service.keep_badged(badged_key, &badged);
                    badged
                }
                None => raw.to_vec(),
            }
        };
        return Ok(file(watermarked, "image/jpeg"));
    }

    // Legacy "ext-album-{hash}" / "ext-artist-{hash}" ids that pre-date the
    // registry. We can't reverse-resolve them, but returning a 404 makes
    // Arpeggio drop the song, so serve the Octo placeholder instead.
    if dotnet::starts_with_ignore_case(&id, "ext-album-")
        || dotnet::starts_with_ignore_case(&id, "ext-artist-")
    {
        return Ok(missing_cover(&state, plain).await);
    }

    // Existing ext-{provider}-{type}-{id} path (Deezer/Tidal-era, kept for
    // compatibility with any in-flight clients).
    let (is_external, cover_provider, kind, cover_external_id) = state.local_library.parse_external_id(&id);
    if is_external {
        if !unbadged && let Some(kept) = state.cover_art_service.kept_badged(&badged_key) {
            return Ok(file(kept, "image/jpeg"));
        }
        let provider = cover_provider.unwrap_or_default();
        let external_id = cover_external_id.unwrap_or_default();
        let metadata = &state.music_metadata;
        let cover_url = match kind.as_deref() {
            Some("artist") => metadata
                .get_artist(&provider, &external_id)
                .await
                .and_then(|a| a.image_url),
            Some("album") => metadata
                .get_album(&provider, &external_id)
                .await
                .and_then(|a| a.cover_art_url),
            _ => match metadata
                .get_song(&provider, &external_id)
                .await
                .and_then(|s| s.cover_art_url)
            {
                Some(url) => Some(url),
                None => metadata
                    .get_album(&provider, &external_id)
                    .await
                    .and_then(|a| a.cover_art_url),
            },
        };

        if let Some(cover_url) = cover_url {
            // Not caught: a failed fetch reached the global handler.
            let response = state.http.get(&cover_url).send().await?;
            if response.status().is_success() {
                let image_bytes = response.bytes().await?.to_vec();
                let watermarked = if unbadged {
                    image_bytes
                } else {
                    match badge(&state, image_bytes.clone()).await {
                        Some(badged) => {
                            state.cover_art_service.keep_badged(badged_key, &badged);
                            badged
                        }
                        None => image_bytes,
                    }
                };
                return Ok(file(watermarked, "image/jpeg"));
            }
        }
        return Ok(missing_cover(&state, plain).await);
    }

    // Local library: in Octo mode, use the local cover cache (with full `Last-Modified`, `ETag`,
    // and `If-None-Match` 304 support) for sized requests, falling back to `LibraryServer` for
    // unsized/square/uncached requests and an undated stand-in when artwork is missing.
    if state.settings.startup_mode().mode() == octo_core::settings::ServerMode::Octo {
        match cached_library_cover(&state, &call, &id).await {
            Ok(picture) => return Ok(cached_cover_response(&call.incoming.headers, &picture)),
            Err(NotKept::Unreachable) => return Ok(serve_placeholder(&state, false).await),
            Err(NotKept::Ask) => {}
        }
        if let Some(response) = call.proxy.relay_cover_art(&call.parameters).await {
            return Ok(response);
        }
        return Ok(serve_placeholder(&state, false).await);
    }

    // Local library: from the cover cache when it can answer, else proxied to Navidrome
    // unchanged.
    match cached_library_cover(&state, &call, &id).await {
        Ok(picture) => return Ok(file(picture.bytes.as_ref().clone(), picture.content_type)),
        Err(NotKept::Unreachable) => return Ok(serve_placeholder(&state, false).await),
        Err(NotKept::Ask) => {}
    }
    match call.proxy.relay("rest/getCoverArt", &call.parameters).await {
        Ok(result) => Ok(file(
            result.body,
            result.content_type.as_deref().unwrap_or("image/jpeg"),
        )),
        Err(e) => {
            // Unbranded on purpose. This is the user's own file; stamping the Octo
            // logo on it makes Octo look like it is claiming a track the user
            // already owned. Reading embedded art off a cloud-backed mount can take
            // seconds cold, so this path is reached by ordinary slowness, not just
            // by missing art: all the more reason not to brand it.
            debug!("cover art relay failed for local id {id}: {e}");
            Ok(serve_placeholder(&state, false).await)
        }
    }
}

/// Navidrome's own web UI writes the kind before every cover id itself (`mf-` song, `al-`
/// album, `ar-` artist, `pl-` playlist), whatever id the answer carried. An outside id under
/// one of them is looked up bare; any other id keeps its prefix, which Navidrome reads.
fn without_navidrome_kind(state: &AppState, id: &str) -> String {
    const KINDS: [&str; 4] = ["mf-", "al-", "ar-", "pl-"];
    let known = |bare: &str| {
        state.external_id_registry.knows(bare)
            || playlist_id_helper::is_external_playlist(Some(bare))
            || dotnet::starts_with_ignore_case(bare, "ext-")
    };
    for kind in KINDS {
        let Some(bare) = id.strip_prefix(kind) else {
            continue;
        };
        if known(bare) {
            return bare.to_string();
        }
        if let Some((base, _)) = bare.rsplit_once('_')
            && known(base)
        {
            return base.to_string();
        }
    }
    id.to_string()
}

/// Whose generated covers a cover request asks for: `u` when sent, else, for a station or
/// made-list id only, the API key's owner once Navidrome accepts the key. A refused or unsigned
/// request never asks for the key's owner, and any other id has no owner.
async fn cover_owner(state: &AppState, call: &SubsonicCall, id: &str) -> String {
    let named = call.param("u");
    if !named.is_empty() {
        return named.to_string();
    }
    if !(id.starts_with("or") || id.starts_with("og")) || call.param("apiKey").is_empty() {
        return String::new();
    }
    let credential = SubsonicCredential::from(&call.parameters);
    match state
        .credential_check
        .check(credential.as_ref(), &call.proxy)
        .await
    {
        Ok(CredentialVerdict::Accepted) => super::caller_checks::listener_name(state, call).await,
        _ => String::new(),
    }
}

/// A library cover from the cover cache, for a request with a size and no `square`, from a
/// caller Navidrome accepts. The sign-in is checked here because a kept cover never reaches
/// Navidrome, which would otherwise be the one to check it. Anything else, a refused or
/// unchecked sign-in included, is `NotKept::Ask`: Navidrome answers it as before.
async fn cached_library_cover(
    state: &AppState,
    call: &SubsonicCall,
    id: &str,
) -> Result<CoverPicture, NotKept> {
    let cache = &state.local_cover_cache;
    let Some(size) = requested_cover_size(call).and_then(|size| u32::try_from(size).ok()) else {
        return Err(NotKept::Ask);
    };
    if !cache.is_on() || super::caller_checks::is_true(call.param("square")) {
        return Err(NotKept::Ask);
    }
    if state.settings.startup_mode().mode() == octo_core::settings::ServerMode::Octo
        && item_pictures::is_for_some_only(state.user_data.store().data_dir(), id.to_string()).await
    {
        return Err(NotKept::Ask);
    }
    let credential = SubsonicCredential::from(&call.parameters);
    match state
        .credential_check
        .check(credential.as_ref(), &call.proxy)
        .await
    {
        Ok(CredentialVerdict::Accepted) => {}
        _ => return Err(NotKept::Ask),
    }
    let proxy = call.proxy.clone();
    let parameters = call.parameters.clone();
    cache
        .cover(id, size, move |side| fetch_library_cover(proxy, parameters, side))
        .await
}

/// Builds a cover art HTTP response from a `LocalCoverCache` hit with strong `ETag`,
/// `Last-Modified`, `Cache-Control`, and `304 Not Modified` handling for `If-None-Match`.
fn cached_cover_response(headers: &axum::http::HeaderMap, picture: &CoverPicture) -> Response {
    use sha2::{Digest, Sha256};

    let digest = Sha256::digest(picture.bytes.as_slice());
    let etag = format!(
        "\"{:x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}\"",
        picture.bytes.len(),
        digest[0],
        digest[1],
        digest[2],
        digest[3],
        digest[4],
        digest[5],
        digest[6],
        digest[7]
    );
    let last_modified = httpdate::fmt_http_date(picture.last_modified);

    if crate::services::library_server::etag_matches_if_none_match(headers, &etag) {
        let mut resp = Response::new(Body::empty());
        *resp.status_mut() = StatusCode::NOT_MODIFIED;
        let out = resp.headers_mut();
        if let Ok(val) = HeaderValue::from_str(&last_modified) {
            out.insert(header::LAST_MODIFIED, val);
        }
        if let Ok(val) = HeaderValue::from_str(&etag) {
            out.insert(header::ETAG, val);
        }
        out.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=86400"),
        );
        return resp;
    }

    let mut resp = Response::new(Body::from(picture.bytes.as_ref().clone()));
    *resp.status_mut() = StatusCode::OK;
    let out = resp.headers_mut();
    out.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(picture.content_type),
    );
    if let Ok(val) = HeaderValue::from_str(&last_modified) {
        out.insert(header::LAST_MODIFIED, val);
    }
    if let Ok(val) = HeaderValue::from_str(&etag) {
        out.insert(header::ETAG, val);
    }
    out.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=86400"),
    );
    resp
}

/// A library cover from Navidrome at `side`, as the cover cache keeps it.
pub(crate) async fn fetch_library_cover(
    proxy: SubsonicProxyService,
    mut parameters: Parameters,
    side: u32,
) -> Fetched {
    parameters.insert("size".into(), side.to_string());
    match proxy.relay_dated_image("rest/getCoverArt", &parameters).await {
        Ok(Some(bytes)) => Fetched::Picture(bytes.to_vec()),
        Ok(None) => Fetched::Other,
        Err(e) => {
            debug!("cover fetch for the cover cache failed: {e}");
            Fetched::Unreachable
        }
    }
}

/// A `pl-{provider}-{id}` playlist's own picture, `None` for the placeholder.
async fn external_playlist_cover(state: &AppState, id: &str) -> anyhow::Result<Option<Response>> {
    let (provider, external_id) = playlist_id_helper::parse_playlist_id(id)?;
    let Some(playlist) = state.music_metadata.get_playlist(&provider, &external_id).await else {
        return Ok(None);
    };
    let Some(cover_url) = playlist.cover_url.filter(|u| !u.is_empty()) else {
        return Ok(None);
    };
    let image = state.http.get(&cover_url).send().await?;
    if !image.status().is_success() {
        return Ok(None);
    }
    let content_type = content_type_of(image.headers()).unwrap_or_else(|| "image/jpeg".to_string());
    let bytes = image.bytes().await?;
    Ok(Some(file(bytes.to_vec(), &content_type)))
}

/// What a cover that could not be found answers: a 404 for the Octo app, which draws its own
/// tile, and the branded placeholder for everyone else.
async fn missing_cover(state: &AppState, plain: bool) -> Response {
    if plain {
        problem(StatusCode::NOT_FOUND)
    } else {
        serve_placeholder(state, true).await
    }
}

/// `_coverArtService.AddOctoBadge(raw)`, off the async threads. None when the badge could not
/// be drawn: the caller sends the picture as it came, and does not keep it.
async fn badge(state: &AppState, raw: Vec<u8>) -> Option<Vec<u8>> {
    let service = Arc::clone(&state.cover_art_service);
    tokio::task::spawn_blocking(move || service.try_add_octo_badge(&raw))
        .await
        .ok()
        .flatten()
}

/// The words a chart's cover shows in place of its name, when they differ: Popular right now
/// says "Popular".
pub(crate) fn chart_cover_title(chart: &str) -> Option<&'static str> {
    matches!(
        octo_core::charts::chart_settings::kind(chart),
        Some(octo_core::charts::chart_settings::ChartKind::Overall)
    )
    .then_some(octo_core::charts::chart_settings::OVERALL_COVER_TITLE)
}

/// The words a chart list's cover shows in place of its name, when they differ: Popular right
/// now says "Popular", and a pinned country's list adds its country ("Popular · Japan", or the
/// list's own name, "Top Pop · Japan"). The server's covers and the Octo apps' say the same.
pub(crate) fn chart_cover_words(chart: &str, pinned: Option<&str>, name: &str) -> Option<String> {
    match pinned {
        None => chart_cover_title(chart).map(str::to_string),
        Some(country) => Some(match chart_cover_title(chart) {
            Some(words) => octo_core::charts::chart_settings::pinned_name(words, country),
            None => name.to_string(),
        }),
    }
}

/// The size a client asked a cover at, if it asked.
fn requested_cover_size(call: &SubsonicCall) -> Option<i32> {
    call.param("size").parse::<i32>().ok().filter(|size| *size > 0)
}

/// A genre or pinned station's tag, which stands in for its color when its songs give none.
fn station_cover_label(station: &LastFmRadioStation) -> Option<String> {
    match station.kind {
        LastFmRadioStationKind::Genre
        | LastFmRadioStationKind::Pinned
        | LastFmRadioStationKind::Discovery => station.seeds.first().cloned(),
        _ => None,
    }
}

/// The songs whose covers color a station's cover: its seed artists' songs first (the
/// artist of an artist station, the top seeds of Your Radio), then its first songs, one per
/// album, four at most. Looked up like any song's cover outside the library.
pub(crate) fn station_cover_seeds(state: &AppState, station: &LastFmRadioStation) -> Vec<CoverSeed> {
    let seed_artists: Vec<String> = match station.kind {
        LastFmRadioStationKind::Artist
        | LastFmRadioStationKind::YourMix
        | LastFmRadioStationKind::Starter => station
            .seeds
            .iter()
            .take(3)
            .map(|seed| SongIdentity::key(seed))
            .filter(|key| !key.is_empty())
            .collect(),
        _ => Vec::new(),
    };
    let rank = |artist: &str| {
        let key = SongIdentity::key(artist);
        seed_artists
            .iter()
            .position(|seed| *seed == key)
            .unwrap_or(seed_artists.len())
    };
    let mut ordered: Vec<(usize, usize, &_)> = station
        .tracks
        .iter()
        .filter(|track| !is_blank(&track.artist) && !is_blank(&track.title))
        .enumerate()
        .map(|(order, track)| (rank(&track.artist), order, track))
        .collect();
    ordered.sort_by_key(|(rank, order, _)| (*rank, *order));

    let mut seen = std::collections::HashSet::new();
    let mut seeds = Vec::new();
    for (_, _, track) in ordered {
        let album_or_title = track.album.as_deref().unwrap_or(&track.title);
        let distinct = format!(
            "{}|{}",
            SongIdentity::key(&track.artist),
            SongIdentity::key(album_or_title)
        );
        if !seen.insert(distinct) {
            continue;
        }
        let routing = SoulseekRouting {
            kind: RoutingKind::Song,
            artist: Some(track.artist.clone()),
            title: Some(track.title.clone()),
            album: track.album.clone(),
            ..Default::default()
        };
        let covers = Arc::clone(&state.cover_art_aggregator);
        seeds.push(CoverSeed {
            identity: format!(
                "song|{}|{}",
                SongIdentity::key(&track.artist),
                SongIdentity::key(&track.title)
            ),
            fetch: Arc::new(move || {
                let covers = Arc::clone(&covers);
                let routing = routing.clone();
                async move { Ok(covers.get_cover(&routing, false).await.map(|b| b.to_vec())) }.boxed()
            }),
        });
        if seeds.len() == 4 {
            break;
        }
    }
    seeds
}

const CATALOG_IMAGE_MAX_BYTES: usize = 8 * 1024 * 1024;

/// A cover the catalog's own image host serves over https (cdn-images.dzcdn.net and its kin).
pub(crate) fn is_catalog_image(url: &str) -> bool {
    let Ok(uri) = url::Url::parse(url) else {
        return false;
    };
    uri.scheme() == "https"
        && uri.host_str().is_some_and(|host| {
            let host = host.to_ascii_lowercase();
            ["dzcdn.net", "mzstatic.com"]
                .iter()
                .any(|catalog| host == *catalog || host.ends_with(&format!(".{catalog}")))
        })
}

/// A catalog picture through the catalog's client, 8 MB at most; None on any failure.
async fn catalog_image(
    deezer: &crate::services::metadata::DeezerRateLimitHandler,
    url: &str,
) -> Option<Vec<u8>> {
    let request = reqwest::Request::new(reqwest::Method::GET, url::Url::parse(url).ok()?);
    let read = async {
        let mut response = deezer.send(request, false).await.ok()?;
        if !response.status().is_success()
            || response
                .content_length()
                .is_some_and(|length| length > CATALOG_IMAGE_MAX_BYTES as u64)
        {
            return None;
        }
        let mut copy: Vec<u8> = Vec::new();
        while let Some(chunk) = response.chunk().await.ok()? {
            if copy.len() + chunk.len() > CATALOG_IMAGE_MAX_BYTES {
                return None;
            }
            copy.extend_from_slice(&chunk);
        }
        Some(copy)
    };
    tokio::time::timeout(crate::services::metadata::DeezerRateLimitHandler::TIMEOUT, read)
        .await
        .ok()
        .flatten()
}

/// A chart list's cover pictures: its first songs, one per album, four at most. An outside song's
/// picture comes from the cover sources (a chart's own artwork first), a library song's from
/// Navidrome, asked as the listener.
fn chart_cover_seeds(
    state: &AppState,
    proxy: &crate::services::subsonic::SubsonicProxyService,
    chart: &crate::services::library::ChartCover,
    parameters: &octo_subsonic::Parameters,
) -> Vec<CoverSeed> {
    let auth: octo_subsonic::Parameters = parameters
        .iter()
        .filter(|(key, _)| key.as_str() != "id" && key.as_str() != "size")
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let text = |entry: &serde_json::Value, name: &str| {
        entry
            .get(name)
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    let mut albums = std::collections::HashSet::new();
    let mut seeds = Vec::new();
    for entry in &chart.entries {
        let (id, artist, title, album) = (
            text(entry, "id"),
            text(entry, "artist"),
            text(entry, "title"),
            text(entry, "album"),
        );
        let distinct = format!(
            "{}|{}",
            SongIdentity::key(&artist),
            SongIdentity::key(if album.is_empty() { &title } else { &album })
        );
        if !albums.insert(distinct) {
            continue;
        }
        if let Some(song) = chart.outside.iter().find(|song| song.id == id) {
            let routing = SoulseekRouting {
                kind: RoutingKind::Song,
                artist: Some(song.artist.clone()),
                title: Some(song.title.clone()),
                album: Some(song.album.clone()).filter(|a| !a.is_empty()),
                ..Default::default()
            };
            let covers = Arc::clone(&state.cover_art_aggregator);
            seeds.push(CoverSeed {
                identity: format!(
                    "song|{}|{}",
                    SongIdentity::key(&song.artist),
                    SongIdentity::key(&song.title)
                ),
                fetch: Arc::new(move || {
                    let covers = Arc::clone(&covers);
                    let routing = routing.clone();
                    async move { Ok(covers.get_cover(&routing, true).await.map(|b| b.to_vec())) }.boxed()
                }),
            });
        } else {
            let cover = text(entry, "coverArt");
            if cover.is_empty() {
                continue;
            }
            let proxy = proxy.clone();
            let mut asking = auth.clone();
            asking.insert("id".into(), cover.clone());
            asking.insert("size".into(), "128".into());
            seeds.push(CoverSeed {
                identity: format!("navidrome|{cover}"),
                fetch: Arc::new(move || {
                    let proxy = proxy.clone();
                    let asking = asking.clone();
                    async move {
                        let picture = proxy.relay("rest/getCoverArt", &asking).await?;
                        let image = picture
                            .content_type
                            .as_deref()
                            .is_some_and(|ct| dotnet::starts_with_ignore_case(ct, "image/"));
                        Ok(image.then(|| picture.body.to_vec()))
                    }
                    .boxed()
                }),
            });
        }
        if seeds.len() == 4 {
            break;
        }
    }
    seeds
}

/// The songs whose covers color a mix's cover: the first of this period's draw, one per
/// album cover, four at most, read from Navidrome as the listener. A period's first draw is
/// made only for a caller Navidrome accepts, as opening the mix would.
async fn mix_cover_seeds(
    state: &AppState,
    proxy: &crate::services::subsonic::SubsonicProxyService,
    username: &str,
    mix: &GeneratedPlaylist,
    parameters: &octo_subsonic::Parameters,
) -> Vec<CoverSeed> {
    // New Releases is mostly albums Navidrome has never heard of: its covers come from the
    // catalog's own image host, as the album pages of outside albums do. Only that host, over
    // https, through the catalog's client (8 second limit), and no picture bigger than 8 MB.
    if mix.kind == octo_core::library::for_you_lists::NEW_RELEASES_KIND {
        return state
            .generated_playlists
            .for_you_covers(username)
            .into_iter()
            .filter(|url| is_catalog_image(url))
            .map(|url| {
                let deezer = Arc::clone(&state.deezer_client);
                CoverSeed {
                    identity: format!("catalog|{url}"),
                    fetch: Arc::new(move || {
                        let deezer = Arc::clone(&deezer);
                        let url = url.clone();
                        async move { Ok(catalog_image(&deezer, &url).await) }.boxed()
                    }),
                }
            })
            .collect();
    }
    let auth: octo_subsonic::Parameters = parameters
        .iter()
        .filter(|(key, _)| key.as_str() != "id" && key.as_str() != "size")
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let songs = match state.generated_playlists.drawn(username, mix) {
        Some(songs) => songs,
        None => {
            let ping = proxy.relay_safe("rest/ping", &auth).await;
            let format = auth.get("f").map_or("xml", String::as_str);
            if !ping.is_some_and(|ping| is_successful_subsonic_response(&ping.body, format)) {
                return Vec::new();
            }
            // Not canceled with the cover: a draw that finishes late still serves the next
            // request.
            let service = Arc::clone(&state.generated_playlists);
            let (user, mix, parameters) = (username.to_string(), mix.clone(), parameters.clone());
            let draw = tokio::spawn(async move {
                service
                    .materialize(&user, &mix, &parameters, &CancellationToken::new())
                    .await
            });
            match draw.await {
                Ok(Ok(songs)) => songs,
                _ => return Vec::new(),
            }
        }
    };

    let mut covers: Vec<String> = Vec::new();
    for song in &songs {
        let cover = match song.get("coverArt") {
            None | Some(octo_core::json::dom::Node::Null) => continue,
            Some(octo_core::json::dom::Node::String(text)) => text.clone(),
            Some(other) => other.to_json_string(false),
        };
        if cover.is_empty() || covers.contains(&cover) {
            continue;
        }
        covers.push(cover);
        if covers.len() == 4 {
            break;
        }
    }
    covers
        .into_iter()
        .map(|cover| {
            let proxy = proxy.clone();
            let mut asking = auth.clone();
            asking.insert("id".into(), cover.clone());
            asking.insert("size".into(), "128".into());
            CoverSeed {
                identity: format!("navidrome|{cover}"),
                fetch: Arc::new(move || {
                    let proxy = proxy.clone();
                    let asking = asking.clone();
                    async move {
                        let picture = proxy.relay("rest/getCoverArt", &asking).await?;
                        let image = picture
                            .content_type
                            .as_deref()
                            .is_some_and(|ct| dotnet::starts_with_ignore_case(ct, "image/"));
                        Ok(image.then(|| picture.body.to_vec()))
                    }
                    .boxed()
                }),
            }
        })
        .collect()
}

/// Whether the request comes from the Octo app, which shows on its own artwork that a song
/// is not in the library, so it wants covers without the badge. Told apart by the Subsonic
/// client name it sends on every call.
pub(crate) fn draws_its_own_marks(call: &SubsonicCall) -> bool {
    draws_its_own_marks_in(&call.parameters)
}

/// [`draws_its_own_marks`] over the request's parameters (`DrawsItsOwnMarks`).
pub(crate) fn draws_its_own_marks_in(parameters: &octo_subsonic::Parameters) -> bool {
    parameters
        .get("c")
        .map_or("", String::as_str)
        .trim()
        .eq_ignore_ascii_case("Octo")
}

pub(crate) fn wants_plain_cover(call: &SubsonicCall) -> bool {
    wants_plain_cover_in(&call.parameters)
}

pub(crate) fn wants_plain_cover_in(parameters: &octo_subsonic::Parameters) -> bool {
    let client = parameters.get("c").map_or("", String::as_str).trim();
    client.eq_ignore_ascii_case("Octo") || client.eq_ignore_ascii_case("OctoWeb")
}

/// Returns a 200 response with the Octo placeholder JPEG. Used in every code path that
/// previously returned 404: Subsonic clients (Arpeggio especially) drop play-queue entries
/// whose cover-art request fails, so we always serve something rather than fail.
pub(crate) async fn serve_placeholder(state: &AppState, branded: bool) -> Response {
    let service = Arc::clone(&state.cover_art_service);
    let bytes = tokio::task::spawn_blocking(move || service.get_placeholder_cover(branded))
        .await
        .unwrap_or_default();
    if bytes.is_empty() {
        return problem(StatusCode::NOT_FOUND);
    }
    file(bytes, "image/jpeg")
}

// ---------------------------------------------------------------------------------------
// getTranscodeDecision
// ---------------------------------------------------------------------------------------

/// OpenSubsonic transcoding extension. Feishin posts here before /rest/stream to ask the
/// server "should I transcode this or play it directly?" Navidrome implements this for local
/// songs. For external (Octo placeholder) songs the upstream relay returns nothing useful and
/// Feishin gets stuck: won't even issue the /rest/stream call. So we hijack: external IDs
/// always direct-play, local IDs pass through to Navidrome's real implementation.
pub async fn get_transcode_decision(State(state): State<AppState>, req: Request) -> AppResult {
    let call = match SubsonicCall::read(&state, req).await {
        Ok(call) => call,
        Err(response) => return Ok(response),
    };
    let media_id = call.param("mediaId").to_string();
    let (is_external, _, _) = state.local_library.parse_song_id(&media_id);

    if is_external {
        debug!("getTranscodeDecision: Octo decides for external id {media_id}");
        return Ok(media_convert::transcode_decision(&state, &call, &media_id));
    }

    if state.settings.startup_mode().mode() == ServerMode::Octo {
        return match call
            .proxy
            .relay_raw("rest/getTranscodeDecision.view", &call.parameters)
            .await
        {
            Ok(raw) => Ok(catch_all::write_raw_relay(
                raw,
                &call.format(),
                &state.subsonic_response_builder,
            )),
            Err(crate::services::subsonic::RelayError::Http(message)) => {
                debug!("getTranscodeDecision octo relay failed ({message}); returning direct-play");
                Ok(direct_play_response(&state))
            }
            Err(other) => Err(other.into()),
        };
    }

    match call
        .proxy
        .relay("rest/getTranscodeDecision.view", &call.parameters)
        .await
    {
        Ok(result) => Ok(file(
            result.body,
            result.content_type.as_deref().unwrap_or("application/json"),
        )),
        Err(crate::services::subsonic::RelayError::Http(message)) => {
            // Navidrome may be stock-Subsonic without the OpenSubsonic transcoding
            // extension. Returning a non-200 also makes Feishin fall back to the
            // direct stream URL, but a positive direct-play decision is cleaner.
            debug!("getTranscodeDecision local relay failed ({message}); returning direct-play");
            Ok(direct_play_response(&state))
        }
        Err(other) => Err(other.into()),
    }
}

/// canDirectPlay:true is the only field Feishin's controller checks on the happy path: see
/// Feishin's subsonic-controller.ts: requiresTranscoding = !td?.canDirectPlay. Returning the
/// minimal envelope lets it advance to /rest/stream which is where our own controller takes
/// over for externals.
pub(super) fn direct_play_response(state: &AppState) -> Response {
    state
        .subsonic_response_builder
        .create_json_response(json!({
            "status": "ok",
            "version": "1.16.1",
            "transcodeDecision": { "canDirectPlay": true, "canTranscode": false },
        }))
        .into_response()
}

/// OpenSubsonic `getTranscodeStream`. For an outside song the `transcodeParams` Octo's decision
/// made are read back into an ask and the song is answered as `stream` answers it; any other id
/// is Navidrome's.
pub async fn get_transcode_stream(
    State(state): State<AppState>,
    mut unlocked: Unlocked,
    req: Request,
) -> AppResult {
    let (parts, body) = req.into_parts();
    let body = match crate::http::rest_body::read_rest_body(&state, &parts, body, MAX_REQUEST_BODY).await {
        Ok(body) => body,
        Err(refused) => return Ok(refused),
    };
    let call = SubsonicCall::from_parts(&state, &parts, body.clone());
    let media_id = call.param("mediaId").to_string();
    let req = Request::from_parts(parts, Body::from(body));
    if !state.local_library.parse_song_id(&media_id).0 {
        if state.settings.startup_mode().mode() == ServerMode::Octo
            && let Some(resp) = call.proxy.relay_transcode_stream(&call.parameters).await
        {
            return Ok(resp);
        }
        return Ok(catch_all::catch_all(State(state), req).await);
    }
    let Some(ask) = media_convert::ask_from_params(call.param("transcodeParams"), call.param("offset"))
    else {
        return Ok(json_status(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "transcodeParams is not one Octo made" }),
        ));
    };
    serve_stream(state, &mut unlocked, req, true, Some((media_id, ask))).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn other_apps_read_the_first_sentence_of_why_and_no_server_path() {
        let message = "Mornye could not pass its check for Example, so it could not get this song. \
                       It allows its next try at 14:05 UTC; files go to /music/.octo-incoming/spotiflac/x.";
        assert_eq!(
            lossless_failure_words(message),
            "Could not fetch a lossless copy: Mornye could not pass its check for Example, so it could not get this song"
        );
        let with_path =
            lossless_failure_words("Nothing arrived in /music/.octo-incoming/spotiflac/0123/x.flac");
        assert!(!with_path.contains("/music/"), "{with_path}");
        assert_eq!(
            lossless_failure_words(""),
            "Could not fetch a lossless copy: no source had it"
        );
    }

    #[test]
    fn a_library_answer_keeps_the_length_its_server_measured() {
        let with = |pairs: &[(&'static str, &'static str)]| {
            let mut headers = HeaderMap::new();
            for (name, value) in pairs {
                headers.insert(*name, HeaderValue::from_static(value));
            }
            set_library_duration_headers(&mut headers, || Some(216));
            headers
        };
        let navidrome = with(&[("x-content-duration", "215.432")]);
        assert_eq!(navidrome["x-octo-duration-ms"], "215432");
        assert_eq!(navidrome["x-content-duration"], "215.432");
        assert_eq!(navidrome["x-octo-seconds"], "215");
        let silent = with(&[]);
        assert_eq!(silent["x-octo-duration-ms"], "216000");
        let own = with(&[("x-octo-stream-mode", "transcode")]);
        assert!(own.get("x-octo-duration-ms").is_none());
        let measured = with(&[
            ("x-octo-stream-mode", "transcode"),
            ("x-octo-duration-ms", "214900"),
        ]);
        assert_eq!(measured["x-octo-duration-ms"], "214900");
    }

    #[test]
    fn a_file_is_typed_by_its_extension() {
        for (path, content_type) in [
            ("/m/a.mp3", "audio/mpeg"),
            ("/m/a.FLAC", "audio/flac"),
            ("/m/a.ogg", "audio/ogg"),
            ("/m/a.oga", "audio/ogg"),
            ("/m/a.opus", "audio/ogg"),
            ("/m/a.m4a", "audio/mp4"),
            ("/m/a.mp4", "audio/mp4"),
            ("/m/a.m4b", "audio/mp4"),
            ("/m/a.wma", "audio/x-ms-wma"),
            ("/m/a.mka", "audio/x-matroska"),
            ("/m/a.mpc", "audio/x-musepack"),
            ("/m/a.wav", "audio/wav"),
            ("/m/a.aac", "audio/aac"),
            ("/m/a.aiff", "audio/aiff"),
            ("/m/a.aif", "audio/aiff"),
            ("/m/a.webm", "audio/webm"),
            ("/m/a.wv", "audio/x-wavpack"),
            ("/m/a.ape", "audio/x-monkeys-audio"),
            ("/m/a.caf", "audio/x-caf"),
            ("/m/a", "application/octet-stream"),
            ("/m/a.xyz", "application/octet-stream"),
        ] {
            assert_eq!(content_type_for_file(path), content_type, "{path}");
        }
    }

    #[test]
    fn stream_response_sets_accept_ranges_from_known_length() {
        let make = |content_length: Option<u64>| DirectStreamInfo {
            audio_stream: Box::pin(futures::stream::empty()),
            content_type: "audio/mpeg".into(),
            content_length,
            quality: None,
            status_code: 200,
            content_range: None,
            video_id: None,
            itag: None,
            seconds: Some(180),
        };

        let known = stream_response(make(Some(4096)));
        assert_eq!(known.headers()[header::ACCEPT_RANGES], "bytes");
        assert_eq!(known.headers()[header::CONTENT_LENGTH], "4096");

        let unknown = stream_response(make(None));
        assert_eq!(unknown.headers()[header::ACCEPT_RANGES], "none");
        assert!(unknown.headers().get(header::CONTENT_LENGTH).is_none());
    }
}
