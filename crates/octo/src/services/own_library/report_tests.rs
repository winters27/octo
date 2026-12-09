use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::future::BoxFuture;
use octo_library::path::LibPath;
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;

use super::report::{LibraryDoors, OctoSink, QUIET};
use super::seam_types::FsStat;
use crate::services::gate::gated_fs::{FileStat, MusicEvent, MusicReports};
use crate::services::gate::tag_commit::RetagDoor;

#[derive(Default)]
struct Fake {
    passes: Mutex<Vec<(i64, BTreeSet<LibPath>)>>,
    replaced: Mutex<Vec<LibPath>>,
    folders: Mutex<Vec<LibPath>>,
    /// Paths whose door answers "no row" (a file placed a moment ago).
    no_row: Mutex<BTreeSet<LibPath>>,
}

impl LibraryDoors for Fake {
    fn library_of(&self, abs: &Path) -> Option<(i64, LibPath)> {
        let s = abs.to_str()?;
        let (lib, rest) = if let Some(r) = s.strip_prefix("/a/") {
            (1, r)
        } else {
            (2, s.strip_prefix("/b/")?)
        };
        Some((lib, LibPath::from_text(rest)))
    }
    fn skips(&self, _lib: i64, rel: &LibPath, _is_dir: bool) -> bool {
        rel.file_name().starts_with(b".")
    }
    fn replaced(&self, _lib: i64, rel: LibPath, _before: FsStat) -> BoxFuture<'static, Result<(), String>> {
        let answer = if self.no_row.lock().contains(&rel) {
            Err("no row".to_string())
        } else {
            Ok(())
        };
        self.replaced.lock().push(rel);
        Box::pin(async move { answer })
    }
    fn folder_changed(&self, _lib: i64, dir: LibPath) -> BoxFuture<'static, Result<(), String>> {
        self.folders.lock().push(dir);
        Box::pin(async { Ok(()) })
    }
    fn scoped_pass(&self, lib: i64, dirs: BTreeSet<LibPath>) {
        self.passes.lock().push((lib, dirs));
    }
    fn links_of(&self, _abs: &Path, _dev: u64, _ino: u64) -> Vec<PathBuf> {
        Vec::new()
    }
}

fn stat(size: u64) -> FileStat {
    let mut s = FileStat::from_metadata(None);
    s.size = size;
    s.mtime_ns = 7;
    s
}

async fn settle() {
    tokio::time::sleep(QUIET + std::time::Duration::from_millis(1)).await;
    tokio::task::yield_now().await;
}

#[tokio::test(start_paused = true)]
async fn reports_batch_until_quiet_then_one_pass_per_library_source_first() {
    let fake = Arc::new(Fake::default());
    let sink = OctoSink::new(fake.clone(), tokio::runtime::Handle::current());
    let worker = tokio::spawn(Arc::clone(&sink).run(CancellationToken::new()));
    sink.report(MusicEvent::Moved {
        from: PathBuf::from("/b/x/one.flac"),
        to: PathBuf::from("/a/y/one.flac"),
        stat: Some(stat(1)),
    });
    sink.report(MusicEvent::Wrote {
        path: PathBuf::from("/a/y/two.flac"),
        stat: stat(2),
    });
    sink.report(MusicEvent::Wrote {
        path: PathBuf::from("/a/.octo-edit-r-1"),
        stat: stat(3),
    });
    tokio::time::sleep(QUIET / 2).await;
    assert!(
        fake.passes.lock().is_empty(),
        "nothing runs before the quiet wait"
    );
    settle().await;
    let passes = fake.passes.lock().clone();
    assert_eq!(passes.len(), 2);
    assert_eq!(passes[0].0, 2, "the source library's pass first");
    assert_eq!(
        passes[1].1,
        BTreeSet::from([LibPath::from_text("y")]),
        "skipped names dropped, one folder"
    );
    worker.abort();
}

#[tokio::test(start_paused = true)]
async fn a_path_the_door_could_not_take_is_read_again_by_the_next_pass() {
    let fake = Arc::new(Fake::default());
    let sink = OctoSink::new(fake.clone(), tokio::runtime::Handle::current());
    let worker = tokio::spawn(Arc::clone(&sink).run(CancellationToken::new()));
    let path = PathBuf::from("/a/z/song.flac");
    sink.mark(&path, &stat(10));
    sink.read_again(std::slice::from_ref(&path));
    settle().await;
    assert_eq!(
        fake.passes.lock().clone(),
        vec![(1, BTreeSet::from([LibPath::from_text("z")]))],
        "the folder is read again, the write's mark notwithstanding"
    );
    worker.abort();
}

#[tokio::test(start_paused = true)]
async fn a_door_mark_skips_exactly_one_matching_report() {
    let fake = Arc::new(Fake::default());
    let sink = OctoSink::new(fake.clone(), tokio::runtime::Handle::current());
    let worker = tokio::spawn(Arc::clone(&sink).run(CancellationToken::new()));
    let path = PathBuf::from("/a/z/song.flac");
    sink.mark(&path, &stat(10));
    sink.report(MusicEvent::Wrote {
        path: path.clone(),
        stat: stat(10),
    });
    settle().await;
    assert!(fake.passes.lock().is_empty(), "the marked report is skipped");
    sink.report(MusicEvent::Wrote { path, stat: stat(10) });
    settle().await;
    assert_eq!(fake.passes.lock().len(), 1, "a second report is not skipped");
    worker.abort();
}

#[test]
fn retagged_runs_the_door_for_every_path_and_its_folder_when_no_row() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let fake = Fake::default();
    // The link was placed a moment ago and has no row yet: its folder's door commit reads it.
    fake.no_row.lock().insert(LibPath::from_text("r/link.flac"));
    super::report::retagged(
        &fake,
        runtime.handle(),
        &[PathBuf::from("/a/q/one.flac"), PathBuf::from("/a/r/link.flac")],
        &stat(1),
    )
    .expect("door");
    assert_eq!(
        *fake.replaced.lock(),
        vec![
            LibPath::from_text("q/one.flac"),
            LibPath::from_text("r/link.flac")
        ],
        "every path goes to the door"
    );
    assert_eq!(
        *fake.folders.lock(),
        vec![LibPath::from_text("r")],
        "only the path with no row gets its folder's commit"
    );
}

#[test]
fn manage_retag_of_a_whole_small_library_goes_through_the_door_only() {
    // Every file of a five-song library is retagged through the funnel's door; no scoped pass
    // is asked for. The worker runs the whole time, and one unmarked write at the end proves it
    // would have run a pass for any report the marks did not cover.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .expect("rt");
    let fake = Arc::new(Fake::default());
    let sink = OctoSink::new(fake.clone(), runtime.handle().clone());
    let stop = CancellationToken::new();
    let worker = runtime.spawn(Arc::clone(&sink).run(stop.clone()));
    for n in 0..5 {
        let path = PathBuf::from(format!("/a/album/{n}.flac"));
        sink.mark(&path, &stat(n));
        sink.retagged(std::slice::from_ref(&path), &stat(n))
            .expect("door");
        sink.report(MusicEvent::Wrote { path, stat: stat(n) });
    }
    assert_eq!(fake.replaced.lock().len(), 5);
    runtime.block_on(settle());
    assert!(
        fake.passes.lock().is_empty(),
        "every close report was a marked door write"
    );

    sink.report(MusicEvent::Wrote {
        path: PathBuf::from("/a/album/5.flac"),
        stat: stat(5),
    });
    runtime.block_on(settle());
    assert_eq!(
        *fake.passes.lock(),
        vec![(1, BTreeSet::from([LibPath::from_text("album")]))],
        "the running worker turns an unmarked write into one scoped pass"
    );
    stop.cancel();
    runtime.block_on(worker).expect("the worker stops");
}
