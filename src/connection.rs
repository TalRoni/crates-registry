//! Serving a single client connection (HTTP/1.1 or HTTP/2) with an idle
//! timeout for HTTP/2 (#124). hyper's HTTP/2 keep-alive only detects dead
//! peers: one that answers PINGs without sending any request would keep its
//! connection forever.
//!
//! Connections that send nothing at all are covered by hyper's HTTP/1 header
//! read timeout, which also runs while hyper-util (since 0.1.22) waits for
//! the bytes that tell HTTP/1 from HTTP/2.

use std::io;
use std::pin::pin;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;

use bytes::Bytes;
use hyper::body::Body;
use hyper::body::Frame;
use hyper::body::Incoming;
use hyper::body::SizeHint;
use hyper::service::Service;
use hyper_util::rt::TokioExecutor;
use hyper_util::rt::TokioIo;
use hyper_util::server::conn::auto;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::io::ReadBuf;
use tokio::sync::watch;
use tokio::time::Instant;
use warp::http::Request;
use warp::http::Response;
use warp::http::Version;

/// A single write of at least this many bytes is taken for response data,
/// a smaller one for HTTP/2 control frames (PING, SETTINGS, ...).
const MIN_DATA_WRITE: usize = 1024;

/// Time limits enforced by [`serve_connection`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct ConnectionTimeouts {
    /// How long an HTTP/2 connection may have no request in progress, and no
    /// response data being sent, before it is shut down gracefully (GOAWAY).
    pub http2_idle: Duration,
    /// How long the peer may then take to finish the shutdown, again without
    /// a request or response data, before the connection is dropped.
    pub http2_close: Duration,
}

/// Serve HTTP on `stream` until the connection is closed, one of `timeouts`
/// expires, or `shutdown` becomes true (or its sender goes away) and the
/// requests in progress are done.
///
/// `shutdown` is held until the connection has been dropped, so the sender
/// can wait for that with [`watch::Sender::closed`].
pub(crate) async fn serve_connection<T, S, B>(
    builder: &auto::Builder<TokioExecutor>,
    stream: T,
    service: S,
    timeouts: ConnectionTimeouts,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
where
    T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    S: Service<Request<Incoming>, Response = Response<B>> + Send + 'static,
    S::Future: Send + 'static,
    S::Error: std::error::Error + Send + Sync + 'static,
    B: Body<Data = Bytes> + Unpin + Send + 'static,
    B::Error: std::error::Error + Send + Sync + 'static,
{
    let activity = Arc::new(Activity::new());
    let io = TokioIo::new(WatchWrites {
        stream,
        activity: activity.clone(),
    });
    let service = {
        let activity = activity.clone();
        hyper::service::service_fn(move |request: Request<Incoming>| {
            let active = ActiveRequest::new(activity.clone(), request.version());
            let response = service.call(request);
            async move {
                Ok::<_, S::Error>(response.await?.map(|body| TrackedBody {
                    body,
                    _active: active,
                }))
            }
        })
    };

    let mut connection = pin!(builder.serve_connection(io, service));
    let mut shutdown_requested = pin!(async {
        let _ = shutdown.wait_for(|shutdown| *shutdown).await;
    });
    let mut shutting_down = false;
    // When the connection was sent a GOAWAY for being idle.
    let mut closing: Option<Instant> = None;
    // Fires at the earliest time a limit could be exceeded; the state is
    // checked then, rather than on every request.
    let mut timer = pin!(tokio::time::sleep(timeouts.http2_idle));
    let mut timer_enabled = true;

    loop {
        tokio::select! {
            biased;
            result = connection.as_mut() => return result,
            () = shutdown_requested.as_mut(), if !shutting_down => {
                shutting_down = true;
                connection.as_mut().graceful_shutdown();
            }
            () = timer.as_mut(), if timer_enabled => {
                let now = Instant::now();
                let (http1, idle_since) = activity.snapshot();
                if http1 {
                    // hyper enforces its own (header read) timeout.
                    timer_enabled = false;
                    continue;
                }
                // A request in progress may end right after this check, so
                // look again after the full limit at the latest.
                let idle_since = idle_since.unwrap_or(now);
                let due = match closing {
                    None => idle_since + timeouts.http2_idle,
                    Some(at) => at.max(idle_since) + timeouts.http2_close,
                };
                let next = if now < due {
                    due
                } else if closing.is_none() {
                    // Sends GOAWAY. Requests the client sent before seeing
                    // it are still answered.
                    connection.as_mut().graceful_shutdown();
                    closing = Some(now);
                    now + timeouts.http2_close
                } else {
                    return Err("idle HTTP/2 connection was not closed by the peer".into());
                };
                timer.as_mut().reset(next);
            }
        }
    }
}

/// What is going on on a connection.
#[derive(Debug)]
struct Activity(Mutex<ActivityState>);

#[derive(Debug)]
struct ActivityState {
    /// Whether an HTTP/1 request was received. Until the first request the
    /// protocol is not known, and the HTTP/2 timeouts apply.
    http1: bool,
    /// Requests whose response hasn't been completely produced yet.
    active: usize,
    /// When `active` last became 0, or response data was last sent. A request
    /// counts as done once hyper has its whole response, but hyper may still
    /// be sending that to a slow client. Closing the connection right after
    /// the last write could lose the end of the response: if the client then
    /// sends anything (e.g. a PING acknowledgement), TCP resets the
    /// connection.
    idle_since: Instant,
}

impl Activity {
    fn new() -> Self {
        Self(Mutex::new(ActivityState {
            http1: false,
            active: 0,
            idle_since: Instant::now(),
        }))
    }

    fn lock(&self) -> MutexGuard<'_, ActivityState> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether this is known to be an HTTP/1 connection, and since when there
    /// has been no request in progress (`None` if there is one).
    fn snapshot(&self) -> (bool, Option<Instant>) {
        let state = self.lock();
        let idle_since = (state.active == 0).then_some(state.idle_since);
        (state.http1, idle_since)
    }
}

/// A request in progress: from its headers having been received until its
/// response body was completely passed to hyper, or the request aborted.
struct ActiveRequest(Arc<Activity>);

impl ActiveRequest {
    fn new(activity: Arc<Activity>, version: Version) -> Self {
        {
            let mut state = activity.lock();
            state.active += 1;
            state.http1 = version < Version::HTTP_2;
        }
        Self(activity)
    }
}

impl Drop for ActiveRequest {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.active -= 1;
        if state.active == 0 {
            state.idle_since = Instant::now();
        }
    }
}

/// A response body that keeps its request marked as in progress.
struct TrackedBody<B> {
    body: B,
    _active: ActiveRequest,
}

impl<B: Body + Unpin> Body for TrackedBody<B> {
    type Data = B::Data;
    type Error = B::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        Pin::new(&mut self.body).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

/// Passes a stream through unchanged, noting in [`Activity`] when response
/// data is written.
struct WatchWrites<T> {
    stream: T,
    activity: Arc<Activity>,
}

impl<T> WatchWrites<T> {
    fn note(&self, result: Poll<io::Result<usize>>) -> Poll<io::Result<usize>> {
        if matches!(result, Poll::Ready(Ok(written)) if written >= MIN_DATA_WRITE) {
            self.activity.lock().idle_since = Instant::now();
        }
        result
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for WatchWrites<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for WatchWrites<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.stream).poll_write(cx, buf);
        self.note(result)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.stream).poll_write_vectored(cx, bufs);
        self.note(result)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use hyper_util::rt::TokioTimer;
    use hyper_util::service::TowerToHyperService;
    use tokio::io::AsyncReadExt as _;
    use tokio::io::AsyncWriteExt as _;
    use tokio::io::DuplexStream;
    use tokio::task::JoinHandle;
    use tokio::time::timeout;
    use warp::Filter as _;

    /// What an HTTP/2 client sends first (RFC 9113, section 3.4).
    const HTTP2_PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
    const DATA: u8 = 0x0;
    const PING: u8 = 0x6;
    const GOAWAY: u8 = 0x7;
    const ACK: u8 = 0x1;

    /// Far longer than any test waits.
    const NEVER: Duration = Duration::from_secs(3600);
    /// hyper's limit for request heads on the test connections.
    const HEADER_READ_TIMEOUT: Duration = Duration::from_millis(600);
    /// Bound for things that must happen.
    const SOON: Duration = Duration::from_secs(10);

    type ServeResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

    /// Serve one in-memory connection, answering every request with "ok"
    /// after `response_delay`.
    fn serve(
        timeouts: ConnectionTimeouts,
        response_delay: Duration,
    ) -> (DuplexStream, JoinHandle<ServeResult>, watch::Sender<bool>) {
        serve_body("ok".to_string(), timeouts, response_delay)
    }

    /// Like [`serve`], with another response body.
    fn serve_body(
        body: String,
        timeouts: ConnectionTimeouts,
        response_delay: Duration,
    ) -> (DuplexStream, JoinHandle<ServeResult>, watch::Sender<bool>) {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (shutdown, shutdown_receiver) = watch::channel(false);
        let route = warp::any().and_then(move || {
            let body = body.clone();
            async move {
                tokio::time::sleep(response_delay).await;
                Ok::<_, warp::Rejection>(body)
            }
        });
        let task = tokio::spawn(async move {
            let mut builder = auto::Builder::new(TokioExecutor::new());
            builder
                .http1()
                .timer(TokioTimer::new())
                .header_read_timeout(HEADER_READ_TIMEOUT);
            let service = TowerToHyperService::new(warp::service(route));
            serve_connection(&builder, server, service, timeouts, shutdown_receiver).await
        });
        (client, task, shutdown)
    }

    fn timeouts(http2_idle: Duration, http2_close: Duration) -> ConnectionTimeouts {
        ConnectionTimeouts {
            http2_idle,
            http2_close,
        }
    }

    /// Start an HTTP/2 connection: the preface and an empty SETTINGS frame.
    async fn start_http2(client: &mut DuplexStream) {
        client.write_all(HTTP2_PREFACE).await.unwrap();
        client
            .write_all(&[0, 0, 0, 4, 0, 0, 0, 0, 0])
            .await
            .unwrap();
    }

    /// Send `GET /` as HTTP/2 stream 1.
    async fn send_http2_get(client: &mut DuplexStream) {
        // HPACK: :method GET, :scheme http, :path /, :authority x.
        let headers = [0x82, 0x86, 0x84, 0x41, 0x01, b'x'];
        // HEADERS with END_STREAM and END_HEADERS.
        let mut frame = vec![0, 0, headers.len() as u8, 1, 0x5, 0, 0, 0, 1];
        frame.extend_from_slice(&headers);
        client.write_all(&frame).await.unwrap();
    }

    /// Read one frame: `(type, flags, payload)`, or `None` once the
    /// connection is closed.
    async fn read_frame(client: &mut DuplexStream) -> Option<(u8, u8, Vec<u8>)> {
        let mut header = [0u8; 9];
        client.read_exact(&mut header).await.ok()?;
        let len = u32::from_be_bytes([0, header[0], header[1], header[2]]);
        let mut payload = vec![0u8; len as usize];
        client.read_exact(&mut payload).await.ok()?;
        Some((header[3], header[4], payload))
    }

    /// Read frames until the connection is closed, acknowledging PINGs if
    /// `answer_pings`. Returns the types of the received frames.
    async fn read_http2(client: &mut DuplexStream, answer_pings: bool) -> Vec<u8> {
        let mut kinds = Vec::new();
        loop {
            let Some((kind, flags, payload)) = read_frame(client).await else {
                return kinds;
            };
            kinds.push(kind);
            if kind == PING && flags & ACK == 0 && answer_pings {
                let mut ack = vec![0, 0, 8, PING, ACK, 0, 0, 0, 0];
                ack.extend_from_slice(&payload);
                // The server may already have closed its side.
                let _ = client.write_all(&ack).await;
            }
        }
    }

    /// Connections that send nothing, or only a part of the HTTP/2 preface,
    /// are closed by hyper's header read timeout.
    #[tokio::test]
    async fn undecided_connection_is_closed() {
        for sent in [&b""[..], b"PRI * HT"] {
            let (mut client, task, _shutdown) = serve(timeouts(NEVER, NEVER), Duration::ZERO);
            client.write_all(sent).await.unwrap();
            let opened = Instant::now();
            let mut received = Vec::new();
            timeout(SOON, client.read_to_end(&mut received))
                .await
                .expect("connection was not closed")
                .unwrap();
            assert!(opened.elapsed() >= Duration::from_millis(500));
            assert!(task.await.unwrap().is_err());
        }
    }

    /// An HTTP/2 connection without requests gets a GOAWAY and is closed,
    /// although its peer answers PINGs.
    #[tokio::test]
    async fn idle_http2_connection_is_closed_with_goaway() {
        let (mut client, task, _shutdown) =
            serve(timeouts(Duration::from_millis(300), NEVER), Duration::ZERO);
        let opened = Instant::now();
        start_http2(&mut client).await;
        let kinds = timeout(SOON, read_http2(&mut client, true))
            .await
            .expect("idle connection was not closed");
        assert!(kinds.contains(&GOAWAY), "{kinds:?}");
        assert!(opened.elapsed() >= Duration::from_millis(300));
        task.await.unwrap().unwrap();
    }

    /// hyper ignores line breaks before the HTTP/2 preface; they must not
    /// turn off the idle timeout.
    #[tokio::test]
    async fn line_breaks_before_preface_do_not_evade_idle_timeout() {
        let (mut client, _task, _shutdown) =
            serve(timeouts(Duration::from_millis(300), NEVER), Duration::ZERO);
        client.write_all(b"\r\n").await.unwrap();
        start_http2(&mut client).await;
        let kinds = timeout(SOON, read_http2(&mut client, true))
            .await
            .expect("idle connection was not closed");
        assert!(kinds.contains(&GOAWAY), "{kinds:?}");
    }

    /// A response that hyper already has completely, but which a slow client
    /// takes much longer than the timeouts to receive, is not cut off.
    #[tokio::test]
    async fn slowly_received_http2_response_is_not_cut_off() {
        const SIZE: usize = 2 * 1024 * 1024;
        let (mut client, task, _shutdown) = serve_body(
            "x".repeat(SIZE),
            timeouts(Duration::from_millis(100), Duration::from_millis(300)),
            Duration::ZERO,
        );
        start_http2(&mut client).await;
        // SETTINGS_INITIAL_WINDOW_SIZE and WINDOW_UPDATE for the connection:
        // no flow control, so that hyper takes the whole body at once.
        client
            .write_all(&[0, 0, 6, 4, 0, 0, 0, 0, 0, 0, 4, 0x7f, 0xff, 0xff, 0xff])
            .await
            .unwrap();
        client
            .write_all(&[0, 0, 4, 8, 0, 0, 0, 0, 0, 0x7f, 0, 0, 0])
            .await
            .unwrap();
        send_http2_get(&mut client).await;

        let mut received = 0;
        let opened = Instant::now();
        while received < SIZE {
            let (kind, _, payload) = timeout(SOON, read_frame(&mut client))
                .await
                .expect("response stalled")
                .unwrap_or_else(|| panic!("cut off after {received} bytes"));
            // Closing the connection already could lose the rest.
            assert_ne!(kind, GOAWAY, "after {received} bytes");
            if kind == DATA {
                received += payload.len();
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        assert!(opened.elapsed() >= Duration::from_millis(1000));
        // Then the connection is closed, although the shutdown PING was
        // never answered.
        timeout(SOON, read_http2(&mut client, false))
            .await
            .expect("connection was not closed after the response");
        assert!(task.await.unwrap().is_err());
    }

    /// A peer that doesn't take part in the graceful shutdown is dropped.
    #[tokio::test]
    async fn idle_http2_connection_is_dropped_if_peer_ignores_goaway() {
        let (mut client, task, _shutdown) = serve(
            timeouts(Duration::from_millis(100), Duration::from_millis(300)),
            Duration::ZERO,
        );
        start_http2(&mut client).await;
        let kinds = timeout(SOON, read_http2(&mut client, false))
            .await
            .expect("idle connection was not dropped");
        assert!(kinds.contains(&GOAWAY), "{kinds:?}");
        assert!(task.await.unwrap().is_err());
    }

    /// A request that takes much longer than the idle timeouts is answered;
    /// the connection is only closed after that.
    #[tokio::test]
    async fn active_http2_request_is_not_cut_off() {
        let (mut client, task, _shutdown) = serve(
            timeouts(Duration::from_millis(100), Duration::from_millis(100)),
            Duration::from_millis(1000),
        );
        start_http2(&mut client).await;
        send_http2_get(&mut client).await;
        let kinds = timeout(SOON, read_http2(&mut client, true))
            .await
            .expect("connection was not closed after the request");
        let data = kinds.iter().position(|kind| *kind == DATA);
        let goaway = kinds.iter().position(|kind| *kind == GOAWAY);
        assert!(data.is_some() && data < goaway, "{kinds:?}");
        task.await.unwrap().unwrap();
    }

    /// The HTTP/2 timeouts don't apply to HTTP/1.1 connections.
    #[tokio::test]
    async fn http1_connection_is_unaffected() {
        let short = Duration::from_millis(100);
        let (mut client, _task, _shutdown) =
            serve(timeouts(short, short), Duration::from_millis(500));
        for _ in 0..2 {
            client
                .write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n")
                .await
                .unwrap();
            let mut response = Vec::new();
            while !response.ends_with(b"\r\n\r\nok") {
                let read = timeout(SOON, client.read_buf(&mut response)).await;
                assert_ne!(read.unwrap().unwrap(), 0, "connection closed");
            }
            // Idle between requests.
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    }

    /// On shutdown a request in progress is finished, then the connection is
    /// closed; the sender sees when it is gone.
    #[tokio::test]
    async fn shutdown_finishes_active_request() {
        let (mut client, task, shutdown) =
            serve(timeouts(NEVER, NEVER), Duration::from_millis(500));
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        shutdown.send_replace(true);
        timeout(SOON, shutdown.closed()).await.unwrap();
        task.await.unwrap().unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).await.unwrap();
        assert!(response.ends_with(b"\r\n\r\nok"));
    }
}
