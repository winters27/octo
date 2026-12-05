//! What the server adds around the shared scrub: its own configured folders as the path
//! prefixes both scrubs take, and the known names its own text is scrubbed for (the people,
//! devices, hosts and computers it knows).
//!
//! The pattern rules, the folder pass, the frame lines and the needle pass are
//! `octo_core::common::details_scrub`; this module only gathers what it is given.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::string_slice
)]

use octo_core::common::details_scrub::{self, Candidates};

/// The settings a configured folder comes from, read by the caller (empty when unset).
#[derive(Debug, Clone, Default)]
pub struct FolderInputs {
    /// `navidrome_identity.effective_download_path(<raw Library:DownloadPath>)`.
    pub effective_download: String,
    /// The raw `Library:DownloadPath`.
    pub raw_download: String,
    /// `Subsonic:LibraryPath`.
    pub library: String,
    /// The members folder, only when `Family:MembersPath` is not `Auto`.
    pub members: Option<String>,
}

/// The server's own folders as the scrub takes them ([`details_scrub::clean_folder`]: rooted, at
/// least one level below the root, no trailing separator), without repeats, longest first.
pub fn upload_folders(inputs: &FolderInputs) -> Vec<String> {
    let candidates = [
        Some(inputs.effective_download.as_str()),
        Some(inputs.raw_download.as_str()),
        Some(inputs.library.as_str()),
        inputs.members.as_deref(),
    ];
    let mut found: Vec<String> = Vec::new();
    for value in candidates.into_iter().flatten() {
        if let Some(folder) = details_scrub::clean_folder(value)
            && !found.contains(&folder)
        {
            found.push(folder);
        }
    }
    found.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    found
}

/// An app's upload scrubbed again by the server: the pattern rules and `folders` only.
pub fn scrub_upload_text(text: &str, folders: &[String], recovery: Option<&str>) -> String {
    details_scrub::upload_text(text, folders, recovery)
}

/// The server's own text (a panic note, the log's head): the rules, `needles` and `folders`.
pub fn scrub_server_text(
    text: &str,
    folders: &[String],
    needles: &[String],
    recovery: Option<&str>,
) -> String {
    details_scrub::server_text_in(text, needles, folders, recovery)
}

/// The server log's WARN and ERROR tail, scrubbed as [`scrub_server_text`].
pub fn scrub_server_tail(
    log: &str,
    folders: &[String],
    needles: &[String],
    recovery: Option<&str>,
) -> String {
    details_scrub::server_tail(log, needles, folders, recovery)
}

/// The host of an address or `host:port` (scheme, userinfo, path and port removed).
pub fn host_only(value: &str) -> String {
    let trimmed = value.trim();
    let after_scheme = trimmed.split_once("://").map_or(trimmed, |(_, rest)| rest);
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    if let Some(inner) = host.strip_prefix('[') {
        return inner.split(']').next().unwrap_or_default().to_string();
    }
    host.split(':').next().unwrap_or_default().to_string()
}

/// What the server's own text is scrubbed for, gathered by the caller from its stores.
#[derive(Debug, Clone, Default)]
pub struct NeedleSources {
    /// The Family owner and members, the optional Subsonic admin name, the crash store's
    /// people, the names in listening history and the family display names.
    pub users: Vec<String>,
    /// `Soulseek.username`.
    pub soulseek_user: Option<String>,
    /// The Last.fm user name (`last_fm_user`).
    pub last_fm_user: Option<String>,
    /// Device names (`FamilyFile.devices`).
    pub devices: Vec<String>,
    /// Navidrome's host, the public address host and anything else that names a host (an
    /// address or `host:port` is cut to its host here).
    pub hosts: Vec<String>,
    /// The server's host name.
    pub computers: Vec<String>,
    /// `/etc/os-release` `ID`.
    pub os_release_id: Option<String>,
}

/// The needle list for the server's own text: `details_scrub::needles_from` over every source,
/// with the Soulseek and Last.fm names after the other users.
pub fn server_needles(sources: &NeedleSources) -> Vec<String> {
    let mut users = sources.users.clone();
    users.extend(sources.soulseek_user.iter().cloned());
    users.extend(sources.last_fm_user.iter().cloned());
    let candidates = Candidates {
        servers: sources.hosts.iter().map(|host| host_only(host)).collect(),
        users,
        devices: sources.devices.clone(),
        computers: sources.computers.clone(),
    };
    details_scrub::needles_from(&candidates, "", sources.os_release_id.as_deref())
}
