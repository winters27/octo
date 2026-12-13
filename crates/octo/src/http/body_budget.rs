//! How much of all requests' bodies Octo holds at once. A body past `FREE_BYTES` takes its size
//! from one shared budget while it arrives, before anyone has signed in, and gives it back when
//! the last reader drops it. With the budget used up, a large body is refused and a small one is
//! still read. A body that comes in one piece is in memory already, read by an outer layer that
//! holds its share, so it is passed on as it is.

use std::sync::{Arc, LazyLock};

use axum::body::{Body, Bytes};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use bytes::BytesMut;
use http_body_util::BodyExt;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

const UNIT: usize = 64 * 1024;
/// Every call but an upload fits in this, so ordinary use never touches the budget.
const FREE_BYTES: usize = 256 * 1024;
/// Two of the largest uploads (64 MB lists) at once.
const SHARED_BYTES: usize = 130 * 1024 * 1024;

static SHARED: LazyLock<BodyBudget> = LazyLock::new(|| BodyBudget::of(SHARED_BYTES));

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unread {
    TooLarge,
    Busy,
}

impl IntoResponse for Unread {
    fn into_response(self) -> Response {
        match self {
            Unread::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Unread::Busy => StatusCode::SERVICE_UNAVAILABLE,
        }
        .into_response()
    }
}

pub struct BodyBudget {
    units: Arc<Semaphore>,
}

struct Held {
    bytes: Bytes,
    _share: OwnedSemaphorePermit,
}

impl AsRef<[u8]> for Held {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

/// A body of at most `limit` bytes, read within the budget every request shares.
pub async fn read(body: Body, limit: usize) -> Result<Bytes, Unread> {
    SHARED.read(body, limit).await
}

impl BodyBudget {
    fn of(bytes: usize) -> Self {
        BodyBudget {
            units: Arc::new(Semaphore::new(bytes.div_ceil(UNIT))),
        }
    }

    async fn read(&self, mut body: Body, limit: usize) -> Result<Bytes, Unread> {
        let mut whole: Option<Bytes> = None;
        let mut read = BytesMut::new();
        let mut share: Option<OwnedSemaphorePermit> = None;
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(|_| Unread::TooLarge)?;
            let Ok(chunk) = frame.into_data() else { continue };
            let size = whole.as_ref().map_or(read.len(), Bytes::len) + chunk.len();
            if size > limit {
                return Err(Unread::TooLarge);
            }
            if whole.is_none() && read.is_empty() {
                whole = Some(chunk);
                continue;
            }
            self.grow(&mut share, size)?;
            if let Some(first) = whole.take() {
                read.extend_from_slice(&first);
            }
            read.extend_from_slice(&chunk);
        }
        if let Some(whole) = whole {
            return Ok(whole);
        }
        let bytes = read.freeze();
        Ok(match share {
            Some(share) => Bytes::from_owner(Held { bytes, _share: share }),
            None => bytes,
        })
    }

    fn grow(&self, share: &mut Option<OwnedSemaphorePermit>, size: usize) -> Result<(), Unread> {
        if size <= FREE_BYTES {
            return Ok(());
        }
        let held = share.as_ref().map_or(0, OwnedSemaphorePermit::num_permits);
        let more = size.div_ceil(UNIT).saturating_sub(held);
        if more == 0 {
            return Ok(());
        }
        let more = u32::try_from(more).map_err(|_| Unread::TooLarge)?;
        let taken = Arc::clone(&self.units)
            .try_acquire_many_owned(more)
            .map_err(|_| Unread::Busy)?;
        match share {
            Some(share) => share.merge(taken),
            None => *share = Some(taken),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: usize = 1024 * 1024;

    fn upload(size: usize) -> Body {
        let chunk = Bytes::from(vec![7_u8; 50_000]);
        let chunks = (0..size.div_ceil(chunk.len())).map(move |i| {
            let left = size - i * chunk.len();
            Ok::<_, std::io::Error>(chunk.slice(..chunk.len().min(left)))
        });
        Body::from_stream(futures::stream::iter(chunks))
    }

    #[tokio::test]
    async fn uploads_share_one_budget_and_give_it_back_when_the_last_reader_is_done() {
        let budget = BodyBudget::of(4 * MB);
        let first = budget.read(upload(3 * MB), 8 * MB).await.expect("the first fits");
        assert_eq!(first.len(), 3 * MB);
        assert!(first.iter().all(|byte| *byte == 7));

        assert_eq!(budget.read(upload(2 * MB), 8 * MB).await, Err(Unread::Busy));
        assert!(budget.read(upload(FREE_BYTES), 8 * MB).await.is_ok());

        let reader = first.slice(10..20);
        drop(first);
        assert_eq!(budget.read(upload(2 * MB), 8 * MB).await, Err(Unread::Busy));
        drop(reader);
        assert!(budget.read(upload(4 * MB), 8 * MB).await.is_ok());
    }

    #[tokio::test]
    async fn the_next_layer_reads_the_same_upload_without_a_second_share() {
        let budget = BodyBudget::of(4 * MB);
        let outer = budget.read(upload(3 * MB), 8 * MB).await.expect("it fits");
        let inner = budget
            .read(Body::from(outer), 8 * MB)
            .await
            .expect("already held");
        assert_eq!(inner.len(), 3 * MB);

        assert_eq!(budget.read(upload(2 * MB), 8 * MB).await, Err(Unread::Busy));
        assert_eq!(budget.read(Body::from(inner), MB).await, Err(Unread::TooLarge));
        assert!(budget.read(upload(4 * MB), 8 * MB).await.is_ok());
    }

    #[tokio::test]
    async fn a_refused_upload_keeps_nothing_of_the_budget() {
        let budget = BodyBudget::of(4 * MB);
        assert_eq!(budget.read(upload(3 * MB), 2 * MB).await, Err(Unread::TooLarge));
        assert_eq!(budget.read(upload(5 * MB), 8 * MB).await, Err(Unread::Busy));
        assert!(budget.read(upload(4 * MB), 8 * MB).await.is_ok());
    }

    #[tokio::test]
    async fn a_whole_list_fits_the_shared_budget_twice() {
        let largest = crate::middleware::family_gate::body_limit("/rest/importFile");
        assert!(SHARED_BYTES >= 2 * largest);
    }
}
