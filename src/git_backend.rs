//! Serving the git index to git clients at `/git/index` through
//! `git http-backend` (CGI), with limits that keep unauthenticated clients
//! from exhausting the host (#67):
//!
//! - at most [`GitBackendLimits::max_concurrent`] `git http-backend`
//!   processes at a time, of which at most
//!   [`GitBackendLimits::max_concurrent_per_ip`] for one client address
//!   (#124); excess requests get `503` with `Retry-After`,
//! - a request body cap ([`GitBackendLimits::max_body_bytes`]); oversize
//!   requests get `413` and the child is killed,
//! - an overall per-request deadline ([`GitBackendLimits::timeout`])
//!   covering the request body, the CGI headers and the streamed response;
//!   on expiry the child is killed and reaped,
//! - the response is streamed by a task owning the child and the permit,
//!   so the deadline is enforced even while the client isn't reading; it
//!   kills the child if the client goes away and always reaps it,
//! - limit violations and errors kill and reap the child before the
//!   response is returned; children are spawned with `kill_on_drop` (and
//!   reaped by tokio) for the remaining case of the request being dropped
//!   mid-body, so no processes or zombies are left behind,
//! - each child runs in its own process group, which is killed as a whole;
//!   descendants reparented to this process (when it runs as PID 1 or a
//!   child subreaper) are reaped too.

use std::convert::Infallible;
use std::io;
use std::io::Cursor;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use anyhow::Context as _;
use anyhow::Result;
use bytes::Bytes;
use futures::Stream;
use futures::StreamExt as _;
use tokio::io::AsyncBufRead;
use tokio::io::AsyncBufReadExt as _;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt as _;
use tokio::io::AsyncWriteExt as _;
use tokio::io::BufReader;
use tokio::process::Child;
use tokio::process::ChildStdin;
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use tokio::time::timeout_at;
use tokio::time::Instant;
use tokio_util::io::ReaderStream;
use tracing::warn;
use warp::http;
use warp::http::StatusCode;
use warp::Filter;
use warp::Rejection;
use warp::Reply as _;

use crate::ip_limit::IpLimiter;
use crate::ip_limit::IpSlot;
use crate::serve::ServerError;

/// Value of the `Retry-After` header (seconds) sent with `503` when all
/// `git http-backend` slots are busy.
const RETRY_AFTER_SECS: u64 = 5;

/// How much `git http-backend` output is buffered while the request body
/// is still being passed on; beyond that, reading pauses until the body is
/// complete.
const EARLY_OUTPUT_LIMIT: usize = 1024 * 1024;

/// Time limit for receiving the request body and the start of the
/// response (CGI headers), within the overall request timeout.
const HEAD_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum size of the CGI header section from `git http-backend`.
const MAX_CGI_HEAD_BYTES: usize = 64 * 1024;

/// Number of response chunks buffered between `git http-backend` and the
/// client.
const RESPONSE_CHANNEL_CAPACITY: usize = 4;

/// Resource limits for serving the git index via `git http-backend`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitBackendLimits {
    /// Maximum number of concurrent `git http-backend` processes. Must be
    /// at least 1.
    pub max_concurrent: usize,
    /// Maximum number of concurrent `git http-backend` processes for one
    /// client address (IPv6: per /64), so that a single host can't take all
    /// of `max_concurrent`. 0 means no such limit.
    pub max_concurrent_per_ip: usize,
    /// Maximum size of a request body, in bytes.
    pub max_body_bytes: u64,
    /// Overall time limit for a request, including streaming the response.
    pub timeout: Duration,
}

impl GitBackendLimits {
    /// Default for [`Self::max_concurrent`].
    pub const DEFAULT_MAX_CONCURRENT: usize = 16;
    /// Default for [`Self::max_concurrent_per_ip`]: half of
    /// [`Self::DEFAULT_MAX_CONCURRENT`].
    pub const DEFAULT_MAX_CONCURRENT_PER_IP: usize = 8;
    /// Default for [`Self::max_body_bytes`]: 10 MiB. Request bodies are
    /// `upload-pack` negotiations (pushes are disabled), which are small.
    pub const DEFAULT_MAX_BODY_BYTES: u64 = 10 * 1024 * 1024;
    /// Default for [`Self::timeout`]: 10 minutes, enough for a full clone
    /// of a large index over a slow link.
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(600);
}

impl Default for GitBackendLimits {
    fn default() -> Self {
        Self {
            max_concurrent: Self::DEFAULT_MAX_CONCURRENT,
            max_concurrent_per_ip: Self::DEFAULT_MAX_CONCURRENT_PER_IP,
            max_body_bytes: Self::DEFAULT_MAX_BODY_BYTES,
            timeout: Self::DEFAULT_TIMEOUT,
        }
    }
}

/// The parts of a git client request passed on to `git http-backend`.
#[derive(Debug)]
pub(crate) struct GitRequest {
    /// The path below `/git/index/`.
    pub path: String,
    pub method: http::Method,
    pub query: String,
    pub content_type: Option<String>,
    pub content_length: Option<u64>,
    /// `Content-Encoding` of the body: git gzips larger fetch requests.
    pub content_encoding: Option<String>,
    /// `Git-Protocol` header, for git wire protocol version negotiation.
    pub git_protocol: Option<String>,
    pub remote: Option<SocketAddr>,
}

/// Runs `git http-backend` for git client requests against the index
/// repository, enforcing [`GitBackendLimits`].
#[derive(Debug)]
pub(crate) struct GitBackend {
    /// The index repository served to clients.
    root: PathBuf,
    limits: GitBackendLimits,
    /// One permit per allowed concurrent `git http-backend` process.
    permits: Arc<Semaphore>,
    /// Processes per client address.
    per_ip: Arc<IpLimiter>,
    /// PIDs of spawned children, so tests can check they were reaped.
    #[cfg(test)]
    spawned: std::sync::Mutex<Vec<u32>>,
}

impl GitBackend {
    pub(crate) fn new(root: PathBuf, limits: GitBackendLimits) -> Self {
        let permits = Arc::new(Semaphore::new(limits.max_concurrent));
        let per_ip = IpLimiter::new(limits.max_concurrent_per_ip);
        Self {
            root,
            limits,
            permits,
            per_ip,
            #[cfg(test)]
            spawned: Default::default(),
        }
    }

    /// Handle a request from a git client.
    ///
    /// Limit violations are reported as `503`/`413`/`408`/`504` responses;
    /// `Err` is returned for other failures (e.g. the request body stream
    /// failing, or `git http-backend` misbehaving).
    pub(crate) async fn handle<S, B, E>(
        &self,
        request: GitRequest,
        mut body: S,
    ) -> Result<warp::reply::Response>
    where
        S: Stream<Item = Result<B, E>> + Send + Unpin,
        B: bytes::Buf,
        E: std::error::Error + Send + Sync + 'static,
    {
        let deadline = Instant::now() + self.limits.timeout;
        // Receiving the (small) request body and the response head must
        // not take long, so a stalling client can't hold a slot for the
        // whole request timeout.
        let head_deadline = deadline.min(Instant::now() + HEAD_TIMEOUT);
        let max_body = self.limits.max_body_bytes;

        if request.content_length.is_some_and(|len| len > max_body) {
            return Ok(payload_too_large(max_body));
        }

        let ip_slot = match request.remote {
            Some(remote) => match self.per_ip.try_acquire(remote.ip()) {
                Some(slot) => Some(slot),
                None => {
                    return Ok(busy(
                        "too many concurrent git requests from this address, retry later\n",
                    ))
                }
            },
            None => None,
        };
        let Ok(permit) = self.permits.clone().try_acquire_owned() else {
            return Ok(busy("too many concurrent git requests, retry later\n"));
        };

        let mut child = self.spawn(&request)?;
        let stdin = child.child().stdin.take();
        let mut stdout = child
            .child()
            .stdout
            .take()
            .context("git http-backend has no stdout")?;

        // Pass the client's request body on to http-backend while draining
        // (a bounded amount of) its output, so neither side can block the
        // other on a full pipe.
        let mut early_output = Vec::new();
        let copied = timeout_at(head_deadline, async {
            let copy = copy_body(&mut body, stdin, max_body);
            tokio::pin!(copy);
            let mut output_eof = false;
            loop {
                tokio::select! {
                    result = &mut copy => break Ok(result),
                    read = stdout.read_buf(&mut early_output),
                        if !output_eof && early_output.len() < EARLY_OUTPUT_LIMIT =>
                    {
                        match read {
                            Ok(0) => output_eof = true,
                            Ok(_) => {}
                            Err(err) => {
                                break Err(anyhow!(err).context("failed to read git http-backend output"))
                            }
                        }
                    }
                }
            }
        })
        .await;
        let failure = match copied {
            Ok(Ok(Ok(()))) => None,
            Ok(Ok(Err(CopyError::TooLarge))) => Some(Ok(payload_too_large(max_body))),
            Ok(Ok(Err(CopyError::Body(err)))) => Some(Err(
                anyhow!(err).context("failed to receive git request body")
            )),
            Ok(Ok(Err(CopyError::Write(err)))) => Some(Err(
                anyhow!(err).context("failed to pass request body to git")
            )),
            Ok(Err(err)) => Some(Err(err)),
            Err(_elapsed) => Some(Ok(plain_response(
                StatusCode::REQUEST_TIMEOUT,
                "timed out receiving the git request body\n".to_string(),
            ))),
        };
        if let Some(failure) = failure {
            child.kill_and_reap().await;
            return failure;
        }

        // Collect headers from the git CGI output.
        let mut output = BufReader::new(Cursor::new(early_output).chain(stdout));
        let head = match timeout_at(head_deadline, read_cgi_head(&mut output)).await {
            Err(_elapsed) => Err(None),
            Ok(Err(err)) => Err(Some(err)),
            Ok(Ok(head)) => Ok(head),
        };
        let (status, headers) = match head {
            Ok(head) => head,
            Err(err) => {
                child.kill_and_reap().await;
                return match err {
                    None => Ok(gateway_timeout()),
                    Some(err) => Err(err),
                };
            }
        };

        // Stream the rest of the CGI output as the response body, so data
        // is not fully loaded into memory. A separate task owns the child
        // and the permit and enforces the deadline even while the client
        // isn't reading (and the body therefore isn't polled).
        let (sender, receiver) = mpsc::channel(RESPONSE_CHANNEL_CAPACITY);
        let aborted = Arc::new(AtomicBool::new(false));
        tokio::spawn(pump_response(PumpState {
            output: ReaderStream::new(output),
            child,
            deadline,
            sender,
            aborted: aborted.clone(),
            _permit: permit,
            _ip_slot: ip_slot,
        }));

        let mut resp = warp::reply::stream(response_body(receiver, aborted)).into_response();
        *resp.status_mut() = status;
        *resp.headers_mut() = headers;
        Ok(resp)
    }

    /// Spawn `git http-backend` for `request`.
    fn spawn(&self, request: &GitRequest) -> Result<BackendProcess> {
        let remote = request
            .remote
            .map(|r| r.ip().to_string())
            .unwrap_or_else(|| "127.0.0.1".to_string());

        let mut cmd = Command::new("git");
        cmd.arg("http-backend");
        // Clear environment variables, and set needed variables
        // See: https://git-scm.com/docs/git-http-backend
        cmd.env_clear();
        cmd.env("GIT_PROJECT_ROOT", &self.root);
        cmd.env("PATH_INFO", format!("/{}", request.path));
        cmd.env("REQUEST_METHOD", request.method.as_str());
        cmd.env("QUERY_STRING", &request.query);
        cmd.env("REMOTE_USER", "");
        cmd.env("REMOTE_ADDR", remote);
        if let Some(content_type) = &request.content_type {
            cmd.env("CONTENT_TYPE", content_type);
        }
        if let Some(content_length) = request.content_length {
            cmd.env("CONTENT_LENGTH", content_length.to_string());
        }
        if let Some(content_encoding) = &request.content_encoding {
            cmd.env("HTTP_CONTENT_ENCODING", content_encoding);
        }
        if let Some(git_protocol) = &request.git_protocol {
            cmd.env("HTTP_GIT_PROTOCOL", git_protocol);
        }
        cmd.env("GIT_HTTP_EXPORT_ALL", "true");
        cmd.stderr(Stdio::inherit());
        cmd.stdout(Stdio::piped());
        cmd.stdin(Stdio::piped());
        // A child still running when its handle is dropped (e.g. the client
        // disconnected mid-response) is killed; tokio reaps it.
        let child = BackendProcess::spawn(&mut cmd).context("failed to spawn git http-backend")?;
        #[cfg(test)]
        if let Some(pid) = child.child.as_ref().and_then(Child::id) {
            self.spawned.lock().unwrap().push(pid);
        }
        Ok(child)
    }
}

/// Why passing the request body to `git http-backend` failed.
enum CopyError {
    /// The body exceeds the size limit.
    TooLarge,
    /// The client's body stream failed.
    Body(Box<dyn std::error::Error + Send + Sync>),
    /// Writing to http-backend failed.
    Write(io::Error),
}

/// Copy the request body to `stdin` (closing it at the end), enforcing
/// the body size limit.
async fn copy_body<S, B, E>(
    body: &mut S,
    mut stdin: Option<ChildStdin>,
    max_body: u64,
) -> Result<(), CopyError>
where
    S: Stream<Item = Result<B, E>> + Unpin,
    B: bytes::Buf,
    E: std::error::Error + Send + Sync + 'static,
{
    let mut received: u64 = 0;
    while let Some(chunk) = body.next().await {
        let mut chunk = chunk.map_err(|err| CopyError::Body(Box::new(err)))?;
        let mut chunk = chunk.copy_to_bytes(chunk.remaining());
        received = received.saturating_add(chunk.len() as u64);
        if received > max_body {
            return Err(CopyError::TooLarge);
        }
        let Some(input) = stdin.as_mut() else {
            continue;
        };
        match input.write_all_buf(&mut chunk).await {
            Ok(()) => {}
            // http-backend stopped reading its input (e.g. it rejected the
            // request); keep enforcing the limits on the rest of the body
            // and use whatever response it produced.
            Err(err) if err.kind() == io::ErrorKind::BrokenPipe => stdin = None,
            Err(err) => return Err(CopyError::Write(err)),
        }
    }
    // Dropping `stdin` signals the end of input.
    Ok(())
}

/// Read and validate the CGI header section, up to the blank line
/// separating it from the body.
async fn read_cgi_head<R>(output: &mut R) -> Result<(StatusCode, http::HeaderMap)>
where
    R: AsyncBufRead + Unpin,
{
    let mut status = StatusCode::OK;
    let mut headers = http::HeaderMap::new();
    let mut size = 0;
    loop {
        let mut line = String::new();
        let remaining = (MAX_CGI_HEAD_BYTES - size) as u64;
        let read = (&mut *output)
            .take(remaining)
            .read_line(&mut line)
            .await
            .context("failed to read git http-backend output")?;
        if read == 0 {
            if remaining == 0 {
                return Err(anyhow!("git http-backend sent oversized CGI headers"));
            }
            return Err(anyhow!("git http-backend exited without a response"));
        }
        size += read;
        if !line.ends_with('\n') {
            return Err(anyhow!(if size >= MAX_CGI_HEAD_BYTES {
                "git http-backend sent oversized CGI headers"
            } else {
                "git http-backend exited without a response"
            }));
        }

        let line = line.trim_end();
        if line.is_empty() {
            return Ok((status, headers));
        }
        let Some((key, value)) = line.split_once(": ") else {
            continue;
        };
        if key.eq_ignore_ascii_case("Status") {
            let code = value
                .get(..3)
                .with_context(|| format!("invalid CGI Status header: {value:?}"))?;
            status = StatusCode::from_bytes(code.as_bytes())?;
        } else {
            headers.append(
                http::header::HeaderName::from_bytes(key.as_bytes())?,
                http::header::HeaderValue::from_str(value)?,
            );
        }
    }
}

/// State of the task streaming a `git http-backend` response.
struct PumpState<R> {
    output: ReaderStream<R>,
    child: BackendProcess,
    deadline: Instant,
    sender: mpsc::Sender<Bytes>,
    /// Set when the response is cut short, so the body ends with an error
    /// rather than looking complete.
    aborted: Arc<AtomicBool>,
    /// Held until the child has been reaped.
    _permit: OwnedSemaphorePermit,
    /// The client address' share of the permits, held just as long.
    _ip_slot: Option<IpSlot>,
}

/// Forward the CGI output to the response body until it ends, the client
/// goes away or the deadline passes, then reap the child (killing it
/// unless it finished on its own).
async fn pump_response<R>(mut state: PumpState<R>)
where
    R: AsyncRead + Unpin,
{
    let finished = timeout_at(state.deadline, async {
        loop {
            let chunk = tokio::select! {
                chunk = state.output.next() => chunk,
                () = state.sender.closed() => return Err("client went away"),
            };
            match chunk {
                Some(Ok(bytes)) => {
                    // Waits while the client isn't reading; bounded by the
                    // deadline.
                    if state.sender.send(bytes).await.is_err() {
                        return Err("client went away");
                    }
                }
                Some(Err(_)) => return Err("failed to read git http-backend output"),
                None => break,
            }
        }
        // http-backend closed its output; wait for it to exit.
        match state.child.wait().await {
            Ok(status) if status.success() => Ok(()),
            Ok(_) => Err("git http-backend failed"),
            Err(_) => Err("failed to wait for git http-backend"),
        }
    })
    .await;

    let reason = match finished {
        Ok(Ok(())) => return,
        Ok(Err(reason)) => reason,
        Err(_elapsed) => "timed out",
    };
    state.aborted.store(true, Ordering::SeqCst);
    warn!("git response aborted: {}", reason);
    state.child.kill_and_reap().await;
}

/// The response body: chunks from [`pump_response`], ending with an error
/// if it aborted.
fn response_body(
    receiver: mpsc::Receiver<Bytes>,
    aborted: Arc<AtomicBool>,
) -> impl Stream<Item = io::Result<Bytes>> {
    futures::stream::unfold(Some(receiver), move |receiver| {
        let aborted = aborted.clone();
        async move {
            let mut receiver = receiver?;
            match receiver.recv().await {
                Some(bytes) => Some((Ok(bytes), Some(receiver))),
                None if aborted.load(Ordering::SeqCst) => {
                    Some((Err(io::Error::other("git response aborted")), None))
                }
                None => None,
            }
        }
    })
}

/// A running `git http-backend` in its own process group.
///
/// The spawned `git` wrapper forks `git-http-backend`, which in turn runs
/// `git upload-pack` and `git pack-objects`; killing only the wrapper
/// would leave those running outside the concurrency cap. So the whole
/// process group is killed: explicitly via [`Self::kill_and_reap`], and on
/// drop if the wrapper hasn't been reaped yet.
///
/// Killed descendants of the wrapper are reparented to init, or to the
/// nearest child subreaper. When this server *is* init (e.g. as PID 1 of a
/// container started without `--init`), nobody else would ever reap them,
/// so after reaping the wrapper the remaining members of its process group
/// are reaped as well (see [`reap_orphaned_group`]).
struct BackendProcess {
    /// Always `Some`, except while being dropped.
    child: Option<Child>,
    /// The process group ID (the wrapper's PID).
    #[cfg(unix)]
    pgid: Option<libc::pid_t>,
}

impl BackendProcess {
    /// Spawn `cmd` in a new process group (with the spawned process' PID as
    /// group ID), so it can be killed with all its descendants.
    fn spawn(cmd: &mut Command) -> io::Result<Self> {
        cmd.kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0);
        let child = cmd.spawn()?;
        Ok(Self {
            #[cfg(unix)]
            pgid: child.id().and_then(|pid| libc::pid_t::try_from(pid).ok()),
            child: Some(child),
        })
    }

    fn child(&mut self) -> &mut Child {
        self.child
            .as_mut()
            .expect("child is only taken when dropped")
    }

    /// SIGKILL every process in the group, unless the wrapper (the group
    /// leader, whose PID is the group ID) has already been reaped: its PID
    /// and with it the group ID may then be reused.
    fn kill_group(&self) {
        #[cfg(unix)]
        if let Some(pid) = self
            .child
            .as_ref()
            .and_then(Child::id)
            .and_then(|pid| libc::pid_t::try_from(pid).ok())
        {
            // SAFETY: `killpg` has no memory safety preconditions.
            if unsafe { libc::killpg(pid, libc::SIGKILL) } != 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::ESRCH) {
                    warn!("failed to kill git http-backend process group: {}", err);
                }
            }
        }
    }

    /// Kill the process group, wait for the wrapper to exit and reap the
    /// group members reparented to this process.
    async fn kill_and_reap(&mut self) {
        self.kill_group();
        let child = self.child();
        // An already reaped wrapper (e.g. after `wait` reported a failure)
        // can't be killed again.
        if child.id().is_some() {
            if let Err(err) = child.kill().await {
                warn!("failed to kill git http-backend: {}", err);
            }
        }
        #[cfg(unix)]
        if let Some(pgid) = self.pgid {
            reap_orphaned_group(pgid).await;
        }
    }

    /// Wait for the wrapper to exit on its own (by then it has waited for
    /// the rest of the group).
    async fn wait(&mut self) -> io::Result<std::process::ExitStatus> {
        self.child().wait().await
    }
}

impl Drop for BackendProcess {
    fn drop(&mut self) {
        self.kill_group();
        let Some(mut child) = self.child.take() else {
            return;
        };
        // Wrapper already reaped: the group was reaped with it (or it
        // finished on its own after waiting for its descendants).
        if child.id().is_none() {
            return;
        }
        #[cfg(unix)]
        if let (Some(pgid), Ok(runtime)) = (self.pgid, tokio::runtime::Handle::try_current()) {
            runtime.spawn(async move {
                // Already killed with its group above.
                if let Err(err) = child.wait().await {
                    warn!("failed to wait for git http-backend: {}", err);
                }
                reap_orphaned_group(pgid).await;
            });
            return;
        }
        // Otherwise `kill_on_drop` kills the wrapper, which tokio then reaps
        // in the background.
        drop(child);
    }
}

/// How long [`reap_orphaned_group`] waits for killed group members to exit.
#[cfg(unix)]
const GROUP_REAP_TIMEOUT: Duration = Duration::from_secs(2);

/// Reap the members of the (killed) process group `pgid` that were
/// reparented to this process, which happens when it is init (PID 1) or a
/// child subreaper; otherwise they are someone else's children and this
/// returns at once.
///
/// Must only be called after the group leader (the wrapper spawned via
/// tokio, whose PID is `pgid`) has been reaped, so this never takes a child
/// from tokio. `waitpid(-pgid)` only considers that group, so other children
/// are left alone. The group ID can't be reused while any member, even a
/// zombie, still exists; `ECHILD` means none of them is left as our child.
#[cfg(unix)]
async fn reap_orphaned_group(pgid: libc::pid_t) {
    let deadline = Instant::now() + GROUP_REAP_TIMEOUT;
    loop {
        // Reap every member that has exited so far.
        loop {
            let mut status = 0;
            // SAFETY: `waitpid` only writes to the valid `status` pointer.
            let pid = unsafe { libc::waitpid(-pgid, &mut status, libc::WNOHANG) };
            if pid > 0 {
                continue;
            }
            if pid == 0 {
                // Members are still exiting (they have been SIGKILLed).
                break;
            }
            let err = io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(libc::ECHILD) => return,
                _ => {
                    warn!("failed to reap git http-backend process group: {}", err);
                    return;
                }
            }
        }
        if Instant::now() >= deadline {
            warn!("git http-backend process group {} not fully reaped", pgid);
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn plain_response(status: StatusCode, body: String) -> warp::reply::Response {
    warp::reply::with_status(body, status).into_response()
}

/// `503` with `Retry-After`: no `git http-backend` slot is free.
fn busy(message: &str) -> warp::reply::Response {
    let mut resp = plain_response(StatusCode::SERVICE_UNAVAILABLE, message.to_string());
    resp.headers_mut().insert(
        http::header::RETRY_AFTER,
        http::HeaderValue::from(RETRY_AFTER_SECS),
    );
    resp
}

fn payload_too_large(max_body: u64) -> warp::reply::Response {
    plain_response(
        StatusCode::PAYLOAD_TOO_LARGE,
        format!("git request body exceeds the limit of {max_body} bytes\n"),
    )
}

fn gateway_timeout() -> warp::reply::Response {
    plain_response(
        StatusCode::GATEWAY_TIMEOUT,
        "git request timed out\n".to_string(),
    )
}

/// The route handling git client requests below `/git/index/`.
///
/// Responses keep the status set by `git http-backend` (or by the limits).
pub(crate) fn git_index_route(
    backend: Arc<GitBackend>,
    remote: impl Filter<Extract = (Option<SocketAddr>,), Error = Infallible>
        + Clone
        + Send
        + Sync
        + 'static,
) -> impl Filter<Extract = (warp::reply::Response,), Error = Rejection> + Clone + Send + Sync + 'static
{
    warp::path("git")
        .and(warp::path("index"))
        .and(warp::path::tail())
        .and(warp::method())
        .and(warp::header::optional::<String>("content-type"))
        .and(warp::header::optional::<u64>("content-length"))
        .and(warp::header::optional::<String>("content-encoding"))
        .and(warp::header::optional::<String>("git-protocol"))
        .and(remote)
        .and(warp::query::raw().or_else(|_| async { Ok::<(String,), Rejection>((String::new(),)) }))
        .and(warp::body::stream())
        .and_then(
            move |tail: warp::path::Tail,
                  method,
                  content_type,
                  content_length,
                  content_encoding,
                  git_protocol,
                  remote,
                  query,
                  body| {
                let backend = backend.clone();
                async move {
                    let request = GitRequest {
                        path: tail.as_str().to_string(),
                        method,
                        query,
                        content_type,
                        content_length,
                        content_encoding,
                        git_protocol,
                        remote,
                    };
                    backend
                        .handle(request, body)
                        .await
                        .map_err(|err| warp::reject::custom(ServerError(err)))
                }
            },
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::Path;

    use futures::stream;
    use tempfile::tempdir;
    use tempfile::TempDir;

    use crate::index::Index;
    use crate::public_url::PublicUrl;

    async fn index_repo() -> TempDir {
        let root = tempdir().unwrap();
        let addr: SocketAddr = "127.0.0.1:5000".parse().unwrap();
        let _index = Index::new(root.path(), &PublicUrl::from(addr))
            .await
            .unwrap();
        root
    }

    /// Commit a large incompressible file to the repository, so that a
    /// fetch of it produces far more output than pipes and channels buffer.
    /// Returns the new HEAD commit id.
    fn commit_large_file(repo: &Path) -> String {
        use rand::RngCore as _;

        let repository = git2::Repository::open(repo).unwrap();
        let mut data = vec![0u8; 8 * 1024 * 1024];
        rand::thread_rng().fill_bytes(&mut data);
        let blob = repository.blob(&data).unwrap();
        let head = repository.head().unwrap().peel_to_commit().unwrap();
        let mut tree = repository.treebuilder(Some(&head.tree().unwrap())).unwrap();
        tree.insert("large.bin", blob, 0o100644).unwrap();
        let tree = repository.find_tree(tree.write().unwrap()).unwrap();
        let signature = git2::Signature::now("test", "test@example.org").unwrap();
        repository
            .commit(
                Some("HEAD"),
                &signature,
                &signature,
                "large",
                &tree,
                &[&head],
            )
            .unwrap()
            .to_string()
    }

    /// A stateless-RPC `upload-pack` request fetching `oid`.
    fn want_request(oid: &str) -> Vec<u8> {
        format!("0032want {oid}\n00000009done\n").into_bytes()
    }

    fn limits(max_concurrent: usize, max_body_bytes: u64, timeout: Duration) -> GitBackendLimits {
        GitBackendLimits {
            max_concurrent,
            max_concurrent_per_ip: 0,
            max_body_bytes,
            timeout,
        }
    }

    fn upload_pack_post(content_length: Option<u64>) -> GitRequest {
        GitRequest {
            path: "git-upload-pack".to_string(),
            method: http::Method::POST,
            query: String::new(),
            content_type: Some("application/x-git-upload-pack-request".to_string()),
            content_length,
            content_encoding: None,
            git_protocol: None,
            remote: None,
        }
    }

    /// A request body that never yields anything (a stalled client).
    fn stalled_body() -> impl Stream<Item = Result<Bytes, io::Error>> + Send + Unpin {
        stream::pending()
    }

    /// Whether the `git` wrapper `pid` is gone, i.e. has exited *and* been
    /// reaped (a zombie still has a `/proc` entry), and no live process of
    /// its process group (`git-http-backend`, `upload-pack`,
    /// `pack-objects`) is left. Orphaned descendants that are already dead
    /// and only await reaping by init are ignored.
    fn reaped(pid: u32) -> bool {
        !Path::new(&format!("/proc/{pid}")).exists() && live_group_members(pid).is_empty()
    }

    /// PIDs of non-zombie processes in process group `pgid`.
    fn live_group_members(pgid: u32) -> Vec<u32> {
        std::fs::read_dir("/proc")
            .unwrap()
            .filter_map(|entry| {
                let pid: u32 = entry.ok()?.file_name().to_str()?.parse().ok()?;
                let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
                // `pid (comm) state ppid pgrp ...`; `comm` may contain spaces.
                let mut fields = stat.rsplit_once(") ")?.1.split(' ');
                let state = fields.next()?;
                let pgrp: u32 = fields.nth(1)?.parse().ok()?;
                (pgrp == pgid && state != "Z").then_some(pid)
            })
            .collect()
    }

    /// Poll until [`reaped`] holds (up to 5s). Killed descendants are
    /// reparented to whatever reaper the test process has and may still be
    /// exiting for a moment, so a single immediate check is racy.
    async fn eventually_reaped(pid: u32) -> bool {
        for _ in 0..250 {
            if reaped(pid) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        reaped(pid)
    }

    fn spawned(backend: &GitBackend) -> Vec<u32> {
        backend.spawned.lock().unwrap().clone()
    }

    async fn assert_all_reaped(backend: &GitBackend) {
        let pids = spawned(backend);
        assert!(!pids.is_empty());
        // Explicitly awaited children are gone at once; allow a moment for
        // ones killed on drop, which tokio reaps in the background.
        for _ in 0..100 {
            if pids.iter().all(|pid| reaped(*pid)) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("git http-backend processes not reaped: {pids:?}");
    }

    /// The ref advertisement of a normal fetch is served unchanged, and the
    /// child is reaped once the response has been streamed.
    #[tokio::test]
    async fn info_refs_is_served() {
        let repo = index_repo().await;
        let backend = Arc::new(GitBackend::new(
            repo.path().to_path_buf(),
            GitBackendLimits::default(),
        ));
        let route = git_index_route(backend.clone(), warp::any().map(|| None));
        let resp = warp::test::request()
            .method("GET")
            .path("/git/index/info/refs?service=git-upload-pack")
            .reply(&route)
            .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()["content-type"],
            "application/x-git-upload-pack-advertisement"
        );
        assert!(resp.body().starts_with(b"001e# service=git-upload-pack\n"));
        assert_all_reaped(&backend).await;
        assert_eq!(backend.permits.available_permits(), 16);
    }

    /// The CGI `Status` is passed on instead of being forced to 200.
    #[tokio::test]
    async fn cgi_status_is_kept() {
        let repo = index_repo().await;
        let backend = Arc::new(GitBackend::new(
            repo.path().to_path_buf(),
            GitBackendLimits::default(),
        ));
        let route = git_index_route(backend.clone(), warp::any().map(|| None));
        // Pushes are disabled for anonymous users.
        let resp = warp::test::request()
            .method("GET")
            .path("/git/index/info/refs?service=git-receive-pack")
            .reply(&route)
            .await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_all_reaped(&backend).await;
    }

    /// Requests beyond the concurrency cap get 503 with Retry-After, and
    /// the slot is free again once the in-flight request finishes.
    #[tokio::test]
    async fn concurrency_limit_returns_503() {
        let repo = index_repo().await;
        let backend = Arc::new(GitBackend::new(
            repo.path().to_path_buf(),
            limits(1, 1024, Duration::from_millis(500)),
        ));

        let stalled = {
            let backend = backend.clone();
            tokio::spawn(
                async move { backend.handle(upload_pack_post(None), stalled_body()).await },
            )
        };
        // Wait until the stalled request holds the only slot.
        tokio::time::timeout(Duration::from_secs(5), async {
            while backend.permits.available_permits() != 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("stalled request never took the slot");

        let resp = backend
            .handle(upload_pack_post(None), stalled_body())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(resp.headers()["retry-after"], "5");
        // Only the first request spawned a process.
        assert_eq!(spawned(&backend).len(), 1);

        let resp = stalled.await.unwrap().unwrap();
        assert_eq!(resp.status(), StatusCode::REQUEST_TIMEOUT);
        assert_eq!(backend.permits.available_permits(), 1);
        assert_all_reaped(&backend).await;
    }

    /// An address at its cap gets 503 while other addresses are still
    /// served, and its slot is free again after its request finished.
    #[tokio::test]
    async fn concurrency_limit_per_ip_leaves_slots_for_others() {
        fn from(ip: &str) -> GitRequest {
            GitRequest {
                remote: Some(SocketAddr::new(ip.parse().unwrap(), 12345)),
                ..upload_pack_post(None)
            }
        }

        let repo = index_repo().await;
        let backend = Arc::new(GitBackend::new(
            repo.path().to_path_buf(),
            GitBackendLimits {
                max_concurrent_per_ip: 1,
                ..limits(3, 1024, Duration::from_secs(5))
            },
        ));
        let stalled = {
            let backend = backend.clone();
            tokio::spawn(async move { backend.handle(from("192.0.2.1"), stalled_body()).await })
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            while backend.permits.available_permits() != 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("stalled request never took a slot");

        let resp = backend
            .handle(from("192.0.2.1"), stalled_body())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(resp.headers()["retry-after"], "5");
        assert_eq!(spawned(&backend).len(), 1);

        let info_refs = |ip: &str| GitRequest {
            path: "info/refs".to_string(),
            method: http::Method::GET,
            query: "service=git-upload-pack".to_string(),
            content_type: None,
            ..from(ip)
        };
        let empty = stream::empty::<Result<Bytes, io::Error>>;
        let resp = backend
            .handle(info_refs("192.0.2.2"), empty())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(!stalled.is_finished());

        let resp = stalled.await.unwrap().unwrap();
        assert_eq!(resp.status(), StatusCode::REQUEST_TIMEOUT);
        let resp = backend
            .handle(info_refs("192.0.2.1"), empty())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    /// An oversize `Content-Length` is rejected before spawning anything.
    #[tokio::test]
    async fn oversize_content_length_returns_413() {
        let repo = index_repo().await;
        let backend = Arc::new(GitBackend::new(
            repo.path().to_path_buf(),
            limits(4, 1024, Duration::from_secs(10)),
        ));
        let route = git_index_route(backend.clone(), warp::any().map(|| None));
        let resp = warp::test::request()
            .method("POST")
            .path("/git/index/git-upload-pack")
            .header("content-type", "application/x-git-upload-pack-request")
            .body(vec![b'0'; 2048])
            .reply(&route)
            .await;
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert!(spawned(&backend).is_empty());
    }

    /// A body without (or lying about) its length is cut off once it
    /// exceeds the limit: 413, and the child is killed and reaped.
    #[tokio::test]
    async fn oversize_streamed_body_returns_413_and_kills_child() {
        let repo = index_repo().await;
        let backend = GitBackend::new(
            repo.path().to_path_buf(),
            limits(4, 1024, Duration::from_secs(10)),
        );
        // Never-ending body; the first chunk alone exceeds the limit.
        let body = stream::iter(std::iter::repeat_with(|| {
            Ok::<_, io::Error>(Bytes::from(vec![b'0'; 2048]))
        }));
        let resp = backend.handle(upload_pack_post(None), body).await.unwrap();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(spawned(&backend).len(), 1);
        assert_all_reaped(&backend).await;
        assert_eq!(backend.permits.available_permits(), 4);

        // Same with a Content-Length below the limit that the body exceeds.
        let body = stream::iter(std::iter::repeat_with(|| {
            Ok::<_, io::Error>(Bytes::from(vec![b'0'; 2048]))
        }));
        let resp = backend
            .handle(upload_pack_post(Some(100)), body)
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_all_reaped(&backend).await;
    }

    /// A client stalling mid-body is cut off at the deadline and its
    /// process is reaped (no leftover `git http-backend`).
    #[tokio::test]
    async fn stalled_request_is_terminated_and_reaped() {
        let repo = index_repo().await;
        let backend = GitBackend::new(
            repo.path().to_path_buf(),
            limits(4, 1024, Duration::from_millis(300)),
        );
        let start = std::time::Instant::now();
        let body = stream::iter([Ok::<_, io::Error>(Bytes::from_static(b"0032want "))])
            .chain(stalled_body());
        let resp = backend.handle(upload_pack_post(None), body).await.unwrap();
        assert_eq!(resp.status(), StatusCode::REQUEST_TIMEOUT);
        assert!(start.elapsed() < Duration::from_secs(5));
        // Reaped synchronously, before the response was returned.
        let pids = spawned(&backend);
        assert_eq!(pids.len(), 1);
        assert!(
            eventually_reaped(pids[0]).await,
            "git http-backend {} not reaped",
            pids[0]
        );
        assert_eq!(backend.permits.available_permits(), 4);
    }

    /// A failing body stream aborts the request instead of being treated
    /// as the end of the body.
    #[tokio::test]
    async fn body_stream_error_aborts_request() {
        let repo = index_repo().await;
        let backend = GitBackend::new(
            repo.path().to_path_buf(),
            limits(4, 1024 * 1024, Duration::from_secs(10)),
        );
        let body = stream::iter([
            Ok(Bytes::from_static(b"0000")),
            Err(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "client went away",
            )),
        ])
        .chain(stalled_body());
        let result = backend.handle(upload_pack_post(None), body).await;
        assert!(result.is_err());
        assert_all_reaped(&backend).await;
        assert_eq!(backend.permits.available_permits(), 4);
    }

    /// Dropping a response mid-stream (client disconnect) kills the child.
    #[tokio::test]
    async fn dropped_response_kills_child() {
        let repo = index_repo().await;
        let backend = GitBackend::new(repo.path().to_path_buf(), GitBackendLimits::default());
        let request = GitRequest {
            path: "info/refs".to_string(),
            method: http::Method::GET,
            query: "service=git-upload-pack".to_string(),
            content_type: None,
            content_length: None,
            content_encoding: None,
            git_protocol: None,
            remote: None,
        };
        let resp = backend
            .handle(request, stream::empty::<Result<Bytes, io::Error>>())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        drop(resp);
        assert_all_reaped(&backend).await;
        assert_eq!(backend.permits.available_permits(), 16);
    }

    /// A client that reads the headers and then stops reading the body is
    /// still cut off at the deadline: the child is killed and reaped and
    /// the slot freed, without the body ever being polled.
    #[tokio::test]
    async fn non_reading_client_is_cut_off_at_deadline() {
        let repo = index_repo().await;
        let oid = commit_large_file(repo.path());
        let backend = GitBackend::new(
            repo.path().to_path_buf(),
            limits(1, 1024 * 1024, Duration::from_millis(1500)),
        );
        let body = want_request(&oid);
        let len = body.len() as u64;
        let resp = backend
            .handle(
                upload_pack_post(Some(len)),
                stream::iter([Ok::<_, io::Error>(Bytes::from(body))]),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(backend.permits.available_permits(), 0);

        // Don't touch the body; the child is blocked on a full pipe.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let pids = spawned(&backend);
        assert!(
            !reaped(pids[0]),
            "fetch finished without the client reading"
        );

        tokio::time::timeout(Duration::from_secs(5), async {
            while backend.permits.available_permits() != 1 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("slot not freed after the deadline");
        assert!(
            eventually_reaped(pids[0]).await,
            "git http-backend {} not reaped",
            pids[0]
        );

        // The truncated body ends with an error instead of looking complete.
        let mut body = http_body_util::BodyStream::new(resp.into_body());
        let mut failed = false;
        while let Some(frame) = body.next().await {
            if frame.is_err() {
                failed = true;
                break;
            }
        }
        assert!(failed, "truncated response body ended cleanly");
    }

    /// gzip-compressed fetch requests (sent by git for larger negotiations)
    /// are inflated by http-backend, so incremental fetches keep working.
    #[tokio::test]
    async fn gzipped_fetch_request_is_served() {
        use std::io::Write as _;

        let repo = index_repo().await;
        let oid = git2::Repository::open(repo.path())
            .unwrap()
            .head()
            .unwrap()
            .target()
            .unwrap()
            .to_string();
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&want_request(&oid)).unwrap();
        let body = encoder.finish().unwrap();

        let backend = Arc::new(GitBackend::new(
            repo.path().to_path_buf(),
            GitBackendLimits::default(),
        ));
        let route = git_index_route(backend.clone(), warp::any().map(|| None));
        let resp = warp::test::request()
            .method("POST")
            .path("/git/index/git-upload-pack")
            .header("content-type", "application/x-git-upload-pack-request")
            .header("content-encoding", "gzip")
            .header("content-length", body.len())
            .body(body)
            .reply(&route)
            .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()["content-type"],
            "application/x-git-upload-pack-result"
        );
        let body = resp.body();
        assert!(body.starts_with(b"0008NAK\n"), "{body:?}");
        assert!(body.windows(4).any(|w| w == b"PACK"));
        assert_all_reaped(&backend).await;
    }

    /// Killing a backend process kills its whole process group, including
    /// descendants that would otherwise keep running (like `upload-pack`
    /// and `pack-objects` below the `git` wrapper); on drop as well.
    #[tokio::test]
    async fn process_group_is_killed() {
        for explicit in [true, false] {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", "sleep 30 & sleep 30 & wait"])
                .stdin(Stdio::null())
                .stdout(Stdio::null());
            let mut process = BackendProcess::spawn(&mut cmd).unwrap();
            let pgid = process.child().id().unwrap();
            tokio::time::timeout(Duration::from_secs(5), async {
                while live_group_members(pgid).len() < 3 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("descendants not started");

            if explicit {
                process.kill_and_reap().await;
                assert!(
                    eventually_reaped(pgid).await,
                    "explicit: {:?}",
                    live_group_members(pgid)
                );
            } else {
                drop(process);
                tokio::time::timeout(Duration::from_secs(5), async {
                    while !reaped(pgid) {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap_or_else(|_| panic!("on drop: {:?}", live_group_members(pgid)));
            }
        }
    }

    /// Set in the environment of the subprocess running [`subreaper_child`].
    #[cfg(target_os = "linux")]
    const SUBREAPER_ENV: &str = "CRATES_REGISTRY_TEST_SUBREAPER_CHILD";

    /// Zombie children of this process, as `(pid, comm)`.
    #[cfg(target_os = "linux")]
    fn zombie_children() -> Vec<(u32, String)> {
        let me = std::process::id();
        std::fs::read_dir("/proc")
            .unwrap()
            .filter_map(|entry| {
                let pid: u32 = entry.ok()?.file_name().to_str()?.parse().ok()?;
                let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
                let (head, rest) = stat.rsplit_once(") ")?;
                let comm = head.split_once(" (")?.1.to_string();
                let mut fields = rest.split(' ');
                let state = fields.next()?;
                let ppid: u32 = fields.next()?.parse().ok()?;
                (ppid == me && state == "Z").then_some((pid, comm))
            })
            .collect()
    }

    /// Regression test: when the server is init (PID 1, as in the Docker
    /// image without `--init`) or a child subreaper, the descendants of a
    /// killed `git http-backend` are reparented to it, and must be reaped
    /// rather than left as zombies. Runs [`subreaper_child`] in a
    /// subprocess, since being a subreaper affects the whole process.
    #[cfg(target_os = "linux")]
    #[test]
    fn aborted_requests_leave_no_zombies_as_subreaper() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "git_backend::tests::subreaper_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(SUBREAPER_ENV, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "subreaper child failed:\n{stdout}\n{stderr}"
        );
        assert!(
            stdout.contains("1 passed"),
            "subreaper child did not run:\n{stdout}\n{stderr}"
        );
    }

    /// Body of [`aborted_requests_leave_no_zombies_as_subreaper`]; does
    /// nothing unless run by it.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn subreaper_child() {
        if std::env::var_os(SUBREAPER_ENV).is_none() {
            return;
        }
        // SAFETY: `prctl(PR_SET_CHILD_SUBREAPER)` has no memory safety
        // preconditions.
        let ret = unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) };
        assert_eq!(ret, 0, "{}", io::Error::last_os_error());

        // Oversize streamed bodies: 413, with the child killed while
        // `git-http-backend` (and below it `upload-pack`) are running.
        let repo = index_repo().await;
        let backend = GitBackend::new(
            repo.path().to_path_buf(),
            limits(4, 1024, Duration::from_secs(10)),
        );
        for _ in 0..5 {
            let body = Box::pin(
                stream::once(async { Ok::<_, io::Error>(Bytes::from_static(b"0032want ")) }).chain(
                    stream::once(async {
                        // Let http-backend start its descendants.
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        Ok(Bytes::from(vec![b'0'; 2048]))
                    }),
                ),
            );
            let resp = backend.handle(upload_pack_post(None), body).await.unwrap();
            assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
            // Reaped before the response was returned.
            assert_eq!(zombie_children(), []);
        }
        assert_all_reaped(&backend).await;

        // A group whose members are certain to be orphaned: the `sleep`s
        // outlive the killed `sh`. Both explicitly and on drop.
        for explicit in [true, false] {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", "sleep 30 & sleep 30 & wait"])
                .stdin(Stdio::null())
                .stdout(Stdio::null());
            let mut process = BackendProcess::spawn(&mut cmd).unwrap();
            let pgid = process.child().id().unwrap();
            tokio::time::timeout(Duration::from_secs(5), async {
                while live_group_members(pgid).len() < 3 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("descendants not started");

            if explicit {
                process.kill_and_reap().await;
                assert_eq!(zombie_children(), []);
            } else {
                drop(process);
                tokio::time::timeout(Duration::from_secs(5), async {
                    while !(reaped(pgid) && zombie_children().is_empty()) {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap_or_else(|_| panic!("on drop: zombies {:?}", zombie_children()));
            }
            assert!(reaped(pgid), "{:?}", live_group_members(pgid));
        }
    }
}
