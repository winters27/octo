//! Mornye's row among the heart download sources: where it stands (its stored row, a Mornye row
//! written into the heart list by hand, or the place its placement against Soulseek gives), and
//! how a settings save stores it, apart from the heart list and in agreement with the placement.

use super::AppSettings;
use super::spotiflac::SpotiflacPlacement;
use super::subsonic::{HeartDownloadSource, HeartDownloadStep, SubsonicSettings};
use super::writer::{JsonObject, SettingsFileWriter, SettingsWriteError};
use crate::json::dom::Node;

/// Where Mornye's row stands among the heart download sources, and its own switches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MornyePlace {
    /// The source just above Mornye's row; `None` when the row is first.
    pub after: Option<HeartDownloadSource>,
    /// Song hearts ask Mornye.
    pub song_enabled: bool,
    /// Album hearts ask Mornye.
    pub album_enabled: bool,
    /// While the row stands below Soulseek, a song written in Chinese, Japanese, Korean or Thai
    /// script asks Mornye just above Soulseek.
    pub asian_scripts_first: bool,
    /// The placement in use: the settings file's, else the environment's, else the default.
    pub placement: SpotiflacPlacement,
    /// The row comes from `Spotiflac.HeartStep`.
    pub stored: bool,
    /// The placement disagreed with the row's place, and the row follows the placement.
    pub reconciled: bool,
}

/// What a settings save does once its patch is merged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MornyeWrite {
    /// `Spotiflac.Placement` comes out of the settings file, so the value below the file applies
    /// again.
    pub remove_placement: bool,
}

/// The sources a number binds to: the declaration order of `HeartDownloadSource`.
const BY_NUMBER: [HeartDownloadSource; 4] = [
    HeartDownloadSource::Soulseek,
    HeartDownloadSource::YouTube,
    HeartDownloadSource::Lidarr,
    HeartDownloadSource::Mornye,
];

impl AppSettings {
    /// Where Mornye's row stands. The row is `Spotiflac.HeartStep` when stored, else a Mornye
    /// row written into the heart list, else the place the placement gives: just above Soulseek
    /// for `BeforeSoulseek`, just below it otherwise, with Soulseek's own switches. When the
    /// placement that row implies is not the placement in use, the placement wins: the row moves
    /// next to Soulseek and keeps its switches.
    pub fn mornye_heart_place(&self) -> MornyePlace {
        let order = self.subsonic.effective_heart_download_sources();
        let placement = self.spotiflac.placement;
        let (after, song_enabled, album_enabled, stored) = match &self.spotiflac.heart_step {
            Some(step) => (
                source_named(&step.after),
                step.song_enabled,
                step.album_enabled,
                true,
            ),
            None => match written_row(&self.subsonic) {
                Some((after, song, album)) => (after, song, album, false),
                None => {
                    let soulseek = order
                        .iter()
                        .find(|step| step.source == HeartDownloadSource::Soulseek);
                    (
                        placed_after(&order, placement),
                        soulseek.is_some_and(|step| step.song_enabled == Some(true)),
                        soulseek.is_some_and(|step| step.album_enabled == Some(true)),
                        false,
                    )
                }
            },
        };
        let candidate = MornyePlace {
            after,
            song_enabled,
            album_enabled,
            asian_scripts_first: self
                .spotiflac
                .asian_scripts_first
                .unwrap_or(placement == SpotiflacPlacement::BeforeSoulseekForAsianScripts),
            placement,
            stored,
            reconciled: false,
        };
        if implied_placement(&candidate, &order) == placement {
            candidate
        } else {
            reconcile(candidate, placement, &order)
        }
    }

    /// Whether Mornye goes first for a song in an Asian script, as the row reads now.
    pub fn asian_scripts_first_effective(&self) -> bool {
        self.mornye_heart_place().asian_scripts_first
    }

    /// The four heart download rows in order: the stored three, with Mornye's row after its
    /// source.
    pub fn heart_download_order(&self) -> Vec<HeartDownloadStep> {
        let mut order = self.subsonic.effective_heart_download_sources();
        let place = self.mornye_heart_place();
        let at = place
            .after
            .and_then(|after| order.iter().position(|step| step.source == after))
            .map_or(0, |above| above + 1);
        order.insert(
            at,
            HeartDownloadStep {
                source: HeartDownloadSource::Mornye,
                enabled: None,
                song_enabled: Some(place.song_enabled),
                album_enabled: Some(place.album_enabled),
            },
        );
        order
    }

    /// The heart download rows a heart walks: all four, without Mornye's while Mornye is not on.
    /// While hearted albums are left to Lidarr, Lidarr is every album's first source.
    pub fn heart_steps_in_use(&self) -> Vec<HeartDownloadStep> {
        let mut order = self.heart_download_order();
        if !self.spotiflac.is_on() {
            order.retain(|step| step.source != HeartDownloadSource::Mornye);
        }
        if self.lidarr.keeps_hearted_albums() {
            for step in &mut order {
                if step.source == HeartDownloadSource::Lidarr {
                    step.song_enabled = Some(step.song_enabled == Some(true));
                    step.album_enabled = Some(false);
                    step.enabled = None;
                }
            }
            order.insert(
                0,
                HeartDownloadStep {
                    source: HeartDownloadSource::Lidarr,
                    enabled: None,
                    song_enabled: Some(false),
                    album_enabled: Some(true),
                },
            );
        }
        order
    }
}

/// Rewrites a settings save's patch so Mornye's row is stored apart from the heart list, in
/// agreement with the placement. `stored` is the settings as they stand before the save,
/// `below_the_file` the placement the environment (or the default) gives, and `file` the
/// settings file as loaded. A posted heart list loses its Mornye row, which becomes
/// `Spotiflac.HeartStep`; a posted `AsianScriptsFirst` is kept; a posted `Placement` that differs
/// from the one in use moves the row next to Soulseek. `Spotiflac.HeartStep` is written when it
/// was stored before or a Mornye row was posted, `AsianScriptsFirst` when it was posted or stored
/// before, and `Placement` only when the row's place implies another placement than the one in
/// use. The answer says whether `Placement` comes out of the file after the merge.
pub fn prepare_mornye_write(
    stored: &AppSettings,
    below_the_file: SpotiflacPlacement,
    file: &JsonObject,
    patch: &mut JsonObject,
) -> MornyeWrite {
    let mut place = stored.mornye_heart_place();
    let mut order = stored.subsonic.effective_heart_download_sources();
    let mut posted_row = false;
    if let Some(rows) = posted_list(patch) {
        let mut kept = Vec::with_capacity(rows.len());
        let mut steps = Vec::with_capacity(rows.len());
        let mut above = None;
        for row in rows.drain(..) {
            match step_of(&row) {
                Some(step) if step.source == HeartDownloadSource::Mornye => {
                    // The first Mornye row counts; a second is dropped.
                    if !posted_row {
                        posted_row = true;
                        place.after = above;
                        place.song_enabled = step.song_enabled.or(step.enabled).unwrap_or(false);
                        place.album_enabled = step.album_enabled.or(step.enabled).unwrap_or(false);
                    }
                }
                step => {
                    if let Some(step) = step {
                        above = Some(step.source);
                        steps.push(step);
                    }
                    kept.push(row);
                }
            }
        }
        *rows = kept;
        order = SubsonicSettings {
            heart_download_sources: steps,
            ..stored.subsonic.clone()
        }
        .effective_heart_download_sources();
    }
    let (posted_flag, posted_placement) = match section_mut(patch, "Spotiflac") {
        Some(section) => {
            // The row is the server's to write.
            take_key(section, "HeartStep");
            (
                take_key(section, "AsianScriptsFirst").as_ref().and_then(bool_of),
                take_key(section, "Placement")
                    .as_ref()
                    .and_then(text_of)
                    .and_then(SpotiflacPlacement::from_config),
            )
        }
        None => (None, None),
    };
    if let Some(flag) = posted_flag {
        place.asian_scripts_first = flag;
    }
    if let Some(posted) = posted_placement
        && posted != stored.spotiflac.placement
    {
        place = reconcile(place, posted, &order);
    }
    let implied = implied_placement(&place, &order);
    let remove_placement = implied == below_the_file && file_holds(file, "Spotiflac", "Placement");
    let mut keys: Vec<(&str, Node)> = Vec::new();
    if stored.spotiflac.heart_step.is_some() || posted_row {
        keys.push(("HeartStep", heart_step_node(&place)));
    }
    if posted_flag.is_some() || stored.spotiflac.asian_scripts_first.is_some() {
        keys.push(("AsianScriptsFirst", Node::Bool(place.asian_scripts_first)));
    }
    if !remove_placement && implied != stored.spotiflac.placement {
        keys.push(("Placement", Node::String(implied.name().to_string())));
    }
    if !keys.is_empty() {
        let section = section_or_new(patch, "Spotiflac");
        for (key, value) in keys {
            section.insert(key.to_string(), value);
        }
    }
    drop_empty_section(patch, "Spotiflac");
    MornyeWrite { remove_placement }
}

/// Takes `Spotiflac.Placement` out of the settings file, and out of `merged` (what the save
/// answers), when `write` says so.
pub fn finish_mornye_write(
    writer: &SettingsFileWriter,
    write: &MornyeWrite,
    merged: &mut JsonObject,
) -> Result<(), SettingsWriteError> {
    if !write.remove_placement {
        return Ok(());
    }
    writer.update(take_placement)?;
    take_placement(merged);
    Ok(())
}

/// The placement a row's place implies: anywhere above Soulseek is `BeforeSoulseek`; below it,
/// `BeforeSoulseekForAsianScripts` with Asian scripts first and `AfterSoulseek` without.
fn implied_placement(place: &MornyePlace, order: &[HeartDownloadStep]) -> SpotiflacPlacement {
    if stands_above_soulseek(place.after, order) {
        SpotiflacPlacement::BeforeSoulseek
    } else if place.asian_scripts_first {
        SpotiflacPlacement::BeforeSoulseekForAsianScripts
    } else {
        SpotiflacPlacement::AfterSoulseek
    }
}

/// The row moved next to Soulseek as `placement` puts it, its switches kept.
fn reconcile(place: MornyePlace, placement: SpotiflacPlacement, order: &[HeartDownloadStep]) -> MornyePlace {
    MornyePlace {
        after: placed_after(order, placement),
        asian_scripts_first: placement == SpotiflacPlacement::BeforeSoulseekForAsianScripts,
        placement,
        reconciled: true,
        ..place
    }
}

/// The source above the row `placement` puts next to Soulseek: Soulseek's own for the placements
/// below it, the one above Soulseek (none when Soulseek is first) for `BeforeSoulseek`.
fn placed_after(order: &[HeartDownloadStep], placement: SpotiflacPlacement) -> Option<HeartDownloadSource> {
    match placement {
        SpotiflacPlacement::BeforeSoulseek => {
            let soulseek = order
                .iter()
                .position(|step| step.source == HeartDownloadSource::Soulseek)?;
            soulseek.checked_sub(1).map(|above| order[above].source)
        }
        SpotiflacPlacement::AfterSoulseek | SpotiflacPlacement::BeforeSoulseekForAsianScripts => {
            Some(HeartDownloadSource::Soulseek)
        }
    }
}

/// Whether a row after `after` stands above Soulseek's row.
fn stands_above_soulseek(after: Option<HeartDownloadSource>, order: &[HeartDownloadStep]) -> bool {
    let Some(after) = after else {
        return true;
    };
    let at = |source: HeartDownloadSource| order.iter().position(|step| step.source == source);
    match (at(after), at(HeartDownloadSource::Soulseek)) {
        (Some(after), Some(soulseek)) => after < soulseek,
        _ => false,
    }
}

/// A Mornye row written into the heart list by hand: the source of the row above it (none when it
/// is first) and its switches.
fn written_row(subsonic: &SubsonicSettings) -> Option<(Option<HeartDownloadSource>, bool, bool)> {
    let mut above = None;
    for step in &subsonic.heart_download_sources {
        if step.source == HeartDownloadSource::Mornye {
            return Some((
                above,
                step.song_enabled.or(step.enabled).unwrap_or(false),
                step.album_enabled.or(step.enabled).unwrap_or(false),
            ));
        }
        above = Some(step.source);
    }
    None
}

/// The source a stored `After` names: none for a blank one, Soulseek for a name it does not know.
fn source_named(name: &str) -> Option<HeartDownloadSource> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    Some(
        HeartDownloadSource::LEGACY
            .into_iter()
            .find(|source| source_name(*source).eq_ignore_ascii_case(name))
            .unwrap_or(HeartDownloadSource::Soulseek),
    )
}

fn source_name(source: HeartDownloadSource) -> &'static str {
    match source {
        HeartDownloadSource::Soulseek => "Soulseek",
        HeartDownloadSource::YouTube => "YouTube",
        HeartDownloadSource::Lidarr => "Lidarr",
        HeartDownloadSource::Mornye => "Mornye",
    }
}

/// `Spotiflac.HeartStep` for `place`.
fn heart_step_node(place: &MornyePlace) -> Node {
    let mut step = JsonObject::new();
    step.insert(
        "After".into(),
        Node::String(place.after.map_or("", source_name).to_string()),
    );
    step.insert("SongEnabled".into(), Node::Bool(place.song_enabled));
    step.insert("AlbumEnabled".into(), Node::Bool(place.album_enabled));
    Node::Object(step)
}

/// A posted heart list row as the binder reads it: its source by name in any case or by number
/// (Soulseek when it names none), its switches as booleans. None for a row it cannot read.
fn step_of(row: &Node) -> Option<HeartDownloadStep> {
    let row = row.as_object()?;
    let field = |name: &str| key_in(row, name).and_then(|key| row.get(&key));
    Some(HeartDownloadStep {
        source: match field("Source") {
            None => HeartDownloadSource::Soulseek,
            Some(source) => source_of(source)?,
        },
        enabled: field("Enabled").and_then(bool_of),
        song_enabled: field("SongEnabled").and_then(bool_of),
        album_enabled: field("AlbumEnabled").and_then(bool_of),
    })
}

fn source_of(node: &Node) -> Option<HeartDownloadSource> {
    let text = text_of(node)?.trim();
    BY_NUMBER
        .into_iter()
        .find(|source| source_name(*source).eq_ignore_ascii_case(text))
        .or_else(|| {
            text.parse::<usize>()
                .ok()
                .and_then(|at| BY_NUMBER.get(at).copied())
        })
}

fn text_of(node: &Node) -> Option<&str> {
    match node {
        Node::String(text) | Node::Number(text) => Some(text),
        _ => None,
    }
}

fn bool_of(node: &Node) -> Option<bool> {
    match node {
        Node::Bool(on) => Some(*on),
        Node::String(text) if text.trim().eq_ignore_ascii_case("true") => Some(true),
        Node::String(text) if text.trim().eq_ignore_ascii_case("false") => Some(false),
        _ => None,
    }
}

/// The key of `doc` that is `name`, ignoring case, as `doc` spells it.
fn key_in(doc: &JsonObject, name: &str) -> Option<String> {
    doc.keys().find(|key| key.eq_ignore_ascii_case(name)).cloned()
}

fn section_mut<'a>(doc: &'a mut JsonObject, name: &str) -> Option<&'a mut JsonObject> {
    let key = key_in(doc, name)?;
    doc.get_mut(&key)?.as_object_mut()
}

fn section_or_new<'a>(doc: &'a mut JsonObject, name: &str) -> &'a mut JsonObject {
    let key = key_in(doc, name).unwrap_or_else(|| name.to_string());
    if !matches!(doc.get(&key), Some(Node::Object(_))) {
        doc.insert(key.clone(), Node::object());
    }
    match doc.get_mut(&key) {
        Some(Node::Object(section)) => section,
        _ => unreachable!("the section was just made an object"),
    }
}

fn drop_empty_section(doc: &mut JsonObject, name: &str) {
    if let Some(key) = key_in(doc, name)
        && matches!(doc.get(&key), Some(Node::Object(section)) if section.is_empty())
    {
        doc.shift_remove(&key);
    }
}

fn take_key(section: &mut JsonObject, name: &str) -> Option<Node> {
    let key = key_in(section, name)?;
    section.shift_remove(&key)
}

fn posted_list(patch: &mut JsonObject) -> Option<&mut Vec<Node>> {
    let subsonic = section_mut(patch, "Subsonic")?;
    let key = key_in(subsonic, "HeartDownloadSources")?;
    match subsonic.get_mut(&key)? {
        Node::Array(rows) => Some(rows),
        _ => None,
    }
}

fn file_holds(file: &JsonObject, section: &str, name: &str) -> bool {
    key_in(file, section)
        .and_then(|key| file.get(&key))
        .and_then(Node::as_object)
        .is_some_and(|section| key_in(section, name).is_some())
}

/// Takes `Spotiflac.Placement` out of `doc`; true when it was there.
fn take_placement(doc: &mut JsonObject) -> bool {
    section_mut(doc, "Spotiflac").is_some_and(|section| take_key(section, "Placement").is_some())
}

#[cfg(test)]
#[path = "mornye_place_tests.rs"]
mod tests;
