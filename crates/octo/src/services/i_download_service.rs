//! The music download service's interface and `DirectStreamInfo`. The service itself is
//! `BaseDownloadService` and `SoulseekDownloadService`.
//!
//! Where a download cannot be done the methods answer `Err`, and a caller that branches on the
//! kind downcasts (`ReplacementRejectedException`).

use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use futures::Stream;
use octo_core::models::domain::Album;
use octo_core::models::download::DownloadInfo;
use octo_core::settings::DownloadSource;
use tokio_util::sync::CancellationToken;

use crate::services::common::{AcquisitionPlace, LosslessMember};
use crate::services::gate::Target;
use crate::services::library::ReplacementHandoff;
use crate::services::lidarr::HeldPlacement;

/// An audio body being read, chunk by chunk. Dropping it closes the upstream response it reads
/// from.
pub type AudioStream = Pin<Box<dyn Stream<Item = std::io::Result<Bytes>> + Send>>;

/// What became of a file a Lidarr follow held, once nothing holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeldEnd {
    /// Placed where the layout files it, at this path.
    Placed(String),
    /// Lidarr's file for its song passed the gate of someone it was kept for, and it gave way to
    /// that file instead of landing beside it.
    GaveWay,
    /// Neither, for now: it stays where it plays from and is tried again later.
    Later,
    /// The placement gate for `target` is closed: the caller puts the file back on its saved
    /// list without probing disk, awaits `target` free, and tries again.
    GateClosed { target: Target },
}

/// Interface for the music download service (Deezspot or other)
#[async_trait]
pub trait IDownloadService: Send + Sync {
    /// Downloads a song from an external provider: the provider (deezer, spotify), the ID on
    /// the external provider and a cancellation token. The path to the downloaded file.
    async fn download_song(
        &self,
        external_provider: &str,
        external_id: &str,
        cancellation_token: &CancellationToken,
    ) -> anyhow::Result<String>;

    /// Downloads a song and streams the result progressively: a stream of the audio file.
    async fn download_and_stream(
        &self,
        external_provider: &str,
        external_id: &str,
        cancellation_token: &CancellationToken,
    ) -> anyhow::Result<AudioStream>;

    /// Downloads remaining tracks from an album in background (excluding the specified track,
    /// already downloaded).
    fn download_remaining_album_tracks_in_background(
        &self,
        external_provider: &str,
        album_external_id: &str,
        exclude_track_external_id: &str,
    );

    /// Run one queued acquisition to completion. Called only by the acquisition worker,
    /// which supplies a token unrelated to any HTTP request: that separation is the whole
    /// point, since a client giving up must never cancel a transfer slskd will finish.
    ///
    /// `requested_by`: the users who asked for this track, for the history entry and the
    /// notification, which name them only while Show who asked is on. Empty when Octo started the
    /// acquisition itself. `upgrade_search`: search Soulseek the slow, wide way (Better quality,
    /// weekly upgrade). `replacement`: a library action's replacement, revealed in the
    /// original's place.
    #[allow(clippy::too_many_arguments)] // one argument per input an acquisition takes
    async fn execute_acquisition(
        &self,
        external_provider: &str,
        external_id: &str,
        trigger_album_download: bool,
        force_permanent: bool,
        source_override: Option<DownloadSource>,
        cancellation_token: &CancellationToken,
        requested_by: Option<Vec<String>>,
        upgrade_search: bool,
        replacement: Option<Arc<ReplacementHandoff>>,
    ) -> anyhow::Result<String>;

    /// [`IDownloadService::execute_acquisition`] with where the file goes and what it must be
    /// (`place`): the family pool for members, and a real FLAC copy only. The default ignores
    /// `place`, as a service without the family pool does.
    #[allow(clippy::too_many_arguments)] // execute_acquisition's arguments and the place
    async fn execute_acquisition_to(
        &self,
        external_provider: &str,
        external_id: &str,
        trigger_album_download: bool,
        force_permanent: bool,
        source_override: Option<DownloadSource>,
        cancellation_token: &CancellationToken,
        requested_by: Option<Vec<String>>,
        upgrade_search: bool,
        replacement: Option<Arc<ReplacementHandoff>>,
        place: AcquisitionPlace,
    ) -> anyhow::Result<String> {
        let _ = place;
        self.execute_acquisition(
            external_provider,
            external_id,
            trigger_album_download,
            force_permanent,
            source_override,
            cancellation_token,
            requested_by,
            upgrade_search,
            replacement,
        )
        .await
    }

    /// Runs one direct source for every missing track in an album.
    async fn download_album_with_source(
        &self,
        external_provider: &str,
        album_external_id: &str,
        source: DownloadSource,
        suppress_summary: bool,
        cancellation_token: &CancellationToken,
        requested_by: Option<Vec<String>>,
    ) -> anyhow::Result<bool>;

    /// [`Self::download_album_with_source`], asking only `lossless_member` of the lossless
    /// sources; None asks Soulseek and Mornye in the order Mornye's placement gives. The download
    /// service overrides it; this body serves the stand-ins that walk no albums of their own.
    #[allow(clippy::too_many_arguments)] // the album walk's arguments and the lossless member
    async fn download_album_with_member(
        &self,
        external_provider: &str,
        album_external_id: &str,
        source: DownloadSource,
        suppress_summary: bool,
        cancellation_token: &CancellationToken,
        requested_by: Option<Vec<String>>,
        _lossless_member: Option<LosslessMember>,
    ) -> anyhow::Result<bool> {
        self.download_album_with_source(
            external_provider,
            album_external_id,
            source,
            suppress_summary,
            cancellation_token,
            requested_by,
        )
        .await
    }

    /// Holds an album's own listing while its tracks are fetched one by one outside a walk (a
    /// member's album, song by song into their library): each listed track is filed at its
    /// place on that album, and its tracks settle one set of album-level tags. Answers the hold's
    /// number, which ends it with [`IDownloadService::finish_album_listing`] or
    /// [`IDownloadService::let_go_album_listing`]. The default holds nothing.
    fn hold_album_listing(&self, external_provider: &str, album: &Album) -> Option<u64> {
        let _ = (external_provider, album);
        None
    }

    /// Ends the hold `hold` of [`IDownloadService::hold_album_listing`]: every track fetched
    /// under it gets the album-level tags its tracks settled on.
    async fn finish_album_listing(&self, external_provider: &str, album: &Album, hold: u64) {
        let _ = (external_provider, album, hold);
    }

    /// Ends the hold `hold` of [`IDownloadService::hold_album_listing`] with nothing settled: the
    /// run that held it ended some other way.
    fn let_go_album_listing(&self, hold: u64) {
        let _ = hold;
    }

    /// Fetches a song ahead of its play: a real FLAC copy only, from the lossless sources
    /// (Soulseek and SpotiFLAC as its settings place it), never YouTube or Lidarr. Checked and
    /// tagged like any download, then kept in `folder` as `<provider>_<id>.<ext>` beside its
    /// facts, outside the library: nothing is registered, logged as fetched or scanned. A song
    /// the listener already has answers [`Ahead::AlreadyYours`]. The default fetches nothing.
    async fn download_ahead(
        &self,
        external_provider: &str,
        external_id: &str,
        folder: &Path,
        cancellation_token: &CancellationToken,
    ) -> anyhow::Result<Ahead> {
        let _ = (external_provider, external_id, folder, cancellation_token);
        anyhow::bail!("This download service does not fetch songs ahead")
    }

    /// Checks if a song is currently being downloaded
    fn get_download_status(&self, song_id: &str) -> Option<DownloadInfo>;

    /// A transfer is running or finishing. The library Review sweep waits for none to be.
    fn has_active_downloads(&self) -> bool {
        false
    }

    /// The service has the library it joins a single to when no album folder holds its album.
    /// The app's wiring test reads it.
    fn has_library_sources(&self) -> bool {
        false
    }

    /// The one hold path every held file waits in, when the download path is known.
    fn held_root(&self) -> Option<std::path::PathBuf> {
        None
    }

    /// Places a file a Lidarr follow held back from the library, now that no follow that may
    /// still import holds it: moved where the layout files it, with what was written beside it and
    /// the library's record moved along. A kept copy whose song's Lidarr file passed the gate of
    /// someone it was kept for (`held.proven_for`) never lands beside that file: in the shared
    /// library it gives way to it, and in the family pool it lands only in the libraries of the
    /// members it is still for. The default leaves it where it plays from.
    async fn place_held(&self, _held: &HeldPlacement) -> HeldEnd {
        HeldEnd::Later
    }

    /// Drops a kept copy a Lidarr follow held back, its file and the library's record of it, once
    /// Lidarr's file for its song passed the gate of `users`: in the shared library when it was
    /// kept for any of them (the library holds one file of a song), in the family pool only when
    /// it was kept for no one else. False, and nothing changes, otherwise. The default keeps it.
    async fn drop_held(&self, _held: &HeldPlacement, _users: &[String]) -> bool {
        false
    }

    /// Gets the local path for a song if it has been downloaded already: the provider
    /// (deezer, qobuz, etc.) and the ID on the external provider. The local file path if it
    /// exists, `None` otherwise.
    async fn get_local_path_if_exists(&self, external_provider: &str, external_id: &str) -> Option<String>;

    /// Checks if the service is properly configured and functional
    async fn is_available(&self) -> bool;

    /// Gets a direct stream from the provider CDN (true streaming, no disk).
    /// Returns the stream and content type for proxying to client.
    /// `range_header` if present is the verbatim HTTP Range
    /// header from the incoming client request: it gets forwarded upstream so
    /// the response can be a 206 with Content-Range. iOS Subsonic clients
    /// require Range support for non-FLAC audio or they refuse to play.
    /// `play` is the player's request the stream answers, which decides whether it starts a play
    /// and which video a running play keeps; None for Octo's own reads, which start no play.
    async fn get_direct_stream(
        &self,
        external_provider: &str,
        external_id: &str,
        range_header: Option<&str>,
        play: Option<&StreamPlay>,
        cancellation_token: &CancellationToken,
    ) -> anyhow::Result<Option<DirectStreamInfo>>;

    /// [`Self::get_direct_stream`] that tells a web source YouTube rate-limits
    /// ([`DirectStream::RateLimited`], with its wait) from nothing playable. The default knows no
    /// rate limit.
    async fn open_direct_stream(
        &self,
        external_provider: &str,
        external_id: &str,
        range_header: Option<&str>,
        play: Option<&StreamPlay>,
        cancellation_token: &CancellationToken,
    ) -> anyhow::Result<DirectStream> {
        Ok(self
            .get_direct_stream(
                external_provider,
                external_id,
                range_header,
                play,
                cancellation_token,
            )
            .await?
            .into())
    }
}

/// One player request for an outside song's stream, as far as its play is concerned.
#[derive(Debug, Clone, Default)]
pub struct StreamPlay {
    /// The device the request comes from: the signed-in person's device as Octo tells devices
    /// apart, else the address and the app; with `\noffline` for an offline copy.
    pub key: String,
    /// The play token Octo's apps send (`octoPlay`), the same on every request of one play.
    pub token: Option<String>,
    /// The client address, behind trusted proxies.
    pub address: Option<String>,
    /// The HTTP method.
    pub method: String,
    /// `X-Octo-Purpose`, lower case: `scout` for a read that analyzes the song, `offline` for an
    /// offline copy.
    pub purpose: Option<String>,
    /// The request came from an Octo app (it sent `X-Octo-Device-Id`).
    pub octo_device: bool,
    pub user_agent: String,
}

impl StreamPlay {
    /// Whether the request only looks at the song (a HEAD, or a scout read): it starts no play.
    pub fn peeks(&self) -> bool {
        self.method.eq_ignore_ascii_case("HEAD") || self.purpose.as_deref() == Some("scout")
    }
}

/// What [`IDownloadService::download_ahead`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ahead {
    /// The song is ready in the folder, here.
    Kept { path: PathBuf },
    /// The library (or the family) already has the song, here; nothing was kept.
    AlreadyYours { path: PathBuf },
}

/// Information about a direct stream from a provider CDN.
pub struct DirectStreamInfo {
    pub audio_stream: AudioStream,
    pub content_type: String,
    pub content_length: Option<u64>,
    pub quality: Option<String>,
    /// 200 for full body, 206 for partial content.
    pub status_code: u16,
    /// Verbatim Content-Range header to forward to the client (only set when StatusCode == 206).
    pub content_range: Option<String>,
    /// The video that played, when the stream is a video's.
    pub video_id: Option<String>,
    /// That video's audio format, when the routing is pinned to that same video and knows it.
    pub itag: Option<u32>,
    /// The video's own stream length as the shim's answer named it (`X-Octo-Seconds` with
    /// `X-Octo-Seconds-From: stream`), for the play's binding and heard record; None for a listed
    /// one.
    pub seconds: Option<i32>,
}

/// What a direct stream request came to.
pub enum DirectStream {
    /// The stream, open.
    Opened(DirectStreamInfo),
    /// No source had the song, or none could be opened.
    Unplayable,
    /// YouTube rate-limits the server: no song from the web opens for `retry_after` seconds.
    RateLimited { retry_after: u64 },
    /// YouTube blocks the server (its rate limits went on through two whole fifteen-minute
    /// waits): a song from the web is skipped until a try gets through.
    Blocked,
}

impl DirectStream {
    /// The open stream; None for any other answer.
    pub fn opened(self) -> Option<DirectStreamInfo> {
        match self {
            DirectStream::Opened(info) => Some(info),
            DirectStream::Unplayable | DirectStream::RateLimited { .. } | DirectStream::Blocked => None,
        }
    }
}

impl From<Option<DirectStreamInfo>> for DirectStream {
    fn from(opened: Option<DirectStreamInfo>) -> Self {
        opened.map_or(DirectStream::Unplayable, DirectStream::Opened)
    }
}
