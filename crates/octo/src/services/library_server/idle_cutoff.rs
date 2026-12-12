//! A response body that lets go of what it holds once its reader stops reading. Axum has no
//! server timeout, so a client that stops reading a body built from a live source (an ffmpeg
//! process, a transcode slot, a file's stream count, a zip's place) would keep it forever. A
//! watchdog task, outside the stream, checks the time of the last poll; past the idle limit it
//! drops the source and wakes the reader, whose next poll gets a timed-out error.

use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures::Stream;
use futures::stream::BoxStream;
use parking_lot::Mutex;

/// How long a reader may stop reading before the body lets go, and how often that is checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct IdleLimits {
    pub(crate) idle: Duration,
    pub(crate) check_every: Duration,
}

/// The limits for a download: two minutes without reading, checked every 30 seconds.
pub(crate) const DOWNLOAD_IDLE: IdleLimits = IdleLimits {
    idle: Duration::from_secs(120),
    check_every: Duration::from_secs(30),
};

type Source = BoxStream<'static, io::Result<Bytes>>;

struct Shared {
    source: Mutex<Option<Source>>,
    waiting: Mutex<Option<Waker>>,
    started: Instant,
    last_poll_ms: AtomicU64,
}

impl Shared {
    fn now_ms(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn touch(&self) {
        self.last_poll_ms.store(self.now_ms(), Ordering::Relaxed);
    }

    fn idle_for(&self) -> Duration {
        Duration::from_millis(
            self.now_ms()
                .saturating_sub(self.last_poll_ms.load(Ordering::Relaxed)),
        )
    }

    fn let_go(&self) {
        let dropped = self.source.lock().take();
        drop(dropped);
        if let Some(waker) = self.waiting.lock().take() {
            waker.wake();
        }
    }
}

/// `source` as a body stream that drops it after `limits.idle` without a poll.
pub(crate) struct IdleCutoff {
    shared: Arc<Shared>,
    told: bool,
}

impl IdleCutoff {
    pub(crate) fn new(source: Source, limits: IdleLimits) -> Self {
        let shared = Arc::new(Shared {
            source: Mutex::new(Some(source)),
            waiting: Mutex::new(None),
            started: Instant::now(),
            last_poll_ms: AtomicU64::new(0),
        });
        tokio::spawn(watch(Arc::downgrade(&shared), limits));
        Self { shared, told: false }
    }
}

async fn watch(shared: Weak<Shared>, limits: IdleLimits) {
    loop {
        tokio::time::sleep(limits.check_every).await;
        let Some(shared) = shared.upgrade() else {
            return;
        };
        if shared.source.lock().is_none() {
            return;
        }
        if shared.idle_for() >= limits.idle {
            shared.let_go();
            return;
        }
    }
}

impl Stream for IdleCutoff {
    type Item = io::Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.shared.touch();
        {
            let mut waiting = self.shared.waiting.lock();
            if !waiting.as_ref().is_some_and(|w| w.will_wake(cx.waker())) {
                *waiting = Some(cx.waker().clone());
            }
        }
        let polled = {
            let mut source = self.shared.source.lock();
            match source.as_mut() {
                Some(stream) => {
                    let polled = stream.as_mut().poll_next(cx);
                    if matches!(polled, Poll::Ready(None)) {
                        *source = None;
                    }
                    Some(polled)
                }
                None => None,
            }
        };
        match polled {
            Some(Poll::Pending) => {
                self.shared.touch();
                Poll::Pending
            }
            Some(Poll::Ready(None)) => {
                self.told = true;
                Poll::Ready(None)
            }
            Some(ready) => ready,
            None if self.told => Poll::Ready(None),
            None => {
                self.told = true;
                Poll::Ready(Some(Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the reader stopped reading, so the download was let go",
                ))))
            }
        }
    }
}
