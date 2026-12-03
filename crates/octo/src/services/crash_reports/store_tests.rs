#![allow(clippy::string_slice)]

use std::path::PathBuf;
use std::sync::Arc;

use chrono::{DateTime, Duration, TimeZone, Utc};
use octo_core::common::Clock;
use parking_lot::Mutex;
use tempfile::TempDir;

use super::model::{IssueLink, Limits, NewReport, RemovedGroup, UploadOutcome, parse_upload, prepare_upload};
use super::store::{CrashStore, IssueChange, StoreError};

const SIG_A: &str = "aaaaaaaaaaaaaaaa";
const SIG_B: &str = "bbbbbbbbbbbbbbbb";
const SIG_C: &str = "cccccccccccccccc";

struct Harness {
    dir: TempDir,
    now: Arc<Mutex<DateTime<Utc>>>,
    store: CrashStore,
}

fn start() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 3, 12, 0, 0)
        .single()
        .expect("a time")
}

impl Harness {
    fn new() -> Harness {
        Harness::with_limits(Limits::standard())
    }

    fn with_limits(limits: Limits) -> Harness {
        let dir = TempDir::new().expect("a temp folder");
        let now = Arc::new(Mutex::new(start()));
        let store = CrashStore::open_with(dir.path().join("crash-reports"), clock(&now), limits);
        Harness { dir, now, store }
    }

    fn folder(&self) -> PathBuf {
        self.dir.path().join("crash-reports")
    }

    fn text_file(&self, id: &str) -> PathBuf {
        self.folder().join("texts").join(format!("{id}.txt"))
    }

    fn advance(&self, by: Duration) {
        let mut now = self.now.lock();
        *now += by;
    }

    fn now_ms(&self) -> i64 {
        self.now.lock().timestamp_millis()
    }

    fn reopen(&self, limits: Limits) -> CrashStore {
        CrashStore::open_with(self.folder(), clock(&self.now), limits)
    }
}

fn clock(now: &Arc<Mutex<DateTime<Utc>>>) -> Clock {
    let now = Arc::clone(now);
    Clock::new(move || *now.lock())
}

fn id_of(n: u32) -> String {
    format!("00000000-0000-4000-8000-{n:012}")
}

fn report(n: u32, signature: &str, user: &str) -> NewReport {
    NewReport {
        id: id_of(n),
        platform: "android".into(),
        os: None,
        app_version: "1.14.0".into(),
        build: "1140".into(),
        system: "Android 15, Pixel 8".into(),
        kind: "crash".into(),
        happened_at: "2026-12-03T11:00:00Z".into(),
        signature: signature.into(),
        title: format!("Android 1.14.0: Boom {signature}"),
        problem: "Boom".into(),
        place: "Player.start".into(),
        message: Some("boom".into()),
        top: vec!["at a.b.C.d".into()],
        details: format!("Crash:\nreport {n}\n"),
        user: user.into(),
    }
}

fn limits(f: impl FnOnce(&mut Limits)) -> Limits {
    let mut limits = Limits::standard();
    f(&mut limits);
    limits
}

fn stored(count: u64) -> UploadOutcome {
    UploadOutcome::Stored { count }
}

fn signatures(store: &CrashStore) -> Vec<String> {
    store
        .list()
        .expect("a list")
        .groups
        .into_iter()
        .map(|group| group.group.signature)
        .collect()
}

#[test]
fn crash_reports_first_upload_creates_store() {
    let h = Harness::new();
    assert!(!h.folder().exists());
    assert_eq!(h.store.list().expect("a list").groups.len(), 0);
    assert!(!h.folder().exists(), "reading creates nothing");
    assert_eq!(h.store.upload(&report(1, SIG_A, "alex")), Ok(stored(1)));
    assert!(h.folder().join("index.json").is_file());
    assert_eq!(
        std::fs::read_to_string(h.text_file(&id_of(1))).expect("the text"),
        "Crash:\nreport 1\n"
    );
    assert_eq!(h.store.saves(), 1);
    let list = h.store.list().expect("a list");
    assert_eq!(list.groups.len(), 1);
    assert_eq!(list.new, 1);
    assert!(list.groups[0].new);
    assert_eq!(list.server_time, h.now_ms());
    assert_eq!(list.limits.max_groups, 100);
    assert_eq!(list.limits.texts_per_group, 5);
    assert_eq!(list.limits.max_age_days, 90);
    let reopened = h.reopen(Limits::standard());
    assert_eq!(signatures(&reopened), vec![SIG_A.to_string()]);
}

#[test]
fn crash_reports_new_report_groups_by_signature() {
    let h = Harness::new();
    assert_eq!(h.store.upload(&report(1, SIG_A, "alex")), Ok(stored(1)));
    h.advance(Duration::minutes(1));
    let mut second = report(2, SIG_A, "sam");
    second.app_version = "1.14.1".into();
    assert_eq!(h.store.upload(&second), Ok(stored(2)));
    h.advance(Duration::minutes(1));
    assert_eq!(h.store.upload(&report(3, SIG_B, "alex")), Ok(stored(1)));
    assert_eq!(signatures(&h.store), vec![SIG_B.to_string(), SIG_A.to_string()]);
    let detail = h.store.detail(SIG_A).expect("a read").expect("a group");
    assert_eq!(detail.group.count, 2);
    assert_eq!(detail.group.reports.len(), 2);
    assert_eq!(detail.group.reports[0].id, id_of(2));
    assert_eq!(
        detail.group.versions,
        vec!["1.14.1".to_string(), "1.14.0".to_string()]
    );
    assert_eq!(detail.group.people, vec!["sam".to_string(), "alex".to_string()]);
    assert!(detail.group.first_seen < detail.group.last_seen);
}

#[test]
fn crash_reports_repeat_id_counts_once() {
    let h = Harness::new();
    assert_eq!(h.store.upload(&report(1, SIG_A, "alex")), Ok(stored(1)));
    assert_eq!(
        h.store.upload(&report(1, SIG_A, "alex")),
        Ok(UploadOutcome::Duplicate { count: 1 })
    );
    assert_eq!(h.store.saves(), 1, "a duplicate saves nothing");
    let body = |id: &str| {
        let json = serde_json::json!({
            "schema": 1, "id": id, "platform": "android", "os": null, "appVersion": "1.14.0",
            "build": "1140", "system": "Pixel", "kind": "crash", "happenedAt": "2026-12-03T11:00:00Z",
            "signature": SIG_A, "title": "t", "problem": "p", "place": "q", "message": null,
            "top": [], "details": "d"
        });
        parse_upload(json.to_string().as_bytes()).expect("a body")
    };
    let first_id = id_of(1);
    for form in [
        first_id.to_uppercase(),
        format!("{{{first_id}}}"),
        first_id.replace('-', ""),
    ] {
        let prepared = prepare_upload(body(&form), "alex", &|text: &str| text.to_string()).expect("a report");
        assert_eq!(prepared.id, first_id);
        assert_eq!(
            h.store.upload(&prepared),
            Ok(UploadOutcome::Duplicate { count: 1 }),
            "{form}"
        );
    }
    assert_eq!(
        h.store
            .detail(SIG_A)
            .expect("a read")
            .expect("a group")
            .group
            .count,
        1
    );
    let counted = UploadOutcome::Duplicate { count: 1 };
    assert_eq!(
        (counted.status(), counted.body()),
        (
            200,
            "{\"stored\":false,\"duplicate\":true,\"count\":1}".to_string()
        )
    );
    assert_eq!(
        stored(2).body(),
        "{\"stored\":true,\"duplicate\":false,\"count\":2}"
    );
    assert_eq!(
        UploadOutcome::Counted { count: 5 }.body(),
        "{\"stored\":false,\"duplicate\":false,\"count\":5}"
    );
}

#[test]
fn crash_reports_per_person_limit_known_signature_counts() {
    let h = Harness::with_limits(limits(|l| l.person_per_window = 3));
    for n in 1..=3 {
        assert_eq!(
            h.store.upload(&report(n, SIG_A, "Alex")),
            Ok(stored(u64::from(n)))
        );
    }
    assert_eq!(
        h.store.upload(&report(4, SIG_A, "alex")),
        Ok(UploadOutcome::Counted { count: 4 })
    );
    let detail = h.store.detail(SIG_A).expect("a read").expect("a group");
    assert_eq!(detail.group.count, 4);
    assert_eq!(detail.group.reports.len(), 3);
    assert!(!h.text_file(&id_of(4)).exists(), "a counted report keeps no text");
    assert_eq!(
        h.store.upload(&report(4, SIG_A, "alex")),
        Ok(UploadOutcome::Duplicate { count: 4 })
    );
    assert_eq!(h.store.upload(&report(5, SIG_A, "bob")), Ok(stored(5)));
}

#[test]
fn crash_reports_per_person_limit_unknown_signature_gets_429_and_records_nothing() {
    let h = Harness::with_limits(limits(|l| l.person_per_window = 2));
    assert_eq!(h.store.upload(&report(1, SIG_A, "alex")), Ok(stored(1)));
    assert_eq!(h.store.upload(&report(2, SIG_A, "alex")), Ok(stored(2)));
    let saves = h.store.saves();
    let outcome = h.store.upload(&report(3, SIG_B, "alex")).expect("an answer");
    assert_eq!(outcome, UploadOutcome::Limited { retry_after: 86_400 });
    assert_eq!(outcome.status(), 429);
    assert_eq!(outcome.body(), "{\"retryAfter\":86400}");
    assert_eq!(h.store.saves(), saves);
    assert_eq!(signatures(&h.store), vec![SIG_A.to_string()]);
    assert!(!h.text_file(&id_of(3)).exists());
    assert!(
        !h.store
            .read(|index, _| index.knows_id(&id_of(3)))
            .expect("a read")
    );
    h.advance(Duration::hours(25));
    assert_eq!(
        h.store.upload(&report(3, SIG_B, "alex")),
        Ok(stored(1)),
        "the same id is accepted later"
    );
}

#[test]
fn crash_reports_per_person_limit_retry_after_the_window_is_stored() {
    let h = Harness::with_limits(limits(|l| l.person_per_window = 2));
    assert_eq!(h.store.upload(&report(1, SIG_A, "alex")), Ok(stored(1)));
    h.advance(Duration::hours(1));
    assert_eq!(h.store.upload(&report(2, SIG_A, "alex")), Ok(stored(2)));
    h.advance(Duration::hours(1));
    assert_eq!(
        h.store.upload(&report(3, SIG_B, "alex")),
        Ok(UploadOutcome::Limited {
            retry_after: 22 * 3_600
        })
    );
    h.advance(Duration::hours(22) - Duration::seconds(1));
    assert_eq!(
        h.store.upload(&report(3, SIG_B, "alex")),
        Ok(UploadOutcome::Limited { retry_after: 1 })
    );
    h.advance(Duration::seconds(1));
    assert_eq!(h.store.upload(&report(3, SIG_B, "alex")), Ok(stored(1)));
    let times = h
        .store
        .read(|index, _| index.per_user.get("alex").cloned().unwrap_or_default())
        .expect("a read");
    assert_eq!(times.len(), 2);
    let reopened = h.reopen(limits(|l| l.person_per_window = 2));
    let kept = reopened
        .read(|index, _| index.per_user.get("alex").cloned().unwrap_or_default())
        .expect("a read");
    assert_eq!(kept, times, "the window survives a restart");
}

#[test]
fn crash_reports_limits_evict_oldest() {
    let h = Harness::with_limits(limits(|l| l.max_groups = 2));
    for (n, signature) in [(1, SIG_A), (2, SIG_B), (3, SIG_C)] {
        assert_eq!(h.store.upload(&report(n, signature, "alex")), Ok(stored(1)));
        h.advance(Duration::minutes(1));
    }
    assert_eq!(signatures(&h.store), vec![SIG_C.to_string(), SIG_B.to_string()]);
    assert!(!h.text_file(&id_of(1)).exists());
    assert!(h.text_file(&id_of(2)).exists());

    let h = Harness::with_limits(limits(|l| l.texts_per_group = 2));
    for n in 1..=3 {
        assert_eq!(
            h.store.upload(&report(n, SIG_A, "alex")),
            Ok(stored(u64::from(n)))
        );
        h.advance(Duration::minutes(1));
    }
    let detail = h.store.detail(SIG_A).expect("a read").expect("a group");
    assert_eq!(detail.group.count, 3);
    let ids: Vec<&str> = detail.group.reports.iter().map(|row| row.id.as_str()).collect();
    assert_eq!(ids, vec![id_of(3), id_of(2)]);
    assert!(!h.text_file(&id_of(1)).exists());

    let h = Harness::with_limits(limits(|l| l.max_text_bytes = 30));
    let mut a = report(1, SIG_A, "alex");
    a.details = "a".repeat(20);
    let mut b = report(2, SIG_B, "alex");
    b.details = "b".repeat(20);
    assert_eq!(h.store.upload(&a), Ok(stored(1)));
    h.advance(Duration::minutes(1));
    assert_eq!(h.store.upload(&b), Ok(stored(1)));
    assert!(!h.text_file(&id_of(1)).exists(), "the older group's text went");
    assert!(h.text_file(&id_of(2)).exists(), "the new report's text stays");
    let older = h.store.detail(SIG_A).expect("a read").expect("the group stays");
    assert_eq!(older.text, None);
    assert!(!older.group.reports[0].text);
    assert_eq!(h.store.report_text(SIG_A, &id_of(1)), Ok(None));
    let oversize = Harness::with_limits(limits(|l| l.max_text_bytes = 5));
    assert_eq!(oversize.store.upload(&a), Ok(stored(1)));
    assert!(
        oversize.text_file(&id_of(1)).exists(),
        "the report just uploaded is never evicted"
    );
}

#[test]
fn crash_reports_server_clock_rules() {
    let h = Harness::new();
    let mut old = report(1, SIG_A, "alex");
    old.happened_at = "1999-01-01T00:00:00Z".into();
    assert_eq!(h.store.upload(&old), Ok(stored(1)));
    let detail = h.store.detail(SIG_A).expect("a read").expect("a group");
    assert_eq!(detail.group.reports[0].received_at, h.now_ms());
    assert_eq!(detail.group.first_seen, h.now_ms());
    assert_eq!(detail.group.reports[0].happened_at, "1999-01-01T00:00:00Z");
    let saves = h.store.saves();
    h.advance(Duration::days(89));
    assert_eq!(signatures(&h.store).len(), 1);
    assert_eq!(h.store.saves(), saves, "inside the age limit nothing is saved");
    h.advance(Duration::days(2));
    assert!(signatures(&h.store).is_empty());
    assert!(!h.text_file(&id_of(1)).exists());
    assert_eq!(h.store.saves(), saves + 1);
    let mut skewed = report(2, SIG_B, "alex");
    skewed.happened_at = "2999-01-01T00:00:00Z".into();
    assert_eq!(h.store.upload(&skewed), Ok(stored(1)));
    assert_eq!(
        h.store
            .detail(SIG_B)
            .expect("a read")
            .expect("a group")
            .group
            .last_seen,
        h.now_ms()
    );
}

#[test]
fn crash_reports_failed_save_retries() {
    let h = Harness::new();
    std::fs::create_dir_all(h.folder().join("index.json.tmp")).expect("a blocking folder");
    let failed = h.store.upload(&report(1, SIG_A, "alex"));
    assert!(matches!(failed, Err(StoreError::SaveFailed(_))), "{failed:?}");
    assert!(
        !h.text_file(&id_of(1)).exists(),
        "the text of a failed save is removed"
    );
    assert!(signatures(&h.store).is_empty());
    assert!(
        !h.store
            .read(|index, _| index.knows_id(&id_of(1)))
            .expect("a read")
    );
    assert_eq!(h.store.saves(), 0);
    std::fs::remove_dir(h.folder().join("index.json.tmp")).expect("the fault removed");
    assert_eq!(h.store.upload(&report(1, SIG_A, "alex")), Ok(stored(1)));
    assert!(h.text_file(&id_of(1)).exists());
    assert_eq!(h.store.saves(), 1);
}

#[test]
fn crash_reports_orphan_texts_swept_at_load() {
    let h = Harness::new();
    assert_eq!(h.store.upload(&report(1, SIG_A, "alex")), Ok(stored(1)));
    let texts = h.folder().join("texts");
    std::fs::write(texts.join(format!("{}.txt", id_of(9))), "orphan").expect("an orphan");
    std::fs::write(texts.join(format!("{}.txt.tmp", id_of(8))), "half").expect("a temp text");
    std::fs::write(h.folder().join("index.json.tmp"), "half").expect("a temp index");
    let reopened = h.reopen(Limits::standard());
    assert!(reopened.is_available());
    assert!(!texts.join(format!("{}.txt", id_of(9))).exists());
    assert!(!texts.join(format!("{}.txt.tmp", id_of(8))).exists());
    assert!(!h.folder().join("index.json.tmp").exists());
    assert!(h.text_file(&id_of(1)).exists());
}

#[test]
fn crash_reports_missing_text_keeps_row() {
    let h = Harness::new();
    assert_eq!(h.store.upload(&report(1, SIG_A, "alex")), Ok(stored(1)));
    h.advance(Duration::minutes(1));
    assert_eq!(h.store.upload(&report(2, SIG_A, "alex")), Ok(stored(2)));
    std::fs::remove_file(h.text_file(&id_of(2))).expect("the newest text removed");
    let reopened = h.reopen(Limits::standard());
    let detail = reopened.detail(SIG_A).expect("a read").expect("the group stays");
    assert_eq!(detail.group.reports.len(), 2);
    assert!(!detail.group.reports[0].text);
    assert!(detail.group.reports[1].text);
    assert_eq!(
        detail.text.as_deref(),
        Some("Crash:\nreport 1\n"),
        "the draft uses the newest kept text"
    );
    assert_eq!(reopened.report_text(SIG_A, &id_of(2)), Ok(None));
    let (text, received_at) = reopened
        .report_text(SIG_A, &id_of(1))
        .expect("a read")
        .expect("the older text");
    assert_eq!(text, "Crash:\nreport 1\n");
    assert_eq!(received_at, h.now_ms() - 60_000);
    assert_eq!(reopened.report_text(SIG_B, &id_of(1)), Ok(None));
    assert_eq!(reopened.report_text(SIG_A, "../x"), Ok(None));
}

#[test]
fn crash_reports_broken_index_set_aside() {
    let h = Harness::new();
    std::fs::create_dir_all(h.folder().join("texts")).expect("folders");
    std::fs::write(h.folder().join("index.json"), "{not json").expect("a broken index");
    std::fs::write(h.text_file(&id_of(5)), "old").expect("a text");
    let store = h.reopen(Limits::standard());
    assert!(store.is_available());
    assert!(signatures(&store).is_empty());
    let names: Vec<String> = std::fs::read_dir(h.folder())
        .expect("the folder")
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        names.iter().any(|name| name.starts_with("index.json.bad-")),
        "{names:?}"
    );
    assert!(
        names.iter().any(|name| name.starts_with("texts.bad-")),
        "{names:?}"
    );
    assert!(!h.folder().join("index.json").exists());
    assert_eq!(store.upload(&report(1, SIG_A, "alex")), Ok(stored(1)));
    let text = std::fs::read_to_string(h.folder().join("index.json")).expect("a new index");
    assert!(serde_json::from_str::<serde_json::Value>(&text).is_ok());
    std::fs::write(h.folder().join("index.json"), "{\"version\":99,\"groups\":[]}").expect("a future index");
    let future = h.reopen(Limits::standard());
    assert!(
        !future.is_available(),
        "a version this server does not know is never overwritten"
    );
    assert!(h.folder().join("index.json").is_file());
}

#[test]
fn crash_reports_unreadable_index_is_unavailable() {
    let h = Harness::new();
    std::fs::create_dir_all(h.folder().join("index.json")).expect("an unreadable index");
    let store = h.reopen(Limits::standard());
    assert!(!store.is_available());
    assert!(matches!(store.list(), Err(StoreError::Unavailable(_))));
    assert!(matches!(store.status(), Err(StoreError::Unavailable(_))));
    assert!(matches!(
        store.upload(&report(1, SIG_A, "alex")),
        Err(StoreError::Unavailable(_))
    ));
    assert!(matches!(store.remove(SIG_A), Err(StoreError::Unavailable(_))));
    let names: Vec<String> = std::fs::read_dir(h.folder())
        .expect("the folder")
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        names,
        vec!["index.json".to_string()],
        "nothing was renamed or written"
    );
    std::fs::remove_dir(h.folder().join("index.json")).expect("the fault removed");
    assert!(store.is_available(), "the next call loads again");
    assert_eq!(store.upload(&report(1, SIG_A, "alex")), Ok(stored(1)));
}

#[test]
fn crash_reports_read_saves_only_when_aged() {
    let h = Harness::new();
    assert_eq!(h.store.upload(&report(1, SIG_A, "alex")), Ok(stored(1)));
    assert_eq!(h.store.saves(), 1);
    for _ in 0..3 {
        h.store.list().expect("a list");
        h.store.status().expect("a status");
        h.store.detail(SIG_A).expect("a detail");
    }
    assert_eq!(h.store.saves(), 1);
    h.advance(Duration::days(91));
    assert!(signatures(&h.store).is_empty());
    assert_eq!(h.store.saves(), 2);
    assert!(signatures(&h.store).is_empty());
    assert_eq!(h.store.saves(), 2);
}

#[test]
fn crash_reports_viewed_up_to() {
    let h = Harness::new();
    assert_eq!(h.store.status().expect("a status").new, 0);
    assert_eq!(h.store.upload(&report(1, SIG_A, "alex")), Ok(stored(1)));
    assert_eq!(h.store.status().expect("a status").new, 1);
    let at = h.now_ms();
    assert_eq!(h.store.viewed(at), Ok(at));
    assert_eq!(h.store.status().expect("a status").new, 0);
    let saves = h.store.saves();
    assert_eq!(h.store.viewed(at - 5_000), Ok(at), "an older time moves nothing");
    assert_eq!(h.store.viewed(at), Ok(at));
    assert_eq!(h.store.saves(), saves);
    h.advance(Duration::minutes(1));
    assert_eq!(h.store.upload(&report(2, SIG_B, "alex")), Ok(stored(1)));
    let list = h.store.list().expect("a list");
    assert_eq!(list.new, 1);
    assert!(list.groups[0].new);
    assert!(!list.groups[1].new);
    assert_eq!(h.store.viewed(at + 100), Ok(at + 100));
    assert_eq!(
        h.store.status().expect("a status").new,
        1,
        "viewing up to a time before the report leaves it new"
    );
}

#[test]
fn crash_reports_removed_groups_reach_the_hook() {
    let h = Harness::with_limits(limits(|l| l.max_groups = 2));
    let seen: Arc<Mutex<Vec<RemovedGroup>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    h.store.set_removed_hook(Arc::new(move |gone: &[RemovedGroup]| {
        sink.lock().extend(gone.iter().cloned())
    }));
    let group = |signature: &str| RemovedGroup {
        signature: signature.into(),
        platform: "android".into(),
    };
    assert_eq!(h.store.upload(&report(1, SIG_A, "alex")), Ok(stored(1)));
    h.advance(Duration::minutes(1));
    assert_eq!(h.store.upload(&report(2, SIG_B, "alex")), Ok(stored(1)));
    assert!(seen.lock().is_empty(), "nothing left yet");
    h.advance(Duration::minutes(1));
    assert_eq!(h.store.upload(&report(3, SIG_C, "alex")), Ok(stored(1)));
    assert_eq!(*seen.lock(), vec![group(SIG_A)], "a group over the limit");
    assert_eq!(h.store.remove(SIG_B), Ok(true));
    assert_eq!(*seen.lock(), vec![group(SIG_A), group(SIG_B)], "a removed group");
    h.advance(Duration::days(91));
    assert!(signatures(&h.store).is_empty());
    assert_eq!(seen.lock().len(), 3, "an aged group");
    assert_eq!(seen.lock().last(), Some(&group(SIG_C)));
    assert_eq!(h.store.remove(SIG_C), Ok(false));
    assert_eq!(seen.lock().len(), 3);
}

#[test]
fn crash_reports_detail_draft_uses_newest_report() {
    let h = Harness::new();
    let mut first = report(1, SIG_A, "alex");
    first.details = "OLDEST-LOG-TEXT".into();
    let mut second = report(2, SIG_A, "alex");
    second.details = "NEWEST-LOG-TEXT".into();
    assert_eq!(h.store.upload(&first), Ok(stored(1)));
    h.advance(Duration::minutes(1));
    assert_eq!(h.store.upload(&second), Ok(stored(2)));
    let detail = h.store.detail(SIG_A).expect("a read").expect("a group");
    assert_eq!(detail.text.as_deref(), Some("NEWEST-LOG-TEXT"));
    assert!(detail.draft.clipboard.contains("NEWEST-LOG-TEXT"));
    assert!(!detail.draft.clipboard.contains("OLDEST-LOG-TEXT"));
    assert_eq!(detail.draft.repo, "winters27/octo-player");
    assert!(
        detail
            .draft
            .url
            .starts_with("https://github.com/winters27/octo-player/issues/new?")
    );
    assert!(h.store.detail(SIG_B).expect("a read").is_none());
}

#[test]
fn crash_reports_issue_set_and_clear() {
    let h = Harness::new();
    assert_eq!(h.store.upload(&report(1, SIG_A, "alex")), Ok(stored(1)));
    assert_eq!(h.store.set_issue(SIG_B, "31"), Ok(IssueChange::NoGroup));
    assert_eq!(h.store.set_issue(SIG_A, "nope"), Ok(IssueChange::BadLink));
    let now = h.now_ms();
    assert_eq!(
        h.store.set_issue(SIG_A, "#31"),
        Ok(IssueChange::Set(IssueLink::new("winters27/octo-player", 31, now)))
    );
    assert_eq!(
        h.store
            .set_issue(SIG_A, "https://github.com/winters27/octo/issues/9#issuecomment-1"),
        Ok(IssueChange::Set(IssueLink::new("winters27/octo", 9, now)))
    );
    let group = h.store.detail(SIG_A).expect("a read").expect("a group").group;
    assert_eq!(
        group.issue.as_ref().map(|issue| issue.url.as_str()),
        Some("https://github.com/winters27/octo/issues/9")
    );
    assert_eq!(group.opened_on_github_at, None);
    assert_eq!(h.store.opened(SIG_A), Ok(true));
    assert_eq!(h.store.opened(SIG_B), Ok(false));
    let reopened = h.reopen(Limits::standard());
    let group = reopened.detail(SIG_A).expect("a read").expect("a group").group;
    assert_eq!(group.opened_on_github_at, Some(now));
    assert_eq!(group.issue.as_ref().map(|issue| issue.number), Some(9));
    assert_eq!(reopened.clear_issue(SIG_A), Ok(true));
    assert_eq!(reopened.clear_issue(SIG_B), Ok(false));
    assert!(
        reopened
            .detail(SIG_A)
            .expect("a read")
            .expect("a group")
            .group
            .issue
            .is_none()
    );
    let raw = std::fs::read_to_string(h.folder().join("index.json")).expect("the index");
    assert!(raw.contains("\"openedOnGitHubAt\""), "{raw}");
}

#[test]
fn crash_reports_remove_group_deletes_texts() {
    let h = Harness::new();
    assert_eq!(h.store.upload(&report(1, SIG_A, "alex")), Ok(stored(1)));
    assert_eq!(h.store.upload(&report(2, SIG_A, "alex")), Ok(stored(2)));
    assert_eq!(h.store.upload(&report(3, SIG_B, "alex")), Ok(stored(1)));
    assert_eq!(h.store.remove(SIG_A), Ok(true));
    assert!(!h.text_file(&id_of(1)).exists());
    assert!(!h.text_file(&id_of(2)).exists());
    assert!(h.text_file(&id_of(3)).exists());
    assert_eq!(signatures(&h.store), vec![SIG_B.to_string()]);
    assert_eq!(h.store.remove(SIG_A), Ok(false));
    assert_eq!(
        h.store.upload(&report(1, SIG_A, "alex")),
        Ok(UploadOutcome::Duplicate { count: 0 }),
        "a removed group's ids are still remembered"
    );
}

#[test]
fn crash_reports_commit_saves_once_for_a_batch() {
    let h = Harness::new();
    let batch: Vec<NewReport> = (1..=3).map(|n| report(n, SIG_A, "alex")).collect();
    let texts: Vec<(String, String)> = batch.iter().map(|r| (r.id.clone(), r.details.clone())).collect();
    let count = h
        .store
        .commit(&texts, |index, now, limits, evicted| {
            let mut count = 0;
            for r in &batch {
                count = index.add_report(r, now, limits, evicted);
            }
            count
        })
        .expect("a commit");
    assert_eq!(count, 3);
    assert_eq!(h.store.saves(), 1);
    for n in 1..=3 {
        assert!(h.text_file(&id_of(n)).exists());
    }
    let bad = h
        .store
        .commit(&[("../escape".to_string(), "x".to_string())], |_, _, _, _| ());
    assert!(matches!(bad, Err(StoreError::SaveFailed(_))), "{bad:?}");
    assert_eq!(h.store.saves(), 1);
    let nothing = h.store.read(|index, _| index.groups.len()).expect("a read");
    assert_eq!(nothing, 1);
}
