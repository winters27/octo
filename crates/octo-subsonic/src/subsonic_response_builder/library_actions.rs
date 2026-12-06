//! The library actions answers that need only settings. The answer for a `LibraryActionOutcome`
//! and getUpgrades take app types and are in the `octo` crate.

use octo_core::settings::library_action::{LibraryAction, LibraryActionDefinition};
use serde_json::{Value, json};

use super::{SUBSONIC_VERSION, SubsonicReply, SubsonicResponseBuilder};

/// The OpenSubsonic extension a client checks for before it offers a library action.
pub const LIBRARY_ACTIONS_EXTENSION: &str = "octoLibraryActions";

/// Version 2 adds the upgrade action and getUpgrades; version 3 the edits below,
/// getLibraryTrash and the admin flag. Every older version is still listed.
pub const LIBRARY_ACTIONS_EXTENSION_VERSION: i32 = 3;

/// The Delete action, named for what a person sees: the song leaves the library, and the file
/// waits in quarantine.
pub const REMOVE_ACTION: &str = "remove";

/// The Better quality action, from version 2: look for a higher quality copy and swap it in, the
/// song keeping its place. Queued, never run inside the request.
pub const UPGRADE_ACTION: &str = "upgrade";

/// The Wrong lyrics action: show the next source's lyrics for the song and never these again.
pub const LYRICS_ACTION: &str = "lyrics";

/// The Wrong cover action: put another cover on the song's album and never use this one again.
pub const COVER_SWAP_ACTION: &str = "cover-swap";

/// Check now that the song's file is the version its tags say. Changes no file; what is found
/// is in the answer's detail and in Library health.
pub const CHECK_VERSION_ACTION: &str = "checkVersion";

/// Version 3: write tags into a song's file, in place.
pub const RETAG_ACTION: &str = "retag";

/// Version 3: put a song on the album another song is on, by copying that album's tags.
pub const JOIN_ALBUM_ACTION: &str = "joinAlbum";

/// Version 3: find a cover for a song's album and put it inside a file that has none.
pub const COVER_ACTION: &str = "cover";

/// Version 3: the tags a download of the song would get. Writes nothing.
pub const LOOKUP_ACTION: &str = "lookup";

/// Version 3: put back the last retag, joinAlbum or cover of a song.
pub const UNDO_ACTION: &str = "undo";

/// Version 3: put a removed song back from the trash.
pub const RESTORE_ACTION: &str = "restore";

pub const EDIT_ACTIONS: [&str; 6] = [
    RETAG_ACTION,
    JOIN_ALBUM_ACTION,
    COVER_ACTION,
    LOOKUP_ACTION,
    UNDO_ACTION,
    RESTORE_ACTION,
];

/// The reason a split album cannot be joined: its songs are in different libraries.
pub const SPLIT_NOTE_CROSS_LIBRARY: &str = "crossLibrary";

/// At most this many split notes are sent.
pub const MAX_SPLIT_NOTES: usize = 500;

/// An album the caller cannot join, from the last Library health report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitNote {
    /// The songs of the album, by their Navidrome ids.
    pub songs: Vec<String>,
    pub reason: String,
}

/// What getLibraryActions says besides what the settings say.
#[derive(Debug, Clone, Copy)]
pub struct LibraryActionsFacts<'a> {
    /// Whether Octo could tell if the caller is an admin. When it could not, `admin` is false
    /// only for want of knowing.
    pub admin_known: bool,
    /// Nobody is named (an API key), so nothing can be fixed as them.
    pub unnamed: bool,
    /// The sources Better quality looks in, in words: "Soulseek", "Lidarr" or "Soulseek or Lidarr".
    pub upgrade_sources: &'a str,
    /// How the library server groups albums for a tags-only join, when it is known: "tags",
    /// "folder", "folderOnly" or "unknown".
    pub album_rule: Option<&'a str>,
    /// The albums the caller cannot join, when a Library health report is there to say.
    pub split_notes: Option<&'a [SplitNote]>,
    /// True when the caller is a managed non-admin Family member with a personal library,
    /// allowing Library health edits strictly inside their own personal library.
    pub personal_edits: bool,
}

/// What the caller may do, as the octo crate's Library actions policy answers for an app caller.
/// Built there only, through the policy's `apps_view()`.
#[derive(Debug, Clone, PartialEq)]
pub struct LibraryActionsView {
    /// Library actions are on for this caller.
    pub enabled: bool,
    /// The caller is on the allowed list.
    pub allowed: bool,
    /// The caller's actions only rehearse.
    pub dry_run: bool,
    /// The actions switched on.
    pub actions: Vec<LibraryActionDefinition>,
}

impl SubsonicResponseBuilder {
    /// getLibraryActions: what this server lets the caller do. Always JSON. The field names are a
    /// contract with the Octo app.
    #[allow(clippy::too_many_arguments)]
    pub fn create_library_actions_response(
        &self,
        view: &LibraryActionsView,
        keep_days: i32,
        parallel: i32,
        upgrade_ready: bool,
        upgrade_source: &str,
        admin: bool,
        edits: bool,
        covers: bool,
        facts: &LibraryActionsFacts<'_>,
    ) -> SubsonicReply {
        let caller = if facts.unnamed { "unnamed" } else { "named" };
        let mut actions = json!({
            "enabled": view.enabled,
            "allowed": view.allowed,
            "dryRun": view.dry_run,
            "actions": offered_actions(view, upgrade_ready, edits, covers, admin, facts.personal_edits),
            // Whether the caller is a Navidrome admin. Removing and every edit need it.
            "admin": admin,
            // False when Octo could not ask Navidrome: admin is then false only for want of knowing.
            "adminKnown": facts.admin_known,
            // "unnamed" when the request names nobody (an API key).
            "caller": caller,
            // 0 means kept until someone removes it by hand.
            "keepDays": keep_days,
            // How many upgrades run at once, which is how many downloads may.
            "parallel": parallel,
            // Where an upgrade looks, for a client to say so rather than assume. Null when upgrade is not offered.
            "upgradeSource": upgrade_ready.then_some(upgrade_source),
            // How Better quality stands: "off" (the action is off), "noSource" (on, with nothing
            // set up to search) or "on".
            "upgrade": upgrade_state(view, upgrade_ready),
            // Where it looks, even when none is set up, for words that name what is missing.
            "upgradeSources": facts.upgrade_sources,
        });
        if facts.personal_edits {
            actions["personalEdits"] = json!(true);
        }
        if let Some(rule) = facts.album_rule {
            actions["albumRule"] = json!(rule);
        }
        if let Some(notes) = facts.split_notes {
            let notes: Vec<Value> = notes
                .iter()
                .take(MAX_SPLIT_NOTES)
                .map(|note| json!({ "songs": note.songs, "reason": note.reason }))
                .collect();
            actions["splitNotes"] = Value::Array(notes);
        }
        self.create_json_response(json!({
            "status": "ok",
            "version": SUBSONIC_VERSION,
            "type": "octo",
            "openSubsonic": true,
            "libraryActions": actions,
        }))
    }

    /// libraryAction with a state of its own, such as "queued" for an upgrade. Always ok, so
    /// the client reads the state rather than an error, even when nothing was done.
    pub fn create_library_action_response(
        &self,
        song_id: &str,
        state: &str,
        detail: Option<&str>,
        action: &str,
    ) -> SubsonicReply {
        self.create_json_response(json!({
            "status": "ok",
            "version": SUBSONIC_VERSION,
            "type": "octo",
            "openSubsonic": true,
            "libraryAction": {
                "id": song_id,
                "action": action,
                "state": state,
                "detail": detail,
            },
        }))
    }
}

/// How Better quality stands: "off" when the action is off, "noSource" when it is on and no source
/// is set up, "on" otherwise.
fn upgrade_state(view: &LibraryActionsView, upgrade_ready: bool) -> &'static str {
    let on = view
        .actions
        .iter()
        .any(|action| action.enabled && action.action == LibraryAction::BetterQuality);
    match (on, upgrade_ready) {
        (false, _) => "off",
        (true, false) => "noSource",
        (true, true) => "on",
    }
}

/// The actions offered, by the names the app knows them by.
fn offered_actions(
    view: &LibraryActionsView,
    upgrade_ready: bool,
    edits: bool,
    covers: bool,
    admin: bool,
    personal_edits: bool,
) -> Vec<&'static str> {
    let enabled: Vec<LibraryAction> = view
        .actions
        .iter()
        .filter(|action| action.enabled)
        .map(|action| action.action)
        .collect();
    let mut offered = Vec::new();
    // Removing needs a Navidrome admin or a managed Family member with personal edits, which
    // libraryAction enforces again on each request.
    if enabled.contains(&LibraryAction::Delete) && (admin || personal_edits) {
        offered.push(REMOVE_ACTION);
    }
    if enabled.contains(&LibraryAction::BetterQuality) && upgrade_ready {
        offered.push(UPGRADE_ACTION);
    }
    if enabled.contains(&LibraryAction::WrongLyrics) {
        offered.push(LYRICS_ACTION);
    }
    if enabled.contains(&LibraryAction::WrongCover) {
        offered.push(COVER_SWAP_ACTION);
    }
    if enabled.contains(&LibraryAction::CheckVersion) {
        offered.push(CHECK_VERSION_ACTION);
    }
    if edits {
        offered.extend([
            RETAG_ACTION,
            JOIN_ALBUM_ACTION,
            LOOKUP_ACTION,
            UNDO_ACTION,
            RESTORE_ACTION,
        ]);
        if covers {
            offered.push(COVER_ACTION);
        }
    }
    offered
}
