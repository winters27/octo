//! The holds file on disk: a record this build cannot read is kept and written back as it was,
//! and the files it names stay; saves land in the order of the changes they write.

use std::path::Path;
use std::sync::Arc;

use chrono::{TimeZone, Utc};

use super::{HeldAcquisition, HeldKind, SoulseekHoldStore};

fn record(id: &str, minute: u32, files: &[&Path]) -> HeldAcquisition {
    HeldAcquisition {
        kind: HeldKind::Track,
        provider: "soulseek".into(),
        external_id: id.into(),
        requested_by: Some("brandon".into()),
        held_since_utc: Utc.with_ymd_and_hms(2026, 11, 30, 12, minute, 0).unwrap(),
        held_files: files
            .iter()
            .map(|file| file.to_string_lossy().into_owned())
            .collect(),
        ..Default::default()
    }
}

fn written(path: &Path) -> String {
    std::fs::read_to_string(path).expect("the holds file")
}

/// A record a newer build wrote (a wait this build does not know, a number past `u64`, a field
/// it never heard of), between two it reads: the two load, the newer one is kept and written back
/// byte for byte after them on every save, and the files it names stay when a hold that also
/// names them ends (by `release` and by `release_holder`) and at the start's sweep.
#[test]
fn a_record_that_does_not_parse_is_kept_and_its_files_stay() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("soulseek-holds.json");
    let root = dir.path().join("held");
    let folder = root.join("Track_soulseek_a");
    std::fs::create_dir_all(&folder).expect("a folder");
    let file = |name: &str| {
        let path = folder.join(name);
        std::fs::write(&path, b"x").expect("written");
        path
    };
    let (shared, own, theirs) = (file("shared.flac"), file("own.flac"), file("theirs.flac"));
    let first = record("a", 1, &[&shared, &own]);
    let second = record("b", 2, &[&theirs]);
    let newer = format!(
        concat!(
            r#"{{"Kind":0,"Provider":"soulseek","ExternalId":"c","RequestedBy":"anna","#,
            r#""HeldSinceUtc":"2026-11-30T12:03:00Z","WaitingFor":"SomethingLater","#,
            r#""HeldFiles":[{},{}],"Deadline":{{"N":2.50,"Big":12345678901234567890123}},"#,
            r#""Note":"café","Key":"Track:soulseek:c:SomethingLater"}}"#
        ),
        serde_json::to_string(&shared.to_string_lossy()).expect("a name"),
        serde_json::to_string(&theirs.to_string_lossy()).expect("a name"),
    );
    std::fs::write(
        &path,
        format!(
            "[{},{newer},{}]",
            octo_core::json::to_string(&first),
            octo_core::json::to_string(&second)
        ),
    )
    .expect("writes");

    let store = SoulseekHoldStore::new(Some(&path));
    assert!(store.unreadable().is_none(), "one record is not the file");
    let keys: Vec<String> = store.snapshot().iter().map(HeldAcquisition::key).collect();
    assert_eq!(keys, ["Track:soulseek:a", "Track:soulseek:b"]);

    store.release(&first.key());
    assert!(!own.exists(), "only this hold named it");
    assert!(shared.is_file(), "the newer record names it");
    assert_eq!(
        written(&path),
        format!("[{},{newer}]", octo_core::json::to_string(&second))
    );

    assert!(store.release_holder(&second.key(), "brandon").is_none());
    assert!(theirs.is_file(), "the newer record names it");
    assert_eq!(written(&path), format!("[{newer}]"));

    // The next start: a file no record names goes, the newer record's stay.
    let stray = file("stray.flac");
    let reopened = SoulseekHoldStore::new(Some(&path));
    assert!(reopened.snapshot().is_empty());
    assert_eq!(reopened.sweep_unnamed(&root), 1);
    assert!(!stray.exists());
    assert!(shared.is_file() && theirs.is_file());
    reopened.hold(record("d", 4, &[]));
    let text = written(&path);
    assert!(text.ends_with(&format!(",{newer}]")), "{text}");
}

/// Two changes from two threads while the first one's save is held between its read of the holds
/// and its write: the second change lands in memory meanwhile (the save holds no lock a reader or
/// a change waits on), and the file then holds both, the second change's save never overtaken by
/// the first's older read.
#[test]
fn saves_land_in_the_order_of_the_changes() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("soulseek-holds.json");
    let store = Arc::new(SoulseekHoldStore::new(Some(&path)));
    let (paused_tx, paused_rx) = std::sync::mpsc::channel::<()>();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    *store.after_snapshot.lock() = Some(Box::new(move || {
        paused_tx.send(()).expect("the test waits");
        // The test going away lets the save go on.
        let _ = go_rx.recv();
    }));

    let first = {
        let store = store.clone();
        std::thread::spawn(move || {
            store.hold(record("a", 1, &[]));
        })
    };
    paused_rx.recv().expect("the first save read the holds");
    assert!(
        store.held.try_lock().is_some(),
        "a save between its read and its write holds no lock of the holds"
    );
    let second = {
        let store = store.clone();
        std::thread::spawn(move || {
            store.hold(record("b", 2, &[]));
        })
    };
    while store.get("Track:soulseek:b").is_none() {
        std::thread::yield_now();
    }
    go_tx.send(()).expect("the first save waits");
    first.join().expect("the first change");
    second.join().expect("the second change");

    let on_disk: Vec<HeldAcquisition> = serde_json::from_str(&written(&path)).expect("parses");
    let ids: Vec<&str> = on_disk.iter().map(|held| held.external_id.as_str()).collect();
    assert_eq!(ids, ["a", "b"]);
}
