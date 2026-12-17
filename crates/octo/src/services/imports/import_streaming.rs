//! An imported snapshot as an Octo-only playlist. All metadata comes from the import;
//! minting a preview never searches YouTube or starts an acquisition.

use octo_core::common::dotnet::is_blank;
use octo_core::i18n::Lang;
use octo_core::i18n::words::Words;
use octo_core::key;
use octo_core::library::generated_playlist_service;
use octo_core::models::domain::Song;
use octo_core::soulseek::{CatalogSource, LengthSource, RoutingKind, SongLength, SoulseekRouting};
use serde_json::{Map, Value, json};

use super::{ImportList, ImportTrack};
use crate::services::soulseek::{ExternalIdRegistry, SoulseekMetadataService};

/// Navidrome-shaped, stable for the owner and import, independent of its name or matches.
pub fn playlist_id(list: &ImportList) -> String {
    let hashed = generated_playlist_service::playlist_id(&list.owner, &format!("import:{}", list.id));
    format!("oi{}", &hashed[2..])
}

/// The list as a playlist row, its description in `lang`.
pub fn playlist_fields(list: &ImportList, lang: Lang) -> Map<String, Value> {
    json!({
        "id": playlist_id(list),
        "name": list.name,
        "owner": list.owner,
        "public": false,
        "readonly": true,
        "songCount": list.tracks.len(),
        "duration": list.tracks.iter().map(|t| i64::from(t.seconds.unwrap_or(0).max(0))).sum::<i64>(),
        "comment": Words::new(key!("imports.playlist.comment_streaming")).render(lang),
        "created": list.read_utc.to_rfc3339(),
        "changed": list.matched_utc.unwrap_or(list.read_utc).max(list.read_utc).to_rfc3339(),
    })
    .as_object()
    .expect("an object")
    .clone()
}

/// The song a list row plays from the web, under its [`preview_id`]. Nothing is registered: a play
/// resolves the id through the import (the registry's recovery hook) and registers it then, so
/// opening a long list never pushes other songs' ids out of the registry. Its album and artist
/// carry the ids a served row would mint for them ([`preview_album_routing`],
/// [`preview_artist_routing`]), so serving the row mints none; the hook hands those back too.
pub fn preview_song(track: &ImportTrack) -> Song {
    let id = preview_id(track);
    Song {
        id: id.clone(),
        artist: track.artist.clone(),
        artist_id: Some(ExternalIdRegistry::make_short_id(&preview_artist_routing(track))),
        title: track.title.clone(),
        album: track.album.clone().unwrap_or_default(),
        album_id: Some(ExternalIdRegistry::make_short_id(&preview_album_routing(track))),
        duration: track.seconds,
        isrc: track.isrc.clone(),
        is_local: false,
        external_provider: Some(SoulseekMetadataService::PROVIDER_NAME.to_string()),
        external_id: Some(id),
        ..Default::default()
    }
}

pub fn preview_routing(track: &ImportTrack) -> SoulseekRouting {
    let video_pick = if track.video_id.is_some() {
        SoulseekRouting::VIDEO_IMPORTED
    } else {
        0
    };
    let listed = track
        .video_length_only
        .then_some(track.seconds)
        .flatten()
        .filter(|s| *s > 0);
    SoulseekRouting {
        kind: RoutingKind::Song,
        you_tube_id: track.video_id.clone(),
        video_pick,
        artist: Some(track.artist.clone()),
        title: Some(track.title.clone()),
        album: track.album.clone(),
        duration: track.catalog_seconds(),
        stream_seconds: listed,
        stream_seconds_from: listed.map(|_| octo_core::soulseek::SecondsFrom::Listed),
        isrc: track.isrc.clone(),
        ..Default::default()
    }
}

/// The id a list row's song plays under, computed without registering it: the hash of its
/// [`preview_routing`], so a play, the recovery hook and every list agree on it.
pub fn preview_id(track: &ImportTrack) -> String {
    ExternalIdRegistry::make_short_id(&preview_routing(track))
}

/// [`preview_routing`] with the row's length kept as the catalog's, as opening the list kept it
/// when rows were registered there: what the recovery hook hands a play. Its id is still
/// [`preview_id`], since the catalog's length is not part of the hash.
pub fn listed_routing(track: &ImportTrack) -> SoulseekRouting {
    let mut routing = preview_routing(track);
    routing.remember_catalog(track.seconds, CatalogSource::Import);
    SongLength::remember(&mut routing, track.seconds, LengthSource::Deezer);
    routing
}

/// The artist a list row's song is filed under, as a served row mints it for a song with no
/// artist id: its id is the row's `artistId`, and the recovery hook hands it back.
pub fn preview_artist_routing(track: &ImportTrack) -> SoulseekRouting {
    SoulseekRouting {
        kind: RoutingKind::Artist,
        artist: Some(track.artist.clone()),
        ..Default::default()
    }
}

/// The album a list row's song is filed under, as a served row mints it for a song with no album
/// id (a song with no album is a single named after itself): its id is the row's `albumId` and
/// `parent`, and the recovery hook hands it back.
pub fn preview_album_routing(track: &ImportTrack) -> SoulseekRouting {
    SoulseekRouting {
        kind: RoutingKind::Album,
        artist: Some(track.artist.clone()),
        album: Some(
            track
                .album
                .clone()
                .filter(|album| !is_blank(album))
                .unwrap_or_else(|| track.title.clone()),
        ),
        ..Default::default()
    }
}

#[cfg(test)]
#[path = "import_streaming_tests.rs"]
mod tests;
