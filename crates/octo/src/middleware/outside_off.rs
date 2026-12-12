//! Outside music Off: songs found online are nowhere on this server. A `/rest` call that looks up
//! something found online by its `id` is answered "not found" (error 70) before any handler runs,
//! and the answer rule [`outside_off`] takes every outside row out of the answers that list songs,
//! folders, albums, artists or playlists. The rule is registered last on every endpoint any other
//! answer rule names, so no earlier rule can add an outside row back. With Family on the family
//! gate runs it with the other rules; with Family off the gate runs only this.

use std::sync::{Arc, LazyLock};

use axum::response::Response;
use bytes::Bytes;
use octo_core::common::playlist_id_helper;
use octo_subsonic::subsonic_request_parser::Parameters;

use crate::app::AppState;
use crate::services::family::audio_gate::subsonic_refusal;
use crate::services::family::list_rules::{self, NodeFacts, NodeKind, Verdict};
use crate::services::family::rules::{AnswerContext, AnswerRule, AnswerRules};
use crate::services::outside_music::OUTSIDE_OFF;

/// The calls that look one thing up by its `id`: under Off an outside id there is not found.
pub const REFUSED_ENDPOINTS: &[&str] = &[
    "stream",
    "download",
    "getCoverArt",
    "getLyricsBySongId",
    "getSong",
    "getAlbum",
    "getArtist",
    "getArtistInfo",
    "getArtistInfo2",
    "getAlbumInfo",
    "getAlbumInfo2",
    "getStationSongs",
    "getSimilarSongs",
    "getSimilarSongs2",
    "getTranscodeDecision",
    "getTranscodeStream",
];

/// The parameters a lookup names its item by: `id`, and `mediaId` for the transcode calls.
const ID_PARAMETERS: [&str; 2] = ["id", "mediaId"];

/// Octo's own lists that can carry outside rows, filtered beside every endpoint the other answer
/// rules name.
pub const ALSO_FILTERED: &[&str] = &[
    "createPlaylist",
    "getBookmarks",
    "getStarred",
    "getStarred2",
    "getImport",
    "getCharts",
    "getTopChart",
    "getFoundSongs",
    "getArtistTopSongs",
];

/// The rule as one shared value, so a registration can be told apart from every other rule.
pub static OUTSIDE_OFF_RULE: LazyLock<AnswerRule> = LazyLock::new(|| Arc::new(outside_off));

/// Whether `id` names something found online: an outside song, album or artist (Octo's short ids
/// and `ext-` ids, with or without a Navidrome `al-`, `ar-` or `mf-` cover prefix) or an outside
/// playlist.
pub fn is_outside_id(state: &AppState, id: &str) -> bool {
    let id = id.trim();
    if id.is_empty() {
        return false;
    }
    let bare = ["mf-", "al-", "ar-"]
        .iter()
        .find_map(|kind| id.strip_prefix(kind))
        .unwrap_or(id);
    state.local_library.parse_external_id(bare).0 || playlist_id_helper::is_external_playlist(Some(id))
}

/// Error 70 with [`OUTSIDE_OFF`], in the format the call asked for, for a call in
/// [`REFUSED_ENDPOINTS`] whose `id` names something found online while Outside music is Off; None
/// for every other call and in every other mode.
pub fn refusal(state: &AppState, endpoint: &str, parameters: &Parameters) -> Option<Response> {
    if state.settings.current().subsonic.outside_music.shows_outside()
        || !list_rules::listed(REFUSED_ENDPOINTS, endpoint)
    {
        return None;
    }
    ID_PARAMETERS
        .iter()
        .filter_map(|name| parameters.get(*name))
        .any(|id| is_outside_id(state, id))
        .then(|| subsonic_refusal(state, parameters, 70, OUTSIDE_OFF))
}

/// The answer rule: under Off every song, folder, album, artist and playlist row whose id names
/// something found online goes, and the counts of what held it follow (`songCount`, `duration`,
/// `albumCount`). In every other mode, and for an answer it cannot read, the answer goes out as
/// it came.
pub fn outside_off(context: &AnswerContext<'_>, body: Bytes) -> Bytes {
    let state = context.state;
    if state.settings.current().subsonic.outside_music.shows_outside() {
        return body;
    }
    let judge = |facts: &NodeFacts<'_>| {
        if facts.kind != NodeKind::MusicFolder && is_outside_id(state, facts.id) {
            Verdict::Drop
        } else {
            Verdict::Keep
        }
    };
    match list_rules::rewrite_answer(&body, &judge) {
        Some(changed) => Bytes::from(changed),
        None => body,
    }
}

/// Registers [`OUTSIDE_OFF_RULE`] on every endpoint `rules` names so far and on
/// [`ALSO_FILTERED`]. [`AnswerRules::standard`] calls it after every other registration.
pub fn register(rules: &AnswerRules) {
    let mut endpoints = rules.endpoints();
    for extra in ALSO_FILTERED {
        if !endpoints.iter().any(|known| known.eq_ignore_ascii_case(extra)) {
            endpoints.push((*extra).to_string());
        }
    }
    for endpoint in &endpoints {
        rules.register(endpoint, OUTSIDE_OFF_RULE.clone());
    }
}
