//! A member's request for a copy of a song (or an album, a better copy, an import list, or a
//! family playlist addition), as `family-requests.json` keeps it, and the weekly quota.

use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::abilities::RequestQuality;
use super::failure::FailureFacts;
use crate::common::dotnet::eq_ignore_case;
use crate::i18n::Lang;
use crate::i18n::words::Words;
use crate::json::datetime;
use crate::key;

/// What is being asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RequestKind {
    Song,
    Album,
    /// A better copy of a shared-library song.
    Upgrade,
    /// One import list's missing songs.
    Import,
    /// An addition to a family playlist that needs approval.
    PlaylistAdd,
    Fix,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FixRequestSpec {
    pub issue: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mismatch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub song_id: Option<String>,
}

/// Where a request has got to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RequestState {
    Pending,
    Approved,
    Declined,
    Cancelled,
    Done,
    Failed,
}

/// How a `Done` request was met.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RequestOutcome {
    /// Octo downloaded a copy.
    Downloaded,
    /// The song was already in the shared library.
    AlreadyShared,
    /// Another member already had it on disk; Octo linked it (no download, no new disk).
    AddedFromFamily,
}

/// One request, as `family-requests.json` keeps it (PascalCase like every Octo state file).
/// [`FamilyRequest::api_json`] gives the `octoFamily` shape.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct FamilyRequest {
    pub id: String,
    pub username: String,
    pub kind: RequestKind,
    /// An outside id (`ext-...`), a library song id for `Upgrade`, an import list id for
    /// `Import`, or `playlist:<id>:<entry>` for `PlaylistAdd`.
    pub target: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub album: String,
    #[serde(default)]
    pub cover_art: String,
    pub quality: RequestQuality,
    pub state: RequestState,
    #[serde(with = "datetime::utc")]
    pub created: DateTime<Utc>,
    #[serde(default)]
    pub decided_by: Option<String>,
    #[serde(default, with = "datetime::utc_option")]
    pub decided: Option<DateTime<Utc>>,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub library_song_id: Option<String>,
    /// Why it failed: `Failure` in English for older Octos, with `FailureKind` and
    /// `FailureArgs` beside it.
    #[serde(flatten, default)]
    pub failure: Option<FailureFacts>,
    #[serde(default)]
    pub outcome: Option<RequestOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix: Option<FixRequestSpec>,
    /// The numbers behind the title of an ask for every import list, shown in words as
    /// `titleWords`; the title itself stays as it was written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_facts: Option<TitleFacts>,
}

/// How many songs from how many lists an ask for every import list covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct TitleFacts {
    pub songs: u64,
    pub lists: u64,
}

impl TitleFacts {
    /// The title in words: the songs agree with the sentence, the lists follow a label.
    pub fn words(&self) -> Words {
        Words::plural(key!("family.request.all_lists_title"), self.songs).arg("lists", self.lists)
    }
}

impl FamilyRequest {
    /// The request as `getFamilyRequests` and `/api/family/*` answer it, its words in `lang`:
    /// `failure`, and `titleWords` for an ask for every import list. `title` is data, as written.
    pub fn api_json(&self, display_name: &str, lang: Lang) -> Value {
        let mut value = json!({
            "id": self.id,
            "username": self.username,
            "displayName": display_name,
            "kind": self.kind,
            "target": self.target,
            "title": self.title,
            "artist": self.artist,
            "album": self.album,
            "coverArt": self.cover_art,
            "quality": self.quality,
            "state": self.state,
            "created": datetime::format_utc(&self.created),
            "decided": self.decided.as_ref().map(datetime::format_utc),
            "decidedBy": self.decided_by,
            "note": self.note,
            "failure": self.failure.as_ref().map(|failure| failure.render(lang)),
            "librarySongId": self.library_song_id,
            "outcome": self.outcome,
        });
        if let Value::Object(map) = &mut value {
            if let Some(fix) = &self.fix {
                map.insert("fix".to_string(), json!(fix));
            }
            if let Some(facts) = &self.title_facts {
                map.insert("titleWords".to_string(), json!(facts.words().render(lang)));
            }
        }
        value
    }

    /// Whether this request takes one of the member's weekly slots: asked for in the last 7
    /// days, not declined, cancelled or failed, and not met without a download (a song that
    /// was already shared, or linked from another member's copy), and not a playlist addition.
    pub fn counts_toward_quota(&self, now: DateTime<Utc>) -> bool {
        let live = matches!(
            self.state,
            RequestState::Pending | RequestState::Approved | RequestState::Done
        );
        let free = matches!(
            self.outcome,
            Some(RequestOutcome::AlreadyShared | RequestOutcome::AddedFromFamily)
        );
        let copy = !matches!(self.kind, RequestKind::PlaylistAdd | RequestKind::Fix);
        live && !free && copy && self.created > now - TimeDelta::days(7) && self.created <= now
    }
}

/// How many of `user`'s weekly request slots are in use at `now` (names compared ignoring
/// case).
pub fn quota_used(requests: &[FamilyRequest], user: &str, now: DateTime<Utc>) -> u32 {
    requests
        .iter()
        .filter(|r| eq_ignore_case(&r.username, user) && r.counts_toward_quota(now))
        .count() as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 10, 20, 18, 0, 0).unwrap()
    }

    fn request(user: &str, state: RequestState, days_ago: i64) -> FamilyRequest {
        FamilyRequest {
            id: format!("r_{user}_{days_ago}"),
            username: user.to_string(),
            kind: RequestKind::Song,
            target: "ext-deezer-song-1".into(),
            title: "Song".into(),
            artist: "Artist".into(),
            album: "Album".into(),
            cover_art: String::new(),
            quality: RequestQuality::Flac,
            state,
            created: now() - TimeDelta::days(days_ago),
            decided_by: None,
            decided: None,
            note: String::new(),
            library_song_id: None,
            failure: None,
            outcome: None,
            fix: None,
            title_facts: None,
        }
    }

    #[test]
    fn declined_and_cancelled_do_not_count() {
        let requests = [
            request("alex", RequestState::Pending, 1),
            request("alex", RequestState::Approved, 1),
            request("alex", RequestState::Done, 1),
            request("alex", RequestState::Declined, 1),
            request("alex", RequestState::Cancelled, 1),
            request("alex", RequestState::Failed, 1),
        ];
        assert_eq!(quota_used(&requests, "alex", now()), 3);
    }

    #[test]
    fn older_than_a_week_does_not_count() {
        let requests = [
            request("alex", RequestState::Done, 6),
            request("alex", RequestState::Done, 7),
            request("alex", RequestState::Pending, 30),
        ];
        assert_eq!(quota_used(&requests, "alex", now()), 1);
    }

    #[test]
    fn other_members_do_not_count() {
        let requests = [
            request("alex", RequestState::Pending, 0),
            request("ALEX", RequestState::Pending, 0),
            request("sam", RequestState::Pending, 0),
        ];
        assert_eq!(quota_used(&requests, "Alex", now()), 2);
        assert_eq!(quota_used(&requests, "sam", now()), 1);
        assert_eq!(quota_used(&requests, "nobody", now()), 0);
    }

    #[test]
    fn songs_met_without_a_download_do_not_count() {
        let mut shared = request("alex", RequestState::Done, 0);
        shared.outcome = Some(RequestOutcome::AlreadyShared);
        let mut linked = request("alex", RequestState::Done, 0);
        linked.outcome = Some(RequestOutcome::AddedFromFamily);
        let mut downloaded = request("alex", RequestState::Done, 0);
        downloaded.outcome = Some(RequestOutcome::Downloaded);
        assert_eq!(quota_used(&[shared, linked, downloaded], "alex", now()), 1);
    }

    #[test]
    fn store_and_api_shapes() {
        let mut r = request("alex", RequestState::Done, 0);
        r.outcome = Some(RequestOutcome::AddedFromFamily);
        r.library_song_id = Some("nd1".into());
        let stored = serde_json::to_value(&r).expect("serializes");
        assert_eq!(stored["Kind"], "Song");
        assert_eq!(stored["Outcome"], "AddedFromFamily");
        assert_eq!(stored["Created"], "2026-10-20T18:00:00Z");
        let back: FamilyRequest = serde_json::from_value(stored).expect("reads back");
        assert_eq!(back, r);

        let api = r.api_json("Alex", Lang::En);
        assert_eq!(api["displayName"], "Alex");
        assert_eq!(api["outcome"], "AddedFromFamily");
        assert_eq!(api["librarySongId"], "nd1");
        assert_eq!(api["decided"], Value::Null);
        let keys: Vec<&str> = api
            .as_object()
            .expect("object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            [
                "id",
                "username",
                "displayName",
                "kind",
                "target",
                "title",
                "artist",
                "album",
                "coverArt",
                "quality",
                "state",
                "created",
                "decided",
                "decidedBy",
                "note",
                "failure",
                "librarySongId",
                "outcome"
            ]
        );
    }

    #[test]
    fn fix_requests_do_not_count_toward_quota() {
        let mut fix_req = request("alex", RequestState::Pending, 0);
        fix_req.kind = RequestKind::Fix;
        let mut fix_done = request("alex", RequestState::Done, 0);
        fix_done.kind = RequestKind::Fix;
        let song_req = request("alex", RequestState::Pending, 0);
        assert!(!fix_req.counts_toward_quota(now()));
        assert!(!fix_done.counts_toward_quota(now()));
        assert_eq!(quota_used(&[fix_req, fix_done, song_req], "alex", now()), 1);
    }

    #[test]
    fn fix_request_round_trips_and_serializes_api_json() {
        let mut r = request("alex", RequestState::Pending, 0);
        r.kind = RequestKind::Fix;
        r.target = "song-42".into();
        r.fix = Some(FixRequestSpec {
            issue: "wrongVersion".into(),
            mismatch: Some("clean".into()),
            song_id: Some("song-42".into()),
        });

        let stored = serde_json::to_value(&r).expect("serializes");
        assert_eq!(stored["Kind"], "Fix");
        assert_eq!(stored["Fix"]["issue"], "wrongVersion");
        assert_eq!(stored["Fix"]["mismatch"], "clean");
        assert_eq!(stored["Fix"]["songId"], "song-42");
        let back: FamilyRequest = serde_json::from_value(stored).expect("reads back");
        assert_eq!(back, r);

        let api = r.api_json("Alex", Lang::En);
        assert_eq!(api["kind"], "Fix");
        assert_eq!(api["fix"]["issue"], "wrongVersion");
        assert_eq!(api["fix"]["mismatch"], "clean");
        assert_eq!(api["fix"]["songId"], "song-42");

        let legacy_stored = serde_json::to_value(request("alex", RequestState::Pending, 0)).expect("legacy");
        assert!(legacy_stored.get("Fix").is_none());
        let legacy_back: FamilyRequest = serde_json::from_value(legacy_stored).expect("reads legacy");
        assert_eq!(legacy_back.fix, None);
    }
}
