//! The thread scopes a run's writes carry to the library door: the run's origin, and the batch
//! that holds door commits until one commit.

use std::collections::BTreeSet;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::future::BoxFuture;
use octo_library::path::LibPath;
use parking_lot::Mutex;

use crate::services::gate::gated_fs::FileStat;
use crate::services::gate::tag_commit::RetagDoor;
use crate::services::own_library::id_moves::Origin;
use crate::services::own_library::report::{
    BatchHold, LibraryDoors, OctoSink, batch_active, current_origin, retagged, with_batch, with_origin,
};
use crate::services::own_library::seam_types::FsStat;

/// A door that records each commit with the origin it saw on the calling thread.
#[derive(Default)]
struct Doors {
    replaced: Mutex<Vec<(LibPath, Option<String>)>>,
}

impl LibraryDoors for Doors {
    fn library_of(&self, abs: &Path) -> Option<(i64, LibPath)> {
        let rest = abs.to_str()?.strip_prefix("/a/")?;
        Some((1, LibPath::from_text(rest)))
    }
    fn skips(&self, _lib: i64, _rel: &LibPath, _is_dir: bool) -> bool {
        false
    }
    fn replaced(&self, _lib: i64, rel: LibPath, _before: FsStat) -> BoxFuture<'static, Result<(), String>> {
        let origin = current_origin().map(|origin| origin.label);
        self.replaced.lock().push((rel, origin));
        Box::pin(async { Ok(()) })
    }
    fn folder_changed(&self, _lib: i64, _dir: LibPath) -> BoxFuture<'static, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
    fn scoped_pass(&self, _lib: i64, _dirs: BTreeSet<LibPath>) {}
    fn links_of(&self, _abs: &Path, _dev: u64, _ino: u64) -> Vec<PathBuf> {
        Vec::new()
    }
}

fn stat() -> FileStat {
    let mut stat = FileStat::from_metadata(None);
    stat.size = 9;
    stat.mtime_ns = 7;
    stat
}

/// `retagged` blocks on the door's futures, so the tests call it from a plain thread.
fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("a runtime")
}

fn label_now() -> Option<String> {
    current_origin().map(|origin| origin.label)
}

#[test]
fn a_batch_holds_the_door_commits_of_its_writes() {
    let runtime = runtime();
    let doors = Doors::default();
    let paths = vec![PathBuf::from("/a/x/one.flac"), PathBuf::from("/a/x/two.flac")];
    let hold = BatchHold::new();
    with_batch(&hold, || retagged(&doors, runtime.handle(), &paths, &stat())).expect("held");
    assert!(doors.replaced.lock().is_empty(), "no door commit inside a batch");
    let held = hold.take();
    assert_eq!(
        held.iter().map(|item| item.rel.clone()).collect::<Vec<_>>(),
        vec![LibPath::from_text("x/one.flac"), LibPath::from_text("x/two.flac")]
    );
    assert_eq!((held[0].lib, held[0].before.size), (1, 9));
    assert!(hold.is_empty(), "take empties the hold");
    retagged(&doors, runtime.handle(), &paths, &stat()).expect("committed");
    assert_eq!(
        doors.replaced.lock().len(),
        2,
        "outside a batch each write commits"
    );
}

#[test]
fn the_door_sees_the_run_origin_on_the_writing_thread() {
    let runtime = runtime();
    let doors = Doors::default();
    let paths = vec![PathBuf::from("/a/x/one.flac")];
    with_origin(Origin::run("run-1"), || {
        retagged(&doors, runtime.handle(), &paths, &stat())
    })
    .expect("commit");
    retagged(&doors, runtime.handle(), &paths, &stat()).expect("commit");
    let seen: Vec<Option<String>> = doors
        .replaced
        .lock()
        .iter()
        .map(|(_, origin)| origin.clone())
        .collect();
    assert_eq!(
        seen,
        vec![Some(Origin::run("run-1").label), None],
        "the origin ends with its scope"
    );
}

#[test]
fn scopes_nest_and_come_back_after_a_panic() {
    with_origin(Origin::run("outer"), || {
        with_origin(Origin::run("inner"), || {
            assert_eq!(label_now(), Some(Origin::run("inner").label))
        });
        assert_eq!(
            label_now(),
            Some(Origin::run("outer").label),
            "the inner scope ended"
        );
        let hold = BatchHold::new();
        let panicked = catch_unwind(AssertUnwindSafe(|| {
            with_batch(&hold, || {
                with_origin(Origin::run("failing"), || panic!("the write failed"))
            })
        }));
        assert!(panicked.is_err());
        assert!(!batch_active(), "the batch scope ends with the panic");
        assert_eq!(
            label_now(),
            Some(Origin::run("outer").label),
            "the outer origin is back"
        );
    });
    assert_eq!(label_now(), None);
}

#[test]
fn a_recovered_tier_3_write_of_a_run_is_filed_under_its_run() {
    let runtime = runtime();
    let doors = Arc::new(Doors::default());
    let shared: Arc<dyn LibraryDoors> = doors.clone();
    let sink = OctoSink::new(shared, runtime.handle().clone());
    let paths = vec![PathBuf::from("/a/x/one.flac")];
    // What `tag_commit::finish_rename` calls when start-up recovery finishes a run's rename.
    sink.retagged_for_run("run-7", &paths, &stat()).expect("commit");
    sink.retagged(&paths, &stat()).expect("commit");
    let seen: Vec<Option<String>> = doors
        .replaced
        .lock()
        .iter()
        .map(|(_, origin)| origin.clone())
        .collect();
    assert_eq!(
        seen,
        vec![Some(Origin::run("run-7").label), None],
        "the recovered commit carries its run's origin, and only it"
    );
    assert_eq!(label_now(), None, "the scope ends with the call");
}
