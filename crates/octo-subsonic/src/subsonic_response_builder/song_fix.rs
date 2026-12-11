use std::collections::HashSet;

use indexmap::IndexMap;
use octo_core::json::dom::Node;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::{
    STATIONS_EXTENSION, SUBSONIC_NAMESPACE, SUBSONIC_VERSION, SubsonicReply, SubsonicResponseBuilder,
    dotnet_int_parse, envelope, json_shape_to_xml, node_int,
};
use crate::xml::{XElement, XNode};

pub const SONG_FIX_EXTENSION: &str = "octoSongFix";
pub const SONG_FIX_EXTENSION_VERSION: i32 = 1;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PutBackInfoWire {
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swapped_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub was_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub now_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MetadataPathsWire {
    pub can_lookup_tags: bool,
    pub can_swap_cover: bool,
    pub can_choose_lyrics: bool,
    pub can_open_manage: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SongFixSnapshotWire {
    pub fix_id: String,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mismatch: Option<String>,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_index: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_total: Option<usize>,
    pub reload_mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub put_back_available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SongFixOptionsWire {
    pub id: String,
    pub origin: String,
    pub can_replace: bool,
    pub can_request_fix: bool,
    pub can_edit_metadata: bool,
    pub can_pick_manually: bool,
    pub can_pick_stream_version: bool,
    pub can_open_manage: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role_reason: Option<String>,
    pub server_mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub put_back: Option<PutBackInfoWire>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_fix: Option<SongFixSnapshotWire>,
    pub metadata_paths: MetadataPathsWire,
}

fn put_back_value(info: &PutBackInfoWire) -> Value {
    let mut fields = Map::new();
    fields.insert("available".into(), json!(info.available));
    if let Some(action) = &info.action {
        fields.insert("action".into(), json!(action));
    }
    if let Some(swapped_at) = &info.swapped_at {
        fields.insert("swappedAt".into(), json!(swapped_at));
    }
    if let Some(was_summary) = &info.was_summary {
        fields.insert("wasSummary".into(), json!(was_summary));
    }
    if let Some(now_summary) = &info.now_summary {
        fields.insert("nowSummary".into(), json!(now_summary));
    }
    if let Some(summary) = &info.summary {
        fields.insert("summary".into(), json!(summary));
    }
    Value::Object(fields)
}

fn metadata_paths_value(paths: &MetadataPathsWire) -> Value {
    let mut fields = Map::new();
    fields.insert("canLookupTags".into(), json!(paths.can_lookup_tags));
    fields.insert("canSwapCover".into(), json!(paths.can_swap_cover));
    fields.insert("canChooseLyrics".into(), json!(paths.can_choose_lyrics));
    fields.insert("canOpenManage".into(), json!(paths.can_open_manage));
    Value::Object(fields)
}

fn snapshot_value(snapshot: &SongFixSnapshotWire) -> Value {
    let mut fields = Map::new();
    fields.insert("fixId".into(), json!(snapshot.fix_id));
    fields.insert("id".into(), json!(snapshot.id));
    if let Some(issue) = &snapshot.issue {
        fields.insert("issue".into(), json!(issue));
    }
    if let Some(mismatch) = &snapshot.mismatch {
        fields.insert("mismatch".into(), json!(mismatch));
    }
    fields.insert("state".into(), json!(snapshot.state));
    if let Some(stage_text) = &snapshot.stage_text {
        fields.insert("stageText".into(), json!(stage_text));
    }
    if let Some(candidate_index) = snapshot.candidate_index {
        fields.insert("candidateIndex".into(), json!(candidate_index));
    }
    if let Some(candidate_total) = snapshot.candidate_total {
        fields.insert("candidateTotal".into(), json!(candidate_total));
    }
    fields.insert("reloadMode".into(), json!(snapshot.reload_mode));
    if let Some(revision) = &snapshot.revision {
        fields.insert("revision".into(), json!(revision));
    }
    if let Some(detail) = &snapshot.detail {
        fields.insert("detail".into(), json!(detail));
    }
    fields.insert("putBackAvailable".into(), json!(snapshot.put_back_available));
    if let Some(search_id) = &snapshot.search_id {
        fields.insert("searchId".into(), json!(search_id));
    }
    Value::Object(fields)
}

fn options_value(options: &SongFixOptionsWire) -> Value {
    let mut fields = Map::new();
    fields.insert("id".into(), json!(options.id));
    fields.insert("origin".into(), json!(options.origin));
    fields.insert("canReplace".into(), json!(options.can_replace));
    fields.insert("canRequestFix".into(), json!(options.can_request_fix));
    fields.insert("canEditMetadata".into(), json!(options.can_edit_metadata));
    fields.insert("canPickManually".into(), json!(options.can_pick_manually));
    fields.insert(
        "canPickStreamVersion".into(),
        json!(options.can_pick_stream_version),
    );
    fields.insert("canOpenManage".into(), json!(options.can_open_manage));
    if let Some(role_reason) = &options.role_reason {
        fields.insert("roleReason".into(), json!(role_reason));
    }
    fields.insert("serverMode".into(), json!(options.server_mode));
    if let Some(put_back) = &options.put_back {
        fields.insert("putBack".into(), put_back_value(put_back));
    }
    if let Some(active_fix) = &options.active_fix {
        fields.insert("activeFix".into(), snapshot_value(active_fix));
    }
    fields.insert("metadataPaths".into(), metadata_paths_value(&options.metadata_paths));
    Value::Object(fields)
}

impl SubsonicResponseBuilder {
    pub fn create_song_fix_options_response(
        &self,
        format: &str,
        options: &SongFixOptionsWire,
    ) -> SubsonicReply {
        let value = options_value(options);
        if format.eq_ignore_ascii_case("json") {
            return self.create_json_response(json!({
                "status": "ok",
                "version": SUBSONIC_VERSION,
                "type": "octo",
                "openSubsonic": true,
                "songFixOptions": value,
            }));
        }
        SubsonicReply::xml(
            &envelope("ok")
                .attr("type", "octo")
                .attr("openSubsonic", "true")
                .child(json_shape_to_xml(
                    Some(SUBSONIC_NAMESPACE),
                    "songFixOptions",
                    &value,
                )),
        )
    }

    pub fn create_song_fix_response(
        &self,
        format: &str,
        snapshot: &SongFixSnapshotWire,
    ) -> SubsonicReply {
        let value = snapshot_value(snapshot);
        if format.eq_ignore_ascii_case("json") {
            return self.create_json_response(json!({
                "status": "ok",
                "version": SUBSONIC_VERSION,
                "type": "octo",
                "openSubsonic": true,
                "songFix": value,
            }));
        }
        SubsonicReply::xml(
            &envelope("ok")
                .attr("type", "octo")
                .attr("openSubsonic", "true")
                .child(json_shape_to_xml(
                    Some(SUBSONIC_NAMESPACE),
                    "songFix",
                    &value,
                )),
        )
    }
}

pub fn with_song_fix_extension(reply: SubsonicReply, format: &str) -> SubsonicReply {
    let merged = if format.eq_ignore_ascii_case("json") {
        insert_song_fix_json(&reply.body)
    } else {
        insert_song_fix_xml(&reply.body)
    };
    let Some(text) = merged else {
        return reply;
    };
    SubsonicReply {
        body: text.into_bytes(),
        ..reply
    }
}

fn insert_song_fix_json(upstream: &[u8]) -> Option<String> {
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
        let mut existing_index = None;
        let mut stations_index = None;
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
            if item_name == Some(SONG_FIX_EXTENSION) {
                existing_index = Some(index);
            } else if item_name == Some(STATIONS_EXTENSION) && stations_index.is_none() {
                stations_index = Some(index);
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
            .copied()
            .chain(std::iter::once(SONG_FIX_EXTENSION_VERSION))
            .filter(|v| *v > 0)
            .collect();
        all.sort_unstable();
        all.dedup();
        let as_nodes = || Node::Array(all.iter().map(|v| Node::Number(v.to_string())).collect());
        match existing {
            None => {
                let mut entry = IndexMap::new();
                entry.insert("name".to_string(), Node::String(SONG_FIX_EXTENSION.to_string()));
                entry.insert("versions".to_string(), as_nodes());
                let node = Node::Object(entry);
                if let Some(at) = stations_index {
                    list.insert(at, node);
                } else {
                    list.push(node);
                }
            }
            Some(index) if all.len() != have.len() => {
                if let Node::Object(fields) = &mut list[index] {
                    fields.insert("versions".to_string(), as_nodes());
                }
            }
            Some(_) => {}
        }
    }
    Some(root.to_json_string(false))
}

fn insert_song_fix_xml(upstream: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(upstream);
    let mut response = XElement::parse(&text).ok()?;
    if response.attribute("status") == Some("ok") {
        let ns = response.namespace.clone();
        let existing = response.content.iter().position(|node| {
            matches!(node, XNode::Element(e)
                if e.is(ns.as_deref(), "openSubsonicExtensions")
                    && e.attribute("name") == Some(SONG_FIX_EXTENSION))
        });
        match existing {
            None => {
                let stations_index = response.content.iter().position(|node| {
                    matches!(node, XNode::Element(e)
                        if e.is(ns.as_deref(), "openSubsonicExtensions")
                            && e.attribute("name") == Some(STATIONS_EXTENSION))
                });
                let element = XElement::in_namespace(ns.as_deref(), "openSubsonicExtensions")
                    .attr("name", SONG_FIX_EXTENSION)
                    .child(
                        XElement::in_namespace(ns.as_deref(), "versions")
                            .text(SONG_FIX_EXTENSION_VERSION.to_string()),
                    );
                if let Some(at) = stations_index {
                    response.content.insert(at, XNode::Element(element));
                } else {
                    response.push(element);
                }
            }
            Some(index) => {
                if let XNode::Element(existing_el) = &mut response.content[index] {
                    let have: HashSet<i32> = existing_el
                        .elements_named(ns.as_deref(), "versions")
                        .map(|version| dotnet_int_parse(&version.value()).unwrap_or(0))
                        .collect();
                    if !have.contains(&SONG_FIX_EXTENSION_VERSION) {
                        existing_el.push(
                            XElement::in_namespace(ns.as_deref(), "versions")
                                .text(SONG_FIX_EXTENSION_VERSION.to_string()),
                        );
                    }
                }
            }
        }
    }
    Some(response.to_xml_string())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use octo_core::settings::SubsonicSettings;
    use octo_core::soulseek::SoulseekRouting;
    use octo_core::soulseek::row_facts::{FactsWanted, RowFacts, ServeShape};

    use super::*;
    use crate::subsonic_response_builder::IdRegistry;

    struct DummyRegistry;

    impl IdRegistry for DummyRegistry {
        fn register(&self, _routing: SoulseekRouting) -> String {
            String::new()
        }

        fn row_facts(&self, _song_id: &str) -> RowFacts {
            RowFacts::default()
        }

        fn facts_wanted(&self, _song_id: &str, _wanted: FactsWanted) {}

        fn outside_listed(&self, _song_id: &str) {}

        fn serve_shape(&self) -> ServeShape {
            ServeShape::Full
        }

        fn album_shape(&self) -> ServeShape {
            ServeShape::Full
        }
    }

    fn builder() -> SubsonicResponseBuilder {
        SubsonicResponseBuilder::new(Arc::new(DummyRegistry), &SubsonicSettings::default())
    }

    #[test]
    fn song_fix_options_and_snapshot_render_json_and_xml() {
        let options = SongFixOptionsWire {
            id: "tr-42".into(),
            origin: "library".into(),
            can_replace: true,
            can_request_fix: false,
            can_edit_metadata: true,
            can_pick_manually: true,
            can_pick_stream_version: false,
            can_open_manage: true,
            role_reason: None,
            server_mode: "octo".into(),
            put_back: Some(PutBackInfoWire {
                available: true,
                action: Some("upgrade".into()),
                swapped_at: Some("2026-12-10T18:30:00Z".into()),
                was_summary: Some("MP3 320 kbps".into()),
                now_summary: Some("FLAC 16-bit 44.1 kHz".into()),
                summary: Some("Restore MP3 320 kbps".into()),
            }),
            active_fix: Some(SongFixSnapshotWire {
                fix_id: "fx-7".into(),
                id: "tr-42".into(),
                issue: Some("instrumental".into()),
                mismatch: None,
                state: "checking".into(),
                stage_text: Some("Checking copy 2 of 4".into()),
                candidate_index: Some(2),
                candidate_total: Some(4),
                reload_mode: "restart".into(),
                revision: Some("11".into()),
                detail: None,
                put_back_available: true,
                search_id: None,
            }),
            metadata_paths: MetadataPathsWire {
                can_lookup_tags: true,
                can_swap_cover: true,
                can_choose_lyrics: true,
                can_open_manage: true,
            },
        };

        let json_reply = builder().create_song_fix_options_response("json", &options);
        let parsed: Value = serde_json::from_str(&json_reply.text()).expect("valid json");
        let opts = &parsed["subsonic-response"]["songFixOptions"];
        assert_eq!(opts["id"], "tr-42");
        assert_eq!(opts["origin"], "library");
        assert_eq!(opts["canReplace"], true);
        assert_eq!(opts["canOpenManage"], true);
        assert_eq!(opts["serverMode"], "octo");
        assert_eq!(opts["putBack"]["available"], true);
        assert_eq!(opts["putBack"]["wasSummary"], "MP3 320 kbps");
        assert_eq!(opts["activeFix"]["fixId"], "fx-7");
        assert_eq!(opts["activeFix"]["candidateIndex"], 2);
        assert_eq!(opts["activeFix"]["candidateTotal"], 4);
        assert_eq!(opts["metadataPaths"]["canChooseLyrics"], true);

        let xml_reply = builder().create_song_fix_options_response("xml", &options);
        let xml_root = XElement::parse(&xml_reply.text()).expect("valid xml");
        let xml_opts = xml_root
            .elements()
            .find(|e| e.name == "songFixOptions")
            .expect("songFixOptions element");
        assert_eq!(xml_opts.attribute("id"), Some("tr-42"));
        assert_eq!(xml_opts.attribute("origin"), Some("library"));
        assert_eq!(xml_opts.attribute("serverMode"), Some("octo"));
        assert!(xml_opts.elements().any(|e| e.name == "putBack"));
        assert!(xml_opts.elements().any(|e| e.name == "activeFix"));
        assert!(xml_opts.elements().any(|e| e.name == "metadataPaths"));

        let snap = SongFixSnapshotWire {
            fix_id: "fx-14".into(),
            id: "tr-42".into(),
            issue: Some("wrongVersion".into()),
            mismatch: Some("clean".into()),
            state: "manualPick".into(),
            stage_text: None,
            candidate_index: None,
            candidate_total: None,
            reload_mode: "none".into(),
            revision: None,
            detail: None,
            put_back_available: false,
            search_id: Some("srch-88".into()),
        };
        let snap_json = builder().create_song_fix_response("json", &snap);
        let snap_val: Value = serde_json::from_str(&snap_json.text()).expect("valid json");
        assert_eq!(snap_val["subsonic-response"]["songFix"]["fixId"], "fx-14");
        assert_eq!(snap_val["subsonic-response"]["songFix"]["mismatch"], "clean");
        assert_eq!(snap_val["subsonic-response"]["songFix"]["searchId"], "srch-88");

        let snap_xml = builder().create_song_fix_response("xml", &snap);
        let snap_root = XElement::parse(&snap_xml.text()).expect("valid xml");
        let xml_fix = snap_root
            .elements()
            .find(|e| e.name == "songFix")
            .expect("songFix element");
        assert_eq!(xml_fix.attribute("fixId"), Some("fx-14"));
        assert_eq!(xml_fix.attribute("searchId"), Some("srch-88"));
    }

    #[test]
    fn with_song_fix_extension_adds_v1_and_keeps_stations_last() {
        let base_json = builder().merge_open_subsonic_extensions_with(
            "json", None, None, true, true, true, true, true, true, false, false,
        );
        let merged_json = with_song_fix_extension(base_json, "json");
        let parsed: Value = serde_json::from_str(&merged_json.text()).expect("valid json");
        let names: Vec<String> = parsed["subsonic-response"]["openSubsonicExtensions"]
            .as_array()
            .expect("array")
            .iter()
            .map(|e| e["name"].as_str().expect("name").to_string())
            .collect();
        assert!(names.contains(&SONG_FIX_EXTENSION.to_string()));
        assert_eq!(names.last().map(String::as_str), Some(STATIONS_EXTENSION));

        let base_xml = builder().merge_open_subsonic_extensions_with(
            "xml", None, None, true, true, true, true, true, true, false, false,
        );
        let merged_xml = with_song_fix_extension(base_xml, "xml");
        let root = XElement::parse(&merged_xml.text()).expect("valid xml");
        let xml_names: Vec<&str> = root
            .elements()
            .filter(|e| e.name == "openSubsonicExtensions")
            .filter_map(|e| e.attribute("name"))
            .collect();
        assert!(xml_names.contains(&SONG_FIX_EXTENSION));
        assert_eq!(xml_names.last().copied(), Some(STATIONS_EXTENSION));
    }
}
