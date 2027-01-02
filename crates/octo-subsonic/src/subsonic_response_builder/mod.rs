//! Building Subsonic API responses in both XML and JSON formats, the lyrics and library
//! actions answers included.
//!
//! Everything here needs only the models. The parts that take app-service types (an
//! acquisition snapshot, a generated mix, a library-action outcome, an upgrade job) are in
//! `octo::services::subsonic::subsonic_response_builder`, which adds them to this builder.
//!
//! Field order is part of the shape: an object's fields are a [`Fields`] map in insertion
//! order (removals use `shift_remove`, so the order of what stays is kept), and every answer is
//! a [`SubsonicReply`] carrying the exact bytes and content type it goes out with.

mod library_actions;
mod lyrics;
mod places;
mod reply;
pub mod row_writer;
pub mod song_fix;
mod top_songs;
mod transition_profile;

#[cfg(test)]
#[path = "tests.rs"]
mod tests;

#[cfg(test)]
#[path = "row_writer_tests.rs"]
mod row_writer_tests;

use std::collections::HashSet;
use std::sync::Arc;

use chrono::{DateTime, Datelike, Utc};
use octo_core::common::Clock;
use octo_core::common::dotnet::{is_blank, to_lower_invariant, to_upper_char};
use octo_core::json::dom::Node;
use octo_core::json::format_double;
use octo_core::models::domain::{Album, Artist, Song, explicit_status};
use octo_core::models::radio::LastFmRadioStation;
use octo_core::models::radio::LastFmRadioTrack;
use octo_core::models::subsonic::ExternalPlaylist;
use octo_core::settings::SubsonicSettings;
use octo_core::soulseek::row_facts::{FactsWanted, RowFacts, ServeShape};
use octo_core::soulseek::{DeclaredStream, ProvenIds, RoutingKind, SoulseekRouting};
use serde_json::{Map, Number, Value, json};

use crate::xml::{XElement, XValue};
pub use row_writer::{AlbumShape, RowKind};

pub use library_actions::{
    CHECK_VERSION_ACTION, COVER_ACTION, COVER_SWAP_ACTION, EDIT_ACTIONS, JOIN_ALBUM_ACTION,
    LIBRARY_ACTIONS_EXTENSION, LIBRARY_ACTIONS_EXTENSION_VERSION, LOOKUP_ACTION, LYRICS_ACTION,
    LibraryActionsFacts, LibraryActionsView, MAX_SPLIT_NOTES, REMOVE_ACTION, RESTORE_ACTION, RETAG_ACTION,
    SPLIT_NOTE_CROSS_LIBRARY, SplitNote, UNDO_ACTION, UPGRADE_ACTION,
};
pub use lyrics::{CueLineOut, CueWord, LYRICS_EXTENSION, LYRICS_EXTENSION_VERSION};
pub use places::{PLACES_EXTENSION, PLACES_EXTENSION_VERSION};
pub use reply::{ReplyKind, SubsonicReply};
pub use song_fix::{
    MetadataPathsWire, PutBackInfoWire, SONG_FIX_EXTENSION, SONG_FIX_EXTENSION_VERSION, SongFixOptionsWire,
    SongFixSnapshotWire, with_song_fix_extension,
};
pub use top_songs::{
    ChartChoiceRow, ChartsHeader, POPULAR_COMMENT, RankedRow, TopSongRow, TopSongsHeader,
    chart_playlist_comment, json_as_xml, library_song_xml,
};

/// Response fields, in insertion order.
pub type Fields = Map<String, Value>;

pub const SUBSONIC_NAMESPACE: &str = "http://subsonic.org/restapi";
pub const SUBSONIC_VERSION: &str = "1.16.1";

/// The OpenSubsonic extension a client checks for before it asks for getAcquisitions. Version 2
/// adds each row's log (getAcquisition), clearing finished rows (clearAcquisitions) and Find
/// songs (findSongs, getFoundSongs, pickFoundSong). Version 3: pickFoundSong takes `anyway` and
/// may answer `confirm`, asking before a library song is replaced by a copy no better than it.
/// Version 4: a held row carries `keepAnyway` for a caller who may keep it and an album row
/// `heldTracks`, every hearted album's row is of `kind` "album" whatever its state, and
/// keepAcquisitionAnyway keeps a held row's audio anyway. Version 5: a done row carries
/// `libraryId` whenever Navidrome showed its file while Octo watched for it after the import,
/// looked for by the file's own artist and title first and then by the request's; a row Navidrome
/// never showed in that time keeps it null, and an app falls back to its own match. Version 6: a
/// row carries `removable: true` while the caller has a heart on it that can be taken back (a
/// song's or hearted album's row that still waits), and removeAcquisition takes it back by the
/// row's `key`.
pub const ACQUISITIONS_EXTENSION: &str = "octoAcquisitions";
pub const ACQUISITIONS_EXTENSION_VERSION: i32 = 6;

/// getArtistTopSongs and getTopChart. Version 2: getTopChart takes `chart` (Best New Songs,
/// Trending Songs, a genre) and getCharts lists the charts. Version 3: getCharts and getTopChart
/// take `country`, getCharts says the caller's `setting`, `pinned`, the `serverCountry`, Apple's
/// `countries` and `maxPinned`, and setChartCountry and pinChartCountry save the caller's own.
pub const TOP_SONGS_EXTENSION: &str = "octoTopSongs";
pub const TOP_SONGS_EXTENSION_VERSION: i32 = 3;

/// The extensions Octo answers itself, with their versions. songLyrics is here because Octo
/// answers getLyricsBySongId for every song, and for the ones it answers itself it honors
/// enhanced=true (version 2) with word cues; a Navidrome that lists fewer versions has them
/// added, never removed.
pub const OWN_EXTENSIONS: &[(&str, &[i32])] = &[
    (
        ACQUISITIONS_EXTENSION,
        &[1, 2, 3, 4, 5, ACQUISITIONS_EXTENSION_VERSION],
    ),
    (LYRICS_EXTENSION, &[LYRICS_EXTENSION_VERSION]),
    (
        LIBRARY_ACTIONS_EXTENSION,
        &[1, 2, LIBRARY_ACTIONS_EXTENSION_VERSION],
    ),
    ("songLyrics", &[1, 2]),
    // Listed after songLyrics.
    (TOP_SONGS_EXTENSION, &[1, 2, TOP_SONGS_EXTENSION_VERSION]),
    (IMPORTS_EXTENSION, &[1, 2, IMPORTS_EXTENSION_VERSION]),
    (RADIO_SOURCES_EXTENSION, &[RADIO_SOURCES_EXTENSION_VERSION]),
    (RADIO_DISCOVERY_EXTENSION, &[RADIO_DISCOVERY_EXTENSION_VERSION]),
    (RADIO_FOLLOW_UP_EXTENSION, &[RADIO_FOLLOW_UP_EXTENSION_VERSION]),
    (LISTS_EXTENSION, &[1, LISTS_EXTENSION_VERSION]),
    (TRANSITIONS_EXTENSION, &[TRANSITIONS_EXTENSION_VERSION]),
    (STATIONS_EXTENSION, &[STATIONS_EXTENSION_VERSION]),
    (PLACES_EXTENSION, &[PLACES_EXTENSION_VERSION]),
    (ANIMATED_ART_EXTENSION, &[ANIMATED_ART_EXTENSION_VERSION]),
];

/// The OpenSubsonic extension a client checks for before it offers imports (getImports,
/// getImport, importAction). Version 2: getImportServices, importFile and importText. Version 3:
/// importAction streamAll and fetchAll, getImports `totals`, getImport `songId`, and the
/// answers' `listIds` and `etaHours`.
pub const IMPORTS_EXTENSION: &str = "octoImports";
pub const IMPORTS_EXTENSION_VERSION: i32 = 3;

/// Octo's radio answers name the source of each song (`octoSuggestedBy`): Last.fm, YouTube
/// Music, ListenBrainz, Sounds alike or Your library.
pub const RADIO_SOURCES_EXTENSION: &str = "octoRadioSources";
pub const RADIO_SOURCES_EXTENSION_VERSION: i32 = 1;

/// Octo's song radio honors `octoDiscovery` (0..100) and `octoOutsideOnly=true` on
/// `getSimilarSongs` and `getSimilarSongs2`.
pub const RADIO_DISCOVERY_EXTENSION: &str = "octoRadioDiscovery";
pub const RADIO_DISCOVERY_EXTENSION_VERSION: i32 = 1;

/// Octo's song radio in two parts: on `getSimilarSongs` and `getSimilarSongs2` with
/// `octoMix=client`, `octoProgressive=true` may answer with the radio's first songs and an
/// `octoFollowUp` token on the song list; the same call with `octoFollowUp=<token>` in place of
/// `id`, signed in as the same listener, answers the rest once every source has answered, as
/// often as asked for two minutes. Error 70 for a token that is unknown, older or another
/// listener's. Listed whenever radio can answer, whatever the outside music setting.
pub const RADIO_FOLLOW_UP_EXTENSION: &str = "octoRadioFollowUp";
pub const RADIO_FOLLOW_UP_EXTENSION_VERSION: i32 = 1;

/// octoLists v1: Made for you (New Releases, Rediscover, Deep Cuts) are read-only playlists whose
/// entry in getPlaylists and getPlaylist carries `octoList`, the list's kind (and Liked Songs
/// carries `octoList: "liked"`). Version 2: every Octo list's entry also carries `octoGroup`,
/// the group it belongs to: `genre`, `decade`, `year`, `country` or `artist` for a mix, `chart`,
/// `forYou` for Made for you, `liked` and `station`. `octoList` is unchanged.
pub const LISTS_EXTENSION: &str = "octoLists";
pub const LISTS_EXTENSION_VERSION: i32 = 2;

/// getTransitionProfile: each song's transition profile (where it can blend into the next
/// song), made by octo-sonic. Listed while Sounds alike runs, since the same reading makes both.
pub const TRANSITIONS_EXTENSION: &str = "octoTransitions";
pub const TRANSITIONS_EXTENSION_VERSION: i32 = 1;

/// getStationSongs: a radio station is not a fixed list. It answers `stationSongs` with the
/// station's `id`, `name` and `entry` songs (shaped as getPlaylist lists a station's), `count` of
/// them (1 to 100, 50 when not sent), none of the ids sent as `after` (repeated, the songs already
/// queued, oldest first; the last 200 are read). The station's own songs come first, then new
/// songs of its kind, without end. A song the station served the caller in the last 24 hours (here
/// or on its stream, the newest 1,000) is not served again unless nothing new is left. Error 70
/// for a station that is not the caller's or not there any more. Listed while radio stations are
/// served as playlists.
pub const STATIONS_EXTENSION: &str = "octoStations";
pub const STATIONS_EXTENSION_VERSION: i32 = 1;

/// getAnimatedArt, and `animatedArt` on getAlbum for an Octo app: an album's animated art from
/// Apple Music, a square loop and a tall one, each an HLS playlist with a still frame and a
/// background color. Listed while animated art is on.
pub const ANIMATED_ART_EXTENSION: &str = "octoAnimatedArt";
pub const ANIMATED_ART_EXTENSION_VERSION: i32 = 1;

/// octoPlaylistSongs: a person's own playlist keeps songs found online in their places (the
/// playlist stays Navidrome's, with the same id), `getPlaylists` and `getPlaylist` rows carry
/// `octoUpkeep` and `octoImport`, a replace takes `octoIfStamp` and `octoOwnIds`, an answer that
/// skipped ids carries `octoSkipped`, and `updatePlaylist` takes `octoSongToRemove` on every
/// playlist the caller owns.
pub const PLAYLIST_SONGS_EXTENSION: &str = "octoPlaylistSongs";
pub const PLAYLIST_SONGS_EXTENSION_VERSION: i32 = 1;

/// octoPlaylistFolders: getPlaylistFolders, savePlaylistFolder, deletePlaylistFolder and
/// setPlaylistFolder, each answering the caller's `playlistFolders`.
pub const PLAYLIST_FOLDERS_EXTENSION: &str = "octoPlaylistFolders";
pub const PLAYLIST_FOLDERS_EXTENSION_VERSION: i32 = 1;

/// OpenSubsonic's formPost: Octo reads form posts itself, so a client can send a long playlist
/// replace in one call.
pub const FORM_POST_EXTENSION: &str = "formPost";

/// What every Octo lists whatever its settings, added to the merged extension list. A list that
/// already names one keeps its own entry (formPost is added only when Navidrome leaves it out).
pub const PLAYLIST_EXTENSIONS: &[(&str, &[i32])] = &[
    (PLAYLIST_SONGS_EXTENSION, &[PLAYLIST_SONGS_EXTENSION_VERSION]),
    (PLAYLIST_FOLDERS_EXTENSION, &[PLAYLIST_FOLDERS_EXTENSION_VERSION]),
    (FORM_POST_EXTENSION, &[1]),
];

/// A getOpenSubsonicExtensions answer (already merged with Octo's own) with
/// [`PLAYLIST_EXTENSIONS`] added. A failed or unreadable answer goes out as it came.
pub fn with_playlist_extensions(reply: SubsonicReply, format: &str) -> SubsonicReply {
    let merged = if format.eq_ignore_ascii_case("json") {
        merge_extensions_json(&reply.body, PLAYLIST_EXTENSIONS)
    } else {
        merge_extensions_xml(&reply.body, PLAYLIST_EXTENSIONS)
    };
    let Some(text) = merged else {
        return reply;
    };
    SubsonicReply {
        body: text.into_bytes(),
        ..reply
    }
}

/// octoStreamVersions: getStreamVersions and setStreamVersion, the YouTube videos an outside
/// song can stream from and choosing the one it plays for everyone on the server (`video=auto`
/// goes back to Octo's own pick). Listed only for callers who may choose.
pub const STREAM_VERSIONS_EXTENSION: &str = "octoStreamVersions";
pub const STREAM_VERSIONS_EXTENSION_VERSION: i32 = 1;

/// octoStreamVersionChanges: getStreamVersionChanges, the outside songs whose chosen version
/// changed after a cursor, with every id each has, so a device drops its saved copies of them.
/// Listed for every caller.
pub const STREAM_VERSION_CHANGES_EXTENSION: &str = "octoStreamVersionChanges";
pub const STREAM_VERSION_CHANGES_EXTENSION_VERSION: i32 = 1;

/// A getOpenSubsonicExtensions answer (already merged with Octo's own) with
/// [`STREAM_VERSION_CHANGES_EXTENSION`] added, and [`STREAM_VERSIONS_EXTENSION`] too when the
/// caller `may_pick`. A failed or unreadable answer goes out as it came.
pub fn with_stream_versions_extensions(reply: SubsonicReply, format: &str, may_pick: bool) -> SubsonicReply {
    const ALL: &[(&str, &[i32])] = &[
        (STREAM_VERSIONS_EXTENSION, &[STREAM_VERSIONS_EXTENSION_VERSION]),
        (
            STREAM_VERSION_CHANGES_EXTENSION,
            &[STREAM_VERSION_CHANGES_EXTENSION_VERSION],
        ),
    ];
    let own = if may_pick { ALL } else { &ALL[1..] };
    let merged = if format.eq_ignore_ascii_case("json") {
        merge_extensions_json(&reply.body, own)
    } else {
        merge_extensions_xml(&reply.body, own)
    };
    let Some(text) = merged else {
        return reply;
    };
    SubsonicReply {
        body: text.into_bytes(),
        ..reply
    }
}

/// octoLibrary: getLibraryList, the smart playlist actions and libraryBulk over Octo's own
/// library. Listed for every caller while Octo runs its own library.
pub const LIBRARY_EXTENSION: &str = "octoLibrary";
pub const LIBRARY_EXTENSION_VERSION: i32 = 1;

/// octoWanted: the wanted list, watched artists and release requests. Listed for every caller.
pub const WANTED_EXTENSION: &str = "octoWanted";
pub const WANTED_EXTENSION_VERSION: i32 = 1;

/// octoManage: the library manager's edits, runs, merges, lookups and art. Listed only for an
/// admin whose credentials were checked, while Octo runs its own library.
pub const MANAGE_EXTENSION: &str = "octoManage";
pub const MANAGE_EXTENSION_VERSION: i32 = 1;

/// A getOpenSubsonicExtensions answer with [`WANTED_EXTENSION`] added, plus
/// [`LIBRARY_EXTENSION`] when `octo`, and [`MANAGE_EXTENSION`] when `octo` and `manage`. A failed
/// or unreadable answer goes out as it came.
pub fn with_library_extensions(
    reply: SubsonicReply,
    format: &str,
    octo: bool,
    manage: bool,
) -> SubsonicReply {
    let mut own: Vec<(&str, &[i32])> = vec![(WANTED_EXTENSION, &[WANTED_EXTENSION_VERSION])];
    if octo {
        own.push((LIBRARY_EXTENSION, &[LIBRARY_EXTENSION_VERSION]));
        if manage {
            own.push((MANAGE_EXTENSION, &[MANAGE_EXTENSION_VERSION]));
        }
    }
    let merged = if format.eq_ignore_ascii_case("json") {
        merge_extensions_json(&reply.body, &own)
    } else {
        merge_extensions_xml(&reply.body, &own)
    };
    let Some(text) = merged else {
        return reply;
    };
    SubsonicReply {
        body: text.into_bytes(),
        ..reply
    }
}

/// octoConnect: a person's open devices, remote control and moving playback between them
/// (`/rest/octoConnect*`). Listed for every caller. Version 2 adds each install's place
/// (`places`) and taking the music here (`octoConnectResume`); version 1 stays listed for the
/// apps that check it.
pub const CONNECT_EXTENSION: &str = "octoConnect";
pub const CONNECT_EXTENSION_VERSIONS: &[i32] = &[1, 2];

/// A getOpenSubsonicExtensions answer with [`CONNECT_EXTENSION`] added. A failed or unreadable
/// answer goes out as it came.
pub fn with_connect_extension(reply: SubsonicReply, format: &str) -> SubsonicReply {
    const OWN: &[(&str, &[i32])] = &[(CONNECT_EXTENSION, CONNECT_EXTENSION_VERSIONS)];
    let merged = if format.eq_ignore_ascii_case("json") {
        merge_extensions_json(&reply.body, OWN)
    } else {
        merge_extensions_xml(&reply.body, OWN)
    };
    let Some(text) = merged else {
        return reply;
    };
    SubsonicReply {
        body: text.into_bytes(),
        ..reply
    }
}

/// octoPlaybackReport: marks stream requests (`octoBeats=1`) and answers marked `reportPlayback`
/// calls with `octoListening` so Listen first counts real playing time. Listed for every caller.
pub const PLAYBACK_REPORT_EXTENSION: &str = "octoPlaybackReport";
pub const PLAYBACK_REPORT_EXTENSION_VERSION: i32 = 1;

/// A getOpenSubsonicExtensions answer (already merged with Octo's own) with
/// [`PLAYBACK_REPORT_EXTENSION`] added. A failed or unreadable answer goes out as it came.
pub fn with_playback_report_extension(reply: SubsonicReply, format: &str) -> SubsonicReply {
    const OWN: &[(&str, &[i32])] = &[(PLAYBACK_REPORT_EXTENSION, &[PLAYBACK_REPORT_EXTENSION_VERSION])];
    let merged = if format.eq_ignore_ascii_case("json") {
        merge_extensions_json(&reply.body, OWN)
    } else {
        merge_extensions_xml(&reply.body, OWN)
    };
    let Some(text) = merged else {
        return reply;
    };
    SubsonicReply {
        body: text.into_bytes(),
        ..reply
    }
}

/// octoOutsideMusic: the server's Outside music mode as its one version, 1 Off, 2 Stream only,
/// 3 Stream and save. Listed for every caller.
pub const OUTSIDE_MUSIC_EXTENSION: &str = "octoOutsideMusic";

pub fn with_outside_music_extension(reply: SubsonicReply, format: &str, version: i32) -> SubsonicReply {
    let versions = [version];
    let own: &[(&str, &[i32])] = &[(OUTSIDE_MUSIC_EXTENSION, &versions)];
    let merged = if format.eq_ignore_ascii_case("json") {
        merge_extensions_json(&reply.body, own)
    } else {
        merge_extensions_xml(&reply.body, own)
    };
    let Some(text) = merged else {
        return reply;
    };
    SubsonicReply {
        body: text.into_bytes(),
        ..reply
    }
}

/// Fields only a file in the library can truthfully have: an outside row carries `path` and
/// `created` only for a client that cannot list a song without them ([`ServeShape::FileFacts`]),
/// and `size` only when the stream's exact size is known.
pub const FILE_ONLY_FIELDS: &[&str] = &["path", "size", "created"];

/// The `created` a [`ServeShape::FileFacts`] client gets on an outside row: the Unix epoch, the
/// same on every answer and older than anything really added.
const NEVER_ADDED: &str = "1970-01-01T00:00:00.000Z";

/// The private key a row made for this answer carries until it is written, so a stored-rows
/// answer that also holds it leaves it as it is. Never sent.
pub const FRESH_ROW_MARK: &str = "\u{0}octoFresh";

/// What the builder needs from the app's id registry: a short id for a routing (the same id for
/// the same routing every time), and what the next play of an outside song serves the caller
/// this answer is for. The registry lives in the `octo` crate, which implements this. Every
/// method is required, so no registry answers anything by default.
pub trait IdRegistry: Send + Sync {
    fn register(&self, routing: SoulseekRouting) -> String;

    /// What the next play of the outside song under `song_id` serves this answer's caller: its
    /// length, declared format, exact size and gain, the catalog's length, its tempo, the ids a
    /// proof gave it, when a served value last changed, and what is still to be learned.
    fn row_facts(&self, song_id: &str) -> RowFacts;

    /// A row went out without facts that can be learned for next time.
    fn facts_wanted(&self, song_id: &str, wanted: FactsWanted);

    /// An outside song is in the answer being built, so the registry knows how many such rows
    /// one answer lists.
    fn outside_listed(&self, song_id: &str);

    /// The shape song rows take for this answer's client.
    fn serve_shape(&self) -> ServeShape;

    /// The shape album and artist rows take for this answer's client.
    fn album_shape(&self) -> ServeShape;
}

/// Handles building Subsonic API responses in both XML and JSON formats.
#[derive(Clone)]
pub struct SubsonicResponseBuilder {
    id_registry: Arc<dyn IdRegistry>,

    /// Whether an external id resolves to a lossless file. Read once at construction on
    /// purpose: it decides what every search result DECLARES, so it must not change under
    /// a client that has already cached those rows. The setting is restart-required.
    externals_are_lossless: bool,

    /// The clock, for the `created` of album rows. A seam for tests.
    clock: Clock,
}

impl std::fmt::Debug for SubsonicResponseBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubsonicResponseBuilder")
            .field("externals_are_lossless", &self.externals_are_lossless)
            .finish_non_exhaustive()
    }
}

impl SubsonicResponseBuilder {
    /// `subsonic` is read here and not again: see `externals_are_lossless`.
    pub fn new(id_registry: Arc<dyn IdRegistry>, subsonic: &SubsonicSettings) -> Self {
        Self {
            id_registry,
            externals_are_lossless: subsonic.wait_for_lossless_on_play,
            clock: Clock::system(),
        }
    }

    /// The same builder reading `clock` for "now".
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    /// Whether Wait for lossless on play was on when the builder was made: the one value rows,
    /// plays and every other reader of the setting go by.
    pub fn serves_lossless(&self) -> bool {
        self.externals_are_lossless
    }

    /// The length the next play of the outside song under `song_id` serves this caller, else the
    /// catalog's, for a list's total. Nothing is asked for.
    pub fn served_seconds(&self, song_id: &str) -> Option<i32> {
        let facts = self.id_registry.row_facts(song_id);
        facts.seconds.or(facts.catalog).filter(|seconds| *seconds > 0)
    }

    /// One song's seconds in a total: a library song's own length, an outside song's as its row
    /// carries it ([`Self::refresh_outside_row`]'s chain).
    fn row_seconds(&self, song: &Song) -> i64 {
        let seconds = if song.is_local {
            song.duration
        } else {
            self.served_seconds(&song.id).or(song.catalog_seconds)
        };
        i64::from(known_seconds(seconds))
    }

    /// One station track's seconds in the station's total: a library track's own length, an
    /// outside track's served length by the id it resolved to, else the catalog's.
    fn track_seconds(&self, track: &LastFmRadioTrack) -> i64 {
        if track.is_local {
            return i64::from(known_seconds(track.duration));
        }
        let served = track
            .resolved_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .and_then(|id| self.served_seconds(id));
        i64::from(known_seconds(served.or(track.catalog_seconds)))
    }

    /// Creates a generic Subsonic response with status "ok".
    ///
    /// The JSON answer leaves the element out entirely, while the XML one writes it empty.
    pub fn create_response(&self, format: &str, element_name: &str) -> SubsonicReply {
        if format == "json" {
            return self.create_json_response(json!({ "status": "ok", "version": SUBSONIC_VERSION }));
        }
        SubsonicReply::xml(&envelope("ok").child(subsonic_element(element_name)))
    }

    /// Creates an empty `getSimilarSongs` / `getSimilarSongs2` response, optionally carrying an
    /// additive `octoRadioNotice` explaining when radio is off, unconfigured, or degraded.
    pub fn create_empty_radio_response(
        &self,
        format: &str,
        element_name: &str,
        notice: Option<&str>,
    ) -> SubsonicReply {
        let Some(notice) = notice else {
            return self.create_response(format, element_name);
        };
        if format.eq_ignore_ascii_case("json") {
            return self.create_json_response(json!({
                "status": "ok",
                "version": SUBSONIC_VERSION,
                "octoRadioNotice": notice
            }));
        }
        SubsonicReply::xml(
            &envelope("ok").child(subsonic_element(element_name).attr("octoRadioNotice", notice)),
        )
    }

    /// Creates an ok answer to an Octo-marked `reportPlayback` call, telling the app whether the
    /// server is still counting playing time for that song (`octoListening`).
    pub fn create_playback_report_response(&self, format: &str, listening: bool) -> SubsonicReply {
        if format.eq_ignore_ascii_case("json") {
            return self.create_json_response(json!({
                "status": "ok",
                "version": SUBSONIC_VERSION,
                "octoListening": listening
            }));
        }
        SubsonicReply::xml(
            &envelope("ok").child(subsonic_element("reportPlayback").attr("octoListening", listening)),
        )
    }

    /// Creates an ok response with a single element carrying string child fields,
    /// in BOTH json and xml (unlike CreateResponse, which emits an empty element).
    /// Used for albumInfo/artistInfo2 so the data survives regardless of format.
    pub fn create_info_response(
        &self,
        format: &str,
        element_name: &str,
        fields: &[(&str, &str)],
    ) -> SubsonicReply {
        if format == "json" {
            let mut body = Fields::new();
            body.insert("status".into(), "ok".into());
            body.insert("version".into(), SUBSONIC_VERSION.into());
            let element: Fields = fields
                .iter()
                .map(|(k, v)| ((*k).to_string(), Value::from(*v)))
                .collect();
            body.insert(element_name.into(), Value::Object(element));
            return self.create_json_response(Value::Object(body));
        }

        let mut element = subsonic_element(element_name);
        for (key, value) in fields {
            element.push(subsonic_element(*key).text(*value));
        }
        SubsonicReply::xml(&envelope("ok").child(element))
    }

    /// [`Self::create_info_response`] for an artist, with the related artists as
    /// `similarArtist` entries after the fields (none written when there are none).
    pub fn create_artist_info_response(
        &self,
        format: &str,
        element_name: &str,
        fields: &[(&str, &str)],
        similar: &[Artist],
    ) -> SubsonicReply {
        if format == "json" {
            let mut body = Fields::new();
            body.insert("status".into(), "ok".into());
            body.insert("version".into(), SUBSONIC_VERSION.into());
            let mut element: Fields = fields
                .iter()
                .map(|(k, v)| ((*k).to_string(), Value::from(*v)))
                .collect();
            if !similar.is_empty() {
                element.insert(
                    "similarArtist".into(),
                    Value::Array(
                        similar
                            .iter()
                            .map(|artist| Value::Object(build_artist_fields(artist)))
                            .collect(),
                    ),
                );
            }
            body.insert(element_name.into(), Value::Object(element));
            return self.create_json_response(Value::Object(body));
        }

        let mut element = subsonic_element(element_name);
        for (key, value) in fields {
            element.push(subsonic_element(*key).text(*value));
        }
        for artist in similar {
            let mut entry = subsonic_element("similarArtist");
            attributes(&mut entry, &build_artist_fields(artist));
            element.push(entry);
        }
        SubsonicReply::xml(&envelope("ok").child(element))
    }

    /// Creates a Subsonic error response.
    pub fn create_error(&self, format: &str, code: i32, message: &str) -> SubsonicReply {
        if format == "json" {
            return self.create_json_response(json!({
                "status": "failed",
                "version": SUBSONIC_VERSION,
                "error": { "code": code, "message": message },
            }));
        }
        SubsonicReply::xml(
            &envelope("failed").child(
                subsonic_element("error")
                    .attr("code", code)
                    .attr("message", message),
            ),
        )
    }

    /// Creates a Subsonic response containing a single song.
    pub fn create_song_response(&self, format: &str, song: &Song) -> SubsonicReply {
        self.create_song_response_with(format, song, None)
    }

    /// [`Self::create_song_response`] with the length an outside song's answer carries given:
    /// the caller read it from the play it settled (getSong).
    pub fn create_song_response_with(
        &self,
        format: &str,
        song: &Song,
        seconds: Option<i32>,
    ) -> SubsonicReply {
        let mut fields = self.convert_song_fields(song);
        if !song.is_local
            && let Some(seconds) = seconds.filter(|seconds| *seconds > 0)
        {
            put_after(&mut fields, "suffix", "duration", seconds.into());
        }
        if format == "json" {
            return self.create_json_response(json!({
                "status": "ok",
                "version": SUBSONIC_VERSION,
                "song": Value::Object(self.song_json(song, fields)),
            }));
        }
        SubsonicReply::xml(&envelope("ok").child(self.song_xml(
            song,
            &fields,
            Some(SUBSONIC_NAMESPACE),
            "song",
        )))
    }

    pub fn radio_playlist_fields(&self, station: &LastFmRadioStation) -> Fields {
        let duration: i64 = station.tracks.iter().map(|track| self.track_seconds(track)).sum();
        let mut fields = Fields::new();
        fields.insert("id".into(), station.id.clone().into());
        fields.insert("name".into(), station.name.clone().into());
        fields.insert("owner".into(), station.owner.clone().into());
        fields.insert("public".into(), false.into());
        fields.insert("songCount".into(), station.tracks.len().into());
        fields.insert("duration".into(), duration.into());
        fields.insert("created".into(), millis(&station.created_utc).into());
        fields.insert("changed".into(), millis(&station.changed_utc).into());
        // The station's own id, so each station gets its own cover rather than one shared one.
        fields.insert("coverArt".into(), station.id.clone().into());
        fields.insert("readonly".into(), true.into());
        fields.insert("validUntil".into(), millis(&station.valid_until_utc).into());
        // octoLists v2: the group of Octo's lists this row belongs to.
        fields.insert(
            "octoGroup".into(),
            octo_core::library::generated_playlist_service::STATION_GROUP.into(),
        );
        fields
    }

    pub fn create_radio_playlist_response(
        &self,
        format: &str,
        station: &LastFmRadioStation,
        songs: &[Song],
    ) -> SubsonicReply {
        self.create_songs_playlist_response(format, self.radio_playlist_fields(station), songs)
    }

    /// A playlist of songs made now, with `fields` as its row; the count and length are the
    /// rows' as they go out. Songs go out as `song` elements in XML.
    pub fn create_songs_playlist_response(
        &self,
        format: &str,
        mut fields: Fields,
        songs: &[Song],
    ) -> SubsonicReply {
        let rows: Vec<(Fields, &Song)> = songs
            .iter()
            .map(|song| (self.convert_song_fields(song), song))
            .collect();
        fields.insert("songCount".into(), rows.len().into());
        let duration: i64 = rows.iter().map(|(row, _)| fields_seconds(row)).sum();
        fields.insert("duration".into(), duration.into());
        if format.eq_ignore_ascii_case("json") {
            let mut playlist = row_writer::json_row(RowKind::Playlist, &fields, ServeShape::Full);
            playlist.insert(
                "entry".into(),
                Value::Array(
                    rows.into_iter()
                        .map(|(row, song)| Value::Object(self.song_json(song, row)))
                        .collect(),
                ),
            );
            return self.create_json_response(json!({
                "status": "ok", "version": SUBSONIC_VERSION, "playlist": playlist,
            }));
        }
        let ns = Some(SUBSONIC_NAMESPACE);
        let mut playlist = row_writer::xml_row(ns, "playlist", RowKind::Playlist, &fields, ServeShape::Full);
        for (row, song) in &rows {
            playlist.push(self.song_xml(song, row, ns, "song"));
        }
        SubsonicReply::xml(&envelope("ok").child(playlist))
    }

    /// getStationSongs's answer: the station's id and name, and its songs as getPlaylist lists a
    /// station's entries.
    pub fn create_station_songs_response(
        &self,
        format: &str,
        station: &LastFmRadioStation,
        songs: &[Song],
    ) -> SubsonicReply {
        let mut fields = Fields::new();
        fields.insert("id".into(), station.id.clone().into());
        fields.insert("name".into(), station.name.clone().into());
        if format.eq_ignore_ascii_case("json") {
            fields.insert(
                "entry".into(),
                Value::Array(
                    songs
                        .iter()
                        .map(|song| Value::Object(self.convert_song_to_json(song)))
                        .collect(),
                ),
            );
            return self.create_json_response(json!({
                "status": "ok", "version": SUBSONIC_VERSION, "stationSongs": fields,
            }));
        }
        let mut element = subsonic_element("stationSongs");
        attributes(&mut element, &fields);
        for song in songs {
            let mut entry = self.convert_song_to_xml(song, Some(SUBSONIC_NAMESPACE));
            entry.name = "entry".into();
            element.push(entry);
        }
        SubsonicReply::xml(&envelope("ok").child(element))
    }

    /// A playlist whose entries were made for this answer: Navidrome's own songs as Navidrome
    /// described them, and outside songs as [`Self::convert_song_to_json`] made them. The count
    /// and length are the rows'. A generated mix's answer is built from rows stored earlier, with
    /// [`Self::create_stored_entries_playlist_response`].
    pub fn create_entries_playlist_response(
        &self,
        format: &str,
        fields: Fields,
        entries: &[Node],
    ) -> SubsonicReply {
        let rows = entries.iter().map(|entry| self.node_row(entry, false)).collect();
        self.playlist_reply(format, fields, rows, true)
    }

    /// A playlist whose entries were stored earlier: Navidrome's own songs as Navidrome described
    /// them then, and outside songs as stored, each brought up to what its next play serves now
    /// ([`Self::refresh_outside_row`]); a row made for this answer
    /// ([`Self::convert_song_to_json_fresh`]) is taken as it is. The count and length are the
    /// rows'.
    pub fn create_stored_entries_playlist_response(
        &self,
        format: &str,
        fields: Fields,
        entries: &[Node],
    ) -> SubsonicReply {
        let rows = entries.iter().map(|entry| self.node_row(entry, true)).collect();
        self.playlist_reply(format, fields, rows, true)
    }

    /// One entry read as a node: an outside row (a string `id` and `isExternal` true) as fields,
    /// brought up to date when `stored` and not marked fresh; anything else as Navidrome wrote it.
    fn node_row(&self, entry: &Node, stored: bool) -> PlaylistRow {
        let outside = entry.get("id").is_some_and(|id| matches!(id, Node::String(_)))
            && matches!(entry.get("isExternal"), Some(Node::Bool(true)));
        if !outside {
            return PlaylistRow::Navidrome(entry.clone());
        }
        match entry.to_value() {
            Value::Object(fields) => self.outside_row(fields, stored),
            _ => PlaylistRow::Navidrome(entry.clone()),
        }
    }

    /// One entry read as a value, as [`Self::node_row`] reads a node.
    fn value_row(&self, entry: &Value, stored: bool) -> PlaylistRow {
        let outside = entry.get("id").is_some_and(Value::is_string)
            && entry.get("isExternal").and_then(Value::as_bool) == Some(true);
        match entry {
            Value::Object(fields) if outside => self.outside_row(fields.clone(), stored),
            _ => PlaylistRow::Library(entry.clone()),
        }
    }

    fn outside_row(&self, mut fields: Fields, stored: bool) -> PlaylistRow {
        let fresh = fields.shift_remove(FRESH_ROW_MARK).is_some();
        if stored && !fresh {
            let id = fields
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            self.refresh_outside_row(&mut fields, &id, true);
        }
        PlaylistRow::Outside(row_writer::json_row(
            RowKind::Song,
            &fields,
            self.id_registry.serve_shape(),
        ))
    }

    /// A playlist answer over its rows: `songCount` and `duration` are the rows', the row's own
    /// fields go through the Playlist table, and each entry is written by the one row writer.
    /// `as_nodes` keeps a JSON answer in Navidrome's own number text.
    fn playlist_reply(
        &self,
        format: &str,
        mut fields: Fields,
        rows: Vec<PlaylistRow>,
        as_nodes: bool,
    ) -> SubsonicReply {
        fields.insert("songCount".into(), rows.len().into());
        let duration: i64 = rows.iter().map(PlaylistRow::seconds).sum();
        fields.insert("duration".into(), duration.into());
        let fields = row_writer::json_row(RowKind::Playlist, &fields, ServeShape::Full);
        let shape = self.id_registry.serve_shape();
        if format.eq_ignore_ascii_case("json") {
            if as_nodes {
                let mut playlist = match to_node(&Value::Object(fields)) {
                    Node::Object(map) => map,
                    _ => unreachable!("an object converts to an object"),
                };
                playlist.insert(
                    "entry".into(),
                    Node::Array(rows.into_iter().map(|row| row.into_node(shape)).collect()),
                );
                let mut response = indexmap::IndexMap::new();
                response.insert("status".to_string(), Node::String("ok".into()));
                response.insert("version".to_string(), Node::String(SUBSONIC_VERSION.into()));
                response.insert("playlist".to_string(), Node::Object(playlist));
                let mut root = indexmap::IndexMap::new();
                root.insert("subsonic-response".to_string(), Node::Object(response));
                return SubsonicReply::json_text(Node::Object(root).to_json_string(false));
            }
            let mut playlist = fields;
            playlist.insert(
                "entry".into(),
                Value::Array(rows.into_iter().map(|row| row.into_value(shape)).collect()),
            );
            return self.create_json_response(json!({
                "status": "ok",
                "version": SUBSONIC_VERSION,
                "playlist": Value::Object(playlist),
            }));
        }
        let ns = Some(SUBSONIC_NAMESPACE);
        let mut playlist = row_writer::xml_row(ns, "playlist", RowKind::Playlist, &fields, ServeShape::Full);
        for row in &rows {
            playlist.push(row.xml(ns, shape));
        }
        SubsonicReply::xml(&envelope("ok").child(playlist))
    }

    /// Creates a Subsonic response containing an album with songs: the album as an AlbumID3,
    /// its length the songs' as they go out.
    pub fn create_album_response(&self, format: &str, album: &Album) -> SubsonicReply {
        let rows: Vec<(Fields, &Song)> = album
            .songs
            .iter()
            .map(|song| (self.convert_song_fields(song), song))
            .collect();
        let mut fields = self.album_detail_fields(album);
        if !rows.is_empty() {
            let duration: i64 = rows.iter().map(|(row, _)| fields_seconds(row)).sum();
            fields.insert("duration".into(), duration.into());
        }
        let shape = self.id_registry.album_shape();
        if format == "json" {
            let mut body = row_writer::json_row(RowKind::AlbumId3, &fields, shape);
            body.insert(
                "song".into(),
                Value::Array(
                    rows.into_iter()
                        .map(|(row, song)| Value::Object(self.song_json(song, row)))
                        .collect(),
                ),
            );
            return self.create_json_response(json!({
                "status": "ok",
                "version": SUBSONIC_VERSION,
                "album": body,
            }));
        }
        let ns = Some(SUBSONIC_NAMESPACE);
        let mut element = row_writer::xml_row(ns, "album", RowKind::AlbumId3, &fields, shape);
        for (row, song) in &rows {
            element.push(self.song_xml(song, row, ns, "song"));
        }
        SubsonicReply::xml(&envelope("ok").child(element))
    }

    /// An outside album's own fields as its detail sends them (an AlbumID3), without its songs.
    pub fn album_detail_fields(&self, album: &Album) -> Fields {
        let song_count: i64 = if album.songs.is_empty() {
            i64::from(album.song_count.unwrap_or(0))
        } else {
            album.songs.len() as i64
        };
        self.album_id3_fields(album, song_count)
    }

    /// The artist id an outside album's rows carry: its own, else the one minted from its name.
    fn album_artist_id(&self, album: &Album) -> String {
        album.artist_id.clone().unwrap_or_else(|| {
            self.id_registry.register(SoulseekRouting {
                kind: RoutingKind::Artist,
                artist: Some(album.artist.clone()),
                ..Default::default()
            })
        })
    }

    /// An album's length: its songs' as their rows carry them.
    fn album_seconds(&self, album: &Album) -> i64 {
        album.songs.iter().map(|song| self.row_seconds(song)).sum()
    }

    /// An album as an AlbumID3, in Navidrome's order, with the OpenSubsonic fields Navidrome sends
    /// even when empty. `created` is now: an outside album was never added. Required by strict
    /// clients (Music Assistant rejected albums without it, issue #35).
    fn album_id3_fields(&self, album: &Album, song_count: i64) -> Fields {
        let artist_id = self.album_artist_id(album);
        let artist_list = json!([{ "id": artist_id, "name": album.artist }]);
        let genre = album.genre.clone().unwrap_or_default();
        let genres = if is_blank(&genre) {
            Value::Array(Vec::new())
        } else {
            json!([{ "name": genre.trim() }])
        };
        let mut release_date = Fields::new();
        if let Some(year) = album.year {
            release_date.insert("year".into(), year.into());
        }
        let mut fields = Fields::new();
        fields.insert("id".into(), album.id.clone().into());
        fields.insert("name".into(), album.title.clone().into());
        fields.insert("artist".into(), album.artist.clone().into());
        fields.insert("artistId".into(), artist_id.into());
        fields.insert("coverArt".into(), album.id.clone().into());
        fields.insert("songCount".into(), song_count.into());
        fields.insert("duration".into(), self.album_seconds(album).into());
        fields.insert("created".into(), self.album_created(album).into());
        if let Some(year) = album.year {
            fields.insert("year".into(), year.into());
        }
        fields.insert("genre".into(), genre.into());
        fields.insert("userRating".into(), 0.into());
        fields.insert("genres".into(), genres);
        fields.insert("musicBrainzId".into(), "".into());
        fields.insert("isCompilation".into(), album.is_compilation().into());
        fields.insert("sortName".into(), to_lower_invariant(&album.title).into());
        fields.insert("discTitles".into(), Value::Array(Vec::new()));
        fields.insert("originalReleaseDate".into(), Value::Object(Fields::new()));
        fields.insert("releaseDate".into(), Value::Object(release_date));
        fields.insert("releaseTypes".into(), album.release_types.clone().into());
        fields.insert("recordLabels".into(), Value::Array(Vec::new()));
        fields.insert("moods".into(), Value::Array(Vec::new()));
        fields.insert("artists".into(), artist_list);
        fields.insert("displayArtist".into(), album.artist.clone().into());
        fields.insert(
            "explicitStatus".into(),
            explicit_status::for_clients(album.explicit_content_lyrics).into(),
        );
        fields.insert("version".into(), "".into());
        fields.insert("isExternal".into(), (!album.is_local).into());
        if let Some(owned) = album.owned_count {
            fields.insert("ownedCount".into(), owned.into());
        }
        fields
    }

    /// An album listed as a child (`isDir` true), in Navidrome's order, with the OpenSubsonic
    /// fields Navidrome sends even when empty, and Octo's `releaseTypes`. The year is left out
    /// when unknown: Deezer's album search carries none, and asking each album's detail for it
    /// costs a request per row.
    fn child_album_fields(&self, album: &Album) -> Fields {
        let artist_id = self.album_artist_id(album);
        let artist_list = json!([{ "id": artist_id, "name": album.artist }]);
        let genre = album.genre.clone().unwrap_or_default();
        let genres = if is_blank(&genre) {
            Value::Array(Vec::new())
        } else {
            json!([{ "name": genre.trim() }])
        };
        let mut fields = Fields::new();
        fields.insert("id".into(), album.id.clone().into());
        fields.insert("parent".into(), artist_id.clone().into());
        fields.insert("isDir".into(), true.into());
        fields.insert("title".into(), album.title.clone().into());
        fields.insert("name".into(), album.title.clone().into());
        fields.insert("album".into(), album.title.clone().into());
        fields.insert("artist".into(), album.artist.clone().into());
        if let Some(year) = album.year {
            fields.insert("year".into(), year.into());
        }
        fields.insert("genre".into(), genre.into());
        fields.insert("coverArt".into(), album.id.clone().into());
        fields.insert("duration".into(), self.album_seconds(album).into());
        fields.insert("created".into(), self.album_created(album).into());
        fields.insert("artistId".into(), artist_id.into());
        fields.insert("songCount".into(), album.song_count.unwrap_or(0).into());
        fields.insert("bpm".into(), 0.into());
        fields.insert("comment".into(), "".into());
        fields.insert("sortName".into(), to_lower_invariant(&album.title).into());
        fields.insert("mediaType".into(), "album".into());
        fields.insert("musicBrainzId".into(), "".into());
        fields.insert("isrc".into(), Value::Array(Vec::new()));
        fields.insert("genres".into(), genres);
        fields.insert("replayGain".into(), Value::Object(Fields::new()));
        fields.insert("channelCount".into(), 0.into());
        fields.insert("samplingRate".into(), 0.into());
        fields.insert("bitDepth".into(), 0.into());
        fields.insert("moods".into(), Value::Array(Vec::new()));
        fields.insert("artists".into(), artist_list.clone());
        fields.insert("displayArtist".into(), album.artist.clone().into());
        fields.insert("albumArtists".into(), artist_list);
        fields.insert("displayAlbumArtist".into(), album.artist.clone().into());
        fields.insert("contributors".into(), Value::Array(Vec::new()));
        fields.insert("displayComposer".into(), "".into());
        fields.insert(
            "explicitStatus".into(),
            explicit_status::for_clients(album.explicit_content_lyrics).into(),
        );
        fields.insert("groupings".into(), Value::Array(Vec::new()));
        fields.insert("works".into(), Value::Array(Vec::new()));
        fields.insert("movements".into(), Value::Array(Vec::new()));
        fields.insert("releaseTypes".into(), album.release_types.clone().into());
        fields.insert("isExternal".into(), (!album.is_local).into());
        if let Some(owned) = album.owned_count {
            fields.insert("ownedCount".into(), owned.into());
        }
        fields
    }

    /// Creates a Subsonic response for a playlist represented as an album.
    /// Playlists appear as albums with genre "Playlist".
    pub fn create_playlist_as_album_response(
        &self,
        format: &str,
        playlist: &ExternalPlaylist,
        tracks: &[Song],
    ) -> SubsonicReply {
        let rows: Vec<(Fields, &Song)> = tracks
            .iter()
            .map(|song| (self.convert_song_fields(song), song))
            .collect();
        let total_duration: i64 = rows.iter().map(|(row, _)| fields_seconds(row)).sum();

        // Build artist name with emoji and curator
        let artist_name = curator_artist_name(playlist);
        let artist_id = curator_artist_id(playlist);

        if format == "json" {
            return self.create_json_response(json!({
                "status": "ok",
                "version": SUBSONIC_VERSION,
                "album": {
                    "id": playlist.id,
                    "name": playlist.name,
                    "artist": artist_name,
                    "artistId": artist_id,
                    "coverArt": playlist.id,
                    "songCount": tracks.len(),
                    "duration": total_duration,
                    "year": playlist.created_date.map(|d| year_of(&d)).unwrap_or(0),
                    "genre": "Playlist",
                    "isCompilation": false,
                    "created": playlist.created_date.map(|d| seconds(&d)),
                    "song": rows.into_iter().map(|(row, song)| Value::Object(self.song_json(song, row))).collect::<Vec<_>>(),
                }
            }));
        }

        let mut album = subsonic_element("album")
            .attr("id", &playlist.id)
            .attr("name", &playlist.name)
            .attr("artist", &artist_name)
            .attr("artistId", &artist_id)
            .attr("songCount", tracks.len())
            .attr("duration", total_duration)
            .attr("genre", "Playlist")
            .attr("coverArt", &playlist.id);

        if let Some(created) = &playlist.created_date {
            album.set_attr("year", year_of(created));
            album.set_attr("created", seconds(created));
        }

        for (row, song) in &rows {
            album.push(self.song_xml(song, row, Some(SUBSONIC_NAMESPACE), "song"));
        }

        SubsonicReply::xml(&envelope("ok").child(album))
    }

    /// Creates a Subsonic response containing an artist with albums.
    pub fn create_artist_response(&self, format: &str, artist: &Artist, albums: &[Album]) -> SubsonicReply {
        self.create_artist_page_response(format, artist, albums, false)
    }

    /// [`Self::create_artist_response`], saying (`octoAlbumsPending`) when more of the artist's
    /// albums are still being looked up, so a client may ask again in a moment.
    pub fn create_artist_page_response(
        &self,
        format: &str,
        artist: &Artist,
        albums: &[Album],
        more_coming: bool,
    ) -> SubsonicReply {
        if format == "json" {
            let mut page = json!({
                "id": artist.id,
                "name": artist.name,
                "coverArt": artist.id,
                "albumCount": albums.len(),
            });
            if let Some(url) = artist.image_url.as_deref().filter(|u| !u.is_empty()) {
                page["artistImageUrl"] = url.into();
            }
            page["album"] = albums
                .iter()
                .map(|a| Value::Object(self.convert_album_to_json(a)))
                .collect::<Vec<_>>()
                .into();
            if more_coming {
                page["octoAlbumsPending"] = true.into();
            }
            return self.create_json_response(json!({
                "status": "ok",
                "version": SUBSONIC_VERSION,
                "artist": page,
            }));
        }

        let mut element = subsonic_element("artist")
            .attr("id", &artist.id)
            .attr("name", &artist.name)
            .attr("coverArt", &artist.id)
            .attr("albumCount", albums.len())
            .children(
                albums
                    .iter()
                    .map(|a| self.convert_album_to_xml(a, Some(SUBSONIC_NAMESPACE))),
            );
        if more_coming {
            element = element.attr("octoAlbumsPending", true);
        }
        SubsonicReply::xml(&envelope("ok").child(element))
    }

    /// An ok response in the format the client asked for, from the JSON-shaped data Octo
    /// merges (Navidrome's JSON with outside songs or albums added). The merge only reads
    /// JSON, so a client asking for XML used to get Navidrome's own XML back, without the
    /// outside songs: half an album. XML is written the way OpenSubsonic writes it, see
    /// [`json_shape_to_xml`].
    pub fn create_merged_response(&self, format: &str, element_name: &str, data: &Value) -> SubsonicReply {
        if format == "json" {
            let mut body = Fields::new();
            body.insert("status".into(), "ok".into());
            body.insert("version".into(), SUBSONIC_VERSION.into());
            body.insert(element_name.into(), data.clone());
            return self.create_json_response(Value::Object(body));
        }
        SubsonicReply::xml(&envelope("ok").child(self.merged_xml(
            Some(SUBSONIC_NAMESPACE),
            element_name,
            data,
        )))
    }

    /// [`json_shape_to_xml`] for a merged answer, with every row Octo made (`isExternal` true)
    /// written by the one row writer for its type and the client's shape. Rows inside a row
    /// (`song`, `entry`, `child`, `album`, `playlist`) follow the row's own fields.
    fn merged_xml(&self, ns: Option<&str>, name: &str, value: &Value) -> XElement {
        const ROW_LISTS: &[&str] = &["song", "entry", "child", "album", "playlist"];
        let Value::Object(fields) = value else {
            return json_shape_to_xml(ns, name, value);
        };
        let mut own = Fields::new();
        let mut nested: Vec<(&str, &Vec<Value>)> = Vec::new();
        for (key, field) in fields {
            match field {
                Value::Array(items)
                    if ROW_LISTS.contains(&key.as_str()) && items.iter().any(Value::is_object) =>
                {
                    nested.push((key.as_str(), items));
                }
                _ => {
                    own.insert(key.clone(), field.clone());
                }
            }
        }
        let outside = own.get("isExternal").and_then(Value::as_bool) == Some(true);
        let mut element = match row_writer::kind_of(name, &own).filter(|_| outside) {
            Some(kind) => row_writer::xml_row(ns, name, kind, &own, self.shape_of(kind)),
            None => json_shape_to_xml(ns, name, &Value::Object(own)),
        };
        for (key, items) in nested {
            for item in items.iter().filter(|item| !item.is_null()) {
                element.push(self.merged_xml(ns, key, item));
            }
        }
        element
    }

    /// The client's shape for a row of `kind`.
    fn shape_of(&self, kind: RowKind) -> ServeShape {
        match kind {
            RowKind::Song => self.id_registry.serve_shape(),
            RowKind::AlbumChild | RowKind::AlbumId3 => self.id_registry.album_shape(),
            RowKind::Playlist => ServeShape::Full,
        }
    }

    /// Creates a JSON Subsonic response with "subsonic-response" key (with hyphen).
    pub fn create_json_response(&self, response_content: Value) -> SubsonicReply {
        let mut response = Fields::new();
        response.insert("subsonic-response".into(), response_content);
        SubsonicReply::json(&Value::Object(response))
    }

    /// Navidrome's getOpenSubsonicExtensions with Octo's own added, in the format asked for.
    /// A failed answer passes through untouched; with no answer at all, Octo lists its own.
    ///
    /// octoTopSongs, octoRadioSources, octoTransitions, octoStations and octoPlaces are left out;
    /// [`Self::merge_open_subsonic_extensions_with`] lists them.
    pub fn merge_open_subsonic_extensions(
        &self,
        format: &str,
        upstream: Option<&[u8]>,
        content_type: Option<&str>,
        lyrics_choices: bool,
        library_actions: bool,
    ) -> SubsonicReply {
        self.merge_open_subsonic_extensions_with(
            format,
            upstream,
            content_type,
            lyrics_choices,
            library_actions,
            false,
            false,
            false,
            false,
            false,
            false,
        )
    }

    /// [`merge_open_subsonic_extensions`](Self::merge_open_subsonic_extensions) with octoTopSongs
    /// listed while `top_songs` (search discovery) is on, its lists being outside songs that
    /// discovery being off hides, octoRadioSources while radio can answer (`radio_sources`),
    /// octoTransitions while octo-sonic makes profiles (`transitions`), octoStations while
    /// radio stations are served as playlists (`stations`), octoPlaces while the place data
    /// can be read (`places`), and octoAnimatedArt while animated art is on
    /// (`animated_art`).
    pub fn merge_open_subsonic_extensions_with(
        &self,
        format: &str,
        upstream: Option<&[u8]>,
        content_type: Option<&str>,
        lyrics_choices: bool,
        library_actions: bool,
        top_songs: bool,
        radio_sources: bool,
        transitions: bool,
        stations: bool,
        places: bool,
        animated_art: bool,
    ) -> SubsonicReply {
        let json = format.eq_ignore_ascii_case("json");
        // octoLyrics is only listed while its lookups can run, so a client never offers a
        // "choose lyrics" that can only answer that lookups are off. octoLibraryActions is only
        // listed while library actions are on, octoRadioSources while radio can answer, and
        // octoPlaces while there is place data to answer from, for the same reason.
        let own: Vec<(&str, &[i32])> = OWN_EXTENSIONS
            .iter()
            .copied()
            .filter(|(name, _)| lyrics_choices || *name != LYRICS_EXTENSION)
            .filter(|(name, _)| library_actions || *name != LIBRARY_ACTIONS_EXTENSION)
            .filter(|(name, _)| top_songs || *name != TOP_SONGS_EXTENSION)
            .filter(|(name, _)| {
                radio_sources
                    || (*name != RADIO_SOURCES_EXTENSION
                        && *name != RADIO_DISCOVERY_EXTENSION
                        && *name != RADIO_FOLLOW_UP_EXTENSION)
            })
            .filter(|(name, _)| transitions || *name != TRANSITIONS_EXTENSION)
            .filter(|(name, _)| stations || *name != STATIONS_EXTENSION)
            .filter(|(name, _)| places || *name != PLACES_EXTENSION)
            .filter(|(name, _)| animated_art || *name != ANIMATED_ART_EXTENSION)
            .collect();

        if let Some(upstream) = upstream.filter(|u| !u.is_empty()) {
            let merged = if json {
                merge_extensions_json(upstream, &own)
                    .map(|text| SubsonicReply::content(text, "application/json"))
            } else {
                merge_extensions_xml(upstream, &own)
                    .map(|text| SubsonicReply::content(text, content_type.unwrap_or("application/xml")))
            };
            // Not something this can read. Hand it back as it came rather than break the call.
            return merged.unwrap_or_else(|| {
                SubsonicReply::file(
                    upstream.to_vec(),
                    content_type.unwrap_or(if json {
                        "application/json"
                    } else {
                        "application/xml"
                    }),
                )
            });
        }

        if json {
            return self.create_json_response(json!({
                "status": "ok",
                "version": SUBSONIC_VERSION,
                "type": "octo",
                "openSubsonicExtensions": own
                    .iter()
                    .map(|(name, versions)| json!({ "name": name, "versions": versions }))
                    .collect::<Vec<_>>(),
            }));
        }
        let mut response = envelope("ok");
        for (name, versions) in &own {
            response.push(
                subsonic_element("openSubsonicExtensions")
                    .attr("name", *name)
                    .children(
                        versions
                            .iter()
                            .map(|v| subsonic_element("versions").text(v.to_string())),
                    ),
            );
        }
        SubsonicReply::xml(&response)
    }

    /// A song as a Subsonic JSON row, for an answer made now: the shape both serializers render
    /// (see [`attributes`] for why there is only one), with an outside song's learned fields as
    /// its next play serves this caller.
    pub fn convert_song_to_json(&self, song: &Song) -> Fields {
        let fields = self.convert_song_fields(song);
        self.song_json(song, fields)
    }

    /// [`Self::convert_song_to_json`] for a row going into an answer of stored rows
    /// ([`Self::create_stored_chart_playlist_response`]): marked as made now, so that answer
    /// takes it as it is.
    pub fn convert_song_to_json_fresh(&self, song: &Song) -> Fields {
        let mut fields = self.convert_song_to_json(song);
        if !song.is_local {
            fields.insert(FRESH_ROW_MARK.into(), true.into());
        }
        fields
    }

    /// A song as stored for a later answer (a chart made, New Releases made): an outside song
    /// carries nothing learned (the catalog's length, the default declaration, no size, no gain,
    /// no proven ids), so the answer that serves it later applies what is known then.
    pub fn convert_song_to_json_stored(&self, song: &Song) -> Fields {
        if song.is_local
            && let Some(row) = song.library_row.as_deref()
        {
            return self.library_row_fields(song, row);
        }
        let fields = self.song_base_fields(song);
        if song.is_local {
            return fields;
        }
        row_writer::json_row(RowKind::Song, &fields, ServeShape::Full)
    }

    /// The content type a client picks its decoder from, for a library file's suffix.
    pub fn content_type_for(suffix: &str) -> &'static str {
        match suffix {
            "mp3" => "audio/mpeg",
            "flac" => "audio/flac",
            "m4a" | "aac" | "alac" | "mp4" => "audio/mp4",
            "ogg" | "opus" | "oga" => "audio/ogg",
            "wav" => "audio/wav",
            _ => "application/octet-stream",
        }
    }

    /// A row's fields before the writer: a library song Octo re-renders from Navidrome's own row,
    /// a library song from its parts, an outside song with what is learned of its next play.
    fn convert_song_fields(&self, song: &Song) -> Fields {
        if song.is_local
            && let Some(row) = song.library_row.as_deref()
        {
            return self.library_row_fields(song, row);
        }
        let mut fields = self.song_base_fields(song);
        if !song.is_local {
            self.refresh_outside_row(&mut fields, &song.id, false);
        }
        fields
    }

    /// A row's fields as JSON for this answer's client.
    fn song_json(&self, song: &Song, fields: Fields) -> Fields {
        let shape = self.id_registry.serve_shape();
        if song.is_local {
            return row_writer::shaped(RowKind::Song, &fields, shape);
        }
        row_writer::json_row(RowKind::Song, &fields, shape)
    }

    /// A row's fields as an XML element named `name` for this answer's client: an outside song by
    /// the one row writer, a library song re-rendered from Navidrome's row as Navidrome's XML
    /// writes it, any other library song with its plain fields as attributes, its plain lists as
    /// text elements and a measured gain as an element.
    fn song_xml(&self, song: &Song, fields: &Fields, ns: Option<&str>, name: &str) -> XElement {
        let shape = self.id_registry.serve_shape();
        if !song.is_local {
            return row_writer::xml_row(ns, name, RowKind::Song, fields, shape);
        }
        if song.library_row.is_some() {
            return row_writer::library_xml(ns, name, RowKind::Song, fields, shape);
        }
        let fields = row_writer::shaped(RowKind::Song, fields, shape);
        let mut element = XElement::in_namespace(ns, name);
        attributes(&mut element, &fields);
        text_lists(&mut element, &fields, ns);
        if let Some(gain) = fields
            .get("replayGain")
            .filter(|gain| gain.as_object().is_some_and(|g| !g.is_empty()))
        {
            element.push(json_shape_to_xml(ns, "replayGain", gain));
        }
        element
    }

    /// A library song Octo re-renders (radio, the Discovery blend, sounds alike): Navidrome's own
    /// row as it described it to the listener, marked as the library's, with Octo's own fields
    /// laid over (which radio source suggested it).
    fn library_row_fields(&self, song: &Song, row: &Value) -> Fields {
        let mut fields = match self.convert_subsonic_json_element(row, true) {
            Some(Value::Object(fields)) => fields,
            _ => Fields::new(),
        };
        if let Some(by) = song.suggested_by.as_deref().filter(|by| !by.is_empty()) {
            fields.insert("octoSuggestedBy".into(), by.into());
        }
        fields
    }

    /// A song's fields with nothing learned: a library song as its parts say (its path, size and
    /// the file defaults it reaches here without), an outside song with no file facts at all
    /// (no path, no `created`, no size) and the OpenSubsonic fields every outside row carries.
    /// An outside song's length here is the catalog's for this very track; it is declared as
    /// YouTube's format 140 (AAC in mp4 at 128 kbps) until [`Self::refresh_outside_row`] says
    /// what its next play serves. A song whose length is not known goes out without one, never
    /// a guess: a player planning a crossfade from a made-up length cuts the song short.
    ///
    /// Ids: an external artist or album without one gets a Navidrome-shaped id minted by the
    /// registry, so getCoverArt can find its artwork (Arpeggio drops entries whose cover 404s).
    /// An outside song with no album is shown as a single named after itself, since iOS clients
    /// (Arpeggi, Narjo) drop songs with an empty album. The year is left out when unknown: a
    /// made-up year is something a listener sees and sorts by.
    fn song_base_fields(&self, song: &Song) -> Fields {
        let outside = !song.is_local;
        let local_suffix = match song.suffix.as_deref() {
            Some(suffix) if !is_blank(suffix) => to_lower_invariant(suffix.trim()),
            _ => "flac".to_string(),
        };
        let bit_rate: i32 = if outside {
            128
        } else {
            song.bit_rate.filter(|rate| *rate > 0).unwrap_or(1411)
        };
        let suffix = if outside {
            "m4a".to_string()
        } else {
            local_suffix.clone()
        };
        let content_type = if outside {
            "audio/mp4"
        } else {
            Self::content_type_for(&local_suffix)
        };
        let duration = if outside {
            song.catalog_seconds
        } else {
            song.duration
        }
        .filter(|&d| d > 0);
        let est_size = i64::from(duration.unwrap_or(0)) * i64::from(bit_rate) * 125;

        let album_name = if is_blank(&song.album) {
            song.title.clone()
        } else {
            song.album.clone()
        };

        let artist_id = song.artist_id.clone().unwrap_or_else(|| {
            self.id_registry.register(SoulseekRouting {
                kind: RoutingKind::Artist,
                artist: Some(song.artist.clone()),
                ..Default::default()
            })
        });
        let discovery_row =
            !song.is_local && song.suggested_by.as_deref().and_then(source_genre_for).is_some();
        let album_id = song.album_id.clone().unwrap_or_else(|| {
            if discovery_row {
                format!("{}-al", song.id)
            } else {
                self.id_registry.register(SoulseekRouting {
                    kind: RoutingKind::Album,
                    artist: Some(song.artist.clone()),
                    album: Some(album_name.clone()),
                    ..Default::default()
                })
            }
        });

        // Avoid empty path segments: clients that lex on '/' (Arpeggio in particular) treat a
        // double slash as malformed and quietly drop the entry.
        let path = format!("{}/{}/{}.{}", song.artist, album_name, song.title, suffix);
        let artists = self.artist_entries(song, &artist_id);
        let track = song.track.unwrap_or(1);
        let genres = match song.genre.as_deref().map(str::trim) {
            Some(genre) if outside && !genre.is_empty() => json!([{ "name": genre }]),
            _ => Value::Array(Vec::new()),
        };

        // The row's origin as a genre badge: only an outside row a discovery service suggested
        // gets one, and both genre fields carry it — `genre` for the string-reading clients,
        // `genres` for the OpenSubsonic ones (Feishin's Genre column) that read badges from the
        // list. A library row, a radio row, and an unlabeled outside row keep what they had.
        let source_genre = if song.is_local {
            None
        } else {
            song.suggested_by
                .as_deref()
                .filter(|by| !by.is_empty())
                .and_then(source_genre_for)
        };
        let (genre, genres) = match source_genre {
            Some(source) => {
                let (genre, genres) = genres_with_source(song.genre.as_deref(), source);
                (genre, Value::Array(genres))
            }
            None => (song.genre.clone().unwrap_or_default(), genres),
        };

        let mut fields = Fields::new();
        fields.insert("id".into(), song.id.clone().into());
        fields.insert("parent".into(), album_id.clone().into());
        fields.insert("isDir".into(), false.into());
        fields.insert("title".into(), song.title.clone().into());
        fields.insert("album".into(), album_name.into());
        fields.insert("artist".into(), song.artist.clone().into());
        fields.insert("track".into(), track.into());
        fields.insert("genre".into(), genre.into());
        fields.insert("coverArt".into(), song.id.clone().into());
        if !outside {
            fields.insert("size".into(), est_size.into());
        }
        fields.insert("contentType".into(), content_type.into());
        fields.insert("suffix".into(), suffix.into());
        if let Some(duration) = duration {
            fields.insert("duration".into(), duration.into());
        }
        fields.insert("bitRate".into(), bit_rate.into());
        if outside {
            if let Some(disc) = song.disc_number.filter(|disc| *disc > 0) {
                fields.insert("discNumber".into(), disc.into());
            }
        } else {
            fields.insert("path".into(), path.into());
            fields.insert("created".into(), millis(&self.clock.now()).into());
        }
        fields.insert("albumId".into(), album_id.into());
        fields.insert("artistId".into(), artist_id.clone().into());
        fields.insert("type".into(), "music".into());
        fields.insert("isVideo".into(), false.into());
        fields.insert("mediaType".into(), "song".into());
        let (channels, rate, depth) = if outside { (0, 0, 0) } else { (2, 44100, 16) };
        fields.insert("channelCount".into(), channels.into());
        fields.insert("samplingRate".into(), rate.into());
        fields.insert("bitDepth".into(), depth.into());
        if outside {
            fields.insert("bpm".into(), 0.into());
            fields.insert("comment".into(), "".into());
            fields.insert("musicBrainzId".into(), "".into());
        }
        fields.insert("artists".into(), artists);
        fields.insert("displayArtist".into(), song.artist.clone().into());
        fields.insert(
            "albumArtists".into(),
            json!([{ "id": artist_id, "name": song.artist }]),
        );
        fields.insert("displayAlbumArtist".into(), song.artist.clone().into());
        fields.insert("contributors".into(), Value::Array(Vec::new()));
        if outside {
            fields.insert(
                "displayComposer".into(),
                song.composer
                    .clone()
                    .unwrap_or_default()
                    .trim()
                    .to_string()
                    .into(),
            );
        }
        // OpenSubsonic's word for the catalog's flag ("explicit", "clean" or ""), so a client can
        // mark an outside song before it is added. A library song carries what Navidrome said.
        fields.insert(
            "explicitStatus".into(),
            explicit_status::for_clients(song.explicit_content_lyrics).into(),
        );
        // OpenSubsonic's isrc is a list: an album track Deezer described carries its code, and a
        // library song keeps the ones Navidrome gave it.
        fields.insert("isrc".into(), song.isrcs_for_clients().into());
        // The row's own genres plus its source badge, or what every other row
        // carries: an outside row's own genre, else the empty list OpenSubsonic asks for.
        fields.insert("genres".into(), genres);
        fields.insert("moods".into(), Value::Array(Vec::new()));
        if outside {
            fields.insert("groupings".into(), Value::Array(Vec::new()));
            fields.insert("works".into(), Value::Array(Vec::new()));
            fields.insert("movements".into(), Value::Array(Vec::new()));
        }
        fields.insert("replayGain".into(), Value::Object(Fields::new()));
        fields.insert("sortName".into(), to_lower_invariant(&song.title).into());
        fields.insert("isExternal".into(), outside.into());
        if let Some(year) = song.year {
            fields.insert("year".into(), year.into());
        }
        // Which source suggested the song: radio answers carry their source (octoRadioSources),
        // an outside-search row the label of the origin it came by ("YouTube Music (song)",
        // "YouTube Music (video)").
        if let Some(by) = song.suggested_by.as_deref().filter(|by| !by.is_empty()) {
            fields.insert("octoSuggestedBy".into(), by.into());
        }
        fields
    }

    /// The `artists` entries of a song row: one per name when the source listed several apart,
    /// each with the id its own artist routing mints; else the one joined artist, `joined_id`.
    fn artist_entries(&self, song: &Song, joined_id: &str) -> Value {
        if song.credited_artists.len() < 2 {
            return json!([{ "id": joined_id, "name": song.artist }]);
        }
        let entries = song
            .credited_artists
            .iter()
            .enumerate()
            .map(|(index, name)| {
                let id = if index == 0 { song.artist_id.clone() } else { None }.unwrap_or_else(|| {
                    self.id_registry.register(SoulseekRouting {
                        kind: RoutingKind::Artist,
                        artist: Some(name.clone()),
                        ..Default::default()
                    })
                });
                json!({ "id": id, "name": name })
            })
            .collect();
        Value::Array(entries)
    }

    /// The one writer of what is learned about an outside song after its row is made, for a row
    /// made now and for one stored earlier (`stored`), from what the next play serves this
    /// caller ([`IdRegistry::row_facts`]): the length (else the catalog's), the declared format,
    /// the size only when exactly known, the gain (`{}` until measured; a measured 0 dB is
    /// written), the tempo (0 when unknown), the ids a proof gave it, and the OpenSubsonic fields
    /// every outside row carries. A stored row loses whatever was learned for it before and is not
    /// known now, and its length when none is known. The registry hears of the row, and of what is
    /// still to be learned for it.
    pub fn refresh_outside_row(&self, fields: &mut Fields, song_id: &str, stored: bool) {
        let RowFacts {
            seconds,
            declared,
            size,
            gain,
            catalog,
            bpm,
            proven,
            wanted,
            lossless_declared,
            ..
        } = self.id_registry.row_facts(song_id);
        self.id_registry.outside_listed(song_id);

        match seconds.or(catalog).filter(|seconds| *seconds > 0) {
            Some(seconds) => put_after(fields, "suffix", "duration", seconds.into()),
            None if stored => {
                fields.shift_remove("duration");
            }
            None => {}
        }

        let declared = declared
            .or_else(|| lossless_declared.then(flac_declaration))
            .unwrap_or_else(stream_declaration);
        fields.insert("suffix".into(), declared.suffix.into());
        fields.insert("contentType".into(), declared.content_type.into());
        match declared.bit_rate {
            Some(rate) => {
                let after = if fields.contains_key("duration") {
                    "duration"
                } else {
                    "suffix"
                };
                put_after(fields, after, "bitRate", rate.into());
            }
            None => {
                fields.shift_remove("bitRate");
            }
        }
        match size {
            Some(size) => put_after(fields, "coverArt", "size", size.into()),
            None => {
                fields.shift_remove("size");
            }
        }

        let mut replay_gain = Fields::new();
        if let Some((track_gain, peak)) = gain {
            replay_gain.insert("trackGain".into(), json!(track_gain));
            if let Some(peak) = peak {
                replay_gain.insert("trackPeak".into(), json!(peak));
            }
        }
        fields.insert("replayGain".into(), Value::Object(replay_gain));
        put_after(fields, "bitDepth", "bpm", bpm.map_or(0, i64::from).into());
        write_proven(fields, proven.as_ref());
        standard_outside_fields(fields);
        for key in ["played", "path", "created"] {
            fields.shift_remove(key);
        }
        if self.id_registry.serve_shape() == ServeShape::FileFacts {
            self.write_file_facts(fields);
        }
        fields.insert("isExternal".into(), true.into());

        if wanted.size || wanted.seconds || wanted.loudness {
            self.id_registry.facts_wanted(song_id, wanted);
        }
    }

    /// An outside row's `path` and `created` for a [`ServeShape::FileFacts`] client, placed where
    /// Navidrome writes them. The path reads as a library file's: artist and album folders, then
    /// the disc (past the first), the two-digit track and the title, each part with no slash and
    /// none empty, so two songs of one album never share it. `created` is [`NEVER_ADDED`] on every
    /// answer, so an outside song never lists as newer than the songs really added, and a genre
    /// the catalog does not know is `""` on a row made now and a stored one alike.
    fn write_file_facts(&self, fields: &mut Fields) {
        let part = |key: &str, fallback: &str| {
            let text = fields
                .get(key)
                .and_then(Value::as_str)
                .map(|text| text.replace(['/', '\\'], "_"))
                .unwrap_or_default();
            let text = text.trim().trim_start_matches('.').trim();
            if text.is_empty() {
                fallback.to_string()
            } else {
                text.to_string()
            }
        };
        let number = |key: &str| fields.get(key).and_then(Value::as_i64).filter(|n| *n > 0);
        let disc = number("discNumber")
            .filter(|disc| *disc > 1)
            .map(|disc| format!("{disc}-"))
            .unwrap_or_default();
        let track = number("track").unwrap_or(1);
        let path = format!(
            "{}/{}/{disc}{track:02} {}.{}",
            part("artist", "Unknown Artist"),
            part("album", "Unknown Album"),
            part("title", "Unknown Title"),
            part("suffix", "m4a"),
        );
        if !fields.get("genre").is_some_and(Value::is_string) {
            put_after(fields, "track", "genre", "".into());
        }
        let after = ["bitRate", "duration", "suffix"]
            .into_iter()
            .find(|key| fields.contains_key(*key))
            .unwrap_or("suffix");
        put_after(fields, after, "path", path.into());
        let after = if fields.contains_key("discNumber") {
            "discNumber"
        } else {
            "path"
        };
        put_after(fields, after, "created", NEVER_ADDED.into());
    }

    /// An album row's `created` for this answer's client: [`NEVER_ADDED`] for an outside album
    /// and a [`ServeShape::FileFacts`] client, now otherwise.
    fn album_created(&self, album: &Album) -> String {
        if !album.is_local && self.id_registry.album_shape() == ServeShape::FileFacts {
            NEVER_ADDED.to_string()
        } else {
            millis(&self.clock.now())
        }
    }

    /// An album as an AlbumID3 row (getArtist, search3, the ID3 lists), for this answer's client.
    pub fn convert_album_to_json(&self, album: &Album) -> Fields {
        self.convert_album_to_json_as(album, AlbumShape::Id3)
    }

    /// An album row in `shape`, for this answer's client.
    pub fn convert_album_to_json_as(&self, album: &Album, shape: AlbumShape) -> Fields {
        let fields = self.album_fields(album, shape);
        row_writer::json_row(shape.kind(), &fields, self.id_registry.album_shape())
    }

    fn album_fields(&self, album: &Album, shape: AlbumShape) -> Fields {
        match shape {
            AlbumShape::Child => self.child_album_fields(album),
            AlbumShape::Id3 => self.album_id3_fields(album, i64::from(album.song_count.unwrap_or(0))),
        }
    }

    /// Converts an Artist domain model to Subsonic JSON format.
    pub fn convert_artist_to_json(&self, artist: &Artist) -> Fields {
        build_artist_fields(artist)
    }

    /// A song as a Subsonic XML `song` element, for an answer made now.
    pub fn convert_song_to_xml(&self, song: &Song, ns: Option<&str>) -> XElement {
        let fields = self.convert_song_fields(song);
        self.song_xml(song, &fields, ns, "song")
    }

    /// An album as an AlbumID3 `album` element, for this answer's client.
    pub fn convert_album_to_xml(&self, album: &Album, ns: Option<&str>) -> XElement {
        self.convert_album_to_xml_as(album, ns, AlbumShape::Id3)
    }

    /// An album as an `album` element in `shape`, for this answer's client.
    pub fn convert_album_to_xml_as(&self, album: &Album, ns: Option<&str>, shape: AlbumShape) -> XElement {
        let fields = self.album_fields(album, shape);
        row_writer::xml_row(ns, "album", shape.kind(), &fields, self.id_registry.album_shape())
    }

    /// A library song Navidrome described, as JSON for this answer's client: marked as the
    /// library's, with the client's shape.
    fn library_json(&self, row: &Value) -> Value {
        match self.convert_subsonic_json_element(row, true) {
            Some(Value::Object(fields)) => Value::Object(row_writer::shaped(
                RowKind::Song,
                &fields,
                self.id_registry.serve_shape(),
            )),
            other => other.unwrap_or(Value::Null),
        }
    }

    /// A library song Navidrome described, as the XML `name` element Navidrome's XML holds:
    /// marked as the library's, with the client's shape.
    fn library_xml_of(&self, row: &Value, name: &str) -> XElement {
        let fields = match self.convert_subsonic_json_element(row, true) {
            Some(Value::Object(fields)) => fields,
            _ => Fields::new(),
        };
        row_writer::library_xml(
            Some(SUBSONIC_NAMESPACE),
            name,
            RowKind::Song,
            &fields,
            self.id_registry.serve_shape(),
        )
    }

    /// Converts an Artist domain model to Subsonic XML format.
    pub fn convert_artist_to_xml(&self, artist: &Artist, ns: Option<&str>) -> XElement {
        let mut element = XElement::in_namespace(ns, "artist");
        attributes(&mut element, &build_artist_fields(artist));
        element
    }

    /// Converts a Subsonic JSON element to a dictionary: every property converted as
    /// [`convert_json_value`] does, then `isExternal` set. None when the element is not an
    /// object.
    pub fn convert_subsonic_json_element(&self, element: &Value, is_local: bool) -> Option<Value> {
        let Value::Object(properties) = element else {
            return None;
        };
        let mut dict = Fields::new();
        for (name, value) in properties {
            dict.insert(name.clone(), convert_json_value(value));
        }
        dict.insert("isExternal".into(), (!is_local).into());
        Some(Value::Object(dict))
    }

    /// Converts a Subsonic XML element: a copy, marked as not external.
    pub fn convert_subsonic_xml_element(&self, element: &XElement, _type: &str) -> XElement {
        let mut copy = element.clone();
        copy.set_attr("isExternal", "false");
        copy
    }

    /// The clock the builder reads for "now".
    pub fn clock(&self) -> &Clock {
        &self.clock
    }
}

/// One row of a playlist answer: an outside song Octo wrote, a row Navidrome wrote as a node, or
/// one held as a value (charts, the family playlist).
enum PlaylistRow {
    Outside(Fields),
    Navidrome(Node),
    Library(Value),
}

impl PlaylistRow {
    /// The row's length in the playlist's total: its `duration` when it is a whole number.
    fn seconds(&self) -> i64 {
        let seconds = match self {
            PlaylistRow::Outside(fields) => fields.get("duration").and_then(Value::as_i64),
            PlaylistRow::Navidrome(node) => node.get("duration").and_then(node_int).map(i64::from),
            PlaylistRow::Library(value) => value.get("duration").and_then(Value::as_i64),
        };
        seconds.unwrap_or(0).max(0)
    }

    fn into_node(self, shape: ServeShape) -> Node {
        match self {
            PlaylistRow::Outside(fields) => to_node(&Value::Object(fields)),
            PlaylistRow::Navidrome(node) if shape.is_full() => node,
            PlaylistRow::Navidrome(node) => match node {
                Node::Object(map) => Node::Object(
                    map.into_iter()
                        .filter(|(key, _)| row_writer::keeps(RowKind::Song, key, shape))
                        .collect(),
                ),
                other => other,
            },
            PlaylistRow::Library(value) => to_node(&shaped_value(value, shape)),
        }
    }

    fn into_value(self, shape: ServeShape) -> Value {
        match self {
            PlaylistRow::Outside(fields) => Value::Object(fields),
            PlaylistRow::Navidrome(node) => shaped_value(node.to_value(), shape),
            PlaylistRow::Library(value) => shaped_value(value, shape),
        }
    }

    fn xml(&self, ns: Option<&str>, shape: ServeShape) -> XElement {
        match self {
            PlaylistRow::Outside(fields) => row_writer::xml_row(ns, "entry", RowKind::Song, fields, shape),
            PlaylistRow::Navidrome(node) => {
                row_writer::library_xml_node(ns, "entry", RowKind::Song, node, shape)
            }
            PlaylistRow::Library(Value::Object(fields)) => {
                row_writer::library_xml(ns, "entry", RowKind::Song, fields, shape)
            }
            PlaylistRow::Library(_) => XElement::in_namespace(ns, "entry"),
        }
    }
}

/// A library row with the client's shape applied.
fn shaped_value(value: Value, shape: ServeShape) -> Value {
    match value {
        Value::Object(fields) if !shape.is_full() => {
            Value::Object(row_writer::shaped(RowKind::Song, &fields, shape))
        }
        other => other,
    }
}

/// A row's `duration` when it is a whole number, else 0.
fn fields_seconds(fields: &Fields) -> i64 {
    fields.get("duration").and_then(Value::as_i64).unwrap_or(0).max(0)
}

/// Sets `key` to `value`: in its place when the row has it, else right after `after`, else at
/// the end.
fn put_after(fields: &mut Fields, after: &str, key: &str, value: Value) {
    if let Some(slot) = fields.get_mut(key) {
        *slot = value;
        return;
    }
    if !fields.contains_key(after) {
        fields.insert(key.to_string(), value);
        return;
    }
    let mut value = Some(value);
    let old = std::mem::take(fields);
    for (name, existing) in old {
        let anchor = name == after;
        fields.insert(name, existing);
        if anchor && let Some(value) = value.take() {
            fields.insert(key.to_string(), value);
        }
    }
}

/// What a client is told of a FLAC: its suffix and type, no bit rate.
fn flac_declaration() -> DeclaredStream {
    DeclaredStream {
        suffix: "flac".into(),
        content_type: "audio/flac".into(),
        bit_rate: None,
    }
}

/// What a client is told of a stream not known yet: YouTube's format 140, AAC in mp4 at 128.
fn stream_declaration() -> DeclaredStream {
    DeclaredStream {
        suffix: "m4a".into(),
        content_type: "audio/mp4".into(),
        bit_rate: Some(128),
    }
}

/// The ids a proof gave the song, while it plays the proven video: the recording as
/// `musicBrainzId` (else ""), the artist's id on the `artists` entry when exactly one is known
/// (never on `albumArtists`), and the recording's ISRCs added to `isrc`, each once.
fn write_proven(fields: &mut Fields, proven: Option<&ProvenIds>) {
    let recording = proven
        .and_then(|proven| proven.recording.clone())
        .unwrap_or_default();
    put_after(fields, "comment", "musicBrainzId", recording.into());
    let artist = proven
        .filter(|proven| proven.artist_ids.len() == 1)
        .map(|proven| proven.artist_ids[0].clone());
    if let Some(Value::Array(artists)) = fields.get_mut("artists") {
        let only = artists.len() == 1;
        for entry in artists.iter_mut() {
            let Value::Object(entry) = entry else { continue };
            match &artist {
                Some(id) if only => {
                    entry.insert("musicBrainzId".into(), id.clone().into());
                }
                _ => {
                    entry.shift_remove("musicBrainzId");
                }
            }
        }
    }
    if let Some(proven) = proven
        && let Some(Value::Array(codes)) = fields.get_mut("isrc")
    {
        for code in &proven.isrcs {
            if !codes.iter().any(|known| {
                known
                    .as_str()
                    .is_some_and(|known| known.eq_ignore_ascii_case(code))
            }) {
                codes.push(code.clone().into());
            }
        }
    }
}

/// The OpenSubsonic fields every outside song row carries, empty when nothing says them, for a
/// row stored before they were sent: added where missing, `genres` from the row's genre.
fn standard_outside_fields(fields: &mut Fields) {
    let empty_list = || Value::Array(Vec::new());
    let defaults: [(&str, Value); 13] = [
        ("channelCount", 0.into()),
        ("samplingRate", 0.into()),
        ("bitDepth", 0.into()),
        ("bpm", 0.into()),
        ("comment", "".into()),
        ("musicBrainzId", "".into()),
        ("contributors", empty_list()),
        ("displayComposer", "".into()),
        ("isrc", empty_list()),
        ("moods", empty_list()),
        ("groupings", empty_list()),
        ("works", empty_list()),
        ("movements", empty_list()),
    ];
    for (key, value) in defaults {
        if !fields.contains_key(key) {
            fields.insert(key.to_string(), value);
        }
    }
    let genre = fields
        .get("genre")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|genre| !genre.is_empty())
        .map(str::to_string);
    let listed = fields
        .get("genres")
        .and_then(Value::as_array)
        .is_some_and(|genres| !genres.is_empty());
    if !listed {
        let genres = genre.map_or_else(Vec::new, |name| vec![json!({ "name": name })]);
        fields.insert("genres".into(), Value::Array(genres));
    }
}

fn build_artist_fields(artist: &Artist) -> Fields {
    let mut fields = Fields::new();
    fields.insert("id".into(), artist.id.clone().into());
    fields.insert("name".into(), artist.name.clone().into());
    fields.insert("albumCount".into(), artist.album_count.unwrap_or(0).into());
    fields.insert("coverArt".into(), artist.id.clone().into());
    fields.insert("isExternal".into(), (!artist.is_local).into());
    fields
}

/// A song's length for a list's total: an unknown length counts as nothing.
fn known_seconds(duration: Option<i32>) -> i32 {
    duration.unwrap_or(0).max(0)
}

/// A discovery origin's label and the genre it doubles as (the source as a genre badge), one
/// row per origin. The table is the badge mapping's single source of truth, so the genre a
/// label carries and the set of labels that carry one cannot drift apart — and the producer of
/// the labels (octo's `RowOrigin::label()`) binds its own set to [`source_genre_labels`] by an
/// invariant test, so a renamed label cannot leave this table behind with every suite green.
const DISCOVERY_GENRES: [(&str, &str); 4] = [
    ("YouTube Music (song)", "YouTube Music"),
    ("YouTube Music (video)", "YouTube Video"),
    ("SoundCloud", "SoundCloud"),
    ("Bandcamp", "Bandcamp"),
];

/// The genre an outside row's `octoSuggestedBy` label doubles as. A discovery row comes from one
/// of YouTube Music's two catalogs — its songs or its videos — and a badge a client shows
/// without knowing `octoSuggestedBy` is a genre, the one field every Subsonic client renders
/// (Feishin's Genre column among them). Only the labels in [`DISCOVERY_GENRES`] map; a radio
/// answer's `suggested_by` ("Last.fm", "YouTube Music" with no paren, "Your library"...) is the
/// radio's own source, not a discovery origin, and does not become a genre.
pub fn source_genre_for(suggested_by: &str) -> Option<&'static str> {
    DISCOVERY_GENRES
        .iter()
        .find_map(|(label, genre)| (*label == suggested_by).then_some(*genre))
}

/// The discovery labels that carry a genre badge, straight from [`source_genre_for`]'s table:
/// this is the side the label producer's invariant test binds to, so a label the producer no
/// longer mints — or one it newly does — is a red test, not a silently lost badge.
pub fn source_genre_labels() -> impl Iterator<Item = &'static str> {
    DISCOVERY_GENRES.iter().map(|(label, _)| *label)
}

/// The `genre` string and `genres` list of a row whose source shows as a genre badge: the row's
/// own genres (from enrichment or a playlist snapshot) keep their place and order, and the
/// source is appended after them — left out when the row already carries it, so the badge is
/// never there twice. `existing` is the row's own genre as stored (blank = none).
pub fn genres_with_source(existing: Option<&str>, source: &str) -> (String, Vec<Value>) {
    let owned = existing.map(str::trim).unwrap_or_default();
    if owned.is_empty() {
        return (source.to_string(), vec![json!({ "name": source })]);
    }
    if owned == source {
        return (owned.to_string(), vec![json!({ "name": owned })]);
    }
    let genres = vec![json!({ "name": owned }), json!({ "name": source })];
    (format!("{owned}; {source}"), genres)
}

/// The `subsonic-response` root in the Subsonic namespace, with its status and version.
fn envelope(status: &str) -> XElement {
    XElement::ns(SUBSONIC_NAMESPACE, "subsonic-response")
        .attr("status", status)
        .attr("version", SUBSONIC_VERSION)
}

/// An element in the Subsonic namespace.
fn subsonic_element(name: impl Into<String>) -> XElement {
    XElement::ns(SUBSONIC_NAMESPACE, name)
}

/// `yyyy-MM-ddTHH:mm:ss.fffZ`: milliseconds cut, not rounded.
pub(crate) fn millis(value: &DateTime<Utc>) -> String {
    value.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

/// `yyyy-MM-ddTHH:mm:ss`.
fn seconds(value: &DateTime<Utc>) -> String {
    value.format("%Y-%m-%dT%H:%M:%S").to_string()
}

fn year_of(value: &DateTime<Utc>) -> i32 {
    value.year()
}

/// `"🎵 {Provider with a capital}{ curator}"`, the artist a playlist shown as an album gets.
/// (Every provider is a fixed non-empty name.)
pub(crate) fn curator_artist_name(playlist: &ExternalPlaylist) -> String {
    let mut chars = playlist.provider.chars();
    let mut name = String::from("\u{1F3B5} ");
    if let Some(first) = chars.next() {
        name.push(to_upper_char(first));
        name.push_str(chars.as_str());
    }
    if let Some(curator) = playlist.curator_name.as_deref().filter(|c| !c.is_empty()) {
        name.push(' ');
        name.push_str(curator);
    }
    name
}

/// `curator-{provider}-{curator, lowercase, dashes for spaces}`, or `-unknown` without one.
pub(crate) fn curator_artist_id(playlist: &ExternalPlaylist) -> String {
    let curator = playlist
        .curator_name
        .as_deref()
        .map(|c| to_lower_invariant(c).replace(' ', "-"))
        .unwrap_or_else(|| "unknown".to_string());
    format!("curator-{}-{}", playlist.provider, curator)
}

/// JSON-shaped data as a Subsonic XML element, by OpenSubsonic's rules: a plain value is
/// an attribute, one object is a child element (replayGain), a list of objects is one child
/// element per object named for the list (song, genres, artists), and a list of plain
/// values is one text element per value (isrc). Missing values are left out.
pub fn json_shape_to_xml(ns: Option<&str>, name: &str, value: &Value) -> XElement {
    let mut element = XElement::in_namespace(ns, name);
    let Value::Object(fields) = value else {
        if !value.is_null() {
            element = element.text(scalar(value));
        }
        return element;
    };

    for (key, field) in fields {
        match field {
            Value::Null => {}
            Value::String(text) => element.set_attr(key.as_str(), text.as_str()),
            Value::Object(_) => element.push(json_shape_to_xml(ns, key, field)),
            Value::Array(list) => {
                for item in list {
                    if !item.is_null() {
                        element.push(json_shape_to_xml(ns, key, item));
                    }
                }
            }
            _ => element.set_attr(key.as_str(), scalar(field)),
        }
    }
    element
}

/// Renders the shared field set as XML attributes.
///
/// The two serializers used to be written out by hand, separately, and drifted badly:
/// XML emitted nine attributes for a song where JSON emitted twenty-seven, so an
/// XML-only client received external tracks with no `suffix`, `contentType`
/// or `bitRate` at all: the fields a client picks its decoder from, and the ones
/// this file already warns must describe the bytes that will actually arrive. Deriving
/// one from the other is what stops that happening again.
pub(crate) fn attributes(element: &mut XElement, fields: &Fields) {
    for (name, value) in fields {
        match value {
            Value::Null => {}
            // Subsonic carries collections as child elements, not attributes. The lists of
            // plain text among them are written by text_lists; the rest are emitted empty.
            Value::Array(_) | Value::Object(_) => {}
            _ => element.set_attr(name.as_str(), scalar(value)),
        }
    }
}

/// A list of plain text, such as OpenSubsonic's `isrc`, as one child element per value:
/// `<isrc>USRC17607839</isrc>`, the shape the upstream server writes. A list holding anything
/// but strings is skipped; every such list the builder makes holds objects.
pub(crate) fn text_lists(element: &mut XElement, fields: &Fields, ns: Option<&str>) {
    for (name, value) in fields {
        let Value::Array(items) = value else { continue };
        if !items.iter().all(Value::is_string) {
            continue;
        }
        for item in items {
            if let Value::String(text) = item {
                element.push(XElement::in_namespace(ns, name.as_str()).text(text.as_str()));
            }
        }
    }
}

/// Invariant rendering. A comma decimal separator under a European locale would produce
/// numbers no Subsonic client can parse.
pub(crate) fn scalar(value: &Value) -> String {
    match value {
        Value::Bool(b) => b.to_xml_value(),
        Value::Number(n) => number_text(n),
        Value::String(s) => s.clone(),
        // A list or an object has no scalar text; it is written as a fixed type name.
        Value::Array(_) => "System.Collections.Generic.List`1[System.Object]".to_string(),
        Value::Object(_) => {
            "System.Collections.Generic.Dictionary`2[System.String,System.Object]".to_string()
        }
        Value::Null => String::new(),
    }
}

/// A number as text: integers as they are, doubles in the round-trip format.
pub(crate) fn number_text(n: &Number) -> String {
    if let Some(i) = n.as_i64() {
        i.to_string()
    } else if let Some(u) = n.as_u64() {
        u.to_string()
    } else {
        format_double(n.as_f64().unwrap_or(0.0))
    }
}

/// A converted JSON value as text: what the merge compares artist and title keys by.
/// Booleans are `True`/`False`.
pub(crate) fn text_of(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::Null => None,
        Value::Bool(true) => Some("True".to_string()),
        Value::Bool(false) => Some("False".to_string()),
        other => Some(scalar(other)),
    }
}

/// A JSON value as the merge keeps it. Numbers become an `i32` when they are an integer that fits
/// one, and an `f64` otherwise, which is how they are written back (`3000000000` and `1.0` come
/// back as `3000000000` and `1`, and `1e20` as `1E+20`).
pub fn convert_json_value(value: &Value) -> Value {
    match value {
        Value::Number(n) => match n.as_i64() {
            Some(i) if i32::try_from(i).is_ok() => Value::from(i),
            _ => n
                .as_f64()
                .and_then(Number::from_f64)
                .map(Value::Number)
                .unwrap_or(Value::Null),
        },
        Value::Array(items) => Value::Array(items.iter().map(convert_json_value).collect()),
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(k, v)| (k.clone(), convert_json_value(v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// A builder-made value as a [`Node`], numbers written as [`number_text`] writes them.
pub(crate) fn to_node(value: &Value) -> Node {
    match value {
        Value::Null => Node::Null,
        Value::Bool(b) => Node::Bool(*b),
        Value::Number(n) => Node::Number(number_text(n)),
        Value::String(s) => Node::String(s.clone()),
        Value::Array(items) => Node::Array(items.iter().map(to_node).collect()),
        Value::Object(fields) => Node::Object(fields.iter().map(|(k, v)| (k.clone(), to_node(v))).collect()),
    }
}

/// A JSON node as an `i32`: an integer literal that fits, or nothing.
fn node_int(node: &Node) -> Option<i32> {
    match node {
        Node::Number(text) => text.parse::<i32>().ok(),
        _ => None,
    }
}

/// The JSON branch of the extensions merge. None for a body it cannot read or does not
/// recognize, which hands the body back untouched.
fn merge_extensions_json(upstream: &[u8], own: &[(&str, &[i32])]) -> Option<String> {
    let text = std::str::from_utf8(upstream).ok()?;
    let mut root = Node::parse(text).ok()?;
    let root_map = root.as_object_mut()?;
    let envelope = root_map.get_mut("subsonic-response")?.as_object_mut()?;
    let status = match envelope.get("status") {
        None | Some(Node::Null) => None,
        Some(Node::String(s)) => Some(s.clone()),
        Some(_) => return None,
    };
    if status.as_deref() == Some("ok") {
        if !matches!(envelope.get("openSubsonicExtensions"), Some(Node::Array(_))) {
            envelope.insert("openSubsonicExtensions".into(), Node::Array(Vec::new()));
        }
        let Some(Node::Array(list)) = envelope.get_mut("openSubsonicExtensions") else {
            return None;
        };
        for (name, versions) in own {
            let mut existing_index = None;
            for (index, item) in list.iter().enumerate() {
                let item_name = match item {
                    Node::Null => None,
                    Node::Object(fields) => match fields.get("name") {
                        None | Some(Node::Null) => None,
                        Some(Node::String(s)) => Some(s.as_str()),
                        Some(_) => return None,
                    },
                    _ => return None,
                };
                if item_name == Some(*name) {
                    existing_index = Some(index);
                    break;
                }
            }
            let existing = existing_index.and_then(|index| match &list[index] {
                Node::Object(_) => Some(index),
                _ => None,
            });
            let mut have: Vec<i32> = Vec::new();
            if let Some(index) = existing
                && let Some(Node::Array(listed)) = list[index].get("versions")
            {
                for version in listed {
                    let number = match version {
                        Node::Null => 0,
                        other => node_int(other)?,
                    };
                    if !have.contains(&number) {
                        have.push(number);
                    }
                }
            }
            let mut all: Vec<i32> = have
                .iter()
                .chain(versions.iter())
                .copied()
                .filter(|v| *v > 0)
                .collect();
            all.sort_unstable();
            all.dedup();
            let as_nodes = || Node::Array(all.iter().map(|v| Node::Number(v.to_string())).collect());
            match existing {
                None => {
                    let mut entry = indexmap::IndexMap::new();
                    entry.insert("name".to_string(), Node::String((*name).to_string()));
                    entry.insert("versions".to_string(), as_nodes());
                    list.push(Node::Object(entry));
                }
                Some(index) if all.len() != have.len() => {
                    if let Node::Object(fields) = &mut list[index] {
                        fields.insert("versions".to_string(), as_nodes());
                    }
                }
                Some(_) => {}
            }
        }
    }
    Some(root.to_json_string(false))
}

/// The XML branch of the extensions merge. None when the body is not XML.
fn merge_extensions_xml(upstream: &[u8], own: &[(&str, &[i32])]) -> Option<String> {
    let text = String::from_utf8_lossy(upstream);
    let mut response = XElement::parse(&text).ok()?;
    if response.attribute("status") == Some("ok") {
        let ns = response.namespace.clone();
        for (name, versions) in own {
            let existing = response.content.iter().position(|node| {
                matches!(node, crate::xml::XNode::Element(e)
                    if e.is(ns.as_deref(), "openSubsonicExtensions") && e.attribute("name") == Some(*name))
            });
            let Some(index) = existing else {
                response.push(
                    XElement::in_namespace(ns.as_deref(), "openSubsonicExtensions")
                        .attr("name", *name)
                        .children(
                            versions.iter().map(|v| {
                                XElement::in_namespace(ns.as_deref(), "versions").text(v.to_string())
                            }),
                        ),
                );
                continue;
            };
            let crate::xml::XNode::Element(existing) = &mut response.content[index] else {
                continue;
            };
            let have: HashSet<i32> = existing
                .elements_named(ns.as_deref(), "versions")
                .map(|version| dotnet_int_parse(&version.value()).unwrap_or(0))
                .collect();
            for version in versions.iter().filter(|v| !have.contains(v)) {
                existing.push(XElement::in_namespace(ns.as_deref(), "versions").text(version.to_string()));
            }
        }
    }
    Some(response.to_xml_string())
}

/// A 32-bit integer: optional surrounding whitespace and a leading sign, then digits.
fn dotnet_int_parse(text: &str) -> Option<i32> {
    let trimmed = text.trim();
    let digits = trimmed.strip_prefix('+').unwrap_or(trimmed);
    if digits.starts_with('+') {
        return None;
    }
    digits.parse::<i32>().ok()
}
