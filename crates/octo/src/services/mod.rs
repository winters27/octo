//! The services: the parts with I/O, state or wiring: stores, clients and workers. The pure
//! halves are in `octo_core` under the same module paths, and `framework` holds the general
//! building blocks they share.

pub mod accounts;
pub mod address_guard;
pub mod admin;
pub mod album_notes;
pub mod apple;
pub mod backup;
pub mod charts;
pub mod common;
pub mod config_folder;
pub mod connect;
pub mod cover_art;
pub mod crash_reports;
pub mod discovery_sources;
pub mod family;
pub mod fingerprint;
pub mod framework;
pub mod gate;
pub mod health;
pub mod http_client_factory;
pub mod i_download_service;
pub mod i_music_metadata_service;
pub mod imports;
pub mod info_cache;
pub(crate) mod journal_lines;
pub mod last_fm;
pub mod library;
pub mod library_server;
pub mod lidarr;
pub mod listen_brainz;
pub mod listening;
pub mod local;
pub mod lyrics;
pub mod manage;
pub mod metadata;
pub mod migration;
pub mod notifications;
pub mod outside_music;
pub mod own_library;
pub mod playlist_files;
pub mod playlists;
pub mod prefetch;
pub mod radio;
pub mod sonic;
pub mod soulseek;
pub mod spotiflac;
pub mod state_file;
pub mod subsonic;
pub mod updates;
pub mod user_data;
pub mod validation;
pub mod wiki_summary;
pub mod you_tube;

#[cfg(test)]
pub(crate) mod test_audio;
#[cfg(test)]
pub(crate) mod test_support;
#[cfg(test)]
pub(crate) mod v2026_11_15;

#[cfg(test)]
mod source_pin_tests;
