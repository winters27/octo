//! The `artistInfo` (`getArtistInfo`) and `artistInfo2` (`getArtistInfo2`) answers, in
//! Navidrome's shape: `biography`, `musicBrainzId`, `lastFmUrl` and the three picture links,
//! each left out when empty, then the similar artists. A similar artist the library does not
//! have (asked for with `includeNotPresent`) carries id `-1`.

use bytes::Bytes;
use octo_subsonic::subsonic_response_builder::{SUBSONIC_NAMESPACE, SUBSONIC_VERSION};
use octo_subsonic::xml::XElement;
use serde_json::{Map, Value, json};

use crate::controllers::subsonic::accounts::{OCTO_SUBSONIC_SERVER_VERSION, OCTO_SUBSONIC_TYPE};
use crate::services::library_server::query::ArtistItem;
use crate::services::library_server::response::{RenderedReply, WireFormat};

/// The id Navidrome gives a similar artist the library does not have.
pub const NOT_PRESENT_ID: &str = "-1";

/// One similar artist of the answer.
#[derive(Debug, Clone)]
pub enum SimilarView {
    InLibrary(ArtistItem),
    NotPresent(String),
}

/// What the answer holds.
#[derive(Debug, Clone, Default)]
pub struct InfoView {
    pub biography: String,
    pub mbid: String,
    pub link: String,
    pub images: Vec<(&'static str, String)>,
    pub similar: Vec<SimilarView>,
}

impl InfoView {
    fn fields(&self) -> Vec<(&str, &str)> {
        let mut fields = vec![
            ("biography", self.biography.as_str()),
            ("musicBrainzId", self.mbid.as_str()),
            ("lastFmUrl", self.link.as_str()),
        ];
        fields.extend(self.images.iter().map(|(name, url)| (*name, url.as_str())));
        fields.retain(|(_, value)| !value.is_empty());
        fields
    }
}

/// The answer under `key` (`artistInfo` or `artistInfo2`).
pub fn render(fmt: &WireFormat, key: &str, view: &InfoView) -> RenderedReply {
    let v2 = key == "artistInfo2";
    match fmt {
        WireFormat::Xml => {
            let mut element = XElement::in_namespace(Some(SUBSONIC_NAMESPACE), key);
            for (name, value) in view.fields() {
                element.push(XElement::in_namespace(Some(SUBSONIC_NAMESPACE), name).text(value));
            }
            for similar in &view.similar {
                element.push(similar_xml(similar, v2));
            }
            let root = XElement::ns(SUBSONIC_NAMESPACE, "subsonic-response")
                .attr("status", "ok")
                .attr("version", SUBSONIC_VERSION)
                .attr("type", OCTO_SUBSONIC_TYPE)
                .attr("serverVersion", OCTO_SUBSONIC_SERVER_VERSION)
                .attr("openSubsonic", "true")
                .child(element);
            RenderedReply {
                body: Bytes::from(root.to_xml_string()),
                content_type: "application/xml; charset=utf-8".to_string(),
            }
        }
        WireFormat::Json | WireFormat::Jsonp(_) => {
            let mut object: Map<String, Value> = view
                .fields()
                .into_iter()
                .map(|(name, value)| (name.to_string(), Value::String(value.to_string())))
                .collect();
            if !view.similar.is_empty() {
                let similar = view.similar.iter().map(|s| similar_json(s, v2)).collect();
                object.insert("similarArtist".into(), Value::Array(similar));
            }
            let mut root = Map::new();
            root.insert("status".into(), "ok".into());
            root.insert("version".into(), SUBSONIC_VERSION.into());
            root.insert("type".into(), OCTO_SUBSONIC_TYPE.into());
            root.insert("serverVersion".into(), OCTO_SUBSONIC_SERVER_VERSION.into());
            root.insert("openSubsonic".into(), true.into());
            root.insert(key.into(), Value::Object(object));
            let text = json!({ "subsonic-response": Value::Object(root) }).to_string();
            match fmt {
                WireFormat::Jsonp(callback) => RenderedReply {
                    body: Bytes::from(format!("{callback}({text});")),
                    content_type: "application/javascript; charset=utf-8".to_string(),
                },
                _ => RenderedReply {
                    body: Bytes::from(text),
                    content_type: "application/json; charset=utf-8".to_string(),
                },
            }
        }
    }
}

/// The attributes of a similar artist, in order: Navidrome's `Artist` for `artistInfo`, its
/// `ArtistID3` for `artistInfo2`.
fn similar_fields(similar: &SimilarView, v2: bool) -> Vec<(&'static str, Value)> {
    match similar {
        SimilarView::NotPresent(name) => {
            let mut fields = vec![("id", json!(NOT_PRESENT_ID)), ("name", json!(name))];
            if v2 {
                fields.push(("albumCount", json!(0)));
            }
            fields
        }
        SimilarView::InLibrary(artist) => {
            let mut fields = vec![
                ("id", json!(artist.id)),
                ("name", json!(artist.name)),
                ("coverArt", json!(artist.cover_art)),
            ];
            if v2 {
                fields.push(("albumCount", json!(artist.album_count)));
            }
            if let Some(starred) = artist.starred.as_deref() {
                fields.push(("starred", json!(starred)));
            }
            if artist.user_rating > 0 {
                fields.push(("userRating", json!(artist.user_rating)));
            }
            if v2 {
                if !artist.sort_name.is_empty() {
                    fields.push(("sortName", json!(artist.sort_name)));
                }
                if !artist.mbz_artist_id.is_empty() {
                    fields.push(("musicBrainzId", json!(artist.mbz_artist_id)));
                }
                if artist.play_count > 0 {
                    fields.push(("playCount", json!(artist.play_count)));
                }
                if let Some(played) = artist.played.as_deref() {
                    fields.push(("played", json!(played)));
                }
            }
            fields
        }
    }
}

fn similar_json(similar: &SimilarView, v2: bool) -> Value {
    Value::Object(
        similar_fields(similar, v2)
            .into_iter()
            .map(|(name, value)| (name.to_string(), value))
            .collect(),
    )
}

fn similar_xml(similar: &SimilarView, v2: bool) -> XElement {
    let mut element = XElement::in_namespace(Some(SUBSONIC_NAMESPACE), "similarArtist");
    for (name, value) in similar_fields(similar, v2) {
        let text = match value {
            Value::String(text) => text,
            other => other.to_string(),
        };
        element.set_attr(name, text);
    }
    element
}
