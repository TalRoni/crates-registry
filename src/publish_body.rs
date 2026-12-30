//! Receiving the request bodies of `PUT /api/v1/crates/new` (#126).
//!
//! A publish is held in memory (up to 20 MiB), and only reaches the
//! [`PublishQueue`](crate::publish::PublishQueue) once it was received. So the
//! number of bodies in memory is limited here, before reading them.

use std::error::Error as StdError;
use std::fmt::Display;
use std::fmt::Formatter;
use std::fmt::Result as FmtResult;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use anyhow::Result;
use bytes::Buf;
use bytes::Bytes;
use futures::Stream;
use futures::StreamExt as _;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use tokio::time::timeout;

use crate::publish::Busy;
use crate::publish::MAX_PENDING_PUBLISHES;

/// Bodies being received or held by a publish. This is a little more than the
/// publish queue admits, so that bodies can still be received while it is
/// full, and those publishes are refused by the queue.
const MAX_BUFFERED_BODIES: usize = MAX_PENDING_PUBLISHES + 4;

/// How long a publish may wait before its body is read. Until then, the part
/// that was already sent fills the flow-control window shared by all requests
/// of an HTTP/2 connection, which can stall a body being read on the same one.
const MAX_BODY_WAIT: Duration = Duration::from_secs(10);

/// How long receiving a whole body may take. Generous, as it is the same for
/// a 20 MiB crate on a slow connection (about 70 KiB/s are enough).
const BODY_READ_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Limits the publish request bodies held in memory at a time.
pub(crate) struct BodyLimiter {
    /// One permit per body.
    permits: Arc<Semaphore>,
    max_wait: Duration,
    read_timeout: Duration,
}

impl Default for BodyLimiter {
    fn default() -> Self {
        Self {
            permits: Arc::new(Semaphore::new(MAX_BUFFERED_BODIES)),
            max_wait: MAX_BODY_WAIT,
            read_timeout: BODY_READ_TIMEOUT,
        }
    }
}

/// The client took too long to send the body. Mapped to `408 Request
/// Timeout` by the server's rejection handler.
#[derive(Debug)]
pub(crate) struct BodyTimeout;

impl Display for BodyTimeout {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.write_str("timed out receiving the publish request body")
    }
}

impl StdError for BodyTimeout {}

/// A received body together with its permit.
struct LimitedBody {
    data: Vec<u8>,
    _permit: OwnedSemaphorePermit,
}

impl AsRef<[u8]> for LimitedBody {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

impl BodyLimiter {
    /// Read `body` into memory once a permit is free. Fails with [`Busy`],
    /// without having read anything, if none is in time, and with
    /// [`BodyTimeout`] if the client is too slow.
    ///
    /// The permit is released when the last clone or slice of the returned
    /// [`Bytes`] is dropped. That may be after the client has disconnected, as
    /// storing a crate goes on without it.
    ///
    /// The caller has to limit the body's size.
    pub(crate) async fn read<S, B, E>(&self, body: S) -> Result<Bytes>
    where
        S: Stream<Item = Result<B, E>>,
        B: Buf,
        E: StdError + Send + Sync + 'static,
    {
        let permit = timeout(self.max_wait, self.permits.clone().acquire_owned())
            .await
            .map_err(|_| Busy("too many publishes are being received, retry later"))??;

        let receive = async {
            let mut body = pin!(body);
            let mut data = Vec::new();
            while let Some(chunk) = body.next().await {
                let mut chunk = chunk.context("failed to read the request body")?;
                while chunk.has_remaining() {
                    let part = chunk.chunk();
                    data.extend_from_slice(part);
                    let len = part.len();
                    chunk.advance(len);
                }
            }
            anyhow::Ok(data)
        };
        let mut data = timeout(self.read_timeout, receive)
            .await
            .map_err(|_| BodyTimeout)??;
        // Growing may have reserved up to twice the size.
        data.shrink_to_fit();
        Ok(Bytes::from_owner(LimitedBody {
            data,
            _permit: permit,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::io;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use futures::future::join_all;
    use futures::poll;
    use futures::stream;

    /// Never reached by a passing test.
    const LONG: Duration = Duration::from_secs(600);

    fn limiter(bodies: usize, max_wait: Duration, read_timeout: Duration) -> BodyLimiter {
        BodyLimiter {
            permits: Arc::new(Semaphore::new(bodies)),
            max_wait,
            read_timeout,
        }
    }

    fn body(data: &'static [u8]) -> impl Stream<Item = io::Result<Bytes>> {
        stream::iter(data.chunks(3).map(|chunk| Ok(Bytes::from_static(chunk))))
    }

    /// Sends one chunk, then nothing.
    fn stalled() -> impl Stream<Item = io::Result<Bytes>> {
        body(b"abc").chain(stream::pending())
    }

    /// Counts in `polled` that somebody tried to read the body.
    fn counted<S>(body: S, polled: &AtomicUsize) -> impl Stream<Item = S::Item> + '_
    where
        S: Stream + 'static,
    {
        stream::once(async move {
            polled.fetch_add(1, Ordering::SeqCst);
            body
        })
        .flatten()
    }

    #[tokio::test]
    async fn excess_body_is_refused_unread() {
        let limiter = limiter(2, Duration::from_millis(50), LONG);
        let polled = AtomicUsize::new(0);
        let mut reads = Box::pin(join_all(
            (0..2).map(|_| limiter.read(counted(stalled(), &polled))),
        ));
        assert!(poll!(&mut reads).is_pending());
        assert_eq!(polled.load(Ordering::SeqCst), 2);

        let err = limiter
            .read(counted(body(b"excess"), &polled))
            .await
            .unwrap_err();
        assert!(err.is::<Busy>(), "{err:#}");
        assert_eq!(polled.load(Ordering::SeqCst), 2, "the body was read");

        // As if both clients had disconnected.
        drop(reads);
        assert_eq!(limiter.permits.available_permits(), 2);
        assert_eq!(limiter.read(body(b"retried")).await.unwrap(), "retried");
    }

    /// The permit belongs to the data, not to the request: a slice of it, as
    /// kept while a crate is stored, still counts.
    #[tokio::test]
    async fn waiting_body_is_read_once_the_data_of_another_is_dropped() {
        let limiter = limiter(1, LONG, LONG);
        let polled = AtomicUsize::new(0);
        let mut first = limiter.read(body(b"first body")).await.unwrap();
        let slice = first.split_to(5);
        assert_eq!(slice, "first");

        let mut second = Box::pin(limiter.read(counted(body(b"second"), &polled)));
        assert!(poll!(&mut second).is_pending());
        drop(first);
        assert!(poll!(&mut second).is_pending());
        assert_eq!(polled.load(Ordering::SeqCst), 0, "the body was read");

        drop(slice);
        let second = second.await.unwrap();
        assert_eq!(second, "second");
        drop(second);
        assert_eq!(limiter.permits.available_permits(), 1);
    }

    #[tokio::test]
    async fn stalled_body_times_out_and_frees_its_permit() {
        let limiter = limiter(1, LONG, Duration::from_millis(50));
        let err = limiter.read(stalled()).await.unwrap_err();
        assert!(err.is::<BodyTimeout>(), "{err:#}");
        assert_eq!(limiter.permits.available_permits(), 1);
    }

    /// The deadline is for the whole body: a client can't extend it by
    /// sending a little now and then.
    #[tokio::test]
    async fn trickling_body_times_out() {
        let limiter = limiter(1, LONG, Duration::from_millis(200));
        let trickle = stream::unfold((), |()| async {
            tokio::time::sleep(Duration::from_millis(5)).await;
            Some((Ok::<_, io::Error>(Bytes::from_static(b"x")), ()))
        });
        let err = timeout(Duration::from_secs(60), limiter.read(trickle))
            .await
            .expect("the deadline was extended")
            .unwrap_err();
        assert!(err.is::<BodyTimeout>(), "{err:#}");
        assert_eq!(limiter.permits.available_permits(), 1);
    }

    #[tokio::test]
    async fn failed_body_frees_its_permit() {
        let limiter = limiter(1, LONG, LONG);
        let failure = stream::iter([Err(io::Error::other("connection lost"))]);
        let err = limiter.read(body(b"abc").chain(failure)).await.unwrap_err();
        assert!(!err.is::<Busy>() && !err.is::<BodyTimeout>(), "{err:#}");
        assert_eq!(limiter.permits.available_permits(), 1);
    }
}
