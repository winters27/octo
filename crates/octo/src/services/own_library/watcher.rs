//! The watcher: file events from the root's watches, filtered as Navidrome's watcher
//! filters them, gathered by folder until the events stay quiet for the wait or the cap passes,
//! then one watcher pass request for those folders. A cap fire leaves the window open; the next
//! quiet fire closes it. A rescan event (a kernel queue overflow) asks for a whole pass.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "filesystem watcher event inbox and settings watch; holds no gate lock"
)]

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use octo_core::settings::OwnLibrarySettings;
use octo_library::LibPath;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::scanner::{AcceptMode, PassRequest, Scanner, WindowMark};
use super::timer::Timer;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsEventKind {
    Create,
    Remove,
    ModifyName,
    ModifyData,
    ModifyMetadata,
    CloseWrite,
    /// Events were lost; only a whole pass can tell what changed.
    Rescan,
}

/// One file event, its paths relative to the root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FsEvent {
    pub kind: FsEventKind,
    pub paths: Vec<LibPath>,
}

pub type RequestSink = Arc<dyn Fn(PassRequest) + Send + Sync>;
pub type IgnoreCheck = Arc<dyn Fn(&LibPath) -> bool + Send + Sync>;

pub struct WatcherDeps {
    pub events: mpsc::UnboundedReceiver<FsEvent>,
    pub timer: Arc<dyn Timer>,
    pub settings: watch::Receiver<OwnLibrarySettings>,
    /// Navidrome's watcher filter (`SkipRules::watcher_ignores`).
    pub ignores: IgnoreCheck,
    pub sink: RequestSink,
    /// Optional notification invoked immediately on every incoming filesystem event.
    pub on_event: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// Runs until `cancel` or until the event channel closes. `handled` counts events taken in.
pub async fn run_watcher(mut deps: WatcherDeps, handled: watch::Sender<u64>, cancel: CancellationToken) {
    let mut targets: BTreeSet<LibPath> = BTreeSet::new();
    let mut quiet_at: Option<Duration> = None;
    let mut cap_at: Option<Duration> = None;
    // A cap fire left the window open; the next quiet fire closes it, with or without folders.
    let mut window_open = false;
    loop {
        let at = match (quiet_at, cap_at) {
            (Some(quiet), Some(cap)) => Some(quiet.min(cap)),
            (quiet, cap) => quiet.or(cap),
        };
        let sleep = match at {
            Some(at) => deps.timer.sleep_until(at),
            None => Box::pin(std::future::pending()),
        };
        tokio::select! {
            biased;
            () = cancel.cancelled() => return,
            event = deps.events.recv() => {
                let Some(event) = event else {
                    return;
                };
                if let Some(on_event) = &deps.on_event {
                    on_event();
                }
                let settings = deps.settings.borrow().clone();
                let now = deps.timer.now();
                if event.kind == FsEventKind::Rescan {
                    targets.clear();
                    quiet_at = None;
                    cap_at = None;
                    window_open = false;
                    (deps.sink)(PassRequest::Whole {
                        full: false,
                        accept: AcceptMode::No,
                    });
                } else {
                    let mut any = false;
                    for path in &event.paths {
                        if (deps.ignores)(path) {
                            continue;
                        }
                        targets.insert(path.parent().unwrap_or_else(LibPath::root));
                        any = true;
                    }
                    if any {
                        quiet_at = Some(now + settings.watcher_wait());
                        cap_at.get_or_insert(now + settings.watcher_cap());
                    }
                }
                handled.send_modify(|count| *count += 1);
            }
            () = sleep => {
                let now = deps.timer.now();
                let quiet = quiet_at.is_some_and(|quiet| quiet <= now);
                let fired = std::mem::take(&mut targets);
                cap_at = None;
                if quiet {
                    quiet_at = None;
                    if !fired.is_empty() || window_open {
                        (deps.sink)(PassRequest::Watcher {
                            targets: fired,
                            window: WindowMark::Closes,
                        });
                    }
                    window_open = false;
                } else {
                    if !fired.is_empty() {
                        (deps.sink)(PassRequest::Watcher {
                            targets: fired,
                            window: WindowMark::Open,
                        });
                    }
                    window_open = true;
                    let wait = deps.settings.borrow().watcher_wait();
                    quiet_at = Some(quiet_at.map_or(now + wait, |quiet| quiet.max(now)));
                }
            }
        }
    }
}

/// A root's running tasks.
pub struct RootTasks {
    pub scanner: JoinHandle<()>,
    pub watcher: JoinHandle<()>,
    /// Events the watcher took in.
    pub handled: watch::Receiver<u64>,
}

/// Starts a root's scanner loop (which begins with a whole pass) and its watcher.
pub fn spawn_root(
    scanner: Scanner,
    events: mpsc::UnboundedReceiver<FsEvent>,
    timer: Arc<dyn Timer>,
    settings: watch::Receiver<OwnLibrarySettings>,
    cancel: CancellationToken,
) -> RootTasks {
    spawn_root_with_gate(scanner, events, timer, settings, None, cancel)
}

/// Starts a root's scanner loop and watcher, invoking `on_event` on every incoming event.
pub fn spawn_root_with_gate(
    scanner: Scanner,
    events: mpsc::UnboundedReceiver<FsEvent>,
    timer: Arc<dyn Timer>,
    settings: watch::Receiver<OwnLibrarySettings>,
    on_event: Option<Arc<dyn Fn() + Send + Sync>>,
    cancel: CancellationToken,
) -> RootTasks {
    let (handled_tx, handled) = watch::channel(0);
    let for_ignores = scanner.clone();
    let for_sink = scanner.clone();
    let deps = WatcherDeps {
        events,
        timer,
        settings,
        ignores: Arc::new(move |path: &LibPath| for_ignores.readers().skips.watcher_ignores(path)),
        sink: Arc::new(move |request| for_sink.request(request)),
        on_event,
    };
    let watcher = tokio::spawn(run_watcher(deps, handled_tx, cancel.clone()));
    let scanner = tokio::spawn(async move { scanner.run(cancel).await });
    RootTasks {
        scanner,
        watcher,
        handled,
    }
}

#[cfg(test)]
#[path = "watcher_tests.rs"]
mod tests;
