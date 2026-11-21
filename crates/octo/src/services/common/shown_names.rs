//! Who asked, as people see it: the one reader of "Show who asked" (`record_requested_by`) outside
//! the settings page. Octo keeps each person's name with what they ask for whatever it says; these
//! decide only which names a page, a log entry or a notification shows.

use octo_core::common::dotnet::is_blank;
use octo_core::settings::AppSettings;

/// The names that say who asked for a download, as shown: every name that is not blank, each as
/// given, while Show who asked is on; none while it is off.
pub fn shown(settings: &AppSettings, names: &[String]) -> Vec<String> {
    if !settings.subsonic.record_requested_by {
        return Vec::new();
    }
    names.iter().filter(|name| !is_blank(name)).cloned().collect()
}

/// One name that says who asked, as shown: the name as given while Show who asked is on and it is
/// not blank; None otherwise.
pub fn shown_one(settings: &AppSettings, name: Option<&str>) -> Option<String> {
    name.filter(|name| settings.subsonic.record_requested_by && !is_blank(name))
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::*;

    fn show_who_asked(on: bool) -> AppSettings {
        let mut settings = AppSettings::default();
        settings.subsonic.record_requested_by = on;
        settings
    }

    #[test]
    fn names_show_as_given_while_on_and_never_while_off() {
        let names = vec!["alice".to_string(), "   ".to_string(), " Bob ".to_string()];
        assert_eq!(shown(&show_who_asked(true), &names), ["alice", " Bob "]);
        assert!(shown(&show_who_asked(false), &names).is_empty());
        assert_eq!(
            shown_one(&show_who_asked(true), Some(" Bob ")).as_deref(),
            Some(" Bob ")
        );
        assert_eq!(shown_one(&show_who_asked(true), Some("   ")), None);
        assert_eq!(shown_one(&show_who_asked(true), None), None);
        assert_eq!(shown_one(&show_who_asked(false), Some("alice")), None);
    }

    /// The setting is read here and on the settings page only, so every place that takes a name
    /// in keeps it whatever the setting says, and every place that shows one asks here. Files
    /// whose path names a test are left out: they are fixtures.
    #[test]
    fn the_setting_is_read_only_here_and_on_the_settings_page() {
        fn walk(dir: &Path, found: &mut Vec<PathBuf>) {
            for item in std::fs::read_dir(dir).expect("a source folder").flatten() {
                let path = item.path();
                if path.is_dir() {
                    walk(&path, found);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    found.push(path);
                }
            }
        }
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        walk(&root, &mut files);
        assert!(files.len() > 100, "the crate's sources are found");
        let readers: Vec<String> = files
            .iter()
            .map(|path| {
                path.strip_prefix(&root)
                    .expect("under src")
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .filter(|name| !name.contains("test"))
            .filter(|name| {
                let text = std::fs::read_to_string(root.join(name)).expect("readable");
                text.contains("record_requested_by")
            })
            .collect();
        let mut readers = readers;
        readers.sort();
        assert_eq!(
            readers,
            ["controllers/admin/settings.rs", "services/common/shown_names.rs"]
        );
    }
}
