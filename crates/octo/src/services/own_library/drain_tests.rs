#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]

use std::path::Path;
use std::sync::Arc;

use octo_store::StoreState as StoreLife;
use tokio::sync::oneshot;

use super::*;
use crate::services::own_library::schema;
use crate::services::own_library::timer::ManualTimer;

const CLOSE_IN: Duration = Duration::from_secs(8);

async fn open(dir: &Path) -> Store {
    let store = Store::open(dir.join("library.db"), schema::schema()).expect("the store starts");
    store.opened().await.expect("the store opens");
    store
}

async fn free(dir: &Path) {
    let again = open(dir).await;
    again.close().await;
}

#[tokio::test]
async fn the_store_closes_once_the_requests_drain() {
    let dir = tempfile::tempdir().expect("a folder");
    let store = open(dir.path()).await;
    let timer = ManualTimer::new();
    let (done, drained) = oneshot::channel::<()>();
    let closing = tokio::spawn({
        let (store, timer) = (store.clone(), Arc::clone(&timer));
        async move {
            close_after_drain(
                &store,
                &*timer,
                async move {
                    let _ = drained.await;
                },
                CLOSE_IN,
            )
            .await
        }
    });
    timer.wait_sleepers(1).await;
    assert!(
        store.status().state.is_usable(),
        "requests still run: the store stays open"
    );
    done.send(()).expect("sent");
    assert_eq!(closing.await.expect("ends"), Closed::Drained);
    assert_eq!(store.status().state, StoreLife::Closed);
    free(dir.path()).await;
}

#[tokio::test]
async fn the_store_closes_at_its_deadline_while_a_request_still_runs() {
    let dir = tempfile::tempdir().expect("a folder");
    let store = open(dir.path()).await;
    let timer = ManualTimer::new();
    let closing = tokio::spawn({
        let (store, timer) = (store.clone(), Arc::clone(&timer));
        async move { close_after_drain(&store, &*timer, std::future::pending::<()>(), CLOSE_IN).await }
    });
    timer.wait_sleepers(1).await;
    timer.advance(CLOSE_IN - Duration::from_millis(1));
    assert!(store.status().state.is_usable(), "not yet");
    timer.advance(Duration::from_millis(1));
    assert_eq!(closing.await.expect("ends"), Closed::Deadline);
    assert_eq!(store.status().state, StoreLife::Closed);
    free(dir.path()).await;
}

#[test]
fn the_margin_leaves_the_store_its_own_close_grace() {
    // `octo_store`'s close interrupts running SQLite work after 1.5 s (`close_grace_ms`).
    assert!(LIBRARY_CLOSE_MARGIN > Duration::from_millis(1_500));
    assert!(
        LIBRARY_CLOSE_MARGIN < Duration::from_secs(10),
        "inside the server's 10 s shutdown"
    );
}
