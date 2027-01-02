//! `star`, `unstar`, `getStarred`, `getStarred2`, `setRating`, `scrobble` and `reportPlayback`.

use std::net::IpAddr;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::get;
use bytes::Bytes;
use chrono::{DateTime, SecondsFormat, Utc};
use octo_core::common::dotnet::is_blank;
use octo_core::common::playlist_id_helper;
use octo_core::last_fm::last_fm_radio_refresh_policy;
use octo_core::last_fm::last_fm_scrobble_service::LastFmTrack;
use octo_core::models::domain::{Song, explicit_status};
use octo_core::models::radio::LastFmRadioPlay;
use octo_core::settings::{HeartDownloadStep, LibraryAction, LibraryRatingScope};
use octo_core::soulseek::soulseek_metadata_service::{RoutingKind, SoulseekRouting};
use octo_subsonic::SubsonicCredential;
use octo_subsonic::xml::XElement;
use serde_json::Value;
use tracing::{debug, info};

use super::caller_checks::{
    MAX_REQUEST_BODY, SignIn, SubsonicCall, favorite_credential, file, is_successful_subsonic_response,
    is_true, listener_name, refuse_unless_signed_in, requester_for, signed_in_user,
};
use crate::app::AppState;
use crate::http::error::{AppError, AppResult};
use crate::http::routes::RouteSet;
use crate::middleware::client_address::ClientAddress;
use crate::services::common::acquisition_tracker::key_of;
use crate::services::common::heart_acquisition_coordinator::{Taken, track_base_key};
use crate::services::common::heart_remove::{Hearts, TakeBackWho, take_back_hearts};
use crate::services::common::heart_take_back::HeartRun;
use crate::services::common::listening_plays::{
    ListeningPlays, ReportState, parse_playback_rate, parse_position_ms,
};
use crate::services::common::star_on_arrival::WaitingStar;
use crate::services::common::{AcquisitionTarget, StarOnArrival};
use crate::services::family::list_rules::{Edit, edit};
use crate::services::family::rules::{join_saved_json, join_saved_xml};
use crate::services::family::{FamilyCaller, HeartOutcome, SavedAlbum, SavedSong, family_caller};
use crate::services::i_music_metadata_service::IMusicMetadataService;
use crate::services::last_fm::LastFmRadioTrackResolver;
use crate::services::last_fm::last_fm_radio_track_resolver::ScrobbleDetails;
use crate::services::library::library_action_policy::{LibraryActionPolicy, RunCaller};
use crate::services::library::liked_songs::Listed;
use crate::services::library::{IgnoredRating, RatingActionRequest, RatingIgnored};
use crate::services::listening::{self, AlbumLookup, Play as ListeningPlay};
use crate::services::outside_music::{OUTSIDE_OFF, action_saves_outside, outside_saves};
use crate::services::playlists::entries::snapshot_of_routing;
use crate::services::soulseek::SoulseekMetadataService;
use crate::services::subsonic::RelayError;
use octo_core::family::abilities::RequestQuality;
use octo_core::family::request::RequestKind;

/// How many outside songs after a scrobbled one have their stream readied to play at once.
const NEXT_STREAMS_WARMED: usize = 3;

/// The rating that counts as a heart for the listening log.
const TOP_RATING: i32 = 5;

pub fn routes() -> RouteSet {
    RouteSet::new()
        .subsonic("star", get(star).post(star))
        .subsonic("unstar", get(unstar).post(unstar))
        .subsonic("getStarred", get(get_starred).post(get_starred))
        .subsonic("getStarred2", get(get_starred).post(get_starred))
        .subsonic("setRating", get(set_rating).post(set_rating))
        .subsonic("scrobble", get(scrobble).post(scrobble))
        .subsonic("reportPlayback", get(report_playback).post(report_playback))
}

/// The radio's resolver over this request's proxy, so it is built per request.
fn resolver(state: &AppState, call: &SubsonicCall) -> LastFmRadioTrackResolver {
    LastFmRadioTrackResolver::new(
        call.proxy.clone(),
        state.music_metadata.clone(),
        state.external_id_registry.clone(),
    )
    .with_filed_names(state.local_library.clone())
}

/// What a favorite of an outside artist answers: Octo can only favorite what is in the library.
pub const ARTIST_NOT_IN_LIBRARY: &str = "That artist isn't in your library, so it can't be a favorite yet.";

/// Every value of `key` the request sent, repeated keys and comma lists alike, trimmed, empty
/// ones left out.
fn sent_ids(call: &SubsonicCall, key: &str) -> Vec<String> {
    let mut values = call.incoming.parameter_values(key);
    if values.is_empty()
        && let Some(single) = call.param_opt(key)
    {
        values = vec![single.to_string()];
    }
    values
        .iter()
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .collect()
}

/// Already-installed iOS 1.15.0 builds can send search-result song IDs wrapped with a `"find:"`
/// prefix (such as `"find:ext-deezer-song-..."`) to `star`/`unstar`. Unwrap `"find:"` only when
/// the inner ID is a valid external song ID so library IDs are never altered.
fn unwrap_find_external_id(state: &AppState, id: String) -> String {
    if let Some(rest) = id.strip_prefix("find:") {
        let trimmed = rest.trim();
        if !trimmed.is_empty()
            && !is_outside_artist(state, trimmed)
            && routing_kind(state, trimmed) != Some(RoutingKind::Album)
            && state.local_library.parse_song_id(trimmed).0
        {
            return trimmed.to_string();
        }
    }
    id
}

/// The routing kind the registry keeps for `id`, when it is one of Octo's short ids.
fn routing_kind(state: &AppState, id: &str) -> Option<RoutingKind> {
    state
        .external_id_registry
        .lookup(id)
        .map(|routing| routing.snapshot().kind)
}

/// Whether `id` is an artist outside the library: a registry artist, or an `ext-` artist id.
fn is_outside_artist(state: &AppState, id: &str) -> bool {
    match routing_kind(state, id) {
        Some(kind) => kind == RoutingKind::Artist,
        None => matches!(
            state.local_library.parse_external_id(id),
            (true, _, Some(kind), _) if kind == "artist"
        ),
    }
}

/// Stars (favorites) items. For playlists, triggers download. For external songs and
/// albums, triggers a download and, outside Octo's own apps, favorites it once it arrives.
///
/// Repeated ids and comma lists are taken one by one: outside songs and albums are queued each
/// on their own, and the library ids go to Navidrome together in one call. An outside artist
/// cannot be a favorite until it is in the library, so it is refused with error 70 and nothing
/// is queued.
pub async fn star(State(state): State<AppState>, req: Request) -> AppResult {
    // Who the family gate found behind this request, read before the request is taken apart.
    let caller = family_caller(req.extensions()).cloned();
    let call = match SubsonicCall::read(&state, req).await {
        Ok(call) => call,
        Err(response) => return Ok(response),
    };
    let format = call.format();
    let builder = &state.subsonic_response_builder;
    // Numbered as it arrives, so an unstar that arrived later takes back what this star starts.
    let arrived = state.heart_acquisition_coordinator.arrive_star();

    let ids: Vec<String> = sent_ids(&call, "id")
        .into_iter()
        .map(|id| unwrap_find_external_id(&state, id))
        .collect();
    state.imports.forget_cached_songs(&ids);
    let hearted_ids = ids.clone();
    let album_ids = sent_ids(&call, "albumId");
    let artist_ids = sent_ids(&call, "artistId");
    // What a heart on an outside song or album does for this person: a download into the
    // shared library (everyone outside the family, as always), into a member's own library, or
    // a saved link.
    let heart = state.family_write_gate.heart(caller.as_ref());

    // Check if this is a playlist
    if ids
        .iter()
        .any(|id| playlist_id_helper::is_external_playlist(Some(id)))
    {
        // Starring an outside playlist is not supported.
        return Ok(builder
            .create_error(&format, 0, "External playlists cannot be favorited.")
            .into_response());
    }

    let sources = state.settings.current().heart_steps_in_use();
    // A saved link needs no download source.
    let saves = heart.saves_link();
    let song_hearts = saves || sources.iter().any(|step| step.song_enabled == Some(true));
    let album_hearts = saves || sources.iter().any(|step| step.album_enabled == Some(true));

    // The REGISTRY decides whether an id is an album, because ParseSongId reports every
    // registry id as a "song" and would otherwise send an entire album down the single-track
    // download path. Subsonic sends an album under albumId, though some clients reuse id, so
    // either is read.
    let mut outside_artist = false;
    let mut disabled_song_heart = false;
    let mut disabled_album_heart = false;
    let mut albums: Vec<String> = Vec::new();
    let mut songs: Vec<String> = Vec::new();
    let mut library: Vec<(&str, String)> = Vec::new();
    for id in ids {
        if is_outside_artist(&state, &id) {
            outside_artist = true;
        } else if routing_kind(&state, &id) == Some(RoutingKind::Album) {
            if album_hearts {
                albums.push(id);
            } else {
                disabled_album_heart = true;
            }
        } else if state.local_library.parse_song_id(&id).0 {
            if song_hearts {
                songs.push(id);
            } else {
                disabled_song_heart = true;
            }
        } else {
            library.push(("id", id));
        }
    }
    for id in album_ids {
        if routing_kind(&state, &id) == Some(RoutingKind::Album) {
            if album_hearts {
                albums.push(id);
            } else {
                disabled_album_heart = true;
            }
        } else {
            library.push(("albumId", id));
        }
    }
    for id in artist_ids {
        if is_outside_artist(&state, &id) {
            outside_artist = true;
        } else {
            library.push(("artistId", id));
        }
    }

    if outside_artist
        || disabled_song_heart
        || disabled_album_heart
        || !albums.is_empty()
        || !songs.is_empty()
    {
        // Navidrome never sees these ids, so nothing else would check who is asking.
        if let Some(refused) = refuse_unless_signed_in(&state, &call, &format).await? {
            return Ok(refused);
        }
    }
    if outside_artist {
        info!("A favorite of an outside artist was refused: it is not in the library");
        return Ok(builder
            .create_error(&format, 70, ARTIST_NOT_IN_LIBRARY)
            .into_response());
    }
    if (!albums.is_empty() || !songs.is_empty())
        && !state.settings.current().subsonic.outside_music.shows_outside()
    {
        info!("A favorite of a song found online was refused: outside music is off");
        return Ok(builder.create_error(&format, 70, OUTSIDE_OFF).into_response());
    }
    if disabled_song_heart {
        info!("A favorite of an outside song was refused: song downloads on heart are off");
        return Ok(builder
            .create_error(
                &format,
                0,
                "Song downloads on heart are turned off on this server.",
            )
            .into_response());
    }
    if disabled_album_heart {
        info!("A favorite of an outside album was refused: album downloads on heart are off");
        return Ok(builder
            .create_error(
                &format,
                0,
                "Album downloads on heart are turned off on this server.",
            )
            .into_response());
    }
    let split = !albums.is_empty() || !songs.is_empty();
    // Who the outside hearts are for, named once before anything is queued, so a name that
    // cannot be read leaves nothing half queued under the error.
    let who = if split && !saves {
        Some(signed_in_user(&state, &call).await?)
    } else {
        None
    };
    // An outside song whose library copy Octo knows (its download landed, or a heart already
    // made the copy a favorite) is a heart on a song you have: Navidrome favorites the copy now
    // and nothing is fetched again.
    let heart = match heart {
        HeartOutcome::SaveLink if split => HeartOutcome::Save {
            user: signed_in_user(&state, &call).await?,
            request: None,
        },
        heart => heart,
    };
    let holder = match (&heart, who.as_deref(), favorite_credential(&state, &call)) {
        (HeartOutcome::Download(AcquisitionTarget::Shared), Some(who), Some(credential)) => {
            Some(StarOnArrival::holder_name(&credential, Some(who)))
        }
        (HeartOutcome::Save { user, .. }, _, Some(credential)) => {
            Some(StarOnArrival::holder_name(&credential, Some(user.as_str())))
        }
        _ => None,
    };
    let mut owned: Vec<(String, String)> = Vec::new();
    if let Some(holder) = &holder {
        songs.retain(|id| match library_copy_of(&state, id, holder) {
            Some(copy) => {
                owned.push((id.clone(), copy));
                false
            }
            None => true,
        });
        library.extend(owned.iter().map(|(_, copy)| ("id", copy.clone())));
    }
    let outside = OutsideHearts {
        heart: &heart,
        sources: &sources,
        who: who.as_deref(),
        albums: &albums,
        songs: &songs,
        arrived,
    };
    if split && library.is_empty() {
        // Navidrome has never seen these ids, so relaying the star would just error.
        outside.queue(&state, &call).await;
        note_listening_hearts(&state, &call, &hearted_ids).await;
        return Ok(builder.create_response(&format, "starred").into_response());
    }

    // Library items go to Navidrome: the request as sent when nothing was taken out of it,
    // otherwise everything else it carried with only the library ids.
    let relayed = if split {
        let mut pairs: Vec<(String, String)> = call
            .parameters
            .iter()
            .filter(|(key, _)| !matches!(key.as_str(), "id" | "albumId" | "artistId"))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        pairs.extend(library.iter().map(|(key, id)| (key.to_string(), id.clone())));
        call.proxy
            .relay("rest/star", pairs.iter().map(|(k, v)| (k, v)))
            .await
    } else {
        call.proxy.relay("rest/star", &call.parameters).await
    };
    match relayed {
        Ok(result) => {
            let accepted = is_successful_subsonic_response(&result.body, &format);
            // The outside ids are queued only once Navidrome took the library ones, so a star
            // it refused leaves nothing queued or held.
            if accepted {
                outside.queue(&state, &call).await;
                note_listening_hearts(&state, &call, &hearted_ids).await;
                if let Some(holder) = &holder {
                    for (song, copy) in &owned {
                        info!("{song} is in the library as {copy}; favorited that copy for {holder}");
                        state.star_on_arrival.remember_landed(song, copy, holder);
                        if let (Some(who), (_, Some(provider), Some(external_id))) =
                            (who.as_deref(), state.local_library.parse_song_id(song))
                        {
                            state.heart_acquisition_coordinator.re_hearted(
                                &provider,
                                &external_id,
                                who,
                                arrived,
                            );
                        }
                    }
                }
            }
            let username = if accepted {
                listener(&state, &call).await
            } else {
                None
            };
            if let Some(username) = username.as_deref() {
                state.generated_playlists.forget_marks(username);
                let resolver = resolver(&state, &call);
                for (_, song_id) in library.iter().filter(|(key, _)| *key == "id") {
                    if let Some(song) = resolver.resolve_scrobble(song_id, &call.parameters).await {
                        state
                            .last_fm_radio_state
                            .mark_heart(username, song_id, &song.artist, &song.title);
                    }
                }
            }
            let content_type = result
                .content_type
                .unwrap_or_else(|| format!("application/{format}"));
            Ok(file(result.body, &content_type))
        }
        Err(RelayError::Http(message)) => Ok(builder
            .create_error(
                &format,
                0,
                &format!("Error connecting to Subsonic server: {message}"),
            )
            .into_response()),
        Err(other) => Err(other.into()),
    }
}

/// The library copy of the outside song `id` for the person filed as `holder`: the copy a heart
/// of theirs made the favorite, else the one its download placed while the downloads log keeps
/// that row.
fn library_copy_of(state: &AppState, id: &str, holder: &str) -> Option<String> {
    if let Some(copy) = state.star_on_arrival.landed_copy(id, holder) {
        return Some(copy);
    }
    let (_, provider, external_id) = state.local_library.parse_song_id(id);
    state
        .acquisition_tracker
        .landed_library_id_for(&provider?, &external_id?, holder)
}

/// The name the caller's hearts are filed under, when some outside song's library copy is a
/// favorite through a heart; None otherwise, or when the caller cannot be named.
async fn landed_holder(state: &AppState, call: &SubsonicCall) -> Option<String> {
    if !state.star_on_arrival.has_landed() {
        return None;
    }
    let credential = SubsonicCredential::from(&call.parameters)?;
    let who = signed_in_user(state, call).await.ok()?;
    Some(StarOnArrival::holder_name(&credential, Some(&who)))
}

/// How long taking a heart back waits for the listener's likes, when none are kept.
const LIKES_WAIT: Duration = Duration::from_secs(5);

/// The library songs the caller likes that are the same recordings as the outside songs among
/// `ids`. Lists show those outside songs with the library copy's heart, so taking the heart back
/// on one takes it back on the copy. An outside song with a heart of its own only loses that.
async fn liked_copies(state: &AppState, call: &SubsonicCall, ids: &[(&str, String)]) -> Vec<String> {
    let mut listed: Vec<(&str, Listed)> = ids
        .iter()
        .filter(|(key, _)| *key == "id")
        .filter_map(|(_, id)| {
            let routing = state.external_id_registry.lookup(id)?.snapshot();
            (routing.kind == RoutingKind::Song).then(|| {
                let row = snapshot_of_routing(&routing);
                let listed = Listed {
                    title: row.title,
                    artist: row.artist,
                    seconds: row.seconds.map(f64::from),
                    isrcs: row.isrcs,
                    words: explicit_status::for_clients(routing.explicit_content).to_string(),
                };
                (id.as_str(), listed)
            })
        })
        .collect();
    if listed.is_empty() {
        return Vec::new();
    }
    let Ok(who) = signed_in_user(state, call).await else {
        return Vec::new();
    };
    let own_hearts = SubsonicCredential::from(&call.parameters)
        .map(|credential| {
            let holder = StarOnArrival::holder_name(&credential, Some(&who));
            state.star_on_arrival.marks(&holder)
        })
        .unwrap_or_default();
    listed.retain(|(id, _)| {
        !own_hearts.iter().any(|(hearted, _)| hearted == id) && !state.family_saved.is_saved(&who, id)
    });
    if listed.is_empty() {
        return Vec::new();
    }
    let likes = match state.generated_playlists.likes(&who, &call.parameters) {
        (Some(kept), _) => Some(kept),
        (None, Some(reading)) => tokio::time::timeout(LIKES_WAIT, reading).await.ok().flatten(),
        (None, None) => None,
    };
    let Some(likes) = likes else {
        return Vec::new();
    };
    listed
        .iter()
        .filter(|(id, _)| likes.by_id(id).is_none())
        .filter_map(|(_, listed)| likes.same_recording(listed))
        .map(|liked| liked.id.clone())
        .collect()
}

/// The outside songs and albums one star carried, with what a heart does for this person and
/// who it is for (None only when every heart is a saved link).
struct OutsideHearts<'a> {
    heart: &'a HeartOutcome,
    sources: &'a [HeartDownloadStep],
    who: Option<&'a str>,
    albums: &'a [String],
    songs: &'a [String],
    /// The star's arrival number.
    arrived: u64,
}

impl OutsideHearts<'_> {
    /// Saves or queues each outside album and song. With DownloadAlbumOnSongStar on, the hearted
    /// songs of one album go down their chains together and the album follows them once, so a
    /// request hearting several songs of an album walks it once. An album the request hearted
    /// itself is already on its way, so no song brings it again.
    async fn queue(&self, state: &AppState, call: &SubsonicCall) {
        for album in self.albums {
            star_outside_album(state, call, self.heart, self.sources, self.who, album).await;
        }
        let mut ready = Vec::new();
        for song in self.songs {
            if let Some(heart) =
                star_outside_song(state, call, self.heart, self.who, song, self.arrived).await
            {
                ready.push(heart);
            }
        }
        let Some(who) = self.who else {
            return;
        };
        let requested_by = requester_for(Some(who));
        let mut follows: Vec<(String, Vec<&SongHeart>)> = Vec::new();
        for heart in &ready {
            let album = match album_to_follow(state, self.sources, &heart.item_id, &heart.external_id) {
                Some(album)
                    if is_discovery_album(state, &album) && !discovery_album_ready(state, &album).await =>
                {
                    info!(
                        "Starred song {} with DownloadAlbumOnSongStar on, but its album page could not be read; only the song is fetched",
                        heart.item_id
                    );
                    None
                }
                album => album,
            };
            match album {
                Some(album) if self.albums.contains(&album) => {
                    info!(
                        "Starred song {} with its album {album} in the same request; the album heart fetches it",
                        heart.item_id
                    );
                    heart.queue_alone(state, requested_by.as_deref());
                }
                Some(album) => match follows.iter_mut().find(|(id, _)| *id == album) {
                    Some((_, songs)) => songs.push(heart),
                    None => follows.push((album, vec![heart])),
                },
                None => heart.queue_alone(state, requested_by.as_deref()),
            }
        }
        for (album, songs) in follows {
            let hearted: Vec<(String, String)> = songs
                .iter()
                .map(|heart| (heart.provider.clone(), heart.external_id.clone()))
                .collect();
            let runs: Vec<(String, HeartRun)> = songs
                .iter()
                .filter_map(|heart| {
                    let run = heart.run.lock().take()?;
                    Some((key_of(&heart.provider, &heart.external_id), run))
                })
                .collect();
            state.heart_acquisition_coordinator.queue_hearts_then_album_for(
                &hearted,
                &songs[0].provider,
                &album,
                requested_by.as_deref(),
                Some(who),
                songs[0].target.clone(),
                runs,
            );
        }
    }
}

/// An outside song heart that is held and has its progress row, ready to go down the song chain.
struct SongHeart {
    provider: String,
    external_id: String,
    item_id: String,
    target: AcquisitionTarget,
    /// The heart's run, which its chain holds until it ends.
    run: parking_lot::Mutex<Option<HeartRun>>,
}

impl SongHeart {
    /// Down the song chain, with no album after it.
    fn queue_alone(&self, state: &AppState, requested_by: Option<&str>) {
        state.heart_acquisition_coordinator.queue_heart(
            &self.provider,
            &self.external_id,
            requested_by,
            self.target.clone(),
            self.run.lock().take(),
        );
    }
}

/// A heart on an outside album: a saved link for a member, else the whole album downloaded
/// and, outside Octo's own apps, favorited once it lands.
async fn star_outside_album(
    state: &AppState,
    call: &SubsonicCall,
    heart: &HeartOutcome,
    sources: &[HeartDownloadStep],
    who: Option<&str>,
    album_id: &str,
) {
    if let HeartOutcome::Save { user, request } = heart {
        save_album(state, user, album_id).await;
        if let Some(full) = request {
            ask_for_copy(state, user, album_id, RequestKind::Album, full).await;
        }
        return;
    }

    if !sources.iter().any(|step| step.album_enabled == Some(true)) {
        info!("Starred album {album_id} but no album-heart source is enabled; ignoring");
        return;
    }
    let Some(who) = who else {
        info!("Starred album {album_id} but nobody was named to download it for; ignoring");
        return;
    };

    // No storage-mode gate here, unlike the song branch. That gate exists because
    // Permanent mode already downloads a song when it is played; an album star is
    // a request for tracks the user has NOT played, so it must work in every mode.
    let album_provider = state
        .local_library
        .parse_song_id(album_id)
        .1
        .unwrap_or_else(|| SoulseekMetadataService::PROVIDER_NAME.to_string());

    info!("Starring external album {album_id}, triggering full album download");

    let metadata = state.music_metadata.clone();
    let (provider, album) = (album_provider.clone(), album_id.to_string());
    tokio::spawn(async move {
        // Log the size up front: downloads are serialized, so a large album is
        // a multi-hour job and the user should be able to see what they started.
        let album = metadata.get_album(&provider, &album).await;
        info!(
            "Album star: '{}' by {} has {} track(s); downloads run one at a time",
            album.as_ref().map_or("", |a| a.title.as_str()),
            album.as_ref().map_or("", |a| a.artist.as_str()),
            album.as_ref().map_or(0, |a| a.songs.len())
        );
    });

    // An empty exclude means "download every track". The engine already skips
    // tracks that are downloaded or in flight and isolates per-track failures.
    //
    // The progress list is claimed first, so the chain's first step already has a row
    // to move. Its name is the one the request signed in as (for an API key, its owner
    // as Navidrome names it), not RequesterFor: it decides who may see the row, and it
    // is never written anywhere.
    let target = match heart {
        HeartOutcome::Download(target) => target.clone(),
        HeartOutcome::Save { .. } | HeartOutcome::SaveLink => AcquisitionTarget::Shared,
    };
    let from_octo_app = StarOnArrival::is_octo_app(call.param_opt("c"));
    // Held before the download is queued, so one that finishes at once still finds it. A
    // member's album songs are starred for them one by one where they land.
    if target == AcquisitionTarget::Shared
        && let Some(credential) = favorite_credential(state, call)
    {
        if from_octo_app {
            state
                .star_on_arrival
                .hold_added_album(&album_provider, album_id, &credential, Some(who));
        } else {
            state
                .star_on_arrival
                .hold_album(&album_provider, album_id, &credential, Some(who));
        }
    }
    // Where only the person's own sign-in can say whether the album is theirs, it is asked now,
    // with this call's sign-in, each call within PERSON_WAIT; the chain takes the answer. A
    // member's album comes song by song into the family pool, outside this check.
    if target == AcquisitionTarget::Shared {
        crate::services::manage::wanted_hearts::ask_album_heart_as_person(
            state,
            call.proxy.clone(),
            &call.parameters,
            who,
            &album_provider,
            album_id,
        )
        .await;
    }
    state
        .heart_acquisition_coordinator
        .begin_album(&album_provider, album_id, Some(who));
    state.heart_acquisition_coordinator.queue_album_for(
        &album_provider,
        album_id,
        requester_for(Some(who)).as_deref(),
        target,
    );
}

/// A heart on an outside song: a saved link for a member, else a permanent download and,
/// outside Octo's own apps, a favorite once it lands. Answers the download, held and tracked,
/// for the caller to queue; `None` for a saved link or a heart nobody was named for.
async fn star_outside_song(
    state: &AppState,
    call: &SubsonicCall,
    heart: &HeartOutcome,
    who: Option<&str>,
    item_id: &str,
    arrived: u64,
) -> Option<SongHeart> {
    let (_, provider, external_id) = state.local_library.parse_song_id(item_id);
    let provider = provider.unwrap_or_default();
    let external_id = external_id.unwrap_or_default();

    if let HeartOutcome::Save { user, request } = heart {
        save_song(state, user, item_id, &provider, &external_id).await;
        if let Some(full) = request {
            ask_for_copy(state, user, item_id, RequestKind::Song, full).await;
        }
        return None;
    }
    let Some(who) = who else {
        info!("Starred song {item_id} but nobody was named to download it for; ignoring");
        return None;
    };
    let target = match heart {
        HeartOutcome::Download(target) => target.clone(),
        HeartOutcome::Save { .. } | HeartOutcome::SaveLink => AcquisitionTarget::Shared,
    };

    // No storage-mode gate any more. It used to exclude Permanent on the grounds
    // that playing a track there already downloads it, but that was only ever true
    // through the blocking play path: so in Permanent mode a star fell through to
    // the relay and errored on an id Navidrome has never seen.
    //
    // Stars ride the queue's own channel: explicit user intent is never shed under
    // load the way a play is, and the request carries the album-walk flag rather
    // than inheriting whatever a concurrent play happened to ask for.
    info!("Starring external song {item_id}, queueing permanent download");

    // Keyed by what the pipeline knows, labeled with the id the client starred so the
    // app can find its row. Named from the routing, which a heart keeps in the registry (a
    // decoded id is registered now, so what was heard of it is found).
    let routing = state
        .external_id_registry
        .resolve_song(&external_id, true)
        .map(|r| r.snapshot());
    let from_octo_app = StarOnArrival::is_octo_app(call.param_opt("c"));
    let credential = favorite_credential(state, call);
    let coordinator = &state.heart_acquisition_coordinator;
    #[cfg(test)]
    crate::services::common::heart_take_back::HeartBook::pause(
        &coordinator.heart_book().seams.before_star_section,
    )
    .await;
    // The waiting favorite, the lifted Delete and the row are made together with the heart's
    // run, so an unstar sees all of them or none of them.
    let section = coordinator.star_section(&provider, &external_id, who, arrived, || {
        // Held before the download is queued, so one that finishes at once still finds it. The
        // starred id is kept with it, so the caller's starred lists show the song meanwhile.
        if let Some(credential) = &credential {
            if from_octo_app {
                state.star_on_arrival.hold_added_song(
                    &provider,
                    &external_id,
                    item_id,
                    credential,
                    Some(who),
                );
            } else {
                state.star_on_arrival.hold_starred_song(
                    &provider,
                    &external_id,
                    item_id,
                    credential,
                    Some(who),
                );
            }
        }
        // A heart asks for the song again, so a Delete that kept it from downloading no longer does.
        if let Some((artist, title)) = routing
            .as_ref()
            .and_then(|r| r.artist.as_deref().zip(r.title.as_deref()))
            && state.library_action_journal.allow_song(artist, title) > 0
        {
            info!("A heart on '{artist} - {title}' lifts its Delete from disk, so it downloads again");
        }
        state.acquisition_tracker.begin(
            &provider,
            &external_id,
            Some(item_id),
            Some(who),
            routing.as_ref().and_then(|r| r.artist.as_deref()),
            routing.as_ref().and_then(|r| r.title.as_deref()),
            routing.as_ref().and_then(|r| r.album.as_deref()),
        );
    });
    #[cfg(test)]
    crate::services::common::heart_take_back::HeartBook::pause(
        &coordinator.heart_book().seams.after_star_section,
    )
    .await;
    let Some(run) = section else {
        info!("{who}'s heart on {item_id} arrived before an unstar that took it back; nothing is queued");
        return None;
    };
    Some(SongHeart {
        provider,
        external_id,
        item_id: item_id.to_string(),
        target,
        run: parking_lot::Mutex::new(run),
    })
}

/// The album that follows a hearted outside song, when DownloadAlbumOnSongStar is on, the song
/// names one, and a source takes album hearts.
fn album_to_follow(
    state: &AppState,
    sources: &[HeartDownloadStep],
    item_id: &str,
    external_id: &str,
) -> Option<String> {
    if !state.settings.current().subsonic.download_album_on_song_star {
        return None;
    }
    if let Some(routing) = state
        .external_id_registry
        .lookup(external_id)
        .map(|r| r.snapshot())
    {
        let is_soundcloud = routing.discovery_source.as_deref()
            == Some(crate::services::discovery_sources::SOUNDCLOUD_LABEL)
            || routing
                .stream_ref
                .as_deref()
                .is_some_and(|stream_ref| stream_ref.trim().starts_with("sc:"));
        if is_soundcloud {
            info!(
                "Starred song {item_id} with DownloadAlbumOnSongStar on, but SoundCloud tracks are saved on their own; only the song is fetched"
            );
            return None;
        }
        let is_bandcamp = routing.discovery_source.as_deref()
            == Some(crate::services::discovery_sources::BANDCAMP_LABEL)
            || routing
                .stream_ref
                .as_deref()
                .is_some_and(|stream_ref| stream_ref.trim().starts_with("bc:"));
        if is_bandcamp
            && !routing
                .album_stream_ref
                .as_deref()
                .is_some_and(|album_ref| album_ref.trim().starts_with("bc:a:"))
        {
            info!(
                "Starred song {item_id} with DownloadAlbumOnSongStar on, but the Bandcamp row names no album page; only the song is fetched"
            );
            return None;
        }
        let is_discovery = routing.discovery_source.is_some() || routing.has_stream_ref();
        if is_discovery && routing.album.as_deref().is_none_or(is_blank) {
            info!(
                "Starred song {item_id} with DownloadAlbumOnSongStar on, but the discovery row names no album; only the song is fetched"
            );
            return None;
        }
        if routing.has_stream_ref() && !is_bandcamp {
            info!(
                "Starred song {item_id} with DownloadAlbumOnSongStar on, but its source has no album page; only the song is fetched"
            );
            return None;
        }
    }
    let Some(album_id) = album_of_song(state, external_id) else {
        info!(
            "Starred song {item_id} with DownloadAlbumOnSongStar on, but Octo knows no album for it; only the song is fetched"
        );
        return None;
    };
    if !sources.iter().any(|step| step.album_enabled == Some(true)) {
        info!(
            "Starred song {item_id} with DownloadAlbumOnSongStar on, but no album-heart source is enabled; only the song is fetched"
        );
        return None;
    }
    info!("Starred song {item_id} with DownloadAlbumOnSongStar on; album {album_id} follows it");
    Some(album_id)
}

/// Whether `album_id` is a Bandcamp album route whose page must be read before its follow is
/// queued.
fn is_discovery_album(state: &AppState, album_id: &str) -> bool {
    state
        .external_id_registry
        .lookup(album_id)
        .map(|routing| routing.snapshot())
        .is_some_and(|routing| {
            routing
                .stream_ref
                .as_deref()
                .is_some_and(|stream_ref| stream_ref.trim().starts_with("bc:a:"))
        })
}

/// Whether the Bandcamp album page lists at least one track, so an album heart has something to
/// walk. A challenged or missing page leaves only the song heart.
async fn discovery_album_ready(state: &AppState, album_id: &str) -> bool {
    state
        .music_metadata
        .get_album(SoulseekMetadataService::PROVIDER_NAME, album_id)
        .await
        .is_some_and(|album| {
            album
                .songs
                .iter()
                .any(|song| song.external_id.as_deref().is_some_and(|id| !id.is_empty()))
        })
}

/// The album id a client sees beside an outside song, minted the same way the song row mints
/// it: the song's album, or its title when it has none (a single, which the album lookup then
/// resolves to the real release). `None` for an id the registry does not know.
fn album_of_song(state: &AppState, external_id: &str) -> Option<String> {
    let routing = state.external_id_registry.lookup(external_id)?.snapshot();
    let artist = routing.artist.filter(|a| !is_blank(a))?;
    let album = routing
        .album
        .filter(|a| !is_blank(a))
        .or(routing.title)
        .filter(|a| !is_blank(a))?;
    Some(state.external_id_registry.register(SoulseekRouting {
        kind: RoutingKind::Album,
        artist: Some(artist),
        album: Some(album),
        stream_ref: routing.album_stream_ref.clone(),
        discovery_source: routing.discovery_source.clone(),
        ..Default::default()
    }))
}

/// Saves an outside song for a family member as a link (it plays from its source and shows in
/// their starred lists).
async fn save_song(state: &AppState, user: &str, item_id: &str, provider: &str, external_id: &str) {
    let song = state.metadata_service.get_song(provider, external_id).await;
    let routing = state
        .external_id_registry
        .lookup(external_id)
        .map(|r| r.snapshot());
    let text = |from_song: Option<&str>, from_routing: Option<&str>| {
        from_song
            .filter(|t| !t.is_empty())
            .or(from_routing)
            .unwrap_or_default()
            .to_string()
    };
    let saved = SavedSong {
        id: item_id.to_string(),
        title: text(
            song.as_ref().map(|s| s.title.as_str()),
            routing.as_ref().and_then(|r| r.title.as_deref()),
        ),
        artist: text(
            song.as_ref().map(|s| s.artist.as_str()),
            routing.as_ref().and_then(|r| r.artist.as_deref()),
        ),
        album: text(
            song.as_ref().map(|s| s.album.as_str()),
            routing.as_ref().and_then(|r| r.album.as_deref()),
        ),
        cover_art: item_id.to_string(),
        duration: song
            .as_ref()
            .and_then(|s| s.duration)
            .or_else(|| routing.as_ref().and_then(|r| r.duration))
            .map_or(0, i64::from),
        explicit: song.as_ref().and_then(|s| s.explicit_content_lyrics).unwrap_or(0),
        saved: Utc::now(),
    };
    if state.family_saved.add(user, saved) {
        info!("FAMILY {user} saved {item_id}");
    }
}

/// Saves an outside album for a family member as a link.
async fn save_album(state: &AppState, user: &str, album_id: &str) {
    let provider = state
        .local_library
        .parse_song_id(album_id)
        .1
        .unwrap_or_else(|| SoulseekMetadataService::PROVIDER_NAME.to_string());
    let album = state.metadata_service.get_album(&provider, album_id).await;
    let saved = SavedAlbum {
        id: album_id.to_string(),
        name: album.as_ref().map(|a| a.title.clone()).unwrap_or_default(),
        artist: album.as_ref().map(|a| a.artist.clone()).unwrap_or_default(),
        cover_art: album_id.to_string(),
        song_count: album.as_ref().map_or(0, |a| a.songs.len() as i64),
        year: album.as_ref().and_then(|a| a.year),
        saved: Utc::now(),
    };
    if state.family_saved.add_album(user, saved) {
        info!("FAMILY {user} saved album {album_id}");
    }
}

/// A family member whose library is full asks for a copy instead of downloading one.
async fn ask_for_copy(state: &AppState, user: &str, id: &str, kind: RequestKind, why: &str) {
    match state
        .family_request_service
        .create(user, id, RequestQuality::Best, Some(kind))
        .await
    {
        Ok(request) => info!("FAMILY {why}: {user} asked for a copy of {id} ({})", request.id),
        Err(e) => info!("FAMILY {user} could not ask for a copy of {id}: {e}"),
    }
}

/// `unstar`: repeated ids and comma lists are taken one by one. Outside ids are answered by
/// Octo: a saved song or album is forgotten (a family member's, or the signed-in caller's own
/// link once Navidrome accepts the sign-in), and a heart still waiting for its download is
/// dropped, so the song leaves the caller's starred lists. Library ids go to
/// Navidrome together. A request with no outside id, or only outside ids Octo holds nothing
/// for, goes where it always went.
pub async fn unstar(State(state): State<AppState>, req: Request) -> axum::response::Response {
    let member = family_caller(req.extensions())
        .filter(|caller| caller.managed)
        .map(|caller| caller.user.clone());
    let (parts, body) = req.into_parts();
    let body = match crate::http::rest_body::read_rest_body(&state, &parts, body, MAX_REQUEST_BODY).await {
        Ok(body) => body,
        Err(refused) => return refused,
    };
    let call = SubsonicCall::from_parts(&state, &parts, body.clone());
    let format = call.format();
    let raw_song_ids: Vec<String> = sent_ids(&call, "id")
        .into_iter()
        .map(|id| unwrap_find_external_id(&state, id))
        .collect();
    state.imports.forget_cached_songs(&raw_song_ids);
    let ids: Vec<(&str, String)> = raw_song_ids
        .into_iter()
        .map(|id| ("id", id))
        .chain(
            ["albumId", "artistId"]
                .into_iter()
                .flat_map(|key| sent_ids(&call, key).into_iter().map(move |id| (key, id))),
        )
        .collect();
    // Numbered as it arrives, so a heart of one of its songs that arrives later is newer.
    let arrival = state
        .heart_acquisition_coordinator
        .arrive_unstar(&outside_songs(&state, &ids));
    // One sign-in check for the whole request, which every block below reads.
    let sign_in = SignIn::new();
    let claimed = member
        .is_none()
        .then(|| bound_name(&state, &call))
        .filter(|name| !name.is_empty() && state.family_saved.has_any(name));
    let saved_by = member.as_deref().or(claimed.as_deref());
    let is_outside = |id: &str| {
        saved_by.is_some_and(|user| state.family_saved.is_saved(user, id))
            || state.local_library.parse_song_id(id).0
    };
    let (sent_outside, mut library): (Vec<(&str, String)>, Vec<(&str, String)>) =
        ids.into_iter().partition(|(_, id)| is_outside(id));
    // An outside song whose library copy a heart made the favorite: taking the heart back takes
    // back the copy's favorite. Ids are forgotten once Navidrome takes the unstar.
    let landed = landed_holder(&state, &call).await;
    let mut outside: Vec<(&str, String)> = Vec::new();
    let mut taken_back: Vec<String> = Vec::new();
    for (key, id) in sent_outside {
        let copy = landed
            .as_deref()
            .filter(|_| key == "id")
            .and_then(|holder| state.star_on_arrival.landed_copy(&id, holder));
        match copy {
            Some(copy) => {
                library.push(("id", copy));
                taken_back.push(id);
            }
            None => outside.push((key, id)),
        }
    }
    for copy in liked_copies(&state, &call, &outside).await {
        if !library.iter().any(|(_, id)| *id == copy) {
            library.push(("id", copy));
        }
    }
    let mapped = !taken_back.is_empty();
    if landed.is_some() {
        taken_back.extend(library.iter().map(|(_, id)| id.clone()));
    }
    let forget = landed.as_deref().map(|holder| (holder, taken_back.as_slice()));
    // The waiting hearts among the outside ids, by their pipeline key.
    let held: Vec<(String, String)> = outside
        .iter()
        .filter_map(|(_, id)| {
            let (_, provider, external_id) = state.local_library.parse_song_id(id);
            Some((provider?, external_id?))
        })
        .filter(|(provider, external_id)| state.star_on_arrival.holds_song(provider, external_id))
        .collect();
    // Hearts held for an answer, a proof or the person, from every client: the caller leaves
    // each hold of the song, and a hold nobody is left in ends.
    let in_holds: Vec<(String, String)> = outside
        .iter()
        .filter(|(key, _)| *key == "id")
        .filter_map(|(_, id)| {
            let (_, provider, external_id) = state.local_library.parse_song_id(id);
            Some((provider?, external_id?))
        })
        .filter(|(provider, external_id)| {
            !state
                .soulseek_holds
                .records_for(&track_base_key(provider, external_id))
                .is_empty()
        })
        .collect();
    // Hearted albums with held tracks: the caller leaves each, and a held track nobody is left in
    // is deleted. An album comes under albumId, though some clients send it as id.
    let is_album = |key: &str, id: &str| {
        key == "albumId" || (key == "id" && routing_kind(&state, id) == Some(RoutingKind::Album))
    };
    let album_holds_of = || -> Vec<(String, String)> {
        outside
            .iter()
            .filter(|(key, id)| is_album(key, id))
            .map(|(_, id)| {
                let provider = state
                    .local_library
                    .parse_song_id(id)
                    .1
                    .unwrap_or_else(|| SoulseekMetadataService::PROVIDER_NAME.to_string());
                (provider, id.clone())
            })
            .filter(|(provider, id)| {
                let album_key = crate::services::common::acquisition_tracker::key_of(provider, id);
                // A saved heart of the album is taken back with it, held or not.
                state.heart_acquisition_coordinator.has_album_heart(provider, id)
                    || state.soulseek_holds.snapshot().iter().any(|record| {
                        record
                            .album_track
                            .as_ref()
                            .is_some_and(|track| track.album_key == album_key)
                            || (record.kind == crate::services::common::HeldKind::Album
                                && record.external_id == *id)
                    })
            })
            .collect()
    };
    // Every un-hearted outside song and album leaves the Lidarr follow its heart is on, held or
    // not: a follow nobody's heart is on any more ends.
    let followed_of = || -> Vec<(String, String)> {
        outside
            .iter()
            .filter_map(|(key, id)| {
                if is_album(key, id) {
                    let provider = state
                        .local_library
                        .parse_song_id(id)
                        .1
                        .unwrap_or_else(|| SoulseekMetadataService::PROVIDER_NAME.to_string());
                    return Some((provider, id.clone()));
                }
                if *key != "id" {
                    return None;
                }
                let (_, provider, external_id) = state.local_library.parse_song_id(id);
                Some((provider?, external_id?))
            })
            .filter(|(provider, id)| state.lidarr_hearts.follows_heart(provider, id))
            .collect()
    };
    // A heart taken back while its download runs: its holds go now and again when its download's
    // work ends. Hearts held for an answer, a proof or the person, from every client: the caller
    // leaves each hold of the song, and a hold nobody is left in ends.
    let songs = outside_songs(&state, &outside);
    let album_holds = album_holds_of();
    let followed = followed_of();
    // Every un-hearted outside album whose waiting favorite someone's star left held.
    let albums: Vec<(String, String)> = outside
        .iter()
        .filter(|(key, id)| is_album(key, id))
        .map(|(_, id)| {
            let provider = state
                .local_library
                .parse_song_id(id)
                .1
                .unwrap_or_else(|| SoulseekMetadataService::PROVIDER_NAME.to_string());
            (provider, id.clone())
        })
        .filter(|(provider, id)| state.star_on_arrival.holds_album(provider, id))
        .collect();
    // What a family member's un-heart forgets: every outside id the request carried.
    let saved: Vec<String> = outside.iter().map(|(_, id)| id.clone()).collect();
    let saver: Option<String> = claimed
        .as_deref()
        .filter(|user| saved.iter().any(|id| state.family_saved.is_saved(user, id)))
        .map(str::to_string);
    // Whether today's blocks would ask Navidrome and name the caller anyway.
    let today_asks = !in_holds.is_empty()
        || !held.is_empty()
        || !album_holds.is_empty()
        || !followed.is_empty()
        || !albums.is_empty();
    let coordinator = &state.heart_acquisition_coordinator;
    let name = bound_name(&state, &call);
    #[cfg(test)]
    let take_back_off = coordinator
        .heart_book()
        .seams
        .take_back_off
        .load(std::sync::atomic::Ordering::SeqCst);
    #[cfg(not(test))]
    let take_back_off = false;
    let wanted = !take_back_off && !name.is_empty() && coordinator.take_back_wanted(&songs, &name, &arrival);
    let acts = wanted || today_asks;
    let mut taken = Taken::default();
    let mut links_gone = false;
    if acts || (member.is_some() && !saved.is_empty()) || saver.is_some() {
        // Nothing below reaches Navidrome, so the sign-in is checked once, before a heart is
        // dropped, and only when something would act.
        let refused = if (acts || saver.is_some()) && member.is_none() {
            match sign_in.refusal(&state, &call, &format).await {
                Ok(None) => None,
                Ok(Some(refused)) => Some(refused),
                Err(error) => Some(error.into_response()),
            }
        } else {
            None
        };
        match refused {
            Some(refused) if today_asks || saver.is_some() => return refused,
            // Only a running heart was named: the request goes where it always went.
            Some(_) => {}
            None => {
                let signed_in = if today_asks {
                    signed_in_user(&state, &call).await.ok()
                } else {
                    None
                };
                let named = signed_in.is_some() || !today_asks;
                let who = bound_name(&state, &call);
                // Acting only as the name today's own lookup gave too, where today asks.
                let bound = named
                    && acts
                    && !take_back_off
                    && !who.is_empty()
                    && signed_in
                        .as_deref()
                        .is_none_or(|today| octo_core::common::dotnet::eq_ignore_case(today.trim(), &who));
                let holder = match (SubsonicCredential::from(&call.parameters), signed_in.as_deref()) {
                    (Some(credential), Some(user)) => {
                        Some(StarOnArrival::holder_name(&credential, Some(user)))
                    }
                    _ => None,
                };
                taken = take_back_hearts(
                    &state,
                    &TakeBackWho {
                        bound: bound.then_some(who.as_str()),
                        signed_in: signed_in.as_deref(),
                        holder: holder.as_deref(),
                    },
                    &Hearts {
                        songs: &songs,
                        in_holds: &in_holds,
                        held: &held,
                        album_holds: &album_holds,
                        albums: &albums,
                        followed: &followed,
                        saved: &saved,
                    },
                    member.as_deref().or(saver.as_deref()),
                    &arrival,
                )
                .await;
                links_gone = saver.is_some();
            }
        }
    }

    if !mapped
        && taken.acted.is_empty()
        && taken.skipped.is_empty()
        && (outside.is_empty() || (member.is_none() && !links_gone && library.is_empty() && held.is_empty()))
    {
        return match member {
            None => {
                if let Some((holder, ids)) = forget
                    && !ids.is_empty()
                    && matches!(sign_in.refusal(&state, &call, &format).await, Ok(None))
                {
                    let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
                    state.star_on_arrival.forget_landed(&ids, holder);
                }
                crate::http::catch_all::catch_all(State(state), Request::from_parts(parts, Body::from(body)))
                    .await
            }
            Some(_) => relay_unstar(&state, &call, &format, None, forget).await,
        };
    }

    if library.is_empty() {
        return state
            .subsonic_response_builder
            .create_response(&format, "unstar")
            .into_response();
    }
    relay_unstar(&state, &call, &format, Some(library.as_slice()), forget).await
}

/// The outside songs among `ids` (under "id", not albums), by provider and id.
fn outside_songs(state: &AppState, ids: &[(&str, String)]) -> Vec<(String, String)> {
    ids.iter()
        .filter(|(key, id)| *key == "id" && routing_kind(state, id) != Some(RoutingKind::Album))
        .filter_map(|(_, id)| match state.local_library.parse_song_id(id) {
            (true, Some(provider), Some(external_id)) => Some((provider, external_id)),
            _ => None,
        })
        .collect()
}

/// The name the take-back acts as, bound to the credential the sign-in check reads: `u` when it is
/// given, else the owner Navidrome named for the request's API key; never a header token.
fn bound_name(state: &AppState, call: &SubsonicCall) -> String {
    if let Some(user) = call.param_opt("u").map(str::trim).filter(|user| !user.is_empty()) {
        return user.to_string();
    }
    state
        .request_identity
        .cached_owner(&call.parameters)
        .map(|owner| owner.trim().to_string())
        .unwrap_or_default()
}

/// Relays an unstar to Navidrome: the request as sent, or with only `library` as its ids. Once
/// Navidrome took it, the listener's lists read their hearts again, and the ids in `forget` no
/// longer read as favorites through a heart.
async fn relay_unstar(
    state: &AppState,
    call: &SubsonicCall,
    format: &str,
    library: Option<&[(&str, String)]>,
    forget: Option<(&str, &[String])>,
) -> axum::response::Response {
    let relayed = match library {
        None => call.proxy.relay("rest/unstar", &call.parameters).await,
        Some(library) => {
            let mut pairs: Vec<(String, String)> = call
                .parameters
                .iter()
                .filter(|(key, _)| !matches!(key.as_str(), "id" | "albumId" | "artistId"))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            pairs.extend(library.iter().map(|(key, id)| (key.to_string(), id.clone())));
            call.proxy
                .relay("rest/unstar", pairs.iter().map(|(k, v)| (k, v)))
                .await
        }
    };
    match relayed {
        Ok(result) => {
            let accepted = is_successful_subsonic_response(&result.body, format);
            if accepted && let Some((holder, ids)) = forget {
                let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
                state.star_on_arrival.forget_landed(&ids, holder);
            }
            if library.is_some()
                && accepted
                && let Some(username) = listener(state, call).await
            {
                state.generated_playlists.forget_marks(&username);
            }
            let content_type = result
                .content_type
                .unwrap_or_else(|| format!("application/{format}"));
            file(result.body, &content_type)
        }
        Err(e) => state
            .subsonic_response_builder
            .create_error(format, 0, &format!("Error connecting to Subsonic server: {e}"))
            .into_response(),
    }
}

/// `getStarred` and `getStarred2`: Navidrome's answer, with the outside songs the caller hearted
/// that are still waiting for their download, as outside songs are shaped everywhere else, and
/// the songs and albums found online the caller keeps as saved links (a managed family member's
/// links join through the family rule instead). An app that reads its favorites from here keeps
/// the heart until the file lands and Navidrome's own favorite takes over. Under Outside music Off
/// nothing is added; with nothing to add, the answer is Navidrome's as it came.
pub async fn get_starred(State(state): State<AppState>, req: Request) -> axum::response::Response {
    let managed = family_caller(req.extensions()).is_some_and(|caller| caller.managed);
    let links = !managed && !state.family_saved.is_empty();
    if !state.settings.current().subsonic.outside_music.shows_outside()
        || (!state.star_on_arrival.holds_any_song() && !links)
    {
        return crate::http::catch_all::catch_all(State(state), req).await;
    }
    let (parts, body) = req.into_parts();
    let body = match crate::http::rest_body::read_rest_body(&state, &parts, body, MAX_REQUEST_BODY).await {
        Ok(body) => body,
        Err(refused) => return refused,
    };
    let call = SubsonicCall::from_parts(&state, &parts, body.clone());
    let saver = if links {
        state
            .request_identity
            .username(&call.parameters, &call.proxy)
            .await
            .ok()
            .flatten()
            .filter(|name| state.family_saved.has_any(name))
    } else {
        None
    };
    if !state.star_on_arrival.holds_any_song() && saver.is_none() {
        return crate::http::catch_all::catch_all(State(state), Request::from_parts(parts, Body::from(body)))
            .await;
    }
    let container = if parts.uri.path().to_ascii_lowercase().contains("getstarred2") {
        "starred2"
    } else {
        "starred"
    };
    let answer =
        crate::http::catch_all::catch_all(State(state.clone()), Request::from_parts(parts, Body::from(body)))
            .await;
    with_starred_joins(&state, &call, container, saver.as_deref(), answer).await
}

async fn with_starred_joins(
    state: &AppState,
    call: &SubsonicCall,
    container: &str,
    saver: Option<&str>,
    answer: axum::response::Response,
) -> axum::response::Response {
    if answer.status() != StatusCode::OK || answer.headers().contains_key(header::CONTENT_ENCODING) {
        return answer;
    }
    let Ok(who) = signed_in_user(state, call).await else {
        return answer;
    };
    let waiting = match SubsonicCredential::from(&call.parameters) {
        Some(credential) => state
            .star_on_arrival
            .waiting_songs(&StarOnArrival::holder_name(&credential, Some(&who))),
        None => Vec::new(),
    };
    let saved_songs = saver
        .map(|name| state.family_saved.list(name))
        .unwrap_or_default();
    let saved_albums = saver
        .map(|name| state.family_saved.albums(name))
        .unwrap_or_default();
    if waiting.is_empty() && saved_songs.is_empty() && saved_albums.is_empty() {
        return answer;
    }
    let (mut parts, body) = answer.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, STARRED_ANSWER_LIMIT).await else {
        return StatusCode::BAD_GATEWAY.into_response();
    };
    let songs = waiting_hearts(state, &waiting).await;
    // The outside rows of a starred answer are a list its songs are played from.
    state.next_up_lists.register(
        &who,
        crate::services::soulseek::next_up_lists::ListKind::Starred,
        songs
            .iter()
            .map(|(song, _)| song.id.clone())
            .chain(saved_songs.iter().map(|saved| saved.id.clone()))
            .collect(),
    );
    let builder = &state.subsonic_response_builder;
    let edited = edit(
        &bytes,
        |response| {
            if response.get("status").and_then(Value::as_str) != Some("ok") {
                return false;
            }
            if !songs.is_empty() {
                let holder = response
                    .entry(container)
                    .or_insert_with(|| Value::Object(Default::default()));
                let Some(holder) = holder.as_object_mut() else {
                    return false;
                };
                let list = holder.entry("song").or_insert_with(|| Value::Array(Vec::new()));
                let Some(list) = list.as_array_mut() else {
                    return false;
                };
                let known: Vec<String> = list
                    .iter()
                    .filter_map(|row| row.get("id").and_then(Value::as_str).map(str::to_string))
                    .collect();
                for (song, starred) in &songs {
                    if known.contains(&song.id) {
                        continue;
                    }
                    let mut fields = builder.convert_song_to_json(song);
                    fields.insert("starred".into(), starred_time(starred).into());
                    list.push(Value::Object(fields));
                }
            }
            join_saved_json(response, builder, container, &saved_songs, &saved_albums)
        },
        |root| {
            if root.attribute("status") != Some("ok") {
                return false;
            }
            if !songs.is_empty() {
                let ns = root.namespace.clone();
                if !root.elements().any(|e| e.name == container) {
                    root.push(XElement::in_namespace(ns.as_deref(), container));
                }
                let Some(holder) = root.elements_mut().find(|e| e.name == container) else {
                    return false;
                };
                let known: Vec<String> = holder
                    .elements()
                    .filter_map(|e| e.attribute("id").map(str::to_string))
                    .collect();
                for (song, starred) in &songs {
                    if known.contains(&song.id) {
                        continue;
                    }
                    let mut element = builder.convert_song_to_xml(song, ns.as_deref());
                    element.set_attr("starred", starred_time(starred));
                    holder.push(element);
                }
            }
            join_saved_xml(root, builder, container, &saved_songs, &saved_albums)
        },
    );
    let bytes = match edited {
        Edit::Changed(changed) => Bytes::from(changed),
        Edit::Unchanged | Edit::Unreadable => bytes,
    };
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.remove(header::TRANSFER_ENCODING);
    axum::response::Response::from_parts(parts, Body::from(bytes))
}

/// The largest starred answer read to add the waiting hearts to.
const STARRED_ANSWER_LIMIT: usize = 64 * 1024 * 1024;

/// Each waiting heart as the outside song it is, with when it was hearted: what the metadata
/// already knows of it, else what its routing remembers. Nothing new is looked up.
async fn waiting_hearts(state: &AppState, waiting: &[WaitingStar]) -> Vec<(Song, DateTime<Utc>)> {
    let mut songs = Vec::new();
    let mut times = Vec::new();
    for heart in waiting {
        let (_, provider, external_id) = state.local_library.parse_song_id(&heart.song_id);
        let known = state
            .music_metadata
            .get_song(
                provider.as_deref().unwrap_or_default(),
                external_id.as_deref().unwrap_or_default(),
            )
            .await;
        let song = match known {
            Some(mut song) => {
                song.id = heart.song_id.clone();
                song
            }
            None => {
                let routing = state
                    .external_id_registry
                    .lookup(&heart.song_id)
                    .map(|r| r.snapshot());
                let text = |pick: fn(&SoulseekRouting) -> Option<&String>| {
                    routing.as_ref().and_then(pick).cloned().unwrap_or_default()
                };
                Song {
                    id: heart.song_id.clone(),
                    title: text(|r| r.title.as_ref()),
                    artist: text(|r| r.artist.as_ref()),
                    album: text(|r| r.album.as_ref()),
                    duration: routing.as_ref().and_then(|r| r.duration).filter(|d| *d > 0),
                    is_local: false,
                    ..Default::default()
                }
            }
        };
        songs.push(song);
        times.push(heart.starred_at);
    }
    state.music_metadata.refresh_outside_songs(&mut songs);
    songs.into_iter().zip(times).collect()
}

fn starred_time(at: &DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Star ratings.
///
/// Two jobs, in this order and never the other way round:
///
/// 1. ALWAYS relay to Navidrome and return ITS response verbatim. A rating the server did
///    not record snaps back in the client on the next refresh, and rating a track is a
///    legitimate thing to do for its own sake. Octo reading meaning into it must never cost
///    the user the rating itself.
/// 2. Only then, if library actions are on, the rating maps to an enabled action and the
///    user is on the allowlist, queue it. Queue, not execute: nothing that removes a file
///    runs inside a request.
///
/// Before this there was no handler at all and setRating fell through to the catch-all,
/// where an Octo id became a synthetic OK that never reached Navidrome. That behavior is
/// preserved exactly.
pub async fn set_rating(State(state): State<AppState>, req: Request) -> AppResult {
    let call = match SubsonicCall::read(&state, req).await {
        Ok(call) => call,
        Err(response) => return Ok(response),
    };
    let format = call.format();
    let item_id = call.param("id").to_string();
    state.imports.forget_cached_songs(std::slice::from_ref(&item_id));
    let rating_text = call.param("rating").to_string();
    let builder = &state.subsonic_response_builder;

    // An external id is not a Navidrome song, and relaying one errors "data not found".
    if !item_id.is_empty() && state.local_library.parse_song_id(&item_id).0 {
        // Octo's own server keeps a saved outside song's rating; otherwise nothing takes it, so a
        // ping is the auth check before the listener's radio changes.
        if let Some(external_stars) = try_parse_int(&rating_text) {
            let kept_here = octo_keeps_outside_rating(&state, &item_id).await;
            let check = if kept_here {
                call.proxy.relay_safe("rest/setRating", &call.parameters).await
            } else {
                let mut auth = call.parameters.clone();
                auth.shift_remove("id");
                auth.shift_remove("rating");
                call.proxy.relay_safe("rest/ping", &auth).await
            };
            let accepted = check
                .as_ref()
                .is_some_and(|check| is_successful_subsonic_response(&check.body, &format));
            if kept_here
                && !accepted
                && let Some(refused) = check
            {
                let content_type = refused
                    .content_type
                    .unwrap_or_else(|| format!("application/{format}"));
                return Ok(file(refused.body, &content_type));
            }
            if accepted {
                let external_rater = listener_name(&state, &call).await;
                if !external_rater.is_empty() {
                    let external_rater = external_rater.as_str();
                    record_radio_ban(&state, &call, external_rater, &item_id, external_stars).await;
                    if external_stars == TOP_RATING {
                        state
                            .listening
                            .heart(external_rater, std::slice::from_ref(&item_id), Utc::now());
                    }
                }
            }
        }
        return Ok(builder.create_response(&format, "setRating").into_response());
    }

    let result = match call.proxy.relay("rest/setRating", &call.parameters).await {
        Ok(result) => result,
        Err(RelayError::Http(message)) => {
            return Ok(builder
                .create_error(
                    &format,
                    0,
                    &format!("Error connecting to Subsonic server: {message}"),
                )
                .into_response());
        }
        Err(other) => return Err(other.into()),
    };

    let accepted = is_successful_subsonic_response(&result.body, &format);
    let stars = try_parse_int(&rating_text).filter(|_| accepted && !item_id.is_empty());
    let rater = match stars {
        Some(_) => listener(&state, &call).await,
        None => None,
    };
    if let (Some(stars), Some(rater)) = (stars, rater.as_deref()) {
        state.generated_playlists.rated(rater, &item_id, i64::from(stars));
        record_radio_ban(&state, &call, rater, &item_id, stars).await;
        if stars == TOP_RATING {
            state
                .listening
                .heart(rater, std::slice::from_ref(&item_id), Utc::now());
        }
    }

    let policy = LibraryActionPolicy::for_run(
        &RunCaller::App { user: rater.clone() },
        &state.settings.current().library_actions,
    );
    if let Some(rating) = stars
        && let Some(definition) = policy.rating_action(rating)
    {
        act_on_rating(
            &state,
            &call,
            &item_id,
            rating,
            definition.action,
            rater.as_deref(),
            &policy,
        )
        .await;
    }

    let content_type = result
        .content_type
        .unwrap_or_else(|| format!("application/{format}"));
    Ok(file(result.body, &content_type))
}

/// Queues the action a rating asks for, signed in the way the rating came: u with t and s, a
/// password turned into a token first, or an API key. Navidrome accepting the rating with that
/// sign-in IS the auth check; Octo trusts it exactly as far as Navidrome just did. A rating that
/// gets no action, or only a rehearsal, is kept for the dashboard with the reason.
async fn act_on_rating(
    state: &AppState,
    call: &SubsonicCall,
    item_id: &str,
    rating: i32,
    action: LibraryAction,
    rater: Option<&str>,
    policy: &LibraryActionPolicy,
) {
    let worker = &state.library_action_rating_worker;
    let credential = SubsonicCredential::from(&call.parameters).map(|c| c.without_password());
    let queued = worker.check(rater).and_then(|()| {
        if action_saves_outside(action) {
            outside_saves(&state.settings.current()).map_err(RatingIgnored::OutsideMusic)?;
        }
        let (Some(username), Some(credential)) = (rater, credential) else {
            return Err(RatingIgnored::UnknownUser);
        };
        if !rating_in_scope(state, username, item_id) {
            return Err(RatingIgnored::OutsideNotices);
        }
        worker.try_enqueue(RatingActionRequest {
            action,
            navidrome_id: item_id.to_string(),
            username: username.to_string(),
            credential,
        })
    });
    let ignored = match queued {
        // A Keep rating is most often a plain "I love this song", so one that does nothing is
        // never kept or logged: it would crowd out the ratings that asked for a change.
        Err(_) if action == LibraryAction::Keep => return,
        Err(reason) => reason,
        // Keep touches no file, so a rehearsal changes nothing about it.
        Ok(()) if action != LibraryAction::Keep && policy.rehearse() => RatingIgnored::DryRun,
        Ok(()) => return,
    };
    let username = rater.unwrap_or_default().to_string();
    let at_utc = Utc::now();
    worker.note_ignored(IgnoredRating {
        at_utc,
        reason: ignored.reason(&username),
        username: username.clone(),
        song_id: item_id.to_string(),
        artist: None,
        title: None,
        rating,
        action,
    });
    // The song's name is looked up after the reply, so the rating never waits on it.
    let worker = worker.clone();
    let resolver = resolver(state, call);
    let parameters = call.parameters.clone();
    let song_id = item_id.to_string();
    tokio::spawn(async move {
        if let Some(song) = resolver.resolve_scrobble(&song_id, &parameters).await {
            worker.name_ignored(&username, &song_id, at_utc, &song.artist, &song.title);
        }
    });
}

/// The listener a request Navidrome accepted speaks for, named the way every request's identity
/// is: `u`, or for an API key sign-in its owner as Navidrome names it. None when there is nobody
/// to name or Navidrome could not be asked.
async fn octo_keeps_outside_rating(state: &AppState, item_id: &str) -> bool {
    state.settings.startup_mode().mode() == octo_core::settings::ServerMode::Octo
        && matches!(state.user_data.get_external_track(item_id).await, Ok(Some(_)))
}

async fn listener(state: &AppState, call: &SubsonicCall) -> Option<String> {
    state
        .request_identity
        .username(&call.parameters, &call.proxy)
        .await
        .ok()
        .flatten()
        .filter(|u| !u.is_empty())
}

/// One star keeps a song off this listener's radio; any other rating lifts that. Never fails the
/// rating itself: the radio is a side effect of it.
async fn record_radio_ban(state: &AppState, call: &SubsonicCall, username: &str, item_id: &str, stars: i32) {
    let resolver = resolver(state, call);
    if let Some(rated) = resolver.resolve_scrobble(item_id, &call.parameters).await {
        state
            .last_fm_radio_state
            .set_radio_ban(username, item_id, &rated.artist, &rated.title, stars == 1);
    }
    if stars == 1 {
        state.radio_outcomes.disliked(username, item_id, Utc::now());
    }
}

/// Whether a star is a command here. NoticeOnly: only on a track in one of Octo's notice
/// playlists, where the only reason to rate it is to answer (#47). Global: any track.
fn rating_in_scope(state: &AppState, username: &str, item_id: &str) -> bool {
    state.settings.current().library_actions.effective_ratings_scope() == LibraryRatingScope::Global
        || state.notice_queue.is_queued(username, item_id)
}

/// An integer parsed from text: surrounding white space and a sign are allowed.
fn try_parse_int(text: &str) -> Option<i32> {
    text.trim().parse::<i32>().ok()
}

/// Scrobbles a play. Plays of external songs go to Last.fm (when configured) and the radio's
/// listening profile; once Navidrome accepts the caller, the first id also prewarms the next
/// songs of a queue.
///
/// Library songs are relayed to Navidrome too, because real scrobbling
/// (last-played stats, the Now Playing panel) is the upstream's job. Outside
/// songs are not: Navidrome has no such media to record.
pub async fn scrobble(State(state): State<AppState>, req: Request) -> AppResult {
    // Numbered as it arrives, before any await, so a slower identity lookup never lets it move a
    // later start back.
    let start = state.prefetch.play_start();
    let caller = family_caller(req.extensions()).cloned();
    let address = ClientAddress::of(req.extensions());
    // The device the family gate found, read before the request is taken apart.
    let device_id = family_caller(req.extensions()).and_then(|caller| caller.device_id.clone());
    let call = match SubsonicCall::read(&state, req).await {
        Ok(call) => call,
        Err(response) => return Ok(response),
    };
    let mut ids = call.incoming.parameter_values("id");
    let submissions = call.incoming.parameter_values("submission");
    let mut times = call.incoming.parameter_values("time");
    if ids.is_empty()
        && let Some(single_id) = call.param_opt("id").filter(|id| !id.is_empty())
    {
        ids = vec![single_id.to_string()];
    }
    let id = ids.first().cloned().unwrap_or_default();
    let format = call.format();

    // The next songs of a radio queue start resolving only once Navidrome has accepted the
    // caller: an unchecked request never spends YouTube lookups.
    let prewarm_queue = || {
        if id.is_empty() {
            return;
        }
        let upcoming = state.radio_queues.get_upcoming_from(&id, 16);
        if !upcoming.is_empty() {
            debug!("scrobble {id}: prewarming next {} from queue", upcoming.len());
            let metadata = state.music_metadata.clone();
            // The next three outside songs first, with their streams resolved, so whichever
            // plays next starts from the shim's cache; then videos for the rest.
            tokio::spawn(async move {
                let readied = metadata
                    .prewarm_next_streams(&upcoming, NEXT_STREAMS_WARMED)
                    .await;
                let rest: Vec<String> = upcoming
                    .into_iter()
                    .filter(|song| !readied.contains(song))
                    .collect();
                metadata.prewarm_you_tube_ids_for_song_ids(&rest, 8).await;
            });
        }
    };

    // Library songs pass through so Navidrome's last-played/Now Playing stays accurate.
    // An outside id is not Navidrome's: relayed, it logs "data not found" on every play
    // and records nothing (#60). So only library ids go upstream, each keeping its
    // own submission and time when the client sent one per id.
    let library: Vec<usize> = (0..ids.len())
        .filter(|index| !state.local_library.parse_song_id(&ids[*index]).0)
        .collect();
    // Times that do not pair up with the ids are dropped, not relayed. Navidrome refuses
    // such a scrobble outright, and leaving the outside ids out could make the counts
    // match by accident and pin an outside song's time on a library song.
    if !times.is_empty() && times.len() != ids.len() {
        times = Vec::new();
    }
    let library_only = |values: &[String]| -> Vec<String> {
        if values.len() == ids.len() {
            library.iter().map(|index| values[*index].clone()).collect()
        } else {
            values.to_vec()
        }
    };

    let mut relay_parameters: Vec<(String, String)> = call
        .parameters
        .iter()
        .filter(|(key, _)| !matches!(key.as_str(), "id" | "submission" | "time"))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    let outcome: Result<axum::response::Response, RelayError> = async {
        if !ids.is_empty() && library.is_empty() {
            // Nothing for Navidrome to record, but its answer was also the credential
            // check that gates learning below. A ping checks the same credentials and
            // answers in the very shape a scrobble does, failures included.
            let check = call
                .proxy
                .relay("rest/ping", relay_parameters.iter().map(|(k, v)| (k, v)))
                .await?;
            if is_successful_subsonic_response(&check.body, &format) {
                prewarm_queue();
                note_listening(&state, &call, address, &ids, &submissions).await;
                note_now_playing(&state, &call, caller.as_ref(), &ids, &submissions, address, start);
                learn_from_scrobbles(&state, &call, &ids, &submissions, &times, device_id.as_deref()).await?;
            }
            let content_type = check
                .content_type
                .unwrap_or_else(|| format!("application/{format}"));
            return Ok(file(check.body, &content_type));
        }
        relay_parameters.extend(library_only(&ids).into_iter().map(|v| ("id".to_string(), v)));
        relay_parameters.extend(
            library_only(&submissions)
                .into_iter()
                .map(|v| ("submission".to_string(), v)),
        );
        relay_parameters.extend(library_only(&times).into_iter().map(|v| ("time".to_string(), v)));
        let result = call
            .proxy
            .relay("rest/scrobble", relay_parameters.iter().map(|(k, v)| (k, v)))
            .await?;
        if is_successful_subsonic_response(&result.body, &format) {
            prewarm_queue();
            note_listening(&state, &call, address, &ids, &submissions).await;
            note_now_playing(&state, &call, caller.as_ref(), &ids, &submissions, address, start);
            learn_from_scrobbles(&state, &call, &ids, &submissions, &times, device_id.as_deref()).await?;
        }
        let content_type = result
            .content_type
            .unwrap_or_else(|| format!("application/{format}"));
        Ok(file(result.body, &content_type))
    }
    .await;

    match outcome {
        Ok(response) => Ok(response),
        // Even if upstream is briefly unhappy, return 200 so the client
        // doesn't think scrobble is broken.
        Err(RelayError::Http(_)) => Ok(state
            .subsonic_response_builder
            .create_response(&format, "scrobble")
            .into_response()),
        Err(other) => Err(AppError::from(other)),
    }
}

/// A scrobble tells the plays Download on play waits on what their player did: a now-playing
/// scrobble (`submission=false`) of another song drops the wait, and a finished one
/// (`submission=true`) is a skip soon after the start and ends the wait later. A scrobble that
/// sends no submission says neither. Looked at only while some play waits.
async fn note_listening(
    state: &AppState,
    call: &SubsonicCall,
    address: Option<IpAddr>,
    ids: &[String],
    submissions: &[String],
) {
    let listening = state.heart_acquisition_coordinator.listening();
    if listening.is_empty() || ids.is_empty() {
        return;
    }
    let Ok(who) = signed_in_user(state, call).await else {
        return;
    };
    let player = ListeningPlays::player_key(&who, address, call.param("c"));
    for (index, id) in ids.iter().enumerate() {
        let submission = if submissions.len() == 1 {
            submissions.first()
        } else {
            submissions.get(index)
        };
        if let Some(submission) = submission {
            listening.scrobbled(&player, id, is_true(submission));
        }
    }
}

/// A now-playing scrobble (`submission=false`) tells the songs fetched ahead what is playing,
/// in the background, so the answer never waits for it.
fn note_now_playing(
    state: &AppState,
    call: &SubsonicCall,
    caller: Option<&FamilyCaller>,
    ids: &[String],
    submissions: &[String],
    address: Option<IpAddr>,
    start: u64,
) {
    if !state.settings.current().prefetch.enabled {
        return;
    }
    let playing: Vec<String> = ids
        .iter()
        .enumerate()
        .filter(|(index, _)| {
            let submission = if submissions.len() == 1 {
                submissions.first()
            } else {
                submissions.get(*index)
            };
            submission.is_some_and(|s| !is_true(s))
        })
        .map(|(_, id)| id.clone())
        .filter(|id| !id.is_empty())
        .collect();
    if playing.is_empty() {
        return;
    }
    let (state, caller) = (state.clone(), caller.cloned());
    let (parameters, proxy) = (call.parameters.clone(), call.proxy.clone());
    let client = call.param("c").to_string();
    tokio::spawn(async move {
        let Some(who) = state
            .request_identity
            .username(&parameters, &proxy)
            .await
            .ok()
            .flatten()
            .filter(|u| !u.is_empty())
        else {
            return;
        };
        let player = ListeningPlays::player_key(&who, address, &client);
        for id in playing {
            // A later start of the player was noted first: this one is stale. The scrobble's ids
            // share its one number, which `note_play` takes again.
            let Some(inputs) = state.prefetch.note_play(&player, &who, &id, start) else {
                continue;
            };
            state
                .prefetch
                .on_playing(&who, &id, caller.as_ref(), &inputs)
                .await;
        }
    });
}

/// What a completed scrobble teaches: the radio profile (when personalised radio is
/// on), the listener's Last.fm history (outside songs, and library songs unless they are
/// left to Navidrome) and, for an external track, ListenBrainz. A start-of-play event
/// becomes Last.fm's Now Playing and, for an external track, ListenBrainz's `playing_now`.
async fn learn_from_scrobbles(
    state: &AppState,
    call: &SubsonicCall,
    ids: &[String],
    submissions: &[String],
    times: &[String],
    device_id: Option<&str>,
) -> Result<(), RelayError> {
    // Called only once Navidrome has accepted these credentials. An API key sign-in has no
    // u, so its owner is asked of Navidrome; nobody to name means nothing is learned.
    let Some(username) = state
        .request_identity
        .username(&call.parameters, &call.proxy)
        .await?
        .filter(|u| !u.is_empty())
    else {
        return Ok(());
    };
    // What radio learns: a song it suggested, started and then played through, or started and
    // never finished. Before the early return below, so it works with stations off.
    state
        .radio_outcomes
        .observe(&username, ids, submissions, Utc::now());
    let last_fm_settings = state.settings.current().last_fm.clone();
    let learning = last_fm_settings.enable_radio && last_fm_settings.enable_personalized_stations;
    let submitting = state.listen_brainz.is_enabled_for(&username);
    let scrobbling = state.last_fm_scrobbles.is_enabled_for(&username);
    let listening = state.listening.recording();
    if !learning && !submitting && !scrobbling && !listening {
        return Ok(());
    }
    let resolver = resolver(state, call);
    let mut recorded = false;
    for (index, song_id) in ids.iter().enumerate() {
        // Explicit start/now-playing scrobbles are not completed plays. Clients that
        // omit submission are accepted because many only send one credible event. One
        // submission for several ids is for all of them, as Navidrome reads it.
        let completed = if submissions.len() == 1 {
            is_true(&submissions[0])
        } else {
            index >= submissions.len() || is_true(&submissions[index])
        };
        // Last.fm and ListenBrainz hear about outside songs, and library songs in Octo mode (or in
        // Navidrome mode unless the admin left those to a Navidrome that scrobbles them itself, else
        // they would count twice).
        let is_octo_mode = state.settings.startup_mode().mode() == octo_core::settings::ServerMode::Octo;
        let outside = state.local_library.parse_song_id(song_id).0;
        let last_fm_takes =
            scrobbling && (outside || is_octo_mode || state.last_fm_scrobbles.takes_library_plays());
        let listen_brainz_takes =
            submitting && (outside || is_octo_mode || state.listen_brainz.takes_library_plays());
        // A start of play ends the play before it, which the listening log then writes down.
        if !completed && listening {
            let ended = state.listening.now_playing(&username, song_id, Utc::now());
            listening::write_settled(state.listening.clone(), state.last_fm.clone(), ended);
        }
        if !completed && !last_fm_takes && !listen_brainz_takes {
            continue;
        }
        // A client that sends the same completed play again is not playing it again.
        let time = times.get(index).map(String::as_str);
        let reported_at = state.recent_scrobbles.now();
        if completed
            && !state
                .recent_scrobbles
                .first_report(&username, song_id, time, reported_at)
        {
            debug!("Scrobble of {song_id} for {username} repeats one already learned from");
            continue;
        }
        // Until something has learned from the play, it is not taken: a song that could not
        // be looked up this time is withdrawn, so the client's retry counts.
        let resolved = resolver
            .resolve_scrobble_with_details(song_id, &call.parameters)
            .await;
        let (song, details) = match resolved {
            Some((song, details)) => (Some(song), details),
            None => (None, ScrobbleDetails::default()),
        };
        let Some(song) = song.filter(|s| !s.artist.is_empty() && !s.title.is_empty()) else {
            if completed {
                state
                    .recent_scrobbles
                    .withdraw(&username, song_id, time, reported_at);
            }
            continue;
        };
        let track = LastFmTrack::new(
            song.artist.clone(),
            song.title.clone(),
            Some(&song.album),
            song.duration,
        );
        if !completed {
            if last_fm_takes {
                state.last_fm_scrobbles.now_playing(&username, track);
            }
            if listen_brainz_takes {
                let proven = if song.is_local {
                    None
                } else {
                    song.external_id
                        .as_deref()
                        .and_then(|id| state.external_id_registry.proven_for_listen(id, &username))
                };
                // Queued/spawned, not awaited: the client's scrobble reply never waits on
                // ListenBrainz, and playing_now is skipped while a listener's listen queue drains.
                state.listen_brainz.enqueue_playing_now(
                    &username,
                    &song.artist,
                    &song.title,
                    Some(&song.album),
                    song.duration,
                    proven,
                );
            }
            continue;
        }
        let sent_time = time
            .and_then(try_parse_long)
            .and_then(from_unix_time_milliseconds);
        let played_at = sent_time.unwrap_or_else(Utc::now);
        if listening {
            record_listening(state, call, &username, &song, details, sent_time, device_id);
        }
        if learning {
            recorded |= state.last_fm_radio_state.record_play(
                &username,
                LastFmRadioPlay {
                    song_id: song_id.clone(),
                    artist: song.artist.clone(),
                    title: song.title.clone(),
                    album: Some(song.album.clone()),
                    genre: song.genre.clone(),
                    duration: song.duration,
                    is_local: song.is_local,
                    played_at_utc: played_at,
                    source: "scrobble".into(),
                    ..Default::default()
                },
            );
        }
        // Queued, not awaited: the client's answer never waits on Last.fm.
        if last_fm_takes {
            state
                .last_fm_scrobbles
                .scrobble(&username, track, played_at, true);
        }
        if listen_brainz_takes {
            // The proof's ids only while what the listener really heard is the video the song
            // plays and the video that was proven.
            let proven = if song.is_local {
                None
            } else {
                song.external_id
                    .as_deref()
                    .and_then(|id| state.external_id_registry.proven_for_listen(id, &username))
            };
            state.listen_brainz.enqueue_listen(
                &username,
                &song.artist,
                &song.title,
                Some(&song.album),
                song.duration,
                played_at,
                proven,
            );
        }
    }
    if !learning || !recorded {
        return Ok(());
    }
    let user = state.last_fm_radio_state.get_user(&username);
    if last_fm_radio_refresh_policy::should_refresh_after_play(&user, &last_fm_settings, Utc::now()) {
        state.last_fm_radio_refresh_queue.enqueue(&username, None);
    }
    Ok(())
}

/// Tells the listening log an app reported the play as played. It is written once it ends,
/// its genre worked out then, after the reply.
fn record_listening(
    state: &AppState,
    call: &SubsonicCall,
    username: &str,
    song: &Song,
    details: ScrobbleDetails,
    sent_time: Option<DateTime<Utc>>,
    device_id: Option<&str>,
) {
    let now = Utc::now();
    let user_agent = call.header("user-agent").unwrap_or_default();
    let client = call.param_opt("c").unwrap_or("");
    let album = details
        .album_id
        .clone()
        .filter(|_| song.is_local)
        .map(|album_id| AlbumLookup {
            proxy: call.proxy.clone(),
            parameters: call.parameters.clone(),
            album_id,
        });
    let mut genres = details.genres;
    if genres.is_empty()
        && let Some(genre) = song.genre.as_deref().filter(|g| !g.trim().is_empty())
    {
        genres.push(genre.to_string());
    }
    let play = ListeningPlay {
        song_id: song.id.clone(),
        cover_id: details.cover_art.unwrap_or_else(|| song.id.clone()),
        artist: song.artist.clone(),
        album_artist: details.album_artist,
        title: song.title.clone(),
        album: song.album.clone(),
        is_local: song.is_local,
        app: octo_core::family::device::app_label(client, &user_agent),
        platform: listening::platform_of(&user_agent, client).to_string(),
        device_id: device_id.map(str::to_string),
        source: "scrobble".to_string(),
        ..Default::default()
    };
    let ended = state.listening.completed(
        username,
        listening::Draft { play, genres, album },
        song.duration.map(i64::from),
        sent_time,
        now,
    );
    listening::write_settled(state.listening.clone(), state.last_fm.clone(), ended);
}

/// The song ids a star or a top rating named, written down as hearts in the listening log so
/// a play on at the time is marked hearted while playing.
async fn note_listening_hearts(state: &AppState, call: &SubsonicCall, ids: &[String]) {
    if ids.is_empty() || !state.listening.recording() {
        return;
    }
    let at = Utc::now();
    if let Some(username) = listener(state, call).await {
        state.listening.heart(&username, ids, at);
    }
}

/// A 64-bit integer: surrounding white space and a sign are allowed.
fn try_parse_long(text: &str) -> Option<i64> {
    text.trim().parse::<i64>().ok()
}

/// A time from Unix milliseconds: `None` outside years 1 to 9999.
fn from_unix_time_milliseconds(unix: i64) -> Option<DateTime<Utc>> {
    const MIN: i64 = -62_135_596_800_000;
    const MAX: i64 = 253_402_300_799_999;
    if !(MIN..=MAX).contains(&unix) {
        return None;
    }
    DateTime::from_timestamp_millis(unix)
}

/// OpenSubsonic reportPlayback: players report playback state (`starting`, `playing`, `paused`,
/// `stopped`) and position so Listen first counts real playing time. Octo-marked reports
/// (`octoBeats=1`) are answered directly by Octo with `octoListening` and never relayed.
/// Unmarked reports keep exact existing behavior (outside ids acked with `ok`, library ids
/// relayed to Navidrome while recording the reporter key on a successful relay).
pub async fn report_playback(State(state): State<AppState>, req: Request) -> AppResult {
    let listening = state.heart_acquisition_coordinator.listening();
    let now = listening.now();
    let seq = listening.next_seq();
    let address = ClientAddress::of(req.extensions());
    let call = match SubsonicCall::read(&state, req).await {
        Ok(call) => call,
        Err(response) => return Ok(response),
    };
    let format = call.format();
    let media_id = call
        .param_opt("mediaId")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| call.param("id").trim())
        .to_string();
    let marked = is_true(call.param("octoBeats"));
    let octo_play = call
        .param_opt("octoPlay")
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let media_type_ok = call
        .param_opt("mediaType")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_none_or(|mt| mt.eq_ignore_ascii_case("song"));
    let parsed_report = if media_type_ok && !media_id.is_empty() {
        ReportState::parse(call.param("state")).and_then(|report_state| {
            let pos_ms = parse_position_ms(call.param_opt("positionMs"), report_state)?;
            let rate = parse_playback_rate(call.param_opt("playbackRate"));
            Some((report_state, pos_ms, rate))
        })
    } else {
        None
    };

    let mut listening_active = false;
    if let Some((report_state, pos_ms, rate)) = parsed_report
        && listening.could_match(&media_id, report_state, octo_play, marked)
        && matches!(refuse_unless_signed_in(&state, &call, &format).await, Ok(None))
    {
        let who = listener_name(&state, &call).await;
        if !is_blank(&who) {
            let player = ListeningPlays::player_key(&who, address, call.param("c"));
            if !marked {
                listening.note_reporter(&player);
            }
            listening_active = listening.reported(
                &player,
                &who,
                &media_id,
                report_state,
                pos_ms,
                rate,
                octo_play,
                marked,
                now,
                seq,
            );
        }
    }

    if marked {
        return Ok(state
            .subsonic_response_builder
            .create_playback_report_response(&format, listening_active)
            .into_response());
    }

    let (is_external, _, _) = state.local_library.parse_song_id(&media_id);

    if !is_external
        && !media_id.is_empty()
        && let Some(relay) = call
            .proxy
            .relay_safe("rest/reportPlayback", &call.parameters)
            .await
    {
        if parsed_report.is_some() && is_successful_subsonic_response(&relay.body, &format) {
            let who = listener_name(&state, &call).await;
            if !is_blank(&who) {
                listening.note_reporter(&ListeningPlays::player_key(&who, address, call.param("c")));
            }
        }
        let content_type = relay
            .content_type
            .unwrap_or_else(|| format!("application/{format}"));
        return Ok(file(relay.body, &content_type));
    }
    Ok(state
        .subsonic_response_builder
        .create_response(&format, "reportPlayback")
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unix_milliseconds_outside_years_1_to_9999_are_refused() {
        assert!(from_unix_time_milliseconds(0).is_some());
        assert!(from_unix_time_milliseconds(253_402_300_799_999).is_some());
        assert!(from_unix_time_milliseconds(253_402_300_800_000).is_none());
        assert!(from_unix_time_milliseconds(-62_135_596_800_001).is_none());
        assert_eq!(try_parse_long(" 12 "), Some(12));
        assert_eq!(try_parse_int("+3"), Some(3));
        assert_eq!(try_parse_int("x"), None);
    }

    #[test]
    fn unwrap_find_external_id_strips_prefix_for_external_songs_only() {
        let state = crate::controllers::subsonic::test_app::state_with(
            crate::controllers::subsonic::test_app::settings("http://127.0.0.1:1"),
            |_| {},
        );
        assert_eq!(
            unwrap_find_external_id(&state, "find:ext-deezer-song-12345".into()),
            "ext-deezer-song-12345"
        );
        assert_eq!(
            unwrap_find_external_id(&state, "find:ext-deezer-artist-99".into()),
            "find:ext-deezer-artist-99"
        );
        assert_eq!(
            unwrap_find_external_id(&state, "find:library-track-42".into()),
            "find:library-track-42"
        );
        assert_eq!(
            unwrap_find_external_id(&state, "ext-deezer-song-12345".into()),
            "ext-deezer-song-12345"
        );
    }
}

#[cfg(test)]
#[path = "stars_family_tests.rs"]
mod family_tests;

#[cfg(test)]
#[path = "stars_hearts_tests.rs"]
mod hearts_tests;

#[cfg(test)]
#[path = "family_library_tests.rs"]
mod family_library_tests;

#[cfg(test)]
#[path = "stars_album_tests.rs"]
mod album_tests;

#[cfg(test)]
#[path = "stars_landing_tests.rs"]
mod landing_tests;
