//! The services a person can bring their music from, through TuneMyMusic's free export to a
//! file: each one's page on tunemymusic.com, and the words on the tile to pick there, since the
//! page does not pick the service by itself. The file it makes comes back through a file import.

use octo_core::i18n::Lang;
use octo_core::i18n::words::Words;
use octo_core::key;
use serde::Serialize;

/// One service TuneMyMusic exports from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExportService {
    /// TuneMyMusic's name for it in its addresses.
    pub id: &'static str,
    /// The name people know it by.
    pub name: &'static str,
    /// The words on TuneMyMusic's "Select the source" tile.
    pub tile: &'static str,
}

/// Every service, in the order the apps and pages list them.
pub const SERVICES: &[ExportService] = &[
    ExportService {
        id: "spotify",
        name: "Spotify",
        tile: "Spotify",
    },
    ExportService {
        id: "apple-music",
        name: "Apple Music",
        tile: "Apple Music",
    },
    ExportService {
        id: "youtube-music",
        name: "YouTube Music",
        tile: "YouTube Music",
    },
    ExportService {
        id: "amazon-music",
        name: "Amazon Music",
        tile: "Amazon Music",
    },
    ExportService {
        id: "tidal",
        name: "TIDAL",
        tile: "TIDAL",
    },
    ExportService {
        id: "deezer",
        name: "Deezer",
        tile: "Deezer",
    },
    ExportService {
        id: "qobuz",
        name: "Qobuz",
        tile: "Qobuz",
    },
    ExportService {
        id: "soundcloud",
        name: "SoundCloud",
        tile: "SoundCloud",
    },
    ExportService {
        id: "pandora",
        name: "Pandora",
        tile: "Pandora",
    },
    ExportService {
        id: "youtube",
        name: "YouTube",
        tile: "YouTube",
    },
    ExportService {
        id: "yandex-music",
        name: "Yandex Music",
        tile: "Yandex Music",
    },
];

const YANDEX_MUSIC: &str = "yandex-music";

impl ExportService {
    /// TuneMyMusic's page that exports this service's music to a file, in English.
    pub fn export_url(&self) -> String {
        self.export_url_in(Lang::En)
    }

    /// TuneMyMusic's page that exports this service's music to a file, in `lang` where
    /// TuneMyMusic has the page in it.
    pub fn export_url_in(&self, lang: Lang) -> String {
        match lang {
            Lang::Ru => format!("https://www.tunemymusic.com/ru/transfer/{}-to-file", self.id),
            _ => format!("https://www.tunemymusic.com/transfer/{}-to-file", self.id),
        }
    }

    /// The name people know it by, and the words on its tile, in `lang`.
    fn said_in(&self, lang: Lang) -> (String, String) {
        if self.id == YANDEX_MUSIC {
            let name = Words::new(key!("imports.services.yandex_music")).render(lang);
            return (name.clone(), name);
        }
        (self.name.to_string(), self.tile.to_string())
    }
}

/// One service as the apps and pages read it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceView {
    pub id: &'static str,
    pub name: String,
    pub export_url: String,
    pub tile: String,
}

/// Where a person can bring their music from: every export service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportServices {
    pub services: Vec<ServiceView>,
}

impl ImportServices {
    /// Every service for a reader of `lang`: a Russian reader gets TuneMyMusic's Russian pages
    /// and Yandex Music right after Apple Music, where most of them keep their music.
    pub fn new(lang: Lang) -> Self {
        let mut order: Vec<&ExportService> = SERVICES.iter().collect();
        if lang == Lang::Ru
            && let Some(at) = order.iter().position(|service| service.id == YANDEX_MUSIC)
        {
            let yandex = order.remove(at);
            let after = order
                .iter()
                .position(|service| service.id == "apple-music")
                .map_or(0, |apple| apple + 1);
            order.insert(after, yandex);
        }
        ImportServices {
            services: order
                .into_iter()
                .map(|service| {
                    let (name, tile) = service.said_in(lang);
                    ServiceView {
                        id: service.id,
                        name,
                        export_url: service.export_url_in(lang),
                        tile,
                    }
                })
                .collect(),
        }
    }
}

impl Default for ImportServices {
    fn default() -> Self {
        Self::new(Lang::En)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_service_in_order_with_its_export_page() {
        let services = ImportServices::new(Lang::En);
        let ids: Vec<&str> = services.services.iter().map(|s| s.id).collect();
        assert_eq!(
            ids,
            [
                "spotify",
                "apple-music",
                "youtube-music",
                "amazon-music",
                "tidal",
                "deezer",
                "qobuz",
                "soundcloud",
                "pandora",
                "youtube",
                "yandex-music"
            ]
        );
        for service in &services.services {
            assert_eq!(
                service.export_url,
                format!("https://www.tunemymusic.com/transfer/{}-to-file", service.id)
            );
            assert!(!service.name.is_empty() && !service.tile.is_empty());
        }
    }

    #[test]
    fn the_answer_reads_as_the_contract_says() {
        let json = serde_json::to_value(ImportServices::new(Lang::En)).expect("json");
        assert_eq!(
            json["services"][1],
            serde_json::json!({
                "id": "apple-music",
                "name": "Apple Music",
                "exportUrl": "https://www.tunemymusic.com/transfer/apple-music-to-file",
                "tile": "Apple Music"
            })
        );
        assert_eq!(json.as_object().map(|o| o.len()), Some(1), "{json}");
    }

    #[test]
    fn yandex_music_comes_last_with_its_export_page() {
        let json = serde_json::to_value(ImportServices::new(Lang::En)).expect("json");
        assert_eq!(json["services"].as_array().map(Vec::len), Some(11), "{json}");
        assert_eq!(
            json["services"][10],
            serde_json::json!({
                "id": "yandex-music",
                "name": "Yandex Music",
                "exportUrl": "https://www.tunemymusic.com/transfer/yandex-music-to-file",
                "tile": "Yandex Music"
            })
        );
    }

    /// A Russian reader gets TuneMyMusic's Russian pages, Yandex Music by its Russian name and
    /// right after Apple Music; nothing else moves.
    /// Fails without: `tunemymusic.rs`.
    #[test]
    fn a_russian_reader_gets_russian_pages_and_yandex_music_third() {
        let services = ImportServices::new(Lang::Ru);
        let ids: Vec<&str> = services.services.iter().map(|s| s.id).collect();
        assert_eq!(
            ids,
            [
                "spotify",
                "apple-music",
                "yandex-music",
                "youtube-music",
                "amazon-music",
                "tidal",
                "deezer",
                "qobuz",
                "soundcloud",
                "pandora",
                "youtube"
            ]
        );
        for service in &services.services {
            assert_eq!(
                service.export_url,
                format!("https://www.tunemymusic.com/ru/transfer/{}-to-file", service.id)
            );
        }
        let json = serde_json::to_value(&services).expect("json");
        assert_eq!(
            json["services"][2],
            serde_json::json!({
                "id": "yandex-music",
                "name": "Яндекс Музыка",
                "exportUrl": "https://www.tunemymusic.com/ru/transfer/yandex-music-to-file",
                "tile": "Яндекс Музыка"
            })
        );
        assert_eq!(json["services"][1]["name"], "Apple Music");
    }
}
