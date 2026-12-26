//! The admin API (`/api/admin`): the API behind the settings dashboard at `/admin/`.
//!
//! Settings are persisted to settings.json, the highest-priority configuration source; once
//! written, the store's file watcher refreshes the live settings. Some settings (URLs, things
//! captured into services at startup) need a process restart to take effect; the dashboard
//! marks those, and `POST /api/admin/restart` exits so docker compose's restart policy brings
//! the container back with the new values.
//!
//! Every route here sits behind the admin request guard (`crate::middleware::admin_guard`), a
//! write needs the `X-Octo-Admin` header, and behind the sign-in gate
//! (`crate::middleware::admin_sign_in_gate`), which answers 401 to anyone not signed in apart
//! from its few open endpoints. The endpoints that read files also need a Navidrome admin's own
//! sign-in, never the recovery code ([`plumbing::BrowseUser`]).

pub mod accounts;
pub mod acoustid;
pub mod activity;
pub mod ambient;
pub mod animated_art;
pub mod backup;
pub mod browse;
pub mod charts;
pub mod connection_checks;
pub mod cover_upgrade;
pub mod downloads;
pub mod explicit_backfill;
pub mod genre;
pub mod health;
pub mod health_versions;
pub mod imports;
pub mod json_body;
pub mod lastfm;
pub mod layout;
pub mod libraries;
pub mod library_actions;
pub mod listening;
pub mod logs;
pub mod lyrics_admin;
pub mod migration;
pub mod oidc;
pub mod own_library;
pub mod plumbing;
pub mod prefetch;
pub mod radio_admin;
pub mod raw_config;
pub mod request_binding;
pub mod run_caller;
pub mod secrets;
pub mod settings;
pub mod settings_file;
pub mod smart_playlists;
pub mod song_versions;
pub mod soulseek_sharing;
pub mod spotiflac;
pub mod system;
pub mod tidy;
pub mod trash;
pub mod update;
pub mod upgrades;

use axum::routing::{delete, get, post};

use crate::http::routes::RouteSet;

/// The settings, sign-in, Last.fm, status and process routes. `GET /admin` stays in
/// [`crate::http::admin_root`].
pub fn admin_controller_routes() -> RouteSet {
    RouteSet::new()
        // Last.fm, ListenBrainz and radio.
        .route("/api/admin/lastfm/radio", get(lastfm::get_last_fm_radio))
        .route(
            "/api/admin/listenbrainz/validate",
            get(lastfm::validate_listen_brainz_get).post(lastfm::validate_listen_brainz_post),
        )
        .route(
            "/api/admin/listenbrainz/status",
            get(lastfm::get_listen_brainz_status),
        )
        .route("/api/admin/lastfm/scrobble", get(lastfm::get_last_fm_scrobbling))
        // Listening.
        .route("/api/admin/listening", get(listening::get_listening))
        .route("/api/admin/listening/clear", post(listening::clear_listening))
        .route("/api/admin/lastfm/check", post(lastfm::check_last_fm_credentials))
        .route(
            "/api/admin/lastfm/scrobble/cancel",
            post(lastfm::cancel_last_fm_connect),
        )
        .route(
            "/api/admin/lastfm/scrobble/connect",
            post(lastfm::connect_last_fm),
        )
        .route("/api/admin/lastfm/scrobble/finish", post(lastfm::finish_last_fm))
        .route(
            "/api/admin/lastfm/scrobble/disconnect",
            post(lastfm::disconnect_last_fm),
        )
        .route(
            "/api/admin/lastfm/radio/refresh",
            post(lastfm::refresh_last_fm_radio),
        )
        .route(
            "/api/admin/lastfm/radio/history",
            delete(lastfm::reset_last_fm_radio),
        )
        // Discovery, the library chain, the browse sign-in and the files.
        // The AcoustID account.
        .route(
            "/api/admin/acoustid/link",
            get(acoustid::get_link).post(acoustid::connect),
        )
        .route("/api/admin/acoustid/link/cancel", post(acoustid::cancel))
        .route("/api/admin/acoustid/link/disconnect", post(acoustid::disconnect))
        .route("/api/admin/acoustid/link/clear", post(acoustid::clear))
        .route("/api/admin/discover-servers", get(system::discover_servers))
        .route("/api/admin/library-status", get(system::library_status))
        .route("/api/admin/library-scan", get(system::library_scan))
        .route("/api/admin/browse/auth", post(browse::browse_auth))
        .route("/api/admin/auth/recovery", post(browse::recovery_sign_in))
        .route("/api/admin/auth/oidc/status", get(oidc::oidc_status))
        .route("/api/admin/auth/oidc/login", get(oidc::oidc_login))
        .route("/api/admin/auth/oidc/callback", get(oidc::oidc_callback))
        .route("/api/admin/auth/oidc/test", post(oidc::oidc_test_discovery))
        .route("/api/admin/browse", get(browse::browse))
        .route(
            "/api/admin/test-notification",
            post(connection_checks::test_notification),
        )
        .route("/api/admin/browse/session", get(browse::browse_session))
        .route("/api/admin/browse/signout", post(browse::browse_sign_out))
        .route("/api/admin/downloads", get(system::downloads))
        .route("/api/admin/downloads/cover", get(system::download_cover))
        .route("/api/admin/tags/preview", post(browse::preview_tags))
        .route("/api/admin/acquisitions", get(system::acquisitions))
        // Settings and configuration.
        .route(
            "/api/admin/settings",
            get(settings::get_settings).post(settings::save_settings),
        )
        .route(
            "/api/admin/raw-config",
            get(raw_config::get_raw_config).put(raw_config::put_raw_config),
        )
        .route(
            "/api/admin/settings-file",
            get(settings_file::get_settings_file).put(settings_file::put_settings_file),
        )
        .route(
            "/api/admin/settings-file/unpin",
            post(settings_file::unpin_settings_file),
        )
        .route("/api/admin/config-sources", get(raw_config::get_config_sources))
        // Status and process control.
        .route("/api/admin/status", get(system::get_status))
        .route("/api/admin/logs", get(logs::get_logs))
        .route("/api/admin/logs/for-issue", get(logs::get_for_issue))
        .route("/api/admin/charts", get(charts::get_charts))
        .route(
            "/api/admin/charts/listeners",
            get(charts::get_listeners).put(charts::put_listeners),
        )
        .route("/api/admin/lidarr/options", get(system::get_lidarr_options))
        .route("/api/admin/lidarr/test", post(system::test_lidarr_connection))
        .route(
            "/api/admin/navidrome/test",
            post(connection_checks::test_navidrome),
        )
        .route("/api/admin/soulseek/test", post(connection_checks::test_soulseek))
        .route("/api/admin/spotiflac/test", post(spotiflac::test_spotiflac))
        .route("/api/admin/spotiflac/status", get(spotiflac::spotiflac_status))
        .route("/api/admin/spotiflac/assist", get(spotiflac::assist_state))
        .route("/api/admin/spotiflac/assist/start", post(spotiflac::assist_start))
        .route("/api/admin/spotiflac/assist/stop", post(spotiflac::assist_stop))
        .route("/api/admin/spotiflac/assist/frame", get(spotiflac::assist_frame))
        .route("/api/admin/spotiflac/assist/input", post(spotiflac::assist_input))
        .route("/api/admin/restart", post(system::restart))
        .route(
            "/api/admin/soulseek/rejected-peers/clear",
            post(system::clear_rejected_peers),
        )
        .route(
            "/api/admin/clear-metadata-cache",
            post(system::clear_metadata_cache),
        )
        .merge(backup::routes())
        .merge(accounts::routes())
        .merge(smart_playlists::routes())
        .merge(migration::routes())
}

/// Every admin route.
pub fn routes() -> RouteSet {
    admin_controller_routes()
        .merge(library_and_job_routes())
        .merge(imports::routes())
        .merge(activity_routes())
        .merge(layout::routes())
}

/// The library and job routes: the library actions, questions and checks, Recently removed,
/// Library health, the Better quality page, genre normalization, the cover upgrade, the
/// explicit marking, the lyrics tools, the update card, the download log and Find songs, Try
/// another version, the Sharing card, and Sounds alike and radio outcomes.
pub fn library_and_job_routes() -> RouteSet {
    RouteSet::new()
        .merge(library_actions::routes())
        .merge(trash::routes())
        .merge(health::routes())
        .merge(animated_art::routes())
        .merge(upgrades::routes())
        .merge(genre::routes())
        .merge(tidy::routes())
        .merge(cover_upgrade::routes())
        .merge(explicit_backfill::routes())
        .merge(lyrics_admin::routes())
        .merge(update::routes())
        .merge(downloads::routes())
        .merge(song_versions::routes())
        .merge(soulseek_sharing::routes())
        .merge(radio_admin::routes())
        .merge(prefetch::routes())
        .merge(own_library::routes())
        .merge(libraries::routes())
}

/// The activity view behind the progress toasts, and the Afterglow light.
pub fn activity_routes() -> RouteSet {
    RouteSet::new().merge(activity::routes()).merge(ambient::routes())
}

#[cfg(test)]
#[path = "endpoint_tests.rs"]
mod endpoint_tests;

#[cfg(test)]
#[path = "test_app.rs"]
pub(crate) mod test_app;

#[cfg(test)]
#[path = "admin_contract_tests.rs"]
mod admin_contract_tests;

#[cfg(test)]
#[path = "health_tags_tests.rs"]
mod health_tags_tests;

#[cfg(test)]
#[path = "health_split_tests.rs"]
mod health_split_tests;

#[cfg(test)]
#[path = "library_action_allow_download_tests.rs"]
mod library_action_allow_download_tests;

#[cfg(test)]
#[path = "lastfm_admin_tests.rs"]
mod lastfm_admin_tests;

#[cfg(test)]
#[path = "admin_sign_in_tests.rs"]
mod admin_sign_in_tests;

#[cfg(test)]
#[path = "not_navidrome_tests.rs"]
mod not_navidrome_tests;

#[cfg(test)]
#[path = "app_address_tests.rs"]
mod app_address_tests;

#[cfg(test)]
#[path = "admin_secret_tests.rs"]
mod admin_secret_tests;

#[cfg(test)]
#[path = "recovery_session_tests.rs"]
mod recovery_session_tests;

#[cfg(test)]
#[path = "mornye_row_tests.rs"]
mod mornye_row_tests;

#[cfg(test)]
#[path = "admin_downloads_tests.rs"]
mod admin_downloads_tests;

#[cfg(test)]
#[path = "accounts_tests.rs"]
mod accounts_tests;

#[cfg(test)]
#[path = "connect_revocation_tests.rs"]
mod connect_revocation_tests;

#[cfg(test)]
#[path = "backup_tests.rs"]
mod backup_tests;

#[cfg(test)]
#[path = "own_library_tests.rs"]
mod own_library_tests;

#[cfg(test)]
#[path = "libraries_tests.rs"]
mod libraries_tests;

#[cfg(test)]
#[path = "admin_covers_tests.rs"]
mod admin_covers_tests;

#[cfg(test)]
#[path = "download_checks_tests.rs"]
mod download_checks_tests;

#[cfg(test)]
#[path = "held_downloads_tests.rs"]
mod held_downloads_tests;

#[cfg(test)]
#[path = "outside_music_tests.rs"]
mod outside_music_tests;

#[cfg(test)]
#[path = "settings_file_tests.rs"]
mod settings_file_tests;

#[cfg(test)]
#[path = "status_setup_tests.rs"]
mod status_setup_tests;

#[cfg(test)]
pub(crate) mod contract_fixtures;
